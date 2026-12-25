//! Health checks against thresholds: drives, inodes, temperatures, swap,
//! load and SMART. Each result says what was measured, the limits, and what
//! to run next. Anything that could not be measured is reported as unknown,
//! never left out: silence would read as healthy.

use crate::net::NetReport;
use crate::smart::SmartInfo;
use crate::{disk, system};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Severity {
    Ok,
    /// Could not be measured.
    Unknown,
    Warn,
    Crit,
}

impl Severity {
    /// Most urgent first.
    fn rank(self) -> u8 {
        match self {
            Severity::Crit => 0,
            Severity::Warn => 1,
            Severity::Unknown => 2,
            Severity::Ok => 3,
        }
    }
    pub fn tag(self) -> &'static str {
        match self {
            Severity::Ok => "OK",
            Severity::Unknown => " ?? ",
            Severity::Warn => "WARN",
            Severity::Crit => "CRIT",
        }
    }
}

/// A command worth running next. None of them change anything.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Next {
    pub command: String,
    pub why: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    /// Stable across runs, such as `disk:/`.
    pub id: String,
    pub name: String,
    pub severity: Severity,
    pub detail: String,
    /// The measurement behind the verdict, in `unit`.
    pub value: Option<f64>,
    pub unit: Option<&'static str>,
    pub warn_at: Option<f64>,
    pub crit_at: Option<f64>,
    /// Advice that is not a command.
    pub advice: Option<&'static str>,
    pub next: Vec<Next>,
}

impl Check {
    fn new(id: impl Into<String>, name: impl Into<String>, severity: Severity) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            severity,
            detail: String::new(),
            value: None,
            unit: None,
            warn_at: None,
            crit_at: None,
            advice: None,
            next: Vec::new(),
        }
    }
    /// Judge `value` against limits (reaching one is enough).
    fn measured(
        id: impl Into<String>,
        name: impl Into<String>,
        (value, unit): (f64, &'static str),
        (warn, crit): (f64, f64),
    ) -> Self {
        Self {
            value: Some((value * 10.0).round() / 10.0),
            unit: Some(unit),
            warn_at: Some(warn),
            crit_at: Some(crit),
            ..Self::new(id, name, sev(value, warn, crit))
        }
    }
    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
    fn advice(mut self, advice: &'static str) -> Self {
        if self.is_problem() {
            self.advice = Some(advice);
        }
        self
    }
    /// Suggested only if there is something to look into.
    fn next(mut self, command: impl Into<String>, why: &str) -> Self {
        if self.severity != Severity::Ok {
            self.next.push(Next {
                command: command.into(),
                why: why.into(),
            });
        }
        self
    }
    pub fn is_problem(&self) -> bool {
        matches!(self.severity, Severity::Warn | Severity::Crit)
    }
}

/// Thresholds (percent unless noted). Tuned for a heavily-loaded NUC.
#[derive(Debug, Clone, Copy)]
pub struct Thresholds {
    pub disk: (f64, f64),
    pub inode: (f64, f64),
    pub temp_c: (f64, f64),
    /// Drives throttle and wear out at lower temperatures than CPUs.
    pub drive_temp_c: (f64, f64),
    pub swap: (f64, f64),
    /// Times the number of CPU threads.
    pub load_x: (f64, f64),
    pub wear: (f64, f64),
    /// Percent of RAM used, measured as total minus available.
    pub memory: (f64, f64),
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            disk: (85.0, 95.0),
            inode: (70.0, 90.0),
            temp_c: (85.0, 95.0),
            drive_temp_c: (75.0, 85.0),
            swap: (80.0, 95.0),
            load_x: (1.0, 2.0),
            wear: (75.0, 90.0),
            memory: (85.0, 95.0),
        }
    }
}

fn sev(value: f64, warn: f64, crit: f64) -> Severity {
    if value >= crit {
        Severity::Crit
    } else if value >= warn {
        Severity::Warn
    } else {
        Severity::Ok
    }
}

