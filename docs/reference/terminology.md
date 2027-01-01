# Terminology

Wright uses the Ship of Theseus metaphor: the ship keeps sailing while its parts are replaced.

## Core Terms

| Term | Definition |
|------|------------|
| **Plan** | A `plan.toml` build definition. Describes how to fetch, build, and produce one or more packages. |
| **Package** | A built `.wright.tar.zst` archive — the installable unit, stored under `packages_dir` with `.PKGINFO` metadata (ADR-0091). |
| **System** | The live machine under management, tracked in `wright.db`. |
| **Inventory** | The local stock of built package archives in `packages_dir`, scanned on demand — there is no separate catalogue database. Used for reuse, rollback, and audit. See [Local Part Inventory](local-inventory.md). |
| **Package set** | A standalone directory containing built `.wright.tar.zst` archives and a format-1 `manifest.json` pinning exact sizes and SHA-256 digests (`build --package --package-set` / `install --package-set` / `provision --package-set`). |
| **Output** | A named sub-package produced by a single plan. A plan can declare multiple outputs (e.g. `gcc` and `libstdc++` from one build). |
| **Target identifier** | The universal plan/output grammar accepted by commands that act on installed state: `plan` or `plan:*` addresses every installed output of a plan, `output` or `plan:output` addresses one output. A bare name that is also one of its plan's outputs resolves to the plan; a bare name shared with a different plan's output is rejected with the absolute forms to use. See [ADR-0034](../adr/0034-plan-output-namespaces-and-part-layout.md) and [ADR-0063](../adr/0063-bare-name-containment-resolution.md). |
| **Folio** | A `<name>.toml` manifest in a plan repository's `folios/` naming the plans that form a coherent system, plus `[[provide]]` external assumptions, `[[hook]]` post-provision/finalize scripts, and an optional `[boot]` contract. Referenced as `@name` by `wright provision` and `wright install`. See [Folio Manifest](folio-manifest.md). |
| **Assembly** | An informal grouping of plans (a directory of plan directories) processed together by `wright install` or `wright build`. |
| **Pack** | A removed `.wright.pack.tar` artifact that bundled a `pack.toml` manifest, the package archives it referenced, and an optional `overlay/` configuration tree. The format and the `wright pack` command were removed; the **folio** manifest takes its place. See [ADR-0015](../adr/0015-folio-manifest-replaces-pack.md). |
| **Provision** | The act of converging a target root from a folio manifest or from plan names, performed by `wright provision`. The target gets its own `wright.db`, plan tree, executors, and `/etc/wright/config.toml`. It is self-contained in package state; the `wright` executable is present only if a plan or hook installs it. |
| **Boot contract** | The optional `[boot]` section of a folio, persisted as `<root>/etc/wright/boot.toml`. Declares the kernel, initramfs, bootloader, and required paths that `wright provision` must verify before reporting success. |
| **Finalize hook** | A `[[hook]]` with `stage = "finalize"` that runs inside the target after installation. Used for bootloader installation, initramfs generation, and fstab writing. |
| **System manifest** | `<root>/var/lib/wright/system.toml`, written by `wright provision`. Records the resolved plan set with provenance, provided externals, boot contract, architecture, and wright version. Consumed by `wright image`. |
| **Image** | A read-only squashfs rootfs image and SHA-256 manifest exported by `wright image` from a provisioned root ([ADR-0071](../adr/0071-decouple-iso-media-assembly-from-wright-image.md)). Bootable media assembly (ISO/GRUB) belongs to downstream tooling. |
| **Overlay** | An optional `/-rooted` tree that used to ship inside a pack for base config like `/etc/hostname` and `/etc/fstab`. In the folio era, post-install config is handled by folio `[[hook]]` post-provision or finalize scripts instead. |

## Dependency Terms

| Term | Definition |
|------|------------|
| **`build_deps`** | Tools and headers needed during compilation. Mounted into the isolation environment at build time only. Not persisted in the installed registry. |
| **`link_deps`** | ABI-sensitive shared libraries linked by the built binary. Trigger reverse rebuilds when they change. Not persisted in the installed registry. |
| **`runtime_deps`** | Parts required for this part to function after installation. Declared per-output. Recorded in the installed registry as advisory facts; missing targets are surfaced by `wright doctor` but do not block install. |
| **`replaces`** | Names of parts this part supersedes. Used by `wright install`/`wright upgrade` to migrate references after a rename or split. |
| **`conflicts`** | Names of parts that cannot coexist with this part. Hard install-time constraint; install is rejected unless `--force`. |

## Dependency States

Each registered part is independently characterized by these three states.
A part can be `registered` without being `satisfied`, and `satisfied`
without being `runnable`. See
[Dependency DAG](../explanation/dependency-dag.md).

| State | Meaning |
|-------|---------|
| **registered** | The part exists in `wright.db` and its files are on disk. |
| **satisfied** | Every entry in the part's `runtime_deps` resolves to another registered part (directly or via `replaces`). |
| **runnable** | The part actually executes — every dynamic-loader request, dlopen target, and data file is present. |

## Origin Values

The `origin` field on an installed part records how it entered the system.

| Origin | Meaning |
|--------|---------|
| `dependency` | Pulled in automatically to satisfy another part's dependency. Eligible for orphan cleanup via `wright remove --cascade`. |
| `build` | Installed as part of a build wave by `wright install`. |
| `manual` | Explicitly requested by the user. Never auto-removable. |
| `external` | Declared as provided by the host system via `wright db provide`. Has no filesystem footprint; used to satisfy dependency checks during bootstrap. |

