---
id: ADR-0081
title: "Keep live paths available during file replacement"
status: proposed
date: 2026-12-28
scope: [core/actions]
superseded_by: null
negative_knowledge: true
---

# 0081. Keep live paths available during file replacement

## Context

During a KVM upgrade from glibc 2.43-5 to 2.43-6, starting
`/usr/lib/ssh/sshd-session` briefly failed with `ENOENT`. Wright moved
overlapping files into rollback storage before installing their replacements.
While the dynamic loader was absent, even an unchanged executable could
fail to start.

## Proposed decision

Keep each existing regular file or symlink in place until its replacement
is ready. Record the backup in the transaction journal. Retain the original
through a hard link where possible. Across mounts, stage a copy and preserve
symlink targets verbatim, following the [cross-device backup rules](0049-plan-output-evolution-and-atomic-retirement.md).

Prepare the replacement on the destination filesystem and publish it with
one rename. Restore backups the same way during rollback, without first
unlinking the live path. Refuse to remove a nonempty directory to make
room for a replacement.

## Consequences and rejected alternatives

Each replaced path stays available to readers. Separate lookups can still
observe files from different revisions. Cross-mount copies require space
for staging. Upgrades across ABI boundaries still need a rehearsal with
real consumers and a reboot.

Moving all old files aside exposes missing paths even when rollback succeeds.
Overwriting a file in place can expose partial content and change a backup
that shares its inode.

## Verification

Exercise concurrent lookups during replacement and rollback, including
symlinks and separate mounts. Repeat the glibc upgrade with fresh SSH
sessions throughout the transaction. Maintainer review is pending.
