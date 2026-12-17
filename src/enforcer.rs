//! Enforcer: warns about, pauses and stops runaway jobs before the Mac runs out of memory (see "who may be
//! stopped" below; until 2026-12-11 it acted only on a list of named batch jobs).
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
    /// kern.memorystatus_level, the "System-wide memory free percentage" of memory_pressure -Q
    pub free_pct: u32,
    /// swap in use, bytes
    pub swap_used: u64,
    /// free bytes on the data volume (swap files live there)
    pub disk_free: u64,
    /// percent of the kernel's slots for compressed memory (vm.compressor.segment) in use; at 100 it panics
    pub slots_pct: u32,
    /// seconds since the enforcer started, for the swap-growth window
    pub t: u64,
}

const GB: u64 = 1 << 30;

/// The kernel keeps compressed memory in a fixed number of slots and panics when they are all taken, however much disk
/// is free (this Mac's panic log of 11 December: "100% of segments limit (BAD)"). Free memory and free disk don't show it.
const SLOTS_WARN_PCT: u32 = 65;
const SLOTS_STOP_PCT: u32 = 85;

/// Under this, a full disk is an emergency by itself. Between this and `min_disk_gb` it takes a second sign (memory
/// short, or swap growing): this Mac has sat under 10 GB for days at a time with nothing wrong.
const DISK_ALONE_GB: u64 = 5;
const DISK_LOW_FREE_PCT: u32 = 30;

// The alarm that is worth interrupting him for: not that a job is big, but that the Mac will soon be out of room.
// Room is free memory plus free disk, since swap files grow on that disk; both panics here came when neither was left.
const ROOM_WINDOW_S: u64 = 330;
const ROOM_MIN_HISTORY_S: u64 = 240;
const ROOM_MIN_LOSS_GB_PER_MIN: f64 = 1.0;
const ROOM_ALARM_MINUTES: f64 = 10.0;
const ROOM_RESERVE_GB: f64 = 2.0;
const ROOM_ALARM_EVERY_S: u64 = 30 * 60;

/// Minutes until memory and disk are used up at the pace of the last five minutes, when that is under
/// `ROOM_ALARM_MINUTES`. `history` is oldest first, at most `ROOM_WINDOW_S` long, and ends with the newest sample.
pub fn running_out(history: &[Sample], ram_gb: f64) -> Option<f64> {
    let (first, now) = (history.first()?, history.last()?);
    let secs = now.t.saturating_sub(first.t);
    if !(ROOM_MIN_HISTORY_S..=ROOM_WINDOW_S).contains(&secs) {
        return None;
    }
    let room = |s: &Sample| s.free_pct as f64 / 100.0 * ram_gb + (s.disk_free as f64 / GB as f64 - ROOM_RESERVE_GB).max(0.0);
    let per_min = (room(first) - room(now)) * 60.0 / secs as f64;
    // A download fills the disk without touching memory, and is not this.
    let eating = now.swap_used > first.swap_used + GB / 2 || first.free_pct > now.free_pct + 5;
    if per_min < ROOM_MIN_LOSS_GB_PER_MIN || !eating {
        return None;
    }
    Some(room(now) / per_min).filter(|left| *left < ROOM_ALARM_MINUTES)
}

/// What to tell him when the Mac is on its way to a panic, as (notice, spoken), or None.
pub fn room_warning(history: &[Sample], ram_gb: f64) -> Option<(String, String)> {
    let now = history.last()?;
    if let Some(left) = running_out(history, ram_gb) {
        let minutes = left.ceil().max(1.0);
        return Some((
            format!("At this pace memory and disk run out in about {:.0} min (memory {}% free, disk {:.1} GB free)", minutes, now.free_pct, now.disk_free as f64 / GB as f64),
            format!("Your Mac will run out of memory in about {:.0} minutes at this pace.", minutes),
        ));
    }
    if now.slots_pct >= SLOTS_WARN_PCT {
        return Some((
            format!("{}% of the slots for compressed memory are used; at 100% the Mac crashes, even with disk free. Close big apps, or restart", now.slots_pct),
            format!("Your Mac has used {} percent of its slots for compressed memory. At a hundred it crashes.", now.slots_pct),
        ));
    }
    None
}

/// Why the Mac is critically short, or None. `recent` is oldest first and ends with the newest sample.
pub fn decide(recent: &[Sample], cfg: &EnforcerConfig) -> Option<String> {
    let now = *recent.last()?;
    let prev = recent.len().checked_sub(2).map(|i| recent[i]);
    if now.disk_free < cfg.min_disk_gb * GB {
        let oldest = recent.iter().find(|s| now.t.saturating_sub(s.t) <= cfg.swap_window_seconds);
        let swapping = oldest.map_or(false, |o| now.swap_used > o.swap_used + GB);
        if now.disk_free < DISK_ALONE_GB * GB || now.free_pct < DISK_LOW_FREE_PCT || swapping {
            return Some(format!("disk has {:.1} GB free with memory {}% free (swap needs room; at 99 % full this Mac panicked)", now.disk_free as f64 / GB as f64, now.free_pct));
        }
    }
    if let Some(p) = prev {
        if now.slots_pct >= SLOTS_STOP_PCT && p.slots_pct >= SLOTS_STOP_PCT {
            return Some(format!("{}% of the slots for compressed memory are used (at 100% the Mac panics, with or without free disk)", now.slots_pct));
        }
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

// --- reading the Mac ---------------------------------------------------------------------------

// Read from the kernel directly, never by running a program: when memory is gone, starting a program is among the
// first things to hang. On 11 December the watcher, which then ran sysctl, memory_pressure and df for every reading,
// wrote nothing for the last five and a half minutes before the panic.

fn sysctl_into<T>(name: &str, out: &mut T) -> Option<usize> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut len = std::mem::size_of::<T>();
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), out as *mut T as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
    (rc == 0).then_some(len)
}

/// An integer sysctl, whichever width the kernel gives it.
fn sysctl_int(name: &str) -> Option<u64> {
    let mut v: u64 = 0;
    match sysctl_into(name, &mut v)? {
        4 => Some(v & 0xffff_ffff),
        8 => Some(v),
        _ => None,
    }
}

fn swap_used_bytes() -> Option<u64> {
    let mut x: libc::xsw_usage = unsafe { std::mem::zeroed() };
    sysctl_into("vm.swapusage", &mut x)?;
    Some(x.xsu_used)
}

