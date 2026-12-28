---
id: ADR-0084
title: "Deploy binary packages from a pinned release"
status: proposed
date: 2026-12-28
scope: [cli, config, core/actions]
superseded_by: null
negative_knowledge: true
---

# 0084. Deploy binary packages from a pinned release

## Context

Installed systems need to add packages without a compiler or a full
installation pool. Plan synchronization changes the recipes available to
build. Local archive installation intentionally leaves dependency selection
to its caller. Neither operation authenticates a release inventory.

## Proposed decision

Select a single repository explicitly with `install --binary` or
`upgrade --binary`. Leave plan, local archive and offline launch behavior
unchanged. A distribution verifies the release signature before providing
the SHA-256 of its signed checksum list to operators. The list authenticates
the package index, which authenticates each individual archive. The client
trusts the configured pin and does not implement key distribution or freshness.

Use netune under [ADR-0074](0074-http-downloads-via-netune.md) for bounded
HTTPS reads or an absolute local mirror for offline use. Stage objects in
a private directory and verify the entire selected set before deployment.
Only the administrator can rotate the pin. A configured base plan can bind a
distribution to an already installed system.

Version 1 requires one same-name output per plan, strict provenance and
a closed set of runtime dependencies. Link edges must be recorded at
runtime. The installed registry therefore retains them for removal and
upgrade. Resolve changed providers and installed consumers against one
snapshot. Reject missing providers, downgrade attempts, same-revision
replacement, external providers and automatic replacement of other parts.

Reuse the delivery ledger and per-part filesystem transactions. An error
during transfer or preflight leaves package payloads untouched. A later
deployment failure can leave successfully committed parts in place.
An operator can inspect history and resume against the same pin.

## Rejected alternatives

- Following a floating branch or trusting an index fetched from the mirror
  without an independent pin would let the mirror select the release.
- Running a shell loop over archives would lose dependency origins and
  safety checks on previously installed parts.
- Falling back to a local build on a cache miss would run unrelated plan
  code and change the selected artifact.
- Downloading a full installation archive for each change would transfer
  every edition to machines that need one additional package.
