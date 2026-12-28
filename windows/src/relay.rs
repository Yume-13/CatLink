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

//! Turns packets from the virtual adapter into per-flow streams to the phone.

use crate::net::GATEWAY_IP;
use crate::proto::{self, KIND_DNS, KIND_ICMP, KIND_TCP, KIND_UDP};
use ipstack::{IpNumber, IpStack, IpStackConfig, IpStackStream, IpStackTcpStream, IpStackUdpStream, IpStackUnknownTransport, TcpConfig};
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering::Relaxed};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::sync::watch;
use tokio::task::JoinSet;

/// Time after which ipstack resets an unused TCP stream.
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a flow is kept for a PC app that has not closed its side.
const IDLE_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a flow is kept for the PC app after an error.
const ERROR_LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Shared {
    /// Local port of the adb forward, 0 while the phone is unavailable.
    pub port: AtomicU16,
    pub tcp_active: AtomicU64,
    pub udp_active: AtomicU64,
    pub bytes_up: AtomicU64,
    pub bytes_down: AtomicU64,
}

impl Shared {
    fn port(&self) -> Option<u16> {
        match self.port.load(Relaxed) {
            0 => None,
            p => Some(p),
        }
    }
}

struct Gauge<'a>(&'a AtomicU64);
impl<'a> Gauge<'a> {
    fn new(a: &'a AtomicU64) -> Self {
        a.fetch_add(1, Relaxed);
        Gauge(a)
    }
}
impl Drop for Gauge<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

/// Stream wrapper that counts bytes for the live statistics.
struct Counted<S> {
    inner: S,
    shared: Arc<Shared>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        self.shared.bytes_down.fetch_add(n as u64, Relaxed);
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            self.shared.bytes_up.fetch_add(n as u64, Relaxed);
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Traffic that only makes sense on a real LAN (discovery, broadcasts) is dropped
/// instead of being sent to the phone.
fn is_local_only(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            a.is_multicast()
                || a.is_broadcast()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_loopback()
                || (a.octets()[..3] == GATEWAY_IP.octets()[..3] && a.octets()[3] == 255)
        }
        IpAddr::V6(a) => a.is_multicast() || a.is_unspecified() || a.is_loopback() || a.is_unicast_link_local(),
    }
}

pub async fn run_stack<D>(device: D, mtu: u16, shared: Arc<Shared>) -> anyhow::Result<()>
where
    D: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut cfg = IpStackConfig::default();
    cfg.mtu(mtu)?;
    cfg.udp_timeout(Duration::from_secs(90));
    let mut tcp = TcpConfig::default();
    tcp.timeout = STREAM_TIMEOUT;
    cfg.with_tcp_config(tcp);
    let mut stack = IpStack::new(cfg, device);
    // Dropped with the stack, which ends the remaining flows.
    let mut flows = JoinSet::new();
    loop {
        let stream = tokio::select! {
            s = stack.accept() => s?,
            Some(_) = flows.join_next() => continue,
        };
        match stream {
            IpStackStream::Tcp(t) => {
                flows.spawn(handle_tcp(t, shared.clone()));
            }
            IpStackStream::Udp(u) => {
                flows.spawn(handle_udp(u, mtu, shared.clone()));
            }
            IpStackStream::UnknownTransport(u) => {
                if u.ip_protocol() == IpNumber::ICMP && u.dst_addr().is_ipv4() {
                    flows.spawn(handle_ping(u, shared.clone()));
                } else {
                    log::trace!("ignoring IP protocol {:?} to {}", u.ip_protocol(), u.dst_addr());
                }
            }
            IpStackStream::UnknownNetwork(_) => {}
        }
    }
}

