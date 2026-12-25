//! What is using space: one walk that totals folders and finds the biggest
//! files. It stays on one filesystem, counts real disk use like `du`, and
//! says so when it could not see everything.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const EXAMPLES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum By {
    /// Disk space used.
    Size,
    /// Number of files and folders (what uses up inodes).
    Files,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub top: usize,
    pub files: usize,
    /// How many levels of folders to list.
    pub depth: usize,
    pub by: By,
    pub deadline: Option<Instant>,
    /// Top-level folders walked at the same time.
    pub threads: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            top: 10,
            files: 10,
            depth: 1,
            by: By::Size,
            deadline: None,
            // More would only make the drive seek more.
            threads: 4,
        }
    }
}

/// Live counters, for a progress line.
#[derive(Debug, Default)]
pub struct Progress {
    pub entries: AtomicU64,
    pub bytes: AtomicU64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Dir {
    pub path: String,
    /// Space used on disk, everything below included.
    pub bytes: u64,
    /// Files and folders in it, itself included.
    pub entries: u64,
    /// False if the scan stopped before the end of this folder, or could not
    /// read part of it. `bytes` is then a minimum.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct File {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Unreadable {
    pub count: u64,
    pub examples: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub root: String,
    /// True only if everything under root was counted.
    pub complete: bool,
    /// "timeout" or "cancelled" if the scan was cut short.
    pub stopped_by: Option<&'static str>,
    pub elapsed_ms: u64,
    pub counted_bytes: u64,
    pub entries: u64,
    /// What the filesystem itself reports as used, if root is a whole drive.
    pub filesystem_used_bytes: Option<u64>,
    pub unreadable: Unreadable,
    pub dirs: Vec<Dir>,
    /// Folders found but not in `dirs` because of the `top` limit.
    pub dirs_omitted: usize,
    /// Files directly in root, which belong to no folder in `dirs`.
    pub root_files_bytes: u64,
    pub root_files_entries: u64,
    pub root_files_complete: bool,
    pub files: Vec<File>,
}

struct Shared<'a> {
    opts: &'a Options,
    cancel: &'a AtomicBool,
    progress: &'a Progress,
    root_dev: u64,
    /// Files with several names, so each is counted once.
    linked: Mutex<HashSet<(u64, u64)>>,
}

impl Shared<'_> {
    fn stop(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
            || self.opts.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// Disk use of one entry; zero for another name of a file already counted.
    fn size(&self, md: &Metadata) -> u64 {
        let id = file_id(md);
        if let Some((dev, ino, links)) = id {
            if links > 1 && !md.is_dir() {
                let mut linked = self.linked.lock().unwrap_or_else(|e| e.into_inner());
                if !linked.insert((dev, ino)) {
                    return 0;
                }
            }
        }
        allocated(md)
    }
}

/// What one worker found.
#[derive(Default)]
struct Found {
    dirs: Vec<Dir>,
    files: BinaryHeap<Reverse<(u64, String)>>,
    unreadable: Unreadable,
    bytes: u64,
    entries: u64,
    stopped: bool,
}

impl Found {
    fn file(&mut self, bytes: u64, path: &Path, keep: usize) {
        if bytes == 0 || keep == 0 {
            return;
        }
        let full = self.files.len() >= keep;
        if full && self.files.peek().is_some_and(|m| bytes <= m.0 .0) {
            return;
        }
        self.files
            .push(Reverse((bytes, path.to_string_lossy().into_owned())));
        if full {
            self.files.pop();
        }
    }

    fn missed(&mut self, path: Option<&Path>) {
        self.unreadable.count += 1;
        if self.unreadable.examples.len() < EXAMPLES {
            if let Some(p) = path {
                let p = p.to_string_lossy().into_owned();
                self.unreadable.examples.push(p);
            }
        }
    }
}