fn disk_free_bytes() -> Option<u64> {
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c"/System/Volumes/Data".as_ptr(), &mut s) };
    (rc == 0).then(|| s.f_bavail * s.f_bsize as u64)
}

fn ram_gb() -> f64 {
    sysctl_int("hw.memsize").map_or(16.0, |b| b as f64 / GB as f64)
}

static READ_FAILED_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn sample(t: u64) -> Sample {
    let level = sysctl_int("kern.memorystatus_vm_pressure_level");
    let free_pct = sysctl_int("kern.memorystatus_level");
    let swap_used = swap_used_bytes();
    let disk_free = disk_free_bytes();
    let slots = match (sysctl_int("vm.compressor.segment.total"), sysctl_int("vm.compressor.segment.limit")) {
        (Some(used), Some(limit)) if limit > 0 => Some((used * 100 / limit) as u32),
        _ => None,
    };
    // A reading that fails would make the enforcer blind while looking calm. Say so once, loudly.
    if (level.is_none() || free_pct.is_none() || swap_used.is_none() || disk_free.is_none() || slots.is_none())
        && !READ_FAILED_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        error!("Enforcer cannot read the Mac: level {:?}, free {:?}, swap {:?}, disk {:?}, slots {:?}", level, free_pct, swap_used, disk_free, slots);
    }
    Sample {
        level: level.unwrap_or(1) as u32,
        free_pct: free_pct.unwrap_or(100) as u32,
        swap_used: swap_used.unwrap_or(0),
        disk_free: disk_free.unwrap_or(u64::MAX),
        slots_pct: slots.unwrap_or(0),
        t,
    }
}

// --- who may be stopped (2026-12-11) ------------------------------------------------------------
//
// Until 2026-12-11 only processes matching a list of named batch jobs could be stopped. That evening a search
// script from a Claude session (Python and rg, 22 GB together) filled memory and disk and the kernel panicked;
// the enforcer saw it nine minutes ahead and logged "no batch job to stop" 71 times. Now the kind decides:
// apps he uses and the system are never touched, Claude Code and Codex session processes only as a last resort,
// and everything else of his (anything a session, a terminal or an agent started) is a job.
// ~/dotfiles/docs/INCIDENT_REPORT_MAC_MINI_KERNEL_PANIC_2026_12_11.md

use crate::procs::{self, ProcInfo};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Protected,
    SessionRoot,
    Job,
}

/// Folders whose programs are apps he uses or the system: never stopped.
pub fn protected_roots(home: &str) -> Vec<String> {
    let mut v: Vec<String> = ["/Applications/", "/System/", "/usr/libexec/", "/usr/sbin/", "/sbin/", "/Library/Apple/"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.push(format!("{}/Applications/", home));
    v
}

pub fn classify(p: &ProcInfo, uid: u32, self_pid: i32, roots: &[String], never: &[String], args: Option<&str>) -> Kind {
    if p.pid <= 1 || p.uid != uid || p.pid == self_pid || p.path.is_empty() {
        return Kind::Protected;
    }
    if roots.iter().any(|r| p.path.starts_with(r.as_str())) {
        return Kind::Protected;
    }
    if never.iter().any(|k| p.path.contains(k.as_str()) || args.map_or(false, |a| a.contains(k.as_str()))) {
        return Kind::Protected;
    }
    if p.is_claude() || p.name() == "codex" {
        Kind::SessionRoot
    } else {
        Kind::Job
    }
}

/// The Claude Code session a process belongs to: (session title, project folder name, session id).
/// `claimed` gives the Claude Code pid a process's environment names, for a job whose shell has exited.
pub fn owning_session(pid: i32, map: &HashMap<i32, &ProcInfo>, sessions_dir: &std::path::Path, claimed: impl Fn(i32) -> Option<i32>) -> Option<(String, String, String)> {
    let is_claude = |a: &i32| map.get(a).map_or(false, |p| p.is_claude());
    let owner = procs::ancestry(pid, map).into_iter().find(is_claude).or_else(|| claimed(pid).filter(is_claude))?;
    let raw = std::fs::read_to_string(sessions_dir.join(format!("{}.json", owner))).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let title = v.get("name").and_then(|x| x.as_str()).unwrap_or("untitled").to_string();
    let cwd = v.get("cwd").and_then(|x| x.as_str()).unwrap_or("");
    let project = cwd.rsplit('/').next().unwrap_or("").to_string();
    let sid = v.get("sessionId").and_then(|x| x.as_str()).unwrap_or("").to_string();
    Some((title, project, sid))
}

/// Jobs a session announced in advance (~/.claude/hooks/hardware_busy.py, written by `hw-busy` and `memcap`): announcing
/// pid -> (what, by). His words, 2026-12-15: "also when something is using the GPU or CPU or memory intensely and it's
/// planned, I should be made aware always", and of this enforcer: "maybe this can be part of the system-sentinel or at
/// least work in tandem with it somehow". An announced job already shows a notice on his screen.
pub fn announced(dir: &std::path::Path) -> HashMap<i32, (String, String)> {
    let mut out = HashMap::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        if e.path().extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(e.path()) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        let Some(pid) = v.get("pid").and_then(|x| x.as_i64()) else { continue };
        let what = v.get("what").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let by = v.get("by").and_then(|x| x.as_str()).unwrap_or("hw-busy").to_string();
        out.insert(pid as i32, (what, by));
    }
    out
}

/// The announcement a process falls under: its own, or that of a process it descends from.
pub fn planned<'a>(pid: i32, map: &HashMap<i32, &ProcInfo>, ann: &'a HashMap<i32, (String, String)>) -> Option<&'a (String, String)> {
    procs::ancestry(pid, map).iter().find_map(|a| ann.get(a))
}

fn under_memcap(pid: i32, map: &HashMap<i32, &ProcInfo>) -> bool {
    procs::ancestry(pid, map).iter().skip(1).any(|a| map.get(a).map_or(false, |p| p.name() == "memcap"))
}

/// Footprint growth in bytes per minute over the samples kept (the last minute).
pub fn growth_per_min(samples: &VecDeque<(u64, u64)>) -> f64 {
    let (Some(first), Some(last)) = (samples.front(), samples.back()) else { return 0.0 };
    if last.0 <= first.0 {
        return 0.0;
    }
    (last.1 as f64 - first.1 as f64) / (last.0 - first.0) as f64 * 60.0
}

#[derive(Default)]
struct Watch {
    samples: VecDeque<(u64, u64)>,
    warned: bool,
    /// The job's size in GB when it was paused.
    paused_at: Option<f64>,
    /// A large session process has been mentioned once.
    said: bool,
}

