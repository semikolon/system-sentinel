//! Apps that must keep running (Hammerspoon carries his hotkeys, Goodnight, the status pill and the Messenger
//! call panel). Added 2026-12-11 before the macOS 27 upgrade: Hammerspoon 1.1.1 aborts on macOS 27 when
//! Spotlight's overlay raises an exception inside an hs.webview (Hammerspoon issue #3900). An app missing for 15 s
//! is started again with `open -g -a`, at most three times in ten minutes; after that it is left down and said so.

use std::collections::{HashMap, VecDeque};
use std::process::Command;
use tracing::{error, warn};

use crate::procs::ProcInfo;

pub struct KeepAlive {
    apps: Vec<String>,
    missing_since: HashMap<String, u64>,
    starts: HashMap<String, VecDeque<u64>>,
    gave_up: HashMap<String, bool>,
}

/// Is the app's main executable among the processes?
pub fn running(app: &str, procs: &[ProcInfo]) -> bool {
    let needle = format!("/{}.app/Contents/MacOS/", app);
    procs.iter().any(|p| p.path.contains(&needle))
}

impl KeepAlive {
    pub fn new(apps: Vec<String>) -> Self {
        Self { apps, missing_since: HashMap::new(), starts: HashMap::new(), gave_up: HashMap::new() }
    }

    /// Call once per reading with the seconds since start. `said` reports a restart.
    pub fn check(&mut self, procs: &[ProcInfo], t: u64, mut said: impl FnMut(&str)) {
        if t < 60 {
            return; // at login the apps start by themselves
        }
        for app in self.apps.clone() {
            if running(&app, procs) {
                self.missing_since.remove(&app);
                continue;
            }
            let since = *self.missing_since.entry(app.clone()).or_insert(t);
            if t - since < 15 {
                continue;
            }
            let starts = self.starts.entry(app.clone()).or_default();
            while starts.front().map_or(false, |&s| t - s > 600) {
                starts.pop_front();
            }
            if starts.len() >= 3 {
                if !self.gave_up.get(&app).copied().unwrap_or(false) {
                    self.gave_up.insert(app.clone(), true);
                    error!("Keep-alive: {} stopped again after three restarts in ten minutes; leaving it down", app);
                }
                continue;
            }
            self.gave_up.insert(app.clone(), false);
            warn!("Keep-alive: {} not running for {} s; starting it", app, t - since);
            let _ = Command::new("/usr/bin/open").args(["-g", "-a", &app]).status();
            starts.push_back(t);
            self.missing_since.remove(&app);
            said(&app);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hs() -> ProcInfo {
        ProcInfo { pid: 9, ppid: 1, uid: 501, path: "/Applications/Hammerspoon.app/Contents/MacOS/Hammerspoon".into(), footprint: 0, stopped: false }
    }

    #[test]
    fn running_is_read_from_the_app_path() {
        assert!(running("Hammerspoon", &[hs()]));
        assert!(!running("Hammerspoon", &[]));
    }

    #[test]
    fn present_app_is_left_alone() {
        let mut k = KeepAlive::new(vec!["Hammerspoon".into()]);
        let mut n = 0;
        for t in (60..200).step_by(5) {
            k.check(&[hs()], t, |_| n += 1);
        }
        assert_eq!(n, 0);
    }
}
