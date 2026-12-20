//! Disk I/O rates: sample /proc/diskstats twice and diff. Linux only
//! (diskstats is Linux-specific); other platforms return empty.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Rate {
    pub device: String,
    pub read_kbs: f64,
    pub write_kbs: f64,
    pub reads_per_sec: f64,
    pub writes_per_sec: f64,
}

fn snapshot() -> BTreeMap<String, (u64, u64, u64, u64)> {
    // device -> (read_sectors, write_sectors, reads, writes)
    let mut map = BTreeMap::new();
    if let Ok(data) = std::fs::read_to_string("/proc/diskstats") {
        for line in data.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 14 {
                continue;
            }
            let name = f[2];
            if name.starts_with("loop") || name.starts_with("ram") {
                continue;
            }
            // whole devices only: nvme0n1 (not nvme0n1p1), sdX (not sdX1)
            let is_part = name.contains('p') && name.starts_with("nvme")
                || (name.starts_with('s')
                    && name
                        .chars()
                        .last()
                        .map(|c| c.is_ascii_digit())
                        .unwrap_or(false));
            if is_part {
                continue;
            }
            map.insert(
                name.to_string(),
                (
                    f[3].parse().unwrap_or(0),
                    f[6].parse().unwrap_or(0),
                    f[1].parse().unwrap_or(0),
                    f[4].parse().unwrap_or(0),
                ),
            );
        }
    }
    map
}

/// Sample twice `interval` apart and return per-device rates.
pub fn sample_rates(interval: Duration) -> Vec<Rate> {
    let before = snapshot();
    std::thread::sleep(interval);
    let after = snapshot();
    let mut out: Vec<Rate> = Vec::new();
    for (dev, a) in &after {
        if let Some(b) = before.get(dev) {
            let secs = interval.as_secs_f64();
            if secs <= 0.0 {
                continue;
            }
            out.push(Rate {
                device: dev.clone(),
                read_kbs: (a.0.saturating_sub(b.0) * 512) as f64 / 1024.0 / secs,
                write_kbs: (a.1.saturating_sub(b.1) * 512) as f64 / 1024.0 / secs,
                reads_per_sec: (a.2.saturating_sub(b.2)) as f64 / secs,
                writes_per_sec: (a.3.saturating_sub(b.3)) as f64 / secs,
            });
        }
    }
    out.sort_by(|x, y| {
        (y.read_kbs + y.write_kbs)
            .partial_cmp(&(x.read_kbs + x.write_kbs))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_finds_devices() {
        let s = snapshot();
        assert!(
            s.iter()
                .any(|(n, _)| n.starts_with("nvme") || n.starts_with('s')),
            "no block devices in snapshot"
        );
    }
    #[test]
    fn rates_non_negative() {
        let rates = sample_rates(Duration::from_millis(50));
        for r in &rates {
            assert!(r.read_kbs >= 0.0 && r.write_kbs >= 0.0);
        }
    }
}