/// Scan `root` until done, cancelled or past the deadline. Only a root that
/// cannot be listed is an error; anything else is reported in the result.
pub fn run(root: &str, opts: &Options, cancel: &AtomicBool, progress: &Progress) -> Result<Report> {
    let started = Instant::now();
    let root = fs::canonicalize(root).with_context(|| root.to_string())?;
    let root_md = fs::metadata(&root).with_context(|| root.display().to_string())?;
    if !root_md.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    let shared = Shared {
        opts,
        cancel,
        progress,
        // Unix: the metadata already read. Non-Unix: device() is always 0,
        // so the volume is identified from the path's root component.
        #[cfg(unix)]
        root_dev: device(&root_md),
        #[cfg(not(unix))]
        root_dev: device_of_path(&root),
        linked: Mutex::new(HashSet::new()),
    };

    let mut found = Found::default();
    let (mut root_files_bytes, mut root_files_entries) = (0, 0);
    found.bytes += shared.size(&root_md);
    found.entries += 1;
    let mut children: Vec<PathBuf> = Vec::new();
    for e in fs::read_dir(&root).with_context(|| root.display().to_string())? {
        if shared.stop() {
            found.stopped = true;
            break;
        }
        let Ok(e) = e else {
            found.missed(None);
            continue;
        };
        let path = e.path();
        match fs::symlink_metadata(&path) {
            Ok(md) if md.is_dir() => {
                // Other drives and /proc are mounted here, not stored here.
                // `md` is already the entry's metadata: use its device.
                #[cfg(unix)]
                if device(&md) == shared.root_dev {
                    children.push(path);
                }
                #[cfg(not(unix))]
                if device_of_path(&path) == shared.root_dev {
                    children.push(path);
                }
            }
            Ok(md) => {
                let bytes = shared.size(&md);
                root_files_bytes += bytes;
                root_files_entries += 1;
                found.bytes += bytes;
                found.entries += 1;
                progress.entries.fetch_add(1, Ordering::Relaxed);
                progress.bytes.fetch_add(bytes, Ordering::Relaxed);
                found.file(bytes, &path, opts.files);
            }
            Err(e) => note_error(&mut found, &e, &path),
        }
    }

    // An unreadable root entry leaves root_files_complete false, even if
    // no child was cut short.
    let root_files_complete = !found.stopped && found.unreadable.count == 0;
    let next = AtomicUsize::new(0);
    let workers: Vec<Found> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..opts.threads.max(1).min(children.len()))
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Found::default();
                    while let Some(dir) = children.get(next.fetch_add(1, Ordering::Relaxed)) {
                        walk(dir, &shared, &mut mine);
                    }
                    mine
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| match h.join() {
                Ok(found) => found,
                Err(_) => join_error_found(),
            })
            .collect()
    });
    for w in workers {
        found.bytes += w.bytes;
        found.entries += w.entries;
        found.stopped |= w.stopped;
        found.unreadable.count += w.unreadable.count;
        found.unreadable.examples.extend(w.unreadable.examples);
        found.dirs.extend(w.dirs);
        found.files.extend(w.files);
    }
    found.unreadable.examples.sort();
    found.unreadable.examples.truncate(EXAMPLES);

    let stopped_by = match found.stopped {
        false => None,
        true if cancel.load(Ordering::Relaxed) => Some("cancelled"),
        true => Some("timeout"),
    };
    let mut dirs = found.dirs;
    dirs.sort_by(|a, b| {
        let key = |d: &Dir| match opts.by {
            By::Size => (d.bytes, d.entries),
            By::Files => (d.entries, d.bytes),
        };
        key(b).cmp(&key(a)).then_with(|| a.path.cmp(&b.path))
    });
    let dirs_omitted = dirs.len().saturating_sub(opts.top);
    dirs.truncate(opts.top);
    let mut files: Vec<(u64, String)> = found.files.into_iter().map(|r| r.0).collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    files.truncate(opts.files);

    let root = root.to_string_lossy().into_owned();
    Ok(Report {
        complete: stopped_by.is_none() && found.unreadable.count == 0,
        stopped_by,
        elapsed_ms: started.elapsed().as_millis() as u64,
        counted_bytes: found.bytes,
        entries: found.entries,
        filesystem_used_bytes: crate::disk::whole_drive_used(&root),
        root,
        unreadable: found.unreadable,
        dirs,
        dirs_omitted,
        root_files_bytes,
        root_files_entries,
        root_files_complete,
        files: files
            .into_iter()
            .map(|(bytes, path)| File { path, bytes })
            .collect(),
    })
}

