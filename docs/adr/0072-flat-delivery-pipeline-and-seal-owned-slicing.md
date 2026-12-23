---
id: ADR-0072
title: "Flat Delivery Pipeline and Seal-Owned Output Slicing"
status: accepted
date: 2026-12-23
scope: core/engine
superseded_by: null
negative_knowledge: true
---

# 0072. Flat Delivery Pipeline and Seal-Owned Output Slicing

- Status: Accepted
- Date: 2026-12-23
- Deciders: Core Engineering Team
- Consulted: Architecture Group
- Informed: Maintainers

---

## Context and Problem Statement

Wright historically modeled execution as a three-tier hierarchy where the macro
`Build` step nested an entire internal three-subsystem sub-pipeline inside
`Foundry::build`:

```text
Delivery:  Resolve -> Build -> Seal -> Deploy
                        |
                        +--> Charge (fetch -> verify -> extract)
                        +--> Forge  (prepare -> configure -> compile -> check -> staging)
                        +--> Mold   (slice staging/ -> outputs/)
```

Over time, the rest of the architecture evolved toward a flat model:

- Transaction previews (`ExecutionRange`, [ADR-0068](0068-compact-ledger-and-live-deck-cli.md))
  and the live progress deck (`PipelineNode`) already exposed `fetch`, `build`,
  `seal`, and `deploy` as peer steps.
- The Action DAG ([ADR-0048](0048-action-graph-scheduler-and-domain-storage.md))
  defined `Fetch`, `Build`, `Seal`, and `Deploy` as separate action atoms.

Keeping `Charge → Forge → Mold` fused inside `Foundry::build` caused persistent
structural friction:

1. **Split-brain mental model**: `ActionKind::Fetch` in `ActionScheduler` was a
   no-op stub while `ActionKind::Build` secretly ran source fetching, stage
   compilation, and output slicing.
2. **Short-circuit flags piercing a black box**: `Foundry::build_inner`
   accumulated `fetch_only`, `until_stage == "fetch" | "verify" | "extract"`,
   and `partial` early-return branches to bypass parts of the nested flow.
3. **Dual ownership of `Mold::slice`**: `Foundry::build` called `Mold::slice` at
   the end of compilation, and `seal::package_manifest` also called `Mold::slice`
   with a heuristic `need_slice` flag. Meanwhile `seal::package_outputs` packed
   `staging_dir` instead of `default_dir` for catch-all multi-outputs because
   `FoundryResult` did not preserve `default_dir`.
4. **Blocked concurrency**: Because `Fetch` was hidden inside `Build`, downstream
   packages could not materialize sources concurrently while upstream packages
   compiled and deployed.

## Decision Drivers

- **Single Flat Mental Model**: Align Action DAG, CLI progress, documentation,
  and physical code on one flat per-plan lifecycle.
- **Clear Single Ownership**: Each physical directory tree boundary has exactly
  one owner (`source/` ← Fetch, `staging/` ← Forge, `outputs/` + `.wright.tar.zst` ← Seal,
  live root ← Deploy).
- **KISS and Occam's Razor**: Eliminate nested orchestration wrappers, dead
  short-circuit branches, and stale-slice heuristics.
- **Preservation of Stage Cohesion**: Keep user-defined `[pipeline.<stage>]`
  execution, real-directory stage layers ([ADR-0037](0037-real-directory-stage-trees.md)),
  and source-rooted hash-chain checkpoints ([ADR-0054](0054-content-addressed-source-identity.md))
  cohesive inside `Forge`.

## Considered Options

- **Option 1: Flat Macro Pipeline with `Forge` as the Stage Engine and Seal-Owned `Mold` (Chosen)**
  - Flatten the per-plan lifecycle to `Resolve → Fetch → Build (Forge) → Seal (Mold + Pack) → Deploy`.
  - Split `Foundry` into two explicit, composable operations: `Foundry::fetch`
    (`Charge`) and `Foundry::forge` (`Forge`), removing `Foundry::build`,
    `BuildOptions`, and `FoundryResult`.
  - Move `Mold` into `seal::mold` so `Seal` is the sole owner of slicing
    `staging/` into `outputs/` and packing `.wright.tar.zst` archives.
  - Have `ActionPlanner` emit `Fetch(P) → Build(P) → Seal(P) → VerifyAbi(P) → Deploy(P) → CommitRegistry(P)`
    with cross-package edges `Deploy(A) → Build(B)`, allowing `Fetch(B)` to run
    concurrently with upstream builds.