Origins follow a promotion hierarchy: `dependency < build < manual`. Wright
automatically promotes an origin when you explicitly install a part that was
previously pulled in at a lower tier.  `external` is managed exclusively via
`wright db provide` / `wright remove`.

## Execution Pipeline

Wright uses a flat delivery pipeline with a single stage engine for
user-defined build scripts ([ADR-0072](../adr/0072-flat-delivery-pipeline-and-seal-owned-slicing.md)).
See [Execution Hierarchy](../explanation/execution-hierarchy.md) for a full
discussion.

```text
Resolve ──▶ Fetch ──▶ Build ──▶ Package ──▶ Install
```

| Step | Subsystem / Owner | Responsibility |
|------|-------------------|----------------|
| **Resolve** | `wright-resolve` | Discover plans, expand dependencies, and compute topological build waves without mutating `wright.db`. |
| **Fetch** | `builder::fetch` (`Fetcher`) | Resolve source content addresses, fetch, verify checksums, and extract into `source/`. |
| **Build** | `builder::pipeline` (`Builder` / `Pipeline`) | Execute user-defined `[pipeline.<stage>]` stages (`prepare`, `configure`, `compile`, `check`, `staging`) inside sandboxes with real-directory stage layers and hash-chain checkpoints, producing `staging/`. |
| **Package** | `package` / `Mold` (`package::package_manifest`) | Slice `staging/` into `outputs/<name>/` per `[[output]]` and `[[discard]]` rules, FHS-validate, and pack `.wright.tar.zst` archives with `.PKGINFO`. |
| **Install** | `transaction` | Extract archives onto the target root, detect conflicts/shadows, commit to `wright.db` (with WAL crash recovery and permanent **History**), and run install hooks. |

- A **Delivery** is the complete lifecycle of a plan across all five steps.
  Commands like `wright install` orchestrate many deliveries across dependency
  boundaries.
- A **Stage** is a single user-defined script unit inside the build pipeline, declared
  in `plan.toml` under `[pipeline.<name>]` (with optional `pre_<stage>` and
  `post_<stage>` hooks). Plans may declare a custom stage order via
  `pipeline_order` or per-MVP-phase ordering. Stages support checkpoint-based
  resume: a completed stage is not re-run on retry unless `--force-stage` is
  used.

## Build Terms

| Term | Definition |
|------|------------|
| **MVP build** | A reduced first-pass **pipeline** run that excludes certain dependencies to break a cycle. Defined by `mvp.toml` alongside `plan.toml`. |
| **Full build** | The second pass after an MVP build; runs with all dependencies restored. |
| **Isolation** | A sandboxed environment for running forge stages. Levels: `none`, `relaxed`, `strict`. |
| **Sysroot** | Historical term from [ADR-0010](../adr/0010-pre-copied-sysroot-isolation.md); replaced by multi-lowerdir OverlayFS over host system directories ([ADR-0013](../adr/0013-multi-lowerdir-isolation.md)). |
| **Merged base** | The `base/` directory under a build root: a reflink/hard-link union of the extracted source and all completed stage layers, used to populate the next stage's `target/` working tree. Rebuilt from the surviving layers whenever `.base_manifest` disagrees with the checkpoints. See [ADR-0037](../adr/0037-real-directory-stage-trees.md). |
| **Source digest** | The content address of a plan's resolved sources: a hash over each source's own content (a `local` file's bytes, an `http` source's checksum, a `git` snapshot's pinned ref). The single source-derived input to every cache key — the charge marker, the build key, and the root of the forge stage hash chain. See [ADR-0054](../adr/0054-content-addressed-source-identity.md). |
| **Volatile plan** | A plan with a source whose content cannot be known before it is fetched (`git_metadata = true`, or an `http` `sha256 = "SKIP"` source not yet cached). A volatile plan is granted no reuse: charge always re-materializes, no checkpoint is honoured, and the CAS is neither read nor written. See [ADR-0054](../adr/0054-content-addressed-source-identity.md). |
| **Plan drift** | A deployed plan no longer matching the plan on disk — because `plan.toml` changed, or because a file the plan bundles (`[[sources]] type = "local"`) changed. Selection (`wright upgrade`) and reporting (`wright doctor`) both consider the whole plan, not just `plan.toml`. See [ADR-0055](../adr/0055-plan-drift-covers-bundled-sources.md). |
| **Cold build** | An explicit `--no-cache` invocation that transactionally purges the unverifiable source cache and the CAS, keeps verified pinned `http` inputs, re-fetches every unproven source, and denies every derived reuse for the selected build set. It never deletes `packages_dir` archives. See [ADR-0057](../adr/0057-transactional-cold-purge-and-trust-boundary.md). |

## Writing Guidance

- Say **plan** for build definitions, not "formula" or "recipe".
- Say **package** for built archives across CLI, configuration (`packages_dir`), archive metadata (`.PKGINFO`), database (`packages`), JSON outputs, and progress streams (`jsonl-v2`).
- Say **system** for the live machine being modified, not "host" or "target".
- Say **output** when referring to a specific named sub-package from a multi-output plan.
- Say **fetch**, **build**, **package**, **install**, and **provision** consistently across CLI, code, and documentation (ADR-0091).
