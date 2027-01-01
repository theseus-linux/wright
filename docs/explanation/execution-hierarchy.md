# Execution Hierarchy

Wright uses a flat delivery pipeline with a single cohesive stage engine for
user-defined build scripts ([ADR-0072](../adr/0072-flat-delivery-pipeline-and-seal-owned-slicing.md)).

## Flat Delivery Pipeline

Every plan that participates in a `wright install` moves through five peer steps:

```text
Resolve ──▶ Fetch ──▶ Build ──▶ Package ──▶ Install
```

Each step owns a single physical tree boundary and has one clear responsibility:

| Step | Input → Output | What happens | Code home |
|------|----------------|--------------|-----------|
| **Resolve** | Targets + `plan.toml` → execution plan (waves) | Discover plans, expand dependencies, compute topological waves | `crates/wright-resolve/` |
| **Fetch** | `plan.toml` + `source_dir/` → `build_root/source/` + `SourceDigest` | Resolve source content addresses, fetch, verify checksums, extract | `crates/wright-actions/src/builder/fetch/`, `Builder::fetch` |
| **Build** | `build_root/source/` + `SourceDigest` → `build_root/staging/` | Run user-defined `[pipeline.<stage>]` scripts inside sandboxes with stage layers and hash-chain checkpoints | `crates/wright-actions/src/builder/pipeline/`, `Builder::forge` |
| **Package** | `build_root/staging/` → `build_root/outputs/` → `packages_dir/*.wright.tar.zst` | Slice `staging/` per `[[output]]` / `[[discard]]` rules, FHS-validate, write `.wright.tar.zst` archives with `.PKGINFO` | `crates/wright-actions/src/package/`, `package::package_manifest` |
| **Install** | `packages_dir/*.wright.tar.zst` → live `root_dir` + `wright.db` | Extract archive, detect conflicts/shadows, copy files atomically, commit registry, run hooks | `crates/wright-actions/src/transaction/` |

Why this split?

- **Built-in vs user-defined substrates**: `Fetch`, `Package`, and `Install` are
  built-in Rust operations with distinct concurrency models (network pool,
  hard-link/compression I/O, exclusive root write lock). Only `Build`
  executes user-defined shell stages inside sandboxes with real-directory stage
  layers and source-rooted checkpoints.
- **Single ownership of slicing**: `Build` stops strictly at `staging/`.
  `Package` exclusively owns `Mold::slice` (`staging/` → `outputs/<name>/`) and
  archive creation, so `outputs/` can never drift from `staging/` or from edited
  `[[output]]` rules.
- **Explicit Fetch boundary**: `Fetch` (`Builder::fetch`) materializes and
  verifies sources into `build_root/source/` and returns a content-addressed
  `SourceDigest` before `Build` (`Builder::forge`) begins, so network I/O is
  cleanly separated from sandboxed stage execution.

## Pipeline Stages (Inside Build)

Inside the **Build** step, `Pipeline` executes the plan's user-defined stages in
order (`prepare → configure → compile → check → staging`, or a custom
`pipeline_order`).

Each stage declared in `plan.toml` can specify:

| Field | Purpose |
|-------|---------|
| `script` | Shell commands to execute |
| `executor` | Which executor runs it (defaults to `bash`) |
| `isolation` | Sandbox level: `none`, `relaxed`, or `strict` |
| `env` | Per-stage environment variables |

Stages support hooks: `pre_<stage>` runs before the stage script, and
`post_<stage>` runs after. Both hooks live in the same `[pipeline]` namespace.

`Pipeline` uses **real-directory stage layers** ([ADR-0037](../adr/0037-real-directory-stage-trees.md))
and **hash-chain checkpoints** rooted in the `SourceDigest` returned by `Fetch`
([ADR-0054](../adr/0054-content-addressed-source-identity.md)). Checkpoint state
is stored in `.wright-checkpoint.json` in the build root.

## Relationship to CLI Commands

| Command | Steps engaged |
|---------|---------------|
| `wright build --fetch` | Resolve + Fetch (`Builder::fetch`) |
| `wright build` | Resolve + Fetch + Build (`Builder::fetch` → `Builder::forge`) |
| `wright build --package` | Resolve + Fetch + Build + Package (`package::package_manifest`) |
| `wright install --package-set` / `--no-build` / `<archive>` | Install (from verified package set or existing archive) |
| `wright install` | Full Delivery (`Resolve → Fetch → Build → Package → Install`) |
| `wright provision` | Full Delivery on a fresh root |
| `wright image` | Exporting a provisioned root (no build or install) |
