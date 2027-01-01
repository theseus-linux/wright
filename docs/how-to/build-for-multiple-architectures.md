# How to build for multiple architectures

1. Declare the tested targets in your plan.

   ```toml
   arch = ["x86_64", "aarch64"]
   ```

2. Use `${ARCH}` in stage scripts and source paths. Configure the compiler, SDK and target sysroot for each build. Wright selects the recipe target and labels the resulting archives. Your toolchain must produce matching machine code.

3. Set `[general].arch` in each builder configuration. For example, with a configured AArch64 toolchain, preview and build a plan with an environment override.

   ```sh
   WRIGHT_GENERAL__ARCH=aarch64 wright build --dry-run demo
   WRIGHT_GENERAL__ARCH=aarch64 wright build --package demo
   ```

4. Inspect the archive name and test the resulting package on the selected target. Use separate installation roots for different architectures. Keep each target's binary mirror and trust root together in its [configuration](../reference/configuration.md#binary-repository).

5. For a shared UEFI folio, use a [boot path placeholder](../reference/folio-manifest.md#boot-optional) such as `/boot/efi/EFI/BOOT/BOOT${EFI_ARCH_UPPER}.EFI`. `wright provision` records the resolved path for future `wright doctor` checks.
