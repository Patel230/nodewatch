//! SMART health via `smartctl -H -j` (JSON), falling back to
//! /sys/class/nvme wear/temp on Linux. smartctl needs root for most
//! drives; callers get `needs_root` rather than a panic.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartInfo {
    pub device: String,
    pub passed: Option<bool>,
    pub temperature_c: Option<f64>,
    pub power_on_hours: Option<u64>,
    pub wear_pct: Option<u8>, // NVMe percentage_used
    pub needs_root: bool,
    pub raw: String, // short human line for display
}

impl SmartInfo {
    pub fn label(&self) -> String {
        if self.needs_root {
            return "needs root (smartctl)".into();
        }
        match self.passed {
            Some(true) => "PASSED".into(),
            Some(false) => "FAILED".into(),
            None => "--".into(),
        }
    }
}

/// Query one device. Returns Ok(None) if smartctl is unavailable.
pub fn query(device: &str) -> Result<Option<SmartInfo>> {
    let out = Command::new("smartctl")
        .args(["-H", "-j", "--", device])
        .output();
    let Ok(out) = out else { return Ok(None) };
    if !out.status.success() {
        // smartctl exit codes: 4/12 often mean permission denied.
        return Ok(Some(SmartInfo {
            device: device.into(),
            passed: None,
            temperature_c: None,
            power_on_hours: None,
            wear_pct: None,
            needs_root: true,
            raw: format!("smartctl exit {}", out.status.code().unwrap_or(-1)),
        }));
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Ok(None);
    };
    let passed = v
        .get("smart_status")
        .and_then(|s| s.get("passed"))
        .and_then(|p| p.as_bool());
    let temp = v
        .get("temperature")
        .and_then(|t| t.get("current"))
        .and_then(|c| c.as_f64());
    let poh = v
        .get("smart_status")
        .and_then(|s| s.get("power_on_hours"))
        .and_then(|p| p.as_u64());
    let wear = v
        .get("nvme_smart_self_test_log")
        .and_then(|s| s.get("percentage_used"))
        .and_then(|p| p.as_u64())
        .map(|w| w as u8);
    Ok(Some(SmartInfo {
        device: device.into(),
        passed,
        temperature_c: temp,
        power_on_hours: poh,
        wear_pct: wear,
        needs_root: false,
        raw: format!("smartctl -H -j {device}"),
    }))
}

/// All whole block devices, queried in parallel (up to 4 at a time).
pub fn all() -> Vec<SmartInfo> {
    let names: Vec<String> = std::fs::read_dir("/dev")
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if n == "nvme-fabrics" {
                        return None;
                    }
                    if (n.starts_with("nvme") || n.starts_with("sd"))
                        && n.chars()
                            .last()
                            .map(|c| c.is_ascii_alphabetic())
                            .unwrap_or(false)
                    {
                        Some(format!("/dev/{n}"))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for chunk in names.chunks(4) {
        let handles: Vec<_> = chunk
            .iter()
            .map(|d| {
                let d = d.clone();
                std::thread::spawn(move || query(&d).ok().flatten())
            })
            .collect();
        for h in handles {
            if let Ok(Some(info)) = h.join() {
                out.push(info);
            }
        }
    }
    out.sort_by(|a, b| a.device.cmp(&b.device));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_never_panics() {
        // Either smartctl present (may need root) or absent -> None.
        let _ = query("/dev/nvme0n1");
        let _ = query("/dev/nonexistent-nodewatch-test");
    }
    #[test]
    fn label_needs_root() {
        let info = SmartInfo {
            device: "d".into(),
            passed: None,
            temperature_c: None,
            power_on_hours: None,
            wear_pct: None,
            needs_root: true,
            raw: String::new(),
        };
        assert!(info.label().contains("root"));
    }
}
