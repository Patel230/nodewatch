# nodewatch

**Know your machine.**

Full-machine disk, CPU, RAM, process and hygiene monitor. One Rust binary,
ratatui TUI, no shelling out for usage/inodes.

## Install

```sh
# Linux (x86_64 / aarch64)
curl -fsSL https://raw.githubusercontent.com/Patel230/nodewatch/master/install.sh | sh

# Windows (PowerShell)
irm https://raw.githubusercontent.com/Patel230/nodewatch/master/install.ps1 | iex

# macOS / any platform with Rust
cargo install nodewatch   # (once published to crates.io)
```

Shell completions:

```sh
nodewatch completions bash > ~/.local/share/bash-completion/completions/nodewatch
nodewatch completions zsh > "${ZDOTDIR:-$HOME}/.zfunc/_nodewatch"
nodewatch completions fish > ~/.config/fish/completions/nodewatch.fish
```

## Commands

| Command | What it does |
|---|---|
| `nodewatch watch` | Interactive TUI — `1` disks · `2` system · `3` processes, `:` command palette, `q` quit |
| `nodewatch status` | All drives: usage gauges + inodes; appends a history snapshot |
| `nodewatch sys` | Full machine: CPU, RAM, swap, devices, temps, disk IO, top processes |
| `nodewatch scan [mount]` | Top dirs + biggest files (default: every drive) |
| `nodewatch writers [mount]` | Processes with open files — find what's growing a drive |
| `nodewatch prune` | Safe cleanup candidates (dry-run by default) |
| `nodewatch prune --apply` | Delete the allowlist only (never source, `.git`, or `node_modules`) |
| `nodewatch smart` | SMART health, temperature and hours (plus wear on NVMe) via `smartctl` (needs root for most drives) |
| `nodewatch doctor` | Threshold alerts: disk/inode/temp/swap/load/wear. Exit 2 on crit, 1 on warn |
| `nodewatch io` | Live read/write KiB/s per device (1s sample) |
| `nodewatch history` | Growth since previous snapshot |
| `nodewatch completions <shell>` | bash / zsh / fish / powershell / elvish |

Most commands accept `--json` (`status`, `sys`, `smart`, `doctor`, `io`).

### TUI command palette

Inside `watch`, press `:` and run any subcommand without leaving the dashboard
(`:prune --apply` lists what it would delete and waits for you to type `yes`):

```
:status   :sys   :scan /mnt/ssd256   :writers   :prune --apply   :doctor   :io   :history   :help
```

## Prune safety

Allowlist-only, never touches source, `.git`, or `node_modules`:

1. `/tmp/.tmp*` dirs in which nothing changed for 24 h (agent leftovers).
2. `go clean -cache` (regenerable Go build cache).
3. `docker builder prune -f` (build cache only — no images/volumes).

## History

Snapshots append to `~/.local/state/nodewatch/history.jsonl`.
`history` diffs the last two.

## Platform support

- **Linux** — fast path: `/proc` + `/sys` + `statvfs` (no dependencies).
- **macOS / Windows** — `sysinfo` backend for mounts, CPU, RAM, processes;
  disk gauges via sysinfo capacity. `writers`/`prune`/`smart` are Linux-oriented
  and report empty state elsewhere.

## Build

```sh
./scripts/build.sh        # Linux x86_64 + aarch64 (musl static) -> dist/
```

Darwin (x86_64/arm64) and Windows (x86_64) binaries are built by GitHub
Actions on a `v*` tag push and attached to the release with checksums.

```sh
git tag v0.2.0 && git push --tags
```

## Tests

```sh
cargo test --release   # 43 tests
cargo clippy --all-targets -- -D warnings
```