/// Total one top-level folder into `out`, listing folders down to `depth`.
/// A worker thread that panicked: its partial results are lost, so mark
/// the scan stopped and count one unreadable entry instead of dropping it.
fn join_error_found() -> Found {
    let mut found = Found {
        stopped: true,
        ..Default::default()
    };
    found.missed(None);
    found
}

fn walk(top: &Path, shared: &Shared, out: &mut Found) {
    let max_depth = shared.opts.depth.max(1);
    let base = out.dirs.len();
    // Indexes into out.dirs of the listed folders that contain the current
    // entry, outermost first.
    let mut open: Vec<usize> = Vec::new();
    let mut stopped = false;
    for e in walkdir::WalkDir::new(top)
        .follow_links(false)
        .same_file_system(true)
    {
        if shared.stop() {
            stopped = true;
            break;
        }
        let (depth, entry) = match e {
            Ok(e) => (e.depth(), e),
            Err(e) => {
                let vanished = e
                    .io_error()
                    .is_some_and(|x| x.kind() == std::io::ErrorKind::NotFound);
                if !vanished {
                    out.missed(e.path());
                    mark_incomplete(out, e.path(), top);
                }
                continue;
            }
        };
        open.truncate(depth.min(max_depth));
        let md = match entry.metadata() {
            Ok(md) => md,
            Err(e) => {
                if e.io_error()
                    .is_none_or(|x| x.kind() != std::io::ErrorKind::NotFound)
                {
                    out.missed(Some(entry.path()));
                    mark_incomplete(out, Some(entry.path()), top);
                }
                continue;
            }
        };
        if md.is_dir() {
            // Mountpoints are yielded but not entered. On Unix `md` already
            // carries the device, so no extra stat per entry. Off Unix
            // device() is always 0, so use the path's root component.
            #[cfg(unix)]
            if device(&md) != shared.root_dev {
                continue;
            }
            #[cfg(not(unix))]
            if device_of_path(entry.path()) != shared.root_dev {
                continue;
            }
            if depth < max_depth {
                open.push(out.dirs.len());
                out.dirs.push(Dir {
                    path: entry.path().to_string_lossy().into_owned(),
                    bytes: 0,
                    entries: 0,
                    complete: true,
                });
            }
        }

        let bytes = shared.size(&md);
        for i in &open {
            out.dirs[*i].bytes += bytes;
            out.dirs[*i].entries += 1;
        }
        out.bytes += bytes;
        out.entries += 1;
        if md.is_file() {
            out.file(bytes, entry.path(), shared.opts.files);
        }
        shared.progress.entries.fetch_add(1, Ordering::Relaxed);
        shared.progress.bytes.fetch_add(bytes, Ordering::Relaxed);
    }
    if stopped {
        out.stopped = true;
        if out.dirs.len() == base {
            out.dirs.push(Dir {
                path: top.to_string_lossy().into_owned(),
                bytes: 0,
                entries: 0,
                complete: false,
            });
        }
        // Folders already left behind are finished; the open ones are not.
        out.dirs[base].complete = false;
        for i in &open {
            out.dirs[*i].complete = false;
        }
    }
}

