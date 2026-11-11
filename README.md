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

## Enforcer: stops runaway batch jobs (since 2026-11-11)

Watches every 5 seconds and, when the Mac is critically short (kernel memory pressure critical twice in a row, memory
under 10 % free twice, disk under 10 GB free, or swap grown by more than 3 GB in two minutes while memory is under
20 % free), stops the largest process on a batch-job list (transcription, speaker separation, local models) that holds
at least 1 GB: SIGTERM, then SIGKILL after five seconds, with a notification and a spoken line. Apps are never on the
list. It logs a reading every five minutes so the thresholds can be tuned from real days. `system-sentinel
--enforcer-selftest` prints what it sees and what it would stop, without stopping anything. Settings: `[enforcer]` in
the config file (`enabled`, `dry_run`, thresholds, `kill_patterns`, `never_kill_patterns`).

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
