//! CPU flag: notices when the programs a Claude Code session started keep several cores busy for a minute.
//!
//! On 2026-12-14 a session started 24 busy Python loops on this Mac to imitate a strained machine, which strained the
//! real one. The `heavy-job-guard` hook stops such a load when the command's text shows it; a load started from inside
//! a script gets past it, so this reads what actually runs.
//! It only flags. Nothing here pauses or stops a process.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::procs::{self, ProcInfo};

/// What one process has used so far, in nanoseconds. `started` is on the same clock as [`now_ns`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Times {
    /// CPU time of the process itself, user and system.
    pub own: u64,
    /// CPU time of the children it has waited for. A program that starts and exits between two readings shows up
    /// only here.
    pub children: u64,
    pub started: u64,
}

#[allow(deprecated)] // libc points to the mach2 crate; one call does not earn a dependency
fn to_ns(ticks: u64) -> u64 {
    // The kernel counts in Mach ticks: 125/3 ns each on Apple Silicon, 1 ns on Intel.
    let tb = unsafe {
        let mut tb: libc::mach_timebase_info = std::mem::zeroed();
        libc::mach_timebase_info(&mut tb);
        tb
    };
    (ticks as u128 * tb.numer as u128 / tb.denom.max(1) as u128) as u64
}

pub fn now_ns() -> u64 {
    #[allow(deprecated)]
    to_ns(unsafe { libc::mach_absolute_time() })
}

pub fn times(pid: i32) -> Option<Times> {
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, &mut info as *mut _ as *mut libc::rusage_info_t) };
    if rc != 0 {
        return None;
    }
    Some(Times {
        own: to_ns(info.ri_user_time + info.ri_system_time),
        children: to_ns(info.ri_child_user_time + info.ri_child_system_time),
        started: to_ns(info.ri_proc_start_abstime),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub title: String,
    pub folder: String,
}

/// The running sessions, by the pid of their Claude Code process, from `~/.claude/sessions/<pid>.json`. A record
/// whose pid is gone, or now belongs to some other program, is stale.
pub fn sessions(dir: &Path, map: &HashMap<i32, &ProcInfo>) -> HashMap<i32, Session> {
    let mut out = HashMap::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(pid) = path.file_stem().and_then(|x| x.to_str()).and_then(|x| x.parse::<i32>().ok()) else { continue };
        if !map.get(&pid).map_or(false, |p| p.is_claude()) {
            continue;
        }
        // Claude Code rewrites the record as the session works; one caught half written still names a session.
        let v: serde_json::Value = std::fs::read_to_string(&path).ok().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default();
        let title = v.get("name").and_then(|x| x.as_str()).unwrap_or("untitled").to_string();
        let cwd = v.get("cwd").and_then(|x| x.as_str()).unwrap_or("");
        let folder = cwd.rsplit('/').next().unwrap_or("").to_string();
        out.insert(pid, Session { title, folder });
    }
    out
}

#[derive(Debug, Clone)]
pub struct Flag {
    pub session: Session,
    pub cores: f64,
    pub seconds: u64,
    /// Program name, how many of them were busy, the cores they used together. Busiest first.
    pub busiest: Vec<(String, usize, f64)>,
}

impl Flag {
    /// Title, body and spoken line.
    pub fn notice(&self) -> (String, String, String) {
        let busiest: Vec<String> = self
            .busiest
            .iter()
            .map(|(name, n, cores)| {
                let many = if *n > 1 { format!(" ×{}", n) } else { String::new() };
                format!("{}{} ({:.1} cores)", name, many, cores)
            })
            .collect();
        let folder = &self.session.folder;
        (
            format!("CPU: a session is keeping {:.0} cores busy", self.cores),
            format!("{:.1} cores for {} s, from session \"{}\" ({}). Busiest: {}", self.cores, self.seconds, self.session.title, folder, busiest.join(", ")),
            format!("A Claude session in {} has kept {:.0} cores busy for {} seconds.", folder, self.cores, self.seconds),
        )
    }
}

