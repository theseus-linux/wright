# `wright install` Design

## Purpose

`wright install` is not just a thin wrapper around `wright build --package` and direct archive installation.
It is Wright's high-level convergence command: given plan names or plan paths,
it moves the live system toward the state described by the current plan tree.

The lower-level modes remain important:

- `wright build --package` builds staging directories and packages archives from plans (optionally into an exact `--package-set` directory).
- `wright install --package-set <DIR>`, `wright install --no-build`, or `wright install <archive.wright.tar.zst>` installs pre-built archives directly to the live system.

`wright install` exists because day-to-day maintenance usually wants one higher
level policy:

- start from plans, not from archive filenames
- reuse local archives when they are already valid
- add missing dependency plans when they are required
- install new targets in dependency waves so later work sees the updated system
- reject outdated already-installed targets and direct operators to `wright upgrade` ([ADR-0065](../adr/0065-strict-install-upgrade-boundary-and-rdeps-opt-out.md))

That policy is opinionated by design. The command is meant to feel "smart"
without becoming magical.

## Command Contract

`wright install <TARGET...>` accepts:

- plan names
- plan directories
- targets from stdin when not attached to a TTY

Its job is to converge those requested targets onto the live system by:

1. resolving the requested plans
2. expanding the necessary dependency build set
3. creating a dependency-ordered execution plan
4. building each dependency wave
5. installing each completed wave before moving to the next one

This is a source-first workflow. The user asks for desired parts,
not for a precomputed archive list.

## Smart Defaults

The current implementation encodes a small default policy rather than asking
the user to assemble dependency expansion by hand on every run.

### Default Resolution Policy

When the user does not pass explicit dependency flags, `wright install`
resolves its build set across build, link, and runtime dependencies for
missing plans, while keeping a strict boundary with `wright upgrade`
([ADR-0065](../adr/0065-strict-install-upgrade-boundary-and-rdeps-opt-out.md)):

- explicit targets that are missing are installed; already-installed up-to-date targets are skipped; already-installed outdated targets are rejected with a hint to run `wright upgrade` (unless `--force` is passed)
- missing dependencies are expanded across build, link, and runtime edges
- reverse dependent expansion is disabled by default (`wright upgrade` owns reverse-dependency cascades)
- depth is unlimited for the default dependency traversal

This default is deliberate.

Adding missing dependency plans is the minimum useful "smart" behavior for a
source-first install command, while keeping upgrades and reverse-dependency
rebuilds under `wright upgrade` prevents an install from silently mutating
unrelated installed software.

### Parts-Dir Is Inventory, Not a Build Cache

`wright install` does not use the mere existence of an archive in `packages_dir`
to skip work.

- `packages_dir` is the hand-off between package and install, and the inventory that
  direct archive deploys and `wright db repair` consult. It is not consulted to decide
  whether to build.
- Reuse of prior work lives in two content-addressed layers only: the charge
  marker (`SourceDigest` over the resolved sources) and the CAS (the plan's
  closure fingerprint). `--no-cache` disables both.
- If a dependency part is missing or outdated and a plan exists for it, Wright
  builds it.

This makes `install` neither purely build-first nor purely install-first. It is a
coordinated plan-to-system command.

### Separate Rebuild Controls

`wright install` exposes three independent controls, each with one job:

| Flag | Workspace | Source cache | CAS store | Redeploys up-to-date plans |
|------|-----------|--------------|-----------|-----------------------------|
| `-c`, `--fresh` | wiped | reused | reused | no |
| `-f`, `--force` | wiped | reused | bypassed | yes |
| `--no-cache` | wiped | **purged (verified pinned kept)** | **purged** | yes |

`--no-cache` is the cold install (ADR-0057): it transactionally purges the
unverifiable caches, rebuilds the selected plans from freshly fetched sources,
and denies every derived reuse (charge marker, forge checkpoints, staging cache,
layers, CAS lookup, deploy hash-skip). A pinned `http` entry whose bytes match
its declared `sha256` is an input, not a cache, and is kept. It never deletes
`packages_dir` archives. The purge is staged and journaled under `<db
parent>/purge/`, so a crash restores or finalizes it before the next cache
decision. `--force` and `--fresh` keep their existing meanings; neither is
redefined by the new mode.

## Execution Model

The implementation in `src/cli/install.rs` (handler) and
`crates/wright-actions/src/operations/install/execute.rs` (`execute_install`) follows this pipeline.

### 1. Determine Explicit Targets

Before dependency expansion, `install` resolves the user's original targets to
canonical plan names.

This information is used later for install-origin tracking:

- parts explicitly requested by the user become `manual`
- parts pulled in automatically become `dependency`