/// Quote a path for a shell if it needs it.
pub fn quote(s: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "/._-+:@%,".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Measure everything, most urgent first. Borrowed readings: the
/// caller keeps its own copy for its answer instead of loading twice.
/// Also flag metrics far above this machine's own baseline
/// Optional extra context for `check_with_live`: stored baselines,
/// a live sampling window, and 1-second I/O rates. All are
/// independent; each is skipped when absent.
pub struct Extra<'a> {
    pub baselines: Option<&'a crate::state::Baselines>,
    pub live: Option<&'a [crate::live::Sample]>,
    pub io: &'a [crate::io::Rate],
    /// False when /proc/diskstats could not be read: report Unknown
    /// instead of silence.
    pub io_ok: bool,
}

impl Default for Extra<'_> {
    fn default() -> Self {
        // Tests and callers without an io sample treat io as
        // available-but-empty; gather() passes the real flag.
        Self {
            baselines: None,
            live: None,
            io: &[],
            io_ok: true,
        }
    }
}

/// (median + 2×MAD) when `baselines` is given; without baselines
/// nothing is claimed about "usual". Baselines need >= 3 samples.
/// Plus live-window anomalies computed
/// from samples taken seconds ago — no history file needed. Used
/// when stored history is too thin to baseline.
pub fn check_with_live(
    t: &Thresholds,
    disks: &Result<disk::Readings, String>,
    sys: &Result<system::SystemInfo, String>,
    smart: &[SmartInfo],
    net: &NetReport,
    extra: &Extra<'_>,
) -> Vec<Check> {
    let mut out = Vec::new();
    match disks {
        Ok(r) if !r.mounts.is_empty() || !r.failed.is_empty() => {
            let all = &r.mounts;
            for (mount, why) in &r.failed {
                let id = format!("disk:{mount}");
                out.push(
                    Check::new(id, format!("disk {mount}"), Severity::Unknown)
                        .detail(format!("mounted, but could not be read: {why}")),
                );
            }
            for st in all.iter().filter(|s| s.alias_of.is_none()) {
                check_drive(t, st, &disk::aliases(all, &st.mount.mountpoint), &mut out);
            }
        }
        Ok(_) => out.push(
            Check::new("disks", "drives", Severity::Unknown).detail("no mounted drives found"),
        ),
        Err(e) => out.push(
            Check::new("disks", "drives", Severity::Unknown).detail(format!("not checked: {e}")),
        ),
    }
    match sys {
        Ok(sys) => check_system(t, sys, &mut out),
        Err(e) => out.push(
            Check::new("system", "memory, load and temperature", Severity::Unknown)
                .detail(format!("not checked: {e}")),
        ),
    }
    check_smart(t, smart, &mut out);
    check_net(net, &mut out);
    if extra.io_ok {
        check_io(extra.io, &mut out);
    } else {
        out.push(
            Check::new("io", "drive activity", Severity::Unknown)
                .detail("not checked: /proc/diskstats could not be read"),
        );
    }
    if let Some(b) = extra.baselines {
        check_baselines(b, sys, net, &mut out);
    }
    if let Some(samples) = extra.live {
        check_live(samples, sys, &mut out);
    }
    out.sort_by_key(|c| c.severity.rank());
    out
}