/// How much more a job may grow after somebody has resumed it, before it is paused again.
const ROOM_AFTER_RESUME_GB: f64 = 2.0;

/// A job this large is paused even when it has stopped growing, unless its limit was raised above this.
const LARGE_ANYWAY_GB: f64 = 10.0;
/// With less than this much of the memory free, a job past its limit is paused even when it has stopped growing.
const SHORT_FREE_PCT: u32 = 25;

/// Why this job is to be paused now, or None. Being past its limit is not enough: a job that has loaded what it needs
/// and stopped growing, on a Mac with memory to spare, is left to do its work. A job that was paused and then resumed
/// gets to run until it has grown by `ROOM_AFTER_RESUME_GB` more.
fn why_pause(gb: f64, limit: f64, paused_at: Option<f64>, frozen: bool, growing: bool, free_pct: u32) -> Option<String> {
    if frozen || gb < limit || paused_at.map_or(false, |at| gb < at + ROOM_AFTER_RESUME_GB) {
        return None;
    }
    if growing {
        Some(format!("it is past {:.0} GB and still growing", limit))
    } else if free_pct < SHORT_FREE_PCT {
        Some(format!("it is past {:.0} GB and the Mac has only {}% of its memory free", limit, free_pct))
    } else if gb >= LARGE_ANYWAY_GB.max(limit) {
        Some(format!("{:.0} GB is too much of a 16 GB Mac for one job", gb))
    } else {
        None
    }
}

/// Has the job grown over the last quarter of a minute? One that has not been watched that long counts as growing.
pub fn still_growing(samples: &VecDeque<(u64, u64)>) -> bool {
    let Some(&(now, size)) = samples.back() else { return true };
    match samples.iter().rev().find(|(t, _)| now.saturating_sub(*t) >= 15) {
        Some(&(_, before)) => size.saturating_sub(before) >= GB / 5,
        None => true,
    }
}

/// The shell of the Claude Code command that is waiting for `job`, if one is. While it waits, the session that ran the
/// command can do nothing, not even read why its job was paused. Ending this shell gives the session its turn back and
/// leaves the job frozen with its work intact (tried 2026-12-17: the job finished after a `kill -CONT`).
pub fn waiting_shell(job: i32, map: &HashMap<i32, &ProcInfo>, args: impl Fn(i32) -> Option<String>) -> Option<i32> {
    let chain = procs::ancestry(job, map);
    let session = chain.iter().position(|a| map.get(a).map_or(false, |p| p.is_claude()))?;
    if session < 2 {
        return None; // the job is the session's own child: there is no shell in between
    }
    let shell = chain[session - 1];
    let is_shell = map.get(&shell).map_or(false, |p| matches!(p.name(), "zsh" | "bash" | "sh"));
    // Claude Code starts every command in a shell that sources one of its snapshot files; an MCP server's wrapper does not.
    let runs_a_command = args(shell).map_or(false, |a| a.contains("shell-snapshots/snapshot-"));
    (is_shell && runs_a_command).then_some(shell)
}

/// Per-job ceilings he raised on his word: ~/.local/state/system-sentinel/allow.json, {"<pid>": <GB>}.
fn allowances() -> HashMap<i32, f64> {
    let p = dirs::home_dir().unwrap_or_default().join(".local/state/system-sentinel/allow.json");
    let Ok(raw) = std::fs::read_to_string(p) else { return HashMap::new() };
    let Ok(v) = serde_json::from_str::<HashMap<String, f64>>(&raw) else { return HashMap::new() };
    v.into_iter().filter_map(|(k, g)| k.parse().ok().map(|p| (p, g))).collect()
}

pub fn allow(pid: i32, gb: f64) -> anyhow::Result<()> {
    let dir = dirs::home_dir().unwrap_or_default().join(".local/state/system-sentinel");
    std::fs::create_dir_all(&dir)?;
    let mut m: HashMap<String, f64> = allowances().into_iter().map(|(p, g)| (p.to_string(), g)).collect();
    m.retain(|k, _| k.parse::<i32>().map_or(false, |p| unsafe { libc::kill(p, 0) } == 0));
    m.insert(pid.to_string(), gb);
    std::fs::write(dir.join("allow.json"), serde_json::to_string_pretty(&m)?)?;
    Ok(())
}

/// The commands that resume and that stop a paused job. A pause freezes the job with everything below it.
fn pause_advice(tree: &[i32]) -> (String, String) {
    let pids = tree.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" ");
    (format!("kill -CONT {}", pids), format!("kill -KILL {}", pids))
}

fn signal_all(pids: &[i32], sig: i32) {
    for &p in pids {
        unsafe { libc::kill(p, sig) };
    }
}

/// Settings for a drill: only processes below `scope` count as jobs, pushes say "[drill]", and a paused job is
/// stopped on the next reading, to exercise the kill path too.
#[derive(Clone, Copy)]
pub struct Drill {
    pub scope: i32,
    pub max_seconds: u64,
}

struct Ctx {
    config: Arc<Config>,
    drill: Option<Drill>,
}

impl Ctx {
    /// Warn by overlay and voice on the Mac, and by phone only when `phone` is set: a job stopped at critical, or
    /// critical with nothing it may stop (his ruling 2026-12-11: "pushes from the sentinel shouldnt primarily go to
    /// my phone unless it's something very critical"). From a thread of its own: under memory pressure these can
    /// take seconds (2026-12-11: Hammerspoon timed out and terminal-notifier failed), and the loop must keep reading.
    fn notify(&self, level: AlertLevel, phone: bool, title: &str, body: &str, narration: &str) {
        let drill = self.drill.is_some();
        let title = if drill { format!("[drill] {}", title) } else { title.to_string() };
        let config = self.config.clone();
        let body = body.to_string();
        let narration = narration.to_string();
        let priority = match (drill, level) {
            (true, _) => "low",
            (false, AlertLevel::Critical) => "high",
            _ => "default",
        };
        std::thread::spawn(move || {
            if drill {
                info!("Drill notice (not sent): {}: {}", title, body);
                return;
            }
            let ntfy = dirs::home_dir().unwrap_or_default().join(".local/bin/ntfy-send");
            let ok = !phone || Command::new(&ntfy)
                .args([config.enforcer.ntfy_topic.as_str(), "--title", &title, "--priority", priority, "--icon", "🧠", &body])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                error!("Enforcer: phone push failed ({})", title);
            }
            let anomaly = Anomaly {
                anomaly_type: AnomalyType::HeavyJobStopped,
                level,
                message: format!("{}: {}", title, body),
                details: vec![],
                narration_message: narration,
                sound_hint: None,
            };
            if let Err(e) = Notifier::new(&config).send(&anomaly) {
                error!("Enforcer notification failed: {}", e);
            }
        });
    }
}

