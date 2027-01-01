# How to reproduce a release image

Use a fixed Wright revision, a pinned build toolchain and the same source
archives and plan repository for both attempts. Choose the release epoch
once and record it with the release inputs. Keep the same value for build,
provision and image export.

1. Export the release time as Unix seconds, for example
   `export SOURCE_DATE_EPOCH=946684800`. The equivalent setting in a
   dedicated release configuration is `SOURCE_DATE_EPOCH = "946684800"`
   under `[build.env]`. Keep both values identical if both are set.
2. Build the packages in two empty workspaces using
   `wright build --no-cache --package --package-set "$package_set"` with the
   same plans. Compare the archive hashes and `manifest.json`. For a prebuilt
   release, start with two copies of the same verified package set.
3. Create two fresh target roots. Use a configuration with a self-contained
   guest toolchain and the required executors. For example, run the following
   in an isolated build environment with provisioning privileges. Set `repo`,
   `package_set`, `folio` and `config` to your release inputs.

```sh
set -eu
for run in first second
do
    mkdir -p "$run/root"
    wright --config "$config" --root "$PWD/$run/root" provision \
        --allow-directory --exact --plans "$repo" --isolated-plans \
        --package-set "$package_set" --no-build "@$folio"
    wright --config "$config" --root "$PWD/$run/root" image \
        --format squashfs --output "$PWD/$run/rootfs.squashfs"
done
cmp first/root/var/lib/wright/system.toml second/root/var/lib/wright/system.toml
cmp first/rootfs.squashfs second/rootfs.squashfs
cmp first/rootfs.squashfs.wright-image.toml second/rootfs.squashfs.wright-image.toml
```

4. Expect all three comparisons to exit successfully. Check the payload
   bytes, executable modes, tool versions, locale, working paths and
   generated files if the archives or images differ. Leave
   `--keep-build-state` off to exclude local audit logs and caches.
5. Inspect the exported registry with
   `unsquashfs -cat first/rootfs.squashfs var/lib/wright/wright.db > check.db`
   and `sqlite3 check.db 'PRAGMA integrity_check'`. Expect `ok`.
   Keep the original provisioned registry for local audit records.

See the [release epoch settings](../reference/configuration.md#release-epoch)
and [decision record](../adr/0078-release-epoch.md).