/// Live-window anomalies: current sample vs the median of the
/// samples just taken. No history, no files — three samples one
/// second apart are enough to say "load just spiked".
fn check_live(
    samples: &[crate::live::Sample],
    sys: &Result<system::SystemInfo, String>,
    out: &mut Vec<Check>,
) {
    let Ok(sys) = sys else { return };
    let loads: Vec<f64> = samples.iter().map(|s| s.load1).collect();
    let cpus: Vec<f64> = samples.iter().filter_map(|s| s.cpu_pct).collect();
    let mems: Vec<f64> = samples.iter().map(|s| s.mem_used_pct).collect();
    let temps: Vec<f64> = samples.iter().filter_map(|s| s.temp_max_c).collect();
    for (label, vals, now) in [
        ("load", &loads, Some(sys.load[0])),
        ("cpu", &cpus, Some(sys.cpu.usage_pct)),
        ("memory", &mems, Some(sys.mem_used_pct())),
        (
            "temperature",
            &temps,
            sys.temps
                .iter()
                .map(|(_, c)| *c)
                .fold(None::<f64>, |acc, c| Some(acc.map_or(c, |m: f64| m.max(c)))),
        ),
    ] {
        if let Some(b) = crate::live::live_baseline(vals) {
            if let Some(now) = now {
                if crate::live::is_live_anomalous(&b, now) {
                    out.push(
                        Check::new(
                            format!("live:{label}"),
                            format!("{label} vs live window"),
                            Severity::Warn,
                        )
                        .detail(format!(
                            "{label} is {now:.1}, live median {:.1} ({} samples, MAD {:.1})",
                            b.median, b.samples, b.mad
                        ))
                        .next("nodewatch sys", "shows what is running now"),
                    );
                }
            }
        }
    }
    // Root-drive short-horizon forecast from the live window.
    if let Some(first) = samples.first() {
        if let Some(last) = samples.last() {
            if let Some(f) = crate::live::live_forecast(first, last) {
                if let Some(days) = f.days_until_full {
                    if days < 30.0 {
                        out.push(
                            Check::new("live:root-forecast", "root drive forecast", Severity::Warn)
                                .detail(format!(
                                    "growing {:.1} GiB/day over {}s — full in ~{days:.0} days",
                                    f.bytes_per_day / (1024.0 * 1024.0 * 1024.0),
                                    f.window_secs
                                ))
                                .next("nodewatch scan /", "finds what is growing"),
                        );
                    }
                }
            }
        }
    }
}

/// "Unusual for this machine" checks: current reading vs its own
/// 7-day median. Warn only; absolute thresholds above still own Crit.
fn check_baselines(
    b: &crate::state::Baselines,
    sys: &Result<system::SystemInfo, String>,
    net: &NetReport,
    out: &mut Vec<Check>,
) {
    let Ok(sys) = sys else { return };
    if let (Some(base), Some(now)) = (b.load1, sys.load.first()) {
        if crate::state::is_anomalous(&base, *now) {
            out.push(
                Check::new("baseline:load", "load vs baseline", Severity::Warn)
                    .detail(format!(
                        "load 1m is {:.1}, usual median {:.1} ({} samples, MAD {:.1})",
                        now, base.median, base.samples, base.mad
                    ))
                    .next("nodewatch sys", "shows what is running now"),
            );
        }
    }
    for (label, now, base) in [
        ("cpu", sys.cpu.usage_pct, b.cpu_pct),
        ("mem", sys.mem_used_pct(), b.mem_used_pct),
    ] {
        if let Some(base) = base {
            if crate::state::is_anomalous(&base, now) {
                out.push(
                    Check::new(
                        format!("baseline:{label}"),
                        format!("{label} vs baseline"),
                        Severity::Warn,
                    )
                    .detail(format!(
                        "{label} is {now:.0}%, usual median {:.0}% ({} samples)",
                        base.median, base.samples
                    ))
                    .next("nodewatch sys", "shows what is using it"),
                );
            }
        }
    }
    if let Some(base) = b.listeners {
        if crate::state::is_anomalous(&base, net.listeners.len() as f64)
            && net.listeners.len() as i64 - base.median.round() as i64 >= 3
        {
            out.push(
                Check::new(
                    "baseline:net-listeners",
                    "listeners vs baseline",
                    Severity::Warn,
                )
                .detail(format!(
                    "{} listeners now, usual median {:.0} ({} samples, MAD {:.0})",
                    net.listeners.len(),
                    base.median,
                    base.samples,
                    base.mad
                ))
                .next("nodewatch net", "lists who is listening and on what"),
            );
        }
    }
}

