# Distribution Model

Wright's primary distribution model is **plans-first**: packaged installations
for ordinary users default to a signed **remote Git `plans` repository**
declared in `/etc/wright/repos.d/*.toml` ([ADR-0070](../adr/0070-declarative-plan-repositories-and-sync.md),
[ADR-0087](../adr/0087-signed-git-sync-and-transport-policy.md)). Users fetch
reviewed recipes via `wright sync` and build parts locally in Wright's sandbox.
Built `.wright.tar.zst` parts serve primarily as a local maintenance ledger
([ADR-0023](../adr/0023-parts-as-maintenance-ledger.md)), while optional
prebuilt binary repositories (`--binary`, [ADR-0084](../adr/0084-pinned-binary-repositories.md),
[ADR-0088](../adr/0088-tuf-binary-channels-and-trust-roots.md)) remain strictly
opt-in for distributions that choose to publish prebuilt parts later.

## The part is a ledger entry, not a product

In a binary distribution (apt, pacman, dnf), the built package is the
product: the entire system — repositories, signatures, mirrors — exists to
move that product onto other machines safely.

Wright inverts this. The product is the **maintained machine**. The
`.wright.tar.zst` part is a record that a maintenance action happened: it
carries the build that was just deployed, lets the inventory satisfy a future
install without rebuilding, allows rolling back to a previously deployed
state, and documents what was put on the system and where it came from. In
the ship metaphor, parts are the workshop's stockroom and logbook — not a
catalogue for other ships.

This is why the inventory is local-only by design. A repository would scale
*trust and compute* across machines; Wright scales *maintenance history*
across time on one machine.

## How software reaches a second machine

Share the **plan**, not the part. A plan is small, readable, and reviewable;
the receiving machine builds it in its own sandbox against its own sysroot,
and the result lands in its own ledger with full provenance. This is the same
convergence path as any other install, so nothing about the second machine
becomes a special case.

## Sharing built parts: tolerated, not supported

`wright install /path/to/foo.wright.tar.zst` will install a part built
on another machine. Wright does not block this — refusing an explicit
operator action would be magic in the prohibitive direction
([ADR-0004](../adr/0004-no-magic-behavior.md)). But understand what it is:
you are trusting the sender and the transport completely, exactly as if you
ran a downloaded installer. There is no signature to check because Wright
deliberately has no key infrastructure to make such a check meaningful.

What Wright does give you is **auditability**. A part's `.PARTINFO` records
provenance — the checksum of the plan source that produced it, the source
checksums verified at fetch time, and the sealing `wright` version — and the
archive carries the snapshotted plan source itself
([ADR-0033](../adr/0033-plan-source-snapshots.md)), so you can see what a
foreign part claims to be made from. Provenance is descriptive,
not cryptographically attested; it supports inspection, not trust.

## Why provenance exists even without distribution

Provenance is not a concession to part-sharing — it serves the local ledger
first. With it, `wright doctor` can detect drift between
an installed part and the current plan source, and `wright info --history` can tie a
deployment to its exact inputs. A ledger whose entries cannot state their
origin has a blind spot; this closes it.

## System images are not distribution

`wright image` exports a read-only squashfs rootfs image from a launched root
([ADR-0071](../adr/0071-decouple-iso-media-assembly-from-wright-image.md)). That is a
local maintenance, recovery, and handoff artifact: it records one system's resolved plan
set, boot contract, and output hash. It is not a repository, a signed package
set, or a binary cache. The supported way to put a system on a second machine
is still to share the plan repository and folio and build there.

## Optional prebuilt binary parts (retained future capability)

Distributions do **not** need to prebuild or host binary parts to ship Wright:
the default packaged user experience is syncing signed `plans` from a remote Git
repository and building locally. When a distribution later opts into hosting
prebuilt binaries (for example, to speed up installs or ship prebuilt boot
artifacts), Wright retains native opt-in support via `[binary]` and
`wright sync --binary` / `wright install --binary` / `wright upgrade --binary`
backed by `theseus-tuf-v1` Ed25519 trust roots ([ADR-0084](../adr/0084-pinned-binary-repositories.md),
[ADR-0088](../adr/0088-tuf-binary-channels-and-trust-roots.md)). That binary
layer is strictly additive and never enabled unless explicitly configured in
`/etc/wright/conf.d/*.toml`.
