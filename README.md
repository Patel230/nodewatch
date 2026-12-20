# ssdwatch

SSD/disk monitor & hygiene for the NUC. One Rust binary, stdlib-free hot path
(no shelling out for usage/inodes), ratatui TUI.

## Layout

| Drive | Mount | Contents |
|---|---|---|
| `nvme0n1` (Micron 3400) | `/` | OS, `~/Desktop/OmniNodeWork2026-27` (86 GB live worktree) |
| `sdb` (Micron 3400, USB) | `/mnt/data1` | old `Desktop/`, `home/` caches (npm/rustup/go) |
| `sdc` (Micron 3400, USB) | `/mnt/data2` | `attic/` worktrees + Docker volume bind mounts |
| `sda` (SSD 256GB, SATA) | `/mnt/ssd256` | org clones (linked from `~/Desktop`), `.trace-audit-work` |

## Install

```sh
cargo build --release
install -Dm755 target/release/ssdwatch ~/.local/bin/ssdwatch
```

## Commands

```sh
ssdwatch status              # all drives: gauges + inodes; appends history snapshot
ssdwatch status --json       # machine-readable
ssdwatch scan /mnt/ssd256    # top dirs + biggest files (default: every drive)
ssdwatch writers             # processes with open files per mount (finds audit harness)
ssdwatch prune               # safe cleanup candidates — dry-run
ssdwatch prune --apply       # delete them (allowlist only, see below)
ssdwatch history             # growth since previous snapshot
ssdwatch watch               # TUI: q quit, j/k or 1-9 select, r refresh
```

## Prune safety

Allowlist-only, never touches source, `.git`, or `node_modules`:

1. Stale `/tmp/.tmp*` dirs older than 24 h (agent leftovers).
2. `go clean -cache` (regenerable Go build cache).
3. `docker builder prune -f` (build cache only — no images/volumes).

## History

Snapshots append to `~/.local/state/ssdwatch/history.jsonl`.
`history` diffs the last two.

## Tests

```sh
cargo test --release   # 10 tests: human units, statvfs, writers, prune allowlist, diff
```
