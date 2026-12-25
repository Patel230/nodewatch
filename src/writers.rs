//! Who is writing to a drive. Linux tells us how fast each process writes
//! (/proc/<pid>/io) and which files it holds open for writing, but not how
//! fast it writes to each file, so both are reported side by side.

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const SAMPLES: usize = 3;
const OTHERS: usize = 5;

#[derive(Debug, Clone, Serialize)]
pub struct Writer {
    pub pid: u32,
    pub name: String,
    /// Command line, with likely secrets masked.
    pub command: Option<String>,
    /// How fast the process writes to all drives together. None if unreadable.
    pub write_bytes_per_sec: Option<f64>,
    /// Files it has open for writing on the drives asked about.
    pub open_for_write: usize,
    pub sample_paths: Vec<String>,
    /// Space held by deleted files it still has open; freed when it exits.
    pub deleted_open_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// None means every drive.
    pub target: Option<String>,
    pub sample_secs: f64,
    pub processes_inspected: usize,
    /// Processes of other users that could not be looked at without root.
    pub processes_not_permitted: usize,
    /// Fastest writers first.
    pub writers: Vec<Writer>,
    pub writers_omitted: usize,
    /// Processes writing during the sample with no file seen open on the
    /// target: they may write there in short bursts, or to another drive.
    pub other_active_writers: Vec<Writer>,
    pub other_active_writers_omitted: usize,
}

/// Which files count.
struct Target {
    devices: HashSet<u64>,
    /// Only files below this folder, under any of its names, if the target is
    /// not a whole drive.
    under: Option<Vec<PathBuf>>,
}

impl Target {
    fn new(path: Option<&str>) -> Result<(Self, Option<String>)> {
        let all = crate::disk::all_stats()?;
        let Some(path) = path else {
            let devices = all
                .iter()
                .filter_map(|s| Some(fs::metadata(&s.mount.mountpoint).ok()?.dev()))
                .collect();
            return Ok((
                Self {
                    devices,
                    under: None,
                },
                None,
            ));
        };
        let real = fs::canonicalize(path).with_context(|| path.to_string())?;
        let name = real.to_string_lossy().into_owned();
        Ok((
            Self {
                devices: HashSet::from([fs::metadata(&real)
                    .with_context(|| path.to_string())?
                    .dev()]),
                under: crate::disk::names_of(&real)?,
            },
            Some(name),
        ))
    }

    fn covers(&self, dev: u64, path: &Path) -> bool {
        self.devices.contains(&dev)
            && self
                .under
                .as_ref()
                .is_none_or(|u| u.iter().any(|u| path.starts_with(u)))
    }
}

fn pids() -> Vec<u32> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse().ok())
        .collect()
}

/// Bytes the process has sent to storage since it started.
fn written(pid: u32) -> Option<u64> {
    fs::read_to_string(format!("/proc/{pid}/io"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("write_bytes: ")?.parse().ok())
}

/// Start tick of a process, so a reused pid is not mistaken for the
/// same process. None if it is gone.
fn start_tick(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let f: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // After comm: field 22 (starttime) is index 19.
    f.get(19)?.parse().ok()
}

fn opened_for_write(pid: u32, fd: &str) -> bool {
    fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}"))
        .ok()
        .and_then(|s| {
            let flags = s.lines().find_map(|l| l.strip_prefix("flags:"))?.trim();
            i64::from_str_radix(flags, 8).ok()
        })
        .is_some_and(|flags| flags & libc::O_ACCMODE as i64 != libc::O_RDONLY as i64)
}

/// Look at one process. None if we are not allowed to, or it is gone.
fn inspect(pid: u32, target: &Target) -> Option<Writer> {
    let fds = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let mut w = Writer {
        pid,
        name: fs::read_to_string(format!("/proc/{pid}/comm"))
            .unwrap_or_default()
            .trim()
            .to_string(),
        command: None,
        write_bytes_per_sec: None,
        open_for_write: 0,
        sample_paths: Vec::new(),
        deleted_open_bytes: 0,
    };
    // A file can be open several times, for reading as well as writing.
    let (mut deleted, mut written_to) = (HashSet::new(), HashSet::new());
    for fd in fds.flatten() {
        // Follows the link to the open file, even if that has been deleted.
        let Ok(md) = fs::metadata(fd.path()) else {
            continue;
        };
        if !md.is_file() || !target.devices.contains(&md.dev()) {
            continue;
        }
        let Ok(path) = fs::read_link(fd.path()) else {
            continue;
        };
        if !target.covers(md.dev(), &path) {
            continue;
        }
        let id = (md.dev(), md.ino());
        if md.nlink() == 0 && deleted.insert(id) {
            w.deleted_open_bytes += md.blocks() * 512;
        }
        if opened_for_write(pid, &fd.file_name().to_string_lossy()) && written_to.insert(id) {
            w.open_for_write += 1;
            if w.sample_paths.len() < SAMPLES {
                w.sample_paths.push(path.to_string_lossy().into_owned());
            }
        }
    }
    Some(w)
}

