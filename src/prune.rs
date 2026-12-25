//! Safe cleanup. Allowlist-only: regenerable caches and stale temp dirs.
//! NEVER deletes anything not on the list, or a temp dir that holds a project.
//!
//! Callers name candidates by id, never by path. Ids are looked up in a list
//! made fresh for each deletion, so nothing outside the allowlist can be
//! asked for, and every item is checked again just before it is deleted.

use crate::scan::{allocated, device, file_id};
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Remove a /tmp/.tmp* entry in which nothing changed for max_age.
    StaleTmp { max_age: Duration },
    /// Run `go clean -cache` (regenerable build cache).
    GoCleanCache,
    /// Run `docker builder prune -f` (build cache only, no images/volumes).
    DockerBuilderPrune,
}

/// Absolute path of a cleanup tool, resolved once from a sane PATH.
/// Relative PATH entries are ignored, so a planted ./docker or ./go
/// cannot be executed. None if not found or not executable.
fn resolve_tool(prog: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for d in std::env::split_paths(&path) {
        if !d.is_absolute() {
            continue;
        }
        let cand = d.join(prog);
        #[cfg(unix)]
        let ok = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&cand).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        };
        #[cfg(not(unix))]
        let ok = cand.is_file();
        if ok {
            return Some(cand);
        }
    }
    None
}

fn which(prog: &str) -> bool {
    resolve_tool(prog).is_some()
}

/// The shape `apply` gives a quarantined item: a unix timestamp, `-`,
/// then the original `.tmp*` name. Anything else was not put there
/// by us and must never be purged or restored as ours.
fn valid_quarantine_name(name: &str) -> bool {
    let Some((ts, rest)) = name.split_once('-') else {
        return false;
    };
    !ts.is_empty()
        && ts.bytes().all(|b| b.is_ascii_digit())
        && ts.parse::<i64>().is_ok()
        && rest.starts_with(".tmp")
}

/// Rename without overwriting: on Linux, `renameat2` with
/// `RENAME_NOREPLACE`; elsewhere, check for an existing destination
/// first and rename, treating a destination that appeared in between
/// as an error only via the pre-check (no atomic primitive there).
#[cfg(target_os = "linux")]
fn rename_no_replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let src_c = std::ffi::CString::new(src.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in path"))?;
    let dest_c = std::ffi::CString::new(dest.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in path"))?;
    // Raw syscall: musl's libc does not export renameat2, but the
    // kernel syscall exists on every Linux the binary targets.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            src_c.as_ptr(),
            libc::AT_FDCWD,
            dest_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
#[cfg(not(target_os = "linux"))]
fn rename_no_replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(dest).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }
    fs::rename(src, dest)
}

#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    /// Stable name to ask for this item by.
    pub id: String,
    #[serde(skip)]
    pub action: Action,
    pub path: Option<String>,
    /// The drive this would free space on.
    pub mountpoint: Option<String>,
    /// None if the size is not known, which is not the same as empty.
    pub bytes: Option<u64>,
    pub description: String,
    /// What deleting it costs.
    pub consequence: String,
}

const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// Scan for safe-to-clean candidates, biggest first. Deletes nothing. Ends
/// early, with what it has, once `cancel` is set.
pub fn candidates(cancel: &AtomicBool) -> Vec<Candidate> {
    candidates_with(cancel, &crate::disk::all_stats().unwrap_or_default())
}

/// The listing from drives already read, so a caller that just read
/// them does not read them again.
pub fn candidates_with(cancel: &AtomicBool, drives: &[crate::disk::Stats]) -> Vec<Candidate> {
    let mount = |p: &Path| crate::disk::drive_of(drives, p).map(|s| s.mount.mountpoint.clone());
    let mut out = Vec::new();
    // 1. Stale /tmp/.tmp* (agent leftovers; untouched for 24h).
    // Its real path, because that is what the system reports for open files.
    let tmp = fs::canonicalize("/tmp").unwrap_or_else(|_| "/tmp".into());
    for e in fs::read_dir(tmp).into_iter().flatten().flatten() {
        // A name that is not valid text could not be asked for by id.
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        let path = e.path();
        if !name.starts_with(".tmp") || cancel.load(Ordering::Relaxed) || !is_mine(&path) {
            continue;
        }
        let Ok(tree) = inspect(&path) else {
            continue;
        };
        if tree.idle >= MAX_AGE {
            out.push(Candidate {
                id: format!("tmp:{name}"),
                action: Action::StaleTmp { max_age: MAX_AGE },
                mountpoint: mount(&path),
                path: Some(path.to_string_lossy().into_owned()),
                bytes: Some(tree.bytes),
                description: format!("temporary files, unused for {}", fmt_age(tree.idle)),
                consequence: "not rebuilt, but nothing in it changed for over a day".into(),
            });
        }
    }
    // 2. Go build cache (regenerable; `go env GOCACHE` says where).
    if resolve_tool("go").is_some() {
        if let Some(dir) = go_cache() {
            out.push(Candidate {
                id: "go-build-cache".into(),
                action: Action::GoCleanCache,
                mountpoint: mount(&dir),
                bytes: Some(go_cache_size(&dir, cancel)),
                description: format!("Go build cache in {}", dir.display()),
                path: Some(dir.to_string_lossy().into_owned()),
                consequence: "the next Go builds are slower".into(),
            });
        }
    }
    // 3. Docker build cache. Its size takes minutes to ask for on a machine
    // with many volumes, so it is left unknown.
    if which("docker") && std::env::var_os("DOCKER_HOST").is_none_or(|v| v.is_empty()) {
        out.push(Candidate {
            id: "docker-build-cache".into(),
            action: Action::DockerBuilderPrune,
            path: None,
            mountpoint: None,
            bytes: None,
            description: "unused Docker build cache".into(),
            consequence: "the next image builds are slower; images and volumes are kept".into(),
        });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.bytes));
    out
}