/// Mark every listed folder containing `path` incomplete. `open` still
/// reflects the previous entry's ancestry, so match by path prefix
/// instead; `top` itself is the fallback when the failure is above it.
fn mark_incomplete(out: &mut Found, path: Option<&Path>, top: &Path) {
    let mut marked = false;
    if let Some(p) = path {
        for d in &mut out.dirs {
            if p.starts_with(Path::new(&d.path)) {
                d.complete = false;
                marked = true;
            }
        }
    }
    if !marked {
        if let Some(d) = out
            .dirs
            .iter_mut()
            .find(|d| d.path == top.to_string_lossy())
        {
            d.complete = false;
        }
    }
}

fn note_error(found: &mut Found, e: &std::io::Error, path: &Path) {
    if e.kind() != std::io::ErrorKind::NotFound {
        found.missed(Some(path));
    }
}

#[cfg(unix)]
pub fn allocated(md: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.blocks() * 512
}
#[cfg(unix)]
pub fn device(md: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.dev()
}
#[cfg(unix)]
pub fn file_id(md: &Metadata) -> Option<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((md.dev(), md.ino(), md.nlink()))
}

#[cfg(not(unix))]
pub fn allocated(md: &Metadata) -> u64 {
    // No allocated-block count off Unix; apparent size is the best known,
    // and hardlink dedup is unavailable (file_id is None).
    if md.is_file() {
        md.len()
    } else {
        0
    }
}
#[cfg(not(unix))]
pub fn device_of_path(path: &Path) -> u64 {
    // No device id off Unix; identify the volume by its root component
    // (Windows drive letter, else the first path component) so a scan
    // does not walk across volumes.
    use std::path::Component;
    match path.components().next() {
        Some(Component::Prefix(p)) => {
            let s = p.as_os_str().to_string_lossy();
            s.bytes()
                .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64))
        }
        Some(Component::RootDir) => 1,
        Some(c) => {
            let s = c.as_os_str().to_string_lossy();
            s.bytes()
                .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64))
        }
        None => 0,
    }
}
#[cfg(not(unix))]
pub fn device(_: &Metadata) -> u64 {
    0
}
#[cfg(not(unix))]
pub fn file_id(_: &Metadata) -> Option<(u64, u64, u64)> {
    None
}

