---
id: ADR-0089
title: "Keep repository identity across build locations and targets"
status: accepted
date: 2026-12-29
scope: [cli, registry, core/actions]
superseded_by: null
negative_knowledge: true
---

# 0089. Keep repository identity across build locations and targets

## Context

[ADR-0023](0023-parts-as-maintenance-ledger.md) established the local ledger.
[ADR-0084](0084-pinned-binary-repositories.md) and
[ADR-0088](0088-tuf-binary-channels-and-trust-roots.md) introduced verified
distribution. Both paths now maintain the same root. Without a binding to the
selected repository, ordinary upgrades can replace a locally built output or
execute a shadowing recipe.

## Decision

Preserve the ledger, provenance and rollback functions of parts. Support
verified release distribution alongside local builds. Record the selected
repository and evidence for each output in the installation transaction.
A verified descriptor in the release inventory binds the input revision and
snapshot. Archive bytes remain independent of changes elsewhere in the tree.

Use the last successful deployment mode to select ordinary upgrades. Keep
manual and dependency reasons independent. Require an explicit switch for
a source/binary transfer. Verify the requested and affected outputs, refuse
downgrades and changes of known repository, and retain per-part recovery.
Hold shared locks against managed checkout activation during source operations.
Treat a verified missing name as a possible source build only with the
single-target opt-in install policy. This amends the fallback rule in ADR-0084.

Bind one architecture to an installation root and one concrete architecture
to each part. A shared recipe can declare multiple supported targets. Scope
release trust state to repository and target. Existing signed identities
require their own trusted re-enrollment after a repository rename.

## Rejected Alternatives

- A machine-wide source/binary toggle loses local package choices.
- Retrying verification errors as source builds executes unexpected code.
- Embedding a moving repository HEAD or release digest in every part changes
  unrelated archives and can make a release digest depend on itself.
- Guessing the original repository from a matching name or current HEAD can
  misattribute old artifacts. Missing evidence remains unknown.
- Co-installing several ABIs in one root would require a different ownership
  and dependency model. Separate roots keep conflicts and paths unambiguous.

## Verification

The binary repository integration tests exercise round trips, interrupted
builds, missing inputs, origin preservation and authenticated absence.
Architecture tests exercise target selection and incompatible archives.