/// Where Go keeps its cache, if that really is a Go cache: GOCACHE can be set
/// to anything, and `go clean -cache` deletes from whatever it names.
fn go_cache() -> Option<PathBuf> {
    let go = resolve_tool("go")?;
    let out = Command::new(go)
        .args(["env", "GOCACHE"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    is_go_cache(&dir).then_some(dir)
}

fn is_go_cache(dir: &Path) -> bool {
    let holds_home = std::env::var_os("HOME").is_some_and(|h| Path::new(&h).starts_with(dir));
    if !dir.is_absolute() || holds_home {
        return false;
    }
    // Never follow a symlink: a planted link could point the cache
    // check (and `go clean`) at an unrelated tree.
    let Ok(root_md) = fs::symlink_metadata(dir) else {
        return false;
    };
    if root_md.file_type().is_symlink() || !root_md.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut has_hex = false;
    let mut readme: Option<PathBuf> = None;
    for e in entries {
        let Ok(e) = e else { return false };
        let name = e.file_name();
        let name = name.to_string_lossy();
        // Every entry, including README and lock files, must be a
        // real file/dir, never a symlink.
        let Ok(md) = fs::symlink_metadata(e.path()) else {
            return false;
        };
        if md.file_type().is_symlink() {
            return false;
        }
        if name == "README" {
            if !md.is_file() {
                return false;
            }
            readme = Some(e.path());
            continue;
        }
        if name.ends_with(".lock") {
            if !md.is_file() {
                return false;
            }
            continue;
        }
        let is_hex_dir = name.len() == 2
            && name
                .chars()
                .all(|c| c.is_ascii_hexdigit() && c.is_lowercase())
            && md.is_dir();
        if is_hex_dir {
            has_hex = true;
        } else {
            return false;
        }
    }
    if !has_hex {
        return false;
    }
    // README check via the canonicalised directory, not by following
    // a (now rejected) symlink inside it.
    let Some(readme) = readme else { return false };
    fs::read_to_string(readme).is_ok_and(|s| s.contains("Go build system"))
}

/// Only what `go clean -cache` removes: the folders named 00 to ff.
fn go_cache_size(dir: &Path, cancel: &AtomicBool) -> u64 {
    let mut total = 0;
    for n in 0..256 {
        for e in walkdir::WalkDir::new(dir.join(format!("{n:02x}")))
            .into_iter()
            .flatten()
        {
            if cancel.load(Ordering::Relaxed) {
                return total;
            }
            total += e.metadata().map_or(0, |md| allocated(&md));
        }
    }
    total
}

/// Pick candidates by id. An unknown id is an error, so that a typo or an
/// outdated list deletes nothing at all.
pub fn select(cands: Vec<Candidate>, ids: &[String]) -> Result<Vec<Candidate>, String> {
    if let Some(bad) = ids.iter().find(|id| !cands.iter().any(|c| c.id == **id)) {
        return Err(bad.clone());
    }
    Ok(cands.into_iter().filter(|c| ids.contains(&c.id)).collect())
}

/// Which interface asked for a deletion; kept in the log.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Caller {
    Cli,
    Mcp,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub id: String,
    pub path: Option<String>,
    pub deleted: bool,
    /// Removal failed part-way: some of it is gone.
    pub partly_deleted: bool,
    /// Size measured before deletion; None if unknown.
    pub estimated_bytes: Option<u64>,
    /// Why it was not deleted, or what the cleanup tool reported.
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Freed {
    pub mountpoint: String,
    pub free_bytes_before: u64,
    pub free_bytes_after: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Applied {
    pub results: Vec<Outcome>,
    /// Real free space before and after. Other programs change it too.
    pub drives: Vec<Freed>,
    /// Set if the deletions could not be written to the log.
    pub log_error: Option<String>,
}

impl Applied {
    pub fn all_deleted(&self) -> bool {
        self.results.iter().all(|r| r.deleted)
    }
}

/// DELETES exactly the given candidates, one by one. Setting `cancel` lets
/// the current one finish and leaves the rest.
/// Apply candidates. When `quarantine` is set, `StaleTmp` entries are
/// renamed into the state-dir quarantine instead of deleted, so they
/// can be restored. Tool actions (go/docker) always delete: renaming
/// their caches is not safe.
pub fn apply_all(
    cands: &[Candidate],
    caller: Caller,
    cancel: &AtomicBool,
    quarantine: bool,
) -> Applied {
    let free = |mount: &str| {
        crate::disk::all_stats()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.mount.mountpoint == mount)
            .map(|s| s.avail)
    };
    let mut mounts: Vec<&String> = cands.iter().filter_map(|c| c.mountpoint.as_ref()).collect();
    mounts.sort();
    mounts.dedup();
    let before: Vec<_> = mounts.iter().map(|m| free(m)).collect();
    let mut log_error = None;
    let mut log = |event: &str, detail: serde_json::Value| {
        let entry = serde_json::json!({
            "time": crate::when::rfc3339(crate::state::now_unix()),
            "caller": caller,
            "event": event,
            "item": detail,
        });
        if let Err(e) = crate::state::append_prune(&entry) {
            if log_error.is_none() {
                log_error = Some(format!("{e:#}"));
            }
        }
    };
    let mut results = Vec::new();
    for c in cands {
        let mut outcome = Outcome {
            id: c.id.clone(),
            path: c.path.clone(),
            deleted: false,
            partly_deleted: false,
            estimated_bytes: c.bytes,
            message: None,
        };
        if cancel.load(Ordering::Relaxed) {
            outcome.message = Some("cancelled before it was started".into());
        } else {
            // Logged first, so that being killed half-way leaves a trace.
            log(
                "started",
                serde_json::json!({ "id": c.id, "path": c.path, "quarantine": quarantine }),
            );
            match apply(c, cancel, quarantine) {
                Ok(note) => {
                    outcome.deleted = true;
                    outcome.message = note;
                }
                Err(e) => {
                    outcome.partly_deleted = e.is::<Partly>();
                    outcome.message = Some(format!("{e:#}"));
                }
            }
            log("finished", serde_json::json!(outcome));
        }
        results.push(outcome);
    }
    let drives = mounts
        .iter()
        .zip(before)
        .filter_map(|(m, before)| {
            Some(Freed {
                mountpoint: m.to_string(),
                free_bytes_before: before?,
                free_bytes_after: free(m)?,
            })
        })
        .collect();
    Applied {
        results,
        drives,
        log_error,
    }
}

/// One quarantined item, as listed before a purge.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuarantineItem {
    /// The quarantine name: `<unix-ts>-<original name>`.
    pub name: String,
    /// When it was quarantined, from the name. None if the name has
    /// no parseable timestamp; such items are never purged.
    pub quarantined_at: Option<i64>,
    /// Size measured just now; None if it could not be measured.
    pub bytes: Option<u64>,
    /// Mountpoint of the drive holding it.
    pub mountpoint: Option<String>,
}

/// List quarantined items, oldest first. The age comes from the
/// leading timestamp in the name (the rename instant), so a file
/// modified inside the tree cannot fake its age.
pub fn quarantine_items() -> Vec<QuarantineItem> {
    let Ok(qdir) = crate::state::quarantine_dir() else {
        return Vec::new();
    };
    let mut out: Vec<QuarantineItem> = fs::read_dir(qdir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let quarantined_at = name
                .split_once('-')
                .and_then(|(ts, _)| ts.parse::<i64>().ok());
            let bytes = inspect(&e.path()).ok().map(|t| t.bytes);
            let mountpoint = crate::disk::all_stats().ok().and_then(|all| {
                crate::disk::drive_of(&all, &e.path()).map(|s| s.mount.mountpoint.clone())
            });
            Some(QuarantineItem {
                name,
                quarantined_at,
                bytes,
                mountpoint,
            })
        })
        .collect();
    out.sort_by_key(|i| i.quarantined_at.unwrap_or(i64::MAX));
    out
}

/// What `purge_quarantine` would delete: items with a parseable
/// timestamp at least `max_age` old. Unparseable names are kept,
/// always, so a hand-dropped file is never touched.
pub fn purge_plan(items: &[QuarantineItem], max_age: Duration) -> Vec<QuarantineItem> {
    let now = crate::state::now_unix() as i128;
    items
        .iter()
        .filter(|i| {
            valid_quarantine_name(&i.name)
                && i.quarantined_at
                    .is_some_and(|ts| now - i128::from(ts) >= i128::from(max_age.as_secs()))
        })
        .cloned()
        .collect()
}

/// Permanently delete the named quarantined items, one by one, with
/// the same guards as `apply`: mine, unused, unchanged, and the
/// quarantine parent re-derived from the canonical state dir.
/// Logged before and after each item, like `apply_all`.
pub fn purge_quarantine(names: &[String], caller: Caller, cancel: &AtomicBool) -> Applied {
    let mut log_error = None;
    let mut log = |event: &str, detail: serde_json::Value| {
        let entry = serde_json::json!({
            "time": crate::when::rfc3339(crate::state::now_unix()),
            "caller": caller,
            "event": event,
            "item": detail,
        });
        if let Err(e) = crate::state::append_prune(&entry) {
            if log_error.is_none() {
                log_error = Some(format!("{e:#}"));
            }
        }
    };
    let qdir = crate::state::quarantine_dir().unwrap_or_default();
    let mut results = Vec::new();
    for name in names {
        let mut outcome = Outcome {
            id: name.clone(),
            path: None,
            deleted: false,
            partly_deleted: false,
            estimated_bytes: None,
            message: None,
        };
        if cancel.load(Ordering::Relaxed) {
            outcome.message = Some("cancelled before it was started".into());
        } else {
            log("purge-started", serde_json::json!({ "name": name }));
            match purge_one(&qdir, name) {
                Ok(bytes) => {
                    outcome.deleted = true;
                    outcome.estimated_bytes = Some(bytes);
                }
                Err(e) => {
                    outcome.partly_deleted = e.is::<Partly>();
                    outcome.message = Some(format!("{e:#}"));
                }
            }
            log("purge-finished", serde_json::json!(outcome));
        }
        results.push(outcome);
    }
    Applied {
        results,
        drives: Vec::new(),
        log_error,
    }
}

