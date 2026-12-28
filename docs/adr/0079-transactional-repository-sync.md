---
id: ADR-0079
title: "Validate repository snapshots before atomic activation"
status: proposed
date: 2026-12-28
scope: [cli, core/actions, core/resolve]
superseded_by: null
negative_knowledge: true
---

# 0079. Validate repository snapshots before atomic activation

## Context and decision drivers

[ADR-0070](0070-declarative-plan-repositories-and-sync.md) makes synchronization
explicit. An interrupted in-place checkout can leave readers with a partial
tree. A successfully fetched commit may also contain invalid plans. A deployed
system has an additional problem. Its offline launch mirror has a sync source
but lacks the Git metadata required to update a nonempty directory safely.

The local tree must remain usable during fetch and validation. Users need a
way to inspect a candidate and return to the last checkout without network
access. Launch must keep offline inputs independent of host Git history.

## Proposed decision

1. Keep all synchronization explicit. Acquire repository locks in a stable
   order, stage independent Git checkouts and run the existing static lint
   checks on the effective ordered repository set with candidates substituted.
   Preview uses temporary directories and reports the resolved commits.
2. Activate each complete directory with one Linux rename. Use exchange for
   existing checkouts and fail closed on unsupported filesystems. Retain the
   prior commit under a private Git ref and record its ID in the sync state.
   An explicit single-repository rollback checks out this commit locally,
   applies the same validation and swaps the saved and current revisions.
3. When preserving a remote declaration, launch creates a local baseline
   commit from the generated plan and folio mirror. Its ID identifies the
   mirror and may differ from the upstream commit. First sync can verify
   local edits and preserve that baseline for rollback without copying any
   host Git configuration or contacting upstream. To keep the mirror
   reproducible under [ADR-0078](0078-release-epoch.md), its synthetic
   commit uses a fixed identity and epoch zero. Launch builds the index
   from the tree and suppresses builder-specific reflog entries.
4. Continue refusing nonempty non-Git directories, including unmarked mirrors
   produced by older versions. Users can preserve those mirrors separately
   and configure a fresh managed directory. Refuse linked worktrees and Git
   metadata that cannot be cloned independently.
5. Adopt a clean existing Git checkout only if its current commit is an
   ancestor of the candidate. Fetch without a new depth limit for this
   first check. A depth-one fetch can hide even the direct parent and
   misclassify a release upgrade as a fork. If ancestry remains unproven,
   refuse adoption even with `--force`. New clones and subsequent managed
   updates retain the configured depth.
6. If a server rejects fetching a pinned commit directly, fetch advertised
   branches and tags under `refs/wright-mirror/` with automatic tag import
   disabled. A user may have unpublished commits on other branches or
   local tags with the same names. Verifying HEAD alone cannot protect
   those references.

## Consequences and limits

Staging costs additional disk space for Git data and checked-out files. All
selected candidates pass lint before the first activation. Atomicity applies
to one directory at a time. There is no cross-repository snapshot for readers,
power-loss durability guarantee or build verification. An offline repository
rollback changes plan sources only. It leaves the remote ref, installed parts
and database untouched. A later sync follows the configured ref again.

## Rejected alternatives and negative knowledge

- Clearing the active tree and relying on a recovery journal exposes partial
  content and requires a subsequent successful sync to repair it.
- Treating any nonempty launch-shaped directory as managed risks deleting
  unrelated data. Checking only a marker would miss local edits.
- Copying the host Git directory into a target can expose remote credentials,
  hooks and unrelated history, and cannot represent a reshaped mirror.
- Keeping a second mutable checkout as a backup complicates ownership checks
  and rotation. Git already retains immutable commits via named refs.

## Verification

The integration tests for sync and launch exercise local bare remotes,
invalid candidates, local changes, offline rollback and a fresh target's
first sync. A unit test compares the Git metadata of fresh mirrors
created in separate build directories. Maintainer review is pending.
