# Architecture Decision Records

| ADR | Decision | Status |
|-----|----------|--------|
| [ADR-0001](0001-record-architecture-decisions.md) | Record architecture decisions | Accepted |
| [ADR-0002](0002-wave-by-wave-install.md) | Wave-by-wave install instead of one big install | Accepted |
| [ADR-0003](0003-default-resolution-policy.md) | Default resolution policy for install | Superseded by ADR-0046 |
| [ADR-0004](0004-no-magic-behavior.md) | No implicit magic behavior | Accepted |
| [ADR-0005](0005-two-database-design.md) | Two-database design (installed + archive) | Superseded by ADR-0030 |
| [ADR-0006](0006-mvp-two-pass-build.md) | MVP two-pass build for dependency cycles | Accepted |
| [ADR-0007](0007-usrmerge-and-sbin-merge.md) | usrmerge and sbin merged into bin | Accepted |
| [ADR-0008](0008-no-dev-splitting.md) | No -dev splitting for personal distributions | Accepted |
| [ADR-0009](0009-separate-plan-output-dependencies.md) | Separate plan-level and output-level dependencies | Accepted |
| [ADR-0010](0010-pre-copied-sysroot-isolation.md) | Pre-copied read-only sysroot instead of OverlayFS | Superseded by ADR-0012 |
| [ADR-0011](0011-plan-name-only-dep-all-outputs.md) | Plan-name-only dependency references resolve to all outputs | Accepted |
| [ADR-0012](0012-overlayfs-per-task-upper.md) | OverlayFS with per-task writable upper layers | Superseded by ADR-0013 |
| [ADR-0013](0013-multi-lowerdir-isolation.md) | Multi-lowerdir OverlayFS isolation | Accepted |
| [ADR-0014](0014-launch-and-pack-format.md) | `wright launch` and the pack format | Superseded by ADR-0015 |
| [ADR-0015](0015-folio-manifest-replaces-pack.md) | Folio manifest replaces pack format | Accepted (format details superseded by ADR-0031; location amended by ADR-0067) |
| [ADR-0016](0016-advisory-runtime-dependencies.md) | Runtime dependencies are advisory, not enforced | Accepted |
| [ADR-0017](0017-plan-source-single-dep-truth.md) | Plan source as single dep truth + ELF lint | Accepted |
| [ADR-0018](0018-unified-cli-porcelain-plumbing.md) | Unified CLI with porcelain–plumbing separation and convergent file layout | Accepted (file layout superseded by ADR-0020; surface consolidated by ADR-0069, ADR-0070) |
| [ADR-0019](0019-cas-delivery-recovery.md) | Two-layer CAS + WAL recovery for delivery | Accepted |
| [ADR-0020](0020-merge-cli-and-commands-directories.md) | Merge `src/cli/` and `src/commands/` into a single directory | Accepted |
| [ADR-0021](0021-cargo-style-span-driven-output.md) | Cargo-style span-driven CLI output (+ companion correctness fixes) | Accepted (superseded in presentation by ADR-0068) |
| [ADR-0022](0022-git-fetch-via-libgit2-no-system-git.md) | Git source fetching via libgit2, never the system `git` | Superseded by ADR-0035 |
| [ADR-0023](0023-parts-as-maintenance-ledger.md) | Parts are maintenance-ledger artifacts, not distribution products | Superseded by ADR-0089 |
| [ADR-0024](0024-workdir-source-names-are-original-basenames.md) | Work-directory source names are original basenames | Accepted |
| [ADR-0025](0025-incremental-cargo-workspace.md) | Incremental Cargo workspace with stable internal crate boundaries | Accepted |
| [ADR-0026](0026-workspace-crate-boundaries.md) | Workspace boundaries for CLI, engine, state, part, plan, and model | Superseded by ADR-0029 |
| [ADR-0027](0027-isolation-fails-closed.md) | Isolation fails closed | Accepted |
| [ADR-0028](0028-single-threaded-isolation-helper.md) | Namespace setup runs in a single-threaded helper process | Accepted |
| [ADR-0029](0029-engine-owned-boundary-mapping.md) | Engine-owned mapping between sibling workspace crates | Superseded by ADR-0048 |
| [ADR-0030](0030-single-database.md) | Single database for system state | Accepted |
| [ADR-0031](0031-folio-manifest-amendments.md) | Folio manifest amendments (hooks, `<name>.toml`, no `[config]`/`arch`) | Accepted (`post-launch` renamed to `post-provision` by ADR-0091) |
| [ADR-0032](0032-cli-surface-consistency.md) | CLI surface consistency conventions | Accepted (refined by ADR-0040, ADR-0069) |
| [ADR-0033](0033-plan-source-snapshots.md) | Plan-source snapshots in parts and the registry | Accepted (persistence amended by ADR-0041) |
| [ADR-0034](0034-plan-output-namespaces-and-part-layout.md) | Plan/output namespaces and plan-qualified part layout | Accepted (bare-name containment refined by ADR-0063) |
| [ADR-0035](0035-git-fetch-via-gitoxide.md) | Git source fetching via gitoxide (gix) | Accepted |
| [ADR-0036](0036-merged-base-stage-overlays.md) | Merged-base stage layers with sandbox-mounted stage overlays | Superseded by ADR-0037 |
| [ADR-0037](0037-real-directory-stage-trees.md) | Real directory stage working trees instead of stage overlays | Accepted |
| [ADR-0038](0038-git-source-snapshots.md) | Git sources cached as tree snapshots | Accepted |
| [ADR-0039](0039-batch-failure-settlement.md) | Batch failure settlement instead of fail-fast | Accepted |
| [ADR-0040](0040-clean-prune-consolidation-and-fresh-flag.md) | Consolidate maintenance deletion into `clean`; rename the from-scratch forge flag to `--fresh` | Accepted |
| [ADR-0041](0041-file-backed-ledger.md) | File-backed ledger: build records, snapshot files, and `.BUILDINFO` | Accepted |
| [ADR-0042](0042-single-writer-actor-rusqlite.md) | Single-Writer Actor and Concurrent Readers via rusqlite (replacing sqlx) | Accepted |
| [ADR-0043](0043-registry-as-derived-index-and-maintenance-surface.md) | Registry as a derived index: snapshot, rebuild, reclaim, and drift audit | Accepted (CLI surface refined by ADR-0069) |
| [ADR-0044](0044-command-privilege-classes-and-read-only-query-path.md) | Command privilege classes (Read/Local/System) and a genuinely read-only query path | Accepted (enforced cleanly by ADR-0069) |
| [ADR-0045](0045-deterministic-abi-extraction-and-rebuild-inhibition.md) | Deterministic ABI extraction and reverse rebuild inhibition | Accepted |
| [ADR-0046](0046-scoped-dependency-resolution-and-update-containment.md) | Scoped dependency resolution and update containment | Accepted |
| [ADR-0047](0047-bidirectional-subgraph-expansion-and-blast-radius-control.md) | Bidirectional subgraph expansion and blast radius control | Accepted |
| [ADR-0048](0048-action-graph-scheduler-and-domain-storage.md) | Action graph scheduler and domain-centric storage architecture | Accepted |
| [ADR-0049](0049-plan-output-evolution-and-atomic-retirement.md) | Plan output evolution, automated retirement, and resilient storage transactions | Accepted |
| [ADR-0050](0050-diagnostic-artifact-accessibility-and-permission-boundaries.md) | Diagnostic artifact accessibility, explicit permission boundaries, and umask immunity | Accepted |
| [ADR-0051](0051-directory-topology-preservation-in-stage-layers.md) | Directory topology preservation and first-class directory lifecycle in stage layers | Accepted |
| [ADR-0052](0052-compilation-pipeline-optimization-and-dependency-slimming.md) | Compilation pipeline optimization and dependency slimming | Accepted |
| [ADR-0053](0053-payload-permission-canonicalization-and-triple-defense-umask-immunity.md) | Payload permission canonicalization, deployment healing, and triple-defense umask immunity | Accepted |
| [ADR-0054](0054-content-addressed-source-identity.md) | Content-addressed source identity for every cache key | Accepted |
| [ADR-0055](0055-plan-drift-covers-bundled-sources.md) | Plan drift covers the whole plan, not just plan.toml | Accepted |
| [ADR-0056](0056-explicit-cold-builds.md) | Explicit cold builds: `--no-cache` purges shared caches and denies every reuse decision | Superseded by ADR-0057 |
| [ADR-0057](0057-transactional-cold-purge-and-trust-boundary.md) | Transactional cold purge: cache trust boundary, atomic cleanup, exact accounting | Accepted |
| [ADR-0058](0058-fine-grained-consumer-abi-intersection-and-gnu-symbol-versioning.md) | Fine-grained consumer ABI intersection and GNU symbol versioning | Accepted |
| [ADR-0059](0059-width-safe-single-line-terminal-output.md) | Width-safe single-line terminal output and diagnostic panels | Superseded by ADR-0061 |
| [ADR-0060](0060-typed-diagnostics-and-single-fatal-error-boundary.md) | Typed diagnostics and a single fatal-error boundary | Accepted (visual layout refined by ADR-0068) |
| [ADR-0061](0061-three-phase-pipeline-viewport-and-gutterless-diagnostics.md) | Three-phase pipeline viewport, causal resolution table, and gutterless diagnostics | Superseded by ADR-0068 |
| [ADR-0062](0062-install-route-column-in-resolution-table.md) | Install-route column in the resolution table | Superseded by ADR-0068 |
| [ADR-0063](0063-bare-name-containment-resolution.md) | Bare names that name a plan's own output resolve to the plan | Accepted |
| [ADR-0064](0064-system-closure-boot-contract-and-image-output.md) | System closure: rooted target state, boot contracts, and image output | Accepted (ISO output superseded by ADR-0071; `launch` renamed to `provision` by ADR-0091) |
| [ADR-0065](0065-strict-install-upgrade-boundary-and-rdeps-opt-out.md) | Strict command boundary between `install` and `upgrade`, and explicit `--no-rdeps` | Accepted |
| [ADR-0066](0066-scalable-plan-repository-architecture.md) | Scalable plan repository architecture (flat identity, sharded layout, and tier policy) | Accepted |
| [ADR-0067](0067-folios-live-in-plan-repositories.md) | Folios live in plan repositories | Accepted |
| [ADR-0068](0068-compact-ledger-and-live-deck-cli.md) | Compact dual-axis CLI: flat preview, append-only ledger, and live deck | Accepted |
| [ADR-0069](0069-atomic-orthogonal-cli-surface.md) | Atomic orthogonal 12-command CLI surface and strict privilege separation | Accepted (extended to 13 commands by ADR-0070; ISO removed from `image` by ADR-0071; refined to 14 commands and unified `package` vocabulary by ADR-0091) |
| [ADR-0070](0070-declarative-plan-repositories-and-sync.md) | Declarative plan repositories (`[[repos]]`) and pure-Rust `wright sync` | Accepted |
| [ADR-0071](0071-decouple-iso-media-assembly-from-wright-image.md) | Decouple ISO media assembly from `wright image` | Accepted |
| [ADR-0072](0072-flat-delivery-pipeline-and-seal-owned-slicing.md) | Flat delivery pipeline and seal-owned output slicing | Accepted (terminology unified around `build`/`package`/`install` by ADR-0091) |
| [ADR-0073](0073-configuration-layout-and-drop-in-directories.md) | Configuration directory layout (`config.toml`, `conf.d/`, and `repos.d/`) | Accepted (XDG and `./wright.toml` layers removed by ADR-0075) |
| [ADR-0074](0074-http-downloads-via-netune.md) | HTTP source downloads via `netune` (async streaming, proxy/NO_PROXY, connection reuse) | Accepted |
| [ADR-0075](0075-single-system-configuration-root.md) | Single system configuration root (`/etc/wright/`) and UID-independent defaults | Accepted |
| [ADR-0076](0076-isolated-sysroot-build-env-and-offline-launch.md) | Isolated build sysroots, declarative `[build.env]`, and offline prebuilt `launch` | Accepted (offline `--prebuilt` replaced by verified `provision --package-set` in ADR-0091) |
| [ADR-0077](0077-cross-root-target-sysroot.md) | Cross-root target sysroot (`--cross-sysroot` and `--target-sysroot`) | Accepted |
| [ADR-0078](0078-release-epoch.md) | One release epoch for sources, parts and images | Accepted |
| [ADR-0079](0079-transactional-repository-sync.md) | Validate repository snapshots before atomic activation | Accepted |
| [ADR-0080](0080-strict-repository-lint.md) | Strict repository lint and machine-readable diagnostics | Accepted |
| [ADR-0081](0081-atomic-file-replacement.md) | Keep live paths available during file replacement | Accepted |
| [ADR-0082](0082-managed-diagnostic-permissions.md) | Limit diagnostic permission changes to managed directories | Accepted |
| [ADR-0083](0083-private-sandbox-devices.md) | Give isolated stages a private device directory | Accepted |
| [ADR-0084](0084-pinned-binary-repositories.md) | Deploy binary packages from a pinned release | Accepted |
| [ADR-0085](0085-system-upgrade-recovery.md) | Resume pinned system upgrades at a package boundary | Accepted |
| [ADR-0086](0086-counted-uki-upgrades.md) | Retain one boot generation across counted UKI upgrades | Accepted |
| [ADR-0087](0087-signed-git-sync-and-transport-policy.md) | Default-encrypted Git sync with native Ed25519 SSHSIG commit verification | Accepted |
| [ADR-0088](0088-tuf-binary-channels-and-trust-roots.md) | TUF-inspired Ed25519 trust roots, signed binary channels, and anti-rollback state | Accepted |
| [ADR-0089](0089-repository-and-delivery.md) | Keep repository identity across build locations and targets | Accepted |
| [ADR-0090](0090-remote-repo-paths-seeded-transitions-and-diagnostics.md) | Separate managed remote plan paths, seeded launch transitions, and read-only sync diagnostics | Accepted |
| [ADR-0091](0091-wright-6-unified-package-model-and-protocols.md) | Wright 6.0: Unified package model, verified package-set provisioning, and versioned protocols | Accepted |
