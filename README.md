# System Sentinel

A low-overhead, Rust-native system health monitor for macOS. It watches your system resources and alerts you via Hammerspoon when things go wrong.

- **Intelligent Monitoring (IQ Upgrade)**:
    - **Damping**: Ignores transient spikes; alerts only fire after 3 consecutive breaches.
    - **Hysteresis**: Prevents alert "flapping" by using recovery margins.
    - **Cross-Metric Correlation**: Mutes growth alerts unless the system is actually under memory or swap pressure.
    - **Correlated Swap Alerting**: Suppresses swap alerts if RAM usage is low (opportunistic swap).
- **Auditory Awareness**:
    - **Narration**: Integrated with `tts_daemon` for brief, spoken status updates via Unix socket.
    - **Sound Hints**: Distinct auditory signals for Warning vs. Critical states (Ominous vs. Subtle).
    - **Claude Session Summary**: When Claude Code is running, narrations prefer “N Claude sessions; top project at X GB.”
    - **Idle Suppression**: Detects user idle via macOS HIDIdleTime; suppresses narrations when user is away. Fresh alert fires naturally on return if conditions still warrant it.
- **Auto-Discovery**: Automatically groups and tracks memory for process families (Ghostty, Electron, etc.).

## Enforcer: warns about, pauses and stops runaway jobs (since 2026-11-11; any job since 2026-12-11)

Every 5 seconds it reads every process in-process (libproc: parent, owner, executable path, footprint; never full
command lines in logs or pushes) and sorts each of his into a kind: **protected** (programs under `/Applications`,
`~/Applications`, `/System`, `/usr/libexec`, `/usr/sbin`, `/sbin`, `/Library/Apple`; other users'; `never_kill_patterns`,
matched against path and arguments), **session process** (`claude`, `codex`) or **job** (everything else of his:
whatever a session, a terminal or an agent started). Then:

- a job past 3 GB and growing is announced once, by overlay and voice on the Mac, naming the Claude session that
  started it (from `~/.claude/sessions/<pid>.json`), unless a session announced it in advance: a process under an entry in
  `/tmp/claude-hardware-busy/` (written by `hw-busy` and `memcap`, `~/.claude/hooks/hardware_busy.py`) is a planned job,
  already on his screen, so it gets no second notice; every warning and pause says *planned: <what>* or *not announced in
  advance* (his words 2026-12-15: "also when something is using the GPU or CPU or memory intensely and it's planned, I
  should be made aware always");
- a job past 6 GB is paused (SIGSTOP, with its children), whatever the Mac's state: the per-process limit macOS does
  not offer. The session that started it is told at its next turn (`/tmp/claude-verify-flag-<session>.txt`). A job
  under `memcap` (found by name, or by an announcement with `by: memcap`) keeps memcap's own budget; `system-sentinel --allow <pid> <GB>` raises one job's ceiling on his word;
- when the Mac is critically short (kernel memory pressure critical twice in a row, memory under 10 % free twice, disk
  under 10 GB free, or swap grown by more than 3 GB in two minutes while memory is under 20 % free), the largest job of
  1 GB or more is stopped (SIGTERM and SIGCONT, then SIGKILL after five seconds, with its children); a session process
  of 4 GB or more only when no job qualifies; apps never. With nothing it may stop it says so, at most every 5 minutes,
  with the three largest holders.

Only a job stopped at critical, or critical with nothing it may stop, also goes to his phone (ntfy); everything else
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
