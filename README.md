# System Sentinel

A low-overhead, Rust-native system health monitor for macOS. It watches your system resources and alerts you via Hammerspoon when things go wrong.

- **Intelligent Monitoring (IQ Upgrade)**:
    - **Damping**: Ignores transient spikes; alerts only fire after 3 consecutive breaches.
    - **Hysteresis**: Prevents alert "flapping" by using recovery margins.
    - **No warnings on memory %, swap % or GB per hour** by default: on macOS they go off with plenty of room left. The
      enforcer warns when the Mac is actually running out (below). `level_alerts = true` under `[detection]` brings them back.
- **Auditory Awareness**:
    - **Narration**: Integrated with `tts_daemon` for brief, spoken status updates via Unix socket.
    - **Sound Hints**: Distinct auditory signals for Warning vs. Critical states (Ominous vs. Subtle).
    - **Claude Session Summary**: When Claude Code is running, narrations prefer “N Claude sessions; top project at X GB.”
    - **Idle Suppression**: Detects user idle via macOS HIDIdleTime; suppresses narrations when user is away. Fresh alert fires naturally on return if conditions still warrant it.
- **Auto-Discovery**: Automatically groups and tracks memory for process families (Ghostty, Electron, etc.).

## Enforcer: pauses and stops runaway jobs, and says when the Mac is running out of room

Every 5 seconds it reads the Mac's memory, swap and disk from the kernel and every process in-process, without starting
any program, since starting one hangs when memory is gone (libproc: parent, owner, executable path, footprint; never full
command lines in logs or pushes) and sorts each of his into a kind: **protected** (programs under `/Applications`,
`~/Applications`, `/System`, `/usr/libexec`, `/usr/sbin`, `/sbin`, `/Library/Apple`; other users'; `never_kill_patterns`,
matched against path and arguments), **session process** (`claude`, a terminal session's
`~/.local/share/claude/versions/<version>`, `codex`) or **job** (everything else of his:
whatever a session, a terminal or an agent started). Then:

- **on the way to a crash** is the one warning about memory. It comes when free memory plus free disk (where swap grows)
  has been shrinking by 1 GB a minute or more over the last five minutes, with memory being eaten, and at that pace less
  than 10 minutes remain; or when 65 % of the kernel's slots for compressed memory are taken (at 100 % macOS panics,
  however much disk is free). On the Mac and the phone, with the three largest programs, at most every half hour;
- a job past 3 GB and growing is written to the log with the Claude session that started it (from
  `~/.claude/sessions/<pid>.json`) and nothing is said: most such jobs finish with room to spare. A process under an entry
  in `/tmp/claude-hardware-busy/` (written by `hw-busy` and `memcap`, `~/.claude/hooks/hardware_busy.py`) is a planned
  job; every log line and pause says *planned: <what>* or *not announced in advance*;
- a job past 6 GB is paused (SIGSTOP, with its children) if it is still growing, if less than a quarter of the memory is
  free, or if it has reached 10 GB; one that has settled between 6 and 10 GB with memory to spare is left to work. A
  resumed job is paused again if it grows another 2 GB. A job under `memcap` (found by name, or by an announcement with
  `by: memcap`) keeps memcap's own budget;
- the session that started a paused job is told why, with the commands that stop it or raise its limit
  (`system-sentinel --allow <pid> <GB>`) and resume it, job and children together (a signal to the job alone leaves the
  children frozen). If one of the session's commands is waiting for the job, the watcher ends that command's shell, and
  only the shell: otherwise the session could not read anything until the command timed out. The job stays frozen with
  its work intact, so the session can overrule the pause;
- when the Mac is critically short (kernel memory pressure critical twice in a row, 85 % of the compressor's slots taken
  twice, memory under 10 % free twice, disk
  under 5 GB free, disk under 10 GB free while memory is under 30 % free or swap is growing, or swap grown by more than
  3 GB in two minutes while memory is under 20 % free), the largest job of
  1 GB or more is stopped (SIGTERM and SIGCONT, then SIGKILL after five seconds, with its children); a session process
  of 4 GB or more only when no job qualifies; apps never. With nothing it may stop it says so, at most every 5 minutes,
  with the three largest holders.

