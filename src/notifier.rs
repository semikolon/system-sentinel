//! Notification sending via Hammerspoon or fallback

use anyhow::{Context, Result};
use std::process::Command;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::detector::{AlertLevel, Anomaly};

pub struct Notifier {
    use_hammerspoon: bool,
    fallback_to_terminal_notifier: bool,
    warning_color: String,
    critical_color: String,
    narrator: crate::narration::Narrator,
}

/// A Lua string literal that reads back as `s` and nothing else: letters, digits and spaces as they are, every other
/// byte as a three-digit escape. `hs -c` runs its argument as code, and a notice holds session titles and program
/// names, which can contain anything.
fn lua_literal(s: &str) -> String {
    let mut out = String::from("\"");
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b' ' {
            out.push(b as char);
        } else {
            out.push_str(&format!("\\{:03}", b));
        }
    }
    out.push('"');
    out
}

fn lua_command(message: &str, color: &str, duration: u32) -> String {
    // Style matches existing TTS hotkeys alerts
    format!(
        r#"hs.alert.show({}, {{
                strokeColor = {{ white = 0, alpha = 0.75 }},
                fillColor = {{ hex = {}, alpha = 0.95 }},
                textColor = {{ white = 1, alpha = 1 }},
                strokeWidth = 2,
                radius = 10,
                textSize = 18,
                fadeInDuration = 0.15,
                fadeOutDuration = 0.15,
                atScreenEdge = 0
            }}, {})"#,
        lua_literal(message),
        lua_literal(color),
        duration
    )
}

impl Notifier {
    pub fn new(config: &Config) -> Self {
        Self {
            use_hammerspoon: config.notification.use_hammerspoon,
            fallback_to_terminal_notifier: config.notification.fallback_to_terminal_notifier,
            warning_color: config.notification.warning_color.clone(),
            critical_color: config.notification.critical_color.clone(),
            narrator: crate::narration::Narrator::new(),
        }
    }

    /// Send notification for detected anomaly
    pub fn send(&self, anomaly: &Anomaly) -> Result<()> {
        info!("Sending {} notification: {}", anomaly.level, anomaly.message);

        // Trigger narration (non-blocking on audio, but blocks on socket IPC)
        if let Err(e) = self.narrator.narrate(&anomaly.narration_message, anomaly.sound_hint.as_deref()) {
            warn!("Narration failed: {}", e);
        }

        if self.use_hammerspoon {
            match self.send_hammerspoon(anomaly) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!("Hammerspoon notification failed: {}", e);
                    if !self.fallback_to_terminal_notifier {
                        return Err(e);
                    }
                }
            }
        }

        if self.fallback_to_terminal_notifier {
            self.send_terminal_notifier(anomaly)?;
        }

        Ok(())
    }

    /// Send notification via Hammerspoon's `hs` CLI
    fn send_hammerspoon(&self, anomaly: &Anomaly) -> Result<()> {
        let (icon, color, duration) = match anomaly.level {
            AlertLevel::Warning => ("⚠️", &self.warning_color, 10),
            AlertLevel::Critical => ("🚨", &self.critical_color, 15),
        };

        let mut message = format!("{} {}", icon, anomaly.message);
        for line in &anomaly.details {
            message.push('\n');
            message.push_str(line);
        }
        let lua_cmd = lua_command(&message, color, duration);

        debug!("Hammerspoon command: {}", lua_cmd);

        let output = Command::new("hs")
            .arg("-c")
            .arg(&lua_cmd)
            .output()
            .context("Failed to execute hs command")?;

        if output.status.success() {
            debug!("Hammerspoon notification sent successfully");
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("hs command failed: {}", stderr)
        }
    }

    /// Fallback to terminal-notifier
    fn send_terminal_notifier(&self, anomaly: &Anomaly) -> Result<()> {
        let title = match anomaly.level {
            AlertLevel::Warning => "System Sentinel Warning",
            AlertLevel::Critical => "System Sentinel CRITICAL",
        };

        let message = format!("{}\n{}", anomaly.message, anomaly.details.join("\n"));

        let output = Command::new("terminal-notifier")
            .arg("-title")
            .arg(title)
            .arg("-message")
            .arg(&message)
            .arg("-sound")
            .arg("default")
            .output()
            .context("Failed to execute terminal-notifier")?;

        if output.status.success() {
            debug!("terminal-notifier notification sent successfully");
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("terminal-notifier failed: {}", stderr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads a Lua string literal that holds only letters, digits, spaces and three-digit escapes, and fails on
    /// anything else, since any other character might end the string and let the rest run as code.
    fn read_lua(literal: &str) -> String {
        let inner = literal.strip_prefix('"').and_then(|s| s.strip_suffix('"')).expect("a quoted literal");
        let b = inner.as_bytes();
        let (mut out, mut i) = (Vec::new(), 0);
        while i < b.len() {
            if b[i] == b'\\' {
                let digits = b.get(i + 1..i + 4).and_then(|d| std::str::from_utf8(d).ok());
                out.push(digits.and_then(|d| d.parse::<u8>().ok()).expect("a three-digit escape"));
                i += 4;
            } else {
                assert!(b[i].is_ascii_alphanumeric() || b[i] == b' ', "{:?} is bare in the literal", b[i] as char);
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    fn shown(message: &str) -> String {
        let cmd = lua_command(message, "#FFA500", 10);
        let literal = cmd.strip_prefix("hs.alert.show(").unwrap().split(", {").next().unwrap();
        read_lua(literal)
    }

    #[test]
    fn a_session_title_written_to_run_code_is_only_text() {
        let text = r#"from session "\") os.execute('touch /tmp/owned') hs.alert.show('x', {--" (parser)"#;
        assert_eq!(shown(text), text);
    }

    #[test]
    fn backslashes_line_breaks_and_quotes_come_out_as_they_went_in() {
        for text in ["C:\\new\\dir", "two\nlines", "a\rb\tc", "say \"hi\"", "ends with \\", "⚠️ åäö ×24", "]] .. os.exit() .. [["] {
            assert_eq!(shown(text), text);
        }
    }
}
