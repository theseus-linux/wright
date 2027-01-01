# How to Bootstrap a New System

`wright provision` fills an empty mount point with a complete, self-contained
Wright system.  This guide covers the end-to-end process: preparing the target,
choosing a provisioning strategy, executing the bootstrap, and verifying the result.

For the design rationale, see [Provisioning Design](../explanation/provision-design.md).

## Prerequisites

Before provisioning, prepare the target root yourself: partition the disk, format
it, and mount it (e.g. at `/mnt/new`).  `wright provision` does not partition
disks — it fills a mounted root. By default `--root` must be a mount point; use
`--allow-directory` only for image staging or tests. A non-empty directory that
is not already a Wright target requires `--allow-nonempty`; a fresh ext4
`lost+found` directory is ignored.

If the target is hosted on infrastructure that supplies a kernel and bootloader
(VPS, container image), declare those as `[[provide]]` entries in your folio so
dependency checks pass without Wright trying to install them.

The host must have a working toolchain matching the target's architecture.
If the target uses a different libc or architecture, build a seed system on a
matching host first.

## Choose a Provisioning Strategy

| Strategy | Command | When to use |
|----------|---------|-------------|
| **Folio file** | `wright provision --root <root> --folio <file>` | The folio fully describes the system. One command, one artifact. |
| **Folio reference** | `wright provision --root <root> --plans <repo> @<name>` | Folios come from each plan repository's `folios/`. Composable: `@base @desktop`. |
| **Plan names** | `wright provision --root <root> --plans <dir> <names...>` | Ad-hoc or experimental target. No folio needed. |

## Strategy 1: Provision from a Folio File

A folio file (`<name>.toml`) names every plan in the system, declares external
assumptions, and optionally runs post-provision hooks for system configuration.
Point `--folio` at it directly:

```bash
wright provision --root /mnt/new --folio ./core.toml
```

This is the simplest path: one file fully describes the target.

### Example folio for a minimal container

```toml
[folio]
name    = "container-base"
version = "2026.05"
plans   = ["glibc", "bash", "coreutils", "sed", "gawk", "grep", "tar", "gzip", "openssl"]

[[provide]]
name    = "linux"
version = "6.12.0"

[[hook]]
stage  = "post-provision"
script = "echo container > $ROOT/etc/hostname"
```

### Example folio for a bare-metal workstation

```toml
[folio]
name    = "desktop"
version = "1"
plans   = [
    "glibc", "bash", "coreutils", "util-linux",
    "e2fsprogs", "eudev", "kmod", "procps-ng",
    "openssl", "curl", "wget",
    "mesa", "libdrm", "libinput", "libxkbcommon",
    "wayland", "wayland-protocols", "wlroots",
    "sway", "foot", "firefox",
]

[[provide]]
name    = "linux"
version = "6.12.0"

[[hook]]
stage  = "post-provision"
script = """
echo "wright-desktop" > $ROOT/etc/hostname
ln -sf ../usr/share/zoneinfo/Asia/Shanghai $ROOT/etc/localtime
echo "LANG=en_US.UTF-8" > $ROOT/etc/locale.conf
for svc in sshd dbus; do
    ln -sf /etc/sv/$svc $ROOT/var/service/$svc
done
"""
```

Declaring `linux` as provided means the kernel lives outside the target root
(a VPS or container). A self-booting bare-metal target instead needs a kernel
plan, a `finalize` hook, and a `[boot]` contract; see
[How to write a folio](write-a-folio.md).

See [How to write a folio](write-a-folio.md) for the complete folio format.

## Strategy 2: Provision from Folio References

Keep folios in the `folios/` directory of a plan repository. Use `--plans` to
search another repository first, for both its plans and its folios.

```bash
# Provision the @core folio from a repository checkout
wright provision --root /mnt/new --plans ./repo @core

# Compose multiple folios
wright provision --root /mnt/new --plans ./repo @base @desktop

# Mix folios with explicit plan names
wright provision --root /mnt/new --plans ./repo @core vim curl
```

