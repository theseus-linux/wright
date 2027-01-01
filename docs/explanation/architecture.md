# Architecture

Wright is a single CLI binary backed by a modular Cargo workspace. The
workspace separates stable domain semantics from task scheduling and physical action
execution without exposing additional commands to users. See
[ADR-0025](../adr/0025-incremental-cargo-workspace.md) and
[ADR-0048](../adr/0048-action-graph-scheduler-and-domain-storage.md).

## Roles

| CLI surface | Role |
|-------------|------|
| `wright sync` | synchronize declarative remote plan repositories (`[[repos]]`) |
| `wright build` | build plan outputs and (with `--package`) maintain archives in `packages_dir` or export a `--package-set` |
| `wright install`, `wright upgrade`, `wright remove`, `wright provision`, `wright db` | apply packages or maintain the registry on a target root |
| `wright image` | export a provisioned root as a read-only squashfs rootfs image and manifest |

## Data Flow

```mermaid
flowchart LR
    Plan["plan.toml"] --> Resolve["wright-resolve"]
    Resolve --> Waves["Build Waves"]
    Waves --> Fetch["wright-actions (Fetch)"]
    Fetch --> Build["wright-actions (Build / Forge)"]
    Build --> Staging["staging/"]
    Staging --> Package["wright-actions (Package)"]
    Package --> Archive[".wright.tar.zst"]
    Archive --> Install["wright-actions (Install)"]
```

`wright install` and `wright provision` are source-first convergence operations. They
resolve requested plans into a Package DAG and topological build waves, then
execute `Fetch → Build → Package → Install` concurrently per wave before committing
state.

## Internal Layers (ADR-0048)

```text
Layer 5: CLI (wright)
Layer 4: Application Actions (wright-actions)
Layer 3: Planning & Resolution (wright-resolve)
Layer 2: Infrastructure & Storage (wright-registry, wright-cache, wright-ledger,
                                  wright-lock, wright-sandbox, wright-config,
                                  wright-package, wright-plan)
Layer 1: Shared Values (wright-model)
```

`wright-resolve` produces the Package DAG and topological build waves.
`wright-actions` sits above it and owns the command use cases that drive
`Fetch → Build → Package → Install`.

- **`cli`**: Subcommand argument definitions and terminal rendering.
- **`wright-resolve`**: Pure-computation Package DAG solver, cycle breaking, and dependency closure expansion.
- **`wright-actions`**: Command workflows and physical execution (Foundry fetch/forge, Mold/Package archives, and live-system install transactions).
- **`wright-sandbox`**: Low-level Linux container mechanics (Mount/PID/User namespaces, OverlayFS, and resource cgroups).
- **`wright-registry`**: SQLite relational index of deployed parts, files, and dependencies (`InstalledDb`, `RegistryQuery`).
- **`wright-cache`**: Build artifact reuse cache (`BuildCache`) for zero-second compilation bypass.
- **`wright-ledger`**: Immutable append-only audit logs (`builds.jsonl`) and plan source snapshots.
- **`wright-lock`**: Advisory cross-process POSIX file locks.
- **`wright-config`**: Configuration schemas and loaders (`GlobalConfig`).
- **`wright-package`**: Archive and folio formats, compression, local stores, FHS validation, and ELF/ABI inspection.
- **`wright-plan`**: Manifest parsing, validation, discovery, and metadata expansion.
- **`wright-model`**: Dependency-free shared domain values (versions, stages, and identifiers).

## Responsibilities

### Build-side commands

- `wright build` fetches sources, executes sandboxed build stages to produce `staging/`, and with `--package` slices `staging/` into `outputs/`, validates FHS rules, and writes `.wright.tar.zst` archives to `packages_dir` (or to a standalone `--package-set` directory with `manifest.json`).
- `wright info --deps` / `--rdeps` inspects dependency and rebuild scope.

### `wright`

- resolve local part names by scanning `packages_dir` and reading `.PKGINFO`
- deploy and upgrade archives transactionally
- remove parts and cascade orphan cleanup
- verify and inspect the live system
- run `install` as the high-level convergence operation:
  resolve targets, compute build waves, and execute `Fetch → Build → Package → Install`
- run `provision` to fill a fresh target root from plans or folios, sharing
  the install transaction code with the live-system commands

## Shared State

The deployed registry (`wright.db`) records facts about deployed parts —
what they declare, not what is enforced. Runtime dependencies are advisory;
`registered`, `satisfied`, and `runnable` are independent states queried by
different commands. See
[ADR-0016](../adr/0016-advisory-runtime-dependencies.md).

Detailed database schemas and their roles are documented in [Database Design](../reference/database-design.md).

| Artifact | Written by | Read by |
|----------|-----------|---------|
| `plan.toml` | user | `wright build`, `wright info`, `wright install`, `wright lint` |
| `staging/` | `wright build` (Forge) | `wright build --package` / `wright install` (Package), user inspection |
| `outputs/` | `wright build --package` / `wright install` (Package / Mold) | package archiver |
| `.wright.tar.zst` | `wright build --package`, `wright install` (Package) | `wright install`, `wright upgrade`, `wright db repair` |
| `store/<hash>-<name>.part` | `wright install` (post-package) | `wright install` (pre-build cache check) |
| `wright.db` | `wright` | `wright list`, `wright info`, `wright doctor`, `wright install` |
| `system.toml` | `wright provision` | `wright image`, user inspection |
| image manifest | `wright image` | user inspection, release verification |

For recovery from interrupted deliveries, see [Delivery Recovery](delivery-recovery.md).
For build sandboxing, see [Isolation Model](isolation-model.md).
