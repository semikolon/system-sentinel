//! User idle detection via macOS HIDIdleTime

use std::process::Command;
use tracing::debug;

/// Returns seconds since last user input (keyboard/mouse), or None if detection fails.
pub fn seconds_since_last_input() -> Option<u64> {
    let output = Command::new("ioreg")
        .args(["-c", "IOHIDSystem", "-d", "4"])
        .output()
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if line.contains("HIDIdleTime") {
            // Line format: "HIDIdleTime" = 1234567890 (nanoseconds)
            let value = line.split('=').nth(1)?.trim().parse::<u64>().ok()?;
            let secs = value / 1_000_000_000;
            debug!("User idle for {}s", secs);
            return Some(secs);
        }
    }
    None
}