Without `--plans`, Wright uses the configured `[[repos]]` / `repos.d/` (or
`plans_dir` and `extra_plans_dirs` when `[[repos]]` is empty):

```bash
wright provision --root /mnt/new @core
```

### How folios are discovered

When you write `@core`, Wright searches:

1. `<DIR>/folios/core.toml` for the repository passed to `--plans`, when set
2. `<repo.path>/folios/core.toml` for each configured `[[repos]]` / `repos.d/` entry in order (or `<plans_dir>/folios/core.toml` followed by `extra_plans_dirs` when `[[repos]]` is empty)

The first match wins.

## Strategy 3: Provision with Explicit Plan Names

For quick experiments or ad-hoc target roots, name the plans directly.
Wright resolves dependencies, computes build waves, and installs everything:

```bash
wright provision --root /mnt/new --plans ./plans bash coreutils glibc gcc
```

This path uses no folio — no assumptions, no post-install config.  It is
useful for testing a small set of plans in isolation before writing a folio.

## What Provisioning Does

Regardless of the strategy, `wright provision` runs the same sequence:

1. Refuses `/` as the target root and validates the target (mount point,
   non-empty policy, free space).
2. Creates the target directory skeleton (`var/lib/wright/`, `etc/wright/`,
   `var/log/wright/`).
3. Redirects the registry, `work_dir`, `packages_dir`, source cache, logs, and
   ledger under the target root — no host pollution, and resolution reads the
   target registry, not the host's.
4. Copies plan directories, referenced folio manifests, and the executor
   directory into the target by comparing size, mtime, and content bytes;
   removes entries in the target that no longer exist on the host.
5. Writes `/etc/wright/config.toml` inside the target, pointing all paths at
   target-local directories. The target can run wright itself only if a plan
   installs a binary built for its architecture and libc; a host glibc binary
   is not sufficient for a musl target.
6. Validates `[[provide]]` entries during planning and commits them in one
   transaction in the target database once resolution succeeds. `provide` is a
   dependency assertion; it does not copy files.
7. Drives the full `resolve → fetch → build → package → install` pipeline wave by wave.
8. Runs `post-provision` hooks on the host and `finalize` hooks inside the target
   (hostname, locale, services, bootloader, initramfs, fstab).
9. With `--exact`/`--prune`, enforces the folio as a closed-world plan set.
10. Verifies the `[boot]` contract and writes `var/lib/wright/system.toml`.

After provisioning, the target has a fully populated `wright.db`.  Running
`wright list --root /mnt/new` shows every installed part with its origin.

## Dry-Run First

Before provisioning, verify what would happen:

```bash
wright provision --root /mnt/new --folio ./core.toml --dry-run
wright provision --root /mnt/new --plans ./plans @core --dry-run
wright provision --root /mnt/new --plans ./plans @core --dry-run --json
```

The dry-run prints the resolved plan order, hooks, and boot contract (or emits
a format-1 JSON document with `--json`) — without writing any files.

## Re-Running Provisioning (Convergence)

`wright provision` is convergent.  If a previous run was interrupted or you
changed a plan on the host, re-run the same command:

```bash
wright provision --root /mnt/new --folio ./core.toml
```

- Plans already installed and matching their source are **skipped**.
- Missing plans are **built and installed**.
- Changed plans are **rebuilt** (`fetch → build → package → install`).
- Plan files in the target are **re-synced** if they differ from the host.
- Stale files in the target that no longer exist on the host are **removed**.

This means an interrupted run (network failure, power loss, disk-full) is
recovered by re-running the same command.  Stage-level checkpointing means
individual plans resume from their last completed stage.

## Forcing a Rebuild

To force every plan to rebuild and reinstall, even if already present:

```bash
wright provision --root /mnt/new --folio ./core.toml --force
```

## Verifying the Result

After provisioning completes, verify the target from the host:

```bash
# List every installed part
wright list --root /mnt/new --long

# Full health check
wright doctor --root /mnt/new

# File integrity check
wright doctor --files --root /mnt/new
```

All three should report clean immediately after a successful provision. Boot
contracts are verified by `doctor`; a target without one is treated as a
userspace-only system.

