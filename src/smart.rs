//! SMART health via `smartctl -H -A -i -j` (JSON). smartctl needs root for
//! most drives; callers get `needs_root` rather than a panic.

use crate::render::clean;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartInfo {
    pub device: String,
    pub passed: Option<bool>,
    pub temperature_c: Option<f64>,
    pub power_on_hours: Option<u64>,
    pub wear_pct: Option<u8>, // NVMe percentage_used
    pub needs_root: bool,
    /// Problems smartctl flags apart from the overall pass/fail verdict.
    #[serde(default)]
    pub warnings: Vec<String>,
    pub raw: String, // short human line for display
    /// "passed", "failed", "needs_root" or "unavailable".
    #[serde(default)]
    pub status: String,
}

impl SmartInfo {
    pub fn label(&self) -> String {
        // A verdict always wins: a failing drive must never read as anything else.
        match self.passed {
            Some(false) => "FAILED".into(),
            Some(true) => "PASSED".into(),
            None if self.needs_root => "needs root (smartctl)".into(),
            None => "--".into(),
        }
    }

    /// One display line, shared by the CLI and the TUI palette.
    pub fn line(&self) -> String {
        let dash = || "--".to_string();
        let mut s = format!(
            "{:<12} {:<10} temp={}  wear={}  power-on-hours={}  ({})",
            clean(&self.device),
            self.label(),
            self.temperature_c
                .map(|t| format!("{t:.0}°C"))
                .unwrap_or_else(dash),
            self.wear_pct.map(|w| format!("{w}%")).unwrap_or_else(dash),
            self.power_on_hours
                .map(|h| h.to_string())
                .unwrap_or_else(dash),
            clean(&self.raw)
        );
        for w in &self.warnings {
            s.push_str(&format!("\n             warning: {}", clean(w)));
        }
        s
    }
}

/// Exit status bits from smartctl(8), "EXIT STATUS".
const EXIT_DISK_FAILING: i32 = 1 << 3;
const EXIT_WARNINGS: [(i32, &str); 5] = [
    (1 << 2, "a SMART command failed or returned a bad checksum"),
    (1 << 4, "prefail attributes are at or below threshold"),
    (1 << 5, "attributes were at or below threshold in the past"),
    (1 << 6, "the device error log contains errors"),
    (1 << 7, "the self-test log contains errors"),
];

/// Query one device, with a bound: a hung smartctl must not hang
/// doctor/report/smart. stderr is kept for `needs_root` detection.
pub fn query(device: &str) -> SmartInfo {
    let mut child = match Command::new("smartctl")
        .args(["-H", "-A", "-i", "-j", "--", device])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return SmartInfo {
                raw: match e.kind() {
                    std::io::ErrorKind::NotFound => NOT_INSTALLED.into(),
                    _ => format!("could not run smartctl: {e}"),
                },
                ..parse(device, None, b"", b"")
            };
        }
    };
    // Drain both pipes on reader threads so a chatty smartctl cannot
    // deadlock on a full pipe buffer while we poll for exit.
    let stdout_handle = child.stdout.take().map(|mut so| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            use std::io::Read as _;
            let _ = so.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut se| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            use std::io::Read as _;
            let _ = se.read_to_end(&mut buf);
            buf
        })
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.map(|h| h.join());
                let _ = stderr_handle.map(|h| h.join());
                return SmartInfo {
                    raw: "smartctl timed out".into(),
                    ..parse(device, None, b"", b"")
                };
            }
            Err(_) => break None,
        }
    };
    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let code = status.and_then(|s| s.code());
    parse(device, code, &stdout, &stderr)
}

const NOT_INSTALLED: &str = "smartctl is not installed; install smartmontools";

/// Interpret smartctl's output. The exit status is a bitmask in which
/// non-zero often means "drive has problems", not "could not read", so the
/// JSON is always used and the status only adds to it.
fn parse(device: &str, code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> SmartInfo {
    let v: Value = serde_json::from_slice(stdout).unwrap_or(Value::Null);
    let code_bits = code.unwrap_or(0);

    let mut passed = v.pointer("/smart_status/passed").and_then(|p| p.as_bool());
    if code_bits & EXIT_DISK_FAILING != 0 {
        passed = Some(false);
    }

    let messages: Vec<&str> = v
        .pointer("/smartctl/messages")
        .and_then(|m| m.as_array())
        .map(|m| m.iter().filter_map(|x| x.get("string")?.as_str()).collect())
        .unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(stderr);
    let denied = |s: &str| s.contains("Permission denied") || s.contains("Operation not permitted");
    // An open-failure exit bit (1) with permission-looking stderr is root,
    // even when stdout's JSON carries no message.
    let needs_root =
        messages.iter().any(|m| denied(m)) || code_bits & 1 != 0 && denied(&stderr_text);

    let raw = match (messages.first(), code) {
        (Some(m), _) => m.to_string(),
        (None, Some(0)) => "smartctl ok".to_string(),
        (None, Some(c)) => format!("smartctl exit {c}"),
        (None, None) => "smartctl was killed".to_string(),
    };

    let status = match passed {
        Some(true) => "passed",
        Some(false) => "failed",
        None if needs_root => "needs_root",
        None => "unavailable",
    };
    SmartInfo {
        device: device.into(),
        status: status.into(),
        passed,
        temperature_c: v.pointer("/temperature/current").and_then(|t| t.as_f64()),
        power_on_hours: v.pointer("/power_on_time/hours").and_then(|h| h.as_u64()),
        wear_pct: v
            .pointer("/nvme_smart_health_information_log/percentage_used")
            .and_then(|p| p.as_u64())
            .map(|w| w.min(u8::MAX as u64) as u8),
        needs_root,
        warnings: EXIT_WARNINGS
            .iter()
            .filter(|(bit, _)| code_bits & bit != 0)
            .map(|(_, text)| text.to_string())
            .collect(),
        raw,
    }
}

/// SATA/SCSI/USB disks and NVMe namespaces, given a name from /sys/block
/// (which never lists partitions).
fn has_smart(name: &str) -> bool {
    name.starts_with("sd")
        || name.starts_with("nvme")
        || name.starts_with("mmcblk")
        || name.starts_with("xvda")
}

/// Whole disks worth asking smartctl about, as /dev paths.
fn disks() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| has_smart(n))
        .map(|n| format!("/dev/{n}"))
        // Hidden NVMe multipath devices have no /dev node.
        .filter(|p| std::path::Path::new(p).exists())
        .collect();
    out.sort();
    out
}