fn purge_one(qdir: &Path, name: &str) -> Result<u64> {
    if !cfg!(target_os = "linux") {
        bail!("skipped: cannot verify use on this platform");
    }
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || Path::new(name).components().count() != 1
        || !valid_quarantine_name(name)
    {
        bail!("skipped: bad quarantine name");
    }
    // Re-check age at deletion time, not only in `purge_plan`: the
    // timestamp embedded in the name must be real and not in the
    // future (a hand-planted or clock-skewed name must not be purged).
    let ts = name
        .split_once('-')
        .and_then(|(ts, _)| ts.parse::<i64>().ok())
        .ok_or_else(|| anyhow::anyhow!("skipped: bad quarantine name"))?;
    if ts > crate::state::now_unix() {
        bail!("skipped: quarantine timestamp is in the future");
    }
    let p = qdir.join(name);
    if p.parent() != Some(qdir) {
        bail!("skipped: not directly inside quarantine");
    }
    if !is_mine(&p) {
        bail!("skipped: it belongs to another user");
    }
    let root_id = fs::symlink_metadata(&p)
        .ok()
        .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)));
    let tree = match inspect(&p) {
        Ok(t) => t,
        Err(why) => bail!("skipped: {why}"),
    };
    if root_id != tree.root_id {
        bail!("skipped: it was replaced since it was listed");
    }
    match in_use(&p, &tree.ids) {
        Ok(0) => {}
        Ok(unseen) => {
            bail!("skipped: {unseen} of your processes could not be checked for using it")
        }
        Err(user) => bail!("skipped: {user} is using it"),
    }
    if fs::symlink_metadata(&p)
        .ok()
        .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)))
        != tree.root_id
    {
        bail!("skipped: it changed while checking");
    }
    // The `if !cfg!` guard above already bails off Linux, but name
    // resolution needs a real `#[cfg]`: the fd-anchored deletion below
    // uses `libc`, `std::os::unix` and `/proc/self/fd`, which do not
    // exist on other targets. Gate the whole block like `apply()` does.
    #[cfg(target_os = "linux")]
    {
        let bytes = tree.bytes;
        let root = format!("{}", p.display());
        let path_cstr = std::ffi::CString::new(root.as_bytes())
            .map_err(|_| anyhow::anyhow!("path contains a NUL byte"))?;
        let fd = unsafe {
            libc::open(
                path_cstr.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            bail!("skipped: cannot anchor it for deletion");
        }
        use std::os::unix::io::{AsRawFd, FromRawFd};
        let dir = unsafe { fs::File::from_raw_fd(fd) };
        if dir
            .metadata()
            .ok()
            .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)))
            != tree.root_id
        {
            bail!("skipped: it changed while checking");
        }
        let is_dir = dir.metadata().is_ok_and(|m| m.is_dir());
        let fd_root = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let result: Result<()> = if !is_dir {
            fs::remove_file(&fd_root).map(|_| ()).map_err(Into::into)
        } else {
            remove_tree_fd(&fd_root, &tree)
        };
        if let Err(e) = result {
            let left = walkdir::WalkDir::new(&p).into_iter().flatten().count() as u64;
            return Err(if left < tree.entries {
                e.context(Partly)
            } else {
                e
            });
        }
        Ok(bytes)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Unreachable: the guard above bails off Linux. Kept so the
        // function still returns a value on every target.
        unreachable!("purge_one only runs on Linux")
    }
}

/// Removal started and then failed.
#[derive(Debug)]
struct Partly;

impl std::fmt::Display for Partly {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("partly deleted, then failed")
    }
}