/// Leave a notice that stays until he has seen it: the status pill draws an amber ring around its dot while this
/// file exists, and a click on the pill shows the text and removes it (~/.hammerspoon/status_pill.lua).
fn mark_attention(text: &str) {
    let dir = dirs::home_dir().unwrap_or_default().join(".local/state/system-sentinel");
    let _ = std::fs::create_dir_all(&dir);
    let since = chrono::Local::now().format("%H:%M").to_string();
    let v = serde_json::json!({ "since": since, "text": text });
    let tmp = dir.join("attention.json.tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join("attention.json"));
    }
}

/// Tell the session that started the job, at its next turn (the per-turn flags hook shows and removes the file).
fn flag_session(sid: &str, text: &str) {
    if sid.is_empty() {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("/tmp/claude-verify-flag-{}.txt", sid)) {
        let _ = writeln!(f, "{}", text);
    }
}

fn describe(p: &ProcInfo, map: &HashMap<i32, &ProcInfo>, sessions: &std::path::Path) -> (String, String) {
    match owning_session(p.pid, map, sessions, procs::session_pid_from_env) {
        Some((title, project, sid)) => (format!("from session \"{}\" ({})", title, project), sid),
        None => (String::from("not from a Claude session"), String::new()),
    }
}

/// Print what the enforcer sees right now, without stopping anything.
pub fn selftest(config: &Config) {
    let cfg = &config.enforcer;
    let s = sample(0);
    println!("pressure level {} · memory {}% free · swap used {} · disk {} free", s.level, s.free_pct, gb(s.swap_used), gb(s.disk_free));
    println!("would act now: {:?}", decide(&[s, s], cfg));
    let uid = unsafe { libc::getuid() };
    let home = dirs::home_dir().unwrap_or_default().to_string_lossy().into_owned();
    let roots = protected_roots(&home);
    let all = procs::list(uid);
    let map = procs::by_pid(&all);
    let sessions = dirs::home_dir().unwrap_or_default().join(".claude/sessions");
    let mut big: Vec<&ProcInfo> = all.iter().filter(|p| p.uid == uid && p.footprint >= 300 << 20).collect();
    big.sort_by(|a, b| b.footprint.cmp(&a.footprint));
    println!("his processes over 300 MB, and what the enforcer may do to each:");
    for p in big {
        let args = procs::args(p.pid);
        let k = classify(p, uid, std::process::id() as i32, &roots, &cfg.never_kill_patterns, args.as_deref());
        let (from, _) = describe(p, &map, &sessions);
        println!("  {:>6} {:>8} {:?} {} {}", p.pid, gb(p.footprint), k, p.name(), if k == Kind::Protected { String::new() } else { from });
    }
}

fn gb(n: u64) -> String {
    format!("{:.1} GB", n as f64 / GB as f64)
}

const GIB: f64 = GB as f64;