/// All whole block devices, queried in parallel (up to 4 at a time).
pub fn all() -> Vec<SmartInfo> {
    let mut out = Vec::new();
    for chunk in disks().chunks(4) {
        let handles: Vec<_> = chunk
            .iter()
            .map(|d| {
                let d = d.clone();
                std::thread::spawn(move || query(&d))
            })
            .collect();
        for (h, device) in handles.into_iter().zip(chunk) {
            match h.join() {
                Ok(info) => out.push(info),
                Err(_) => {
                    // A panicked worker must not silently drop a drive.
                    out.push(SmartInfo {
                        device: device.clone(),
                        passed: None,
                        temperature_c: None,
                        power_on_hours: None,
                        wear_pct: None,
                        needs_root: false,
                        warnings: Vec::new(),
                        raw: "smartctl query failed".into(),
                        status: "unavailable".into(),
                    });
                }
            }
        }
    }
    out
}

/// All drives as text. One plain sentence if none could be read.
pub fn text(infos: &[SmartInfo]) -> String {
    if infos.is_empty() {
        return "no SATA, SCSI or NVMe drives found\n".into();
    }
    if infos.iter().all(|i| i.status == "needs_root") {
        return format!(
            "Drive health not read: this needs root for all {} drives.\nRun: sudo nodewatch smart\n",
            infos.len()
        );
    }
    if infos.iter().all(|i| i.raw == NOT_INSTALLED) {
        return format!("Drive health not read: {NOT_INSTALLED}.\n");
    }
    infos.iter().map(|i| i.line() + "\n").collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEALTHY_NVME: &str = r#"{
        "smartctl": {"exit_status": 0},
        "smart_status": {"passed": true, "nvme": {"value": 0}},
        "nvme_smart_health_information_log": {"percentage_used": 7, "temperature": 41},
        "temperature": {"current": 41},
        "power_on_time": {"hours": 9123}
    }"#;

    #[test]
    fn healthy_nvme() {
        let i = parse("/dev/nvme0n1", Some(0), HEALTHY_NVME.as_bytes(), b"");
        assert_eq!(i.label(), "PASSED");
        assert_eq!(i.temperature_c, Some(41.0));
        assert_eq!(i.power_on_hours, Some(9123));
        assert_eq!(i.wear_pct, Some(7));
        assert!(!i.needs_root && i.warnings.is_empty());
    }
    #[test]
    fn failing_disk_is_failed_not_needs_root() {
        let json = br#"{"smart_status": {"passed": false}}"#;
        assert_eq!(parse("/dev/sda", Some(8), json, b"").label(), "FAILED");
        // Bit 3 alone is enough, even without usable JSON.
        let i = parse("/dev/sda", Some(8), b"", b"");
        assert_eq!(i.label(), "FAILED");
        assert!(!i.needs_root);
    }
    #[test]
    fn old_errors_keep_the_verdict_and_warn() {
        let json = br#"{"smart_status": {"passed": true}}"#;
        let i = parse("/dev/sda", Some(1 << 6), json, b"");
        assert_eq!(i.label(), "PASSED");
        assert_eq!(i.warnings.len(), 1);
        assert!(i.line().contains("error log"));
    }
    #[test]
    fn permission_denied_needs_root() {
        let json = br#"{"smartctl": {"messages": [{"string":
            "Smartctl open device: /dev/sda failed: Permission denied",
            "severity": "error"}], "exit_status": 2}}"#;
        let i = parse("/dev/sda", Some(2), json, b"");
        assert!(i.needs_root);
        assert!(i.label().contains("root"));
    }
    #[test]
    fn other_open_failures_do_not_blame_permissions() {
        let json = br#"{"smartctl": {"messages": [{"string":
            "Smartctl open device: /dev/sdz failed: No such device",
            "severity": "error"}], "exit_status": 2}}"#;
        let i = parse("/dev/sdz", Some(2), json, b"");
        assert!(!i.needs_root);
        assert_eq!(i.label(), "--");
        assert!(i.line().contains("No such device"));
    }
    #[test]
    fn permission_on_stderr_needs_root() {
        let i = parse(
            "/dev/sda",
            Some(1),
            b"",
            b"Smartctl open device: Permission denied",
        );
        assert!(i.needs_root);
    }
    #[test]
    fn nvme_and_sd_disks_are_queried() {
        assert!(
            has_smart("nvme0n1") && has_smart("sda") && has_smart("mmcblk0") && has_smart("xvda1")
        );
        assert!(!has_smart("loop0") && !has_smart("dm-0") && !has_smart("zram0"));
    }
    #[test]
    fn query_never_panics() {
        // Either smartctl present (may need root) or absent -> None.
        let _ = query("/dev/nvme0n1");
        let _ = query("/dev/nonexistent-nodewatch-test");
    }
}
