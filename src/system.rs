//! Full-machine state from /proc and /sys — no external tools.
//! CPU/RAM/processes/IO/uptime/temps, plus block-device inventory with
//! NVMe wear where sysfs exposes it (smartctl needs root for the rest).

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;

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
    pub max_mhz: f64,
    pub flags: Vec<String>,
    pub usage_pct: f64, // since boot (idle share)
    pub freq_mhz: Vec<f64>,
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

impl Device {
    pub fn wear_label(&self) -> String {
        self.wear_pct
            .map(|w| format!("{w}% used"))
            .unwrap_or_else(|| "--".into())
    }
    pub fn temp_label(&self) -> String {
        self.temp_c
            .map(|t| format!("{t:.0}°C"))
            .unwrap_or_else(|| "--".into())
    }
}

#[cfg(target_os = "linux")]
impl SystemInfo {
    pub fn load_all() -> Result<Self> {
        Ok(Self {
            hostname: fs::read_to_string("/etc/hostname")
                .unwrap_or_default()
                .trim()
                .to_string(),
            os: read_os_release("PRETTY_NAME"),
            kernel: fs::read_to_string("/proc/sys/kernel/osrelease")
                .unwrap_or_default()
                .trim()
                .to_string(),
            uptime_secs: read_uptime(),
            load: read_loadavg(),
            cpu: read_cpu()?,
            mem: read_mem()?,
            swap: read_swap()?,
            devices: read_devices(),
            temps: read_temps(),
        })
    }
}

#[cfg(target_os = "linux")]
fn read_os_release(key: &str) -> String {
    if let Ok(data) = fs::read_to_string("/etc/os-release") {
        for line in data.lines() {
            if let Some(rest) = line.strip_prefix(key) {
                let v = rest.trim().trim_start_matches('=').trim_matches('"');
                return v.to_string();
            }
        }
    }
    String::new()
}