Only running out of room, a job stopped at critical, or critical with nothing it may stop, also goes to his phone (ntfy); everything else
stays on the Mac (his ruling 2026-12-11). A pause, a stop, or critical with nothing to stop also leaves
`~/.local/state/system-sentinel/attention.json`, and the status pill (`~/.hammerspoon/status_pill.lua`) draws an amber ring
around its dot until he clicks it, which shows the text and removes the file. Notices go out from a thread of their own, so a slow notifier never stalls the readings. It also restarts
the apps in `keep_running` (Hammerspoon) when they vanish, at most three times in ten minutes. `system-sentinel
--enforcer-selftest` lists his processes over 300 MB and the kind of each, without acting; `system-sentinel --drill
<scope-pid> [seconds]` runs the real loop with a 1 GB ceiling on processes below one pid only, and stops what it
paused. Why it changed: `~/dotfiles/docs/INCIDENT_REPORT_MAC_MINI_KERNEL_PANIC_2026_12_11.md`.

It is one of three layers against a memory-heavy job taking the Mac down; the other two are `memcap` (runs a job under
a budget) and the `heavy-job-guard` hook in Claude Code. Why this Mac needs them: macOS has no per-process memory limit
and no early killer, the 16 GB is shared with the GPU, and swap lives on a nearly full disk.

## CPU flag: a session keeping several cores busy (since 2026-12-16)

When the programs a Claude Code session started use two and a half cores or more between them for 60 seconds in a row, the
watcher says so once, by overlay and voice on the Mac, naming the session's
title and folder, how many cores, for how long and the busiest programs. It only flags: nothing is paused, nothing is
stopped, nothing goes to the phone. It says it again only after that session's programs have stayed under the line for
15 minutes, so a long job that dips between its stages is flagged once.

It reads what runs, so it catches a load started from inside a script, which the `heavy-job-guard` hook (it reads the
command's text) does not. How it counts, every 5 seconds:

- running sessions come from `~/.claude/sessions/<pid>.json`; a record whose pid is no longer a Claude Code process is
  stale;
- a program counts for the nearest session above it in the process tree, and goes on counting for it if its shell exits
  and leaves it running; one left behind before the watcher ever saw it (`nohup job &`) counts for the session named in
  its environment (`CLAUDE_PID`, which Claude Code sets for every command; macOS hides the environment of its own
  programs, so a left-behind `/bin/sh` loop is not seen); the Claude Code process itself is left out;
- a program that starts and exits between two readings counts through the parent that waits for it;
- programs announced in advance (`/tmp/claude-hardware-busy/`) are left out, since they already
  show a notice.

Both numbers are under `[enforcer]` in the config file: `cpu_flag_percent` (250; 100 is one core) and
`cpu_flag_seconds` (60). The line is under three cores because a busy Mac squeezes a runaway load: in the live test of
2026-12-16 four spinning programs got three cores between them, and a line at three did not fire. The code and its
tests are in `src/cpu.rs`.

## Configuration
Config file location: `~/.config/system-sentinel/config.toml`

The Sentinel automatically discovers applications to watch. You can tune thresholds in the config file, but you do NOT need to list applications manually.

## 🚀 Deployment & Updates

**CRITICAL**: Since System Sentinel runs as a macOS Launch Daemon (background service), simply running `cargo build` is not enough. You must update the running service binary.

### How to Update
After making code changes, run this sequence:

```bash
# 1. Build optimized release binary
cargo build --release

# 2. **REQUIRED**: Copy binary to the service location
cp target/release/system-sentinel ~/.local/bin/system-sentinel

# 3. **REQUIRED**: Restart the Launch Daemon to pick up changes
launchctl unload ~/Library/LaunchAgents/com.fredrikbranstrom.system-sentinel.plist
launchctl load ~/Library/LaunchAgents/com.fredrikbranstrom.system-sentinel.plist
```

### Checking Status
To see if the service is running:
```bash
launchctl list | grep sentinel
```

To view logs:
```bash
tail -f ~/.local/share/system-sentinel/stdout.log
```
