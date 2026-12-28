# Install and upgrade binary packages

Use a Wright client whose `wright install --help` lists `--binary`.
Get the mirror address and approved release ID from your distribution.
The ID is the SHA-256 of a verified, signed `SHA256SUMS` file. Obtain it
through a trusted channel independent of the mirror. Wright checks that
pin locally. A valid digest alone gives no evidence of how recent a
release is.

## Configure Theseus Core

Create `/etc/wright/conf.d/90-binary.toml` with these settings. Replace
the example base URL and the release placeholder. Use an absolute local
directory containing `releases/` for an offline mirror. A standalone
`--config` file must contain the same table itself.

```toml
[binary]
repo = "theseus-core"
base = "https://mirror.example.org/theseus"
release = "<approved 64-character lowercase SHA-256>"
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
`all` selects installed names present in the release. Existing installation
origins are retained. Unrelated packages remain installed. A known
consumer missing from the new release blocks the change.

Wright rejects downgrades, a changed archive at the same revision and
unprotected changes to locally edited package files in `/etc`. Mount
the EFI system partition before updating installed EFI files. A release
that changes the bytes of an existing package must advance its version,
release or epoch. This includes changes introduced by the sealing tool.

The client checks all selected downloads before deployment. Each part
commits independently. After an interrupted delivery, inspect the system
and rerun against the same approved release. Changing the pin back alone
does not undo an upgrade.
