//! Snapshot history: `status` appends one JSON line per run to
//! ~/.local/state/nodewatch/history.jsonl, and `history` compares the
//! drives now with the snapshot nearest to the time asked about.

use crate::disk::Stats;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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

impl Snapshot {
    pub fn now(stats: &[Stats]) -> Self {
        Self {
            ts: now_unix(),
            mounts: stats
                .iter()
                .map(|s| MountStat {
                    device: s.mount.device.clone(),
                    mountpoint: s.mount.mountpoint.clone(),
                    size: s.size,
                    used: s.used,
                    inodes_used: s.inodes_used,
                    inodes: s.inodes,
                })
                .collect(),
        }
    }
}

pub fn state_dir() -> PathBuf {
    if cfg!(test) {
        // Tests must not write to the user's own history.
        return PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-state");
    }
    // The specification says to ignore a relative path, and an empty one.
    if let Some(x) = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
        if x.is_absolute() {
            return x.join("nodewatch");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(&home);
        // A relative or empty HOME must not put state in the cwd.
        if home.is_absolute() {
            return home.join(".local/state/nodewatch");
        }
    }
    // No absolute home known: stay in the system temp dir, per-user.
    std::env::temp_dir().join(format!("nodewatch-{}", process_user()))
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

#[cfg(unix)]
fn process_user() -> String {
    unsafe { libc::getuid() }.to_string()
}
#[cfg(not(unix))]
fn process_user() -> String {
    "user".to_string()
}

/// Append one JSON line to a file in the state directory, privately and
/// durably: 0700 directory, 0600 file, one write, fsync.
fn append(file: &str, line: &impl Serialize) -> Result<()> {
    let path = state_dir().join(file);
    let write = || -> Result<()> {
        #[cfg(unix)]
        fs::create_dir_all(state_dir())?;
        #[cfg(not(unix))]
        fs::create_dir_all(state_dir())?;
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(state_dir(), fs::Permissions::from_mode(0o700));
        }
        let mut line = serde_json::to_string(line)?;
        line.push('\n');
        let mut opts = fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&path)?;
        #[cfg(unix)]
        {
            // An existing file keeps its old mode; tighten it.
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        // One write so a crash cannot leave a torn line the next append
        // concatenates onto.
        let mut written = 0;
        while written < line.len() {
            let n = f.write(&line.as_bytes()[written..])?;
            if n == 0 {
                break;
            }
            written += n;
        }
        f.sync_data().ok();
        Ok(())
    };
    write().with_context(|| format!("writing {}", path.display()))
}

pub fn append_snapshot(snap: &Snapshot) -> Result<()> {
    append("history.jsonl", snap)
}

/// Keep a record of what was deleted, when, and through which interface.
pub fn append_prune(entry: &impl Serialize) -> Result<()> {
    append("prune.jsonl", entry)
}

/// Every snapshot, oldest first. Damaged lines are skipped.
pub fn load() -> Result<Vec<Snapshot>> {
    let p = history_file();
    let data = match fs::read(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r.with_context(|| format!("reading {}", p.display()))?,
    };
    let mut out: Vec<Snapshot> = data
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    out.sort_by_key(|s| s.ts);
    // Rotation: keep 90 days, or the last 10 000, whichever is fewer.
    let cutoff = now_unix() - 90 * 86_400;
    out.retain(|s| s.ts >= cutoff);
    out.drain(..out.len().saturating_sub(10_000));
    Ok(out)
}

/// The snapshot to compare with for a change over the last `secs`: the one
/// nearest to that age, but not one much too young if there is an older one.
/// Those from after `now` were saved while the clock was wrong, so their age
/// is not known.
pub fn baseline(snaps: &[Snapshot], secs: i64, now: i64) -> Option<&Snapshot> {
    let past = || snaps.iter().filter(|s| s.ts <= now);
    past()
        .filter(|s| now - s.ts >= secs / 4 * 3)
        .min_by_key(|s| (now - s.ts).abs_diff(secs))
        .or_else(|| past().min_by_key(|s| s.ts))
}

/// Save a snapshot unless there is one from the last hour, so that `history`
/// has something to compare with even if nobody runs `status`.
/// Only the tail of the file is read: a recent snapshot sits there.
pub fn record_if_due(stats: &[Stats]) -> Result<()> {
    let now = now_unix();
    if !stats.is_empty() && !recent_snapshot()?.is_some_and(|ts| (0..3600).contains(&(now - ts))) {
        append_snapshot(&Snapshot::now(stats))?;
    }
    Ok(())
}

/// Timestamp of the newest snapshot in the file, if any. Scans the
/// tail backwards (64 KiB is plenty for a few dozen snapshots), so a
/// recent snapshot is found without parsing the whole history. A
/// malformed or half-written last line falls back to the one before.
fn recent_snapshot() -> Result<Option<i64>> {
    let p = history_file();
    let data = match fs::read(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        r => r.with_context(|| format!("reading {}", p.display()))?,
    };
    if data.is_empty() {
        return Ok(None);
    }
    let tail = &data[data.len().saturating_sub(64 * 1024)..];
    for line in tail.rsplit(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(s) = serde_json::from_slice::<Snapshot>(line) {
            return Ok(Some(s.ts));
        }
    }
    Ok(None)
}

