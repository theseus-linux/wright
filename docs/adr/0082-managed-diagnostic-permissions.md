---
id: ADR-0082
title: "Limit diagnostic permission changes to managed directories"
status: proposed
date: 2026-12-28
scope: [core/foundry, logging, launch]
superseded_by: null
negative_knowledge: true
---

# 0082. Limit diagnostic permission changes to managed directories

## Context

Opening a daily log under a private build workspace changed its parents
from `0700` to `0755`. A user running a query could also expose their home
directory. The permission helper accepted an absent upper bound and then
walked all the way to the filesystem root.

## Proposed decision

Keep [ADR-0050](0050-diagnostic-artifact-accessibility-and-permission-boundaries.md)
for managed directories and files. The operator controls who can traverse
their ancestors. In particular, a private parent can restrict access to a
log whose own mode is `0644`.

- Apply `0755` to the configured log directory itself. Stage and slice
  diagnostics use their own `logs/` leaf.
- During forge preparation apply the directory mode from `build.forge_dir`
  through the package workspace, inclusive. During launch start at the
  target's `var/`, preserving the mount point's mode.
- Require an explicit boundary and validate it before changing modes.
  Walk directories using file descriptors, refuse symlinks, and apply
  permission bits to the opened inode. Preserve existing special bits.
  Only change log file modes on regular files with a single link.

These rules apply to both synchronous and asynchronous preparation.
Tests cover the daily appender, private ancestors, invalid boundaries,
symlinks, hard-linked logs, and managed directories under a restrictive
umask. Wright cannot infer the original modes of paths changed by an
older version. An operator must use their intended local policy to
restore those permissions.

## Rejected alternatives

- Stopping at a home directory misses private build directories elsewhere.
  An explicit boundary works independently of the location and account.
- Relaxing only leaf directories everywhere would leave a newly created
  package workspace inaccessible under `umask 0077`. The forge needs a
  bounded tree operation.
- Checking a path with `symlink_metadata` before calling `chmod` by name
  allows a replacement between the check and the mode change.
