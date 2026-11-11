//! Enforcer: stops memory-heavy batch jobs before the Mac runs out of memory.
//!
//! Layer 3 of the heavy-job protection (~/dotfiles/docs/heavy_jobs_on_the_mac_guard_design_2026-11-11.md).
//! On 2026-11-11 a transcription job (mlx_whisper over a two-hour file, about 10 GB) made macOS pause Claude;
//! on 2026-04-25 a local LLM on this Mac ended in a kernel panic. macOS has no per-process memory limit and no
//! early killer, so this watches every few seconds and, when the Mac is critically short, stops the largest
//! process that matches the batch-job list. It never touches anything else: apps he uses are not on the list,
//! and a match must also hold at least `min_footprint_mb` of memory.

use std::collections::VecDeque;
use std::process::Command;
use std::time::{Duration, Instant};

use tracing::{error, info, warn};

use crate::config::{Config, EnforcerConfig};
use crate::detector::{AlertLevel, Anomaly, AnomalyType};
use crate::notifier::Notifier;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// kern.memorystatus_vm_pressure_level: 1 normal, 2 warning, 4 critical
    pub level: u32,
    /// memory_pressure -Q "System-wide memory free percentage"
    pub free_pct: u32,
    /// swap in use, bytes
    pub swap_used: u64,
    /// free bytes on the data volume (swap files live there)
    pub disk_free: u64,
    /// seconds since the enforcer started, for the swap-growth window
    pub t: u64,
}

const GB: u64 = 1 << 30;

/// Why the Mac is critically short, or None. `recent` is oldest first and ends with the newest sample.
pub fn decide(recent: &[Sample], cfg: &EnforcerConfig) -> Option<String> {
    let now = *recent.last()?;
    let prev = recent.len().checked_sub(2).map(|i| recent[i]);
    if now.disk_free < cfg.min_disk_gb * GB {
        return Some(format!("disk has {:.1} GB free (swap needs room; at 99 % full this Mac panicked)", now.disk_free as f64 / GB as f64));
    }
    if let Some(p) = prev {
        if now.level >= 4 && p.level >= 4 {
            return Some(format!("kernel memory pressure critical twice in a row, memory {}% free", now.free_pct));
        }
        if now.free_pct < cfg.min_free_pct && p.free_pct < cfg.min_free_pct {
            return Some(format!("memory {}% free twice in a row (under {}%)", now.free_pct, cfg.min_free_pct));
        }
    }
    let window: Vec<&Sample> = recent.iter().filter(|s| now.t.saturating_sub(s.t) <= cfg.swap_window_seconds).collect();
    if let Some(first) = window.first() {
        let grew = now.swap_used.saturating_sub(first.swap_used);
        if grew > cfg.max_swap_growth_gb * GB && now.free_pct < cfg.swap_growth_free_pct {
            return Some(format!(
                "swap grew {:.1} GB in {} s with memory {}% free",
                grew as f64 / GB as f64, now.t - first.t, now.free_pct
            ));
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: i32,
    pub command: String,
    pub footprint: u64,
}

/// Batch jobs that may be stopped, largest first.
pub fn candidates(procs: &[Proc], cfg: &EnforcerConfig) -> Vec<Proc> {
    let mut v: Vec<Proc> = procs
        .iter()
        .filter(|p| cfg.kill_patterns.iter().any(|k| p.command.contains(k.as_str())))
        .filter(|p| !cfg.never_kill_patterns.iter().any(|k| p.command.contains(k.as_str())))
        .filter(|p| p.footprint >= cfg.min_footprint_mb * 1024 * 1024)
        .cloned()
        .collect();
    v.sort_by(|a, b| b.footprint.cmp(&a.footprint));
    v
}

// --- reading the Mac ---------------------------------------------------------------------------

extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u8) -> i32;
}

/// Physical footprint (what Activity Monitor shows as Memory), counting GPU buffers on Apple Silicon.
pub fn footprint(pid: i32) -> u64 {
    let mut buf = [0u8; 512];
    // RUSAGE_INFO_V2 = 2; ri_phys_footprint sits at byte 72 (16-byte uuid + seven u64 fields before it)
    let rc = unsafe { proc_pid_rusage(pid, 2, buf.as_mut_ptr()) };
    if rc != 0 {
        return 0;
    }
    u64::from_le_bytes(buf[72..80].try_into().unwrap())
}

fn run(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd).args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

pub fn parse_free_pct(s: &str) -> Option<u32> {
    let i = s.find("free percentage:")?;
    s[i + 16..].trim().trim_end_matches(|c: char| !c.is_ascii_digit()).split('%').next()?.trim().parse().ok()
}

pub fn parse_swap_used(s: &str) -> Option<u64> {
    let i = s.find("used = ")?;
    let rest = &s[i + 7..];
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let unit = rest[num.len()..].chars().next()?;
    let v: f64 = num.parse().ok()?;
    let mult = match unit { 'K' => 1024.0, 'M' => 1024.0 * 1024.0, 'G' => GB as f64, _ => 1.0 };
    Some((v * mult) as u64)
}