pub async fn run_loop(config: Config, drill: Option<Drill>) {
    let cfg = config.enforcer.clone();
    if !cfg.enabled {
        info!("Enforcer disabled in config");
        return;
    }
    let ctx = Ctx { config: Arc::new(config), drill };
    let uid = unsafe { libc::getuid() };
    let self_pid = std::process::id() as i32;
    let home = dirs::home_dir().unwrap_or_default();
    let roots = protected_roots(&home.to_string_lossy());
    let sessions = home.join(".claude/sessions");
    let start = Instant::now();
    let mut recent: VecDeque<Sample> = VecDeque::new();
    let mut room: VecDeque<Sample> = VecDeque::new();
    let mut last_room_alarm: Option<Instant> = None;
    let ram_gb = ram_gb();
    let mut watches: HashMap<i32, Watch> = HashMap::new();
    let mut pending: Option<(Vec<i32>, Instant)> = None;
    let mut last_silent_alert: Option<Instant> = None;
    let mut last_log = Instant::now() - Duration::from_secs(cfg.log_every_seconds);
    let mut keep = crate::keepalive::KeepAlive::new(cfg.keep_running.clone());
    let mut cpu_watch = crate::cpu::CpuWatch::new(cfg.cpu_flag_percent, cfg.cpu_flag_seconds);
    let (warn_gb, ceiling_gb) = if drill.is_some() { (0.5, 1.0) } else { (cfg.warn_gb, cfg.ceiling_gb) };
    info!(
        "Enforcer armed: every {}s; speaks up when memory and disk have under 10 min left at the current pace, logs a job past {:.1} GB and growing, pauses one past {:.1} GB that is still growing, flags a session whose programs use {:.0} % CPU for {}s; at critical (memory <{}% free twice, pressure critical twice, compressor slots 85 % used twice, disk <5 GB or <{} GB with a second sign, or swap +{} GB in {}s) stops the largest job; apps and system never{}{}",
        cfg.interval_seconds, warn_gb, ceiling_gb, cfg.cpu_flag_percent, cfg.cpu_flag_seconds, cfg.min_free_pct, cfg.min_disk_gb, cfg.max_swap_growth_gb,
        cfg.swap_window_seconds, if cfg.dry_run { " (dry run)" } else { "" }, if drill.is_some() { " (DRILL)" } else { "" }
    );
    let mut tick = tokio::time::interval(Duration::from_secs(cfg.interval_seconds));
    loop {
        tick.tick().await;
        let t = start.elapsed().as_secs();
        if let Some(d) = drill {
            if t > d.max_seconds || unsafe { libc::kill(d.scope, 0) } != 0 {
                info!("Drill over after {} s", t);
                std::thread::sleep(Duration::from_secs(3)); // let the last push leave
                return;
            }
        }
        let s = sample(t);
        recent.push_back(s);
        while recent.len() > 2 && s.t.saturating_sub(recent.front().unwrap().t) > cfg.swap_window_seconds {
            recent.pop_front();
        }
        room.push_back(s);
        while room.len() > 1 && s.t.saturating_sub(room.front().unwrap().t) > ROOM_WINDOW_S {
            room.pop_front();
        }
        if last_log.elapsed().as_secs() >= cfg.log_every_seconds {
            info!("Enforcer reading: level {} · memory {}% free · swap {} · disk {} free · compressor slots {}% used", s.level, s.free_pct, gb(s.swap_used), gb(s.disk_free), s.slots_pct);
            last_log = Instant::now();
        }
        // A job asked to stop five seconds ago that is still running gets SIGKILL.
        if let Some((pids, when)) = &pending {
            if pids.iter().any(|&p| unsafe { libc::kill(p, 0) } == 0) {
                if when.elapsed() >= Duration::from_secs(5) {
                    warn!("Enforcer: {:?} ignored SIGTERM, sending SIGKILL", pids);
                    signal_all(pids, libc::SIGKILL);
                    pending = None;
                }
                continue;
            }
            pending = None;
        }

        let all = procs::list(uid);
        let map = procs::by_pid(&all);
        if drill.is_none() && last_room_alarm.map_or(true, |i| i.elapsed() >= Duration::from_secs(ROOM_ALARM_EVERY_S)) {
            if let Some((what, spoken)) = room_warning(room.make_contiguous(), ram_gb) {
                last_room_alarm = Some(Instant::now());
                let mut top: Vec<&ProcInfo> = all.iter().filter(|p| p.uid == uid).collect();
                top.sort_by(|a, b| b.footprint.cmp(&a.footprint));
                let names: Vec<String> = top.iter().take(3).map(|p| format!("{} {:.1} GB", p.name(), p.footprint as f64 / GIB)).collect();
                let body = format!("{}. Largest: {}", what, names.join(", "));
                warn!("Enforcer: running out of room: {}", body);
                mark_attention(&format!("running out of room: {}", body));
                ctx.notify(AlertLevel::Critical, true, "Mac running out of room", &body, &spoken);
            }
        }
        if drill.is_none() {
            keep.check(&all, t, |app| ctx.notify(AlertLevel::Warning, false, "App restarted", &format!("{} had stopped; started it again", app), &format!("{} had stopped, so I started it again.", app)));
        }
        let kind_of = |p: &ProcInfo| -> Kind {
            if let Some(d) = drill {
                let chain = procs::ancestry(p.pid, &map);
                return if p.pid != d.scope && chain.contains(&d.scope) && p.uid == uid { Kind::Job } else { Kind::Protected };
            }
            let args = if p.footprint >= 512 << 20 && p.uid == uid { procs::args(p.pid) } else { None };
            classify(p, uid, self_pid, &roots, &cfg.never_kill_patterns, args.as_deref())
        };
        let mut kinds: HashMap<i32, Kind> = HashMap::new();
        for p in all.iter().filter(|p| p.uid == uid && p.footprint >= 256 << 20) {
            kinds.insert(p.pid, kind_of(p));
        }
        watches.retain(|pid, _| map.contains_key(pid));
        let allow = allowances();
        let ann = announced(std::path::Path::new("/tmp/claude-hardware-busy"));
        if drill.is_none() {
            // Cores instead of memory, and a flag only: see cpu.rs.
            let live = crate::cpu::sessions(&sessions, &map);
            for f in cpu_watch.tick(crate::cpu::now_ns(), &all, &live, |pid| planned(pid, &map, &ann).is_some(), crate::cpu::times, procs::session_pid_from_env) {
                let (title, body, spoken) = f.notice();
                warn!("Enforcer: {}: {}", title, body);
                ctx.notify(AlertLevel::Warning, false, &title, &body, &spoken);
            }
        }

        for p in all.iter() {
            let Some(&k) = kinds.get(&p.pid) else { continue };
            if k == Kind::Protected {
                continue;
            }
            let w = watches.entry(p.pid).or_default();
            w.samples.push_back((t, p.footprint));
            while w.samples.len() > 2 && t.saturating_sub(w.samples.front().unwrap().0) > 60 {
                w.samples.pop_front();
            }
            let fp = p.footprint as f64 / GIB;
            let rate = growth_per_min(&w.samples) / GIB;
            let ceiling = allow.get(&p.pid).copied().unwrap_or(ceiling_gb);
            let (from, sid) = describe(p, &map, &sessions);
            let plan = planned(p.pid, &map, &ann);
            let tag = match plan {
                Some((what, _)) => format!("planned: {}", what),
                None => "not announced in advance".to_string(),
            };

            if fp >= warn_gb && rate > 0.2 && !w.warned {
                // Logged and not announced: most jobs that cross this line finish with room to spare. A job is announced
                // when it is paused, and the Mac when it is running out of room.
                w.warned = true;
                warn!("Enforcer: {} (pid {}) {:.1} GB, +{:.1} GB/min, {}, {}", p.name(), p.pid, fp, rate, from, tag);
            }
            let own_budget = under_memcap(p.pid, &map) || plan.map_or(false, |(_, by)| by == "memcap");
            let why = if k == Kind::Job && !own_budget { why_pause(fp, ceiling, w.paused_at, p.stopped, still_growing(&w.samples), s.free_pct) } else { None };
            if let Some(why) = why {
                w.paused_at = Some(fp);
                let tree = procs::subtree(p.pid, &all);
                let msg = format!("Paused {} (pid {}) at {:.1} GB because {}, {}, {}", p.name(), p.pid, fp, why, from, tag);
                if cfg.dry_run {
                    warn!("Enforcer (dry run) would have: {}", msg);
                    continue;
                }
                error!("Enforcer: {} (and {} below it)", msg, tree.len() - 1);
                signal_all(&tree, libc::SIGSTOP);
                let (resume, stop) = pause_advice(&tree);
                if drill.is_none() {
                    mark_attention(&format!("paused {} at {:.1} GB because {}, {}, {}. Resume: {}; stop: {}", p.name(), fp, why, from, tag, resume, stop));
                }
                let shell = if sid.is_empty() { None } else { waiting_shell(p.pid, &map, procs::args) };
                let unstuck = if shell.is_some() { " Your command was waiting for it, so I ended the command to let you read this; nothing after the job in that command has run." } else { "" };
                // The message is left before the shell is ended: the session reads it the moment its command returns.
                flag_session(&sid, &format!("system-sentinel paused your {} (pid {}) and everything it started: it held {:.1} GB (changing {:+.1} GB/min) and {}.{} Its work so far is intact, and this is yours to decide. If it is a leak or a mistake: `{}`. If it really needs the memory: `system-sentinel --allow {} <GB>`, then `{}` (up to 10 GB on your own judgment; ask Fredrik before more). Left frozen, it holds its memory.", p.name(), p.pid, fp, rate, why, unstuck, stop, p.pid, resume));
                if let Some(shell) = shell {
                    info!("Enforcer: ending the command that was waiting for pid {} (shell {}), so its session can act", p.pid, shell);
                    unsafe { libc::kill(shell, libc::SIGKILL) };
                }
                ctx.notify(AlertLevel::Critical, false, "Memory: job paused", &format!("{} at {:.1} GB because {}, {}, {}. Resume: {}", p.name(), fp, why, from, tag, resume), &format!("Memory guard. I paused {} at {:.0} gigabytes.", p.name(), fp));
            } else if k == Kind::SessionRoot && fp >= ceiling && !w.said {
                w.said = true;
                ctx.notify(AlertLevel::Warning, false, "Memory: session large", &format!("{} session process at {:.1} GB, {}", p.name(), fp, from), "A Claude session is using a lot of memory.");
            }
        }

        // In a drill, a paused job goes on to the kill path at once.
        let drill_kill = drill.is_some() && all.iter().any(|p| p.stopped && kinds.get(&p.pid) == Some(&Kind::Job));
        let reason = if drill_kill { Some("drill: exercising the stop".to_string()) } else { decide(recent.make_contiguous(), &cfg) };
        let Some(reason) = reason else { continue };

        let mut jobs: Vec<&ProcInfo> = all.iter().filter(|p| kinds.get(&p.pid) == Some(&Kind::Job) && p.footprint >= cfg.min_footprint_mb << 20).collect();
        if drill_kill {
            jobs.retain(|p| p.stopped);
        }
        jobs.sort_by(|a, b| b.footprint.cmp(&a.footprint));
        let target = jobs.first().copied().or_else(|| {
            let mut roots: Vec<&ProcInfo> = all.iter().filter(|p| kinds.get(&p.pid) == Some(&Kind::SessionRoot) && p.footprint as f64 / GIB >= cfg.session_root_last_resort_gb).collect();
            roots.sort_by(|a, b| b.footprint.cmp(&a.footprint));
            roots.first().copied()
        });
        let Some(target) = target else {
            warn!("Enforcer: Mac critically short ({}) and nothing it may stop", reason);
            if last_silent_alert.map_or(true, |i| i.elapsed() >= Duration::from_secs(cfg.silent_alert_minutes * 60)) {
                last_silent_alert = Some(Instant::now());
                if drill.is_none() {
                    mark_attention(&format!("memory critical ({}) and nothing it may stop", reason));
                }
                let mut top: Vec<&ProcInfo> = all.iter().filter(|p| p.uid == uid).collect();
                top.sort_by(|a, b| b.footprint.cmp(&a.footprint));
                let names: Vec<String> = top.iter().take(3).map(|p| format!("{} {:.1} GB", p.name(), p.footprint as f64 / GIB)).collect();
                ctx.notify(AlertLevel::Critical, true, "Memory critical", &format!("{}. Largest: {}. Nothing I may stop; close something.", reason, names.join(", ")), "Memory is critical, and nothing I may stop is large. Please close something.");
            }
            continue;
        };
        let tree = procs::subtree(target.pid, &all);
        let (from, sid) = describe(target, &map, &sessions);
        let msg = format!("Stopped {} (pid {}, {}), {}: {}", target.name(), target.pid, gb(target.footprint), from, reason);
        if cfg.dry_run {
            warn!("Enforcer (dry run) would have: {}", msg);
            continue;
        }
        error!("Enforcer: {} (and {} below it)", msg, tree.len() - 1);
        signal_all(&tree, libc::SIGTERM);
        signal_all(&tree, libc::SIGCONT); // a paused process gets its SIGTERM only once it runs again
        pending = Some((tree, Instant::now()));
        if drill.is_none() {
            mark_attention(&format!("stopped {} ({}), {}: {}", target.name(), gb(target.footprint), from, reason));
        }
        ctx.notify(AlertLevel::Critical, true, "Memory: job stopped", &format!("{} ({}), {}: {}", target.name(), gb(target.footprint), from, reason), &format!("Memory critical. I stopped {} to protect the Mac.", target.name().replace('_', " ")));
        flag_session(&sid, &format!("system-sentinel stopped your {} (pid {}, {}) because the Mac was critically short of memory: {}. Do not rerun it as it was: make it stream its output instead of holding it all.", target.name(), target.pid, gb(target.footprint), reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> EnforcerConfig {
        EnforcerConfig::default()
    }
    fn s(t: u64, level: u32, free: u32, swap_gb: f64, disk_gb: f64) -> Sample {
        Sample { level, free_pct: free, swap_used: (swap_gb * GB as f64) as u64, disk_free: (disk_gb * GB as f64) as u64, slots_pct: 0, t }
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
    fn a_low_disk_stops_a_job_only_with_a_second_sign() {
        assert_eq!(decide(&[s(0, 1, 60, 9.0, 8.0)], &cfg()), None);
        assert!(decide(&[s(0, 1, 25, 9.0, 8.0)], &cfg()).unwrap().contains("disk"));
        assert!(decide(&[s(0, 1, 60, 9.0, 8.5), s(60, 1, 58, 10.5, 8.0)], &cfg()).unwrap().contains("disk"));
        assert!(decide(&[s(0, 1, 60, 9.0, 4.0)], &cfg()).unwrap().contains("disk"));
    }

    // Readings from the sentinel log, five minutes apart.
    #[test]
    fn the_crash_night_sets_off_the_alarm() {
        let left = running_out(&[s(0, 2, 34, 9.3, 15.7), s(311, 4, 14, 20.9, 3.7)], 16.0).unwrap();
        assert!(left < 2.0, "{left}");
    }

    #[test]
    fn a_big_job_with_room_to_spare_sets_off_nothing() {
        // 13 December, while a job grew past 3 GB and then finished.
        assert_eq!(running_out(&[s(0, 2, 46, 10.6, 16.4), s(305, 2, 39, 11.9, 15.3)], 16.0), None);
        assert_eq!(running_out(&[s(0, 2, 39, 11.9, 15.3), s(305, 1, 55, 12.7, 14.3)], 16.0), None);
    }

    #[test]
    fn a_download_filling_the_disk_is_not_running_out() {
        assert_eq!(running_out(&[s(0, 1, 40, 9.0, 20.0), s(300, 1, 40, 9.0, 8.0)], 16.0), None);
    }

    #[test]
    fn a_minute_of_history_is_too_little_to_call_it() {
        assert_eq!(running_out(&[s(0, 2, 45, 9.0, 15.0), s(60, 2, 20, 12.0, 11.0)], 16.0), None);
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
    fn full_compressor_slots_warn_and_then_stop_a_job() {
        let at = |t, pct| Sample { slots_pct: pct, ..s(t, 2, 40, 9.0, 41.0) };
        assert_eq!(room_warning(&[at(0, 31)], 16.0), None);
        assert!(room_warning(&[at(0, 70)], 16.0).unwrap().0.contains("70%"));
        assert_eq!(decide(&[at(0, 90)], &cfg()), None);
        assert!(decide(&[at(0, 90), at(5, 91)], &cfg()).unwrap().contains("slots"));
    }

    #[test]
    fn the_mac_is_read_from_the_kernel() {
        let now = sample(0);
        assert!((1..=100).contains(&now.free_pct) && [1, 2, 4].contains(&now.level), "{now:?}");
        assert!(now.disk_free > 0 && now.disk_free < u64::MAX && (1..100).contains(&now.slots_pct), "{now:?}");
    }

    // The readings of 2026-12-11 (sentinel log, local time): 20:59:28 and 21:04:38.
    #[test]
    fn incident_readings_trip_the_enforcer() {
        let before = s(0, 2, 34, 9.3, 15.7);
        let during = s(310, 4, 14, 20.9, 3.7);
        assert_eq!(decide(&[before], &cfg()), None);
        assert!(decide(&[before, during], &cfg()).unwrap().contains("disk"));
    }

    fn p(pid: i32, ppid: i32, path: &str, gb: f64) -> ProcInfo {
        ProcInfo { pid, ppid, uid: 501, path: path.into(), footprint: (gb * GB as f64) as u64, stopped: false }
    }

    // Paths copied from this Mac on 2026-12-11 (ps -o comm, the Claude Code session of this evening, and the
    // culprit's interpreter as `readlink -f` gave it).
    fn tree() -> Vec<ProcInfo> {
        vec![
            p(7767, 1, "/Applications/Claude.app/Contents/MacOS/Claude", 0.6),
            p(98918, 7767, "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer)", 2.7),
            p(12371, 7767, "/Applications/Claude.app/Contents/Helpers/disclaimer", 0.01),
            p(12372, 12371, "/Users/fredrikbranstrom/Library/Application Support/Claude/claude-code-fixed/b/claude.app/Contents/MacOS/claude", 0.4),
            p(20000, 12372, "/bin/zsh", 0.01),
            p(21312, 20000, "/opt/homebrew/Cellar/python@3.14/3.14.5/Frameworks/Python.framework/Versions/3.14/Resources/Python.app/Contents/MacOS/Python", 19.6),
            p(21313, 21312, "/opt/homebrew/bin/rg", 2.8),
            p(47577, 1, "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", 0.4),
            p(47784, 47577, "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/1/Helpers/Google Chrome Helper (Renderer).app/Contents/MacOS/Google Chrome Helper (Renderer)", 1.3),
            p(36671, 1, "/Users/fredrikbranstrom/.claude/hooks/.venv/bin/python3.12", 1.1),
            ProcInfo { pid: 411, ppid: 1, uid: 88, path: "/System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer".into(), footprint: 0, stopped: false },
        ]
    }

    fn kind(procs: &[ProcInfo], pid: i32) -> Kind {
        let roots = protected_roots("/Users/fredrikbranstrom");
        let never = vec!["http_server.py".to_string(), "system-sentinel".to_string()];
        classify(procs.iter().find(|x| x.pid == pid).unwrap(), 501, 1, &roots, &never, None)
    }

    #[test]
    fn the_culprit_is_a_job_and_apps_are_not() {
        let t = tree();
        assert_eq!(kind(&t, 21312), Kind::Job); // Python.app, but outside the app folders
        assert_eq!(kind(&t, 21313), Kind::Job);
        assert_eq!(kind(&t, 36671), Kind::Job); // a daemon of his: launchd restarts it
        assert_eq!(kind(&t, 12372), Kind::SessionRoot);
        for pid in [7767, 98918, 12371, 47577, 47784, 411] {
            assert_eq!(kind(&t, pid), Kind::Protected, "pid {}", pid);
        }
    }

    #[test]
    fn a_terminal_session_is_a_session_and_not_a_job() {
        // What ~/.local/bin/claude resolves to on this Mac, 2026-12-16: the program is named by its version.
        let mut t = tree();
        t.push(p(30000, 1, "/Users/fredrikbranstrom/.local/share/claude/versions/2.1.263", 7.0));
        t.push(p(30001, 30000, "/opt/homebrew/bin/rg", 0.4));
        t.push(p(30002, 1, "/Users/fredrikbranstrom/Projects/claude/versions/big-job", 7.0));
        assert_eq!(kind(&t, 30000), Kind::SessionRoot);
        assert_eq!(kind(&t, 30001), Kind::Job);
        assert_eq!(kind(&t, 30002), Kind::Job); // a folder that only happens to be called claude/versions
        let map = procs::by_pid(&t);
        let dir = std::env::temp_dir().join(format!("sentinel-term-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("30000.json"), r#"{"pid":30000,"sessionId":"77aa","cwd":"/Users/fredrikbranstrom/Projects/parser","name":"Fix the parser"}"#).unwrap();
        assert_eq!(owning_session(30001, &map, &dir, |_| None), Some(("Fix the parser".into(), "parser".into(), "77aa".into())));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_job_left_behind_is_still_named_with_its_session() {
        let mut t = tree();
        t.push(p(40000, 1, "/opt/homebrew/bin/rg", 7.0));
        let map = procs::by_pid(&t);
        let dir = std::env::temp_dir().join(format!("sentinel-left-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("12372.json"), r#"{"pid":12372,"sessionId":"77aa","cwd":"/Users/fredrikbranstrom/Projects/parser","name":"Fix the parser"}"#).unwrap();
        std::fs::write(dir.join("7767.json"), r#"{"pid":7767,"sessionId":"88bb","cwd":"/tmp/x","name":"not a session"}"#).unwrap();
        assert_eq!(owning_session(40000, &map, &dir, |_| Some(12372)), Some(("Fix the parser".into(), "parser".into(), "77aa".into())));
        assert_eq!(owning_session(40000, &map, &dir, |_| Some(7767)), None); // that number is not a Claude Code process today
        assert_eq!(owning_session(40000, &map, &dir, |_| None), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_advice_for_a_paused_job_reaches_its_children() {
        use std::io::BufRead;
        let mut sh = Command::new("/bin/bash").args(["-c", "sleep 60 & echo $!; wait"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(sh.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let tree = [sh.id() as i32, line.trim().parse::<i32>().unwrap()];
        let uid = unsafe { libc::getuid() };
        let frozen = |pid: i32| procs::list(uid).iter().any(|p| p.pid == pid && p.stopped);
        let settle = || std::thread::sleep(Duration::from_millis(500));
        let run_advice = |cmd: &str| {
            Command::new("/bin/sh").args(["-c", cmd]).status().unwrap();
            settle();
        };
        let (resume, stop) = pause_advice(&tree);
        signal_all(&tree, libc::SIGSTOP);
        settle();
        let was_frozen = frozen(tree[0]) && frozen(tree[1]);
        run_advice(&resume);
        let resumed = !frozen(tree[0]) && !frozen(tree[1]);
        signal_all(&tree, libc::SIGSTOP);
        settle();
        run_advice(&stop);
        let _ = sh.try_wait();
        let child_left = frozen(tree[1]);
        signal_all(&tree, libc::SIGKILL); // whatever happened, leave nothing behind
        let _ = sh.wait();
        assert!(was_frozen);
        assert!(resumed, "`{resume}` left part of the job frozen");
        assert!(!child_left, "`{stop}` left the job's child frozen");
    }

    #[test]
    fn a_job_is_paused_for_a_reason_and_not_for_its_size_alone() {
        let why = |gb, growing, free| why_pause(gb, 6.0, None, false, growing, free);
        assert_eq!(why(5.9, true, 40), None);
        // 2026-12-17: a leaking replay, 6.1 GB and climbing 5.4 GB a minute
        assert!(why(6.1, true, 40).unwrap().contains("still growing"));
        assert_eq!(why(7.0, false, 45), None, "it loaded what it needs, stopped growing, and there is room");
        assert!(why(7.0, false, 18).unwrap().contains("18% of its memory free"));
        assert!(why(10.5, false, 45).unwrap().contains("too much of a 16 GB Mac"));
        assert_eq!(why_pause(7.0, 6.0, None, true, true, 10), None, "already frozen");
    }

    #[test]
    fn a_resumed_job_is_paused_again_if_it_keeps_growing() {
        assert_eq!(why_pause(6.4, 6.0, Some(6.1), false, true, 40), None, "just resumed: it gets to run");
        assert!(why_pause(8.2, 6.0, Some(6.1), false, true, 40).is_some(), "2 GB bigger: the limit still means something");
        assert_eq!(why_pause(8.2, 12.0, Some(6.1), false, true, 40), None, "a raised limit holds");
    }

    #[test]
    fn growing_is_read_from_the_last_quarter_minute() {
        let at = |points: &[(u64, f64)]| still_growing(&points.iter().map(|(t, gb)| (*t, (gb * GB as f64) as u64)).collect());
        assert!(at(&[(0, 5.0), (15, 6.0)]));
        assert!(!at(&[(0, 3.0), (5, 6.9), (10, 7.0), (25, 7.05)]), "it grew fast earlier and has settled");
        assert!(at(&[(0, 6.5), (5, 6.5)]), "seen too briefly to call it settled");
    }

    #[test]
    fn the_command_waiting_for_a_job_is_found() {
        let t = tree(); // claude 12372 > zsh 20000 > Python 21312 > rg 21313
        let map = procs::by_pid(&t);
        let tool = |pid: i32| Some(if pid == 20000 { "/bin/zsh -c source /Users/x/.claude/shell-snapshots/snapshot-zsh-1.sh && eval 'python3 job.py'" } else { "" }.to_string());
        assert_eq!(waiting_shell(21312, &map, tool), Some(20000));
        assert_eq!(waiting_shell(21313, &map, tool), Some(20000), "a grandchild of that shell too");
        assert_eq!(waiting_shell(20000, &map, tool), None, "nothing between it and its session");
        assert_eq!(waiting_shell(36671, &map, tool), None, "no session above it");
        let wrapper = |_: i32| Some("/bin/zsh /Users/x/.local/bin/some-mcp-server".to_string());
        assert_eq!(waiting_shell(21312, &map, wrapper), None, "a shell that is not a session's command is left alone");
    }

    #[test]
    fn never_kill_matches_arguments_too() {
        let t = tree();
        let roots = protected_roots("/Users/fredrikbranstrom");
        let never = vec!["http_server.py".to_string()];
        let k = classify(&t[9], 501, 1, &roots, &never, Some("python3 scripts/http_server.py --port 7895"));
        assert_eq!(k, Kind::Protected);
    }

    #[test]
    fn the_job_is_named_with_its_session_and_stopped_with_its_children() {
        let t = tree();
        let map = procs::by_pid(&t);
        let dir = std::env::temp_dir().join(format!("sentinel-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("12372.json"), r#"{"pid":12372,"sessionId":"3820def4","cwd":"/Users/fredrikbranstrom/Projects/mannaminne","name":"mannaminne: index messages typed mid-turn"}"#).unwrap();
        let s = owning_session(21313, &map, &dir, |_| None).unwrap();
        assert_eq!(s, ("mannaminne: index messages typed mid-turn".into(), "mannaminne".into(), "3820def4".into()));
        assert_eq!(owning_session(36671, &map, &dir, |_| None), None);
        assert_eq!(procs::subtree(21312, &t), vec![21312, 21313]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_job_below_an_announcement_is_planned() {
        let t = tree();
        let map = procs::by_pid(&t);
        let dir = std::env::temp_dir().join(format!("sentinel-ann-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("21312.json"), r#"{"pid":21312,"uses":"memory, CPU","what":"transcribing 40 recordings","by":"memcap","since":"15:40"}"#).unwrap();
        std::fs::write(dir.join("notes.txt"), "not an announcement").unwrap();
        let ann = announced(&dir);
        assert_eq!(planned(21313, &map, &ann), Some(&("transcribing 40 recordings".to_string(), "memcap".to_string())));
        assert_eq!(planned(36671, &map, &ann), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn growth_is_per_minute() {
        let mut v = VecDeque::new();
        v.push_back((0, 2 * GB));
        v.push_back((30, 5 * GB));
        assert!((growth_per_min(&v) / GB as f64 - 6.0).abs() < 0.01);
    }

    #[test]
    fn real_processes_read_in_process() {
        let me = std::process::id() as i32;
        let all = procs::list(unsafe { libc::getuid() });
        let mine = all.iter().find(|p| p.pid == me).expect("own process listed");
        assert!(mine.footprint > 0 && !mine.path.is_empty());
    }

}
