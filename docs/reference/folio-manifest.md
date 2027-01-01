# Folio Manifest (`<name>.toml`)

Reference for the folio manifest format consumed by `wright provision` and
`wright install`.

A folio is a declarative list of plans that form a coherent system (a
minimal base, a development workstation, a container image, …).  It
contains no pre-built artefacts — only plan names, external assumptions,
optional post-provision/finalize hooks, and an optional boot contract.

Unknown keys and tables are rejected at parse time.

## File Location

Folio files are bare TOML files named after the folio: `core.toml`,
`desktop.toml`, etc.  They live in the `folios/` directory of a plan
repository, next to its plans
([ADR-0067](../adr/0067-folios-live-in-plan-repositories.md)):

```
/var/lib/wright/repo/
├── repo.toml
├── plans/        ← plan recipes (per-part)
│   ├── gl/glibc/plan.toml
│   └── ba/bash/plan.toml
└── folios/       ← system recipes (per-system)
    ├── core.toml
    └── desktop.toml
```

`@name` resolves to `<root>/folios/<name>.toml` in the first plan root that
has it: `wright provision --plans <DIR>` (if given), then configured `[[repos]]` /
`repos.d/` in order (or `plans_dir` and `extra_plans_dirs` when `[[repos]]` is
empty, [ADR-0070](../adr/0070-declarative-plan-repositories-and-sync.md)). A
folio name follows the plan-name rule
(`[a-z0-9][a-z0-9._+-]*`), and the file must declare that name in
`[folio].name`. `folios/` holds nothing but folio files; `wright lint` rejects
anything else, and checks that every listed plan exists.

## `[folio]` (required)

| Field         | Type            | Required | Default | Description                                  |
|---------------|-----------------|----------|---------|----------------------------------------------|
| `name`        | string          | yes      | —       | Folio identifier; used in `@name` references |
| `version`     | string          | yes      | —       | Free-form version label                      |
| `description` | string          | no       | `""`    | Human-readable summary                       |
| `plans`       | list of strings | no       | `[]`    | Plan names to forge and deploy               |

`version` is not compared or resolved.  Bump it when the folio's plan list
or configuration changes.

```toml
[folio]
name        = "core"
version     = "1.0"
description = "Minimal usable system"
plans       = ["glibc", "bash", "coreutils", "openssl"]
```

## `[[provide]]` (optional, repeatable)

Parts the target system is expected to provide but which Wright did not
deploy.  Common examples: the kernel on a VPS, the host toolchain during
LFS bootstrap, a pre-installed bootloader.

Each entry is recorded in the target database via `wright db provide` before
any plans are built, so dependency checks pass.

| Field     | Type   | Required | Description                          |
|-----------|--------|----------|--------------------------------------|
| `name`    | string | yes      | Part name to assume as provided      |
| `version` | string | yes      | Version string for the provided part |

```toml
[[provide]]
name    = "linux"
version = "6.12.0"
```

## `[[hook]]` (optional, repeatable)

Shell scripts executed after all plans are built and deployed.

| Field     | Type    | Required | Description |
|-----------|---------|----------|-------------|
| `stage`   | enum    | yes      | `"post-provision"` (host) or `"finalize"` (target chroot); unknown values are errors |
| `script`  | string  | yes      | Shell command to execute |
| `timeout` | integer | no       | Wall-clock limit in seconds; defaults to 600 |
| `once`    | bool    | no       | Skip a completed hook on a converged rerun; defaults to `true`. Set `false` to run on every provision |

`post-provision` hooks run on the host under `sh -c`; both `$WRIGHT_ROOT` and
`$ROOT` are set to the target root path. They are **not** sandboxed.

`finalize` hooks run inside the target after all plans are deployed, in a
private mount namespace with `/dev`, `/proc`, and `/sys` bound, then `chroot`.
They require root and are the supported place for bootloader installation,
initramfs generation, and `fstab` writing. Plan-level transaction hooks do not
run during provisioning.

```toml
[[hook]]
stage  = "post-provision"
script = """
echo "myhost" > $ROOT/etc/hostname
ln -sf ../usr/share/zoneinfo/UTC $ROOT/etc/localtime
echo "LANG=en_US.UTF-8" > $ROOT/etc/locale.conf
ln -s /etc/sv/sshd $ROOT/var/service/sshd
"""

[[hook]]
stage   = "finalize"
timeout = 900
script  = """
grub-install --target=x86_64-efi --efi-directory=/boot/efi --boot-directory=/boot --removable
dracut --force
grub-mkconfig -o /boot/grub/grub.cfg
"""
```

## `[boot]` (optional)

Boot contract for a target that must boot on its own. Paths are absolute
inside the target.

| Field            | Type     | Required | Description |
|------------------|----------|----------|-------------|
| `kernel`         | string   | no       | Kernel path; must be a non-empty regular file |
| `initramfs`      | array    | no       | Initramfs paths; each must be a non-empty regular file |
| `bootloader`     | string   | no       | Bootloader file or directory path |
| `required_paths` | array    | no       | Additional files or directories that must exist |
| `cmdline`        | string   | no       | Kernel command line recorded in the boot contract for downstream image assemblers |

- `wright provision` expands these placeholders in `kernel`, `initramfs`, `bootloader` and `required_paths` before verification and storage.

| Placeholder | x86-64 | ARM64 |
|---|---|---|
| `${ARCH}` | `x86_64` | `aarch64` |
| `${EFI_ARCH}` | `x64` | `aa64` |
| `${EFI_ARCH_UPPER}` | `X64` | `AA64` |

A declared contract that is not satisfied fails provisioning. `wright provision` stores the
contract at `/etc/wright/boot.toml`; `doctor` verifies it and, for targets
with a contract, includes `/boot` in the audit scope. Declared paths and
declared directories are treated as known state; declare a directory such as
`/boot/grub` when a tool generates files beneath it.

```toml
[boot]
kernel = "/boot/vmlinuz"
initramfs = ["/boot/initramfs.img"]
bootloader = "/boot/efi"
required_paths = ["/etc/fstab"]
cmdline = "quiet root=live:CDLABEL=WRIGHT_LIVE"
```

## Full Example

```toml
[folio]
name        = "container-base"
version     = "2026.05"
description = "Minimal container image"
plans = [
    "glibc",
    "bash",
    "coreutils",
    "sed",
    "gawk",
    "grep",
    "tar",
    "gzip",
    "openssl",
]

[[provide]]
name    = "linux"
version = "6.12.0"

[[hook]]
stage  = "post-provision"
script = "echo container > $ROOT/etc/hostname"
```

## Related

- [How to write a folio](../how-to/write-a-folio.md)
- [Provisioning design](../explanation/provision-design.md)
