// MIT License
//
// Copyright © 2026 Yume-13
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Virtual adapter (Wintun) creation and Windows routing.

use anyhow::{Context, Result, bail};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::Command;
use tun::AbstractDevice;

pub const ADAPTER_NAME: &str = "CatLink";
/// Address of this PC on the virtual link.
pub const LOCAL_IP: Ipv4Addr = Ipv4Addr::new(10, 233, 85, 2);
/// Virtual gateway; also the DNS server Windows is told to use.
pub const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 233, 85, 1);
pub const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
/// Stable GUID so Windows keeps treating it as the same network between runs.
const ADAPTER_GUID: u128 = 0x6361_746c_696e_6b00_8a3c_52f1_0d7e_4b19;

pub struct Adapter {
    pub device: tun::AsyncDevice,
    pub index: u32,
}

fn wintun_path() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("exe has no parent dir")?;
    let p = dir.join("wintun.dll");
    if !p.is_file() {
        bail!(
            "wintun.dll not found next to {}.\nDownload it from https://www.wintun.net/ (bin\\amd64\\wintun.dll) and put it beside catlink.exe.",
            exe.display()
        );
    }
    Ok(p)
}

pub fn create_adapter(mtu: u16) -> Result<Adapter> {
    let mut cfg = tun::Configuration::default();
    cfg.tun_name(ADAPTER_NAME)
        .address(LOCAL_IP)
        .netmask(NETMASK)
        .mtu(mtu)
        .metric(1)
        .up();
    let wintun = wintun_path()?;
    cfg.platform_config(|c| {
        c.device_guid(ADAPTER_GUID);
        c.wintun_file(wintun.clone());
        c.dns_servers(&[IpAddr::V4(GATEWAY_IP)]);
    });
    let device = tun::create_as_async(&cfg).context("creating the Wintun adapter (are you running as Administrator?)")?;
    let index = device.tun_index().context("getting adapter index")? as u32;
    wait_until_usable(index);
    Ok(Adapter { device, index })
}

