# Synchronize a plan repository

Use a distribution profile compatible with the machine's architecture, C
library and compiler runtime. Choose a publisher you trust to supply build
scripts and installation hooks. A successful lint checks structure only.

## Configure the default remote source

Wright keeps its binary distribution-agnostic (no URL is hardcoded in code),
while **packaged installations for ordinary users should default to a signed
remote Git `plans` repository** shipped via a drop-in in
`/etc/wright/repos.d/50-official.toml` (see `packaging/50-official.toml.example`
and `scripts/install.sh --repo-dropin`). Users update plans with `wright sync`
and compile/install locally without requiring a prebuilt binary mirror.

To configure a remote plan source manually, place a file like this in
`/etc/wright/repos.d/50-official.toml` (substituting the publisher's actual
HTTPS Git URL, branch or commit ref, and Ed25519 `allowed_signers` file):

```toml
name = "official"
path = "/var/lib/wright/repos/official"

[sync]
type = "git"
url = "https://example.org/distribution/plans.git"
ref = "stable"
depth = 1
require_https = true
verify_signatures = true
allowed_signers_file = "/etc/wright/trust/git-signers"
require_fast_forward = true
```

Plaintext `http://` and `git://` remotes are rejected by default (override only
for local testing with `allow_insecure_transport = true`). When
`allowed_signers` or `allowed_signers_file` is set, Wright verifies each target
commit's OpenSSH `SSHSIG` (Ed25519) signature natively in Rust without calling
external `gpg` or `ssh-keygen` binaries ([ADR-0087](../adr/0087-signed-git-sync-and-transport-policy.md)).
Enable `require_fast_forward = true` on release branches so a compromised remote
cannot roll back a managed checkout to an older signed revision.

Start with a new directory. To keep a local checkout ahead of this source,
declare it in `10-local.toml` with only `name` and `path`. Adding any
declarative repository replaces the fallback `plans_dir` search list.
The first matching plan or folio wins. Review shadowing with `wright lint`.

The first sync of an existing Git checkout requires a clean tree and a
fast-forward to the candidate. Wright fetches without a depth limit for
this check, which can transfer extra history. New clones and later syncs
use the configured depth.

## Preview and activate

Run the following as the owner of the configured repositories with access
to Wright's lock directory. A preview contacts the remote and needs
temporary disk space. It leaves the configured directories unchanged.

```sh
wright sync official -n --json
wright sync official
wright upgrade all -n
```

A branch can move between the preview and activation. Set `ref` to the
reviewed full commit before syncing when exact identity matters. Use
`wright upgrade all` only after reviewing the system changes. Neither
building nor installing refreshes plan repositories implicitly.

## Recover a checkout

```sh
wright sync --rollback official -n
wright sync --rollback official
```

Rollback uses the previous locally retained commit. It needs no remote,
and it leaves installed parts, the registry and the configured ref alone.
A second rollback exchanges the two revisions again. Pin the known good
commit to avoid reactivating a broken upstream on the next sync. Recover
deployed files separately from verified archives or a system backup.

Keep edits and commits in a separate local repository. `--force` can discard
local work and cannot be combined with rollback. If an older provision left a
nonempty directory without Git metadata, preserve it, configure a fresh
managed path and compare the two before retiring the old mirror. A freshly
provisioned remote mirror can instead roll back to its generated offline
baseline after its first update.

## Check a candidate as a maintainer

Use a standalone configuration pointing only at the clean candidate tree.
An isolated checkout catches missing files that exist only in the author's
working directory. Run normal lint on the whole tree and strict lint on
changed plans, including plans with changed local files. Use full strict
lint to audit inherited unpinned inputs.

```sh
wright --config ./ci.toml lint --json
wright --config ./ci.toml lint --strict --json -- zlib curl
wright --config ./ci.toml build --fetch zlib curl
```

A targeted check cannot account for a deleted plan that no longer resolves.
Review removals and run full dependency checks before publishing. A source
digest records the expected bytes. Verify their origin before pinning.
Rehearse builds, upgrades and a reboot in a disposable system matching the
supported ABI. Advance the release branch to the tested commit only after
these checks succeed.
