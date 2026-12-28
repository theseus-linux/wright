---
id: ADR-0078
title: "One release epoch for sources, parts and images"
status: accepted
date: 2026-12-27
scope: [config, core/actions, core/registry, core/part]
superseded_by: null
negative_knowledge: true
---

# ADR-0078. One release epoch for sources, parts and images

## Context and Problem Statement

Archive members inherited local modification times and ownership. Parts also
included machine diagnostics. Launch wrote the current time into the system
manifest. Concurrent deployment assigned different SQLite row identifiers to
the same set of installed parts, even with the same inputs and toolchain.

## Decision

Accept a single optional release clock from `SOURCE_DATE_EPOCH` or
`[build.env]`. Reject conflicting values and pass the canonical decimal
representation into the pipeline. Include the source timestamp policy in
the source tree identity used by the charge marker, stage checkpoint chain
and part cache. Preserve the original source files and downloads.

In release mode, seal parts with stable ownership and timestamps. Keep
machine-specific diagnostics in the local ledger. Retain the plan and
source provenance in each sealed part. Apply the same clock to both
manifests and to the generated SquashFS. Leave the clock out of the guest
Wright configuration so a later upgrade can choose its own release date.

Export the SQLite registry as a private snapshot. Check the schema and
reject incomplete deliveries. Order plan and part records by name, remap
references in the same transaction, and validate all foreign keys. Keep
history grouped by session, ordering independent parts together within
each session and preserving per-part order. Drop volatile SQLite sidecars
and migration backups from the exported filesystem.

## Consequences

- The default profile keeps normal wall-clock timestamps and host diagnostics.
- The image contains a queryable ownership database. Its numeric IDs are
  local to that image. Use plan names and checksums to correlate builds.
- Image export needs space for the private snapshot and a SquashFS tool
  that supports fixed timestamps and pseudo files.
- This mechanism addresses Wright-generated differences. Distribution
  tooling owns source locks, host isolation, compiler behavior and media
  assembly as described in [ADR-0071](0071-decouple-iso-media-assembly-from-wright-image.md).

## Rejected alternatives

Normalizing only filesystem timestamps leaves timestamps inside TOML and
SQLite, host telemetry, and concurrent registration order in the image.
Removing the registry loses file ownership data needed for future package
operations. Rewriting the builder's database changes operational history
and risks modifying an active launch. Serializing all deployments would
limit throughput and still leave the host-specific fields untouched.