/// A new interface address stays "tentative" (duplicate address detection) for a few
/// seconds and Windows drops replies sent to it meanwhile. This point-to-point link has
/// no other hosts, so DAD is disabled; then wait for the address to become usable.
fn wait_until_usable(index: u32) {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, IpDadStatePreferred};
    unsafe {
        let mut luid: NET_LUID_LH = std::mem::zeroed();
        if ConvertInterfaceIndexToLuid(index, &mut luid) != 0 {
            return;
        }
        let mut ifrow: MIB_IPINTERFACE_ROW = std::mem::zeroed();
        InitializeIpInterfaceEntry(&mut ifrow);
        ifrow.Family = AF_INET;
        ifrow.InterfaceLuid = luid;
        if GetIpInterfaceEntry(&mut ifrow) == 0 {
            ifrow.DadTransmits = 0;
            ifrow.SitePrefixLength = 0; // must be 0 for IPv4 or SetIpInterfaceEntry fails
            let r = SetIpInterfaceEntry(&mut ifrow);
            if r != 0 {
                log::debug!("SetIpInterfaceEntry (DadTransmits=0) failed: {r}");
            }
        }
        let start = std::time::Instant::now();
        loop {
            let mut row: MIB_UNICASTIPADDRESS_ROW = std::mem::zeroed();
            InitializeUnicastIpAddressEntry(&mut row);
            row.InterfaceLuid = luid;
            row.Address.si_family = AF_INET;
            row.Address.Ipv4.sin_family = AF_INET;
            row.Address.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(LOCAL_IP.octets());
            if GetUnicastIpAddressEntry(&mut row) == 0 && row.DadState == IpDadStatePreferred {
                log::debug!("adapter address ready after {} ms", start.elapsed().as_millis());
                return;
            }
            if start.elapsed() > std::time::Duration::from_secs(15) {
                log::warn!("adapter address is still not ready (DAD state {}); continuing anyway", row.DadState);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

fn netsh(args: &[&str]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = Command::new("netsh")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("running netsh")?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stdout);
        let err = String::from_utf8_lossy(&out.stderr);
        // "already exists" when adding and "Element not found" when deleting are not errors.
        if !(msg.contains("already exists") || msg.contains("Element not found") && args.contains(&"delete")) {
            bail!("netsh {} failed: {}{}", args.join(" "), msg.trim(), err.trim());
        }
    }
    Ok(())
}

/// Route the given IPv4 prefixes through the adapter; the routes are removed with the adapter.
pub fn add_routes(index: u32, prefixes: &[String]) -> Result<()> {
    let iface = format!("interface={index}");
    let hop = format!("nexthop={GATEWAY_IP}");
    for p in prefixes {
        let prefix = format!("prefix={p}");
        netsh(&["interface", "ipv4", "add", "route", &prefix, &iface, &hop, "metric=0", "store=active"])
            .with_context(|| format!("adding route {p}"))?;
    }
    Ok(())
}

/// A single 0.0.0.0/0 route through the adapter. With route metric 0 and interface metric 1
/// it takes precedence over the PC's other default routes without modifying them.
pub fn default_prefixes() -> Vec<String> {
    vec!["0.0.0.0/0".into()]
}

/// A host route added for a phone reached over Wi-Fi (see [`pin_host_route`]).
#[derive(Debug)]
pub struct PinnedRoute {
    prefix: String,
    iface: u32,
    hop: std::net::Ipv4Addr,
}

/// Over USB, adb traffic goes to 127.0.0.1 (the adb server) and cannot loop. Over Wi-Fi,
/// adb talks to the phone's IP, which must not be routed into the CatLink adapter. A phone
/// on the local subnet needs nothing, since the subnet route is more specific than the
/// default route. Otherwise a /32 route is pinned through the interface that reaches it now.
/// Must be called before [`add_routes`].
pub fn pin_host_route(ip: std::net::Ipv4Addr) -> Option<PinnedRoute> {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_INET};
    let (iface, hop) = unsafe {
        let mut dst: SOCKADDR_INET = std::mem::zeroed();
        dst.si_family = AF_INET;
        dst.Ipv4.sin_family = AF_INET;
        dst.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());
        let mut row: MIB_IPFORWARD_ROW2 = std::mem::zeroed();
        let mut src: SOCKADDR_INET = std::mem::zeroed();
        let r = GetBestRoute2(std::ptr::null(), 0, std::ptr::null(), &dst, 0, &mut row, &mut src);
        if r != 0 {
            log::warn!("no route to the phone at {ip} (error {r})");
            return None;
        }
        (row.InterfaceIndex, std::net::Ipv4Addr::from(row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()))
    };
    if hop.is_unspecified() {
        log::info!("phone at {ip} is on the local network (interface {iface})");
        return None;
    }
    let route = PinnedRoute { prefix: format!("{ip}/32"), iface, hop };
    let args = [
        "interface".to_string(),
        "ipv4".into(),
        "add".into(),
        "route".into(),
        format!("prefix={}", route.prefix),
        format!("interface={iface}"),
        format!("nexthop={hop}"),
        "metric=0".into(),
        "store=active".into(),
    ];
    match netsh(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        Ok(()) => {
            log::info!("keeping the phone at {ip} on interface {iface} via {hop}");
            Some(route)
        }
        Err(e) => {
            log::warn!("could not pin a route to the phone: {e:#}");
            None
        }
    }
}

pub fn unpin_host_route(r: &PinnedRoute) {
    let args = [
        "interface".to_string(),
        "ipv4".into(),
        "delete".into(),
        "route".into(),
        format!("prefix={}", r.prefix),
        format!("interface={}", r.iface),
        format!("nexthop={}", r.hop),
        "store=active".into(),
    ];
    let _ = netsh(&args.iter().map(String::as_str).collect::<Vec<_>>());
}

/// One IPv4 route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Route {
    iface: u32,
    dest: Ipv4Addr,
    len: u8,
    hop: Ipv4Addr,
    metric: u32,
}

impl Route {
    /// A default route through a gateway.
    fn is_gateway(&self) -> bool {
        self.len == 0 && !self.hop.is_unspecified()
    }

