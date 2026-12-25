---
name: nodewatch
description: Check this machine's health with the nodewatch command. Use it when a disk is full or filling, the machine is slow or hot, you need to know what uses space or who is writing to a drive, or you want to free space safely.
---

# Using nodewatch

Add `--json` to any command for machine-readable output. Start here:

```sh
nodewatch report --json
```

`overall` is `ok`, `warn` or `crit`. `problems` is sorted, most urgent first,
and each problem has `next`: commands that look into it. None of them change
anything.

| Question | Command |
|---|---|
| What is wrong? | `nodewatch report --json` (or `nodewatch doctor --json`; `--all` also lists checks that passed) |
| All drives at a glance? | `nodewatch status --json` (`--no-record` skips saving a snapshot) |
| What is using space? | `nodewatch scan /path --json --timeout 60` (`--top N --files N --depth 1-10`) |
| What is using up inodes? | `nodewatch scan /path --by files --json` |
| Who is writing? | `nodewatch writers /path --json` (`--sample 1-60 --top N`) |
| Did it grow? | `nodewatch history --since 24h --json` (`forecasts` is least-squares, r²-gated); `nodewatch history --last N --json` lists recent snapshots |
| What is slow? | `nodewatch sys --json` (`--procs N --by cpu\|mem`) and `nodewatch io --json` |
| What uses the most memory? | `nodewatch sys --by mem --json` |
| What listens / what failed? | `nodewatch net --json` |
| Stream health over time? | `nodewatch watch --interval 10 --count 3 --json` (`--fail-on warn\|crit` exits 1/2 on a bad sample); bare `nodewatch watch` on a terminal opens a full-screen dashboard |
| Are the drives healthy? | `sudo nodewatch smart --json` |
| What is safe to delete? | `nodewatch prune --json` |
| List quarantined items? | `nodewatch prune --list --json`; `nodewatch restore <name>` puts one back; `nodewatch purge-quarantine` previews a purge (default 7d, `--older-than PERIOD`) |

MCP tools (13 by default, 17 with `--allow-prune`): `machine_report`,
`scan_path`, `top_writers`, `disk_growth`, `system_info`, `drive_health`,
`io_rates`, `list_cleanup`, `net_status`, `plan_cleanup`, `forecast`,
`list_quarantine`, `plan_purge_quarantine`, and with `--allow-prune`:
`apply_cleanup`, `quarantine_cleanup`, `restore_quarantine`,
`purge_quarantine`.

## Reading the answers

- **Do not present a partial answer as a full one.** If a scan has
  `"complete": false`, its sizes are minimums. `stopped_by` and `unreadable`
  say why. `failed` lists drives that could not be scanned at all.
- **`null` means not known, never zero.** `not_checked` in the report lists
  what could not be measured, often because it needs root.
- To find what fills a drive, scan it, then scan its biggest folder. This is
  faster than one deep scan.
- In `writers`, the rate covers everything a process writes, on all drives.
  Do not say a process writes that fast to one particular drive.
- In `history`, check `baseline.age_secs`: the nearest snapshot may be much
  newer than you asked for. `baseline: null` means there is no record yet.
  `not_mounted_now` lists drives that have disappeared, `could_not_be_read`
  those that are mounted but gave no answer.
- CPU figures for processes: 100 is one full core.
- Fields ending in `_bytes`, `_pct` and `_secs` are bytes, percent and
  seconds. `*_kbs` and `rss_kb` are KiB.

## Deleting

`nodewatch prune` only lists regenerable caches and the user's own temporary
folders in which nothing changed for a day. Those folders cannot be rebuilt, so
it is still the user's decision:

1. Run `nodewatch prune --json`.
2. Show the user the ids, sizes and `consequence`, and ask which to delete.
3. Delete only what they chose:
   `nodewatch prune --apply --id go-build-cache --yes --json`
4. Report `deleted` (or `partly_deleted`) for each item, and the real change in free space from
   `drives`. `estimated_bytes` is only an estimate.

Never use `--all` unless the user asked for everything. An item that is in use
is skipped, with the reason in `message`; do not delete it another way.

Safer still: `--quarantine` moves stale `/tmp` items into a state-dir
quarantine instead of deleting (`nodewatch prune --list`, then
`nodewatch restore <name>` puts one back). MCP agents get the same
flow: `plan_cleanup` (dry-run) then `apply_cleanup` with `confirm: true`.

Quarantined items can be purged permanently once old enough:
`nodewatch purge-quarantine` (dry-run, default 7d) then
`nodewatch purge-quarantine --apply --yes`. MCP: `plan_purge_quarantine`
then `purge_quarantine` with `confirm: true`. Purge uses the quarantine
name's timestamp, never file mtimes, and re-checks ownership and use.

## Shell-level commands

`nodewatch mcp` runs the MCP server on stdin/stdout for agent clients
(read-only by default; `--allow-prune` adds the deletion tools).
`nodewatch guide` prints this skill. `nodewatch completions <shell>`
generates shell completions. These are not called through the MCP
tools; they are how the CLI itself is set up.

## Exit codes and errors

0 ok, 64 bad usage, 66 path or id not found, 69 not available on this system,
70 failed (or something was not deleted), 77 permission denied, 130
interrupted. `nodewatch doctor` also exits 1 for warnings and 2 for critical
problems; that is a result, not an error.

With `--json`, errors are one JSON object on stderr:
`{"error": {"code", "message", "hint", "exit_code"}}`.

`history` compares with snapshots. `report` and `history` save one at most once
an hour; `status` saves one every time, unless given `--no-record`.
Snapshots now also carry load, CPU, memory and temperatures, so `doctor`
can flag readings that are unusual for this machine's own 7-day baseline
(median + 2×MAD), not just absolute thresholds. `net` reads `/proc/net`
directly; systemd and Docker state need those tools installed and are
reported as unknown when they are not.
