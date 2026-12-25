---
id: ADR-0076
title: "Isolated Build Sysroots, Declarative Build Env, and Offline Prebuilt Launch"
status: accepted
date: 2026-12-25
scope: [config, cli, core/actions, core/sandbox]
superseded_by: null
negative_knowledge: true
---

# ADR-0076: Isolated Build Sysroots, Declarative Build Env, and Offline Prebuilt Launch

- Status: Accepted
- Date: 2026-12-25
- Extends: [ADR-0013](0013-multi-lowerdir-isolation.md), [ADR-0064](0064-system-closure-boot-contract-and-image-output.md), [ADR-0070](0070-declarative-plan-repositories-and-sync.md), [ADR-0073](0073-configuration-layout-and-drop-in-directories.md), [ADR-0075](0075-single-system-configuration-root.md)

---

## Context and Problem Statement

Distribution builders such as `theseus-live` maintain separate repositories for
the live installer medium and the initial target production system (for example,
bootstrapping an LLVM + musl + mimalloc + ThinLTO target from a glibc host and
installing it offline from live optical media). Five concrete gaps in Wright
blocked this workflow cleanly:

1. **Hardcoded host `/` build root and host `/etc/ld.so.cache` leakage.**
   `operations/build.rs` and `operations/install/execute.rs` always passed `/`
   as `base_root` to `Foundry::forge`, and `wright-sandbox` bind-mounted host
   `/usr`, `/opt`, `/etc/ld.so.conf`, and `/etc/ld.so.cache` even when a
   non-host `base_root` was requested. Cross-libc or isolated sysroot builds
   could not avoid host ABI contamination.
2. **No declarative build environment (`[build.env]`).**
   Toolchain settings (`CC=clang`, `LD=ld.lld`, `CFLAGS="-O2 -flto=thin"`,
   `LDFLAGS="-fuse-ld=lld -flto=thin"`) relied on ambient host environment
   variables that were not hashed into build keys or persisted into launched
   targets.
3. **Hardcoded `/bin/bash` and GCC/glibc assumptions.**
   Only a built-in `shell` (`/bin/bash`) executor existed, `finalize` hooks
   hardcoded `/bin/sh` without checking `/usr/bin/sh`, and default
   `stable_toolchain` listed only GCC/glibc packages.
4. **No offline prebuilt-part launch path.**
   `wright launch` always redirected `parts_dir` and `store_dir` into the empty
   target root and forged every missing plan from source. A live installer
   carrying prebuilt `.wright.tar.zst` archives alongside the target plan
   repository could not deploy them via `wright launch`.
5. **Host repository leakage and flat mirroring in `wright launch`.**
   Passing `--plans <DIR>` still appended host-configured repositories, and
   `wright launch` flattened declarative `[[repos]]` into a single legacy
   `/var/lib/wright/repo` instead of preserving `/etc/wright/repos.d/*.toml`.

## Decision

### 1. Isolated Build Sysroot (`build.sysroot` / `--sysroot`)

- Add `build.sysroot: Option<PathBuf>` to `GlobalConfig` (must be absolute;
  protected as `ContainedOnly` against cache purges) and `--sysroot <DIR>` on
  `wright build` and `wright launch`.
- Plumb `Foundry::build_base_root()` into `Foundry::forge` instead of
  hardcoding `/`.
- In `wright-sandbox`, when `base_root != "/"`:
  - Never bind-mount host `/usr`, `/opt`, `/etc/ld.so.conf`, or
    `/etc/ld.so.cache`.
  - Keep the sysroot's own `/etc/passwd` and `/etc/group` when present, and
    only supply host network files (`/etc/resolv.conf`, `/etc/hosts`,
    `/etc/ssl`) when missing under `relaxed` isolation.
- In `executor.rs`, suppress ambient host toolchain environment inheritance
  when `base_root != "/"`.

### 2. Declarative `[build.env]` and Built-In POSIX `sh` Executor

