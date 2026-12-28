---
id: ADR-0085
title: "Resume pinned system upgrades at a package boundary"
status: proposed
date: 2026-12-28
scope: [cli, core/actions, core/registry]
superseded_by: null
negative_knowledge: true
---

# 0085. Resume pinned system upgrades at a package boundary

## Context

A kernel and its boot image live on separate filesystems. A failed EFI
replacement can leave the kernel committed and the image pending. Within
a package, separate registry writes can also expose a new version with an
old file list. A forced reinstall may have identical old and new hashes.

## Proposed decision

Keep a filesystem journal per part. Commit the plan, part, file owners,
dependency and conflict records, and completion of the matching pending
history entry in one SQLite transaction. Retain the filesystem guard in
the database writer through commit. Recovery uses the operation's history
entry to decide whether to undo the filesystem changes or discard backups.
Under the command lock, rebase journal paths on the mounted target. Block
further writes if recovery cannot finish. Read-only inspection and previews
leave the journal untouched. Reserve a private temporary directory under
the rollback root for each unpacked upgrade. The next writer reclaims
orphaned payloads even if extraction stopped before the journal opened.
Recovery uses the independent backup in the transaction directory.

For binary delivery check the mounted FAT volume against the target fstab
when available. Inspect local edits and validate incoming boot files and
space before the first commit. On a named retry follow installed consumers
through already current providers. A full retry uses the same release pin
and considers all installed packages still offered by that release.

## Rejected alternatives

- Comparing the archive hash alone cannot distinguish two installs of the
  same bytes or identify a partial registry write.
- A database transaction spanning the release cannot roll back files across
  the system root and ESP. Independent commits require rescue media if an
  update stops between boot-critical parts. Guaranteed fallback boot and
  power-loss durability across volumes require a separate boot policy.
- Ignoring recovery errors allows later writers to overwrite the evidence
  needed to restore a coherent package.