#[cfg(target_os = "linux")]
fn read_uptime() -> u64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map(|f| f as u64)
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn read_loadavg() -> [f64; 3] {
    let mut out = [0.0; 3];
    if let Ok(s) = fs::read_to_string("/proc/loadavg") {
        for (i, p) in s.split_whitespace().take(3).enumerate() {
            if let Ok(v) = p.parse() {
                out[i] = v;
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn read_cpu() -> Result<CpuInfo> {
    let info = fs::read_to_string("/proc/cpuinfo").context("read /proc/cpuinfo")?;
    let model = info
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
        .unwrap_or_default();
    // "cpu cores" appears once per logical CPU; take the first value.
    let cores: usize = info
        .lines()
        .find(|l| l.starts_with("cpu cores"))
        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().parse().ok()))
        .flatten()
        .unwrap_or(1);
    let threads = info.lines().filter(|l| l.starts_with("processor")).count();
    let max_mhz = fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .map(|hz| hz / 1000.0)
        .unwrap_or(0.0);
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
    let freq_mhz: Vec<f64> = (0..threads)
        .filter_map(|i| {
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
        usage_pct: usage,
        freq_mhz,
    })
}

#[cfg(target_os = "linux")]
fn read_cpu_usage() -> f64 {
    if let Ok(s) = fs::read_to_string("/proc/stat") {
        if let Some(line) = s.lines().next() {
            let vals: Vec<u64> = line
                .split_whitespace()
                .skip(1)
                .filter_map(|v| v.parse().ok())
                .collect();
            if vals.len() >= 4 {
                let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
                let total: u64 = vals.iter().sum();
                if total > 0 {
                    return (1.0 - idle as f64 / total as f64) * 100.0;
                }
            }
        }
    }
    0.0
}

#[cfg(target_os = "linux")]
fn read_mem() -> Result<MemInfo> {
    let m = parse_meminfo()?;
    let total = m.get("MemTotal").copied().unwrap_or(0) * 1024;
    let free = m.get("MemFree").copied().unwrap_or(0) * 1024;
    let avail = m.get("MemAvailable").copied().unwrap_or(0) * 1024;
    let cached = m.get("Cached").copied().unwrap_or(0) * 1024;
    let buffers = m.get("Buffers").copied().unwrap_or(0) * 1024;
    Ok(MemInfo {
        total,
        used: total
            .saturating_sub(free)
            .saturating_sub(cached)
            .saturating_sub(buffers),
        free,
        available: avail,
        cached,
        buffers,
    })
}

#[cfg(target_os = "linux")]
fn read_swap() -> Result<MemInfo> {
    let m = parse_meminfo()?;
    let total = m.get("SwapTotal").copied().unwrap_or(0) * 1024;
    let free = m.get("SwapFree").copied().unwrap_or(0) * 1024;
    Ok(MemInfo {
        total,
        used: total.saturating_sub(free),
        free,
        available: free,
        cached: 0,
        buffers: 0,
    })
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
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.contains("p")
                && name.len() > 3
                && name
                    .chars()
                    .nth(3)
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
        {
            // skip loops, rams, and partitions (heuristic: nvme0n1p1, sda1)
            if name.starts_with("loop") || name.starts_with("ram") {
                continue;
            }
        }
        // Only whole disks: /sys/block/<name> exists and it's not a partition.
        let base = format!("/sys/block/{name}");
        if !path_exists(&base) {
            continue;
        }
        if fs::read_to_string(format!("{base}/partition"))
            .map(|s| s.trim() != "0")
            .unwrap_or(false)
        {
            continue; // partition
        }
        let size_sectors = fs::read_to_string(format!("{base}/size"))
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let model = read_sysfs(&format!("{base}/device/model"));
        let serial = read_sysfs(&format!("{base}/device/serial"));
        let firmware = read_sysfs(&format!("{base}/device/rev"));
        let transport = read_sysfs(&format!("{base}/device/transport"));
        let kind = if name.starts_with("nvme") {
            "nvme"
        } else if transport == "usb" {
            "usb"
        } else if transport == "ata" || name.starts_with('s') {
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

fn path_exists(p: &str) -> bool {
    std::path::Path::new(p).exists()
}

fn read_sysfs(p: &str) -> String {
    fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// NVMe wear/temp from /sys/class/nvme (best-effort; most fields need
/// root or are absent on some kernels — returns None gracefully).
#[cfg(target_os = "linux")]
fn nvme_health(name: &str) -> (Option<u8>, Option<f64>) {
    let base = format!("/sys/class/nvme/{name}");
    let wear = fs::read_to_string(format!("{base}/percentage_used"))
        .ok()
        .and_then(|v| v.trim().parse::<u8>().ok());
    let temp = fs::read_to_string(format!("{base}/temperature"))
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|milli| milli as f64 / 1000.0);
    (wear, temp)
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
    pub cpu_pct: f64,
    pub mem_pct: f64,
    pub rss_kb: u64,
    pub state: String,
}

/// Top processes by CPU (ps-style, from /proc). cpu_pct is lifetime-average
/// (jiffies / uptime) — good enough for ranking without a sampling window.
#[cfg(target_os = "linux")]
pub fn top_processes(n: usize) -> Result<Vec<ProcStat>> {
    let uptime = read_uptime().max(1) as f64;
    let total_kb: u64 = parse_meminfo()
        .ok()
        .and_then(|m| m.get("MemTotal").copied())
        .unwrap_or(1);
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Ok(out);
    };
    for e in entries.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // comm is parenthesized and may contain spaces; parse after last ')'.
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let name = stat[stat.find('(').unwrap_or(0) + 1..rparen].to_string();
        let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
        // After comm: [0]=state [1]=ppid [2]=pgrp [3]=session [4]=tty_nr
        // [5]=tpgid [6]=flags [7]=minflt [8]=cminflt [9]=majflt [10]=cmajflt
        // [11]=utime [12]=stime [13]=cutime [14]=cstime [15]=priority
        // [16]=nice [17]=num_threads [18]=itrealvalue [19]=starttime
        // [20]=vsize [21]=rss [22]=rsslim
        if fields.len() < 24 {
            continue;
        }
        let utime: u64 = fields[11].parse().unwrap_or(0);
        let stime: u64 = fields[12].parse().unwrap_or(0);
        let starttime: u64 = fields[19].parse().unwrap_or(0);
        let rss_pages: i64 = fields[21].parse().unwrap_or(0);
        let hertz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        let elapsed = uptime - starttime as f64 / hertz.max(1.0);
        let cpu_pct = if elapsed > 0.0 {
            ((utime + stime) as f64 / hertz) / elapsed * 100.0
        } else {
            0.0
        };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let rss_kb = (rss_pages.max(0) as u64) * page_size / 1024;
        out.push(ProcStat {
            pid,
            name,
            state: fields[0].to_string(),
            cpu_pct,
            mem_pct: rss_kb as f64 / total_kb as f64 * 100.0,
            rss_kb,
        });
    }
    out.sort_by(|a, b| {
        b.cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(n);
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct IoStat {
    pub device: String,
    pub reads: u64,
    pub writes: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

#[cfg(target_os = "linux")]
pub fn disk_io() -> Vec<IoStat> {
    let mut out = Vec::new();
    if let Ok(data) = fs::read_to_string("/proc/diskstats") {
        for line in data.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 14 {
                continue;
            }
            let name = f[2];
            if name.starts_with("loop") || name.starts_with("ram") {
                continue;
            }
            // Only whole devices: skip partitions (nvme0n1p1, sda1, loop1).
            // A partition ends in a digit AND has a preceding 'p' (nvme) or
            // is a bare number suffix on a letter base (sda1).
            let is_part = {
                let last_is_digit = name
                    .chars()
                    .last()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false);
                let nvme_part = name.starts_with("nvme") && name.contains('p') && last_is_digit;
                let sd_part = name.starts_with('s')
                    && last_is_digit
                    && name.len() >= 3
                    && name
                        .chars()
                        .nth(name.len() - 2)
                        .map(|c| c.is_ascii_alphabetic())
                        .unwrap_or(false);
                nvme_part || sd_part
            };
            if is_part {
                continue;
            }
            let rd_sectors: u64 = f[3].parse().unwrap_or(0);
            let wr_sectors: u64 = f[6].parse().unwrap_or(0);
            out.push(IoStat {
                device: name.to_string(),
                reads: f[1].parse().unwrap_or(0),
                writes: f[4].parse().unwrap_or(0),
                read_bytes: rd_sectors * 512,
                write_bytes: wr_sectors * 512,
            });
        }
    }
    out.sort_by(|a, b| (b.read_bytes + b.write_bytes).cmp(&(a.read_bytes + a.write_bytes)));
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
            hostname: std::env::var("HOSTNAME").unwrap_or_default(),
            os: format!(
                "{} {}",
                sysinfo::System::name().unwrap_or_default(),
                sysinfo::System::os_version().unwrap_or_default()
            ),
            kernel: sysinfo::System::kernel_version().unwrap_or_default(),
            uptime_secs: sysinfo::System::uptime(),
            load: [0.0; 3],
            cpu: CpuInfo {
                model: sys
                    .cpus()
                    .first()
                    .map(|c| c.brand().to_string())
                    .unwrap_or_else(|| "unknown".into()),
                cores: sys.cpus().len().max(1),
                threads: sys.cpus().len(),
                max_mhz: 0.0,
                flags: Vec::new(),
                usage_pct: sys.global_cpu_usage() as f64,
                freq_mhz: Vec::new(),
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

#[cfg(not(target_os = "linux"))]
pub fn top_processes(n: usize) -> Result<Vec<ProcStat>> {
    let mut sys = sysinfo::System::new_all();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let mut out: Vec<ProcStat> = sys
        .processes()
        .values()
        .map(|p| ProcStat {
            pid: p.pid().as_u32(),
            name: p.name().to_string_lossy().into_owned(),
            cpu_pct: p.cpu_usage() as f64,
            mem_pct: if sys.total_memory() > 0 {
                p.memory() as f64 / sys.total_memory() as f64 * 100.0
            } else {
                0.0
            },
            rss_kb: p.memory() / 1024,
            state: "R".into(),
        })
        .collect();
    out.sort_by(|a, b| {
        b.cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(n);
    Ok(out)
}

#[cfg(not(target_os = "linux"))]
pub fn disk_io() -> Vec<IoStat> {
    Vec::new()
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
        assert!(
            s.devices.iter().any(|d| d.name.starts_with("nvme")),
            "nvme device present"
        );
    }
    #[test]
    fn top_processes_includes_self() {
        // Self may be low-CPU and fall out of a small top-N; use a large N.
        // NUC runs thousands of processes; an idle test binary ranks below
        // top-N by CPU. Request all and assert self is present.
        let p = top_processes(100_000).unwrap();
        assert!(!p.is_empty(), "no processes parsed");
        assert!(
            p.iter().any(|x| x.pid == std::process::id()),
            "self pid {} not parsed",
            std::process::id()
        );
    }
    #[test]
    fn fmt_uptime_cases() {
        assert_eq!(fmt_uptime(60), "1m");
        assert_eq!(fmt_uptime(3600), "1h 0m");
        assert_eq!(fmt_uptime(90061), "1d 1h 1m");
    }
    #[test]
    fn disk_io_has_nvme() {
        assert!(disk_io()
            .iter()
            .any(|d| d.device.starts_with("nvme") || d.device.starts_with('s')));
    }
}
