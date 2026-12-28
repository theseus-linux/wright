---
id: ADR-0086
title: "Retain one boot generation across counted UKI upgrades"
status: proposed
date: 2026-12-28
scope: [cli, core/actions, core/registry]
superseded_by: null
negative_knowledge: true
---

# 0086. Retain one boot generation across counted UKI upgrades

## Context

A completed kernel package upgrade can retire the modules still required
by the current boot image. Even after both packages commit, the candidate
may fail to load. The registry has to account for the installed files
throughout this transition. The boot loader changes attempt counters by
renaming entry files.

## Proposed decision

Use binary index format 2 for releases requiring counted boot support.
The package fields and digest chain are unchanged. Earlier clients reject
the release before writing. Continue reading format 1 for older releases.

A package opts in with a regular `/usr/lib/wright/boot/kernel` or
`/usr/lib/wright/boot/uki` file containing a kernel release plus LF.
The UKI package also provides `uki.sha256` in the same directory.
Binary kernel updates must include a matching image. Keep the previous
module tree in its original owner's registered inventory. Rotate it only
when the active pair agrees and any previous trial has been confirmed.

For an upgraded `/boot/efi/EFI/Linux/<id>.efi`, save the verified former
image in `EFI/<id>/previous.efi` and register its previous entry before
publishing the replacement. The packaged loader configuration prefers
`<id>-trial.conf` and defaults to `<id>-previous.conf`. Publish a Type 1
entry with three tries last. Journal its possible renames for recovery
but exclude the mutable counter from package integrity checks. The
distribution supplies the health check and the boot loader owns the
counter. First installations have no previous generation or counter.

## Rejected alternatives

- Replacing the only image and removing its module tree makes a working
  rollback dependent on rescue media.
- Counting on the packaged image name causes legitimate firmware writes
  to invalidate the installed manifest.
- Deploy hooks can fail after package publication. The previous image,
  entry and retained modules need the same recovery guarantees as the
  rest of their respective packages.
- A filesystem snapshot alone excludes a separate EFI volume. This
  policy preserves boot artifacts only and shares the installed root.
