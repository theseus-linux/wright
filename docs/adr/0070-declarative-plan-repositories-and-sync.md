---
id: ADR-0070
title: "Declarative Plan Repositories ([[repos]]) and Pure-Rust wright sync"
status: accepted
date: 2026-12-23
scope: [config, cli, core/actions, core/resolve]
superseded_by: null
negative_knowledge: true
---

# ADR-0070: Declarative Plan Repositories (`[[repos]]`) and Pure-Rust `wright sync`

- Status: Accepted
- Date: 2026-12-23
- Extends: [ADR-0035](0035-git-fetch-via-gitoxide.md), [ADR-0044](0044-command-privilege-classes-and-read-only-query-path.md), [ADR-0066](0066-scalable-plan-repository-architecture.md), [ADR-0069](0069-atomic-orthogonal-cli-surface.md)

---

## Context and Problem Statement

Wright currently discovers plans from local directories configured via `general.plans_dir` and `general.extra_plans_dirs` ([ADR-0066](0066-scalable-plan-repository-architecture.md)). That model works cleanly for local development and reproducible image builds, but leaves a gap for end-user and multi-repository workflows:

1. **No declarative remote synchronization.** End users installing a Theseus system have no built-in way to pull upstream plan updates without manually installing and driving `git`.
2. **No unified local + remote repository list.** Users who want to layer a local development repository ahead of a remote-managed official repository cannot declare both in one ordered structure with clear sync boundaries.
3. **Bootstrap paradox constraint ([ADR-0035](0035-git-fetch-via-gitoxide.md)).** A freshly launched minimal system may not have the external `git` binary installed; repository synchronization must remain self-contained in Wright's pure-Rust `gix` stack.

## Decision

### 1. Single Core Model: Local Directories + Optional `sync` Source

Wright's resolution, build, install, and lint engines continue to consume a single abstraction: an ordered list of local plan repository roots. Remote synchronization is an orthogonal, opt-in property attached to individual repository entries via a top-level `[[repos]]` array in `wright.toml`:

```toml
# Purely local repository — skipped by `wright sync`, never mutated by Wright
[[repos]]
name = "local"
path = "/data/projects/theseus-repo"

# Remote-managed repository — cloned and updated by `wright sync`
[[repos]]
name = "official"
path = "/var/lib/wright/repos/official"
[repos.sync]
type = "git"
url = "https://github.com/theseus-linux/theseus-repo.git"
ref = "main"
depth = 1
```

- **Precedence:** Entries in `[[repos]]` are ordered highest-to-lowest precedence. Earlier repositories shadow later ones via the existing `PlanIndex` shadowing mechanism ([ADR-0066](0066-scalable-plan-repository-architecture.md)).
- **Backward compatibility:** When `[[repos]]` is empty (omitted), `plan_search_dirs` falls back unchanged to `[general.plans_dir, ..general.extra_plans_dirs]`. Combining non-empty `[[repos]]` with `general.extra_plans_dirs` is rejected at load time to avoid silent shadowing ambiguity ([ADR-0004](0004-no-magic-behavior.md)).
- **Storage safety:** Every `repos[].path` is validated for unique names (`^[a-z0-9][a-z0-9._-]*$`), non-overlapping paths, and `ContainedOnly` cache-purge protection in `GlobalConfig::validate_storage_layout`.

### 2. CLI Surface: `wright sync` (`Local` Privilege Class)

Add `wright sync` under `LocalCommands` (`Build & Workspace`), expanding the orthogonal CLI surface from 12 to 13 commands without weakening [ADR-0069](0069-atomic-orthogonal-cli-surface.md)'s privilege separation:

- `wright sync` never opens `wright.db`, never runs crash recovery, and never mutates the live rootfs; it only synchronizes configured plan repository directories.
- Usage: `wright sync [REPO...] [--dry-run] [--force] [--json]`.
  - With no repository arguments, iterates all `[[repos]]` in order, synchronizing remote repositories and reporting purely local repositories as `skipped (local)`.
  - With explicit repository names, validates every name and synchronizes only those repositories (reporting an explicit skip if a named repository has no `sync` source).