/// A reading closer to the previous one than this is skipped. The enforcer reads every five seconds, but after a
/// reading that stalled it catches up with readings milliseconds apart, and those measure nothing.
const MIN_GAP_NS: u64 = 2_000_000_000;

/// How long a flagged session's programs must stay under the line before it can be flagged again. A long job dips
/// between its stages, and each dip would otherwise bring the same notice back.
const QUIET_NS: u64 = 15 * 60 * 1_000_000_000;

/// A process as it was at the last reading, and the session it counted for.
struct Seen {
    times: Times,
    ppid: i32,
    session: i32,
}

/// A stretch at or above the line: unbroken until it is flagged, and after that until a quiet quarter of an hour.
struct Episode {
    since: u64,
    flagged: bool,
    under_since: Option<u64>,
    /// Program name -> CPU nanoseconds in this stretch, and the pids that were busy.
    programs: HashMap<String, (u64, HashSet<i32>)>,
}

pub struct CpuWatch {
    /// The line, in cores.
    line: f64,
    hold_ns: u64,
    last: Option<u64>,
    seen: HashMap<i32, Seen>,
    episodes: HashMap<i32, Episode>,
    /// pid -> when it started, and the Claude Code pid its environment names. Read once per process.
    claims: HashMap<i32, (u64, Option<i32>)>,
}

impl CpuWatch {
    /// `percent`: the line, 100 per core. `seconds`: how long in a row it must be held.
    pub fn new(percent: f64, seconds: u64) -> Self {
        Self { line: percent / 100.0, hold_ns: seconds * 1_000_000_000, last: None, seen: HashMap::new(), episodes: HashMap::new(), claims: HashMap::new() }
    }