/// Sustained disk write rates: a drive writing at CI speed is
/// healthy, but a non-CI drive pegged at > 20 MiB/s is worth a Warn.
/// Warn only — a fast drive is not an unhealthy drive.
fn check_io(rates: &[crate::io::Rate], out: &mut Vec<Check>) {
    const WARN_WRITE_BPS: f64 = 20.0 * 1024.0 * 1024.0;
    for r in rates {
        let write_bps = r.write_kbs * 1024.0;
        if write_bps >= WARN_WRITE_BPS {
            out.push(
                Check::new(
                    format!("io:{}", r.device),
                    format!("{} write rate", r.device),
                    Severity::Warn,
                )
                .detail(format!(
                    "writing {:.1} MiB/s ({} writes/s)",
                    write_bps / (1024.0 * 1024.0),
                    r.writes_per_sec.round() as u64
                ))
                .next("nodewatch writers", "shows who is writing"),
            );
        }
    }
}

/// Failed systemd units and non-running containers are problems, not
/// noise: a unit in `failed` state or a container that is not `Up` has
/// something to say. Missing sources (no systemctl/docker) are Unknown.
fn check_net(net: &NetReport, out: &mut Vec<Check>) {
    if !net.sources_failed.is_empty() {
        out.push(
            Check::new("net", "network and services", Severity::Unknown).detail(format!(
                "not checked: {} could not be read",
                net.sources_failed.join(", ")
            )),
        );
        return;
    }
    if net.unavailable {
        out.push(
            Check::new("net", "network and services", Severity::Unknown)
                .detail("not checked: no /proc/net, systemctl or docker available"),
        );
        return;
    }
    for u in &net.failed_units {
        out.push(
            Check::new(
                format!("unit:{}", u.unit),
                format!("service {}", u.unit),
                Severity::Warn,
            )
            .detail(format!("systemd unit is failed ({})", u.scope))
            .next(
                format!("systemctl status {}", u.unit),
                "shows why it failed",
            ),
        );
    }
    for c in &net.containers {
        if !c.status.starts_with("Up") {
            out.push(
                Check::new(
                    format!("container:{}", c.name),
                    format!("container {}", c.name),
                    Severity::Warn,
                )
                .detail(format!("not running: {}", c.status))
                .next(format!("docker logs {}", c.name), "shows why it stopped"),
            );
        }
    }
    if net.failed_units.is_empty() && net.containers.iter().all(|c| c.status.starts_with("Up")) {
        out.push(
            Check::new("net", "network and services", Severity::Ok).detail(format!(
                "{} listeners, {} containers up",
                net.listeners.len(),
                net.containers
                    .iter()
                    .filter(|c| c.status.starts_with("Up"))
                    .count()
            )),
        );
    }
}

fn check_drive(t: &Thresholds, st: &disk::Stats, also: &[&str], out: &mut Vec<Check>) {
    let mount = &st.mount.mountpoint;
    let path = quote(mount);
    let also = match also {
        [] => String::new(),
        a => format!(" (also mounted at {})", a.join(", ")),
    };
    if st.size == 0 && st.used == 0 && st.avail == 0 {
        // A zero-size drive was never measured, not a healthy 0% drive.
        out.push(
            Check::new(
                format!("disk:{mount}"),
                format!("disk {mount}"),
                Severity::Unknown,
            )
            .detail("not checked: drive reported no size"),
        );
        return;
    }
    out.push(
        Check::measured(
            format!("disk:{mount}"),
            format!("disk {mount}"),
            (st.used_pct(), "%"),
            t.disk,
        )
        .detail(format!(
            "{:.0}% full, {} free of {}{also}",
            st.used_pct(),
            disk::human(st.avail),
            disk::human(st.size)
        ))
        .next("nodewatch prune", "lists what is safe to delete")
        .next(
            format!("nodewatch scan {path}"),
            "shows what uses the space",
        )
        .next(
            format!("nodewatch writers {path}"),
            "shows what is writing there now",
        ),
    );
    if let Some(pct) = st.inode_pct() {
        out.push(
            Check::measured(
                format!("inodes:{mount}"),
                format!("inodes {mount}"),
                (pct, "%"),
                t.inode,
            )
            .detail(format!("{pct:.0}% of file slots used{also}"))
            .next(
                format!("nodewatch scan {path} --by files"),
                "finds folders with very many small files",
            ),
        );
    }
}

