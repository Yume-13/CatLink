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

//! Starts CatLink at sign-in through a Task Scheduler task. The task runs with the highest
//! available privileges, so no UAC prompt appears.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

const TASK_NAME: &str = "CatLink";

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn command_element(exe: &Path) -> String {
    format!("<Command>{}</Command>", escape(&exe.display().to_string()))
}

/// Task definition. The settings override Task Scheduler defaults: a 72-hour limit, no
/// running on battery power, and low priority.
fn task_xml(exe: &Path, args: &str, dir: &Path, account: &str) -> String {
    let account = escape(account);
    let command = command_element(exe);
    let args = escape(args);
    let dir = escape(&dir.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts CatLink at sign-in.</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{account}</UserId></LogonTrigger></Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{account}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author"><Exec>{command}<Arguments>{args}</Arguments><WorkingDirectory>{dir}</WorkingDirectory></Exec></Actions>
</Task>
"#
    )
}

fn from_utf16_file(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// Where Task Scheduler stores the definition; readable by administrators.
fn stored_task() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    root.join(r"System32\Tasks").join(TASK_NAME)
}

/// Whether the task exists and starts this copy of catlink.exe.
pub fn is_enabled() -> bool {
    let (Ok(exe), Ok(stored)) = (std::env::current_exe(), std::fs::read(stored_task())) else { return false };
    from_utf16_file(&stored).to_lowercase().contains(&command_element(&exe).to_lowercase())
}

fn schtasks(args: &[&str]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = Command::new("schtasks").args(args).creation_flags(CREATE_NO_WINDOW).output().context("running schtasks")?;
    if !out.status.success() {
        bail!("schtasks {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Create (or replace) the task, or delete it.
pub fn set_enabled(on: bool) -> Result<()> {
    if !on {
        return schtasks(&["/delete", "/tn", TASK_NAME, "/f"]);
    }
    let exe = std::env::current_exe()?;
    let dir = std::env::current_dir()?;
    let account = format!("{}\\{}", std::env::var("USERDOMAIN")?, std::env::var("USERNAME")?);
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(task_xml(&exe, &crate::elevate::current_args(), &dir, &account).encode_utf16().flat_map(u16::to_le_bytes));
    let file = crate::logfile::path().with_file_name("startup-task.xml");
    std::fs::write(&file, bytes).with_context(|| format!("writing {}", file.display()))?;
    let result = schtasks(&["/create", "/tn", TASK_NAME, "/xml", &file.display().to_string(), "/f"]);
    let _ = std::fs::remove_file(&file);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_escaped() {
        let xml = task_xml(Path::new(r"C:\Apps & Tools\catlink.exe"), "--adb \"C:\\R&D\\adb.exe\"", Path::new(r"C:\Apps & Tools"), r"PC\name");
        assert!(xml.contains(r"<Command>C:\Apps &amp; Tools\catlink.exe</Command>"));
        assert!(xml.contains(r#"<Arguments>--adb "C:\R&amp;D\adb.exe"</Arguments>"#));
        assert!(xml.contains(r"<WorkingDirectory>C:\Apps &amp; Tools</WorkingDirectory>"));
    }
}