    fn covers(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::MAX.checked_shl(32 - u32::from(self.len)).unwrap_or(0);
        u32::from(self.dest) & mask == u32::from(ip) & mask
    }
}

/// Whether the route's gateway is on a subnet its adapter is attached to.
fn is_reachable(routes: &[Route], route: &Route) -> bool {
    routes.iter().any(|r| r.iface == route.iface && r.len > 0 && r.hop.is_unspecified() && r.covers(route.hop))
}

fn ipv4_routes() -> Option<Vec<Route>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    unsafe {
        let e = GetIpForwardTable2(AF_INET, &mut table);
        if e != 0 {
            log::debug!("GetIpForwardTable2 failed: {e}");
            return None;
        }
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        let ip = |a: u32| Ipv4Addr::from(a.to_ne_bytes());
        let routes = rows
            .iter()
            .map(|r| Route {
                iface: r.InterfaceIndex,
                dest: ip(r.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_addr),
                len: r.DestinationPrefix.PrefixLength,
                hop: ip(r.NextHop.Ipv4.sin_addr.S_un.S_addr),
                metric: r.Metric,
            })
            .collect();
        FreeMibTable(table as *const _);
        Some(routes)
    }
}

/// Whether the interface belongs to a network card rather than a virtual adapter. `None` if
/// there is no such interface.
fn is_physical(iface: u32) -> Option<bool> {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    const HARDWARE_INTERFACE: u8 = 1; // first bit of InterfaceAndOperStatusFlags
    unsafe {
        let mut row: MIB_IF_ROW2 = std::mem::zeroed();
        row.InterfaceIndex = iface;
        (GetIfEntry2(&mut row) == 0).then(|| row.InterfaceAndOperStatusFlags._bitfield & HARDWARE_INTERFACE != 0)
    }
}

/// Add or delete a route until the next restart. Returns the Win32 error code.
fn change_route(r: &Route, add: bool) -> u32 {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, MIB_IPPROTO_NETMGMT};
    unsafe {
        let mut row: MIB_IPFORWARD_ROW2 = std::mem::zeroed();
        InitializeIpForwardEntry(&mut row);
        row.InterfaceIndex = r.iface;
        row.DestinationPrefix.PrefixLength = r.len;
        row.DestinationPrefix.Prefix.Ipv4.sin_family = AF_INET;
        row.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(r.dest.octets());
        row.NextHop.Ipv4.sin_family = AF_INET;
        row.NextHop.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(r.hop.octets());
        row.Metric = r.metric;
        row.Protocol = MIB_IPPROTO_NETMGMT;
        if add { CreateIpForwardEntry2(&row) } else { DeleteIpForwardEntry2(&row) }
    }
}

/// Routes that are currently removed, one `interface gateway metric` per line, so the next
/// start can restore them if this process ends unexpectedly.
fn removed_file() -> PathBuf {
    crate::logfile::path().with_file_name("removed-routes.txt")
}

fn save_removed(routes: &[Route]) -> std::io::Result<()> {
    if routes.is_empty() {
        return std::fs::remove_file(removed_file());
    }
    std::fs::write(removed_file(), routes.iter().map(|r| format!("{} {} {}\n", r.iface, r.hop, r.metric)).collect::<String>())
}

fn parse_removed(text: &str) -> Vec<Route> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some(Route {
                iface: f.next()?.parse().ok()?,
                dest: Ipv4Addr::UNSPECIFIED,
                len: 0,
                hop: f.next()?.parse().ok()?,
                metric: f.next()?.parse().ok()?,
            })
        })
        .collect()
}

/// Add a route to the removed ones, replacing those the adapter no longer had.
fn record(removed: &mut Vec<Route>, routes: &[Route], route: Route) {
    removed.retain(|r| r.iface != route.iface || routes.contains(r));
    if !removed.contains(&route) {
        removed.push(route);
    }
}

/// While forcing is on, removes the default routes of network cards, for programs that choose
/// a network card over a virtual adapter regardless of metrics. Local subnets stay reachable.
/// Routes that cannot be restored yet are kept for the next call or the next start.
pub struct ForcedRouting {
    removed: Vec<Route>,
}