    /// One reading. Returns the sessions that have just held the line long enough; each comes once per episode.
    /// `planned` says whether a process was announced in advance; `read` gives a process's counters; `claimed` gives
    /// the Claude Code pid a process's environment names.
    pub fn tick(
        &mut self,
        now: u64,
        all: &[ProcInfo],
        sessions: &HashMap<i32, Session>,
        planned: impl Fn(i32) -> bool,
        read: impl Fn(i32) -> Option<Times>,
        claimed: impl Fn(i32) -> Option<i32>,
    ) -> Vec<Flag> {
        if self.last.is_some_and(|last| now < last + MIN_GAP_NS) {
            return vec![];
        }
        let map = procs::by_pid(all);

        // Whose each process is: the nearest session above it. A program whose shell has exited is handed to launchd
        // and keeps running: it stays with the session it (or something above it) counted for last time, and one that
        // was left behind before we ever looked goes to the session its environment names.
        let mut owned: HashMap<i32, (i32, Times)> = HashMap::new();
        for p in all {
            if sessions.contains_key(&p.pid) {
                continue; // the Claude Code process itself
            }
            let chain = procs::ancestry(p.pid, &map);
            let owner = chain.iter().skip(1).find(|a| sessions.contains_key(a)).copied().or_else(|| {
                chain.iter().find_map(|a| {
                    let seen = self.seen.get(a)?;
                    let same = read(*a)?.started == seen.times.started;
                    (same && sessions.contains_key(&seen.session)).then_some(seen.session)
                })
            });
            let Some(t) = read(p.pid) else { continue };
            let owner = match owner {
                Some(owner) => owner,
                None => {
                    let claim = match self.claims.get(&p.pid) {
                        Some((started, claim)) if *started == t.started => *claim,
                        _ => {
                            let claim = claimed(p.pid);
                            self.claims.insert(p.pid, (t.started, claim));
                            claim
                        }
                    };
                    // pids are reused, so the session named must be older than the program
                    match claim.filter(|s| sessions.contains_key(s) && read(*s).is_some_and(|root| root.started <= t.started)) {
                        Some(owner) => owner,
                        None => continue,
                    }
                }
            };
            owned.insert(p.pid, (owner, t));
        }
        self.claims.retain(|pid, _| map.contains_key(pid));

        let mut used: HashMap<i32, HashMap<String, (u64, HashSet<i32>)>> = HashMap::new();
        let last = self.last.replace(now);
        if let Some(last) = last.filter(|&l| now > l) {
            let dt = now - last;
            // When a program exits, everything it ever used moves into its parent's `children` in one go. All but
            // its last few seconds were counted while it ran, so that part is taken off the parent again.
            let mut inherited: HashMap<i32, u64> = HashMap::new();
            for (pid, s) in &self.seen {
                if read(*pid).map_or(true, |t| t.started != s.times.started) {
                    *inherited.entry(s.ppid).or_default() += s.times.own + s.times.children;
                }
            }
            for (pid, (owner, t)) in &owned {
                let (own, children) = match self.seen.get(pid) {
                    Some(s) if s.times.started == t.started => (t.own.saturating_sub(s.times.own), t.children.saturating_sub(s.times.children)),
                    _ if t.started >= last => (t.own, t.children),
                    _ => (0, 0), // older than our last look and new to us: its past is not this interval's
                };
                let spent = own + children.saturating_sub(inherited.get(pid).copied().unwrap_or(0));
                if spent == 0 || planned(*pid) {
                    continue; // an announced job already has a notice on his screen
                }
                let Some(p) = map.get(pid) else { continue };
                let e = used.entry(*owner).or_default().entry(p.name().to_string()).or_default();
                e.0 += spent;
                if spent >= dt / 10 {
                    e.1.insert(*pid);
                }
            }
        }

        self.seen = owned
            .into_iter()
            .filter_map(|(pid, (session, times))| Some((pid, Seen { times, ppid: map.get(&pid)?.ppid, session })))
            .collect();

        let Some(last) = last.filter(|&l| now > l) else { return vec![] };
        let dt = now - last;
        self.episodes.retain(|pid, _| sessions.contains_key(pid));
        let mut flags = vec![];
        for (pid, session) in sessions {
            let programs = used.remove(pid).unwrap_or_default();
            let total: u64 = programs.values().map(|(ns, _)| ns).sum();
            if (total as f64) < self.line * dt as f64 {
                if let Some(ep) = self.episodes.get_mut(pid) {
                    let over = !ep.flagged || now - *ep.under_since.get_or_insert(last) >= QUIET_NS;
                    if over {
                        self.episodes.remove(pid);
                    }
                }
                continue;
            }
            let ep = self.episodes.entry(*pid).or_insert_with(|| Episode { since: last, flagged: false, under_since: None, programs: HashMap::new() });
            ep.under_since = None;
            if ep.flagged {
                continue;
            }
            for (name, (ns, pids)) in programs {
                let e = ep.programs.entry(name).or_default();
                e.0 += ns;
                e.1.extend(pids);
            }
            let held = now - ep.since;
            if held < self.hold_ns {
                continue;
            }
            ep.flagged = true;
            let mut busiest: Vec<(String, usize, f64)> =
                ep.programs.iter().map(|(name, (ns, pids))| (name.clone(), pids.len().max(1), *ns as f64 / held as f64)).collect();
            busiest.sort_by(|a, b| b.2.total_cmp(&a.2));
            flags.push(Flag {
                session: session.clone(),
                cores: busiest.iter().map(|b| b.2).sum(),
                seconds: held / 1_000_000_000,
                busiest: busiest.into_iter().take(3).collect(),
            });
        }
        flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;
    // Paths copied from this Mac on 2026-12-16: a desktop session's program and a terminal session's (the symlink
    // ~/.local/bin/claude resolves to the second, and proc_pidpath reports the resolved path).
    const DESKTOP: &str = "/Users/fredrikbranstrom/Library/Application Support/Claude/claude-code-fixed/b/claude.app/Contents/MacOS/claude";
    const TERMINAL: &str = "/Users/fredrikbranstrom/.local/share/claude/versions/2.1.263";
    const PYTHON: &str = "/opt/homebrew/Cellar/python@3.14/3.14.5/Frameworks/Python.framework/Versions/3.14/Resources/Python.app/Contents/MacOS/Python";

    fn proc(pid: i32, ppid: i32, path: &str) -> ProcInfo {
        ProcInfo { pid, ppid, uid: 501, path: path.into(), footprint: 0, stopped: false }
    }

    /// A pretend Mac: session 100, its shell 200, and a clock that moves in the enforcer's five-second steps.
    struct Mac {
        procs: Vec<ProcInfo>,
        times: HashMap<i32, Times>,
        sessions: HashMap<i32, Session>,
        planned: HashSet<i32>,
        /// Program -> the Claude Code pid its environment names.
        claims: HashMap<i32, i32>,
        now: u64,
        watch: CpuWatch,
    }

    impl Mac {
        fn new() -> Mac {
            let mut m = Mac {
                procs: vec![],
                times: HashMap::new(),
                sessions: HashMap::new(),
                planned: HashSet::new(),
                claims: HashMap::new(),
                now: 1000 * S,
                watch: CpuWatch::new(300.0, 60),
            };
            m.session(100, "Fix the parser", "parser");
            m.add(200, 100, "/bin/zsh");
            m.read();
            m
        }
        fn session(&mut self, pid: i32, title: &str, folder: &str) {
            self.add(pid, 1, DESKTOP);
            self.sessions.insert(pid, Session { title: title.into(), folder: folder.into() });
        }
        /// A process that starts now.
        fn add(&mut self, pid: i32, ppid: i32, path: &str) {
            self.procs.push(proc(pid, ppid, path));
            self.times.insert(pid, Times { own: 0, children: 0, started: self.now });
        }
        fn exit(&mut self, pid: i32) {
            self.procs.retain(|p| p.pid != pid);
            self.times.remove(&pid);
        }
        fn read(&mut self) -> Vec<Flag> {
            let (times, planned, claims) = (self.times.clone(), self.planned.clone(), self.claims.clone());
            self.watch.tick(self.now, &self.procs, &self.sessions, |p| planned.contains(&p), |p| times.get(&p).copied(), |p| claims.get(&p).copied())
        }
        /// Let `seconds` pass with each listed process using that many cores, reading every five seconds.
        fn run(&mut self, seconds: u64, busy: &[(i32, f64)]) -> Vec<Flag> {
            let mut flags = vec![];
            for _ in 0..seconds / 5 {
                self.now += 5 * S;
                for (pid, cores) in busy {
                    self.times.get_mut(pid).unwrap().own += (cores * 5.0 * S as f64) as u64;
                }
                flags.extend(self.read());
            }
            flags
        }
        fn loops(&mut self, n: i32) -> Vec<(i32, f64)> {
            (0..n)
                .map(|i| {
                    self.add(300 + i, 200, PYTHON);
                    (300 + i, 1.0)
                })
                .collect()
        }
    }

    #[test]
    fn flags_after_a_minute_and_not_before() {
        let mut m = Mac::new();
        let busy = m.loops(4);
        assert!(m.run(55, &busy).is_empty());
        let flags = m.run(5, &busy);
        assert_eq!(flags.len(), 1);
        let f = &flags[0];
        assert_eq!(f.session, Session { title: "Fix the parser".into(), folder: "parser".into() });
        assert_eq!(f.seconds, 60);
        assert!((f.cores - 4.0).abs() < 0.01);
        assert_eq!(f.busiest.len(), 1);
        assert_eq!((f.busiest[0].0.as_str(), f.busiest[0].1), ("Python", 4));
    }

    #[test]
    fn exactly_the_line_counts() {
        let mut m = Mac::new();
        let busy = m.loops(3);
        assert_eq!(m.run(60, &busy).len(), 1);
    }

    #[test]
    fn under_the_line_never_flags() {
        let mut m = Mac::new();
        m.add(300, 200, PYTHON);
        assert!(m.run(600, &[(300, 2.9)]).is_empty());
    }

    #[test]
    fn once_per_episode() {
        let mut m = Mac::new();
        let busy = m.loops(4);
        assert_eq!(m.run(600, &busy).len(), 1);
    }

    #[test]
    fn a_dip_starts_the_minute_over() {
        let mut m = Mac::new();
        let busy = m.loops(4);
        assert!(m.run(50, &busy).is_empty());
        assert!(m.run(5, &[]).is_empty());
        assert!(m.run(55, &busy).is_empty());
        assert_eq!(m.run(5, &busy).len(), 1);
    }

    #[test]
    fn a_long_job_that_dips_between_its_stages_is_flagged_once() {
        // 2026-12-17: one night benchmark was flagged four times, with voice, between 01:27 and 01:46.
        let mut m = Mac::new();
        let busy = m.loops(4);
        assert_eq!(m.run(120, &busy).len(), 1);
        assert!(m.run(30, &[]).is_empty());
        assert!(m.run(120, &busy).is_empty());
        assert!(m.run(780, &[]).is_empty());
        assert!(m.run(120, &busy).is_empty());
    }

    #[test]
    fn comes_back_after_a_quarter_of_an_hour_under_the_line() {
        let mut m = Mac::new();
        let busy = m.loops(4);
        assert_eq!(m.run(120, &busy).len(), 1);
        assert!(m.run(900, &[]).is_empty());
        assert_eq!(m.run(60, &busy).len(), 1);
    }

    #[test]
    fn many_small_programs_add_up() {
        let mut m = Mac::new();
        let busy: Vec<(i32, f64)> = m.loops(8).into_iter().map(|(p, _)| (p, 0.5)).collect();
        assert_eq!(m.run(60, &busy).len(), 1);
    }

    #[test]
    fn grandchildren_count() {
        let mut m = Mac::new();
        m.add(250, 200, "/bin/bash");
        m.add(260, 250, PYTHON);
        assert_eq!(m.run(60, &[(260, 4.0)]).len(), 1);
    }

    #[test]
    fn the_claude_process_itself_is_left_out() {
        let mut m = Mac::new();
        assert!(m.run(300, &[(100, 6.0)]).is_empty());
    }

    #[test]
    fn programs_no_session_started_are_left_out() {
        let mut m = Mac::new();
        m.add(900, 1, PYTHON);
        assert!(m.run(300, &[(900, 6.0)]).is_empty());
    }

    #[test]
    fn two_sessions_are_counted_apart() {
        let mut m = Mac::new();
        m.session(500, "Write the docs", "docs-site");
        m.add(510, 500, PYTHON);
        m.add(300, 200, PYTHON);
        assert!(m.run(300, &[(300, 2.0), (510, 2.0)]).is_empty());
        let flags = m.run(60, &[(300, 2.0), (510, 4.0)]);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].session.folder, "docs-site");
    }

    #[test]
    fn a_session_started_by_a_session_answers_for_its_own_programs() {
        let mut m = Mac::new();
        m.session(500, "Write the docs", "docs-site");
        m.procs.iter_mut().find(|p| p.pid == 500).unwrap().ppid = 200;
        m.add(510, 500, PYTHON);
        let flags = m.run(60, &[(510, 4.0)]);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].session.folder, "docs-site");
    }

    #[test]
    fn a_program_whose_shell_exited_stays_with_its_session() {
        let mut m = Mac::new();
        let busy = m.loops(4);
        assert!(m.run(20, &busy).is_empty());
        m.exit(200);
        for p in m.procs.iter_mut().filter(|p| p.ppid == 200) {
            p.ppid = 1;
        }
        assert_eq!(m.run(40, &busy).len(), 1);
    }

    #[test]
    fn a_program_left_behind_at_once_counts_for_the_session_that_started_it() {
        // `nohup job &` in a command that returns: the program belongs to launchd before we have ever looked at it.
        let mut m = Mac::new();
        m.add(700, 1, PYTHON);
        m.claims.insert(700, 100);
        let flags = m.run(65, &[(700, 4.0)]);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].session.folder, "parser");
    }

    #[test]
    fn a_program_older_than_the_session_it_names_is_left_out() {
        // Pids are reused: the Claude Code process with that number today did not start this.
        let mut m = Mac::new();
        m.add(700, 1, PYTHON);
        m.times.get_mut(&700).unwrap().started = 10 * S;
        m.claims.insert(700, 100);
        assert!(m.run(300, &[(700, 4.0)]).is_empty());
    }

    #[test]
    fn a_reading_right_after_another_does_not_start_the_minute_over() {
        // When one reading stalls, the loop catches up with readings milliseconds apart.
        let mut m = Mac::new();
        let busy = m.loops(4);
        assert!(m.run(40, &busy).is_empty());
        m.now += S / 500;
        assert!(m.read().is_empty());
        assert_eq!(m.run(20, &busy).len(), 1);
    }

    #[test]
    fn announced_programs_are_left_out() {
        let mut m = Mac::new();
        let busy = m.loops(4);
        m.planned.extend(busy.iter().map(|(p, _)| *p));
        assert!(m.run(300, &busy).is_empty());
    }

    #[test]
    fn what_a_program_used_before_we_first_looked_does_not_count() {
        let mut m = Mac::new();
        m.add(300, 200, PYTHON);
        m.times.insert(300, Times { own: 9000 * S, children: 9000 * S, started: 10 * S });
        assert!(m.run(120, &[]).is_empty());
    }

    #[test]
    fn short_lived_programs_count_through_the_shell_that_waits_for_them() {
        let mut m = Mac::new();
        let mut flags = vec![];
        for _ in 0..12 {
            m.times.get_mut(&200).unwrap().children += 20 * S; // four cores' worth of programs, come and gone
            flags.extend(m.run(5, &[]));
        }
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].busiest[0].0, "zsh");
    }

    #[test]
    fn a_long_program_that_exits_is_not_counted_a_second_time() {
        let mut m = Mac::new();
        m.add(300, 200, PYTHON);
        // ten minutes at one core, then it ends and the shell inherits all of it in one go
        assert!(m.run(600, &[(300, 1.0)]).is_empty());
        let lifetime = m.times[&300].own;
        m.exit(300);
        m.times.get_mut(&200).unwrap().children += lifetime;
        m.add(400, 200, PYTHON);
        // 2.5 cores from here on: only a double count could reach the line
        assert!(m.run(300, &[(400, 2.5)]).is_empty());
    }

    #[test]
    fn a_reused_pid_is_a_new_program() {
        let mut m = Mac::new();
        m.add(300, 200, PYTHON);
        assert!(m.run(30, &[(300, 1.0)]).is_empty());
        m.times.insert(300, Times { own: 500 * S, children: 0, started: 5 * S });
        assert!(m.run(5, &[]).is_empty());
    }

    #[test]
    fn records_count_only_while_their_pid_is_a_claude_process() {
        let dir = std::env::temp_dir().join(format!("sentinel-cpu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let record = |pid: i32| {
            let body = format!(r#"{{"pid":{pid},"sessionId":"x","cwd":"/Users/fredrikbranstrom/Projects/docs-site","name":"Write the docs"}}"#);
            std::fs::write(dir.join(format!("{pid}.json")), body).unwrap();
        };
        for pid in [11, 12, 13, 14] {
            record(pid);
        }
        std::fs::write(dir.join("11.abc.key"), "not a record").unwrap();
        let all = vec![proc(11, 1, DESKTOP), proc(12, 1, TERMINAL), proc(13, 1, "/bin/zsh")]; // 14 is gone
        let found = sessions(&dir, &procs::by_pid(&all));
        let mut pids: Vec<i32> = found.keys().copied().collect();
        pids.sort();
        assert_eq!(pids, vec![11, 12]);
        assert_eq!(found[&11], Session { title: "Write the docs".into(), folder: "docs-site".into() });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_record_caught_half_written_is_still_a_session() {
        // Claude Code rewrites its record as the session works. Losing the session for one reading would end the
        // episode, and the same load would be flagged a second time.
        let dir = std::env::temp_dir().join(format!("sentinel-cpu-half-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("11.json"), r#"{"pid":11,"sessionId":"x","cw"#).unwrap();
        let all = vec![proc(11, 1, DESKTOP)];
        let found = sessions(&dir, &procs::by_pid(&all));
        assert_eq!(found.get(&11), Some(&Session { title: "untitled".into(), folder: String::new() }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_notice_names_session_folder_programs_cores_and_time() {
        let f = Flag {
            session: Session { title: "Docs · Broken links".into(), folder: "docs-site".into() },
            cores: 6.34,
            seconds: 65,
            busiest: vec![("Python".into(), 24, 6.1), ("node".into(), 1, 0.24)],
        };
        let (title, body, spoken) = f.notice();
        assert_eq!(title, "CPU: a session is keeping 6 cores busy");
        assert_eq!(body, "6.3 cores for 65 s, from session \"Docs · Broken links\" (docs-site). Busiest: Python ×24 (6.1 cores), node (0.2 cores)");
        assert_eq!(spoken, "A Claude session in docs-site has kept 6 cores busy for 65 seconds.");
    }

    #[test]
    fn both_numbers_can_be_tuned_in_the_config_file() {
        let c: crate::config::Config = toml::from_str("[enforcer]\ncpu_flag_percent = 250\ncpu_flag_seconds = 30\n").unwrap();
        assert_eq!((c.enforcer.cpu_flag_percent, c.enforcer.cpu_flag_seconds), (250.0, 30));
        let c: crate::config::Config = toml::from_str("").unwrap();
        assert_eq!((c.enforcer.cpu_flag_percent, c.enforcer.cpu_flag_seconds), (250.0, 60));
    }

    // The two assumptions about macOS, checked on macOS. Each costs well under a second of one core.

    #[test]
    fn cpu_time_is_read_in_nanoseconds() {
        fn rusage_ns() -> u64 {
            let mut u: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
            let ns = |t: libc::timeval| t.tv_sec as u64 * S + t.tv_usec as u64 * 1000;
            ns(u.ru_utime) + ns(u.ru_stime)
        }
        let me = std::process::id() as i32;
        let (a, ra) = (times(me).expect("own counters").own, rusage_ns());
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_millis(250) {
            std::hint::black_box(t0);
        }
        let (b, rb) = (times(me).expect("own counters").own, rusage_ns());
        let ratio = (b - a) as f64 / (rb - ra) as f64;
        // Mach ticks read as nanoseconds would give about 0.024 on Apple Silicon.
        assert!(ratio > 0.5 && ratio < 2.0, "ratio {ratio}");
        assert!(times(me).unwrap().started < now_ns());
    }

    #[test]
    fn a_child_that_was_waited_for_shows_up_in_its_parents_counters() {
        let me = std::process::id() as i32;
        let before = times(me).expect("own counters").children;
        let ok = std::process::Command::new("/bin/sh").args(["-c", "i=0; while [ $i -lt 40000 ]; do i=$((i+1)); done"]).status().unwrap();
        assert!(ok.success());
        let gained = times(me).unwrap().children - before;
        assert!(gained > 20_000_000, "gained {gained} ns");
    }
}
