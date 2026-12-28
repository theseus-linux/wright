---
id: ADR-0080
title: "Opt-in strict repository lint and machine-readable findings"
status: proposed
date: 2026-12-28
scope: [cli, core/actions, core/resolve, core/plan]
superseded_by: null
negative_knowledge: true
---

# ADR-0080. Opt-in strict repository lint and machine-readable findings

## Context

A repository can pass static checks with an undeclared dependency. An
unversioned HTTP source can pass a fetch because `SKIP` disables checksum
verification. Reporting an MVP candidate gives no assurance that the
candidate breaks every cycle in its component. Repository maintainers
need inexpensive evidence about changed plans before running a build.

## Proposed decision

Keep normal lint suitable for development and overlays. Missing plans
remain warnings, and lint reports dependency cycles for inspection.
`wright lint --strict` adds a release policy.

- Require at least one selected plan. Check HTTP sources for a lowercase
  64-digit SHA-256 digest, Git sources for a full 40-digit commit ID and
  local sources for a regular file inside the plan directory. Apply this
  policy to the selected plans. An invocation without targets selects
  all indexed plans.
- Check build, link, runtime and MVP references across the dependency
  closure. Reject missing plans, invalid output references and unsatisfied
  version requirements. A selected `@folio` supplies its plan names and
  declared external providers for that invocation. Unselected folios
  cannot make a dependency appear satisfied.
- Check incoming references to selected plans so removing an output or
  downgrading a version can be detected from its consumers. Keep the
  existing global repository layout and folio checks. A declared boot
  contract must list at least one absolute path inside the target root.
- Run the same [two-pass scheduler](0006-mvp-two-pass-build.md) as a
  build. A strongly connected component can contain multiple cycles.
  Select one MVP per cyclic component, recompute the remaining components
  and repeat. Prefer the fewest distinct excluded dependencies, then
  the plan name. Each original plan can supply at most one MVP. Retain
  earlier redirects when constructing a later pass and leave consumers
  outside the component dependent on full builds. Report every selected
  pass. A remaining cycle without a candidate or an unschedulable batch
  fails strict lint with `L017`.
- Emit a single JSON report on stdout with `--json`, including when
  discovery or validation fails. Preserve a nonzero status for errors.
  Keep human progress and timing out of the JSON document.

## Consequences

A targeted run can check a plan while unrelated packages or dependencies
still have unpinned sources. Use the full run before claiming repository
coverage. Run a full check after deleting a plan because the deleted
manifest cannot be selected in its former location.

Fetching sources and calculating checksums do not consume another plan's
build outputs. They can process mutually dependent plans in one batch,
including plans that still need an MVP before a full build can run.

Lint reads local manifests and file metadata. It leaves the installed
database untouched. It cannot establish whether a commit exists, a
checksum matches downloaded bytes, or a deployment boots. Source fetch,
isolated builds and deployment tests remain separate checks.

## Rejected alternatives

Promoting every warning to an error would make intended overlay shadowing
and style advice block validation. Running a complete build on every
change would require a target-compatible toolchain even for metadata
errors. Scanning only changed files would miss invalidated consumers and
cycles involving unchanged plans. Selecting a single MVP per original
component left the systemd and util-linux cycles unresolved after the
lvm2 pass. Repeating the split on a synthetic bootstrap task could create
an unbounded sequence of tasks.

## Verification

The repository CLI tests cover source pins, local files, transitive and
incoming dependencies, folio providers, residual cycles, machine-readable
failures and deterministic ordering. Maintainer review is pending.
