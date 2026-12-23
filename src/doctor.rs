//! System health checks: threshold alerts for disks, inodes, temps,
//! swap and load. Pure function over already-collected state so it is
//! unit-testable without touching the hardware.

use crate::{disk, system};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Severity {
    Ok,
    Warn,
    Crit,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub severity: Severity,
    pub detail: String,
}

impl Check {
    fn new(name: impl Into<String>, severity: Severity, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            severity,
            detail: detail.into(),
        }
    }
}

/// Thresholds (percent unless noted). Tuned for a heavily-loaded NUC.
#[derive(Debug, Clone, Copy)]
pub struct Thresholds {
    pub disk_warn: f64,
    pub disk_crit: f64,
    pub inode_warn: f64,
    pub inode_crit: f64,
    pub temp_warn_c: f64,
    pub temp_crit_c: f64,
    pub swap_warn: f64,
    pub swap_crit: f64,
    pub load_warn_x: f64, // load1 > load_warn_x * threads
    pub load_crit_x: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            disk_warn: 85.0,
            disk_crit: 95.0,
            inode_warn: 70.0,
            inode_crit: 90.0,
            temp_warn_c: 85.0,
            temp_crit_c: 95.0,
            swap_warn: 80.0,
            swap_crit: 95.0,
            load_warn_x: 1.0,
            load_crit_x: 2.0,
        }
    }
}

fn sev(pct: f64, warn: f64, crit: f64) -> Severity {
    if pct >= crit {
        Severity::Crit
    } else if pct >= warn {
        Severity::Warn
    } else {
        Severity::Ok
    }
}

pub fn run(thresholds: Thresholds) -> Vec<Check> {
    let mut out = Vec::new();
    if let Ok(stats) = disk::all_stats() {
        for st in &stats {
            let p = st.used_pct();
            let s = sev(p, thresholds.disk_warn, thresholds.disk_crit);
            out.push(Check::new(
                format!("disk {}", st.mount.mountpoint),
                s,
                format!(
                    "{:.0}% used ({} / {}, {} free)",
                    p,
                    disk::human(st.used),
                    disk::human(st.size),
                    disk::human(st.avail)
                ),
            ));
            let ip = st.inode_pct();
            let s = sev(ip, thresholds.inode_warn, thresholds.inode_crit);
            out.push(Check::new(
                format!("inodes {}", st.mount.mountpoint),
                s,
                format!("{ip:.0}% used"),
            ));
        }
    }
    if let Ok(sys) = system::SystemInfo::load_all() {
        for (zone, t) in &sys.temps {
            let s = if *t >= thresholds.temp_crit_c {
                Severity::Crit
            } else if *t >= thresholds.temp_warn_c {
                Severity::Warn
            } else {
                Severity::Ok
            };
            out.push(Check::new(format!("temp {zone}"), s, format!("{t:.0}°C")));
        }
        if sys.swap.total > 0 {
            let p = sys.swap.used as f64 / sys.swap.total as f64 * 100.0;
            out.push(Check::new(
                "swap",
                sev(p, thresholds.swap_warn, thresholds.swap_crit),
                format!(
                    "{:.0}% used ({} / {})",
                    p,
                    disk::human(sys.swap.used),
                    disk::human(sys.swap.total)
                ),
            ));
        }
        let load = sys.load[0];
        let threads = sys.cpu.threads.max(1) as f64;
        let s = if load > thresholds.load_crit_x * threads {
            Severity::Crit
        } else if load > thresholds.load_warn_x * threads {
            Severity::Warn
        } else {
            Severity::Ok
        };
        out.push(Check::new(
            "load",
            s,
            format!("{load:.1} ({} threads)", sys.cpu.threads),
        ));
        for d in &sys.devices {
            if let Some(w) = d.wear_pct {
                let s = if w >= 90 {
                    Severity::Crit
                } else if w >= 75 {
                    Severity::Warn
                } else {
                    Severity::Ok
                };
                out.push(Check::new(
                    format!("wear {}", d.name),
                    s,
                    format!("{w}% used"),
                ));
            }
        }
    }
    out
}

pub fn exit_code(checks: &[Check]) -> i32 {
    if checks.iter().any(|c| c.severity == Severity::Crit) {
        2
    } else if checks.iter().any(|c| c.severity == Severity::Warn) {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn severity_boundaries() {
        assert_eq!(sev(50.0, 85.0, 95.0), Severity::Ok);
        assert_eq!(sev(90.0, 85.0, 95.0), Severity::Warn);
        assert_eq!(sev(96.0, 85.0, 95.0), Severity::Crit);
    }
    #[test]
    fn exit_code_levels() {
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(exit_code(&[Check::new("x", Severity::Warn, "")]), 1);
        assert_eq!(exit_code(&[Check::new("x", Severity::Crit, "")]), 2);
    }
    #[test]
    fn doctor_runs_live() {
        // Smoke: must not panic on the real machine.
        let _ = run(Thresholds::default());
    }
}
