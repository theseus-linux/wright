---
id: ADR-0087
title: "Default-encrypted Git sync with native Ed25519 SSHSIG commit verification"
status: accepted
date: 2026-12-29
scope: [cli, config, core/actions]
superseded_by: null
negative_knowledge: true
---

# 0087. Default-encrypted Git sync with native Ed25519 SSHSIG commit verification

## Context

[ADR-0079](0079-transactional-repository-sync.md) validates plan structure and
activates checkouts atomically, but plan repositories contain executable build
and deployment scripts. Relying solely on `lint` leaves two gaps:

1. `[sync].url` permitted plaintext `http://` and `git://` transports without
   explicit opt-in.
2. `wright sync` did not authenticate commits cryptographically or prevent a
   compromised remote from force-pushing a floating branch back to an older
   vulnerable revision.

## Decision

1. Reject plaintext network protocols (`http://` and `git://`) in `[sync].url`
   by default. Allow them only when `allow_insecure_transport = true` is set
   explicitly. Add `require_https = true` to restrict a repository exclusively
   to `https://` (mutually exclusive with `allow_insecure_transport`).
2. Add native, pure-Rust OpenSSH `SSHSIG` (Ed25519) commit signature
   verification using `aws-lc-rs` and `sha2`, with zero runtime dependency on
   external `gpg` or `ssh-keygen` binaries. Configure via `verify_signatures`,
   `allowed_signers` (`ssh-ed25519 ...` or `ed25519:<64-hex>`), and/or
   `allowed_signers_file`. Setting any signer enables verification
   automatically; setting `verify_signatures = true` without signers fails
   closed. Accept only `namespace = "git"`, empty `reserved`, and `sha256` or
   `sha512` digests over the exact commit payload stripped of its single
   `gpgsig` header.
3. Add `require_fast_forward = true` to enforce commit ancestry on managed
   updates (fetching without shallow depth when ancestry must be proved),
   blocking remote branch rollbacks and force-pushed history rewrites even when
   the older commit carries a valid signature.

## Consequences

- Minimal and static-musl installations can authenticate Git plan updates
  natively without shipping GnuPG or OpenSSH client tools.
- Maintainers sign release commits with standard `git -c gpg.format=ssh commit -S`
  using Ed25519 keys.
- Signature verification authenticates the tip commit and its tree hash, which
  transitively pins every plan file in the checkout.

## Rejected alternatives

- Shelling out to `gpg` or `ssh-keygen` would fail on Minimal installations
  and violate Wright's self-contained Rust architecture (ADR-0035, ADR-0074).
- Accepting SHA-1 signatures or multiple `gpgsig` headers would expose
  ambiguous parsing and weak-hash downgrade surfaces.