fn check_system(t: &Thresholds, sys: &system::SystemInfo, out: &mut Vec<Check>) {
    if sys.temps.is_empty() {
        out.push(
            Check::new("temp", "temperature", Severity::Unknown)
                .detail("not checked: no sensors found"),
        );
    }
    for (sensor, c) in &sys.temps {
        let zone = sensor.split(' ').next().unwrap_or(sensor);
        // Drive sensors warn earlier than CPUs; everything else (CPU,
        // mainboard, GPU) uses the CPU limits.
        let label = system::sensor_label(sensor);
        let limits = if label.starts_with("nvme") {
            t.drive_temp_c
        } else {
            t.temp_c
        };
        out.push(
            Check::measured(
                format!("temp:{zone}"),
                format!("temperature {label}"),
                (*c, "°C"),
                limits,
            )
            .detail(format!("{c:.0}°C (warns at {:.0}°C)", limits.0))
            .advice("usually follows load; if it stays high when idle, check the fan and vents"),
        );
    }
    for d in &sys.devices {
        if let Some(c) = d.temp_c {
            out.push(
                Check::measured(
                    format!("temp:{}", d.name),
                    format!("temperature {}", d.name),
                    (c, "°C"),
                    t.drive_temp_c,
                )
                .detail(format!("{c:.0}°C (warns at {:.0}°C)", t.drive_temp_c.0))
                .advice("heavy disk use heats drives; if it stays high, improve airflow"),
            );
        } else if d.name.starts_with("nvme") {
            // A missing sensor is unknown, not silence.
            out.push(
                Check::new(
                    format!("temp:{}", d.name),
                    format!("temperature {}", d.name),
                    Severity::Unknown,
                )
                .detail("not checked: no temperature sensor for this drive"),
            );
        }
    }
    if sys.mem.total > 0 {
        let pct = sys.mem_used_pct();
        out.push(
            Check::measured("memory", "memory", (pct, "%"), t.memory)
                .detail(format!(
                    "{pct:.0}% used ({} of {}), {} available",
                    disk::human(sys.mem.total - sys.mem.available),
                    disk::human(sys.mem.total),
                    disk::human(sys.mem.available)
                ))
                .next("nodewatch sys --by mem", "shows what uses the most memory"),
        );
    }
    if sys.swap.total > 0 {
        let pct = sys.swap.used as f64 / sys.swap.total as f64 * 100.0;
        out.push(
            Check::measured("swap", "swap", (pct, "%"), t.swap)
                .detail(format!(
                    "{pct:.0}% used ({} of {}), {} memory available",
                    disk::human(sys.swap.used),
                    disk::human(sys.swap.total),
                    disk::human(sys.mem.available)
                ))
                .next("nodewatch sys --by mem", "shows what uses the most memory"),
        );
    }
    if cfg!(not(unix)) {
        out.push(
            Check::new("load", "load", Severity::Unknown)
                .detail("not checked: this system does not measure it"),
        );
    } else {
        let threads = sys.cpu.threads.max(1) as f64;
        let limits = (t.load_x.0 * threads, t.load_x.1 * threads);
        out.push(
            Check::measured("load", "load", (sys.load[0], "tasks"), limits)
                .detail(format!(
                    "{:.0} tasks running or waiting, for {threads} CPU threads",
                    sys.load[0]
                ))
                .next("nodewatch sys", "shows the busiest processes")
                .next("nodewatch io", "shows whether a drive is the bottleneck"),
        );
    }
}

