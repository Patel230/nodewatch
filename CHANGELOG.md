# Changelog

## 0.3.0

### Added
- `nodewatch` alone prints a short summary; `nodewatch report --json` is
  the same as one complete answer for agents.
- `nodewatch mcp`: a read-only MCP server (`--allow-prune` adds deletion).
- `nodewatch guide`, a skill in `skills/nodewatch`, and `AGENTS.md`.
- `--json` for every command, and JSON errors on stderr.
- `doctor` says what to run next, checks SMART and drive temperature, and
  reports what it could not check.
- `prune --id` deletes chosen items. Deletions are logged.
- `scan --depth`, `--by files`, `--timeout`, and a progress line.
- `history --since`, with a forecast of when a drive fills up. The summary
  saves a snapshot for it at most once an hour.
- `prune --quarantine` moves stale `/tmp` items into a quarantine instead of
  deleting them; `prune --list`, `restore <name>` and `purge-quarantine`
  (dry-run first, typed confirmation) manage it.
- `watch --fail-on warn|crit` exits 1/2 on a bad sample; `history --last N`;
  `scan --top`/`--files`; `writers --sample`/`--top`; `sys --procs`/`--by`;
  `completions` for bash, zsh and fish.
- `nodewatch net` and MCP `net_status` for listening sockets, failed
  systemd units and containers.
- Live 3-sample baselines when stored history is too thin, so `doctor` can
  flag readings unusual for this machine without history.
- `doctor` checks live I/O write rates and tracks listener trends.

### Changed
- **`prune --apply` asks first.** Scripts need `--yes` with `--id` or `--all`.
- **Exit codes.** Bad usage is 64 (was 2) and failures are 66 to 77 (were 1).
  `doctor` still uses 1 and 2.
- `history` compares with 24 hours ago, not with the last snapshot.
- `scan` counts real disk use, like `du`, not file length.
- `writers` lists only files open for writing on that drive, by write speed.
- A drive mounted twice is judged once.
- JSON is on one line when piped.

### Fixed
- `prune` deletes through an fd-anchored, identity-checked tree instead of the
  path, so a swapped path cannot redirect deletion; numeric `user:pass`
  credentials are now masked in command lines, not just letter ones.
- Unknown values are no longer shown as 0: statvfs arithmetic, meminfo,
  uptime, load average, CPU guest time, and non-Unix `stat` all report
  `null`/unknown instead of fabricated zeroes.
- Redaction no longer leaks `--key`, `--auth`, `-u=`, separate `Bearer`
  values, embedded token prefixes, or `X-Auth` header values.
- `doctor` reports `unknown` when nothing could be measured, and checks
  SMART on `mmcblk`/`xvda` drives.
- MCP `ping` answers for modern clients; `apply_cleanup` is serialized.
- State files are `0600`, fsynced, and rotated.
- `prune` no longer takes temporary folders that hold a project or a mounted
  drive, that a program is running from, or that were only just copied there.
- Piping into `head` no longer crashes.
- Drive sizes on macOS; USB drives shown as SATA; missing NVMe temperature.
