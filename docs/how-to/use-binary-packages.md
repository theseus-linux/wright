# Install and upgrade binary packages (optional)

Prebuilt binary `parts` are an **optional, opt-in** delivery mode retained for
distributions or hosts that choose to publish prebuilt archives alongside (or
instead of) local builds from remote `plans` repositories (see
[Synchronize a plan repository](sync-repositories.md) for the default
source-first workflow).

Use a Wright client whose `wright install --help` lists `--binary`.
Get the mirror address and approved release ID from your distribution.
The ID is the SHA-256 of a verified, signed `SHA256SUMS` file. Obtain it
through a trusted channel independent of the mirror. Wright checks that
pin locally. A valid digest alone gives no evidence of how recent a
release is.

## Configure Theseus Core

Create `/etc/wright/conf.d/90-binary.toml`. Choose either **signed channel
discovery mode** ([ADR-0088](../adr/0088-tuf-binary-channels-and-trust-roots.md))
for routine updates with automatic root rotation, revocation, anti-freeze, and
anti-rollback protection, or **pinned mode** ([ADR-0084](../adr/0084-pinned-binary-repositories.md))
for deterministic offline or CI deployments.

### Signed channel discovery (recommended for installed systems)

Provision the initial verified `theseus-tuf-v1` Ed25519 trust anchor (e.g.
`/etc/wright/trust/theseus-repo.root.json`) from your distribution:

```toml
[binary]
repo = "theseus-repo"
base = "https://mirror.example.org/theseus"
channel = "stable"
trust_root = "/etc/wright/trust/theseus-repo.root.json"
require_plan = "theseus-target-base"
```

Explicitly synchronize and verify the channel before installing or upgrading:

```sh
wright sync --binary --dry-run
wright sync --binary
wright upgrade --binary all --dry-run
wright upgrade --binary all
```

`wright sync --binary` walks `trust/root.v<N>.json` threshold rotations,
rejects staging mirrors, checks channel expiry and monotonic `seq` against
durable local state (`/var/lib/wright/binary-state/<repo>@<arch>.json`), verifies the
approval and `release.sig.json` signatures, and validates `binary-index.json`.
`install --binary` and `upgrade --binary` consume only that verified state and
fail closed if metadata has expired or the release has been revoked. Pass
`wright sync --binary --approval-id <SHA256>` to verify and pin one exact
approval explicitly.

### Static pinned release (CI / offline / frozen hosts)

Replace the example base URL and the release placeholder. Use an absolute local
directory containing `releases/` for an offline mirror. Optionally keep
`trust_root` set to enforce `revoked_releases` checks locally. A standalone
`--config` file must contain the same table itself.

```toml
[binary]
repo = "theseus-repo"
base = "https://mirror.example.org/theseus"
release = "<approved 64-character lowercase SHA-256>"
trust_root = "/etc/wright/trust/theseus-repo.root.json"
require_plan = "theseus-target-base"
```

Keep the base plan check on Theseus systems. It requires an installed,
native, same-name package for the configured architecture. Use a trusted
local mirror if the machine does not yet have a TLS trust store.

## Add a package

```sh
wright install --binary curl --dry-run
wright install --binary curl
```

The preview reads release metadata without fetching parts. The second
command downloads missing dependencies and the requested package. Only
explicit requests are marked manual. If a dependency needs an upgrade,
upgrade that package first. No plan synchronization or build is involved.

## Advance the release

Replace `binary.release` with the next independently approved ID, then
review the preview before applying changes.

```sh
wright upgrade --binary all --dry-run
wright upgrade --binary all
```

A named upgrade such as `wright upgrade --binary curl` also reconciles
dependencies and installed consumers affected by updated providers.
`all` follows binary installations and skips external and locally built
packages. For installations with no recorded build mode, it considers names
present in the release. A missing tracked package or required consumer stops
the upgrade. Manual and dependency reasons are preserved.

To change build mode, inspect `wright info --source curl` and preview
`wright switch --source curl --dry-run` or `wright switch --binary curl --dry-run`.
Review the affected consumers, then repeat without `--dry-run`. A switch can
replace the same version when changing mode. It still refuses a downgrade
or a different known repository.

Wright rejects downgrades, a changed archive at the same revision and
unprotected changes to locally edited package files in `/etc` and `/boot/efi`. Mount the writable FAT EFI system
partition at the target's `/boot/efi`. If this mount appears in the target
`/etc/fstab`, its device must resolve in the running system and match the
mounted partition. Leave room for the incoming files alongside the old ones. A release
that changes the bytes of an existing package must advance its version,
release or epoch. This includes changes introduced by the sealing tool.

The client checks all selected downloads before deployment. Each part
commits independently. A kernel may have committed while the boot image
still refers to the previous kernel. Avoid booting the incomplete system.

## Resume an interrupted system upgrade

Use a Live environment with Wright 5.11.1 or newer. Mount the same root,
any separate filesystems and its EFI partition. Keep the original database,
rollback directory and approved release ID. For a target at `/mnt/target`,
use the same binary repository configuration as the first attempt.

```sh
wright --root /mnt/target upgrade --binary all --dry-run
wright --root /mnt/target upgrade --binary all
wright --root /mnt/target upgrade --binary all --dry-run
```

Preview only reads the registry and checks selection. The write command
first recovers any unfinished part. If recovery fails, correct the reported
mount or I/O error and retry. Preserve the journal. Check that the final
preview has no remaining changes and verify the upgraded files with
`wright --root /mnt/target doctor --integrity-only` before reboot.
Changing the pin back alone does not undo an upgrade.

## Counted kernel upgrades

Use Wright 5.12.0 or newer for format 2 releases. When updating an older
machine, use the newer client from a verified Live environment. Preview
and apply `upgrade --binary all` against one approved release. Keep
the writable EFI partition mounted through completion. For distributions
using [counted UKIs](../adr/0086-counted-uki-upgrades.md), the next three
attempts can try the new image. A successful boot confirms the new entry.
The previous image and modules remain available for one generation.

After an unsuccessful boot, inspect the selected entry, remaining attempts
and health check on the installed system. A hung kernel can require a
manual restart. Do not remove the previous entry or the retained modules.
Further kernel rotation is blocked while the trial is unconfirmed.
Booting the previous image continues to use the updated root filesystem.