## Exporting a RootFS Image

Once a target root is provisioned and its boot contract is satisfied, export it as
a read-only squashfs rootfs image without rebuilding:

```bash
wright image --root /mnt/staging --format squashfs --output rescue.squashfs
```

SquashFS export requires `mksquashfs` on the host. Build state (`parts`,
`store`, `sources`, ledger, hook markers, workshop, logs) is excluded unless
`--keep-build-state` is passed. The image manifest is written next to the
output and records the system manifest plus the output SHA-256.

Bootable media assembly (ISO9660 layout, GRUB/UEFI menus, live initramfs
packaging, and signing) is deliberately handled by downstream distribution
tooling such as `theseus-live`
([ADR-0071](../adr/0071-decouple-iso-media-assembly-from-wright-image.md)).

For a persistent rescue USB, prefer provisioning directly onto the mounted USB
and maintaining it with `wright upgrade`; see
[Provisioning Design](../explanation/provision-design.md#system-images).

## Inspecting the Target

The target is self-contained.  Examine it directly:

```bash
# The target has its own database
ls -lh /mnt/new/var/lib/wright/wright.db

# Plans were mirrored into the target as a sharded-v1 repository
ls /mnt/new/var/lib/wright/repo/plans/

# Folios were mirrored into the same repository
ls /mnt/new/var/lib/wright/repo/folios/

# The target's own config.toml
cat /mnt/new/etc/wright/config.toml
```

## Booting Into the Target

After provisioning and verification, the target is ready to boot.  The exact steps
depend on the environment:

**Bare metal / VM:**

Declare a `[boot]` contract in the folio and install the bootloader in a
`finalize` hook. Provisioning then fails unless the declared kernel, initramfs,
bootloader, and required paths exist:

```toml
[boot]
kernel = "/boot/vmlinuz"
initramfs = ["/boot/initramfs.img"]
bootloader = "/boot/efi"
required_paths = ["/etc/fstab"]

[[hook]]
stage = "finalize"
script = """
grub-install --target=x86_64-efi --efi-directory=/boot/efi --boot-directory=/boot --removable
dracut --force
grub-mkconfig -o /boot/grub/grub.cfg
"""
```

Then verify from the host:

```bash
wright doctor --root /mnt/new
```

`doctor` reports a boot-contract failure as an issue and audits `/boot` for
targets that declared one.

**Container (chroot):**

```bash
chroot /mnt/new /bin/bash
wright list       # runs inside the target, using the target's own database
wright doctor
```

**Container image (OCI):**

```bash
tar -C /mnt/new -c . | docker import - my-image:latest
```

## When to Use `wright db provide` Instead

`wright provision` is for filling a **fresh** target.  If Wright is being added to
an **existing** LFS-style system that you built by hand and you only need to
register what is already on disk, use `wright db provide` directly:

```bash
wright db provide --file /etc/wright/bootstrap.txt
```

See the [CLI reference](../reference/cli-reference.md#wright-db-subcommand).

## Replacing Provided Parts

If your folio declared `[[provide]]` entries (e.g. a host-supplied kernel) and
you later build a Wright-managed replacement, install it normally into the
target:

```bash
wright install --root /mnt/new linux
```

The provided record is replaced by a fully-managed part entry.

## Troubleshooting

**Provisioning refuses `/`:**
The target root must be a separate mount point.  Mount the target first:
`mount /dev/sda1 /mnt/new`.

**Build fails with "command not found":**
The host needs a working toolchain matching the target architecture.  If
cross-compiling, build a seed system on a matching host first.

**Dependency check fails on provided parts:**
Ensure every external part (kernel, bootloader, host toolchain) is listed in
`[[provide]]`.  Provisioning validates and registers them before any plan builds.

**Provisioning ran out of disk space:**
Free space on the target mount, then re-run the same command.  Completed waves
are not rebuilt; provisioning resumes where it stopped.

**Host `packages_dir` is polluted after provisioning:**
This should not happen — `work_dir` and `packages_dir` are redirected under the
target root.  If it does, check that `--root` was passed and is not `/`.