fn check_smart(t: &Thresholds, drives: &[SmartInfo], out: &mut Vec<Check>) {
    if drives.is_empty() {
        out.push(
            Check::new("smart", "drive health", Severity::Unknown)
                .detail("not checked: no drives that report it were found"),
        );
    }
    let mut unread: Vec<&SmartInfo> = Vec::new();
    for d in drives {
        let id = |k: &str| format!("{k}:{}", d.device);
        let name = format!("health {}", d.device);
        match d.passed {
            Some(false) => out.push(
                Check::new(id("smart"), name, Severity::Crit)
                    .detail("SMART says this drive is failing")
                    .advice("back up its data now and replace the drive"),
            ),
            _ if !d.warnings.is_empty() => out.push(
                Check::new(id("smart"), name, Severity::Warn)
                    .detail(format!("SMART: {}", d.warnings.join("; ")))
                    .advice("make sure its data is backed up, and watch for changes"),
            ),
            Some(true) => {
                out.push(Check::new(id("smart"), name, Severity::Ok).detail("SMART passed"))
            }
            None => unread.push(d),
        }
        if let Some(w) = d.wear_pct {
            out.push(
                Check::measured(
                    id("wear"),
                    format!("wear {}", d.device),
                    (w as f64, "%"),
                    t.wear,
                )
                .detail(format!("{w}% of its rated life used"))
                .advice("plan to replace the drive"),
            );
        }
    }
    // One Unknown per unread drive: one drive's reason must not be
    // attributed to every drive.
    for d in &unread {
        let check = Check::new(
            format!("smart:{}", d.device),
            format!("health {}", d.device),
            Severity::Unknown,
        );
        out.push(if d.needs_root {
            check
                .detail(format!("not checked for {}: needs root", d.device))
                .next("sudo nodewatch smart", "reads drive health")
        } else {
            check.detail(format!("not checked for {}: {}", d.device, d.raw))
        });
    }
}

pub fn count(checks: &[Check], s: Severity) -> usize {
    checks.iter().filter(|c| c.severity == s).count()
}

/// The worst verdict: "crit", "warn", "unknown" (nothing measured) or "ok".
/// Any unmeasured check keeps the verdict from reading as healthy.
pub fn overall(checks: &[Check]) -> &'static str {
    match exit_code(checks) {
        2 => "crit",
        1 => "warn",
        _ if count(checks, Severity::Unknown) > 0 => "unknown",
        _ if count(checks, Severity::Ok) == 0 => "unknown",
        _ => "ok",
    }
}