async fn handle_tcp(t: IpStackTcpStream, shared: Arc<Shared>) {
    let dst = t.peer_addr();
    // DNS over TCP frames its messages like the phone link does.
    let kind = match dst.ip() == IpAddr::V4(GATEWAY_IP) {
        false => Some(KIND_TCP),
        true if dst.port() == 53 => Some(KIND_DNS),
        true => None,
    };
    let (Some(port), Some(kind), false) = (shared.port(), kind, is_local_only(dst.ip())) else {
        // A stream dropped before its handshake is done leaves the PC app without an answer.
        tokio::time::sleep(Duration::from_millis(100)).await;
        return;
    };
    let gauge = Gauge::new(&shared.tcp_active);
    let phone = match proto::open(port, kind, dst).await {
        Ok(s) => s,
        Err(e) => {
            log::debug!("tcp {dst}: {e}");
            return;
        }
    };
    log::debug!("tcp {} -> {dst} open", t.local_addr());
    let phone = Counted { inner: phone, shared: shared.clone() };
    let (pr, mut pw) = tokio::io::split(phone);
    let pc = PcStream(Arc::new(Mutex::new(t)));
    let mut tw = pc.clone();
    let mut pr = BufReader::with_capacity(64 * 1024, pr);
    let mut tr = BufReader::with_capacity(64 * 1024, pc.clone());
    let (up_ended, mut up_end) = watch::channel(false);
    let up = async {
        let r = tokio::io::copy_buf(&mut tr, &mut pw).await;
        let _ = pw.flush().await;
        up_ended.send_replace(true);
        r
    };
    // A PC-side FIN is not forwarded (adb streams have no half-close); receiving continues
    // until the server side finishes or falls silent.
    let down = async {
        let r = async {
            loop {
                let buf = tokio::select! {
                    r = pr.fill_buf() => r?,
                    _ = silence_after(&mut up_end) => return Err(io::ErrorKind::TimedOut.into()),
                };
                if buf.is_empty() {
                    return Ok::<_, io::Error>(());
                }
                tw.write_all(buf).await?;
                let n = buf.len();
                pr.consume(n);
            }
        }
        .await;
        // After an error the PC may not confirm the close.
        let limit = if r.is_ok() { Duration::MAX } else { ERROR_LIMIT };
        let _ = tokio::time::timeout(limit, tw.shutdown()).await;
        r
    };
    let flow = async {
        let (mut up, mut down) = (std::pin::pin!(up), std::pin::pin!(down));
        tokio::select! {
            r = &mut down => {
                log::debug!("tcp {dst}: server side done ({r:?})");
                drop(gauge);
                // The PC app may keep its side open after the server has closed.
                let limit = if r.is_ok() { IDLE_LIMIT } else { ERROR_LIMIT };
                tokio::time::timeout(limit, &mut up).await.unwrap_or(Ok(0))
            }
            r = &mut up => {
                log::debug!("tcp {dst}: PC side done ({r:?})");
                if pc.touch().await {
                    let _ = (&mut down).await;
                }
                drop(gauge);
                r
            }
        }
    };
    let up_result = tokio::select! {
        biased;
        _ = pc.keep_alive() => return,
        r = flow => r,
    };
    if up_result.is_err() {
        // The PC sent data after the phone's side closed.
        pc.reset().await;
    }
}

/// Completes when nothing has arrived for a while after the PC side ended.
async fn silence_after(up_end: &mut watch::Receiver<bool>) {
    let _ = up_end.wait_for(|ended| *ended).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
}

/// The PC's end of a TCP flow. ipstack resets a stream that is not read or written for
/// `STREAM_TIMEOUT`, so open flows are refreshed with an empty segment.
#[derive(Clone)]
struct PcStream(Arc<Mutex<IpStackTcpStream>>);

impl PcStream {
    async fn keep_alive(&self) {
        loop {
            tokio::time::sleep(STREAM_TIMEOUT / 3).await;
            self.touch().await;
        }
    }

    /// Sends an empty segment. Returns whether the connection still exists.
    async fn touch(&self) -> bool {
        poll_fn(|cx| {
            let r = Pin::new(&mut *self.0.lock().unwrap()).poll_write(cx, &[]);
            Poll::Ready(!matches!(r, Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::BrokenPipe))
        })
        .await
    }

    /// Let the stream time out, which sends a RST to the PC app.
    async fn reset(mut self) {
        tokio::time::sleep(STREAM_TIMEOUT + Duration::from_secs(1)).await;
        let mut buf = vec![0; 16 * 1024];
        while matches!(self.read(&mut buf).await, Ok(n) if n > 0) {}
    }
}