pub fn parse_df_avail(s: &str) -> Option<u64> {
    let line = s.lines().nth(1)?;
    let kb: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024)
}

static READ_FAILED_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn sample(t: u64) -> Sample {
    let level = run("/usr/sbin/sysctl", &["-n", "kern.memorystatus_vm_pressure_level"]).trim().parse().ok();
    let free_pct = parse_free_pct(&run("/usr/bin/memory_pressure", &["-Q"]));
    let swap_used = parse_swap_used(&run("/usr/sbin/sysctl", &["-n", "vm.swapusage"]));
    let disk_free = parse_df_avail(&run("/bin/df", &["-k", "/System/Volumes/Data"]));
    // A reading that fails would make the enforcer blind while looking calm (2026-11-11: launchd's PATH lacked
    // /usr/sbin, so swap read as zero). Say so once, loudly.
    if (level.is_none() || free_pct.is_none() || swap_used.is_none() || disk_free.is_none())
        && !READ_FAILED_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        error!("Enforcer cannot read the Mac: level {:?}, free {:?}, swap {:?}, disk {:?}", level, free_pct, swap_used, disk_free);
    }
    Sample {
        level: level.unwrap_or(1),
        free_pct: free_pct.unwrap_or(100),
        swap_used: swap_used.unwrap_or(0),
        disk_free: disk_free.unwrap_or(u64::MAX),
        t,
    }
}

pub fn processes() -> Vec<Proc> {
    run("/bin/ps", &["-A", "-o", "pid=,command="])
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid, cmd) = l.split_once(' ')?;
            let pid: i32 = pid.parse().ok()?;
            Some(Proc { pid, command: cmd.trim().to_string(), footprint: 0 })
        })
        .collect()
}

fn alive(pid: i32) -> bool {
    Command::new("/bin/kill").args(["-0", &pid.to_string()]).status().map(|s| s.success()).unwrap_or(false)
}

fn gb(n: u64) -> String {
    format!("{:.1} GB", n as f64 / GB as f64)
}

/// Print what the enforcer sees right now, and what it would stop, without stopping anything.
pub fn selftest(config: &Config) {
    let cfg = &config.enforcer;
    let s = sample(0);
    println!(
        "pressure level {} · memory {}% free · swap used {} · disk {} free",
        s.level, s.free_pct, gb(s.swap_used), gb(s.disk_free)
    );
    println!("would act now: {:?}", decide(&[s, s], cfg));
    let mut procs = processes();
    for p in procs.iter_mut() {
        if cfg.kill_patterns.iter().any(|k| p.command.contains(k.as_str())) {
            p.footprint = footprint(p.pid);
        }
    }
    let c = candidates(&procs, cfg);
    println!("batch jobs it could stop ({}):", c.len());
    for p in c {
        println!("  {} {} {}", p.pid, gb(p.footprint), &p.command[..p.command.len().min(100)]);
    }
}

