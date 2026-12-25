//! Full-machine state from /proc and /sys — no external tools.
//! CPU/RAM/processes/IO/uptime/temps, plus block-device inventory with
//! NVMe wear where sysfs exposes it (smartctl needs root for the rest).

use anyhow::{Context, Result};
use serde::Serialize;
#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::fs;
use std::time::{Duration, Instant};

impl SystemInfo {
    /// Percent of memory used, by `total - available` (the df-style view).
    pub fn mem_used_pct(&self) -> f64 {
        if self.mem.total > 0 {
            100.0 * self.mem.total.saturating_sub(self.mem.available) as f64 / self.mem.total as f64
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemInfo {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub uptime_secs: u64,
    pub load: [f64; 3],
    pub cpu: CpuInfo,
    pub mem: MemInfo,
    pub swap: MemInfo,
    pub devices: Vec<Device>,
    pub temps: Vec<(String, f64)>, // (zone, celsius)
}

#[derive(Debug, Clone, Serialize)]
pub struct CpuInfo {
    pub model: String,
    pub cores: usize,
    pub threads: usize,
    pub max_mhz: Option<f64>,
    pub flags: Vec<String>,
    pub usage_pct: f64, // since boot (idle share)
    pub freq_mhz: Vec<Option<f64>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemInfo {
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub available: u64,
    pub cached: u64,
    pub buffers: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Device {
    pub name: String, // e.g. "sda"
    pub size_bytes: u64,
    pub transport: String,
    pub model: String,
    pub serial: String,
    pub kind: String, // "nvme" | "sata" | "usb" | "unknown"
    pub wear_pct: Option<u8>,
    pub temp_c: Option<f64>,
    pub firmware: String,
}

#[cfg(target_os = "linux")]
impl SystemInfo {
    pub fn load_all() -> Result<Self> {
        // One /proc/meminfo pass feeds both memory and swap.
        let (mem, swap) = read_mem_and_swap()?;
        Ok(Self {
            hostname: fs::read_to_string("/etc/hostname")
                .map(|s| s.trim().to_string())
                .context("read /etc/hostname")?,
            os: read_os_release("PRETTY_NAME"),
            kernel: fs::read_to_string("/proc/sys/kernel/osrelease")
                .map(|s| s.trim().to_string())
                .context("read /proc/sys/kernel/osrelease")?,
            uptime_secs: read_uptime().context("read /proc/uptime")?,
            load: read_loadavg().context("read /proc/loadavg")?,
            cpu: read_cpu()?,
            mem,
            swap,
            devices: read_devices(),
            temps: read_temps(),
        })
    }
}

#[cfg(target_os = "linux")]
fn read_os_release(key: &str) -> String {
    if let Ok(data) = fs::read_to_string("/etc/os-release") {
        for line in data.lines() {
            // Require the `=` so a longer key sharing the prefix does not match.
            if let Some(rest) = line.strip_prefix(&format!("{key}=")) {
                return rest.trim().trim_matches('"').to_string();
            }
        }
    }
    String::new()
}

#[cfg(target_os = "linux")]
fn read_uptime() -> Result<u64> {
    fs::read_to_string("/proc/uptime")?
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .map(|f| f as u64)
        .ok_or_else(|| anyhow::anyhow!("no uptime in /proc/uptime"))
}

#[cfg(target_os = "linux")]
fn read_loadavg() -> Result<[f64; 3]> {
    let mut out = [0.0; 3];
    let mut n = 0;
    for p in fs::read_to_string("/proc/loadavg")?
        .split_whitespace()
        .take(3)
    {
        out[n] = p.parse()?;
        n += 1;
    }
    (n == 3)
        .then_some(out)
        .ok_or_else(|| anyhow::anyhow!("short /proc/loadavg"))
}

#[cfg(target_os = "linux")]
fn read_cpu() -> Result<CpuInfo> {
    let info = fs::read_to_string("/proc/cpuinfo").context("read /proc/cpuinfo")?;
    let model = info
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
        .unwrap_or_else(|| "unknown model".into());
    let threads = info.lines().filter(|l| l.starts_with("processor")).count();
    // /proc/cpuinfo has no core count on ARM; sysfs does. If any topology
    // read fails the count is incomplete, so fall back to threads.
    let (mut seen, mut complete) = (std::collections::HashSet::new(), true);
    for i in 0..threads {
        let id = |f| {
            let p = format!("/sys/devices/system/cpu/cpu{i}/topology/{f}");
            fs::read_to_string(p).ok().map(|v| v.trim().to_string())
        };
        match (id("physical_package_id"), id("core_id")) {
            (Some(p), Some(c)) => {
                seen.insert((p, c));
            }
            _ => complete = false,
        }
    }
    let cores = if complete && !seen.is_empty() {
        seen.len()
    } else {
        threads
    };
    // Heterogeneous (big.LITTLE) systems: take the fastest, not cpu0's.
    let max_mhz = (0..threads)
        .filter_map(|i| {
            fs::read_to_string(format!(
                "/sys/devices/system/cpu/cpu{i}/cpufreq/cpuinfo_max_freq"
            ))
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|hz| hz / 1000.0)
        })
        .fold(None, |best: Option<f64>, v| {
            Some(best.map_or(v, |b| b.max(v)))
        });
    let flags: Vec<String> = info
        .lines()
        .find(|l| l.starts_with("flags"))
        .and_then(|l| {
            l.split_once(':')
                .map(|(_, v)| v.split_whitespace().map(|s| s.to_string()).collect())
        })
        .unwrap_or_default();
    // usage since boot: idle / total
    let usage = read_cpu_usage();
    let freq_mhz: Vec<Option<f64>> = (0..threads)
        .map(|i| {
            fs::read_to_string(format!(
                "/sys/devices/system/cpu/cpu{i}/cpufreq/scaling_cur_freq"
            ))
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|hz| hz / 1000.0)
        })
        .collect();
    Ok(CpuInfo {
        model,
        cores,
        threads,
        max_mhz,
        flags,
        usage_pct: usage.unwrap_or(0.0),
        freq_mhz,
    })
}

#[cfg(target_os = "linux")]
fn read_cpu_usage() -> Option<f64> {
    let line = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| s.lines().next().map(str::to_owned))?;
    cpu_usage_from_line(&line)
}

#[cfg(target_os = "linux")]
fn cpu_usage_from_line(line: &str) -> Option<f64> {
    let mut vals = [0u64; 8];
    let mut n = 0;
    for v in line.split_whitespace().skip(1).take(8) {
        if n == 8 {
            break;
        }
        vals[n] = v.parse().ok()?;
        n += 1;
    }
    if n < 4 {
        return None;
    }
    let total: u64 = vals.iter().sum();
    if total == 0 {
        return None;
    }
    Some((1.0 - (vals[3] + vals[4]) as f64 / total as f64) * 100.0)
}

#[cfg(target_os = "linux")]
fn read_mem_and_swap() -> Result<(MemInfo, MemInfo)> {
    let m = parse_meminfo()?;
    let need = |k: &str| -> Result<u64> {
        m.get(k)
            .copied()
            .map(|v| v * 1024)
            .ok_or_else(|| anyhow::anyhow!("{k} missing from /proc/meminfo"))
    };
    let total = need("MemTotal")?;
    let free = need("MemFree")?;
    let avail = need("MemAvailable")?;
    let cached = m.get("Cached").copied().unwrap_or(0) * 1024;
    let buffers = m.get("Buffers").copied().unwrap_or(0) * 1024;
    let swap_total = need("SwapTotal")?;
    let swap_free = need("SwapFree")?;
    Ok((
        MemInfo {
            total,
            used: total
                .saturating_sub(free)
                .saturating_sub(cached)
                .saturating_sub(buffers),
            free,
            available: avail,
            cached,
            buffers,
        },
        MemInfo {
            total: swap_total,
            used: swap_total.saturating_sub(swap_free),
            free: swap_free,
            available: swap_free,
            cached: 0,
            buffers: 0,
        },
    ))
}

#[cfg(target_os = "linux")]
fn parse_meminfo() -> Result<BTreeMap<String, u64>> {
    let mut map = BTreeMap::new();
    for line in fs::read_to_string("/proc/meminfo")
        .context("read /proc/meminfo")?
        .lines()
    {
        if let Some((k, rest)) = line.split_once(':') {
            if let Some(v) = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
            {
                map.insert(k.trim().to_string(), v);
            }
        }
    }
    Ok(map)
}

#[cfg(target_os = "linux")]
fn read_devices() -> Vec<Device> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/block") else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("loop") || name.starts_with("ram") {
            continue;
        }
        // Only whole disks: /sys/block/<name> exists and it's not a partition.
        let base = format!("/sys/block/{name}");
        if fs::read_to_string(format!("{base}/partition"))
            .map(|s| s.trim() != "0")
            .unwrap_or(false)
        {
            continue; // partition
        }
        // A device whose size cannot be read is unknown, not zero-size.
        let Some(size_sectors) = fs::read_to_string(format!("{base}/size"))
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        else {
            continue;
        };
        // `size` was readable, so this path exists; the partition check above
        // already proved it is a whole disk. Do not stat it again.
        let model = read_sysfs(&format!("{base}/device/model"));
        let serial = read_sysfs(&format!("{base}/device/serial"));
        let firmware = read_sysfs(&format!("{base}/device/rev"));
        let transport = read_sysfs(&format!("{base}/device/transport"));
        // sdX says nothing about the bus; the device path does.
        let on_usb = fs::canonicalize(&base).is_ok_and(|p| p.to_string_lossy().contains("/usb"));
        let kind = if name.starts_with("nvme") {
            "nvme"
        } else if transport == "usb" || on_usb {
            "usb"
        } else if transport == "ata" || name.starts_with("sd") {
            "sata"
        } else {
            "unknown"
        };
        let (wear_pct, temp_c) = if name.starts_with("nvme") {
            nvme_health(&name)
        } else {
            (None, None)
        };
        out.push(Device {
            name,
            size_bytes: size_sectors * 512,
            transport: if transport.is_empty() {
                kind.to_string()
            } else {
                transport
            },
            model,
            serial,
            firmware,
            kind: kind.to_string(),
            wear_pct,
            temp_c,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn read_sysfs(p: &str) -> String {
    fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// NVMe temperature from the drive's hwmon entry. The kernel does not expose
/// wear; `smart` reads that, as root.
#[cfg(target_os = "linux")]
fn nvme_health(name: &str) -> (Option<u8>, Option<f64>) {
    let temp = fs::read_dir(format!("/sys/block/{name}/device"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("hwmon"))
        .find_map(|e| {
            let milli = fs::read_to_string(e.path().join("temp1_input")).ok()?;
            Some(milli.trim().parse::<i64>().ok()? as f64 / 1000.0)
        });
    (None, temp)
}

/// (idle, total) CPU ticks since boot. None off Linux.
pub fn cpu_ticks() -> Option<(u64, u64)> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    // First 8 fields only: guest time is already inside user time. A
    // dropped unparseable field would compress the vector, so require
    // exactly 8.
    let vals: Vec<u64> = stat
        .lines()
        .next()?
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|v| v.parse().ok())
        .collect::<Option<Vec<_>>>()?;
    if vals.len() != 8 {
        return None;
    }
    Some((vals[3] + vals[4], vals.iter().sum()))
}

/// CPU use of the whole machine between two readings, 0 to 100.
pub fn cpu_pct_between(before: (u64, u64), after: (u64, u64)) -> Option<f64> {
    let total = after.1.checked_sub(before.1).filter(|t| *t > 0)?;
    let idle = after.0.saturating_sub(before.0).min(total);
    Some((1.0 - idle as f64 / total as f64) * 100.0)
}

/// What a sensor measures, in words.
pub fn sensor_label(sensor: &str) -> String {
    let kind = sensor
        .split_once('(')
        .map_or(sensor, |(_, k)| k.trim_end_matches(')'));
    match kind {
        "x86_pkg_temp" | "cpu-thermal" | "cpu_thermal" => "CPU".into(),
        "acpitz" => "mainboard".into(),
        k if k.starts_with("iwlwifi") => "Wi-Fi".into(),
        k if k.starts_with("nvme") => "nvme".into(),
        k => k.to_string(),
    }
}

/// Longest command line worth passing on.
pub const MAX_COMMAND: usize = 300;

/// Command line of a process, secrets masked. None if it has none or is gone.
/// Linux reads /proc/<pid>/cmdline; other platforms use sysinfo's cmd().
#[cfg(target_os = "linux")]
pub fn command_line(pid: u32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = raw
        .split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    (!args.is_empty()).then(|| crate::redact::redact(&args))
}

#[cfg(not(target_os = "linux"))]
pub fn command_line(pid: u32) -> Option<String> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let p = sys.processes().values().find(|p| p.pid().as_u32() == pid)?;
    let args: Vec<String> = p
        .cmd()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    (!args.is_empty()).then(|| crate::redact::redact(&args))
}

#[cfg(target_os = "linux")]
fn read_temps() -> Vec<(String, f64)> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/class/thermal") {
        for e in entries.flatten() {
            let zone = e.file_name().to_string_lossy().into_owned();
            if !zone.starts_with("thermal_zone") {
                continue;
            }
            if let Ok(t) = fs::read_to_string(format!("/sys/class/thermal/{zone}/temp")) {
                if let Ok(milli) = t.trim().parse::<i64>() {
                    let ty = fs::read_to_string(format!("/sys/class/thermal/{zone}/type"))
                        .unwrap_or_default();
                    out.push((format!("{zone} ({})", ty.trim()), milli as f64 / 1000.0));
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcStat {
    pub pid: u32,
    pub name: String,
    pub cpu_pct: f64, // current use; 100 = one full core
    pub mem_pct: f64,
    pub rss_kb: u64,
    pub state: String,
}

/// Shortest window that gives a usable CPU rate (ticks are 10 ms).
pub const MIN_CPU_WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ProcSort {
    Cpu,
    Mem,
}

/// A short sample of what the machine is doing now.
pub struct Activity {
    /// Whole machine, 0 to 100. None off Linux.
    pub cpu_pct: Option<f64>,
    pub procs: Vec<ProcStat>,
}

/// Measure for `MIN_CPU_WINDOW` and return the top `n` processes.
pub fn activity(n: usize, by: ProcSort) -> Activity {
    let mut sampler = ProcSampler::new();
    sampler.sample(n);
    let before = cpu_ticks();
    std::thread::sleep(MIN_CPU_WINDOW);
    let after = cpu_ticks();
    let keep = match by {
        ProcSort::Cpu => n,
        ProcSort::Mem => usize::MAX,
    };
    let mut procs = sampler.sample(keep).unwrap_or_default();
    if by == ProcSort::Mem {
        procs.sort_by_key(|p| std::cmp::Reverse(p.rss_kb));
        procs.truncate(n);
    }
    Activity {
        cpu_pct: before.zip(after).and_then(|(b, a)| cpu_pct_between(b, a)),
        procs,
    }
}

/// The parts of /proc/<pid>/stat we use.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq)]
struct RawProc {
    name: String,
    state: String,
    cpu_ticks: u64,
    start_tick: u64,
    rss_pages: u64,
}

#[cfg(target_os = "linux")]
fn parse_proc_stat(stat: &str) -> Option<RawProc> {
    // comm is parenthesized and may contain spaces; parse after last ')'.
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let name = stat.get(open + 1..close)?.to_string();
    let f: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // After comm: [0]=state [1]=ppid [2]=pgrp [3]=session [4]=tty_nr
    // [5]=tpgid [6]=flags [7]=minflt [8]=cminflt [9]=majflt [10]=cmajflt
    // [11]=utime [12]=stime [13]=cutime [14]=cstime [15]=priority
    // [16]=nice [17]=num_threads [18]=itrealvalue [19]=starttime
    // [20]=vsize [21]=rss [22]=rsslim
    let num = |i: usize| f.get(i)?.parse::<u64>().ok();
    // rss is a signed %ld; a negative value (a kernel quirk) is 0 pages,
    // not a parse failure that drops the whole process.
    let rss_pages = f
        .get(21)
        .and_then(|v| v.parse::<i64>().ok())
        .map_or(0, |v| v.max(0) as u64);
    Some(RawProc {
        name,
        state: f.first()?.to_string(),
        cpu_ticks: num(11)? + num(12)?,
        start_tick: num(19)?,
        rss_pages,
    })
}

/// Reads of every process, each with the moment it was read: a full pass
/// takes long enough on a busy machine to skew a shared timestamp.
#[cfg(target_os = "linux")]
struct ProcSnapshot {
    started: Instant,
    procs: HashMap<u32, (Instant, RawProc)>,
}

#[cfg(target_os = "linux")]
impl ProcSnapshot {
    fn take() -> Self {
        let started = Instant::now();
        let mut procs = HashMap::new();
        for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            if let Some(p) = parse_proc_stat(&stat) {
                procs.insert(pid, (Instant::now(), p));
            }
        }
        Self { started, procs }
    }

    /// CPU use of `pid` in this snapshot since `prev`, as a percent of one core.
    fn cpu_pct(&self, prev: &Self, pid: u32, hertz: f64) -> f64 {
        let Some((at, p)) = self.procs.get(&pid) else {
            return 0.0;
        };
        let (since, ticks) = match prev.procs.get(&pid) {
            // Same start time, so the same process and not a reused pid.
            Some((t0, q)) if q.start_tick == p.start_tick => {
                (*t0, p.cpu_ticks.saturating_sub(q.cpu_ticks))
            }
            // Started after the previous pass: all of its CPU time is new.
            _ => (prev.started, p.cpu_ticks),
        };
        let secs = at.duration_since(since).as_secs_f64();
        if secs <= 0.0 {
            return 0.0;
        }
        ticks as f64 / hertz / secs * 100.0
    }
}

/// Ranks processes by the CPU they used between two calls.
#[cfg(target_os = "linux")]
pub struct ProcSampler {
    prev: Option<ProcSnapshot>,
}

#[cfg(target_os = "linux")]
impl ProcSampler {
    pub fn new() -> Self {
        Self { prev: None }
    }

    /// Top `n` since the previous sample. None on the first call, or if less
    /// than `MIN_CPU_WINDOW` has passed (the earlier baseline is kept).
    pub fn sample(&mut self, n: usize) -> Option<Vec<ProcStat>> {
        if let Some(prev) = &self.prev {
            if prev.started.elapsed() < MIN_CPU_WINDOW {
                return None;
            }
        }
        let cur = ProcSnapshot::take();
        let prev = self.prev.replace(cur)?;
        let cur = self.prev.as_ref()?;
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let hertz = if hz > 0 { hz as f64 } else { 100.0 };
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = if ps > 0 { ps as u64 } else { 4096 };
        let total_kb = parse_meminfo()
            .ok()
            .and_then(|m| m.get("MemTotal").copied())
            .unwrap_or(0);
        let out = cur
            .procs
            .iter()
            .map(|(pid, (_, p))| {
                let rss_kb = p.rss_pages.saturating_mul(page_size) / 1024;
                ProcStat {
                    pid: *pid,
                    name: p.name.clone(),
                    state: p.state.clone(),
                    cpu_pct: cur.cpu_pct(&prev, *pid, hertz),
                    // No total memory: percent is unknown, not astronomical.
                    mem_pct: if total_kb > 0 {
                        rss_kb as f64 / total_kb as f64 * 100.0
                    } else {
                        0.0
                    },
                    rss_kb,
                }
            })
            .collect();
        Some(top_by_cpu(out, n))
    }
}

fn top_by_cpu(mut procs: Vec<ProcStat>, n: usize) -> Vec<ProcStat> {
    procs.sort_by(|a, b| {
        b.cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.rss_kb.cmp(&a.rss_kb))
    });
    procs.truncate(n);
    procs
}

#[derive(Debug, Clone, Serialize)]
pub struct IoStat {
    pub device: String,
    pub reads: u64,
    pub writes: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

/// Since-boot totals per whole disk, busiest first. Empty off Linux.
pub fn disk_io() -> Vec<IoStat> {
    let mut out: Vec<IoStat> = crate::io::counters()
        .unwrap_or_default()
        .into_iter()
        .map(|(device, c)| IoStat {
            device,
            reads: c.reads,
            writes: c.writes,
            read_bytes: c.read_sectors * crate::io::SECTOR_BYTES,
            write_bytes: c.write_sectors * crate::io::SECTOR_BYTES,
        })
        .collect();
    out.sort_by_key(|d| std::cmp::Reverse(d.read_bytes + d.write_bytes));
    out
}

#[cfg(not(target_os = "linux"))]
impl SystemInfo {
    /// macOS / Windows fallback via sysinfo (no /proc, /sys).
    pub fn load_all() -> Result<Self> {
        let mut sys = sysinfo::System::new_all();
        sys.refresh_all();
        let total = sys.total_memory();
        let used = sys.used_memory();
        let swap_total = sys.total_swap();
        let swap_used = sys.used_swap();
        Ok(Self {
            hostname: sysinfo::System::host_name()
                .filter(|h| !h.is_empty())
                .or_else(|| std::env::var("HOSTNAME").ok())
                .unwrap_or_default(),
            os: format!(
                "{} {}",
                sysinfo::System::name().unwrap_or_default(),
                sysinfo::System::os_version().unwrap_or_default()
            ),
            kernel: sysinfo::System::kernel_version().unwrap_or_default(),
            uptime_secs: sysinfo::System::uptime(),
            load: {
                let l = sysinfo::System::load_average();
                [l.one, l.five, l.fifteen]
            },
            cpu: CpuInfo {
                model: sys
                    .cpus()
                    .first()
                    .map(|c| c.brand().to_string())
                    .unwrap_or_else(|| "unknown".into()),
                cores: sys.cpus().len().max(1),
                threads: sys.cpus().len(),
                max_mhz: None,
                flags: Vec::new(),
                usage_pct: {
                    sys.refresh_cpu_frequency();
                    sys.refresh_cpu_usage();
                    std::thread::sleep(Duration::from_millis(100));
                    sys.refresh_cpu_usage();
                    sys.global_cpu_usage() as f64
                },
                freq_mhz: sys
                    .cpus()
                    .iter()
                    .map(|c| {
                        let f = c.frequency();
                        (f > 0).then(|| f as f64 / 1000.0)
                    })
                    .collect(),
            },
            mem: MemInfo {
                total,
                used,
                free: total.saturating_sub(used),
                available: sys.available_memory(),
                cached: 0,
                buffers: 0,
            },
            swap: MemInfo {
                total: swap_total,
                used: swap_used,
                free: swap_total.saturating_sub(swap_used),
                available: 0,
                cached: 0,
                buffers: 0,
            },
            devices: Vec::new(),
            temps: Vec::new(),
        })
    }
}

/// macOS / Windows: sysinfo keeps the previous reading itself.
#[cfg(not(target_os = "linux"))]
pub struct ProcSampler {
    sys: sysinfo::System,
    last: Option<Instant>,
}

#[cfg(not(target_os = "linux"))]
impl ProcSampler {
    pub fn new() -> Self {
        Self {
            sys: sysinfo::System::new(),
            last: None,
        }
    }

    /// Top `n` since the previous sample. None on the first call, or if less
    /// than `MIN_CPU_WINDOW` has passed (the earlier baseline is kept).
    /// Mirrors the Linux contract: the first refresh only sets the
    /// baseline, so a fabricated 0.0% table is never returned.
    pub fn sample(&mut self, n: usize) -> Option<Vec<ProcStat>> {
        if self.last.is_some_and(|t| t.elapsed() < MIN_CPU_WINDOW) {
            return None;
        }
        self.sys.refresh_memory();
        self.sys
            .refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let total = self.sys.total_memory().max(1) as f64;
        let out = self
            .sys
            .processes()
            .values()
            .map(|p| ProcStat {
                pid: p.pid().as_u32(),
                name: p.name().to_string_lossy().into_owned(),
                cpu_pct: p.cpu_usage() as f64,
                mem_pct: p.memory() as f64 / total * 100.0,
                rss_kb: p.memory() / 1024,
                state: state_char(p.status()),
            })
            .collect();
        self.last.replace(Instant::now())?;
        Some(top_by_cpu(out, n))
    }
}

#[cfg(not(target_os = "linux"))]
fn state_char(status: sysinfo::ProcessStatus) -> String {
    use sysinfo::ProcessStatus::*;
    match status {
        Run => "R".into(),
        Sleep => "S".into(),
        Stop => "T".into(),
        Zombie => "Z".into(),
        _ => "?".into(),
    }
}

pub fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_loads() {
        let s = SystemInfo::load_all().unwrap();
        assert!(!s.hostname.is_empty(), "hostname");
        assert!(s.cpu.threads > 0, "threads");
        assert!(s.mem.total > 0, "mem");
        let ram: Vec<u64> = activity(50, ProcSort::Mem)
            .procs
            .iter()
            .map(|p| p.rss_kb)
            .collect();
        assert!(ram.is_sorted_by(|a, b| a >= b));
    }
    #[test]
    fn cpu_use_between_readings() {
        assert_eq!(cpu_pct_between((100, 1000), (150, 1200)), Some(75.0));
        assert_eq!(cpu_pct_between((100, 1000), (100, 1000)), None);
        assert_eq!(cpu_pct_between((100, 1000), (90, 900)), None);
    }
    #[test]
    fn top_processes_includes_self() {
        // Self may be low-CPU and fall out of a small top-N; use a large N.
        // NUC runs thousands of processes; an idle test binary ranks below
        // top-N by CPU. Request all and assert self is present.
        let p = activity(100_000, ProcSort::Cpu).procs;
        assert!(!p.is_empty(), "no processes parsed");
        assert!(
            p.iter().any(|x| x.pid == std::process::id()),
            "self pid {} not parsed",
            std::process::id()
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn proc_stat_parses_awkward_names() {
        let p = parse_proc_stat(
            "42 (a) b (c) S 1 2 3 4 5 6 7 8 9 10 300 45 13 14 15 16 17 18 777 20 88 22 23",
        )
        .unwrap();
        assert_eq!(
            p,
            RawProc {
                name: "a) b (c".into(),
                state: "S".into(),
                cpu_ticks: 345,
                start_tick: 777,
                rss_pages: 88,
            }
        );
        assert!(parse_proc_stat("").is_none());
        assert!(parse_proc_stat("42 (x)").is_none());
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn cpu_pct_measures_the_window_not_the_lifetime() {
        let t0 = Instant::now();
        let snap = |ms: u64, procs: &[(u32, u64, u64)]| {
            let at = t0 + Duration::from_millis(ms);
            ProcSnapshot {
                started: at,
                procs: procs
                    .iter()
                    .map(|&(pid, start_tick, cpu_ticks)| {
                        let raw = RawProc {
                            name: String::new(),
                            state: String::new(),
                            cpu_ticks,
                            start_tick,
                            rss_pages: 0,
                        };
                        (pid, (at, raw))
                    })
                    .collect(),
            }
        };
        let prev = snap(0, &[(1, 5, 90_000), (2, 5, 100), (3, 5, 9_000)]);
        let cur = snap(
            2000,
            &[(1, 5, 90_000), (2, 5, 400), (3, 9, 50), (4, 9, 200)],
        );
        let pct = |pid| cur.cpu_pct(&prev, pid, 100.0);
        assert_eq!(pct(1), 0.0, "idle now, however much it used before");
        assert_eq!(pct(2), 150.0, "1.5 cores");
        assert_eq!(pct(3), 25.0, "pid reused by a new process");
        assert_eq!(pct(4), 100.0, "started inside the window");
        assert_eq!(pct(99), 0.0);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn sampler_needs_a_baseline() {
        let mut s = ProcSampler::new();
        assert!(s.sample(5).is_none());
        // Times are set by hand: a busy machine can pause between two calls.
        let now = Instant::now();
        s.prev.as_mut().unwrap().started = now + Duration::from_secs(60);
        assert!(s.sample(5).is_none(), "window too short");
        s.prev.as_mut().unwrap().started = now - MIN_CPU_WINDOW;
        assert!(s.sample(5).is_some());
    }
    #[test]
    fn sensor_label_nvme() {
        assert_eq!(sensor_label("nvme-pci-0200 (nvme)"), "nvme");
        assert!(sensor_label("nvme-pci-0200 (nvme)").starts_with("nvme"));
    }
    #[test]
    fn mem_used_pct_available_over_total_no_panic() {
        let mut s = SystemInfo {
            hostname: String::new(),
            os: String::new(),
            kernel: String::new(),
            uptime_secs: 0,
            load: [0.0; 3],
            cpu: CpuInfo {
                model: String::new(),
                cores: 0,
                threads: 0,
                max_mhz: None,
                flags: vec![],
                usage_pct: 0.0,
                freq_mhz: vec![],
            },
            mem: MemInfo {
                total: 100,
                used: 0,
                free: 0,
                available: 200,
                cached: 0,
                buffers: 0,
            },
            swap: MemInfo {
                total: 0,
                used: 0,
                free: 0,
                available: 0,
                cached: 0,
                buffers: 0,
            },
            devices: vec![],
            temps: vec![],
        };
        assert_eq!(s.mem_used_pct(), 0.0);
        s.mem.available = 25;
        assert_eq!(s.mem_used_pct(), 75.0);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn cpu_usage_none_on_bad_input() {
        assert_eq!(cpu_usage_from_line("cpu 1 2 x"), None);
        assert_eq!(cpu_usage_from_line("cpu 1 2 3"), None);
        assert_eq!(cpu_usage_from_line("cpu 0 0 0 0 0 0 0 0"), None);
        assert_eq!(cpu_usage_from_line("cpu 100 0 0 100 0 0 0 0"), Some(50.0));
    }
    #[test]
    fn fmt_uptime_cases() {
        assert_eq!(fmt_uptime(60), "1m");
        assert_eq!(fmt_uptime(3600), "1h 0m");
        assert_eq!(fmt_uptime(90061), "1d 1h 1m");
    }
}
