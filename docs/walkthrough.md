# Walkthrough: Intelligent Monitoring Upgrade

System Sentinel has been upgraded from simple threshold alerts to an intelligent, context-aware monitoring system. This significantly reduces "false positive" noise while remaining vigilant for true system crises.

## New Intelligence Features

### 1. Damping (Persistence)
Sentinel now ignores short "blips" or startup spikes.
- **How it works**: A breach must be detected **3 consecutive times** (~1.5 minutes) before an alert is fired.
- **Benefit**: Opening a heavy app like Arc or starting a build won't trigger immediate growth or swap alerts.

### 2. Hysteresis (Sticky States)
Prevents "flapping" alerts when a metric hovers exactly at the threshold.
- **How it works**: Once an alert fires (e.g., at 90%), it will **not clear** until the system drops below the **recovery margin** (e.g., 85%).
- **Benefit**: You won't get multiple notifications for the same event as usage fluctuates by 0.1%.

### 3. Cross-Metric Correlation
Sentinel now understands the difference between "using memory" and "running out of memory."
- **How it works**: **Memory Growth** alerts are now **muted** unless the system is also under pressure (Memory > 80% or Swap > 80%).
- **Exception**: If growth is extreme (> 10GB/h), it will always alert.
- **Benefit**: Normal development work that temporarily uses more RAM is ignored until it actually impacts system health.

### 3a. Plateau Detection (Feb 2026)
Growth rate detection now distinguishes "burst then plateau" from sustained leaks.
- **How it works**: The regression is computed over the full 30-minute window AND separately over the most recent ~5–10 minutes. If the recent slope is less than 30% of the overall slope, the growth has plateaued and the near-zero recent slope is reported instead.
- **Why**: A burst of allocations (e.g., CC context compaction, browser loading heavy pages) followed by stabilization would previously report high GB/hr growth even though memory stopped increasing. This caused false positive growth alerts.
- **Benefit**: Only sustained, ongoing growth triggers alerts. Temporary spikes that level off are silently ignored.

### 4. Correlated Swap Alerting
Specifically addresses macOS opportunistic swapping.
- **How it works**: Swap alerts are now **muting** unless your memory usage is also high (**> 80%**).
- **Benefit**: You will no longer be notified about 90% swap usage if the system has plenty of RAM headroom.

### 6. Narration Daemon Integration
Auditory awareness via your existing `tts_daemon`.
- **How it works**: Sentinel now talks to `/tmp/claude-tts-daemon.sock` to queue brief (4-5 word) alerts.
- **Benefit**: You'll hear "Memory critical, Ghostty 3 gigabytes" even if you're not looking at the screen.
- **Queueing**: Narrations are queued and serialized; Sentinel will never speak over other narrations.
- **CC Sessions**: If Claude Code is running, narration prefers “N CC sessions; top project at X GB.”

### 7. Auditory Distinction (Warning vs. Critical)
The sentinel now provides sound "hints" to the daemon for immediate severity awareness.
- **Warning**: Plays `sounds/subtle/alien_button.wav` (A light, high-tech interface click).
- **Critical**: Plays `sounds/unused/Futuristic Hum 2133.wav` (The ominous, heavy atmosphere you selected).
### 8. Time Machine Diagnosis (Error 92)
Resolved the "Illegal byte sequence" mystery that caused persistent USB disk thrashing.
- **Diagnosis**: Confirmed that hundreds of legacy files (from a 2011 MBP backup) use decomposed Unicode (NFD), which crashes the modern APFS Time Machine thinning process.
- **Ghost Backups**: Identified a mismatch where Time Machine was trying to thin snapshots that no longer existed in the APFS index.
- **Solution**: Formulated a safe fix via Time Machine manifest reset (Remove/Re-add disk) and a local filename normalization scan using `convmv`.

---

## Verification Results

### Unit Tests Passed
I've added a test suite to [detector.rs](file:///Users/fredrikbranstrom/Projects/system-sentinel/src/detector.rs) to verify these behaviors:
- [x] **test_damping**: Verified 3-step firing logic.
- [x] **test_hysteresis**: Verified recovery margin clears the alert correctly.
- [x] **test_inhibition**: Verified Growth is muted when Memory is high.
- [x] **test_swap_correlation**: Verified swap alerts are suppressed when memory is low.

### Threshold Tuning (Feb 2026)
Thresholds calibrated for heavy AI development workloads (multiple CC sessions, Chromium browsers):
- **Swap**: Warning 75%, Critical 90% (macOS uses swap opportunistically — lower thresholds cause noise)
- **Process watchlist**: Warning 5GB, Critical 12GB (Chromium browsers routinely use 3–6GB with normal tab counts)
- **Load**: Warning 20, Critical 50 (M2 with 12 cores; 15–20 is normal with concurrent CC sessions)

### Live Status
The sentinel runs as `~/.local/bin/system-sentinel` with config at `~/.config/system-sentinel/config.toml`.