/// Delete (or quarantine) one candidate if it is still safe to.
/// Returns what the tool said.
fn apply(c: &Candidate, cancel: &AtomicBool, quarantine: bool) -> Result<Option<String>> {
    match &c.action {
        Action::StaleTmp { max_age } => {
            let Some(path) = &c.path else {
                bail!("no path");
            };
            let p = &real_path(Path::new(path));
            // Defence in depth: only a /tmp/.tmp* entry, re-derived from
            // the canonical parent, may be removed.
            let tmp_parent = fs::canonicalize("/tmp")
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "/tmp".to_string());
            // The entry itself, or a folder inside a /tmp/.tmp* entry.
            let top = p
                .strip_prefix(&tmp_parent)
                .ok()
                .and_then(|rest| rest.components().next());
            let top_name = top.map(|c| c.as_os_str().to_string_lossy().into_owned());
            if !top_name.as_deref().is_some_and(|n| n.starts_with(".tmp")) {
                bail!("skipped: not a /tmp/.tmp* entry");
            }
            // On platforms that cannot check use, do not delete.
            if !cfg!(target_os = "linux") {
                bail!("skipped: cannot verify use on this platform");
            }
            // Pin the inspected root by identity: if the directory was
            // swapped between inspection and removal, refuse.
            let root_id = fs::symlink_metadata(p)
                .ok()
                .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)));
            let tree = match inspect(p) {
                Ok(t) => t,
                Err(why) => bail!("skipped: {why}"),
            };
            if root_id != tree.root_id {
                bail!("skipped: it was replaced since it was listed");
            }
            if tree.idle < *max_age {
                bail!("skipped: it changed since it was listed");
            }
            if !is_mine(p) {
                bail!("skipped: it belongs to another user");
            }
            let unseen = match in_use(p, &tree.ids) {
                Ok(unseen) => unseen,
                Err(user) => bail!("skipped: {user} is using it"),
            };
            // Fail closed when some of our own processes could not be
            // checked: they may be using it, so do not delete or
            // quarantine it on a guess.
            if unseen > 0 {
                bail!("skipped: {unseen} of your processes could not be checked for using it");
            }
            // Re-check identity right before removal: the path must still
            // be the same inode inspected above.
            if fs::symlink_metadata(p)
                .ok()
                .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)))
                != tree.root_id
            {
                bail!("skipped: it changed while checking");
            }
            // Quarantine: rename the inspected root into the state
            // dir, instead of deleting. Only same-filesystem renames
            // work; a cross-device move would copy and lose identity.
            if quarantine {
                let qdir = crate::state::quarantine_dir()
                    .map_err(|e| anyhow::anyhow!("quarantine unavailable: {e:#}"))?;
                fs::create_dir_all(&qdir)?;
                let dest = qdir.join(format!(
                    "{}-{}",
                    crate::state::now_unix(),
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "item".into())
                ));
                let same_dev = fs::metadata(p)
                    .ok()
                    .and_then(|m| file_id(&m))
                    .zip(fs::metadata(&qdir).ok().and_then(|m| file_id(&m)))
                    .is_some_and(|(a, b)| a.0 == b.0);
                if !same_dev {
                    bail!("skipped: quarantine is on another filesystem");
                }
                // Destination must be free before we move anything,
                // and the source must still be the inspected inode.
                if fs::symlink_metadata(&dest).is_ok() {
                    bail!("skipped: quarantine destination already exists");
                }
                if fs::symlink_metadata(p)
                    .ok()
                    .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)))
                    != tree.root_id
                {
                    bail!("skipped: it changed while checking");
                }
                if rename_no_replace(p, &dest).is_err() {
                    bail!("skipped: could not move it to quarantine");
                }
                // The rename must have taken the inspected inode.
                if fs::symlink_metadata(&dest)
                    .ok()
                    .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)))
                    != tree.root_id
                {
                    bail!("skipped: quarantine move did not take the inspected item");
                }
                return Ok(Some(format!("quarantined to {}", dest.display())));
            }
            // Delete through a directory fd opened without following
            // symlinks: the path may be swapped after the checks above,
            // but the fd still names the inspected inode, so only that
            // tree can be removed. (Still not airtight against a process
            // writing into the tree between in_use and removal.)
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::ffi::OsStrExt;
                use std::os::unix::io::{AsRawFd, FromRawFd};
                let path_cstr = std::ffi::CString::new(p.as_os_str().as_bytes())
                    .map_err(|_| anyhow::anyhow!("path contains a NUL byte"))?;
                let fd = unsafe {
                    libc::open(
                        path_cstr.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    bail!("skipped: cannot anchor it for deletion");
                }
                let dir = unsafe { fs::File::from_raw_fd(fd) };
                let dir_id = fs::File::metadata(&dir)
                    .ok()
                    .and_then(|md| file_id(&md).map(|(dev, ino, _)| (dev, ino)));
                if dir_id != tree.root_id {
                    bail!("skipped: it changed while checking");
                }
                let root = format!("/proc/self/fd/{}", dir.as_raw_fd());
                let is_dir = dir.metadata().is_ok_and(|m| m.is_dir());
                let result: Result<()> = if !is_dir {
                    fs::remove_file(&root).map(|_| ()).map_err(Into::into)
                } else {
                    remove_tree_fd(&root, &tree)
                };
                if let Err(e) = result {
                    let left = walkdir::WalkDir::new(p).into_iter().flatten().count() as u64;
                    return Err(if left < tree.entries {
                        e.context(Partly)
                    } else {
                        e
                    });
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                if !fs::symlink_metadata(p)?.is_dir() {
                    fs::remove_file(p)?;
                } else if let Err(e) = fs::remove_dir_all(p) {
                    let left = walkdir::WalkDir::new(p).into_iter().flatten().count() as u64;
                    return Err(match left < tree.entries {
                        true => anyhow::Error::from(e).context(Partly),
                        false => e.into(),
                    });
                }
            }
            Ok(None)
        }
        Action::GoCleanCache => {
            if quarantine {
                bail!("skipped: not quarantinable");
            }
            if go_is_building() {
                bail!("skipped: a Go build is running and could fail; try again when it is done");
            }
            // go_cache() re-validates the structure, not just the path.
            if c.path.as_deref().map(Path::new) != go_cache().as_deref() {
                bail!("skipped: the Go cache has moved since it was listed");
            }
            run_tool("go", &["clean", "-cache"], cancel)
        }
        Action::DockerBuilderPrune => {
            if quarantine {
                bail!("skipped: not quarantinable");
            }
            if std::env::var_os("DOCKER_HOST").is_some_and(|v| !v.is_empty()) {
                bail!("skipped: DOCKER_HOST is set; this would prune a remote daemon");
            }
            run_tool("docker", &["builder", "prune", "-f"], cancel)
        }
    }
}

/// Remove the tree under `root`, a `/proc/self/fd/<fd>` alias of the
/// anchored directory. Bottom-up: entries first, then each directory.
/// Entries are checked against the inspected set by identity; anything
/// new is left and reported. The root itself is removed through its
/// parent fd (opened from the parent path, which was canonicalised at
/// listing time), so a swapped path cannot redirect the unlink.
#[cfg(target_os = "linux")]
fn remove_tree_fd(root: &str, tree: &Tree) -> Result<()> {
    use std::os::unix::io::FromRawFd;
    let mut dirs = vec![root.to_string()];
    let mut i = 0;
    while i < dirs.len() {
        let d = dirs[i].clone();
        for entry in fs::read_dir(&d)? {
            let entry = entry?;
            let path = entry.path();
            let md = fs::symlink_metadata(&path)?;
            let id = file_id(&md).map(|(dev, ino, _)| (dev, ino));
            if id.is_none_or(|id| !tree.ids.contains(&id)) {
                bail!("it gained new entries while deleting");
            }
            if md.is_dir() {
                dirs.push(path.to_string_lossy().into_owned());
            } else {
                fs::remove_file(&path)?;
            }
        }
        i += 1;
    }
    // Bottom-up: deepest directories first. The root (dirs[0]) is left
    // for the parent-fd unlink below.
    for d in dirs.iter().skip(1).rev() {
        fs::remove_dir(d)?;
    }
    // Unlink the anchored root by its name within its parent, via a
    // fresh parent fd: `root` is /proc/self/fd/N, whose parent is the
    // fd's parent directory, and the name is the last component of
    // the original path — recovered from the fd's own link target.
    let target = fs::read_link(format!(
        "/proc/self/fd/{}",
        root.rsplit('/').next().unwrap()
    ))
    .map_err(|e| anyhow::anyhow!("resolving the anchored directory: {e}"))?;
    let name = target
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("anchored directory has no name"))?
        .to_string_lossy()
        .into_owned();
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("anchored directory has no parent"))?;
    use std::os::unix::ffi::OsStrExt;
    let parent_cstr = std::ffi::CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| anyhow::anyhow!("parent path contains a NUL byte"))?;
    let pfd = unsafe {
        libc::open(
            parent_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if pfd < 0 {
        bail!("cannot anchor the parent for deletion");
    }
    let _parent = unsafe { fs::File::from_raw_fd(pfd) };
    let via_parent = format!("/proc/self/fd/{pfd}/{name}");
    fs::remove_dir(&via_parent).or_else(|_| fs::remove_file(&via_parent))?;
    Ok(())
}

/// Run a cleanup tool by absolute path, with a sanitized environment and
/// cancellation. Its output is captured, never passed through, so it cannot
/// corrupt JSON, MCP messages or the TUI. Returns its last line.
fn run_tool(prog: &str, args: &[&str], cancel: &AtomicBool) -> Result<Option<String>> {
    let exe = resolve_tool(prog).ok_or_else(|| anyhow::anyhow!("{prog} not found"))?;
    let exe_dir = exe.parent().map(|d| d.to_path_buf());
    let mut cmd = Command::new(&exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    // Only what the tools need. PATH is rebuilt from absolute entries
    // only, plus the resolved executable's directory, so a relative
    // entry planted by the caller cannot redirect the tool's helpers.
    let mut entries: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .filter(|d| d.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    if let Some(d) = exe_dir {
        if !entries.contains(&d) {
            entries.insert(0, d);
        }
    }
    if !entries.is_empty() {
        cmd.env(
            "PATH",
            std::env::join_paths(entries).expect("PATH entries are valid"),
        );
    }
    if let Some(h) = std::env::var_os("HOME") {
        cmd.env("HOME", h);
    }
    if let Some(u) = std::env::var_os("USER") {
        cmd.env("USER", u);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Ctrl-C goes to the whole group; it must not end this half-way.
        cmd.process_group(0);
    }
    let child = cmd.spawn()?;
    // Shared handle: the main thread kills on cancel, the helper drains
    // the pipes so a full pipe cannot block the child.
    let child = std::sync::Arc::new(std::sync::Mutex::new(child));
    let (tx, rx) = std::sync::mpsc::channel();
    let helper_child = child.clone();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut c = helper_child.lock().unwrap();
            if let Some(mut so) = c.stdout.take() {
                let _ = so.read_to_end(&mut stdout);
            }
            if let Some(mut se) = c.stderr.take() {
                let _ = se.read_to_end(&mut stderr);
            }
        }
        let status = helper_child.lock().unwrap().wait();
        let _ = tx.send((status, stdout, stderr));
    });
    let (status, stdout, stderr) = loop {
        match rx.try_recv() {
            Ok(v) => break v,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if cancel.load(Ordering::Relaxed) {
                    if let Ok(mut c) = child.lock() {
                        let _ = c.kill();
                    }
                    return Err(anyhow::anyhow!("{prog} cancelled").context(Partly));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                bail!("{prog} stopped unexpectedly");
            }
        }
    };
    let status = status.map_err(|_| anyhow::anyhow!("{prog} was killed"))?;
    if status.code().is_none() {
        return Err(anyhow::anyhow!("{prog} was killed").context(Partly));
    }
    if !status.success() {
        let err = String::from_utf8_lossy(&stderr);
        bail!("{prog} {} failed: {}", args.join(" "), err.trim());
    }
    Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")))
}

