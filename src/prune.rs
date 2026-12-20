//! Safe cleanup. Allowlist-only: regenerable caches and stale temp dirs.
//! NEVER deletes source, .git, node_modules, or anything not on the list.

use anyhow::{bail, Result};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Remove stale /tmp/.tmp* dirs older than max_age.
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
    // 1. Stale /tmp/.tmp* (agent leftovers; >24h old).
    let max_age = Duration::from_secs(24 * 3600);
    if let Ok(entries) = fs::read_dir("/tmp") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(".tmp") {
                continue;
            }
            let path = e.path();
            let Ok(md) = fs::metadata(&path) else {
                continue;
            };
            let Ok(age) =
                SystemTime::now().duration_since(md.modified().unwrap_or(SystemTime::UNIX_EPOCH))
            else {
                continue;
            };
            if age > max_age {
                let bytes = dir_size(&path);
                out.push(Candidate {
                    action: Action::StaleTmp { max_age },
                    path: path.to_string_lossy().into_owned(),
                    bytes,
                    desc: format!("stale /tmp dir ({} old)", fmt_age(age)),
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

pub fn apply(c: &Candidate) -> Result<u64> {
    match &c.action {
        Action::StaleTmp { .. } => {
            let p = Path::new(&c.path);
            if p.is_dir() {
                fs::remove_dir_all(p)?;
            } else {
                fs::remove_file(p)?;
            }
            Ok(c.bytes)
        }
        Action::GoCleanCache => {
            let st = Command::new("go").arg("clean").arg("-cache").status()?;
            if !st.success() {
                bail!("go clean -cache failed");
            }
            Ok(c.bytes)
        }
        Action::DockerBuilderPrune => {
            let st = Command::new("docker")
                .args(["builder", "prune", "-f"])
                .status()?;
            if !st.success() {
                bail!("docker builder prune failed");
            }
            Ok(c.bytes)
        }
    }
}

fn which(prog: &str) -> bool {
    Command::new("which")
        .arg(prog)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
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
    fn fmt_age() {
        assert_eq!(super::fmt_age(Duration::from_secs(3600 * 26)), "1d 2h");
    }
}
