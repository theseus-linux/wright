# Execution Hierarchy

Wright uses a flat delivery pipeline with a single cohesive stage engine for
user-defined build scripts ([ADR-0072](../adr/0072-flat-delivery-pipeline-and-seal-owned-slicing.md)).

## Flat Delivery Pipeline

Every plan that participates in a `wright install` moves through five peer steps:

```text
Resolve ──▶ Fetch ──▶ Build (Forge) ──▶ Seal (Mold + Pack) ──▶ Deploy
```

Each step owns a single physical tree boundary and has one clear responsibility:

| Step | Input → Output | What happens | Code home |
|------|----------------|--------------|-----------|
| **Resolve** | Targets + `plan.toml` → execution plan / Action DAG | Discover plans, expand dependencies, compute waves / DAG edges | `crates/wright-resolve/`, `crates/wright-scheduler/` |
| **Fetch** (`Charge`) | `plan.toml` + `source_dir/` → `build_root/source/` + `SourceDigest` | Resolve source content addresses, fetch, verify checksums, extract | `crates/wright-actions/src/foundry/charge/`, `Foundry::fetch` |
| **Build** (`Forge`) | `build_root/source/` + `SourceDigest` → `build_root/staging/` | Run user-defined `[pipeline.<stage>]` scripts inside sandboxes with stage layers and hash-chain checkpoints | `crates/wright-actions/src/foundry/forge/`, `Foundry::forge` |
| **Seal** (`Mold` + Pack) | `build_root/staging/` → `build_root/outputs/` → `parts_dir/*.wright.tar.zst` | Slice `staging/` per `[[output]]` / `[[discard]]` rules, FHS-validate, write `.wright.tar.zst` archives | `crates/wright-actions/src/seal/`, `seal::package_manifest` |
| **Deploy** | `parts_dir/*.wright.tar.zst` → live `root_dir` + `wright.db` | Extract archive, detect conflicts/shadows, copy files atomically, commit registry, run hooks | `crates/wright-actions/src/transaction/` |

Why this split?

- **Built-in vs user-defined substrates**: `Fetch`, `Seal`, and `Deploy` are
  built-in Rust operations with distinct concurrency models (network pool,
  hard-link/compression I/O, exclusive root write lock). Only `Build` (`Forge`)
  executes user-defined shell stages inside sandboxes with real-directory stage
  layers and source-rooted checkpoints.
- **Single ownership of slicing**: `Forge` stops strictly at `staging/`.
  `Seal` exclusively owns `Mold::slice` (`staging/` → `outputs/<name>/`) and
  archive creation, so `outputs/` can never drift from `staging/` or from edited
  `[[output]]` rules.
- **Fetch/Build concurrency**: In the Action DAG ([ADR-0048](../adr/0048-action-graph-scheduler-and-domain-storage.md)),
  cross-package dependencies connect `Deploy(A) → Build(B)` rather than blocking
  `Fetch(B)`, allowing downstream sources to materialize while upstream packages
  compile.

## Forge Stages (Inside Build)

Inside the **Build** step, `Forge` executes the plan's user-defined stages in
order (`prepare → configure → compile → check → staging`, or a custom
`pipeline_order`).

Each forge stage declared in `plan.toml` can specify:

| Field | Purpose |
|-------|---------|
| `script` | Shell commands to execute |
| `executor` | Which executor runs it (defaults to `bash`) |
| `isolation` | Sandbox level: `none`, `relaxed`, or `strict` |
| `env` | Per-stage environment variables |

Stages support hooks: `pre_<stage>` runs before the stage script, and
`post_<stage>` runs after. Both hooks live in the same `[pipeline]` namespace.

`Forge` uses **real-directory stage layers** ([ADR-0037](../adr/0037-real-directory-stage-trees.md))
and **hash-chain checkpoints** rooted in the `SourceDigest` returned by `Fetch`
([ADR-0054](../adr/0054-content-addressed-source-identity.md)). Checkpoint state
is stored in `.wright-checkpoint.json` in the build root.

## Relationship to CLI Commands

| Command | Steps engaged |
|---------|---------------|
| `wright build --fetch-only` | Resolve + Fetch (`Foundry::fetch`) |
| `wright build` | Resolve + Fetch + Build (`Foundry::fetch` → `Foundry::forge`) |
| `wright build --seal` | Resolve + Fetch + Build + Seal (`seal::package_manifest`) |
| `wright install --no-build` / `wright install <archive>` | Deploy (from existing archive) |
| `wright install` | Full Delivery (`Resolve → Fetch → Build → Seal → Deploy`) |
| `wright launch` | Full Delivery on a fresh root |
| `wright image` | Packaging a launched root (no build or deploy) |