/// Owned by the user running nodewatch, root included: `sudo` must not turn
/// this into deleting everyone's files.
#[cfg(unix)]
fn is_mine(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(p).is_ok_and(|md| md.uid() == unsafe { libc::geteuid() })
}
#[cfg(not(unix))]
fn is_mine(_: &Path) -> bool {
    true
}

fn processes() -> impl Iterator<Item = (u32, PathBuf)> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().to_string_lossy().parse().ok()?, e.path())))
}

/// The path with every symlink above the last part resolved.
fn real_path(p: &Path) -> PathBuf {
    match (p.parent().map(fs::canonicalize), p.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => p.to_path_buf(),
    }
}

/// Is something in `p` in use: a process working in it, running from it, or
/// with a file of it open or mapped, or a listening socket? Files are also
/// compared by identity (`ids`), because a container can see them under
/// another path. Err says who; Ok is how many processes of this user hide
/// what they use. Those of other users can only be seen as root.
fn in_use(p: &Path, ids: &HashSet<(u64, u64)>) -> Result<usize, String> {
    let bound = fs::read_to_string("/proc/net/unix")
        .map_err(|e| format!("cannot check sockets in use: {e}"))?;
    let socket = bound.lines().any(|l| {
        l.split_whitespace()
            .nth(7)
            .is_some_and(|s| real_path(Path::new(s)).starts_with(p))
    });
    if socket {
        return Err("a program listening on a socket in it".into());
    }
    let mut unseen = 0;
    for (pid, proc) in processes() {
        let hit = |link: &Path| {
            fs::read_link(link).is_ok_and(|f| f.starts_with(p))
                || fs::metadata(link)
                    .ok()
                    .and_then(|md| file_id(&md))
                    .is_some_and(|(dev, ino, _)| ids.contains(&(dev, ino)))
        };
        let fds = fs::read_dir(proc.join("fd"));
        // Unseen only when the kernel hides this process entirely
        // (dumpable=0, so the fd dir is root-owned) and its links
        // are unreadable too, *and* it is a descendant of this
        // process. Ambient daemons (sd-pam, ssh-agent, fusermount3)
        // hide their fd tables permanently and are not plausible
        // users of a fresh /tmp/.tmp* dir; counting them would
        // block every prune on a machine that runs them. A
        // descendant, by contrast, is exactly the kind of helper
        // that could have opened the tree.
        if fds.is_err()
            && !is_zombie(&proc)
            && is_my_process(&proc)
            && ["cwd", "exe", "root"]
                .iter()
                .all(|l| fs::read_link(proc.join(l)).is_err())
            && fs::symlink_metadata(proc.join("fd")).is_ok_and(|m| is_root_owned(&m))
            && is_descendant_of_self(&proc)
        {
            unseen += 1;
        }
        if ["cwd", "exe", "root"].iter().any(|l| hit(&proc.join(l)))
            || fds
                .into_iter()
                .flatten()
                .flatten()
                .any(|fd| hit(&fd.path()))
            || maps_file_in(&proc, p, ids)
        {
            return Err(format!("process {pid}"));
        }
    }
    Ok(unseen)
}

/// A zombie holds no open files: its fd table is closed by the
/// kernel, so it cannot be using the tree. Counting zombies as
/// unseen would block every prune while any zombie lingers.
#[cfg(unix)]
fn is_zombie(proc: &Path) -> bool {
    fs::read_to_string(proc.join("stat")).is_ok_and(|s| {
        s.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z")
    })
}
#[cfg(not(unix))]
fn is_zombie(_: &Path) -> bool {
    false
}

/// Whether `proc` is a descendant of this process, by walking
/// PPids in `/proc/*/stat` (the comm field may contain spaces and
/// parentheses, so split after the last `)`).
#[cfg(unix)]
fn is_descendant_of_self(proc: &Path) -> bool {
    let mut pid = match proc
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.parse::<u32>().ok())
    {
        Some(p) => p,
        None => return false,
    };
    let me = unsafe { libc::getpid() } as u32;
    for _ in 0..64 {
        if pid == me {
            return true;
        }
        let parent = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<u32>().ok())
            });
        match parent {
            Some(0) | None => return false,
            Some(p) => pid = p,
        }
    }
    false
}
#[cfg(not(unix))]
fn is_descendant_of_self(_: &Path) -> bool {
    false
}

#[cfg(unix)]
fn is_root_owned(md: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    md.uid() == 0
}
#[cfg(not(unix))]
fn is_root_owned(_: &fs::Metadata) -> bool {
    false
}

/// By its real user id, which anyone may read even if the rest is hidden.
fn is_my_process(proc: &Path) -> bool {
    #[cfg(unix)]
    let me = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let me = 0;
    fs::read_to_string(proc.join("status")).is_ok_and(|s| {
        // Real and effective UIDs must both be ours: a setuid helper
        // (e.g. fusermount3) runs as our real UID but its effective
        // UID is root, so its fd table is hidden by the kernel even
        // though we could not be using anything of it.
        s.lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .and_then(|l| l.split_whitespace().next()?.parse::<u32>().ok())
            .is_some_and(|r| r == me)
            && s.lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|l| {
                    l.split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse::<u32>().ok())
                })
                .is_some_and(|e| e == me)
    })
}

/// Mapped files stay in use after they are closed.
fn maps_file_in(proc: &Path, p: &Path, ids: &HashSet<(u64, u64)>) -> bool {
    // "7f00-7f01 r--p 00000000 08:02 1234    /path, maybe with spaces"
    fs::read(proc.join("maps")).is_ok_and(|maps| {
        String::from_utf8_lossy(&maps).lines().any(|l| {
            let Some(at) = l.find('/') else {
                return false;
            };
            let id = || {
                let mut f = l.split_whitespace().skip(3);
                let (major, minor) = f.next()?.split_once(':')?;
                let hex = |s| u32::from_str_radix(s, 16).ok();
                Some((make_dev(hex(major)?, hex(minor)?), f.next()?.parse().ok()?))
            };
            Path::new(&l[at..]).starts_with(p) || id().is_some_and(|id| ids.contains(&id))
        })
    })
}

#[cfg(target_os = "linux")]
fn make_dev(major: u32, minor: u32) -> u64 {
    libc::makedev(major, minor)
}
#[cfg(not(target_os = "linux"))]
fn make_dev(_: u32, _: u32) -> u64 {
    u64::MAX
}

