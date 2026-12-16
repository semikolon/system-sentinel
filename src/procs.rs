//! Reading the Mac's processes in-process with libproc: pid, parent, owner, executable path, footprint, paused.
//!
//! In-process on purpose (2026-12-11): the enforcer must keep reading while memory runs out, and a `ps` fork every
//! five seconds is exactly what stalls then. Full command lines are never logged or sent (they can hold secrets,
//! as an npm process showed the same evening); `args` reads them in memory only, to match `never_kill_patterns`.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub uid: u32,
    /// Executable path; empty when it could not be read.
    pub path: String,
    /// Physical footprint in bytes (what Activity Monitor shows as Memory; counts compressed and swapped pages).
    pub footprint: u64,
    /// Stopped (SIGSTOP), e.g. paused by the enforcer.
    pub stopped: bool,
}

impl ProcInfo {
    /// Last path component, the name a person knows the process by.
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or("")
    }

    /// Is this a Claude Code session's own program? A desktop session's is named `claude`. A terminal session's is
    /// named by its version, because `~/.local/bin/claude` is a symlink and the kernel reports the file it points to.
    pub fn is_claude(&self) -> bool {
        self.name() == "claude" || self.path.contains("/.local/share/claude/versions/")
    }
}

/// Physical footprint (RUSAGE_INFO_V2, ri_phys_footprint at byte 72).
pub fn footprint(pid: i32) -> u64 {
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u8) -> i32;
    }
    let mut buf = [0u8; 512];
    let rc = unsafe { proc_pid_rusage(pid, 2, buf.as_mut_ptr()) };
    if rc != 0 {
        return 0;
    }
    u64::from_le_bytes(buf[72..80].try_into().unwrap())
}

fn pids() -> Vec<i32> {
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return vec![];
    }
    let mut buf = vec![0i32; n as usize + 64];
    let bytes = (buf.len() * std::mem::size_of::<i32>()) as i32;
    let got = unsafe { libc::proc_listallpids(buf.as_mut_ptr() as *mut libc::c_void, bytes) };
    if got <= 0 {
        return vec![];
    }
    buf.truncate(got as usize);
    buf.retain(|&p| p > 0);
    buf
}

fn path(pid: i32) -> String {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

/// Every process the sentinel can see. Footprint is read for processes owned by `uid` only (others are never
/// stopped and are not ours to read).
pub fn list(uid: u32) -> Vec<ProcInfo> {
    let mut out = Vec::new();
    for pid in pids() {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size)
        };
        if n != size {
            continue;
        }
        let mine = info.pbi_uid == uid;
        out.push(ProcInfo {
            pid,
            ppid: info.pbi_ppid as i32,
            uid: info.pbi_uid,
            path: if mine { path(pid) } else { String::new() },
            footprint: if mine { footprint(pid) } else { 0 },
            stopped: info.pbi_status == 4, // SSTOP
        });
    }
    out
}

/// The process's arguments, read in memory only (KERN_PROCARGS2), joined by spaces. Never log or send this.
pub fn args(pid: i32) -> Option<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) };
    if rc != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut size, std::ptr::null_mut(), 0)
    };
    if rc != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
    let mut i = 4;
    while i < buf.len() && buf[i] != 0 {
        i += 1; // exec path
    }
    while i < buf.len() && buf[i] == 0 {
        i += 1; // padding
    }
    let args: Vec<String> = buf[i..]
        .split(|&b| b == 0)
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    Some(args.join(" "))
}

pub fn by_pid(procs: &[ProcInfo]) -> HashMap<i32, &ProcInfo> {
    procs.iter().map(|p| (p.pid, p)).collect()
}

/// The pid, then its parent, grandparent… up to launchd. Stops on a loop.
pub fn ancestry(pid: i32, map: &HashMap<i32, &ProcInfo>) -> Vec<i32> {
    let mut chain = vec![pid];
    let mut cur = pid;
    while let Some(p) = map.get(&cur) {
        if p.ppid <= 1 || chain.contains(&p.ppid) || chain.len() > 64 {
            break;
        }
        chain.push(p.ppid);
        cur = p.ppid;
    }
    chain
}

/// The pid and every process below it.
pub fn subtree(pid: i32, procs: &[ProcInfo]) -> Vec<i32> {
    let mut out = vec![pid];
    let mut i = 0;
    while i < out.len() {
        let parent = out[i];
        for p in procs {
            if p.ppid == parent && !out.contains(&p.pid) {
                out.push(p.pid);
            }
        }
        i += 1;
    }
    out
}