/// A deadline `secs` from now; zero means none.
pub fn deadline(secs: u64) -> Option<Instant> {
    (secs > 0).then(|| Instant::now() + Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);
    impl Tree {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("nodewatch-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(fs::canonicalize(p).unwrap())
        }
        fn file(&self, path: &str, len: usize) -> PathBuf {
            let p = self.0.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, vec![1u8; len]).unwrap();
            p
        }
        fn scan(&self, opts: &Options) -> Report {
            let never = AtomicBool::new(false);
            run(self.0.to_str().unwrap(), opts, &never, &Progress::default()).unwrap()
        }
    }
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn names(r: &Report) -> Vec<&str> {
        r.dirs
            .iter()
            .map(|d| d.path.strip_prefix(&r.root).unwrap())
            .collect()
    }

    #[test]
    fn join_error_synthesizes_stopped_unreadable() {
        let f = join_error_found();
        assert!(f.stopped);
        assert_eq!(f.unreadable.count, 1);
    }
    #[test]
    fn totals_folders_and_finds_files() {
        let t = Tree::new("scan-totals");
        t.file("big/a", 100_000);
        t.file("big/nested/b", 200_000);
        t.file("small/c", 10_000);
        t.file("loose", 50_000);
        let r = t.scan(&Options::default());
        assert_eq!(names(&r), ["/big", "/small"]);
        assert_eq!(r.dirs[0].entries, 4, "big, a, nested, b");
        assert!(r.dirs[0].bytes >= 300_000);
        assert!(r.root_files_bytes >= 50_000);
        assert!(r.complete && r.stopped_by.is_none());
        let sum: u64 = r.dirs.iter().map(|d| d.bytes).sum();
        let own = allocated(&fs::metadata(&t.0).unwrap());
        assert_eq!(r.counted_bytes, own + sum + r.root_files_bytes);
        assert_eq!((r.root_files_entries, r.entries), (1, 8));
        assert_eq!(r.files.len(), 4);
        assert!(r.files[0].path.ends_with("nested/b"));

        let r = t.scan(&Options {
            depth: 2,
            top: 2,
            files: 1,
            ..Default::default()
        });
        assert_eq!(names(&r), ["/big", "/big/nested"]);
        assert_eq!((r.dirs_omitted, r.files.len()), (1, 1));
    }

    #[test]
    fn can_rank_by_number_of_files() {
        let t = Tree::new("scan-many");
        t.file("few/a", 500_000);
        for i in 0..20 {
            t.file(&format!("many/{i}"), 1);
        }
        let opts = Options {
            by: By::Files,
            ..Default::default()
        };
        assert_eq!(names(&t.scan(&opts)), ["/many", "/few"]);
        assert_eq!(names(&t.scan(&Options::default())), ["/few", "/many"]);
    }

    #[test]
    #[cfg(unix)]
    fn counts_disk_use_not_length() {
        let t = Tree::new("scan-sparse");
        let a = t.file("d/data", 400_000);
        fs::hard_link(&a, t.0.join("d/same")).unwrap();
        let sparse = fs::File::create(t.0.join("d/sparse")).unwrap();
        sparse.set_len(5 << 30).unwrap();
        std::os::unix::fs::symlink("/", t.0.join("d/link")).unwrap();
        let r = t.scan(&Options::default());
        assert!(
            (400_000..700_000).contains(&r.dirs[0].bytes),
            "{} bytes",
            r.dirs[0].bytes
        );
    }

    #[test]
    #[cfg(unix)]
    fn says_what_it_could_not_read() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root can read everything
        }
        let t = Tree::new("scan-locked");
        t.file("a/ok", 10);
        let locked = t.file("b/locked/x", 10).parent().unwrap().to_path_buf();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let r = t.scan(&Options::default());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!r.complete);
        assert_eq!(r.stopped_by, None);
        assert_eq!(r.unreadable.count, 1);
        assert!(r.unreadable.examples[0].ends_with("b/locked"));
        let by_name = |n: &str| r.dirs.iter().find(|d| d.path.ends_with(n)).unwrap();
        assert!(by_name("/a").complete);
        assert!(!by_name("/b").complete);
    }

    #[test]
    fn stops_when_told_and_says_so() {
        let t = Tree::new("scan-stop");
        t.file("a/x", 10);
        t.file("b/y", 10);
        let r = t.scan(&Options {
            deadline: Some(Instant::now()),
            ..Default::default()
        });
        assert_eq!(r.stopped_by, Some("timeout"));
        assert!(!r.complete);
        // The limit also holds for files directly in the root.
        assert!(r.entries <= 2);
        let stop = AtomicBool::new(true);
        let root = t.0.to_str().unwrap();
        let r = run(root, &Options::default(), &stop, &Progress::default()).unwrap();
        assert_eq!(r.stopped_by, Some("cancelled"));
    }

    #[test]
    fn bad_roots_are_errors() {
        let t = Tree::new("scan-bad");
        let f = t.file("f", 1);
        let never = AtomicBool::new(false);
        for p in [t.0.join("nope"), f] {
            let (o, pr) = (Options::default(), Progress::default());
            assert!(run(p.to_str().unwrap(), &o, &never, &pr).is_err());
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn leaves_out_other_filesystems() {
        // /dev is small and normally has /dev/shm and /dev/pts mounted in it.
        let never = AtomicBool::new(false);
        let opts = Options {
            top: 1000,
            ..Default::default()
        };
        let r = run("/dev", &opts, &never, &Progress::default()).unwrap();
        let dev = device(&fs::metadata("/dev").unwrap());
        for d in &r.dirs {
            assert_eq!(device(&fs::metadata(&d.path).unwrap()), dev, "{}", d.path);
        }
    }
}
