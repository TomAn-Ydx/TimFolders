#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

/// TEMP (drag-debug): append one line to /tmp/timfolders-drag.log; removed once the drag
/// modifier-key bug is found.
pub fn dbg_log(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("/tmp/timfolders-drag.log") {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let _ = writeln!(f, "[{ms}] {msg}");
    }
}

pub use linux::{
    current_platform, linux_platform, scroll_speed, set_busy_cursor, set_scroll_speed,
    set_window_icon,
};