- **Option 2: Fully Flattened Uniform Stage List (All Built-in and User Steps as One Stage Trait)**
  - Treat `fetch`, `verify`, `extract`, `prepare`, `configure`, `compile`,
    `check`, `staging`, `slice`, `seal`, and `deploy` as homogeneous nodes of a
    single stage runner.
- **Option 3: Retain Nested `Foundry::build` and Only Patch `Mold` Ownership**
  - Keep `Charge → Forge` nested inside `Foundry::build` while moving `Mold` to
    `Seal`.

## Decision Outcome

Chosen option: **Option 1: Flat Macro Pipeline with `Forge` as the Stage Engine and Seal-Owned `Mold`**.

### Physical Step Boundaries

| Step | Input → Output | Owner | Concurrency / Isolation |
| :--- | :--- | :--- | :--- |
| **Fetch** | `plan.toml` + `source_dir/` → `build_root/source/` + `SourceDigest` | `Foundry::fetch` (`foundry::charge`) | Network semaphore; no sandbox; no cross-package dep |
| **Build (Forge)** | `build_root/source/` + `SourceDigest` → `build_root/staging/` | `Foundry::forge` (`foundry::forge`) | CPU/configure locks; sandbox + stage layers + hash-chain checkpoint |
| **Seal** | `build_root/staging/` → `build_root/outputs/` → `parts_dir/*.wright.tar.zst` | `seal::package_manifest` (`seal::mold`) | Hard-link slicing + FHS validation + Zstd archive creation |
| **Deploy** | `parts_dir/*.wright.tar.zst` → live `root_dir` + `wright.db` | `transaction` | Exclusive live-root write mutex + transactional rollback |

### Key Implementation Changes

1. `Foundry::build`, `BuildOptions`, and `FoundryResult` are removed. Callers
   compose `Foundry::fetch` (`FetchOptions → ChargeResult`) and `Foundry::forge`
   (`ForgeOptions → ForgeResult`) explicitly.
2. `foundry/mold.rs` moves to `seal/mold.rs`. `seal::package_manifest` always
   slices freshly from `staging/` via hard links and packs catch-all multi-output
   parts from `MoldResult::default_dir`, removing the `need_slice` heuristic.
3. `ActionPlanner` emits explicit `ActionKind::Fetch` nodes with no cross-package
   prerequisites, and `ActionScheduler` executes `Fetch`, `Build`, `Seal`, and
   `Deploy` directly, passing `ChargeResult` from `Fetch` to `Build`.

### Positive Consequences

- **One Unified Model**: CLI previews, live progress deck, Action DAG, and
  engine code all share the exact same flat `Fetch → Build → Seal → Deploy`
  vocabulary.
- **True Fetch/Build Overlap**: Downstream `Fetch` nodes in the Action DAG run
  immediately without waiting for upstream `Deploy` nodes.
- **Zero Dual-Ownership Bugs**: `Forge` stops cleanly at `staging/`; `Seal`
  always slices `staging/` cleanly into `outputs/` before packing.
- **Simpler Control Flow**: `--fetch-only` and `--until-stage fetch|verify|extract`
  simply stop after `Foundry::fetch` instead of tunneling early-exit flags into
  a monolithic build function.

### Negative Consequences

- **Explicit Composition at Call Sites**: Callers that want both fetch and forge
  invoke two methods (`foundry.fetch` then `foundry.forge`) rather than one.
  This is intentional and makes the `SourceDigest` handoff explicit.
- **Breaking Internal API Change**: Integration tests and internal callers
  migrated from `Foundry::build` / `foundry::mold` to `Foundry::fetch` +
  `Foundry::forge` / `seal::mold`.

## Rejected Alternatives & Negative Knowledge

### Why Fully Flattened Uniform Stages (Option 2) Were Discarded

Built-in lifecycle steps and user-defined forge stages have fundamentally
different execution substrates: `Fetch` requires network pooling and content
addressing without a sandbox; `Forge` stages share a real-directory layer tree
([ADR-0037](0037-real-directory-stage-trees.md)), sandbox mounts, and a chained
checkpoint file rooted in `SourceDigest`; `Deploy` requires an exclusive live-root
lock and SQLite transaction. Forcing all of them behind a single uniform `Stage`
abstraction would leak heterogeneous concerns into every implementation and
recreate the over-fragmentation rejected in
[ADR-0048](0048-action-graph-scheduler-and-domain-storage.md).

### Why Retaining Nested `Foundry::build` (Option 3) Was Discarded

Moving only `Mold` while leaving `Charge` nested inside `Foundry::build` would
preserve the split-brain between `ActionKind::Fetch` and `ActionKind::Build`,
keep `fetch_only` tunneling flags in `Foundry`, and continue blocking
point-to-point Fetch/Build concurrency in the Action DAG.