impl ForcedRouting {
    /// Starts with the routes left removed by a process that ended unexpectedly.
    pub fn load() -> ForcedRouting {
        let text = std::fs::read_to_string(removed_file()).unwrap_or_default();
        ForcedRouting { removed: parse_removed(&text) }
    }

    /// Whether any routes are still removed.
    pub fn is_pending(&self) -> bool {
        !self.removed.is_empty()
    }

    /// Force traffic through the given adapter, or restore the routes if there is none or it has
    /// no default route. Called repeatedly to follow changes made by DHCP and new networks.
    pub fn apply(&mut self, adapter: Option<u32>) {
        if adapter.is_none() && self.removed.is_empty() {
            return;
        }
        let Some(routes) = ipv4_routes() else { return };
        match adapter {
            Some(index) if routes.iter().any(|r| r.iface == index && r.is_gateway()) => self.remove(&routes, index),
            _ => self.restore(&routes),
        }
    }

    fn remove(&mut self, routes: &[Route], index: u32) {
        for r in routes.iter().filter(|r| r.iface != index && r.is_gateway() && is_reachable(routes, r)) {
            if is_physical(r.iface) != Some(true) {
                continue;
            }
            record(&mut self.removed, routes, *r);
            if let Err(e) = save_removed(&self.removed) {
                log::warn!("could not save {}: {e}", removed_file().display());
                continue;
            }
            match change_route(r, false) {
                0 => log::info!("removed the internet route of interface {}", r.iface),
                e => log::warn!("could not remove the internet route of interface {} (error {e})", r.iface),
            }
        }
    }

    fn restore(&mut self, routes: &[Route]) {
        let before = self.removed.len();
        self.removed.retain(|r| {
            let replaced = routes.iter().any(|o| o.iface == r.iface && o.is_gateway() && is_reachable(routes, o));
            if replaced || is_physical(r.iface).is_none() {
                return false;
            }
            if !is_reachable(routes, r) {
                return true;
            }
            let e = change_route(r, true);
            if e == 0 {
                log::info!("restored the internet route of interface {}", r.iface);
            } else {
                log::warn!("could not restore the internet route of interface {} (error {e})", r.iface);
            }
            e != 0
        });
        if self.removed.len() != before
            && let Err(e) = save_removed(&self.removed)
        {
            log::warn!("could not update {}: {e}", removed_file().display());
        }
    }
}

impl Drop for ForcedRouting {
    fn drop(&mut self) {
        self.apply(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: u32 = 5;
    const OWN: u32 = 9;
    const ROUTER: [u8; 4] = [192, 0, 2, 1];

    fn route(iface: u32, dest: [u8; 4], len: u8, hop: [u8; 4]) -> Route {
        Route { iface, dest: dest.into(), len, hop: hop.into(), metric: 0 }
    }

    fn lan() -> Vec<Route> {
        vec![
            route(LAN, [0; 4], 0, ROUTER),
            route(LAN, [192, 0, 2, 0], 24, [0; 4]),
            route(LAN, [192, 0, 2, 10], 32, [0; 4]),
            route(OWN, [0; 4], 0, GATEWAY_IP.octets()),
        ]
    }

    #[test]
    fn gateways_must_be_on_an_attached_subnet() {
        let gateway = lan()[0];
        assert!(is_reachable(&lan(), &gateway));
        assert!(!is_reachable(&lan()[2..], &gateway));
        assert!(!is_reachable(&[route(LAN, [128, 0, 0, 0], 1, [198, 51, 100, 1])], &gateway));
    }

    #[test]
    fn a_new_gateway_replaces_the_recorded_one() {
        let (old, new) = (lan()[0], route(LAN, [0; 4], 0, [192, 0, 2, 254]));
        let mut removed = vec![old];
        record(&mut removed, &[new], new);
        assert_eq!(removed, [new]);
        record(&mut removed, &[old, new], old);
        assert_eq!(removed, [new, old]);
    }

    #[test]
    fn removed_routes_survive_a_restart() {
        assert_eq!(parse_removed("5 192.0.2.1 0\nbroken line\n"), [lan()[0]]);
    }
}
