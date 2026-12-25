# nodewatch

**Know your machine.**

Full-machine disk, CPU, RAM, process and hygiene monitor. One Rust binary,
no shelling out for usage/inodes.

## Install

```sh
# Linux (x86_64 / aarch64)
curl -fsSL https://raw.githubusercontent.com/Patel230/nodewatch/main/install.sh | sh

# Windows (PowerShell)
irm https://raw.githubusercontent.com/Patel230/nodewatch/main/install.ps1 | iex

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
| `nodewatch` | Short summary: problems, memory, CPU |
| `nodewatch doctor` | What is wrong, and which command to run next. Exit 2 if critical, 1 if warnings |
| `nodewatch status` | All drives: space and inodes. Saves a snapshot for `history` |
| `nodewatch scan [path]` | Biggest folders and files, by real disk use. `--by files` finds what uses up inodes |
| `nodewatch writers [path]` | Which processes are writing, and space held by deleted files |
| `nodewatch history` | How much each drive grew. `--since 7d` picks the period |
| `nodewatch prune` | What is safe to delete. Deletes nothing without `--apply` |
| `nodewatch sys` | CPU, memory, drives, temperatures, busiest processes |
| `nodewatch io` | Read and write speed of each drive |
| `nodewatch net` | Listening sockets, failed systemd units and containers |
| `nodewatch watch` | Full-screen dashboard on a terminal (Overview, Drives, Processes, Health, Cleanup, Quarantine, Net); on pipes, one report per interval (JSONL with `--json`) |
| `nodewatch smart` | Drive health from `smartctl` (most drives need `sudo`; wear is NVMe only) |
| `nodewatch report` | The summary; with `--json`, one complete answer for agents |
| `nodewatch mcp` | MCP server for AI agents |
| `nodewatch guide` | How an agent should use nodewatch |

Every command takes `--json`. `nodewatch history` forecasts days-until-full
from a least-squares fit over all saved snapshots (only when the fit is good
enough: r² ≥ 0.85), and `doctor` flags load/CPU/memory that are unusual for
*this* machine against its 7-day median + 2×MAD baseline.

If something could not be measured, nodewatch says so. A scan that was cut
short or could not read a folder marks its sizes as minimums.

## For AI agents

**Over MCP.** The server runs on stdin/stdout. For Claude Code:

```sh
claude mcp add --scope user nodewatch -- nodewatch mcp
```

Most other clients take this block (use the full path to `nodewatch` if it is
not found):

```json
{ "mcpServers": { "nodewatch": { "command": "nodewatch", "args": ["mcp"] } } }
```

It changes nothing but its own history file. `nodewatch mcp --allow-prune` adds
four tools that delete or move items listed by `prune`, chosen by id; they
accept no paths. Deletion needs a `plan_cleanup` first and `confirm: true`.
It speaks MCP 2026-07-28 and the versions back to 2024-11-05.

**From a shell.** `nodewatch report --json` is the place to start.
`nodewatch guide` prints the full instructions, which are also a skill in
[`skills/nodewatch`](skills/nodewatch/SKILL.md).

Exit codes: `0` ok, `64` bad usage, `66` path or id not found, `69` not
available on this system, `70` failed, `77` permission denied, `130`
interrupted. With `--json`, errors are JSON on stderr.

Process command lines are shown to agents with likely secrets masked
(`--token …`, `PASSWORD=…`, `Authorization:` headers, logins and tokens in
URLs). This is best effort.

## Deleting safely

`prune` works from a fixed list:

1. Your own `/tmp/.tmp*` entries in which nothing changed or arrived for 24 h.
   Never one that holds a `.git` or `node_modules` folder, or a mounted drive.
2. `go clean -cache` (Go build cache).
3. `docker builder prune -f` (build cache only, no images or volumes).

```sh
nodewatch prune                                # list, with ids
nodewatch prune --apply                        # ask, then delete everything listed
nodewatch prune --apply --id go-build-cache    # ask, then delete one item
nodewatch prune --apply --quarantine --yes     # move stale /tmp items to quarantine instead
nodewatch prune --list                         # what is quarantined
nodewatch restore <name>                       # put it back (refuses if it exists again)
nodewatch purge-quarantine                     # dry-run: what is old enough to purge
nodewatch purge-quarantine --apply --yes       # permanently delete items older than 7d (asks to type `purge`)
```

It asks you to type `yes`. Without a terminal, it needs `--yes` and either
`--id` or `--all`. Items that changed or are in use are skipped, and so is the
Go cache while a Go build is running. Processes of other users can only
be checked with `sudo`; if one of yours cannot be checked, the result says so. Ctrl-C finishes the current item and leaves the rest. Each
deletion is logged in `~/.local/state/nodewatch/prune.jsonl` when it starts and
when it ends.

## History

`history` compares the drives now with the saved snapshot nearest to the time
you ask for. `status` saves one every time, and the summary and `history` at
most once an hour, in `~/.local/state/nodewatch/history.jsonl`. For a steady
record, run `status` from cron:

```
0 * * * * nodewatch status >/dev/null
```

## Platform support

- **Linux** — fast path: `/proc` + `/sys` + `statvfs` (no dependencies).
- **macOS / Windows** — `sysinfo` backend for mounts, CPU, RAM, processes;
  disk gauges via sysinfo capacity. `writers`, `io` and
  `smart` need Linux.

## Build

```sh
./scripts/build.sh        # Linux x86_64 + aarch64 (musl static) -> dist/
```

Darwin (x86_64/arm64) and Windows (x86_64) binaries are built by GitHub
Actions on a `v*` tag push and attached to the release with checksums.

```sh
git tag v0.3.0 && git push --tags
```

## Tests

```sh
cargo test --release
cargo clippy --all-targets -- -D warnings
```