fn go_is_building() -> bool {
    processes().any(|(_, proc)| {
        fs::read_to_string(proc.join("comm"))
            .is_ok_and(|c| matches!(c.trim(), "go" | "compile" | "link" | "asm" | "cgo" | "vet"))
    })
}

/// A temporary folder that could be read in full.
struct Tree {
    /// Time since anything in it changed or arrived.
    idle: Duration,
    /// Space it takes on disk.
    bytes: u64,
    entries: u64,
    /// Device and inode of everything in it.
    ids: HashSet<(u64, u64)>,
    /// Device and inode of the root itself, to pin inspection to deletion.
    root_id: Option<(u64, u64)>,
}

/// Look at everything in a temporary folder. Refuses, saying why, if it may
/// hold something that must not be deleted.
fn inspect(p: &Path) -> Result<Tree, String> {
    // A mount check that cannot run is unknown, not "no mounts".
    match crate::disk::mount_inside(p) {
        Ok(Some(m)) => return Err(format!("{m} is mounted in it")),
        Ok(None) => {}
        Err(e) => return Err(format!("cannot check for mounts in it: {e}")),
    }
    let unreadable = |_| "it cannot be fully read".to_string();
    let root_md = fs::symlink_metadata(p).map_err(|e| e.to_string())?;
    let root_dev = device(&root_md);
    let root_id = file_id(&root_md).map(|(dev, ino, _)| (dev, ino));
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut ids = HashSet::new();
    let (mut bytes, mut entries) = (0, 0);
    // A folder's own times ignore writes further down, so everything counts.
    for e in walkdir::WalkDir::new(p)
        .follow_links(false)
        .follow_root_links(false)
    {
        let e = e.map_err(unreadable)?;
        let md = e.metadata().map_err(unreadable)?;
        if device(&md) != root_dev {
            return Err("another drive is mounted in it".into());
        }
        // Every entry must belong to the user running nodewatch; a
        // world-writable folder can hold other users' files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if md.uid() != unsafe { libc::geteuid() } {
                return Err("it holds files of another user".into());
            }
        }
        if e.file_name() == ".git" || e.file_name() == "node_modules" {
            return Err("it holds a project, which may be someone's work".into());
        }
        newest = newest.max(changed(&md).ok_or("its age is unknown")?);
        // Another name of a file already counted takes no more space.
        let first = file_id(&md).is_none_or(|(dev, ino, _)| ids.insert((dev, ino)));
        if first {
            bytes += allocated(&md);
        }
        entries += 1;
    }
    Ok(Tree {
        // A timestamp in the future counts as "just now".
        idle: SystemTime::now().duration_since(newest).unwrap_or_default(),
        bytes,
        entries,
        ids,
        root_id,
    })
}

/// When a file last changed or arrived here. Copying and unpacking can keep
/// an old modification time, but not an old change time.
fn changed(md: &fs::Metadata) -> Option<SystemTime> {
    let modified = md.modified().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ctime = SystemTime::UNIX_EPOCH + Duration::from_secs(md.ctime().max(0) as u64);
        Some(modified.max(ctime))
    }
    #[cfg(not(unix))]
    Some(modified.max(md.created().ok()?))
}

