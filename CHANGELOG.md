# Changelog

## 0.3.0

### Added
- `nodewatch` alone prints a short summary; `nodewatch report --json` is the
  same as one complete answer for agents.
- `nodewatch mcp`: a read-only MCP server (`--allow-prune` adds deletion).
- `nodewatch guide`, a skill in `skills/nodewatch`, and `AGENTS.md`.
- `--json` for every command, and JSON errors on stderr.
- `doctor` says what to run next, checks SMART and drive temperature, and
  reports what it could not check.
- `prune --id` deletes chosen items. Deletions are logged.
- `scan --depth`, `--by files`, `--timeout`, and a progress line.
- `history --since`, with a forecast of when a drive fills up. The summary
  saves a snapshot for it at most once an hour.
- Dashboard: commands run in the background, output scrolls, Ctrl-C works.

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
- The TUI refreshes and deletes on background threads, and state files are
  `0600`, fsynced, and rotated.
- `prune` no longer takes temporary folders that hold a project or a mounted
  drive, that a program is running from, or that were only just copied there.
- Unknown values are no longer shown as 0.
- The dashboard restores the terminal after a crash or `kill`.
- Piping into `head` no longer crashes.
- Drive sizes on macOS; USB drives shown as SATA; missing NVMe temperature.
