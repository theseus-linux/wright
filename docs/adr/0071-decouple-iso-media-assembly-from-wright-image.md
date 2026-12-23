---
id: ADR-0071
title: "Decouple ISO Media Assembly from wright image"
status: accepted
date: 2026-12-23
scope: [cli, core/actions]
superseded_by: null
negative_knowledge: true
---

# ADR-0071: Decouple ISO Media Assembly from `wright image`

- Status: Accepted (refines [ADR-0064](0064-system-closure-boot-contract-and-image-output.md))
- Date: 2026-12-23
- Extends: [ADR-0064](0064-system-closure-boot-contract-and-image-output.md), [ADR-0069](0069-atomic-orthogonal-cli-surface.md)

---

## Context and Problem Statement

[ADR-0064](0064-system-closure-boot-contract-and-image-output.md) introduced `wright image` with two output formats: `squashfs` (exporting a launched root filesystem) and `iso` (assembling a bootable GRUB BIOS/UEFI LiveCD ISO via `grub-mkrescue`).

In practice, live media engineering has been cleanly separated into a dedicated downstream distribution repository (`theseus-live`), which owns bootloader menus, initramfs assembly, BIOS/UEFI El Torito verification, QEMU boot testing, and release candidate packaging. Keeping ISO assembly inside Wright causes two structural problems:

1. **Duplicated and rigid bootloader policy.** Wright hardcoded `LiveOS/rootfs.squashfs`, a fixed `boot/grub/grub.cfg` template, `root=live:CDLABEL=...`, and `grub-mkrescue` flags inside the package manager binary. Real live distributions require templated menus, custom initramfs hooks, multiple boot entries, and firmware-specific checks that do not belong in a generic package manager.
2. **Blurred responsibility boundary.** Wright's responsibility ends at building, converging, verifying, and exporting a self-contained root filesystem (`wright launch` + `wright image --format squashfs`). Bootable media layout (ISO9660, cloud disk images, installer media) is a downstream distribution product concern.

## Decision

Remove ISO media assembly from `wright image` cleanly, with zero legacy compatibility shims:

1. **`wright image` becomes a pure RootFS image exporter.**
   - Retains `--format squashfs` (now the default format), `--output`, `--manifest`, `--keep-build-state`, `--dry-run`, `--force`, and `mksquashfs` execution.
   - Continues to load `var/lib/wright/system.toml`, verify any declared `[boot]` contract artifacts exist in the staged root, exclude build state directories by default, and emit `<output>.wright-image.toml` with the SHA-256 digest and system closure metadata.
2. **Remove all ISO-specific code and CLI surface from Wright.**
   - Remove `ImageFormat::Iso`, `ImageFormatArg::Iso`, `--label`, `--grub-mkrescue`, `ImageTools::grub_mkrescue`, `ImageManifest::label`, `validate_iso_boot`, `build_iso_dir`, `print_iso_plan`, and `copy_boot_file`.
3. **Preserve `wright launch` and `[boot]` contracts unchanged.**
   - `wright launch` remains the core system-closure bootstrapper for physical installations, containers, chroots, and live-image staging roots.
   - `[boot]` contracts in folios and `system.toml` remain valid system metadata consumed by downstream media assemblers (`theseus-live`).

## Rejected Alternatives

### Keep `wright image --format iso` as a Deprecated Compatibility Alias

Retaining a parallel `grub-mkrescue` implementation inside Wright guarantees drift against `theseus-live`, keeps an external bootloader tool coupling in the package manager, and violates Wright's clean-break CLI policy ([ADR-0069](0069-atomic-orthogonal-cli-surface.md)). Rejected.

### Remove `wright image` Entirely (Including `squashfs`)

Exporting a launched rootfs into a reproducible SquashFS artifact while excluding Wright's internal build-state directories (`parts`, `store`, `sources`, `ledger`, `locks`, `workshop`) and binding the SHA-256 to `system.toml` is directly tied to Wright's directory layout contract and is actively consumed by `theseus-live`. Keeping `wright image --format squashfs` provides a clean, narrow handoff boundary. Rejected.

### Remove `wright launch` Alongside ISO Assembly

`wright launch` constructs and converges any self-contained target rootfs (physical installs, containers, chroots, and staging roots) and is deeply coupled to dependency resolution, sandboxing, CAS caching, and `wright.db`. It is core package-manager infrastructure, not media assembly. Rejected.

## Consequences

- **Positive:** Single source of truth for ISO assembly in `theseus-live`; simpler, smaller `wright image` implementation with zero `grub-mkrescue` or GRUB menu coupling; clear three-stage distribution boundary (`wright launch` → `wright image --format squashfs` → `theseus-live`).
- **Negative:** Breaking CLI change for any caller passing `wright image --format iso` or `--label`; callers must use a downstream media assembler such as `theseus-live`.
