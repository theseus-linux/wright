---
id: ADR-0075
title: "Single System Configuration Root and UID-Independent Defaults"
status: accepted
date: 2026-12-23
scope: [config, cli]
superseded_by: null
negative_knowledge: true
---

# ADR-0075: Single System Configuration Root and UID-Independent Defaults

- Status: Accepted
- Date: 2026-12-23
- Extends: [ADR-0004](0004-no-magic-behavior.md), [ADR-0073](0073-configuration-layout-and-drop-in-directories.md)

---

## Context and Problem Statement

[ADR-0073](0073-configuration-layout-and-drop-in-directories.md) established the
`/etc/wright/{config.toml,conf.d/,repos.d/}` layout, but retained two implicit
configuration mechanisms inherited from earlier versions:

1. **Non-root `$XDG_CONFIG_HOME/wright/` layer and UID-branching defaults:**
   When `getuid() != 0`, `wright-config` loaded `$XDG_CONFIG_HOME/wright/` on
   top of `/etc/wright/` and redirected `source_dir` and `logs_dir` to
   `$XDG_CACHE_HOME` and `$XDG_STATE_HOME` while leaving `parts_dir`,
   `store_dir`, `db_path`, `ledger_dir`, and `forge_dir` under `/var/lib/wright/`
   and `/var/tmp/wright/`.
2. **Implicit `./wright.toml` discovery:** Without `--config`, Wright silently
   loaded `./wright.toml` from the current working directory.

As a system-level package manager (analogous to `pacman`, `apt`, `dnf`, `apk`,
and `portage`), both mechanisms introduced concrete defects:

- **Privilege split-brain (`wright` vs `sudo wright`):** A user configuring a
  repository in `~/.config/wright/repos.d/` saw it work under `wright info` and
  `wright lint`, only for `sudo wright install` to silently ignore the user
  layer and fail or resolve a different repository.
- **Inconsistent cache/state defaults:** Switching only `source_dir` and
  `logs_dir` to XDG paths did not make unprivileged builds work out of the box
  (since `parts_dir`, `store_dir`, and `forge_dir` still pointed at system
  locations), yet duplicated source caches across `/var/lib/wright/sources` and
  `~/.cache/wright/sources`.
- **CWD override hazard:** Because `sudo` preserves the working directory,
  implicit `./wright.toml` discovery allowed a stray `wright.toml` in the
  current directory to silently override `/etc/wright/` during privileged
  `sudo wright` invocations.

## Decision

1. **Single persistent configuration root (`/etc/wright/`):** Without
   `--config`, Wright loads configuration solely from:
   - Built-in defaults
   - `/etc/wright/config.toml`
   - `/etc/wright/conf.d/*.toml` (lexicographical order)
   - `/etc/wright/repos.d/*.toml` (lexicographical order; appended after inline `[[repos]]`)
   - `WRIGHT_<SECTION>__<KEY>` environment variables
2. **Remove `$XDG_CONFIG_HOME/wright/` and `./wright.toml` auto-discovery:**
   Neither per-user XDG configuration nor CWD `wright.toml` is implicitly
   discovered. Workflows requiring isolated or project-local configuration
   (local plan development, unprivileged builds, CI, integration tests) pass
   `--config <path>` explicitly.
3. **UID-independent defaults:** `GlobalConfig::default()` always returns
   uniform system paths (`/var/lib/wright/sources`, `/var/log/wright`, etc.)
   regardless of UID. `wright-config` no longer calls `libc::getuid()` or
   depends on `libc`.
4. **Graceful file logging and unified lock directory:** `init_logging` uses
   fallible appender construction so unprivileged read-only commands never
   panic when `/var/log/wright` is not writable. `wright sync` places its lock
   files under `wright_lock::lock_dir_from_db(&config.general.db_path)`
   (`/var/lib/wright/locks`) rather than `logs_dir/locks`, keeping locks
   isolated from `wright clean --logs`.

## Rejected Alternatives

### Keeping `$XDG_CONFIG_HOME/wright/` and Reading It Under `sudo` via `SUDO_USER`

Reading a caller's home directory from a root process violates privilege
boundaries and allows an unprivileged user's dotfile to alter system-wide
package resolution, executors, and database paths. Rejected.

### Keeping `$XDG_CONFIG_HOME/wright/` as Non-Root Only With a Warning

Emitting warnings when `$XDG_CONFIG_HOME/wright/` exists would add noisy
diagnostics to compensate for a flawed abstraction rather than removing the
source of confusion. System package managers own system state; single-source
configuration in `/etc/wright/` is simpler and matches industry practice.
Rejected.

### Retaining Implicit `./wright.toml` While Removing Only XDG

Implicit CWD config loading violates [ADR-0004](0004-no-magic-behavior.md)
(no implicit magic) and remains a `sudo` CWD-hijack footgun. Every test and
isolated workflow already passes `--config <path>` explicitly. Rejected.

## Consequences

- **Positive:** `wright` and `sudo wright` always see the exact same
  configuration and defaults; no CWD hijack risk; `wright-config` is 100% safe
  Rust with no `libc` dependency; configuration loading is reduced to one
  predictable directory (`/etc/wright/`) plus explicit `--config` and env
  overrides.
- **Negative (Breaking):** Existing `$XDG_CONFIG_HOME/wright/` configurations
  and implicit `./wright.toml` files are no longer loaded automatically. Move
  system configuration into `/etc/wright/` or pass `--config <path>` explicitly.
