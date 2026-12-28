---
id: ADR-0083
title: "Give isolated stages a private device directory"
status: proposed
date: 2026-12-28
scope: [sandbox, build]
superseded_by: null
negative_knowledge: true
---

# 0083. Give isolated stages a private device directory

## Context

The cryptsetup build uses Bash process substitution to generate a symbol
list. It failed opening `/dev/fd/63` inside an isolated stage. The previous
device setup tried devtmpfs and fell back to a tmpfs with individual device
binds. Neither path provided the descriptor links normally set up by the
system manager. A failed bind could leave an ordinary empty file in place.

## Proposed decision

Refine the mount layout in [ADR-0013](0013-multi-lowerdir-isolation.md).
Both strict and relaxed stages mount a fresh tmpfs at `/dev`, then bind
`null`, `zero`, `random`, `urandom` and `full` individually. Create
`fd` as a link to `/proc/self/fd` and link the three standard streams to
entries 0, 1 and 2. After the root switch these links resolve through the
stage's own procfs. Abort startup on a failed mount or link.

## Consequences

Shell process substitution works with the existing namespace boundaries.
The host must provide the five devices. A host-wide device tree would
expose additional devices and make behavior depend on the host's init
system. Patching individual upstream shell scripts would leave the same
failure in other plans. The isolation integration test exercises the
device types, process substitution and all three standard streams.
