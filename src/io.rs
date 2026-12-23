//! Disk I/O counters and rates from /proc/diskstats. Linux only
//! (diskstats is Linux-specific); other platforms return empty.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Rate {
    pub device: String,
    pub read_kbs: f64,
    pub write_kbs: f64,
    pub reads_per_sec: f64,
    pub writes_per_sec: f64,
}

/// Since-boot counters for one block device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub reads: u64,
    pub read_sectors: u64,
    pub writes: u64,
    pub write_sectors: u64,
}

/// /proc/diskstats sectors are always 512 bytes, whatever the drive uses.
pub const SECTOR_BYTES: u64 = 512;

/// Parse one /proc/diskstats line into (device, counters).
fn parse_line(line: &str) -> Option<(&str, Counters)> {
    // [0]=major [1]=minor [2]=name [3]=reads [4]=reads merged
    // [5]=sectors read [6]=ms reading [7]=writes [8]=writes merged
    // [9]=sectors written [10]=ms writing ...
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() < 14 {
        return None;
    }
    Some((
        f[2],
        Counters {
            reads: f[3].parse().ok()?,
            read_sectors: f[5].parse().ok()?,
            writes: f[7].parse().ok()?,
            write_sectors: f[9].parse().ok()?,
        },
    ))
}

/// Whole devices only. /sys/block lists disks but not their partitions, so
/// there is no need to guess from the name.
fn is_whole_disk(name: &str) -> bool {
    if name.starts_with("loop") || name.starts_with("ram") {
        return false;
    }
    // sysfs spells a '/' in a device name as '!'.
    std::path::Path::new("/sys/block")
        .join(name.replace('/', "!"))
        .exists()
}

/// Since-boot counters for every whole disk.
pub fn counters() -> BTreeMap<String, Counters> {
    let data = std::fs::read_to_string("/proc/diskstats").unwrap_or_default();
    data.lines()
        .filter_map(parse_line)
        .filter(|(name, _)| is_whole_disk(name))
        .map(|(name, c)| (name.to_string(), c))
        .collect()
}

fn rates(
    before: &BTreeMap<String, Counters>,
    after: &BTreeMap<String, Counters>,
    secs: f64,
) -> Vec<Rate> {
    if secs <= 0.0 {
        return Vec::new();
    }
    let kib = |sectors: u64| (sectors * SECTOR_BYTES) as f64 / 1024.0 / secs;
    // A counter that went backwards reset (device replaced); use the
    // current value as the delta rather than hiding it as zero.
    let delta = |a: u64, b: u64| if a >= b { a - b } else { a };
    let mut out: Vec<Rate> = after
        .iter()
        .filter_map(|(dev, a)| {
            let b = before.get(dev)?;
            Some(Rate {
                device: dev.clone(),
                read_kbs: kib(delta(a.read_sectors, b.read_sectors)),
                write_kbs: kib(delta(a.write_sectors, b.write_sectors)),
                reads_per_sec: delta(a.reads, b.reads) as f64 / secs,
                writes_per_sec: delta(a.writes, b.writes) as f64 / secs,
            })
        })
        .collect();
    out.sort_by(|x, y| {
        (y.read_kbs + y.write_kbs)
            .partial_cmp(&(x.read_kbs + x.write_kbs))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// Sample twice `interval` apart and return per-device rates.
pub fn sample_rates(interval: Duration, cancel: &AtomicBool) -> Vec<Rate> {
    let start = Instant::now();
    let before = counters();
    crate::stop::sleep(interval, cancel);
    // Divide by the time that really passed: a busy machine oversleeps.
    let secs = start.elapsed().as_secs_f64();
    rates(&before, &counters(), secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every column differs, so reading a wrong one cannot pass.
    const LINE: &str =
        " 259       7 nvme0n1 1001 1002 1003 1004 1005 1006 1007 1008 1009 1010 1011 0 0 0 0 0 0";

    #[test]
    fn parse_line_uses_documented_columns() {
        let (name, c) = parse_line(LINE).unwrap();
        assert_eq!(name, "nvme0n1");
        assert_eq!(
            c,
            Counters {
                reads: 1001,
                read_sectors: 1003,
                writes: 1005,
                write_sectors: 1007,
            }
        );
    }
    #[test]
    fn parse_line_rejects_short_lines() {
        assert!(parse_line("").is_none());
        assert!(parse_line("8 0 sda 1 2 3").is_none());
    }
    #[test]
    fn rates_are_per_second() {
        let snap = |reads, read_sectors, writes, write_sectors| {
            BTreeMap::from([(
                "sda".to_string(),
                Counters {
                    reads,
                    read_sectors,
                    writes,
                    write_sectors,
                },
            )])
        };
        // Over 2s: 4096 sectors (2048 KiB) read, 400 (200 KiB) written.
        let r = rates(&snap(10, 100, 20, 200), &snap(30, 4196, 26, 600), 2.0);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].read_kbs, 1024.0);
        assert_eq!(r[0].write_kbs, 100.0);
        assert_eq!(r[0].reads_per_sec, 10.0);
        assert_eq!(r[0].writes_per_sec, 3.0);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn counters_skip_partitions() {
        for name in counters().keys() {
            assert!(
                !std::path::Path::new(&format!("/sys/class/block/{name}/partition")).exists(),
                "{name} is a partition"
            );
        }
    }
    #[test]
    fn rates_non_negative() {
        for r in &sample_rates(Duration::from_millis(50), &AtomicBool::new(false)) {
            assert!(r.read_kbs >= 0.0 && r.write_kbs >= 0.0);
        }
    }
}