/// Watch for `sample`, then list up to `top` processes. `path` may be a
/// drive or any folder; None means every drive.
pub fn run(
    path: Option<&str>,
    sample: Duration,
    top: usize,
    cancel: &AtomicBool,
) -> Result<Report> {
    let (target, name) = Target::new(path)?;
    // Each reading has its own time: a pass is slow on a busy machine.
    // Record the start tick so a reused pid is not matched to its
    // predecessor's baseline.
    let before: HashMap<u32, (Instant, u64, Option<u64>)> = pids()
        .into_iter()
        .filter_map(|p| Some((p, (Instant::now(), written(p)?, start_tick(p)))))
        .collect();
    let started = Instant::now();
    crate::stop::sleep(sample, cancel);
    let sample_secs = started.elapsed().as_secs_f64();

    let (mut writers, mut others) = (Vec::new(), Vec::new());
    let (mut inspected, mut denied) = (0, 0);
    for pid in pids() {
        let rate = before.get(&pid).and_then(|(at, was, start)| {
            // A reused pid, or a window too short to measure, gives no
            // trustworthy rate. A missing start tick at either end
            // cannot prove the pid is the same process.
            if start.is_none()
                || *start != start_tick(pid)
                || at.elapsed() < Duration::from_millis(50)
            {
                return None;
            }
            let now = written(pid)?;
            Some(now.saturating_sub(*was) as f64 / at.elapsed().as_secs_f64())
        });
        let Some(mut w) = inspect(pid, &target) else {
            if Path::new(&format!("/proc/{pid}")).exists() {
                denied += 1;
            }
            continue;
        };
        inspected += 1;
        w.write_bytes_per_sec = rate;
        if w.open_for_write > 0 || w.deleted_open_bytes > 0 {
            writers.push(w);
        } else if rate.is_some_and(|r| r > 0.0) {
            others.push(w);
        }
    }
    let order = |a: &Writer, b: &Writer| {
        let rate = |w: &Writer| w.write_bytes_per_sec.unwrap_or(0.0);
        rate(b)
            .total_cmp(&rate(a))
            .then(b.deleted_open_bytes.cmp(&a.deleted_open_bytes))
            .then(b.open_for_write.cmp(&a.open_for_write))
    };
    writers.sort_by(order);
    others.sort_by(order);
    let writers_omitted = writers.len().saturating_sub(top);
    writers.truncate(top);
    let others_omitted = others.len().saturating_sub(OTHERS);
    others.truncate(OTHERS);
    for w in writers.iter_mut().chain(others.iter_mut()) {
        w.command = crate::system::command_line(w.pid)
            .map(|c| crate::render::truncate(&c, crate::system::MAX_COMMAND));
    }
    Ok(Report {
        target: name,
        sample_secs,
        processes_inspected: inspected,
        processes_not_permitted: denied,
        writers,
        writers_omitted,
        other_active_writers: others,
        other_active_writers_omitted: others_omitted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn finds_real_writers_only() {
        let dir = std::env::temp_dir().join(format!("nodewatch-writers-{}", std::process::id()));
        let near = dir.with_file_name(format!(
            "{}-near",
            dir.file_name().unwrap().to_string_lossy()
        ));
        for d in [&dir, &near] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("read-only"), b"x").unwrap();
        }
        let me = std::process::id();
        let look = || {
            let never = AtomicBool::new(false);
            let r = run(dir.to_str(), Duration::ZERO, 100, &never).unwrap();
            r.writers.into_iter().find(|w| w.pid == me)
        };
        let _reader = fs::File::open(dir.join("read-only")).unwrap();
        let _elsewhere = fs::File::create(near.join("log")).unwrap();
        assert!(look().is_none(), "reading, or writing next door, counted");

        // Opened for reading first, which must not hide the writing.
        fs::write(dir.join("log"), b"").unwrap();
        let _also_read = fs::File::open(dir.join("log")).unwrap();
        let mut log = fs::File::create(dir.join("log")).unwrap();
        log.write_all(&[1; 100_000]).unwrap();
        log.sync_all().unwrap();
        let w = look().expect("open for writing");
        assert_eq!((w.open_for_write, w.deleted_open_bytes), (1, 0));
        assert!(w.sample_paths[0].ends_with("/log"));

        fs::remove_file(dir.join("log")).unwrap();
        assert!(look().expect("still open").deleted_open_bytes >= 100_000);
        for d in [&dir, &near] {
            fs::remove_dir_all(d).unwrap();
        }
        let never = AtomicBool::new(false);
        assert!(run(dir.to_str(), Duration::ZERO, 1, &never).is_err());
    }
}
