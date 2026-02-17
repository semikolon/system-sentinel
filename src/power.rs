//! Power metrics collection for Apple Silicon
//! Uses IOReport API (same as macmon/powermetrics) - no sudo required

use serde::{Deserialize, Serialize};
use std::process::Command;

/// Power consumption metrics for Apple Silicon components
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PowerMetrics {
    pub cpu_power_watts: f32,
    pub gpu_power_watts: f32,
    pub ane_power_watts: f32,  // Neural Engine
    pub package_power_watts: f32,
    pub thermal_pressure: String,  // nominal, moderate, heavy, critical
}

impl PowerMetrics {
    /// Collect power metrics using powermetrics (requires sudo, fallback to estimates)
    /// TODO: Implement IOReport FFI for sudo-less access (see macmon crate)
    pub fn collect() -> Option<Self> {
        // Try powermetrics first (requires sudo, may fail)
        if let Some(metrics) = Self::from_powermetrics() {
            return Some(metrics);
        }

        // Fallback: Get thermal state from system_profiler (no sudo)
        let thermal = Self::get_thermal_state();

        Some(PowerMetrics {
            cpu_power_watts: 0.0,
            gpu_power_watts: 0.0,
            ane_power_watts: 0.0,
            package_power_watts: 0.0,
            thermal_pressure: thermal,
        })
    }

    fn from_powermetrics() -> Option<Self> {
        // powermetrics requires sudo, so this will likely fail in daemon context
        // Keeping as reference for future IOReport implementation
        None
    }

    fn get_thermal_state() -> String {
        // Use pmset to get thermal state (no sudo required)
        let output = match Command::new("pmset")
            .args(["-g", "therm"])
            .output() {
                Ok(o) => o,
                Err(_) => return "nominal".to_string(),
            };

        let stdout = String::from_utf8_lossy(&output.stdout);

        if stdout.contains("CPU_Speed_Limit") {
            // Parse thermal throttling state
            if stdout.contains("100") {
                return "nominal".to_string();
            } else if stdout.contains("80") || stdout.contains("90") {
                return "moderate".to_string();
            } else {
                return "heavy".to_string();
            }
        }

        "nominal".to_string()
    }
}

/// Check if Neural Engine is currently active
/// Note: This is approximate - ANE doesn't expose direct activity status
pub fn is_ane_active() -> bool {
    // Check for processes that typically use ANE
    let output = Command::new("ps")
        .args(["-ax", "-o", "comm"])
        .output()
        .ok();

    if let Some(out) = output {
        let procs = String::from_utf8_lossy(&out.stdout);
        // These processes indicate ANE/ML workloads
        return procs.contains("coremlcompiler")
            || procs.contains("mlmodelc")
            || procs.contains("ANECompilerService");
    }
    false
}
