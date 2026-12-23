---
id: ADR-0073
title: "Configuration Directory Layout (config.toml, conf.d, and repos.d)"
status: accepted
date: 2026-12-23
scope: [config, cli, core/actions]
superseded_by: null
negative_knowledge: true
---

# ADR-0073: Configuration Directory Layout (`config.toml`, `conf.d/`, and `repos.d/`)

- Status: Accepted
- Date: 2026-12-23
- Extends: [ADR-0004](0004-no-magic-behavior.md), [ADR-0064](0064-system-closure-boot-contract-and-image-output.md), [ADR-0070](0070-declarative-plan-repositories-and-sync.md)

---

## Context and Problem Statement

Wright previously loaded its main configuration from `/etc/wright/wright.toml` and `$XDG_CONFIG_HOME/wright/wright.toml`, with `./wright.toml` as the project-local override. That layout had three structural flaws:

1. **Path stuttering:** Both `/etc/wright/wright.toml` and `$XDG_CONFIG_HOME/wright/wright.toml` repeated the tool name in both the directory and filename. When a tool owns a dedicated configuration directory, the directory already provides the namespace; the main file should be named `config.toml`.
2. **No drop-in extension surface for system administration:** Because `$XDG_CONFIG_HOME` is deliberately ignored when running as `root`, `/etc/wright/` is the sole persistent configuration layer for system-wide package management. Keeping all settings in a single monolithic file forced distro defaults, `wright launch` output, machine-local tuning, and repository declarations to compete for the same file.
3. **Coupled repository topology and machine preferences:** Declarative plan repositories (`[[repos]]`, [ADR-0070](0070-declarative-plan-repositories-and-sync.md)) have a different lifecycle from machine resource limits (`[build]`, `[network]`). Bundling all repositories into one array inside a single file prevented independent enable/disable or package-managed repository fragments.

## Decision

### 1. Canonical Configuration Layout

Replace `/etc/wright/wright.toml` and `$XDG_CONFIG_HOME/wright/wright.toml` with a clean, non-stuttering directory layout (with no legacy fallback):

```text
/etc/wright/
├── config.toml          # System-wide main configuration ([general], [build], [network], optional [[repos]])
├── conf.d/              # System-wide drop-in overrides (*.toml, lexicographical order)
├── repos.d/             # System-wide declarative plan repositories (*.toml, lexicographical order)
├── executors/           # Custom build executors
└── boot.toml            # Persisted boot contract (written by `wright launch`)
```

Per-user configuration (non-root only) mirrors the exact same directory structure under `$XDG_CONFIG_HOME/wright/` (defaulting to `~/.config/wright/`):

```text
$XDG_CONFIG_HOME/wright/
├── config.toml
├── conf.d/
└── repos.d/
```

Project-local configuration remains `./wright.toml` because the working directory has no wrapping `wright/` directory and requires the tool name to avoid ambiguity.

### 2. Layering and Drop-In Semantics

Without `--config`, Wright merges configuration in ascending priority order:

1. Built-in defaults (`GlobalConfig::default()`)
2. System layer: `/etc/wright/config.toml` → `/etc/wright/conf.d/*.toml` → `/etc/wright/repos.d/*.toml`
3. User layer (non-root only): `$XDG_CONFIG_HOME/wright/config.toml` → `conf.d/*.toml` → `repos.d/*.toml`
4. Project-local file: `./wright.toml`
5. Environment variables: `WRIGHT_<SECTION>__<KEY>`

With `--config <path>`, Wright loads only `<path>` (skipping all default layers and drop-in directories), plus environment variable overrides.

**Drop-in rules (fail-closed, zero magic):**

- Only regular files (or symlinks resolving to regular files) with a `.toml` suffix are loaded from `conf.d/` and `repos.d/`, sorted lexicographically by filename. Non-`.toml` files (such as `*.toml.disabled` or `README`) are ignored; malformed or unreadable `.toml` files fail loudly at load time.
- **`conf.d/*.toml`** accepts only `[general]`, `[build]`, and `[network]` (`deny_unknown_fields`). Declaring `[[repos]]` inside `conf.d/` is rejected at load time so drop-in fragments cannot silently replace repository arrays.
- **`repos.d/*.toml`** accepts a single `RepoConfig` table per file (`name`, `path`, optional `[sync]`, `deny_unknown_fields`). Within a layer, inline `[[repos]]` from `config.toml` precede `repos.d/*.toml` entries in lexicographical filename order.
- **Cross-layer repository precedence:** If a higher layer defines repositories (via `[[repos]]` or `repos.d/*.toml`), it replaces the lower layer's repository list; if it defines none, the lower layer's repositories are inherited. Explicitly setting `repos = []` in a higher layer clears inherited repositories.

### 3. Clean Break Across Tooling

- `wright launch` writes `/etc/wright/config.toml` and checks `etc/wright/config.toml` (or `var/lib/wright/wright.db`) as the target root marker.
- `scripts/install.sh --with-config` installs `config.toml.example` to `/etc/wright/config.toml`.
- No backward-compatibility fallback to `/etc/wright/wright.toml` or `$XDG_CONFIG_HOME/wright/wright.toml` is retained.

## Rejected Alternatives

### Retaining `/etc/wright/wright.toml` as a Legacy Fallback

Silently falling back to `wright.toml` when `config.toml` is absent would introduce two competing system config paths, complicate diagnostics when both exist, and contradict [ADR-0004](0004-no-magic-behavior.md)'s explicitness principle. Clean break avoids permanent dual-path complexity. Rejected.

### Flat `/etc/wright.toml` Without a Subdirectory

Wright already maintains `/etc/wright/executors/` and `/etc/wright/boot.toml` under `/etc/wright/`. Moving the main file out to `/etc/wright.toml` would split Wright's `/etc` footprint across a top-level file and a subdirectory for no benefit. Rejected.

### Allowing `[[repos]]` Inside `conf.d/*.toml`

`figment` replaces arrays rather than concatenating them during merge. Allowing `[[repos]]` in `conf.d/*.toml` would make `conf.d/20-extra.toml` silently wipe out repositories declared in `conf.d/10-official.toml` unless custom array-merge heuristics were added. Separating repository declarations into `repos.d/*.toml` (one `RepoConfig` per file, explicit lexicographical ordering) eliminates array-merge ambiguity completely. Rejected.

### Disallowing Inline `[[repos]]` in `config.toml` and `./wright.toml`

Forcing every repository declaration into a `repos.d/` directory would break single-file workflows for `./wright.toml`, `--config <file>`, CI scripts, and integration tests. Supporting inline `[[repos]]` in main/project files alongside `repos.d/*.toml` in directory layers preserves single-file ergonomics while enabling modular system administration. Rejected.

## Consequences

- **Positive:** Idiomatic, stutter-free Unix/XDG paths (`/etc/wright/config.toml`, `~/.config/wright/config.toml`, `./wright.toml`); clean drop-in extensibility for root/system administration (`conf.d/` and `repos.d/`); zero array-clobbering ambiguity; simple enable/disable via `.toml.disabled`.
- **Negative (Breaking):** Existing `/etc/wright/wright.toml` and `$XDG_CONFIG_HOME/wright/wright.toml` files are no longer read and must be renamed to `config.toml`.