- Add `build.env: BTreeMap<String, String>` to `GlobalConfig`, injected below
  plan `[options.env]` and stage `[pipeline.<stage>.env]`, hashed into
  `Foundry::compute_build_key`, and persisted into launched targets'
  `/etc/wright/config.toml`.
- Register a built-in `"sh"` POSIX executor (`/bin/sh -eu`) alongside
  `"shell"` (`/bin/bash -e -o pipefail`), expand `default_stable_toolchain` to
  cover LLVM/musl/mimalloc components alongside GCC/glibc, and let `finalize`
  hooks fall back from `/bin/sh` to `/usr/bin/sh`.

### 3. Offline Prebuilt Launch (`--prebuilt` and `--no-build`)

- Add repeatable `--prebuilt <DIR>` and `--no-build` to `wright launch` (and
  corresponding fields on `InstallRequest`).
- Match prebuilt archives strictly by `(part_name, plan_name, version, release,
  epoch)` and, when both manifest and `.PARTINFO` provenance carry a
  `plan_checksum`, require exact checksum agreement.
- Under `--no-build`, verify upfront before mutating the target registry that
  every missing plan in the execution plan is satisfied by prebuilt archives or
  existing caches; fail fast with a complete list of missing plans otherwise.
- Prebuilt hits skip `fetch`, `forge`, and `seal`, and flow directly into the
  normal transactional `deploy` stage, `wright.db`, hooks, and `[boot]`
  verification.

### 4. Explicit Repository Isolation and `repos.d/` Preservation

- Make `wright launch --plans <DIR>` repeatable and add `--isolated-plans`
  (requiring `--plans`) so callers can launch exclusively from specified
  repositories without falling back to host-configured repos.
- When launching from declarative `[[repos]]` without `--plans` overrides,
  mirror each repository separately into `/var/lib/wright/repos/<name>/` and
  emit `/etc/wright/repos.d/<NN>-<name>.toml` preserving optional `[sync]`
  settings.

## Rejected Alternatives

### Mounting Host `/etc/ld.so.cache` Into Non-Host Sysroots

Reusing host `ld.so.cache` inside a musl or alternate-ABI sysroot causes the
dynamic linker or build probes to observe host glibc library paths and breaks
ABI isolation. Rejected.

### Bypassing `wright launch` With Ad-Hoc `wright install <archive>` Loops

Deploying prebuilt archives directly via shell loops in an installer skips
folio expansion, `--exact` closure enforcement, plan repository mirroring,
`/etc/wright/config.toml` + `repos.d/` generation, `finalize` hooks, `[boot]`
verification, and `system.toml` emission. Integrating `--prebuilt` and
`--no-build` directly into `wright launch` keeps one unified provisioning
contract. Rejected.

### Copying Prebuilt Archives Into Target `parts_dir` Before `wright launch`

Pre-populating the target's `var/lib/wright/parts` or `store` would require
duplicate disk space on target media and force callers to know Wright's
internal CAS key layout. Reading verified archives directly from read-only
`--prebuilt` directories keeps installer media read-only and avoids extra I/O.
Rejected.

### Dropping the Built-In `shell` (`/bin/bash`) Executor

Replacing `/bin/bash` globally would break existing plans relying on `pipefail`
or bash syntax and invalidate existing stage checkpoints. Adding a separate
built-in `"sh"` executor keeps full backward compatibility while serving
minimal POSIX/BusyBox/musl environments. Rejected.

## Consequences

- **Positive:** Clean cross-libc and non-host sysroot builds; reproducible
  declarative compiler/LTO configuration persisted into target roots; fast,
  verified offline installation from read-only live media using the full
  `wright launch` pipeline; clean repository isolation and `repos.d/`
  preservation.
- **Negative:** Adds `--sysroot`, `--isolated-plans`, `--prebuilt`, and
  `--no-build` options to `launch`/`build`, and requires prebuilt archives to
  stay synchronized with `plan.toml` checksums.