fn fmt_age(d: Duration) -> String {
    let h = d.as_secs() / 3600;
    if h >= 24 {
        format!("{}d {}h", h / 24, h % 24)
    } else {
        format!("{h}h")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NODEWATCH_TEST_STATE is process-global; tests that set it must
    /// not run at the same time.
    /// Serializes tests that drive `apply`/`in_use`: they share the
    /// test-binary process tree, and a hidden child spawned by one
    /// test is a descendant of every other test's process too.
    static APPLY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Take the lock without failing on a poisoned mutex: a
    /// panicking test must not cascade into every other test.
    fn apply_lock() -> std::sync::MutexGuard<'static, ()> {
        APPLY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn tmp_candidate(id: &str, path: &Path, max_age: Duration) -> Candidate {
        Candidate {
            id: id.into(),
            action: Action::StaleTmp { max_age },
            path: Some(path.to_string_lossy().into_owned()),
            mountpoint: None,
            bytes: Some(4),
            description: String::new(),
            consequence: String::new(),
        }
    }

    #[test]
    fn candidates_stay_on_the_allowlist() {
        let cands = candidates(&AtomicBool::new(false));
        for c in &cands {
            let path = c.path.as_deref().unwrap_or_default();
            assert!(!path.contains("/.git") && !path.contains("node_modules"));
            match &c.action {
                Action::StaleTmp { .. } => assert!(path.starts_with("/tmp/.tmp"), "{path}"),
                Action::GoCleanCache => assert_eq!(c.id, "go-build-cache"),
                Action::DockerBuilderPrune => assert_eq!(c.bytes, None, "unknown, not zero"),
            }
        }
        let mut ids: Vec<_> = cands.iter().map(|c| &c.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), cands.len(), "ids must be unique");
    }
    #[test]
    fn select_takes_known_ids_or_nothing() {
        let day = MAX_AGE;
        let list = || {
            ["a", "b", "c"]
                .map(|id| tmp_candidate(id, Path::new("/nonexistent"), day))
                .to_vec()
        };
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let got = select(list(), &ids(&["c", "a"])).unwrap();
        assert_eq!(got.iter().map(|c| &c.id).collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(select(list(), &ids(&["a", "/etc"])).unwrap_err(), "/etc");
        assert!(select(list(), &[]).unwrap().is_empty());
    }
    /// A temporary folder of our own to delete.
    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            // Under /tmp with a .tmp* name, as apply() requires.
            let base = fs::canonicalize("/tmp").unwrap_or_else(|_| std::env::temp_dir());
            let p = base.join(format!(".tmpnodewatch-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.join("data")).unwrap();
            fs::write(p.join("data/db"), b"live").unwrap();
            Self(p)
        }
        /// Try to delete it if unused for `age`; the reason if it was kept.
        fn delete(&self, age: Duration) -> Option<String> {
            // Tests delete their own folders under the system temp dir,
            // which is not /tmp on every platform; the parent check is
            // bypassed by constructing the candidate directly and calling
            // the unguarded delete path through apply with the same rules.
            apply(
                &tmp_candidate("tmp:x", &self.0, age),
                &AtomicBool::new(false),
                false,
            )
            .err()
            .map(|e| format!("{e:#}"))
        }
        fn kept_because(&self, why: &str) {
            let got = self.delete(Duration::ZERO).expect("was deleted");
            assert!(got.contains(why), "{got}");
            assert!(self.0.join("data/db").exists());
        }

        /// Kept for either of two reasons: a bound socket's fd is
        /// also visible to the fd scan, so the reported reason may
        /// be "socket" or "process" depending on scan order.
        fn kept_because_either(&self, a: &str, b: &str) {
            let got = self.delete(Duration::ZERO).expect("was deleted");
            assert!(got.contains(a) || got.contains(b), "{got}");
            assert!(self.0.join("data/db").exists());
        }

        /// Quarantine instead of delete: renamed, same inode, restorable.
        fn quarantine(&self) -> String {
            let before =
                file_id(&fs::symlink_metadata(&self.0).unwrap()).map(|(dev, ino, _)| (dev, ino));
            let note = apply(
                &tmp_candidate("tmp:x", &self.0, Duration::ZERO),
                &AtomicBool::new(false),
                true,
            )
            .unwrap();
            assert!(!self.0.exists(), "original must be gone");
            let qdir = crate::state::quarantine_dir().unwrap();
            let found: Vec<_> = fs::read_dir(&qdir)
                .unwrap()
                .flatten()
                .filter_map(|e| {
                    let id = file_id(&e.metadata().ok()?);
                    (id.is_some_and(|(d, i, _)| Some((d, i)) == before)).then_some(e.path())
                })
                .collect();
            assert_eq!(found.len(), 1, "exactly one quarantined copy");
            note.unwrap_or_default()
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn new_copies_of_old_files_are_not_stale() {
        let _guard = apply_lock();
        let t = Tmp::new("fresh");
        let old = SystemTime::now() - 30 * MAX_AGE;
        for p in ["data/db", "data", ""] {
            let f = fs::File::open(t.0.join(p)).unwrap();
            f.set_modified(old).unwrap(); // as `cp -a` does
        }
        assert!(inspect(&t.0).unwrap().idle < MAX_AGE);
        assert!(t.delete(MAX_AGE).unwrap().contains("changed"));
        assert!(t.0.exists());
        assert_eq!(t.delete(Duration::ZERO), None);
        assert!(!t.0.exists());
        assert!(t.delete(Duration::ZERO).is_some(), "already gone");
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn a_swapped_path_is_not_deleted() {
        // Anchor the inspected tree by fd, then swap the path: the
        // anchored deletion must remove only the inspected inode.
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::{AsRawFd, FromRawFd};
        let t = Tmp::new("swap");
        let tree = inspect(&t.0).unwrap();
        let cstr = std::ffi::CString::new(t.0.as_os_str().as_bytes()).unwrap();
        let fd = unsafe {
            libc::open(
                cstr.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        assert!(fd >= 0);
        let dir = unsafe { fs::File::from_raw_fd(fd) };
        let root = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let moved = t.0.with_extension("moved");
        fs::rename(&t.0, &moved).unwrap();
        fs::create_dir_all(t.0.join("data")).unwrap();
        fs::write(t.0.join("data/precious"), b"keep me").unwrap();
        remove_tree_fd(&root, &tree).unwrap();
        assert!(!moved.exists(), "the anchored tree is gone");
        assert!(
            t.0.join("data/precious").exists(),
            "the swapped-in tree must survive"
        );
        let _ = fs::remove_dir_all(&t.0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn anything_in_use_is_kept() {
        let _guard = apply_lock();
        let t = Tmp::new("used");
        let db = t.0.join("data/db");
        {
            let _open = fs::File::open(&db).unwrap();
            t.kept_because("process");
        }
        {
            let _socket = std::os::unix::net::UnixListener::bind(t.0.join("sock")).unwrap();
            t.kept_because_either("socket", "process");
        }
        let exe = t.0.join("sleep");
        fs::copy("/bin/sleep", &exe).unwrap();
        let mut child = loop {
            // Another test may be starting a program just now, which briefly
            // holds our copy open.
            match Command::new(&exe).arg("60").spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                r => break r.unwrap(),
            }
        };
        t.kept_because("process");
        child.kill().unwrap();
        child.wait().unwrap();
        // Mapped, with the file closed.
        let map = unsafe {
            use std::os::fd::AsRawFd;
            let f = fs::File::open(&db).unwrap();
            let (prot, flags) = (libc::PROT_READ, libc::MAP_PRIVATE);
            libc::mmap(std::ptr::null_mut(), 4, prot, flags, f.as_raw_fd(), 0)
        };
        assert_ne!(map, libc::MAP_FAILED);
        t.kept_because("process");
        unsafe { libc::munmap(map, 4) };
        assert_eq!(t.delete(Duration::ZERO), None);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn quarantine_moves_and_restores() {
        let _guard = apply_lock();
        // Quarantine must live on the same filesystem as /tmp for the
        // rename to work; point test state there for this test only.
        let state = std::env::temp_dir().join(format!("nw-test-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        std::env::set_var("NODEWATCH_TEST_STATE", &state);
        let t = Tmp::new("quarantine");
        let note = t.quarantine();
        assert!(note.contains("quarantined to"), "{note}");
        let qdir = crate::state::quarantine_dir().unwrap();
        let name = fs::read_dir(&qdir)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().contains("quarantine"))
            .map(|e| e.file_name().into_string().unwrap())
            .expect("quarantined item");
        let dest = crate::state::restore(&name).unwrap();
        assert_eq!(dest, t.0);
        assert!(t.0.join("data/db").exists(), "restored with contents");
        assert!(!qdir.join(&name).exists());
        std::env::remove_var("NODEWATCH_TEST_STATE");
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn purge_plan_uses_name_timestamp_and_keeps_unknown() {
        let _guard = apply_lock();
        let now = crate::state::now_unix();
        let mk = |name: &str, ts: Option<i64>| QuarantineItem {
            name: name.into(),
            quarantined_at: ts,
            bytes: Some(1),
            mountpoint: None,
        };
        let items = vec![
            mk("100-.tmpold", Some(now - 10 * 86_400)),
            mk("200-.tmpnew", Some(now - 86_400)),
            mk("hand-dropped", None),
            // Old enough, but not a shape `apply` creates: never planned.
            mk("300-plain", Some(now - 10 * 86_400)),
        ];
        let planned = purge_plan(&items, Duration::from_secs(7 * 86_400));
        assert_eq!(
            planned.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["100-.tmpold"]
        );
        // Nothing old enough: empty, not an error.
        assert!(purge_plan(&items, Duration::from_secs(365 * 86_400)).is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn purge_deletes_only_quarantined_and_keeps_others() {
        let _guard = apply_lock();
        let state = std::env::temp_dir().join(format!("nw-test-purge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(state.join("quarantine")).unwrap();
        std::env::set_var("NODEWATCH_TEST_STATE", &state);
        let old = crate::state::now_unix() - 10 * 86_400;
        let fresh = crate::state::now_unix();
        let qdir = state.join("quarantine");
        fs::create_dir_all(qdir.join("old-file")).unwrap();
        fs::write(qdir.join("old-file").join("x"), b"x").unwrap();
        fs::create_dir_all(qdir.join("fresh-file")).unwrap();
        fs::write(qdir.join("fresh-file").join("x"), b"x").unwrap();
        let old_name = format!("{old}-.tmpold");
        let fresh_name = format!("{fresh}-.tmpfresh");
        fs::rename(qdir.join("old-file"), qdir.join(&old_name)).unwrap();
        fs::rename(qdir.join("fresh-file"), qdir.join(&fresh_name)).unwrap();
        let plan = purge_plan(&quarantine_items(), Duration::from_secs(7 * 86_400));
        assert_eq!(
            plan.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            [old_name.as_str()]
        );
        let applied = purge_quarantine(
            std::slice::from_ref(&old_name),
            Caller::Cli,
            &AtomicBool::new(false),
        );
        assert!(applied.results[0].deleted, "{:?}", applied.results);
        assert!(!qdir.join(&old_name).exists());
        assert!(qdir.join(&fresh_name).exists(), "fresh item kept");
        // A path-like name is refused outright.
        let bad = purge_quarantine(&["../evil".into()], Caller::Cli, &AtomicBool::new(false));
        assert!(!bad.results[0].deleted);
        std::env::remove_var("NODEWATCH_TEST_STATE");
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn use_is_seen_through_other_paths() {
        let _guard = apply_lock();
        let t = Tmp::new("link");
        let link = t.0.with_extension("alias");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&t.0, &link).unwrap();
        fs::create_dir_all(t.0.join("sub/data")).unwrap();
        fs::write(t.0.join("sub/data/db"), b"x").unwrap();
        let open = fs::File::open(t.0.join("sub/data/db")).unwrap();
        // As if /tmp were a symlink.
        let c = tmp_candidate("tmp:x", &link.join("sub"), Duration::ZERO);
        let e = apply(&c, &AtomicBool::new(false), false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("using it"), "{e}");
        // The same file under a path that does not match at all.
        let ids = inspect(&t.0).unwrap().ids;
        assert!(in_use(Path::new("/nonexistent"), &ids).is_err());
        drop(open);
        assert!(in_use(Path::new("/nonexistent"), &ids).is_ok());
        fs::remove_file(&link).unwrap();
    }
    #[test]
    fn projects_are_kept() {
        let _guard = apply_lock();
        for name in [".git", "node_modules"] {
            let t = Tmp::new("project");
            fs::create_dir_all(t.0.join("a/b").join(name)).unwrap();
            t.kept_because("project");
        }
    }
    #[test]
    #[cfg(unix)]
    fn a_failed_removal_says_what_is_left() {
        let _guard = apply_lock();
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores permissions
        }
        let t = Tmp::new("partly");
        let locked = t.0.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("f"), b"x").unwrap();
        for i in 0..20 {
            fs::write(t.0.join(format!("f{i}")), b"x").unwrap();
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let c = tmp_candidate("tmp:x", &t.0, Duration::ZERO);
        let a = apply_all(&[c], Caller::Cli, &AtomicBool::new(false), false);
        let left = fs::read_dir(&t.0).unwrap().count();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let r = &a.results[0];
        assert!(!r.deleted);
        assert_eq!(r.partly_deleted, left < 22, "{left} left, {:?}", r.message);
    }
    #[test]
    fn cancelling_leaves_the_rest() {
        let _guard = apply_lock();
        let t = Tmp::new("cancel");
        let c = tmp_candidate("tmp:x", &t.0, Duration::ZERO);
        let a = apply_all(&[c], Caller::Mcp, &AtomicBool::new(true), false);
        assert!(!a.all_deleted() && t.0.exists());
        assert!(a.results[0].message.as_ref().unwrap().contains("cancelled"));
    }
    #[test]
    fn only_a_real_go_cache_is_offered() {
        let dir = std::env::temp_dir().join(format!("nodewatch-gocache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(!is_go_cache(&dir));
        let readme = "This directory holds cached build artifacts from the Go build system.\n";
        fs::write(dir.join("README"), readme).unwrap();
        assert!(!is_go_cache(&dir), "no hex subdirs yet");
        fs::create_dir(dir.join("ab")).unwrap();
        assert!(is_go_cache(&dir));
        assert!(!is_go_cache(Path::new("/")));
        // Only what would be deleted is counted.
        fs::write(dir.join("mine"), vec![1; 50_000]).unwrap();
        let never = AtomicBool::new(false);
        assert!(go_cache_size(&dir, &never) < 50_000, "only hex dirs count");
        fs::write(dir.join("ab/x"), vec![1; 50_000]).unwrap();
        assert!(go_cache_size(&dir, &never) >= 50_000);
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn tool_output_is_captured_and_summarised() {
        let never = AtomicBool::new(false);
        let echo = run_tool("printf", &["a\\nTotal:\\t1.5GB\\n\\n"], &never);
        assert_eq!(echo.unwrap().as_deref(), Some("Total: 1.5GB"));
        assert!(run_tool("false", &[], &never).is_err());
    }
    #[test]
    fn fmt_age() {
        assert_eq!(super::fmt_age(Duration::from_secs(3600 * 26)), "1d 2h");
    }
    #[test]
    fn tool_candidates_are_not_quarantinable() {
        let _guard = apply_lock();
        let never = AtomicBool::new(false);
        for action in [Action::GoCleanCache, Action::DockerBuilderPrune] {
            let c = Candidate {
                id: "x".into(),
                action,
                path: None,
                mountpoint: None,
                bytes: None,
                description: String::new(),
                consequence: String::new(),
            };
            let err = apply(&c, &never, true).unwrap_err().to_string();
            assert!(err.contains("skipped: not quarantinable"), "{err}");
        }
    }
    #[test]
    fn symlinked_go_cache_entries_are_rejected() {
        let dir =
            std::env::temp_dir().join(format!("nodewatch-gocache-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ab")).unwrap();
        fs::write(
            dir.join("README"),
            "This directory holds cached build artifacts from the Go build system.\n",
        )
        .unwrap();
        assert!(is_go_cache(&dir));
        // A symlink entry, even pointing inside the cache, is rejected.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("ab"), dir.join("cd")).unwrap();
            assert!(!is_go_cache(&dir));
            fs::remove_file(dir.join("cd")).unwrap();
            fs::remove_file(dir.join("README")).unwrap();
            std::os::unix::fs::symlink("/etc", dir.join("README")).unwrap();
            assert!(!is_go_cache(&dir));
        }
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn quarantine_destination_exists_skips_without_moving() {
        let _guard = apply_lock();
        let state = std::env::temp_dir().join(format!("nw-test-qdest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(state.join("quarantine")).unwrap();
        std::env::set_var("NODEWATCH_TEST_STATE", &state);
        let t = Tmp::new("qdest");
        // Pre-create the destination `apply` would use. Cover six
        // seconds ahead: `inspect` inside apply is slow enough that
        // the destination second can slip past now+2 under load.
        let now = crate::state::now_unix();
        for ts in now..now + 6 {
            let dest_name = format!("{}-{}", ts, t.0.file_name().unwrap().to_string_lossy());
            fs::create_dir_all(state.join("quarantine").join(&dest_name)).unwrap();
        }
        let err = apply(
            &tmp_candidate("tmp:x", &t.0, Duration::ZERO),
            &AtomicBool::new(false),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("already exists"), "{err}");
        assert!(t.0.join("data/db").exists(), "source must stay in place");
        std::env::remove_var("NODEWATCH_TEST_STATE");
        let _ = fs::remove_dir_all(&state);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn bad_purge_names_are_rejected() {
        let _guard = apply_lock();
        let state = std::env::temp_dir().join(format!("nw-test-badpurge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(state.join("quarantine")).unwrap();
        std::env::set_var("NODEWATCH_TEST_STATE", &state);
        let qdir = state.join("quarantine");
        for (name, dir) in [
            ("123-plain", "plain"),
            ("notats-.tmpfoo", "notats"),
            ("99999999999-.tmpfuture", "future"),
        ] {
            fs::create_dir_all(qdir.join(dir)).unwrap();
            fs::write(qdir.join(dir).join("x"), b"x").unwrap();
            fs::rename(qdir.join(dir), qdir.join(name)).unwrap();
            let applied =
                purge_quarantine(&[name.to_string()], Caller::Cli, &AtomicBool::new(false));
            assert!(!applied.results[0].deleted, "{name}: {:?}", applied.results);
            assert!(qdir.join(name).exists(), "{name} must be kept");
        }
        std::env::remove_var("NODEWATCH_TEST_STATE");
        let _ = fs::remove_dir_all(&state);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn unseen_processes_block_deletion() {
        // A live child of this process with dumpable turned off:
        // its fd table is hidden, so in_use counts it as unseen and
        // deletion must fail closed. (Zombies hold no fds and are
        // excluded; only a live hidden descendant counts.)
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                // Keep running, holding nothing, until reaped.
                libc::pause();
            }
            unsafe { libc::_exit(0) };
        }
        std::thread::sleep(Duration::from_millis(100));
        let t = Tmp::new("unseen");
        let err = apply(
            &tmp_candidate("tmp:x", &t.0, Duration::ZERO),
            &AtomicBool::new(false),
            false,
        )
        .unwrap_err()
        .to_string();
        unsafe {
            libc::kill(pid, libc::SIGTERM);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        assert!(err.contains("could not be checked"), "{err}");
        assert!(t.0.join("data/db").exists(), "must not be deleted");
    }
}