pub fn exit_code(checks: &[Check]) -> u8 {
    if count(checks, Severity::Crit) > 0 {
        2
    } else if count(checks, Severity::Warn) > 0 {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{Mount, Stats};

    fn drive(mount: &str, used: u64, alias_of: Option<&str>) -> Stats {
        Stats {
            mount: Mount {
                device: "/dev/x".into(),
                mountpoint: mount.into(),
                fstype: "vfat".into(),
                options: String::new(),
            },
            size: 100,
            used,
            avail: 100 - used,
            inodes: None,
            inodes_used: None,
            alias_of: alias_of.map(String::from),
        }
    }
    fn smart(device: &str, passed: Option<bool>, needs_root: bool, wear: Option<u8>) -> SmartInfo {
        SmartInfo {
            device: device.into(),
            passed,
            temperature_c: None,
            power_on_hours: None,
            wear_pct: wear,
            needs_root,
            warnings: Vec::new(),
            raw: String::new(),
            status: String::new(),
        }
    }
    fn find<'a>(checks: &'a [Check], id: &str) -> &'a Check {
        checks
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
    }

    #[test]
    fn severity_boundaries() {
        assert_eq!(sev(50.0, 85.0, 95.0), Severity::Ok);
        assert_eq!(sev(85.0, 85.0, 95.0), Severity::Warn);
        assert_eq!(sev(95.0, 85.0, 95.0), Severity::Crit);
    }
    #[test]
    fn unmeasured_is_reported_not_hidden() {
        let t = Thresholds::default();
        let disks: Result<disk::Readings, String> = Err("no /proc".into());
        let sys: Result<system::SystemInfo, String> = Err("no /proc".into());
        let no_net = NetReport {
            listeners: vec![],
            failed_units: vec![],
            containers: vec![],
            unavailable: true,
            sources_failed: vec![],
        };
        let checks = check_with_live(
            &t,
            &disks,
            &sys,
            &[smart("/dev/sda", None, true, None)],
            &no_net,
            &Extra::default(),
        );
        assert_eq!(checks.len(), 4, "disks, system, smart, net");
        assert!(checks.iter().all(|c| c.severity == Severity::Unknown));
        assert!(find(&checks, "smart:/dev/sda")
            .detail
            .contains("needs root"));
        assert_eq!(exit_code(&checks), 0, "unknown is not a failure");
        let none: Result<disk::Readings, String> = Ok(Default::default());
        let err: Result<system::SystemInfo, String> = Err(String::new());
        let none = check_with_live(&t, &none, &err, &[], &no_net, &Extra::default());
        assert_eq!(find(&none, "disks").severity, Severity::Unknown);
        assert_eq!(find(&none, "smart").severity, Severity::Unknown);
        let failed = disk::Readings {
            failed: vec![("/usb".into(), "I/O error".into())],
            ..Default::default()
        };
        let ok: Result<disk::Readings, String> = Ok(failed);
        let checks = check_with_live(&t, &ok, &err, &[], &no_net, &Extra::default());
        assert_eq!(find(&checks, "disk:/usb").severity, Severity::Unknown);
    }
    #[test]
    fn problems_come_first_with_a_next_step() {
        let disks = vec![
            drive("/ok", 10, None),
            drive("/my data", 97, None),
            drive("/bind", 97, Some("/my data")),
        ];
        let readings = disk::Readings {
            mounts: disks,
            failed: Vec::new(),
        };
        let disks: Result<disk::Readings, String> = Ok(readings);
        let err: Result<system::SystemInfo, String> = Err(String::new());
        let checks = check_with_live(
            &Thresholds::default(),
            &disks,
            &err,
            &[
                smart("/dev/sda", Some(false), false, None),
                smart("/dev/nvme0n1", Some(true), false, Some(80)),
            ],
            &NetReport {
                listeners: vec![],
                failed_units: vec![],
                containers: vec![],
                unavailable: true,
                sources_failed: vec![],
            },
            &Extra::default(),
        );
        assert!(checks[0].is_problem() && !checks.last().unwrap().is_problem());
        let full = find(&checks, "disk:/my data");
        assert_eq!((full.severity, full.value), (Severity::Crit, Some(97.0)));
        assert!(full.detail.contains("also mounted at /bind"));
        assert!(full
            .next
            .iter()
            .any(|n| n.command == "nodewatch scan '/my data'"));
        assert!(
            !checks.iter().any(|c| c.id == "disk:/bind"),
            "counted twice"
        );
        assert!(!checks.iter().any(|c| c.id.starts_with("inodes:")));
        assert!(find(&checks, "disk:/ok").next.is_empty());
        assert_eq!(find(&checks, "smart:/dev/sda").severity, Severity::Crit);
        assert_eq!(find(&checks, "wear:/dev/nvme0n1").severity, Severity::Warn);
        assert_eq!((exit_code(&checks), overall(&checks)), (2, "crit"));
    }
    #[test]
    fn memory_pressure_warns_and_crits() {
        let sys_with_mem = |total: u64, available: u64| crate::system::SystemInfo {
            hostname: String::new(),
            os: String::new(),
            kernel: String::new(),
            uptime_secs: 0,
            load: [0.0; 3],
            cpu: crate::system::CpuInfo {
                model: String::new(),
                cores: 0,
                threads: 0,
                max_mhz: None,
                flags: vec![],
                usage_pct: 0.0,
                freq_mhz: vec![],
            },
            mem: crate::system::MemInfo {
                total,
                used: total - available,
                free: 0,
                available,
                cached: 0,
                buffers: 0,
            },
            swap: crate::system::MemInfo {
                total: 0,
                used: 0,
                free: 0,
                available: 0,
                cached: 0,
                buffers: 0,
            },
            devices: vec![],
            temps: vec![("cpu".to_string(), 40.0)],
        };
        let mut out = Vec::new();
        check_system(&Thresholds::default(), &sys_with_mem(1000, 40), &mut out);
        let c = find(&out, "memory");
        assert_eq!(c.severity, Severity::Crit, "96% used is critical");
        assert!(c.next.iter().any(|n| n.command == "nodewatch sys --by mem"));
        out.clear();
        check_system(&Thresholds::default(), &sys_with_mem(1000, 100), &mut out);
        assert_eq!(find(&out, "memory").severity, Severity::Warn);
        out.clear();
        check_system(&Thresholds::default(), &sys_with_mem(0, 0), &mut out);
        assert!(
            !out.iter().any(|c| c.id == "memory"),
            "unmeasured RAM is not reported as a memory check"
        );
    }

    #[test]
    fn io_write_rate_warns_only_above_threshold() {
        let mut out = Vec::new();
        check_io(
            &[
                crate::io::Rate {
                    device: "fast".into(),
                    read_kbs: 0.0,
                    write_kbs: 25_000.0,
                    reads_per_sec: 0.0,
                    writes_per_sec: 100.0,
                },
                crate::io::Rate {
                    device: "slow".into(),
                    read_kbs: 0.0,
                    write_kbs: 100.0,
                    reads_per_sec: 0.0,
                    writes_per_sec: 1.0,
                },
            ],
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "io:fast");
        assert_eq!(out[0].severity, Severity::Warn);
        assert!(out[0].next.iter().any(|n| n.command == "nodewatch writers"));
    }

    #[test]
    fn listener_baseline_warns_only_on_a_real_spike() {
        use crate::net::Listener;
        let base = crate::state::Baselines {
            load1: None,
            cpu_pct: None,
            mem_used_pct: None,
            listeners: Some(crate::state::Baseline {
                median: 10.0,
                mad: 1.0,
                samples: 5,
                window_secs: 7 * 86_400,
            }),
            window_secs: 7 * 86_400,
        };
        let net = |n: usize| NetReport {
            listeners: (0..n)
                .map(|_| Listener {
                    proto: "tcp".into(),
                    addr: "0.0.0.0".into(),
                    port: 1,
                    pid: None,
                    process: None,
                })
                .collect(),
            failed_units: vec![],
            containers: vec![],
            unavailable: false,
            sources_failed: vec![],
        };
        let empty_sys = Ok(system::SystemInfo {
            hostname: String::new(),
            os: String::new(),
            kernel: String::new(),
            uptime_secs: 0,
            load: [0.0; 3],
            cpu: system::CpuInfo {
                model: String::new(),
                cores: 0,
                threads: 0,
                max_mhz: None,
                flags: vec![],
                usage_pct: 0.0,
                freq_mhz: vec![],
            },
            mem: system::MemInfo {
                total: 0,
                used: 0,
                free: 0,
                available: 0,
                cached: 0,
                buffers: 0,
            },
            swap: system::MemInfo {
                total: 0,
                used: 0,
                free: 0,
                available: 0,
                cached: 0,
                buffers: 0,
            },
            devices: vec![],
            temps: vec![],
        });
        let mut out = Vec::new();
        check_baselines(&base, &empty_sys, &net(20), &mut out);
        assert!(
            out.iter().any(|c| c.id == "baseline:net-listeners"),
            "{out:?}"
        );
        out.clear();
        check_baselines(&base, &empty_sys, &net(11), &mut out);
        assert!(
            !out.iter().any(|c| c.id == "baseline:net-listeners"),
            "one extra listener is not a spike"
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("/mnt/a-b_1"), "/mnt/a-b_1");
        assert_eq!(quote("/a b"), "'/a b'");
        assert_eq!(quote("/it's; rm"), r"'/it'\''s; rm'");
    }
    #[test]
    fn doctor_runs_live() {
        assert!(!check_with_live(
            &Thresholds::default(),
            &Err("no /proc".into()),
            &Err("no /proc".into()),
            &[],
            &NetReport {
                listeners: vec![],
                failed_units: vec![],
                containers: vec![],
                unavailable: true,
                sources_failed: vec![],
            },
            &Extra::default(),
        )
        .is_empty());
    }
}
