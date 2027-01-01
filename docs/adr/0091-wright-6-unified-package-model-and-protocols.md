---
id: ADR-0091
title: "Wright 6.0: Unified package model, verified package-set provisioning, and versioned protocols"
status: accepted
date: 2027-01-01
scope: [cli, config, package/formats, registry, protocols, docs]
superseded_by: null
negative_knowledge: true
---

# 0091. Wright 6.0: Unified package model, verified package-set provisioning, and versioned protocols

- Status: Accepted (refines [ADR-0031](0031-folio-manifest-amendments.md), [ADR-0064](0064-system-closure-boot-contract-and-image-output.md), [ADR-0069](0069-atomic-orthogonal-cli-surface.md), [ADR-0072](0072-flat-delivery-pipeline-and-seal-owned-slicing.md), and [ADR-0076](0076-isolated-sysroot-build-env-and-offline-launch.md))
- Date: 2027-01-01
- Deciders: Core Engineering Team

---

## Context and Problem Statement

Over five major releases, Wright accumulated a split vocabulary and legacy compatibility layers across its CLI, configuration, archive format, registry schema, and machine protocols:

1. **Dual user-facing vs on-disk vocabulary (`package` vs `part`, `build` vs `forge`/`workshop`, `provision` vs `launch`, `package` vs `seal`).**
   - CLI commands and help text evolved toward `resolve → fetch → build → package → install` and `provision`, while configuration still exposed `general.parts_dir` (`/var/lib/wright/parts`) and `build.forge_dir` (`/var/tmp/wright/workshop`), archives carried `.PARTINFO` with `[part]`, folios required `stage = "post-launch"`, JSON endpoints mixed `part` / `part_hash` / `parts`, and `WRIGHT_PROGRESS=jsonl-v1` emitted `phase="deploy"` and `part="..."`.
2. **Dead, misleading CLI surface (`build --checksum`).**
   - `wright build --checksum` documented itself as computing and updating SHA-256 checksums in `plan.toml`, yet never mutated `plan.toml` — it only disabled bootstrap cycle resolution and executed a normal build.
3. **Dual offline prebuilt delivery mechanisms (`--prebuilt` vs `--package-set`).**
   - `wright install --package-set <DIR>` verified a format-1 `manifest.json` with exact byte sizes, SHA-256 digests, `openat2(BENEATH | NO_SYMLINKS)` containment, and TOCTOU-immune private copies.
   - Meanwhile `wright provision --prebuilt <DIR>` still scanned arbitrary directories for `*.wright.tar.zst` without manifest validation, size/SHA-256 verification, or TOCTOU isolation.

Rather than perpetuating translation tables and deprecation shims indefinitely, Wright 6.0 makes a clean, SemVer-major break so every layer speaks one simple, self-consistent model.

## Decision

### 1. Single Canonical Pipeline, Crate APIs, and CLI Surface (14 Orthogonal Commands)

- The five-step flat delivery pipeline is uniformly **`resolve → fetch → build → package → install`**, with **`provision`** for target-root bootstrapping.
- Legacy CLI aliases (`launch`, `build --seal`, `list --part-only`), the unverified `provision --prebuilt` flag, and the dead `build --checksum` flag are removed with no compatibility shims.
- Workspace crates, modules, and public APIs match the domain model without legacy synonyms:
  - `wright-part` is renamed to **`wright-package`** (`PackageError`, `PackageInfo`, `PackageSpec`, `PackageHooks`, `PackageAbi`, `LocalPackageStore`, `read_pkginfo`, `write_package`, `extract_package`), re-exported under `wright::package`.
  - `wright-registry` exposes **`database/packages.rs`** (`InstalledPackage`, `PackageWithPlan`, `NewPackage`, `PackageSource`, `PackageUpgrade`, `RebuiltPackage`) and fixes `Origin::Forge` → **`Origin::Build`** (`"build"`) to match the SQLite `CHECK(origin IN ('dependency', 'build', 'manual', 'external'))` constraint.
  - `wright-actions` organizes execution under **`builder/`** (`fetch/`, `pipeline/`, `Builder`, `Pipeline`, `Fetcher`), **`package/`**, **`transaction/install.rs`**, and **`operations/provision.rs`**, with user-facing error prefixes `build error:`, `package error:`, `install error:`, `package not found:`, and `package already installed:`.
  - Filesystem rollback journals (`FsIntent`) serialize `package_name` and `package_hash` (while accepting `#[serde(alias = "part_name")]` / `#[serde(alias = "part_hash")]` during crash recovery across a 5.x → 6.0 upgrade).

### 2. Unified Package Configuration and Storage Layout

