---
id: ADR-0090
title: "Separate managed remote plan paths, seeded launch transitions, and read-only sync diagnostics"
status: accepted
date: 2026-12-29
scope: [config, cli, core/actions, core/resolve]
superseded_by: null
negative_knowledge: true
---

# 0090. Separate managed remote plan paths, seeded launch transitions, and read-only sync diagnostics

- Status: Accepted
- Date: 2026-12-29
- Extends: [ADR-0070](0070-declarative-plan-repositories-and-sync.md), [ADR-0079](0079-transactional-repository-sync.md), [ADR-0087](0087-signed-git-sync-and-transport-policy.md), [ADR-0088](0088-tuf-binary-channels-and-trust-roots.md), [ADR-0089](0089-repository-and-delivery.md)

---

## Context and Problem Statement

Combining offline system installation (`wright launch`), signed remote Git plan
repositories (`[sync]` with `verify_signatures = true` and
`require_fast_forward = true`), and read-only health verification
(`wright doctor`) exposed three structural defects:

1. **Synthetic launch baseline vs. `require_fast_forward` deadlock.**
   [ADR-0079](0079-transactional-repository-sync.md) seeds a preserved remote
   repository during `wright launch` with a deterministic, unsigned orphan
   commit (`seed_launch`). When [ADR-0087](0087-signed-git-sync-and-transport-policy.md)
   added `require_fast_forward = true`, `wright sync` required the existing
   `HEAD` to be a Git ancestor of the fetched upstream commit. Because a
   synthetic launch commit is never an ancestor of real upstream history, the
   first `wright sync` on any fast-forward-enforcing seeded system failed
   unconditionally. Likewise, `wright sync --rollback` back to the seeded
   baseline failed `verify_signatures = true` because the synthetic commit is
   unsigned.
2. **Directory ownership collision between offline mirrors and managed sync.**
   Packaging examples pointed declarative remote drop-ins at
   `/var/lib/wright/repo` — the exact directory populated as an unmanaged
   non-Git tree by `wright launch --isolated-plans` and `general.plans_dir`.
   When an offline-installed system later enabled `[sync]` at that path,
   `wright sync` rightly refused to overwrite the non-Git directory (ADR-0070,
   ADR-0079), wedging upgrades permanently.
3. **Opaque unsynced-state behavior and offline `doctor` classification.**
   When a configured remote plan repository had not been synced yet,
   `wright install` and `wright upgrade` reported only a bare
   `Target not found` without indicating which remote repository needed
   `wright sync`. Conversely, `wright doctor` treated an unsynced `[binary]`
   channel as a fatal health error (breaking offline installation verification
   run by installers before network access exists) while performing no static
   audit of configured `[sync]` signers or damaged sync directories.

## Decision

1. **Track synthetic launch baselines explicitly in `SyncState`.**
   Extend `.git/wright-sync-state.json` with `seeded` and `previous_seeded`
   booleans (defaulting to `false` for backward compatibility):
   - `seed_launch` writes `seeded = true`. Normal remote syncs write
     `seeded = false` and copy the prior `seeded` bit into `previous_seeded`.
   - On the first forward `wright sync` from a `seeded = true` baseline with no
     prior real upstream commit, Wright still enforces local worktree
     cleanliness (`inspect`), transport security (`require_https`), and
     Ed25519 `SSHSIG` commit verification (`verify_signatures`), while
     exempting only the impossible `is_ancestor(synthetic_seed, upstream)`
     check. The synthetic commit is retained under `refs/wright-rollback/previous`.
   - Offline `wright sync --rollback` back to a commit with
     `previous_seeded = true` skips `SSHSIG` verification (no network fetch
     occurs; the target is Wright's own local launch baseline) and swaps
     `(seeded, previous_seeded)`.
   - If a user rolls back from a real upstream commit `C` to the launch seed
     and later runs forward `wright sync` with `require_fast_forward = true`,
     Wright checks `is_ancestor(C, target)` against the recorded non-seeded
     `previous` commit, preventing downgrade-via-seed attacks.
2. **Reserve `/var/lib/wright/repos/<name>` for declarative managed repositories.**
   Keep `/var/lib/wright/repo` exclusively for `general.plans_dir` and
   single-root offline `launch` mirrors. All packaged examples and official
   remote `[sync]` drop-ins use `/var/lib/wright/repos/<name>` so offline
   launch mirrors and remote Git checkouts never collide across fresh installs
   or upgrades.
3. **Keep synchronization explicit, but surface actionable diagnostics.**
   Preserve [ADR-0004](0004-no-magic-behavior.md) and [ADR-0070](0070-declarative-plan-repositories-and-sync.md):
   `install`, `upgrade`, `build`, and `doctor` never contact the network
   implicitly.
   - When target resolution fails with `TargetNotFound` and one or more
     configured `[sync]` repositories are missing or empty, include the
     unsynced repository name(s) and `run 'wright sync'` in the error message.
   - Split `wright doctor` remote-source checks cleanly into **hard issues**
     (exit non-zero: missing or invalid `allowed_signers` / `trust_root`,
     expired or revoked roots/channels, `seq < min_channel_seq`, non-Git or
     corrupted/interrupted sync directories) and **advisory notes** (warn
     without failing offline verification: configured remote `[sync]`
     repository or `[binary]` channel not yet synced, or still on its offline
     launch baseline).

## Consequences

- Freshly launched systems with preserved `require_fast_forward = true` and
  `verify_signatures = true` sync cleanly on the first run, roll back offline
  to their launch baseline, and remain protected against remote history
  rollbacks even across a rollback-to-seed cycle.
- Offline-installed systems transitioning to remote `[sync]` drop-ins never
  collide with `/var/lib/wright/repo`, and offline `wright doctor` checks pass
  while still failing closed on damaged trust anchors or blocking directories.
- Users who run `wright install` or `wright upgrade` before their first
  `wright sync` immediately see why the target was not found and the exact
  command required.

## Rejected Alternatives & Negative Knowledge

### Auto-syncing remote repositories during `wright install` or `wright upgrade`
Implicit network fetches violate [ADR-0004](0004-no-magic-behavior.md),
[ADR-0070](0070-declarative-plan-repositories-and-sync.md), and
[ADR-0088](0088-tuf-binary-channels-and-trust-roots.md), blur privilege and
trust-review boundaries, and break offline/airgapped predictability. Explicit
actionable diagnostics solve usability without hidden network side effects.

### Allowing `wright sync` to overwrite non-empty non-Git `/var/lib/wright/repo`
Silently deleting a non-Git directory risks destroying user-edited plans or
unrelated files (already rejected in [ADR-0079](0079-transactional-repository-sync.md)).
Separating managed `[sync]` checkouts into `/var/lib/wright/repos/<name>`
eliminates the collision structurally without weakening data-loss guards.

### Failing `wright doctor` when a remote `[sync]` repo or `[binary]` channel is unsynced
Installers run `wright doctor` at the end of offline installation before the
machine has network access. Treating an uninitialized remote source as system
corruption would break offline installs of any provisioned distribution image.
Hard failures belong strictly to broken trust anchors, revocations, expiry, and
damaged local repository state.
