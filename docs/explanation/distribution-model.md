# Distribution model

A **repository** names a maintained collection of plans. A **plan** describes
how to build one or more outputs. A **part** carries one deployable output.
Wright installs parts into a single registry whether the build ran locally or
on a publisher's machine. [ADR-0089](../adr/0089-repository-and-delivery.md)
describes the contract.

## Choosing a build location

| Request | Selection |
| --- | --- |
| `wright install zlib` | Use configured plans and local build caches. |
| `wright install --binary zlib` | Use a verified binary release for the complete selection. |
| `wright install --prefer-binary zlib` | Try one name in the verified release. Only an absent entry permits local resolution in the same repository. |
| `wright install ./zlib.wright.tar.zst` | Deploy a file supplied and trusted by the operator. |

Packaged systems can ship a [signed Git repository](../how-to/sync-repositories.md).
Distributions may additionally offer [binary releases](../how-to/use-binary-packages.md).
The trust anchors for Git and binary releases are independent. A repository
name or a URL in an archive confers no authority. Verification failures,
network failures, incompatible dependencies and revoked releases stop the
operation. Wright never uses them as permission to run a recipe.

## Finding the deployed recipe

Run `wright info zlib --source --json` to inspect recorded evidence, including
the owning plan, archive digest, architecture, delivery method and available
repository identifiers. Use `wright info zlib --plan` for the exact recorded
recipe and `wright doctor` to diagnose local drift. An output can be selected
by its qualified name when a plan produces several parts.

The plan snapshot covers the original TOML. Rebuilding can also require
patches, generated artifacts, an MVP override, compilers and the target
sysroot. The release descriptor can identify the reviewed input snapshot
for that release. A cached archive may have been created earlier. A local
path, dirty checkout or old installation can leave fields unknown.
Wright never executes the audit snapshot or follows a remote inferred from it.

## Maintaining a mixed system

`wright upgrade all` leaves binary-tracked parts to `wright upgrade --binary all`.
The binary command in turn skips locally built plans as initial targets.
A required incompatible dependency from the other mode blocks the operation.
Older records and offline archive deployments can still be adopted by normal
upgrades subject to the available repository and version checks.

To change modes, configure the corresponding source explicitly. Preview
both the requested plans and affected consumers.

```sh
wright sync
wright switch --source zlib --dry-run
wright switch --source zlib
wright sync --binary
wright switch --binary zlib --dry-run
wright switch --binary zlib
```

A source switch rebuilds even at the same version. A binary switch can
replace a local build at the same version with the verified publisher's
bytes. A publisher changing an existing binary revision still needs a new
version or release. A switch cannot authorize a downgrade or a change of
known repository identity. Binary releases currently require one same-name
output per plan. Use `all` only when the destination covers the installed set.

A preview checks selection and locally available inputs. It cannot establish
that compilation, downloading, hooks, or boot will succeed. Keep the selected
Git commit and release pin fixed while recovering from an interruption.
Deployments commit per part. After correcting the failure, repeat the same
switch to reconcile consumers, then verify the root before rebooting.
A [system image](../adr/0071-decouple-iso-media-assembly-from-wright-image.md)
captures one deployed root and has its own recovery contract.