- `[general].parts_dir` (default `/var/lib/wright/parts`) is replaced by **`[general].packages_dir`** (default **`/var/lib/wright/packages`**).
- `[build].forge_dir` (default `/var/tmp/wright/workshop`) is replaced by **`[build].work_dir`** (default **`/var/tmp/wright/work`**); `ForgeConfig` is renamed to `BuildConfig`.
- `#[serde(deny_unknown_fields)]` rejects legacy `parts_dir` and `forge_dir` loudly so stale configs fail fast instead of silently falling back to defaults.

### 3. Archive Metadata (`.PKGINFO`) and Lossless SQLite Schema Migration (v22)

- Archive metadata member `.PARTINFO` with `[part]` is replaced by **`.PKGINFO`** with **`[package]`** (alongside `.FILELIST`, `.HOOKS`, `.PLANSRC`, `.BUILDINFO`, `.ABIINFO`).
- Historical SQLite migrations `001`–`021` remain immutable. Migration **`022_package_terminology.sql`** (schema v22) losslessly renames `parts` → `packages` and normalizes column names (`package_id`, `package_hash`, `package_source`, `package_name`) inside a single transaction after the automatic `VACUUM INTO` pre-migration snapshot.

### 4. Unified Verified Package Sets Across `build`, `install`, and `provision`

- `wright build --package --package-set <DIR>` writes archives and a format-1 `manifest.json` pinning exact sizes and SHA-256 digests.
- `wright install --package-set <DIR>` verifies and installs the complete package set.
- `wright provision --package-set <DIR>` (repeatable) replaces `--prebuilt <DIR>`. It validates every supplied `manifest.json` via `openat2(OFlags::NOFOLLOW)` and copies only matched closure outputs via `openat2(BENEATH | NO_SYMLINKS)` into a private temporary directory, verifying exact byte length, SHA-256, `.PKGINFO` identity, and fail-closed `plan_checksum` equality (rejecting archives that omit `plan_checksum` when the target plan carries one, and checking layered package sets in CLI order) before installation.

### 5. Folio Hook Stage and Versioned Machine Protocols

- Folio host-side hook stage `"post-launch"` is replaced by **`"post-provision"`** (`HookStage::PostProvision`); `"post-launch"` is rejected at parse time.
- `wright provision --dry-run --json` advances to **`"format": 2`**, replacing `hooks.post_launch` with **`hooks.post_provision`**.
- Machine-readable progress advances from `WRIGHT_PROGRESS=jsonl-v1` to **`WRIGHT_PROGRESS=jsonl-v2`**, emitting `{"phase":"install"|"verify","package":"...","completed":N,"total":M,"done":bool}`. Legacy `jsonl-v1` is ignored.
- All JSON query outputs (`info --json`, `info --files --json`, `info --history --json`, `info --source --json`, `doctor --json`, `doctor --verify --json`, `doctor --drift --json`, `db repair --json`) use **`package`**, **`package_hash`**, **`packages`**, and **`external_packages`** consistently.

## Consequences

- **Positive:** One vocabulary across CLI, config, archives, registry, JSON APIs, progress streams, and docs; zero dead flags; TOCTOU-free, SHA-256-verified offline provisioning using the same package-set format as `build` and `install`; lossless automatic database migration from v21 to v22.
- **Negative (SemVer Major 6.0.0):** Breaking change for Wright 5.x archives (`.PARTINFO`), configuration files (`parts_dir`, `forge_dir`), folio manifests (`stage = "post-launch"`), offline provision invocations (`--prebuilt`), progress consumers (`jsonl-v1`), and preview consumers (`format: 1`). Downstream installers (`signoff`) and distribution builders (`theseus-live`) update explicitly when adopting Wright 6.0.0.

## Rejected Alternatives & Negative Knowledge

- **Keeping dual aliases (`parts_dir` + `packages_dir`, `post-launch` + `post-provision`, `jsonl-v1` + `jsonl-v2`):** Rejected. Dual spellings double test matrices, obscure error diagnostics, and leave permanent ambiguity about which contract is authoritative.
- **Mutating `jsonl-v1` or preview `format: 1` in place:** Rejected. Wire protocols must bump their explicit version token whenever field names or enum values change so mismatched producers and consumers fail closed.
- **Retaining unverified `--prebuilt <DIR>` alongside `--package-set <DIR>`:** Rejected. Maintaining an unverified directory scan beside a manifest-verified handoff leaves a weaker path open for offline installers and duplicates matching logic.

## Related

- [ADR-0064](0064-system-closure-boot-contract-and-image-output.md)
- [ADR-0069](0069-atomic-orthogonal-cli-surface.md)
- [ADR-0072](0072-flat-delivery-pipeline-and-seal-owned-slicing.md)
- [ADR-0076](0076-isolated-sysroot-build-env-and-offline-launch.md)
- [Provisioning design](../explanation/provision-design.md)
- [Terminology](../reference/terminology.md)
