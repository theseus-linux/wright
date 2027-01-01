# Logging

Where Wright writes logs and how to control verbosity. For the design rationale
see [ADR-0068](../adr/0068-compact-ledger-and-live-deck-cli.md) and
[ADR-0060](../adr/0060-typed-diagnostics-and-single-fatal-error-boundary.md).

## Output Surfaces

| Surface | What | Where |
|---------|------|-------|
| Append-only completion ledger | Column-12 aligned completed macro events, previews, and `warning:` / `error:` messages | stderr |
| Ephemeral Live Deck | Height-capped transient bottom block for in-flight `fetch` / `build` / `package` / `install` workers | bottom of terminal (stderr) |
| Diagnostic file log | Structured JSON, full event/field context | `<logs_dir>/wright.log.YYYY-MM-DD` |
| Build tool log | Per-stage stdout/stderr from build commands (`make`, etc.) | `<work_dir>/<plan>-<version>/logs/<stage>.log` |

When stderr is not a TTY, the Live Deck is disabled: Wright writes a plain
real-time macro lifecycle stream without carriage returns or ANSI cursor
control. stdout is reserved for machine-readable query output (`list`, `info`,
`doctor`, `lint`).

## Colour

`--color=auto|always|never` controls colour output. `auto` (the default) emits
colour only when stderr is a TTY and `NO_COLOR` is unset. `always` forces
colour even when stderr is redirected; `never` emits no colour escapes.
Dynamic Live Deck erase/redraw sequences remain active only on interactive
TTYs. Only the status column, `warning:` / `error:` prefixes, and diagnostic
markers are coloured.

## Verbosity

CLI verbosity and file-log verbosity are independent.

| Flag | CLI level | File level |
|------|-----------|------------|
| (none) | `info` | `debug` |
| `-v` | `debug` | `debug` |
| `-vv` | `trace` | `debug` |
| `--quiet` | `warn` | `debug` |

The file log always defaults to `debug` so a post-mortem trace is available
without re-running with `-v`. Override with `WRIGHT_LOG=<level>` for the
session (e.g. `WRIGHT_LOG=trace wright install foo`).

## Log File Location

| Field | Default | Notes |
|-------|---------|-------|
| `logs_dir` | `/var/log/wright` | system-wide log directory (best-effort: skipped cleanly when unwritable by unprivileged read-only commands) |
| Filename | `wright.log.YYYY-MM-DD` | rolling daily via `tracing_appender::rolling::Builder` |

A failed CLI command ends its diagnostic block with a `help:` row. If the
failure has no more specific help, that row points at the daily trace file.
When the failure comes from a build stage, the block also embeds the last 20
lines of that stage's build log and names the log path. A multi-failure batch
keeps each failed task's own block and log tail. Fatal errors carry a typed
`Diagnostic` (headline, location, notes, log, help); the renderer never parses
these fields out of Display text.

## Build Tool Logs

Per-stage logs land at `<work_dir>/<plan>-<version>/logs/<stage>.log`:

| Stage | File |
|-------|------|
| `prepare` | `prepare.log` |
| `configure` | `configure.log` |
| `compile` | `compile.log` |
| `check` | `check.log` |
| `staging` | `staging.log` |

Each run **recreates** the per-stage directory, so build output is always fresh
for the most recent attempt. Older runs' build logs are not preserved — use the
diagnostic file log for cross-run history.

## Field Conventions

Events and spans use the following well-known fields. The CLI layers (ledger
and Live Deck) read them; the file layer logs them all.

| Field | Type | Purpose |
|-------|------|---------|
| `verb` | string | Drives the column-12 ledger verb and Live Deck stage label |
| `target` | string | The thing being acted on (plan, file, batch) — span field rendered on the Live Deck |
| `plan_name` | string | Plan scope |
| `stage_name` | string | Build stage |
| `event` | string | Stable event slug for aggregation (e.g. `build.started`) |
| `error` | display | Underlying error — folded into the body on WARN/ERROR levels |
| `finding` | bool | Marks the immediate per-task one-line error; all other ERROR events are file-log only |
| `diagnostic` | string | Full ANSI-free fatal diagnostic block on `command.diagnostic` |
| `bytes_done` / `bytes_total` | u64 | Recorded on spans for transfer accounting; the aggregate row remains one line |
| `elapsed_secs` | f64 | Total workflow duration on the terminal `install.completed` event |
| `total_secs` / `steps` / `ok` | f64 / string / bool | Wall-clock total, compact per-step list, and outcome on the end-of-run `workflow.timing` event |
| `trace_id` | string | Per-command UUID, propagated across the call tree |