### 3. Pure-Rust `gix` Sync Engine with Data-Loss Protection

Repository synchronization uses Wright's statically linked `gix` (gitoxide) transport ([ADR-0035](0035-git-fetch-via-gitoxide.md)) with zero dependency on a system `git` binary, enforcing five safety invariants:

1. **Per-repository advisory lock:** Acquires an exclusive lock in Wright's state lock directory (`<logs_dir>/locks/sync-<path-hash>.lock`) via `wright-lock` before mutating a repository directory, avoiding stray lock files in user directories while working for both root and non-root users.
2. **Atomic initial clone & crash-recoverable updates:** When `path` does not exist, initializes, fetches, and checks out into a sibling temporary directory under `path.parent()` and atomically renames it into place. When updating an existing repository, writes a crash-recovery journal (`.git/wright-sync-in-progress`) before replacing the working tree and removes it only after checkout, `HEAD`, and `.git/wright-sync-state.json` are all committed — allowing an interrupted sync to heal automatically on the next run without requiring `--force`.
3. **Non-Git directory refusal:** If `path` already exists, is non-empty, and is not a Git repository, `wright sync` refuses to proceed rather than overwriting user files.
4. **Dirty worktree and local-commit guard:** Before updating an existing managed repository, `wright sync` verifies that the working tree matches `HEAD` (no modified, deleted, or untracked files outside `.git`) and that `HEAD` has not diverged from the recorded sync state (`.git/wright-sync-state.json`). If local modifications or unpushed commits are present, `wright sync` refuses unless `--force` is explicitly passed.
5. **Idempotent updates and `--dry-run`:** Fetches the configured `ref` (shallow by default when `depth > 0`, full when `depth == 0` or commit hash), compares the resolved commit OID against `HEAD`, and skips checkout when already up to date. `--dry-run` reports planned actions without modifying the working tree or `HEAD`.

## Rejected Alternatives

### Two Separate Engines (Remote Index vs Local Tree)

Building a separate remote repository index/protocol alongside local plan directories would duplicate discovery, resolution, and shadowing logic and break parity between offline/local workflows and remote end-user installations. Keeping a single local-tree core with an optional `sync` attribute avoids architectural split. Rejected.

### Naming the Command `wright update`

`update` collides semantically with the existing `wright upgrade` command (a perennial source of confusion across APT/DNF ecosystems). `sync` has zero lexical or semantic overlap with `upgrade` and accurately describes synchronizing declarative plan trees across mixed local and remote repositories. Rejected.

### Shelling Out to the System `git` Binary

Invoking `/usr/bin/git` would violate [ADR-0035](0035-git-fetch-via-gitoxide.md)'s bootstrap-first invariant: minimal freshly launched systems (such as Theseus LiveCD images) may not have `git` installed yet. Reusing Wright's existing `gix` transport keeps the binary self-contained and shares timeout, progress, and non-interactive defaults. Rejected.

### Symlinking Development Working Trees into `/var/lib/wright/repo`

Symlinking a mutable development repository into the system runtime path couples host package management with image-build lockfiles and invites accidental cross-contamination. Declaring explicit `[[repos]]` entries cleanly separates purely local development trees from remote-managed consumer mirrors. Rejected.

## Consequences

- **Positive:** Seamless support for both purely local and remote-managed plan repositories under one unified precedence model; zero runtime dependency on external `git`; strong protection against clobbering uncommitted local edits or unmanaged directories; 100% backward compatibility with `plans_dir` / `extra_plans_dirs`.
- **Negative:** Adds one top-level command (`sync`) to the CLI surface (12 -> 13); `ssh://` remote URLs still rely on a platform `ssh` binary as documented in [ADR-0035](0035-git-fetch-via-gitoxide.md).
