//! History-free intelligence: baselines and forecasts from live
//! readings only. No files, no snapshots, no waiting — a second
//! sample one interval later is enough to say "this is unusual
//! for right now" and to fit a short-horizon trend.

use serde::Serialize;
use std::time::Duration;

/// One live sample of the machine, taken seconds apart.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub ts: i64,
    pub load1: f64,
    pub cpu_pct: Option<f64>,
    pub mem_used_pct: f64,
    pub temp_max_c: Option<f64>,
    /// Bytes used on the root drive, for the short-horizon fit.
    pub root_used: Option<u64>,
    pub root_avail: Option<u64>,
}

impl Sample {
    pub fn now() -> Option<Self> {
        let sys = crate::system::SystemInfo::load_all().ok()?;
        let before = crate::system::cpu_ticks()?;
        std::thread::sleep(Duration::from_millis(500));
        let after = crate::system::cpu_ticks()?;
        let root = crate::disk::readings()
            .ok()?
            .mounts
            .into_iter()
            .find(|s| s.mount.mountpoint == "/");
        Some(Self {
            ts: crate::state::now_unix(),
            load1: sys.load[0],
            cpu_pct: crate::system::cpu_pct_between(before, after),
            mem_used_pct: sys.mem_used_pct(),
            temp_max_c: sys
                .temps
                .iter()
                .map(|(_, c)| *c)
                .fold(None, |acc, c| Some(acc.map_or(c, |m: f64| m.max(c)))),
            root_used: root.as_ref().map(|s| s.used),
            root_avail: root.as_ref().map(|s| s.avail),
        })
    }
}

/// Median + MAD of a short live window. Needs at least 3 samples;
/// with fewer, nothing is claimed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct LiveBaseline {
    pub median: f64,
    pub mad: f64,
    pub samples: usize,
}

pub fn live_baseline(values: &[f64]) -> Option<LiveBaseline> {
    if values.len() < 3 {
        return None;
    }
    let mut sorted: Vec<f64> = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = |v: &[f64]| -> f64 {
        let n = v.len();
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        }
    };
    let med = median(&sorted);
    let mut dev: Vec<f64> = sorted.iter().map(|v| (v - med).abs()).collect();
    dev.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(LiveBaseline {
        median: med,
        mad: median(&dev),
        samples: values.len(),
    })
}

pub fn is_live_anomalous(b: &LiveBaseline, now: f64) -> bool {
    if b.mad > 0.0 {
        now > b.median + 2.0 * b.mad
    } else {
        now > b.median * 1.25 + 1e-9
    }
}

/// Short-horizon root-drive forecast from two live samples: if the
/// drive grew between them, extrapolate linearly. No history file
/// needed; the caller re-samples after an interval.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveForecast {
    pub bytes_per_day: f64,
    pub days_until_full: Option<f64>,
    pub window_secs: i64,
}

pub fn live_forecast(first: &Sample, second: &Sample) -> Option<LiveForecast> {
    let (u0, u1) = (first.root_used?, second.root_used?);
    let avail = second.root_avail?;
    let dt = second.ts - first.ts;
    if dt <= 0 || u1 <= u0 {
        return None;
    }
    let per_day = (u1 - u0) as f64 / dt as f64 * 86_400.0;
    Some(LiveForecast {
        bytes_per_day: per_day,
        days_until_full: Some(avail as f64 / per_day),
        window_secs: dt,
    })
}

/// Collect `n` samples `interval` apart. Stops early on cancel.
/// This is the history-free version of `history`: it measures now.
pub fn collect(
    n: usize,
    interval: Duration,
    cancel: &std::sync::atomic::AtomicBool,
) -> Vec<Sample> {
    let mut out = Vec::new();
    for i in 0..n {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        if let Some(s) = Sample::now() {
            out.push(s);
        }
        if i + 1 < n {
            crate::stop::sleep(interval, cancel);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_baseline_needs_three() {
        assert!(live_baseline(&[1.0, 2.0]).is_none());
        let b = live_baseline(&[1.0, 2.0, 3.0, 4.0, 5.0]).unwrap();
        assert_eq!((b.median, b.mad), (3.0, 1.0));
        assert!(is_live_anomalous(&b, 6.0));
        assert!(!is_live_anomalous(&b, 5.0));
    }

    #[test]
    fn live_forecast_uses_two_samples() {
        let mk = |ts: i64, used: u64| Sample {
            ts,
            load1: 0.0,
            cpu_pct: None,
            mem_used_pct: 0.0,
            temp_max_c: None,
            root_used: Some(used),
            root_avail: Some(90),
        };
        // +10 bytes in 100s -> 8640/day, 90 free -> ~0.01 days.
        let f = live_forecast(&mk(0, 10), &mk(100, 20)).unwrap();
        assert!((f.bytes_per_day - 8640.0).abs() < 1e-6);
        assert!(f.days_until_full.unwrap() < 0.02);
        // Shrinking or same: no forecast.
        assert!(live_forecast(&mk(0, 20), &mk(100, 10)).is_none());
        assert!(live_forecast(&mk(0, 10), &mk(100, 10)).is_none());
    }
}