/// Drives in the snapshot that are not mounted now.
pub fn missing(base: &Snapshot, now: &[Stats]) -> Vec<String> {
    base.mounts
        .iter()
        .map(|m| &m.mountpoint)
        .filter(|m| !now.iter().any(|s| s.mount.mountpoint == **m))
        .cloned()
        .collect()
}

/// How one drive changed since a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub mountpoint: String,
    pub used_bytes: u64,
    /// None if this drive cannot be compared; `note` says why.
    pub used_delta_bytes: Option<i64>,
    pub inodes_delta: Option<i64>,
    /// Only given for periods long enough to extrapolate from.
    pub bytes_per_day: Option<i64>,
    pub days_until_full: Option<f64>,
    pub note: Option<&'static str>,
}

/// A trend over less than this says little about tomorrow.
const MIN_TREND_SECS: i64 = 6 * 3600;

pub fn growth(base: &Snapshot, now: &[Stats], ts: i64) -> Vec<Change> {
    let age = ts - base.ts;
    let delta = |now: u64, was: u64| (now as i128 - was as i128) as i64;
    now.iter()
        .map(|s| {
            let there = base
                .mounts
                .iter()
                .find(|m| m.mountpoint == s.mount.mountpoint);
            // Names like /dev/sdb1 can move between drives at every boot.
            let was = there.filter(|m| m.device == s.mount.device || m.size == s.size);
            let used = was.map(|m| delta(s.used, m.used));
            let per_day = used
                .filter(|_| age >= MIN_TREND_SECS)
                .map(|d| (d as f64 / age as f64 * 86_400.0) as i64);
            Change {
                mountpoint: s.mount.mountpoint.clone(),
                used_bytes: s.used,
                used_delta_bytes: used,
                inodes_delta: was
                    .filter(|_| s.inodes > 0)
                    .map(|m| delta(s.inodes_used, m.inodes_used)),
                bytes_per_day: per_day,
                days_until_full: per_day
                    .filter(|d| *d > 0)
                    .map(|d| s.avail as f64 / d as f64),
                note: match (there, was) {
                    (None, _) => Some("not in that snapshot"),
                    (Some(_), None) => Some("a different drive was mounted there"),
                    _ => None,
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::Mount;

    fn stats(mount: &str, used: u64, avail: u64) -> Stats {
        Stats {
            mount: Mount {
                device: "d".into(),
                mountpoint: mount.into(),
                fstype: "ext4".into(),
                options: String::new(),
            },
            size: used + avail,
            used,
            avail,
            inodes: 0,
            inodes_used: 0,
            alias_of: None,
        }
    }
    fn at(ts: i64, stats: &[Stats]) -> Snapshot {
        Snapshot {
            ts,
            ..Snapshot::now(stats)
        }
    }

    #[test]
    fn growth_over_a_day() {
        let base = at(1000, &[stats("/x", 10, 90)]);
        let now = [stats("/x", 30, 70), stats("/new", 5, 5)];
        let g = growth(&base, &now, 1000 + 2 * 86_400);
        assert_eq!(g[0].used_delta_bytes, Some(20));
        assert_eq!(g[0].bytes_per_day, Some(10));
        assert_eq!(g[0].days_until_full, Some(7.0));
        assert_eq!(g[0].inodes_delta, None, "no inode counts");
        assert_eq!(g[1].used_delta_bytes, None, "unknown is not zero");
        // One minute says nothing about a day.
        let g = growth(&base, &now, 1060);
        assert_eq!(g[0].used_delta_bytes, Some(20));
        assert_eq!((g[0].bytes_per_day, g[0].days_until_full), (None, None));
        // Device names change between boots; the drive is the same.
        let mut renamed = stats("/x", 30, 70);
        renamed.mount.device = "e".into();
        let g = growth(&base, &[renamed.clone()], 1060);
        assert_eq!((g[0].used_delta_bytes, g[0].note), (Some(20), None));
        renamed.size = 5000;
        let g = growth(&base, &[renamed], 1060);
        assert_eq!(g[0].used_delta_bytes, None);
        assert!(g[0].note.unwrap().contains("different drive"));
        assert_eq!(missing(&base, &[stats("/y", 1, 1)]), ["/x"]);
        // Shrinking never fills up.
        let g = growth(&base, &[stats("/x", 5, 95)], 1000 + 86_400);
        assert_eq!(g[0].used_delta_bytes, Some(-5));
        assert_eq!(g[0].days_until_full, None);
    }
    #[test]
    fn baseline_is_old_enough() {
        const H: i64 = 3600;
        let now = 1000 * H;
        let pick = |ages: &[i64]| {
            let snaps: Vec<_> = ages.iter().map(|a| at(now - a * H, &[])).collect();
            baseline(&snaps, 24 * H, now).map(|s| (now - s.ts) / H)
        };
        assert_eq!(pick(&[1, 20, 25, 90]), Some(25));
        // One saved just now must not hide the last useful one.
        assert_eq!(pick(&[0, 72]), Some(72));
        assert_eq!(pick(&[0, 1, 5]), Some(5), "the oldest there is");
        assert_eq!(pick(&[-3, 30]), Some(30), "from the future");
        assert_eq!(pick(&[-3]), None);
        assert_eq!(pick(&[]), None);
    }
}