impl AsyncRead for PcStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_read(cx, buf)
    }
}

impl AsyncWrite for PcStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_shutdown(cx)
    }
}

/// Forwards datagrams, including empty ones, from the PC to the phone.
async fn udp_up<R, W>(mut from: R, mut to: W, shared: &Shared) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 65535];
    loop {
        let n = from.read(&mut buf).await?;
        proto::write_frame(&mut to, &buf[..n]).await?;
        shared.bytes_up.fetch_add(n as u64, Relaxed);
    }
}

async fn handle_udp(udp: IpStackUdpStream, mtu: u16, shared: Arc<Shared>) {
    let dst = udp.peer_addr();
    let Some(port) = shared.port() else {
        return;
    };
    if is_local_only(dst.ip()) {
        return;
    }
    let kind = if dst.ip() == IpAddr::V4(GATEWAY_IP) {
        if dst.port() != 53 {
            return;
        }
        KIND_DNS
    } else {
        KIND_UDP
    };
    let _g = Gauge::new(&shared.udp_active);
    log::trace!("udp {} -> {dst} new flow", udp.local_addr());
    let phone = match proto::open(port, kind, dst).await {
        Ok(s) => s,
        Err(e) => {
            log::debug!("udp {dst}: {e}");
            return;
        }
    };
    let (mut pr, pw) = phone.into_split();
    let (ur, mut uw) = tokio::io::split(udp);
    let up = udp_up(ur, pw, &shared);
    let down = async {
        let mut buf = Vec::new();
        while let Some(n) = proto::read_frame(&mut pr, &mut buf).await? {
            log::trace!("udp {dst}: {n} bytes down");
            // Longer datagrams are cut to the MTU; the TC bit makes DNS clients retry over TCP.
            if kind == KIND_DNS && n > usize::from(mtu) - 28 {
                buf[2] |= 2;
            }
            // One write == one datagram, so never use write_all here.
            let sent = uw.write(&buf[..n]).await?;
            if sent < n {
                log::debug!("udp {dst}: datagram cut from {n} to {sent} bytes");
            }
            shared.bytes_down.fetch_add(n as u64, Relaxed);
        }
        Ok::<_, io::Error>(())
    };
    // DNS flows are closed after 15 s; other UDP flows end on the stack's idle timeout.
    let limit = if kind == KIND_DNS { Duration::from_secs(15) } else { Duration::MAX };
    let flow = async {
        tokio::select! {
            r = up => log::trace!("udp {dst} up ended: {r:?}"),
            r = down => log::trace!("udp {dst} down ended: {r:?}"),
        }
    };
    let _ = tokio::time::timeout(limit, flow).await;
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in data.chunks(2) {
        let word = if chunk.len() == 2 { u16::from_be_bytes([chunk[0], chunk[1]]) } else { u16::from_be_bytes([chunk[0], 0]) };
        sum += word as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// ICMP echo: the phone sends a real ping (unprivileged ICMP socket) and reports
/// whether a reply came back; the echo reply to the PC is then generated locally.
async fn handle_ping(u: IpStackUnknownTransport, shared: Arc<Shared>) {
    let req = u.payload().to_vec();
    if req.len() < 8 || req[0] != 8 || req[1] != 0 {
        return;
    }
    let Some(port) = shared.port() else {
        return;
    };
    let dst = SocketAddr::new(u.dst_addr(), 0);
    if is_local_only(dst.ip()) {
        return;
    }
    let result = async {
        let mut s = proto::open(port, KIND_ICMP, dst).await?;
        proto::write_frame(&mut s, &req[8..]).await?;
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), proto::read_frame(&mut s, &mut buf))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }
    .await;
    if let Ok(Some(_)) = result {
        let mut reply = req;
        reply[0] = 0; // echo reply
        reply[2] = 0;
        reply[3] = 0;
        let c = checksum(&reply);
        reply[2..4].copy_from_slice(&c.to_be_bytes());
        let _ = u.send(reply);
    }
}
