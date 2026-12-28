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

//! Settings kept in `%LOCALAPPDATA%\CatLink\settings.txt` as `name=value` lines.

use std::path::PathBuf;

const FORCE_CATLINK: &str = "force_catlink";

fn path() -> PathBuf {
    crate::logfile::path().with_file_name("settings.txt")
}

/// Whether the default routes of network cards are removed while connected (default: no).
pub fn force_catlink() -> bool {
    std::fs::read_to_string(path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == FORCE_CATLINK)
        .is_some_and(|(_, v)| v.trim() == "on")
}

pub fn set_force_catlink(on: bool) {
    let text = format!("{FORCE_CATLINK}={}\n", if on { "on" } else { "off" });
    if let Err(e) = std::fs::write(path(), text) {
        log::warn!("could not save {}: {e}", path().display());
    }
}
