//! Safe cleanup. Allowlist-only: regenerable caches and stale temp dirs.
//! NEVER deletes source, .git, node_modules, or anything not on the list.

use anyhow::{bail, Result};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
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

#[derive(Debug, Clone)]
pub struct Candidate {
    pub action: Action,
    pub path: String,
    pub bytes: u64,
    pub desc: String,
}

impl Candidate {
    pub fn label(&self) -> String {
        match &self.action {
            Action::StaleTmp { .. } => format!("stale-tmp {}", self.path),
            Action::GoCleanCache => "go-clean-cache".to_string(),
            Action::DockerBuilderPrune => "docker-builder-prune".to_string(),
        }
    }
}

/// Scan for safe-to-clean candidates. Dry-run by design: returns the list,
/// caller decides whether to apply.
pub fn candidates() -> Vec<Candidate> {
    let mut out = Vec::new();
    // 1. Stale /tmp/.tmp* (agent leftovers; untouched for 24h).
    let max_age = Duration::from_secs(24 * 3600);
    if let Ok(entries) = fs::read_dir("/tmp") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(".tmp") {
                continue;
            }
            let path = e.path();
            let Some((idle, bytes)) = tree_state(&path) else {
                continue;
            };
            if idle >= max_age {
                out.push(Candidate {
                    action: Action::StaleTmp { max_age },
                    path: path.to_string_lossy().into_owned(),
                    bytes,
                    desc: format!("stale /tmp dir (untouched for {})", fmt_age(idle)),
                });
            }
        }
    }
    // 2. Go build cache (regenerable; report size via `go env GOCACHE`).
    if which("go") {
        if let Ok(out_) = Command::new("go").arg("env").arg("GOCACHE").output() {
            let dir = String::from_utf8_lossy(&out_.stdout).trim().to_string();
            if !dir.is_empty() && Path::new(&dir).is_dir() {
                out.push(Candidate {
                    action: Action::GoCleanCache,
                    path: dir.clone(),
                    bytes: dir_size(Path::new(&dir)),
                    desc: "Go build cache (go clean -cache)".to_string(),
                });
            }
        }
    }
    // 3. Docker build cache.
    if which("docker") {
        out.push(Candidate {
            action: Action::DockerBuilderPrune,
            path: "docker builder cache".into(),
            bytes: 0,
            desc: "Docker build cache (docker builder prune -f)".to_string(),
        });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.bytes));
    out
}

/// What a deletion freed, plus any summary the tool printed.
#[derive(Debug)]
pub struct Applied {
    pub bytes: u64,
    pub note: Option<String>,
}

/// Where the output of `go` and `docker` goes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToolOutput {
    /// Straight to the terminal (CLI).
    Inherit,
    /// Captured, so it cannot draw over the TUI.
    Capture,
}

pub fn apply(c: &Candidate, output: ToolOutput) -> Result<Applied> {
    let note = match &c.action {
        Action::StaleTmp { max_age } => {
            let p = Path::new(&c.path);
            // It may have come back into use since it was listed.
            match tree_state(p) {
                Some((idle, _)) if idle >= *max_age => {}
                Some(_) => bail!("changed since it was listed, skipped"),
                None => bail!("cannot be fully read, skipped"),
            }
            if fs::symlink_metadata(p)?.is_dir() {
                fs::remove_dir_all(p)?;
            } else {
                fs::remove_file(p)?;
            }
            None
        }
        Action::GoCleanCache => run_tool("go", &["clean", "-cache"], output)?,
        Action::DockerBuilderPrune => run_tool("docker", &["builder", "prune", "-f"], output)?,
    };
    Ok(Applied {
        bytes: c.bytes,
        note,
    })
}

/// Run a cleanup tool. When captured, returns the last line it printed.
fn run_tool(prog: &str, args: &[&str], output: ToolOutput) -> Result<Option<String>> {
    let mut cmd = Command::new(prog);
    cmd.args(args);
    if output == ToolOutput::Inherit {
        if !cmd.status()?.success() {
            bail!("{prog} {} failed", args.join(" "));
        }
        return Ok(None);
    }
    let out = cmd.stdin(Stdio::null()).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{prog} {} failed: {}", args.join(" "), err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")))
}

fn which(prog: &str) -> bool {
    Command::new("which")
        .arg(prog)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Time since anything in the tree was modified, and its size. A directory's
/// own mtime ignores writes further down, so every entry counts. None if any
/// of it is unreadable: then we cannot tell whether it is in use.
fn tree_state(p: &Path) -> Option<(Duration, u64)> {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut bytes = 0;
    for e in walkdir::WalkDir::new(p)
        .follow_links(false)
        .follow_root_links(false)
    {
        let md = e.ok()?.metadata().ok()?;
        newest = newest.max(md.modified().ok()?);
        if md.is_file() {
            bytes += md.len();
        }
    }
    // A timestamp in the future counts as "just now".
    let idle = SystemTime::now().duration_since(newest).unwrap_or_default();
    Some((idle, bytes))
}

pub fn dir_size(p: &Path) -> u64 {
    let mut total: u64 = 0;
    for e in walkdir::WalkDir::new(p)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if e.file_type().is_file() {
            if let Ok(md) = e.metadata() {
                total += md.len();
            }
        }
    }
    total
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
    #[test]
    fn candidates_never_include_git() {
        for c in candidates() {
            assert!(
                !c.path.contains("/.git"),
                "candidate touches .git: {}",
                c.path
            );
            assert!(
                !c.path.contains("node_modules"),
                "candidate touches node_modules: {}",
                c.path
            );
        }
    }
    #[test]
    fn nested_writes_keep_a_tmp_dir_alive() {
        let day = Duration::from_secs(24 * 3600);
        let old = SystemTime::now() - 3 * day;
        let root = std::env::temp_dir().join(format!("nodewatch-stale-{}", std::process::id()));
        let sub = root.join("data");
        let file = sub.join("db");
        fs::create_dir_all(&sub).unwrap();
        fs::write(&file, b"live").unwrap();
        let age = |p: &Path| fs::File::open(p).unwrap().set_modified(old).unwrap();
        age(&sub);
        age(&root);
        let cand = Candidate {
            action: Action::StaleTmp { max_age: day },
            path: root.to_string_lossy().into_owned(),
            bytes: 4,
            desc: String::new(),
        };
        // Both directories look 3 days old, but the file was just written.
        let (idle, bytes) = tree_state(&root).unwrap();
        assert!(idle < day);
        assert_eq!(bytes, 4);
        assert!(apply(&cand, ToolOutput::Capture).is_err());
        assert!(file.exists(), "deleted a directory in use");
        // Once the file is old too, it goes.
        age(&file);
        apply(&cand, ToolOutput::Capture).unwrap();
        assert!(!root.exists());
    }
    #[test]
    fn captured_tool_output_is_summarised() {
        let echo = run_tool("printf", &["a\\nTotal:\\t1.5GB\\n\\n"], ToolOutput::Capture);
        assert_eq!(echo.unwrap().as_deref(), Some("Total: 1.5GB"));
        assert!(run_tool("false", &[], ToolOutput::Capture).is_err());
    }
    #[test]
    fn fmt_age() {
        assert_eq!(super::fmt_age(Duration::from_secs(3600 * 26)), "1d 2h");
    }
}
