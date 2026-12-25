---
id: ADR-0077
title: "Cross-Root Target Sysroot (--cross-sysroot and --target-sysroot)"
status: accepted
date: 2026-12-25
scope: [config, cli, core/actions, core/sandbox]
superseded_by: null
negative_knowledge: true
---

# ADR-0077: Cross-Root Target Sysroot (`--cross-sysroot` and `--target-sysroot`)

- Status: Accepted
- Date: 2026-12-25
- Extends: [ADR-0013](0013-multi-lowerdir-isolation.md), [ADR-0076](0076-isolated-sysroot-build-env-and-offline-launch.md)

---

## Context and Problem Statement

[ADR-0076](0076-isolated-sysroot-build-env-and-offline-launch.md) introduced
`--sysroot` / `build.sysroot`, which pivots the isolation sandbox into a
self-hosted target root (`base_root != "/"`). That solves self-hosted builds
once a complete compiler and shell already live inside the target root, but
leaves a bootstrapping gap during Stage 1 cross-libc builds (for example,
bootstrapping an LLVM + musl + mimalloc target from a glibc host):

1. Host compilers (`clang`, `lld`, `cmake`, `make`, `python3`) must execute
   inside the host OverlayFS root (`base_root = "/"`).
2. Wave N+1 must read Wave 1..N's newly deployed target headers and libraries
   (such as `linux-api-headers`, `musl`, and `compiler-rt`) inside `--root`
   without dropping sandbox isolation (`isolation = "none"`).

## Decision

1. **Declarative `build.target_sysroot` and CLI `--target-sysroot <DIR>`:**
   - Add `build.target_sysroot: Option<PathBuf>` to `GlobalConfig` (absolute,
     protected as `ContainedOnly`, mutually exclusive with `build.sysroot`).
   - Add `--target-sysroot <DIR>` on `wright build` (conflicts with
     `--sysroot`).
2. **Wave-Aware `--cross-sysroot` on `wright launch`:**
   - Add `--cross-sysroot` on `wright launch` (conflicts with `--sysroot`).
   - After target root preparation, canonicalize `--root` and set
     `launch_config.build.target_sysroot = Some(root)`.
3. **Read-Only `/sysroot` Bind Mount and `$WRIGHT_SYSROOT`:**
   - Under `strict` or `relaxed` isolation, bind-mount `target_sysroot`
     read-only at `/sysroot` inside the sandbox and export
     `WRIGHT_SYSROOT=/sysroot`.
   - Under `none` isolation, export `WRIGHT_SYSROOT=<target_sysroot>`.
   - Suppress ambient host `CC`/`CXX`/`CFLAGS`/`LDFLAGS`/`PKG_CONFIG_*`
     inheritance whenever `target_sysroot` is set, matching `--sysroot`
     hermeticity.
   - Hash a boolean cross-sysroot marker (rather than the ephemeral root path)
     into `Foundry::compute_build_key` so CAS entries remain portable across
     launch directories while staying distinct from native host builds.

## Rejected Alternatives

### Dropping to `isolation = "none"` During Cross-Bootstrap

Running cross-bootstrap plans unisolated exposes host `/usr`, `/etc`, and
writable target roots to build scripts, violating Wright's strict sandbox
default and making host contamination easy to introduce. Rejected.

### Mounting `target_sysroot` Read-Write Inside Build Stages

Build stages must write exclusively to `$STAGING_DIR` (`/output`) so sealed
archives and `wright.db` account for every deployed file. Mounting `/sysroot`
read-only enforces wave boundaries mechanically. Rejected.

### Hashing the Absolute `target_sysroot` Directory Path Into CAS Keys

`wright launch` often runs inside temporary or per-profile workspaces; hashing
the workspace path would defeat CAS reuse across identical cross-builds.
Dependency closure fingerprints already capture upstream Wave 1..N outputs.
Rejected.

## Consequences

- **Positive:** Full Stage 1 cross-libc bootstrapping (such as glibc host to
  LLVM + musl + mimalloc target) runs inside `strict` OverlayFS isolation with
  wave-by-wave target sysroot visibility and portable CAS caching.
- **Negative:** Plans targeting cross-bootstrap must honor `$WRIGHT_SYSROOT`
  when invoking `--sysroot` or `pkg-config`.
