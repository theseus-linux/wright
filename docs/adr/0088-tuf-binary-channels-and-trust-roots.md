---
id: ADR-0088
title: "TUF-inspired Ed25519 trust roots, signed binary channels, and anti-rollback state"
status: accepted
date: 2026-12-29
scope: [cli, config, core/actions]
superseded_by: null
negative_knowledge: true
---

# 0088. TUF-inspired Ed25519 trust roots, signed binary channels, and anti-rollback state

## Context

[ADR-0084](0084-pinned-binary-repositories.md) established pinned binary
delivery where operators manually supply each 64-character `release` digest.
Static pinning remains ideal for CI and deterministic offline rebuilds, but
manual pin rotation slows security updates for daily systems, provides no
client-side revocation or key-rotation mechanism, and forces rollback/freeze
protection onto out-of-band operator procedures.

Meanwhile, Minimal and Core installations do not ship GnuPG, and splitting a
mutable channel pointer from its detached signature invites CDN cache-tear
races.

## Decision

1. Retain pinned mode (`[binary].release`) unchanged, and add signed channel
   discovery mode (`[binary].channel` + `[binary].trust_root`, mutually
   exclusive with `release`).
2. Adopt a self-contained `theseus-tuf-v1` protocol verified natively in Rust
   using `aws-lc-rs` Ed25519 and deterministic canonical ASCII JSON (rejecting
   duplicate keys and floating-point numbers):
   - **Single-file signed envelopes** (`{ "signed": ..., "signatures": [...] }`)
     with strict domain separation (`theseus-tuf-v1\n<kind>\n...`) for `root`,
     `release`, `approval`, and `channel` objects.
   - **Versioned M-of-N Root chain** (`trust/root.v<N>.json`) with pairwise
     disjoint keys across `root`, `release`, and `approval` roles, explicit
     `max_channel_ttl` (anti-freeze cap), `revoked_releases`, and
     `min_channel_seq`. Every transition `vN -> v(N+1)` must satisfy both the
     previous and new root thresholds.
3. Extend `wright sync --binary [--dry-run] [--json] [--approval-id <SHA256>]`
   to explicitly refresh trust metadata without modifying installed packages
   (preserving [ADR-0004](0004-no-magic-behavior.md) and the 13-command CLI
   surface of [ADR-0069](0069-atomic-orthogonal-cli-surface.md)):
   - Refuses mirrors carrying `.staging-only`.
   - Walks `trust/root.v(N+1).json` rotations, verifies channel and approval
     envelopes, checks `release.sig.json` and `binary-index.json`, and enforces
     strictly monotonic `seq` (anti-rollback) and same-`seq` identity matching
     (anti-equivocation) against crash-durable local state at
     `<root>/var/lib/wright/binary-state/<repo>.json` (atomic rename + file and
     directory `fsync`).
4. `wright install --binary` and `wright upgrade --binary` consume only the
   already-verified local channel state (failing closed if unsynced, expired,
   below `min_channel_seq`, or revoked). Even in static pinned mode, configuring
   `trust_root` enforces `revoked_releases`.
5. `wright doctor` audits configured binary trust roots, channel expiry,
   minimum sequence floors, and release revocations.

## Consequences

- Installed Minimal, Core, Desktop, and Live systems gain native cryptographic
  update discovery, automatic key rotation, release revocation, rollback
  protection, and freeze protection without shipping GnuPG.
- Static mirrors and CDNs remain zero-private-key and read-only; immutable
  objects publish before single-file mutable channel/root envelopes.

## Rejected alternatives

- Publishing an unsigned `latest` pointer or trusting HTTPS transport alone
  allows a compromised mirror or CDN to serve malicious, rolled-back, or
  frozen releases.
- Parsing OpenPGP packets inside Wright or shelling out to `gpg` would expand
  the parser attack surface and break Minimal installations.
- Auto-syncing channels implicitly during `install` or `upgrade` would violate
  Wright's explicit synchronization boundary.