pub async fn run_loop(config: Config) {
    let cfg = config.enforcer.clone();
    if !cfg.enabled {
        info!("Enforcer disabled in config");
        return;
    }
    let notifier = Notifier::new(&config);
    let start = Instant::now();
    let mut recent: VecDeque<Sample> = VecDeque::new();
    let mut pending: Option<(i32, Instant)> = None;
    let mut last_log = Instant::now() - Duration::from_secs(cfg.log_every_seconds);
    info!(
        "Enforcer armed: every {}s, stops batch jobs over {} MB when memory <{}% free twice, pressure critical twice, disk <{} GB, or swap grows >{} GB in {}s{}",
        cfg.interval_seconds, cfg.min_footprint_mb, cfg.min_free_pct, cfg.min_disk_gb, cfg.max_swap_growth_gb,
        cfg.swap_window_seconds, if cfg.dry_run { " (dry run)" } else { "" }
    );
    let mut tick = tokio::time::interval(Duration::from_secs(cfg.interval_seconds));
    loop {
        tick.tick().await;
        let s = sample(start.elapsed().as_secs());
        recent.push_back(s);
        while recent.len() > 2 && s.t.saturating_sub(recent.front().unwrap().t) > cfg.swap_window_seconds {
            recent.pop_front();
        }
        if last_log.elapsed().as_secs() >= cfg.log_every_seconds {
            info!("Enforcer reading: level {} · memory {}% free · swap {} · disk {} free", s.level, s.free_pct, gb(s.swap_used), gb(s.disk_free));
            last_log = Instant::now();
        }
        // A job asked to stop five seconds ago that is still running gets SIGKILL.
        if let Some((pid, when)) = pending {
            if alive(pid) {
                if when.elapsed() >= Duration::from_secs(5) {
                    warn!("Enforcer: pid {} ignored SIGTERM, sending SIGKILL", pid);
                    let _ = Command::new("/bin/kill").args(["-KILL", &pid.to_string()]).status();
                    pending = None;
                }
                continue;
            }
            pending = None;
        }
        let Some(reason) = decide(recent.make_contiguous(), &cfg) else { continue };
        let mut procs = processes();
        for p in procs.iter_mut() {
            if cfg.kill_patterns.iter().any(|k| p.command.contains(k.as_str())) {
                p.footprint = footprint(p.pid);
            }
        }
        let Some(target) = candidates(&procs, &cfg).into_iter().next() else {
            warn!("Enforcer: Mac critically short ({}) but no batch job to stop", reason);
            continue;
        };
        let short = target.command.split_whitespace().next().unwrap_or("").rsplit('/').next().unwrap_or("").to_string();
        let msg = format!("Stopped {} (pid {}, {}): {}", short, target.pid, gb(target.footprint), reason);
        if cfg.dry_run {
            warn!("Enforcer (dry run) would have: {}", msg);
            continue;
        }
        error!("Enforcer: {}", msg);
        let _ = Command::new("/bin/kill").args(["-TERM", &target.pid.to_string()]).status();
        pending = Some((target.pid, Instant::now()));
        let anomaly = Anomaly {
            anomaly_type: AnomalyType::HeavyJobStopped,
            level: AlertLevel::Critical,
            message: msg.clone(),
            details: vec![target.command.chars().take(200).collect()],
            narration_message: format!("Memory critical. I stopped {} to protect the Mac.", short.replace('_', " ")),
            sound_hint: None,
        };
        if let Err(e) = notifier.send(&anomaly) {
            error!("Enforcer notification failed: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> EnforcerConfig {
        EnforcerConfig::default()
    }
    fn s(t: u64, level: u32, free: u32, swap_gb: f64, disk_gb: f64) -> Sample {
        Sample { level, free_pct: free, swap_used: (swap_gb * GB as f64) as u64, disk_free: (disk_gb * GB as f64) as u64, t }
    }

    #[test]
    fn calm_day_does_nothing() {
        // the readings of 2026-11-11 after the job was stopped: level 1, 60 % free, 9 GB swap, 28 GB disk
        let r = [s(0, 1, 63, 9.0, 28.5), s(5, 1, 60, 9.0, 28.5)];
        assert_eq!(decide(&r, &cfg()), None);
    }

    #[test]
    fn critical_pressure_needs_two_readings() {
        assert_eq!(decide(&[s(0, 1, 40, 9.0, 28.0), s(5, 4, 12, 9.0, 28.0)], &cfg()), None);
        assert!(decide(&[s(0, 4, 12, 9.0, 28.0), s(5, 4, 11, 9.0, 28.0)], &cfg()).unwrap().contains("critical"));
    }

    #[test]
    fn low_free_twice_acts() {
        assert!(decide(&[s(0, 2, 8, 9.0, 28.0), s(5, 2, 7, 9.0, 28.0)], &cfg()).unwrap().contains("7% free"));
    }

    #[test]
    fn low_disk_acts_at_once() {
        assert!(decide(&[s(0, 1, 60, 9.0, 8.0)], &cfg()).unwrap().contains("disk"));
    }

    #[test]
    fn swap_growth_with_low_memory_acts() {
        let r = [s(0, 1, 30, 8.0, 28.0), s(60, 2, 18, 10.0, 27.0), s(115, 2, 17, 11.5, 26.0)];
        assert!(decide(&r, &cfg()).unwrap().contains("swap grew"));
        // the same growth with plenty of memory free is the opportunistic swapping macOS always does
        let r2 = [s(0, 1, 70, 8.0, 28.0), s(115, 1, 65, 11.5, 26.0)];
        assert_eq!(decide(&r2, &cfg()), None);
    }

    #[test]
    fn candidates_are_batch_jobs_only_and_largest_first() {
        let mb = 1024 * 1024;
        let procs = vec![
            Proc { pid: 1, command: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into(), footprint: 5500 * mb },
            Proc { pid: 2, command: "/opt/homebrew/.../Python /Users/x/.local/bin/mlx_whisper long.mp3".into(), footprint: 10_000 * mb },
            Proc { pid: 3, command: "/Users/x/Projects/swhisper-work/.venv/bin/python3 scripts/http_server.py --port 7895".into(), footprint: 1200 * mb },
            Proc { pid: 4, command: "/usr/local/bin/llama-server -m model.gguf".into(), footprint: 3000 * mb },
            Proc { pid: 5, command: "python scripts/diarize.py a.wav out.json".into(), footprint: 300 * mb },
        ];
        let c: Vec<i32> = candidates(&procs, &cfg()).iter().map(|p| p.pid).collect();
        assert_eq!(c, vec![2, 4]);
    }

    #[test]
    fn parsers_read_real_output() {
        assert_eq!(parse_free_pct("System-wide memory free percentage: 63%\n"), Some(63));
        assert_eq!(parse_swap_used("total = 8192.00M  used = 7336.38M  free = 855.62M  (encrypted)"), Some((7336.38 * 1048576.0) as u64));
        let df = "Filesystem 1024-blocks Used Available Capacity iused ifree %iused Mounted on\n/dev/disk3s5 239362496 178000000 29884416 86% 2800000 300000000 1% /System/Volumes/Data\n";
        assert_eq!(parse_df_avail(df), Some(29884416 * 1024));
    }

    #[test]
    fn footprint_of_self_is_nonzero() {
        assert!(footprint(std::process::id() as i32) > 0);
    }
}