That distinction is preserved even when one plan produces multiple output parts.

### 2. Build a Resolved Plan Set

`install` computes a build set with:

- `deps = all`
- `match = missing` (already-installed targets are skipped or rejected if outdated unless `--force` is passed; see [ADR-0065](../adr/0065-strict-install-upgrade-boundary-and-rdeps-opt-out.md))
- `DependentsMode::None`
- `include_targets = true`

This is the core "smart default" layer: enough expansion to keep requested
targets and prerequisites converged to the current plan state, without silently
turning every maintenance run into a blanket rebuild policy.

### 3. Create a Wave Plan

The resolved plan names are converted into a `BuildExecutionPlan`.

That plan groups tasks into dependency-safe batches. Each batch contains only
tasks that can be built before the next dependency level begins.

The same machinery also carries build labels such as:

- `build`
- `relink`
- `rebuild`
- `build:mvp`
- `build:full`

So `install` inherits the normal Wright build scheduler instead of inventing a
second orchestration system.

### 4. Optional Dry Run

With `--dry-run`, `install` stops after planning and prints the flat 4-column
resolution preview ([ADR-0068](../adr/0068-compact-ledger-and-live-deck-cli.md)):

- plan name
- version-release
- execution range (`fetch..install`, `compile..install`, `package..install`, `install`, etc.)
- causal origin (blank or `plan changed` for explicit targets, `<domain> dep of <parent>` for forward dependencies, etc.)

Dry-run is therefore a plan inspection tool, not only a yes/no preview.

### 5. Fetch, Build, Package, and Install Per Wave

For every batch:

1. fetch and build each non-CAS task in the batch in parallel (`Builder::fetch` → `Builder::forge`)
2. package all completed non-bootstrap plans in the batch (`package::package_manifest`, including `Mold::slice`)
3. deduplicate archive paths within the batch
4. install that batch onto the live system

This wave-by-wave installation model is the defining behavior of `install`.

#### Why the entire batch is packaged and installed together

Within a single batch, all tasks are forged in parallel against the **same
system state** — the state left by the previous fully-installed wave.  If a
task were packaged and installed as soon as it finished compiling, the live
system would change while other tasks in the same batch were still building.
Those later tasks would then observe a partially-updated system, breaking the
guarantee that every task in a batch sees a consistent snapshot of its
dependencies.  Batch-level package and install preserves this consistency:
either the whole wave succeeds and the system advances atomically, or none
of it is deployed and the system remains unchanged.

For the rationale behind this design, see [ADR-0002: Wave-by-Wave Install](../adr/0002-wave-by-wave-install.md).

## Failure Model

`wright install` is resilient, but not globally atomic.

If a later batch fails:

- earlier successful install waves remain applied
- Wright prints a note listing parts already installed in previous batches
- the operator can fix the issue and rerun `wright install`

This behavior matches the command's role as a maintenance orchestrator. It is
closer to "advance the system safely as far as possible" than to "all or
nothing from first plan to last plan".

## Relation to Install Origins

`install` must preserve user intent, not just dependency closure.

If the user asks for `wright install gcc`, then:

- `gcc` should be treated as manually requested
- anything pulled in only because `gcc` needs it should be marked as dependency-installed

This is why `install` first records the explicit plan names before dependency
expansion. Without that step, a smart maintenance command would blur the
difference between "I asked for this" and "Wright needed this".

That distinction feeds later behaviors such as orphan cleanup and origin
promotion.

## What `install` Is Not

`wright install` is intentionally not:

- a replacement for deep reverse-dependency rebuild workflows
- a hidden alias for `wright build --package && wright install --no-build`
- a global rollback boundary across all dependency waves
- a fully user-programmable policy engine

The command is high-level, but still constrained. When operators want a
different rebuild policy, they should drop to the lower-level pipeline
explicitly.

## Recommended Mental Model

Use this rule of thumb:

- use `wright build` when you want staging directories (`staging/`); add `--package` when you also want sliced `outputs/` and `.wright.tar.zst` archives, or `--package --package-set <DIR>` for an exact handoff ([ADR-0072](../adr/0072-flat-delivery-pipeline-and-seal-owned-slicing.md))
- use `wright install --package-set <DIR>`, `wright install --no-build`, or `wright install <archive.wright.tar.zst>` when you already have archives and want to install them without building
- use `wright install` when you want to install new plans and their missing
  dependencies; use `wright upgrade` to update already-installed plans and
  rebuild affected reverse dependents

That last item is the key design point. `install` is not merely a convenience
command. It is the policy-bearing command in Wright's source-first workflow.
