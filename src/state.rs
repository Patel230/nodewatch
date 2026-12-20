//! Snapshot history: append one JSON line per run to
//! ~/.local/state/nodewatch/history.jsonl. `history` diffs the last two
//! snapshots to show what grew.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub ts: i64,
    pub mounts: Vec<MountStat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountStat {
    pub device: String,
    pub mountpoint: String,
    pub size: u64,
    pub used: u64,
    pub inodes_used: u64,
    pub inodes: u64,
}

impl MountStat {
    #[allow(dead_code)]
    pub fn used_pct(&self) -> f64 {
        if self.size == 0 {
            return 0.0;
        }
        self.used as f64 / self.size as f64 * 100.0
    }
}

pub fn state_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_STATE_HOME") {
        return PathBuf::from(x).join("nodewatch");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/state/nodewatch");
    }
    PathBuf::from(".nodewatch-state")
}

pub fn history_file() -> PathBuf {
    state_dir().join("history.jsonl")
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn append_snapshot(snap: &Snapshot) -> Result<()> {
    let dir = state_dir();
    fs::create_dir_all(&dir)?;
    let mut line = serde_json::to_string(snap)?;
    line.push('\n');
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(history_file())?
        .write_all(line.as_bytes())?;
    Ok(())
}

pub fn load_recent(n: usize) -> Result<Vec<Snapshot>> {
    let p = history_file();
    if !p.exists() {
        return Ok(Vec::new());
    }
    let data = fs::read_to_string(&p)?;
    let mut out: Vec<Snapshot> = Vec::new();
    for line in data.lines() {
        if let Ok(s) = serde_json::from_str::<Snapshot>(line) {
            out.push(s);
        }
    }
    if out.len() > n {
        out = out[out.len() - n..].to_vec();
    }
    Ok(out)
}

/// Growth between two snapshots, keyed by mountpoint.
pub fn diff(prev: &Snapshot, cur: &Snapshot) -> Vec<(String, i128)> {
    let mut out = Vec::new();
    for c in &cur.mounts {
        if let Some(p) = prev.mounts.iter().find(|m| m.mountpoint == c.mountpoint) {
            let d = c.used as i128 - p.used as i128;
            if d != 0 {
                out.push((c.mountpoint.clone(), d));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diff_detects_growth() {
        let mk = |used: u64| Snapshot {
            ts: 0,
            mounts: vec![MountStat {
                device: "d".into(),
                mountpoint: "/x".into(),
                size: 100,
                used,
                inodes_used: 0,
                inodes: 1,
            }],
        };
        let d = diff(&mk(10), &mk(25));
        assert_eq!(d, vec![("/x".to_string(), 15)]);
    }
}
