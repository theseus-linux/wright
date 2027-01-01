# CLI Reference

Wright provides a single unified `wright` binary. All functionality is accessed
through **14 atomic, orthogonal subcommands** organized strictly by privilege
class ([ADR-0044](../adr/0044-command-privilege-classes-and-read-only-query-path.md),
[ADR-0069](../adr/0069-atomic-orthogonal-cli-surface.md),
[ADR-0070](../adr/0070-declarative-plan-repositories-and-sync.md)):

- **System Management (`System`)** — mutate target rootfs and/or `wright.db`
- **Build & Workspace (`Local`)** — operate exclusively on local build workspaces, caches, or image files
- **Inspect & Diagnostics (`Read`)** — 100% read-only introspection and static validation

## Command Privilege Classes

Every command belongs to **exactly one** class, with no mixed-privilege flags:

| Class | Guarantee | Commands |
|-------|-----------|----------|
| **System** | Mutates the live/target root and/or the installed-state database; runs crash recovery and migrations (except dry runs). Requires privilege. | `install`, `upgrade`, `switch`, `remove`, `provision`, `db` |
| **Local** | Writes only local build workspaces, part archives, source/CAS caches, plan repositories, logs, or explicit image files. Never mutates live root or `wright.db`, runs no crash recovery. | `build`, `image`, `clean`, `sync` |
| **Read** | Never writes. Opens the database strictly read-only, creates no files, takes no process lock, runs no migrations or crash recovery. Safe for unprivileged users and concurrent with builds. | `list`, `info`, `doctor`, `lint` |

A Read command against a missing database fails cleanly rather than creating
one; run an install or `wright db snapshot` to initialize state first.

## Global Options

| Flag | Description |
|------|-------------|
| `--config <PATH>` | Load configuration from this file instead of `/etc/wright/` |
| `--db <PATH>` | Override the system database path |
| `--root <DIR>` | Alternate target root directory (required for `provision` and `image`) |
| `-v`, `-vv` | Increase log verbosity (`-v` = debug / subprocess stream, `-vv` = trace; default is info) |
| `--quiet` | Reduce log output to warnings and errors only |
| `--color <MODE>` | ANSI colour policy: `auto`, `always`, or `never`; `auto` requires a TTY and an unset `NO_COLOR` |

All global options may appear before or after the subcommand. `-v` and
`--quiet` conflict.

`--root` semantics are explicit: `provision` populates a target root from host
plan sources, while read commands (`list`, `info`, `doctor`) and `db` maintenance
read that target's own plans, packages, and registry. `install`, `upgrade`, `switch`, and
`remove` root their installation and registry while using host plan sources and
package inventory unless `--config` overrides them.

Short flags are allocated globally and stay unique across commands:
`-f` = `--force`, `-n` = `--dry-run`, `-c` = `--fresh`, `-y` = `--yes`,
`-d` = `--deps`, `-r` = `--rdeps`, `-t` = `--tree`, `-l` = `--long`,
`-v` = `--verbose`.

## Errors and Exit Status

A failed command prints a gutterless diagnostic block on stderr and exits with
status `1`; no command calls `process::exit` mid-operation. Invalid
command-line syntax exits with status `2`. Interrupting with SIGINT exits with
status `130`.

Two read commands carry explicit machine exit contracts:

- `wright doctor` exits `0` when all selected checks pass and `1` when any
  issue is detected (suitable for CI gates).
- `wright info <path...>` (and `wright info --owner`) exits `1` when any given
  path is unowned; with `--json`, the JSON array is printed to stdout first.

---

## System Management

### `wright install <TARGET...>`

Install targets onto the system (`fetch → build → package → install`). Targets may
be plan names, plan directories, folio names prefixed with `@`, or pre-built
`.wright.tar.zst` archive paths.

Passing `.wright.tar.zst` archive paths, `--package-set <DIR>`, or `--no-build`
with plan/output names installs pre-built archives directly without invoking the
builder. Already-installed up-to-date plans are skipped (use `--force` to
rebuild and reinstall); already-installed outdated plans are rejected with a
prompt to run `wright upgrade`. Planning, preview, and folio `[[provide]]`
validation stay strictly read-only until confirmation succeeds.

```bash
wright install zlib
wright install zlib openssl
wright install zlib --fresh
wright install zlib --no-cache
wright install @core
wright install ./zlib-1.3.1-1-x86_64.wright.tar.zst
wright install --no-build zlib
wright install --package-set ./release
wright install --binary zlib --dry-run
wright install zlib --force
```

| Flag | Description |
|------|-------------|
| `--package-set <DIR>` | Verify and install an exact package set produced by `wright build --package --package-set <DIR>` |
| `-d`, `--deps [link\|runtime\|build\|all]` | Forward dependency domain to expand; omitting the flag follows all domains |
| `--deps-depth [N]` | Maximum depth for forward dependency expansion (`0` means unlimited; bare `--deps-depth` defaults to `0`) |
| `--prefer-binary` | For one name, allow a build from the same repository if a verified release lacks that name. All verification and transport errors stop the install. |
| `--binary` | Resolve package names and dependencies from the [pinned binary repository](../how-to/use-binary-packages.md) |
| `--no-build` | Install pre-built archives from `packages_dir` without building or expanding dependencies |
| `--nodeps` | Skip runtime dependency warnings when deploying archives or using `--no-build` |
| `-c`, `--fresh` | Wipe the forge workspace before building plans that need an install |
| `--no-cache` | Cold install: transactionally purge `source_dir` and CAS `store_dir` (keeping verified pinned `http` inputs), then rebuild from freshly fetched sources (ADR-0057) |
| `-f`, `--force` | Rebuild and redeploy even if up-to-date (or redeploy an archive) |
| `-n`, `--dry-run` | Resolve and print the flat execution preview without changing anything |
| `-y`, `--yes` | Skip the interactive transaction confirmation |

### `wright upgrade <TARGET...>`

Upgrade installed plans to the latest version along with reverse ABI
dependents (unless `--no-rdeps` is passed). Use `all` for plans following the selected mode. Binary and source builds require separate upgrade passes.

A plan counts as outdated when its version triple differs, `plan.toml` changed,
or any bundled local source file changed by content address (ADR-0055). With
`--no-cache`, `all` selects every eligible source plan for cold rebuild.

```bash
wright upgrade zlib
wright upgrade zlib --no-rdeps
wright upgrade zlib --deps-depth
wright upgrade zlib --rdeps-depth=1
wright upgrade all
wright upgrade all --no-cache
wright upgrade --binary all --dry-run
```

| Flag | Description |
|------|-------------|
| `-f`, `--force` | Force rebuild and redeploy even if the plan version matches |
| `-c`, `--fresh` | Wipe the forge workspace before building plans that need an upgrade |
| `--no-cache` | Cold rebuild: purge `source_dir` and CAS `store_dir`, bypassing all reuse |
| `-n`, `--dry-run` | Resolve and preview the upgrade set without building anything |
| `-y`, `--yes` | Skip interactive confirmation |
| `--deps-depth [N]` | Maximum forward dependency depth (`0` = unlimited; bare defaults to `0`) |
| `-r`, `--rdeps [link\|runtime\|build\|all]` | Reverse dependency domain to expand (defaults to `link`) |
| `--binary` | Upgrade named packages or `all` from a single pinned binary release |
| `--no-rdeps` | Disable reverse dependency expansion and rebuilds |
| `--rdeps-depth [N]` | Maximum reverse dependency depth (`0` = unlimited; bare defaults to `1`) |
| `--no-inhibit-rebuild` | Disable physical ABI probe rebuild inhibition |

### `wright switch (--source | --binary) <TARGET...>`

Transfer installed plans and affected consumers to a configured build
location. Accepts names or `all`, `-n/--dry-run` and `-y/--yes`. A switch
preserves installation reasons and rejects known repository changes and
downgrades. See [Maintaining a mixed system](../explanation/distribution-model.md#maintaining-a-mixed-system).

### `wright remove <TARGET...>`

Remove deployed parts using the universal plan/output identifier scheme
([ADR-0063](../adr/0063-bare-name-containment-resolution.md)):

| Form | Addresses |
|------|-----------|
| `plan` / `plan:*` | Every deployed output of the plan |
| `output` / `plan:output` | One deployed output |

```bash
wright remove zlib
wright remove networkmanager
wright remove networkmanager:libnm
wright remove zlib --recursive
wright remove zlib --cascade
```

| Flag | Description |
|------|-------------|
| `-f`, `--force` | Force removal even if other parts depend on this target |
| `--recursive` | Recursively remove all parts that depend on the target |
| `--cascade` | Also remove orphan dependencies no longer needed |
| `-n`, `--dry-run` | Preview the ordered removal plan without mutating anything |
| `-y`, `--yes` | Skip the multi-part removal confirmation |

### `wright provision`

Fill and converge a target rootfs from a folio manifest or explicit targets,
verifying the `[boot]` contract and running finalize hooks
([ADR-0064](../adr/0064-system-closure-boot-contract-and-image-output.md)).
Requires global `--root <DIR>`.

```bash
wright provision --root /mnt/new --folio ./core.toml
wright provision --root /mnt/new --plans ./plans @core
wright provision --root /mnt/new --plans ./plans --dry-run --json @core
wright provision --root /mnt/new --plans ./plans --no-cache glibc
```

For installer progress, set `WRIGHT_PROGRESS=jsonl-v2` on `wright provision`
and `wright doctor --verify`. Wright flushes one JSON object
per line to stdout as each package starts and finishes. Diagnostics stay on stderr.

```json
{"phase":"install","package":"musl","completed":0,"total":26,"done":false}
{"phase":"install","package":"musl","completed":1,"total":26,"done":true}
```

`phase` is `install` or `verify`. The counters track processed packages within
that phase across dependency batches. `done` refers to the named package.
Check the command exit status for the overall result, since hooks or
integrity checks can still fail. `doctor --verify --json` always writes a
single report and suppresses progress.

| Flag | Description |
|------|-------------|
| `--folio <FILE>` | Path to a single folio manifest (conflicts with `--plans`, `--isolated-plans`, and positional targets) |
| `--plans <DIR>` | Plan repository searched before configured repositories (repeatable) |
| `--isolated-plans` | Search only `--plans` repositories without appending host-configured repositories |
| `--package-set <DIR>` | Read-only verified package-set directory (`manifest.json` + `.wright.tar.zst` archives, repeatable) |
| `--no-build` | Offline provisioning: install strictly from `--package-set` archives or existing caches without building |
| `--sysroot <DIR>` | Isolated build sysroot used as the OverlayFS lower layer instead of host `/` |
| `--cross-sysroot` | Cross-bootstrap mode: mount `--root` read-only at `/sysroot` (`WRIGHT_SYSROOT=/sysroot`) inside host-tool isolation |
| `-n`, `--dry-run` | Preview selected plans, hooks, and boot contract without touching the target |
| `--json` | Emit a versioned format-2 JSON preview on stdout (requires `--dry-run`) |
| `-f`, `--force` | Rebuild, reinstall, and replay completed hooks |
| `-c`, `--fresh` | Wipe build workspaces before building |
| `--no-cache` | Cold provisioning: purge the target root's source cache and build cache |
| `--allow-directory` | Permit a plain directory that is not a mount point |
| `--allow-nonempty` | Permit a non-empty directory that is not already a Wright target |
| `--min-free-mib <MIB>` | Minimum free space required in MiB (`0` disables; default `64`) |
| `--exact` | Fail if the target contains installed plans outside the folio closure |
| `--prune` | Remove installed plans outside the folio closure |

### `wright db <SUBCOMMAND>`

Registry database administration and disaster recovery (ADR-0043, ADR-0069):

- **`wright db repair [--from-store] [-n] [--json]`** — Rebuild the registry
  index from package archives in `packages_dir` (and optionally orphaned CAS copies
  with `--from-store`).
- **`wright db snapshot [PATH] [--json]`** — Write a consistent standalone
  snapshot of `wright.db` (defaults to `<db>.backup`).
- **`wright db restore <BACKUP>`** — Replace `wright.db` with a previously
  written snapshot.
- **`wright db provide [PACKAGE] [VERSION] [--file <FILE>]`** — Register
  externally provided host packages (with no filesystem footprint) to satisfy
  dependency checks.

```bash
wright db repair
wright db repair --from-store -n
wright db snapshot /backup/wright.db.bak
wright db restore /backup/wright.db.bak
wright db provide glibc 2.41
```

---

## Build & Workspace

### `wright build <TARGET...>`

Build plans in sandboxed workspaces under `work_dir` without touching the live
root or database. Pass `--package` to package completed staging
trees into `.wright.tar.zst` archives in `packages_dir`, or combine with
`--package-set <DIR>` to publish a standalone directory and format-1 `manifest.json`.

```bash
wright build zlib
wright build --package zlib
wright build --package --package-set ./release zlib openssl
wright build zlib --force --fresh
wright build zlib --no-cache --dry-run
wright build freetype --until-stage=staging
wright info openssl --rdeps | wright build
```

| Flag | Description |
|------|-------------|
| `-c`, `--fresh` | Wipe the build workspace before building |
| `-f`, `--force` | Bypass stage checkpoints and re-run all pipeline stages |
| `--no-cache` | Cold build: purge source cache and build cache, bypassing all reuse |
| `-n`, `--dry-run` | Preview the execution plan (and cold-build purge set) without building |
| `--stage <NAME>` | Run only the specified pipeline stages (repeatable) |
| `--force-stage <NAME>` | Force re-run of a specific stage even if its checkpoint is valid |
| `--until-stage <NAME>` | Run a normal pipeline and stop after the specified stage |
| `--skip-check` | Skip the `check` stage |
| `--mvp` | Build using the MVP dependency set from `mvp.toml` |
| `--fetch` | Download sources only; do not build |
| `--package` | Package built staging trees into `.wright.tar.zst` archives and print their paths on success |
| `--package-set <DIR>` | With `--package`, write archives and a format-1 `manifest.json` into a new directory outside managed storage |
| `--sysroot <DIR>` | Isolated build sysroot used as the OverlayFS lower layer instead of host `/` |
| `--target-sysroot <DIR>` | Read-only target sysroot mounted at `/sysroot` inside host-tool isolation |

### `wright image`

Export a provisioned staging root (containing `var/lib/wright/system.toml`) into
a read-only rootfs image
([ADR-0064](../adr/0064-system-closure-boot-contract-and-image-output.md),
[ADR-0071](../adr/0071-decouple-iso-media-assembly-from-wright-image.md)).
Bootable media assembly (ISO9660, GRUB/UEFI menus) is handled by downstream
distribution tooling such as `theseus-live`.
Requires global `--root <DIR>`.

```bash
wright image --root /mnt/staging --format squashfs --output rescue.squashfs
```

| Flag | Description |
|------|-------------|
| `--output <FILE>` | Required. Output image path outside the source root |
| `--format squashfs` | RootFS image format (default `squashfs`) |
| `--keep-build-state` | Keep build/store/source/ledger/logs directories in the image |
| `--manifest <FILE>` | Manifest path (defaults to `<output>.wright-image.toml`) |
| `-n`, `--dry-run` | Print tool invocations without building |
| `-f`, `--force` | Replace an existing output file |

### `wright clean [TARGET...]`

Reclaim disk space across local workspaces and caches. With no flags, removes
build workspaces. Pass `-n`/`--dry-run` to preview exact paths and reclaimable
byte totals without deleting anything.

```bash
wright clean
wright clean hello --archives
wright clean --stale
wright clean --store --sources --older-than-days 30
wright clean --ledger --keep-builds 5
wright clean --all -n
```

| Flag | Description |
|------|-------------|
| `--archives` | Also remove package archives for the scoped plans |
| `--stale` | Remove only superseded (non-latest) archive versions; skips workspaces |
| `--store` | Remove orphaned CAS store entries not hard-linked to any archive |
| `--sources` | Remove cached source files |
| `--older-than-days <DAYS>` | With `--sources`, remove only entries older than this |
| `--ledger` | Rotate the audit ledger (build records and snapshots) |
| `--keep-builds <N>` | With `--ledger`, build records to keep per plan (default `10`) |
| `--keep-snapshots <N>` | With `--ledger`, snapshots to keep per plan (default `10`) |
| `--logs` | Also remove Wright command log files |
| `--all` | Clean all standard reclaimable buckets (workspaces, stale archives, orphaned store, sources, ledger rotation, and logs) |
| `-n`, `--dry-run` | Preview deletions with byte totals without removing anything |

### `wright sync [REPO...]`

Synchronize remote-backed repositories declared in `config.toml` or `repos.d/` using
Wright's built-in `gix` transport ([ADR-0070](../adr/0070-declarative-plan-repositories-and-sync.md)).
Purely local repositories (without `[repos.sync]`) are skipped and never
mutated. Changed repositories are checked out privately. Wright runs normal
lint against the combined candidate and configured roots before activating
any update. A validation failure leaves all current checkouts in place.
Activation is atomic per directory on filesystems supporting rename exchange.
A later filesystem failure can leave some repositories already updated.
See [ADR-0079](../adr/0079-transactional-repository-sync.md) and the
[sync guide](../how-to/sync-repositories.md).

```bash
wright sync
wright sync official
wright sync --dry-run
wright sync --rollback official
wright sync --binary
wright sync --binary --dry-run --json
wright sync --binary --approval-id <SHA256>
wright sync --json
```

| Flag | Description |
|------|-------------|
| `REPO` | Specific repository name(s) from `[[repos]]` to synchronize (all if omitted; conflicts with `--binary`) |
| `--binary` | Synchronize and cryptographically verify the configured TUF-v1 `[binary]` channel ([ADR-0088](../adr/0088-tuf-binary-channels-and-trust-roots.md)) |
| `--approval-id <SHA256>` | With `--binary`, verify and select one exact approval ID instead of the channel head |
| `-n`, `--dry-run` | Resolve and validate in temporary storage without activating changes or updating binary state |
| `--rollback` | Restore the previous commit offline for exactly one named remote repository. Supports preview. Conflicts with `--force` and `--binary`. |
| `-f`, `--force` | Allow resetting managed repositories with uncommitted edits or diverged `HEAD` (conflicts with `--binary`) |
| `--json` | Emit a structured JSON synchronization report |

A successful sync report contains `dry_run` and `repos`. Each entry carries
a name, path, status and, where applicable, the source URL, Git ref,
previous commit and selected commit. Preview statuses include
`would-clone`, `would-update` and `would-roll-back`. A synchronization
failure emits `dry_run` and `error` and exits nonzero. Local edits in
unmanaged directories remain protected even with `--force`.

---

## Inspect & Diagnostics

### `wright list [TARGET]`

List installed targets, plans, and packages. Single-output plans whose output
matches the plan name print as `plan`; multi-output plans print as
`plan:output`.

```bash
wright list
wright list networkmanager
wright list -l
wright list --filter leaf
wright list --filter orphan
wright list --json
```

| Flag | Description |
|------|-------------|
| `TARGET` | Narrow to `plan`, `plan:*`, `output`, or `plan:output` |
| `-l`, `--long` | Show origin, version, release, and architecture |
| `--plan-only` | Output only plan names (one per line) |
| `--package-only` | Output only bare package names (one per line) |
| `--filter <EXPR>` | Filter by DAG query (`leaf`, `orphan`, `provided`, `deps(target)`) |
| `--json` | Emit a machine-readable JSON array of records |

### `wright info [TARGET...]`

Unified read-only inspector for installed/available targets, file ownership,
recorded plan snapshots, transaction history, and dependency topology.

Without mode flags, arguments starting with `/`, `./`, or `../` automatically
perform file ownership lookup; plan/output identifiers print a compact target
overview (version, status, footprint, direct deps, and reverse dependents).

```bash
wright info zlib                      # compact target overview
wright info zlib --files              # files owned by zlib
wright info zlib --plan               # recorded plan.toml snapshot
wright info zlib --source --json      # deployment source and checksums
wright info ./zlib.wright.tar.zst --source --json  # builder-declared recipe location
wright info ./zlib.wright.tar.zst --plan           # check and print embedded recipe
wright info zlib --history            # transaction history for zlib
wright info --history                 # global transaction history
wright info /usr/lib/libz.so.1        # auto-detected file owner lookup
wright info zlib --deps --tree        # forward dependency forest
wright info openssl --rdeps=link      # reverse link dependents (one per line)
```

| Flag | Description |
|------|-------------|
| `--files` | List files recorded as owned by the target |
| `--plan` | Resolve an installed output or plan and verify its saved `plan.toml` before printing it (ADR-0033) |
| `--source` | Show recorded delivery details offline for one target. JSON returns an object for one package and an array for several. |
| `--history` | Show transaction history (global when no target is passed) |
| `--owner` | Explicitly treat arguments as file paths and look up owning packages |
| `-d`, `--deps [link\|runtime\|build\|all]` | Expand forward dependencies (default output: one plan per line) |
| `-r`, `--rdeps [link\|runtime\|build\|all]` | Expand reverse dependents (default: `link`) |
| `-t`, `--tree` | Render the dependency graph as a visual forest |
| `--match <missing\|outdated\|installed\|all>` | Filter resolved plans by installed state (repeatable) |
| `--deps-depth [N]` | Maximum forward dependency depth (`0` = unlimited) |
| `--rdeps-depth [N]` | Maximum reverse dependency depth (`0` = unlimited; bare defaults to `1`) |
| `--json` | Emit machine-readable JSON output |

With `--source`, `kind` identifies how the output arrived. The separate
`origin` in the overview records why it was installed.

| Kind | Recorded details |
|------|------------------|
| `source` | Selected plan repository and relative path when known. A clean Git checkout also records the selected revision. |
| `binary` | Repository, release inventory digest and channel when used. If the inventory includes `packages.json`, Wright verifies it against that inventory, repository, architecture and index before recording the source revision and snapshot digest. |
| `archive` | Local archive or offline pool. An offline pool with a matching plan checksum can identify the selected recipe repository. This does not attest to the builder's Git revision. |
| `unknown` | No delivery record, including installations predating schema v21. |

An archive path works without a database or a checkout. When the packaging
repository is known, `.PKGINFO` carries `recipe_repo` and `recipe_path` in
`[provenance]`. Archive inspection returns those fields as `repo` and `path`
with `declared: true`. They come from the builder, carry no authenticated
revision and cannot select an update repository. For archive paths, `--plan`
compares `.PLANSRC` with the embedded checksum, which checks internal
consistency only.

The snapshot returned by `--plan` contains only the original `plan.toml`.
Rebuilding may also require local files, overlays and other inputs listed
in the plan. A missing repository or revision stays unknown after a sync.

### `wright doctor [TARGET]`

Pure read-only system health, integrity, dependency, ELF, checksum, and drift
diagnostics. Never modifies files or the database; for registry repair,
snapshots, or restore, use `wright db`.

When invoked without flags, runs full checks (database integrity, file
conflicts, deployed files, runtime deps, ELF `DT_NEEDED`, archive closure, boot
contract, and advisory plan drift). When the registry cannot be opened, degrades
gracefully and points to `wright db repair` or `wright db restore`.

```bash
wright doctor
wright doctor zlib
wright doctor --deep
wright doctor --files
wright doctor --verify
wright doctor --integrity-only --json
wright doctor --drift --json
```

| Flag | Description |
|------|-------------|
| `TARGET` | Restrict checks to `plan`, `plan:*`, `output`, or `plan:output` |
| `--deep` | Verify user-space ELF `DT_NEEDED` entries against owned files. Excludes device firmware in `/usr/lib/firmware` and `/lib/firmware`. Absolute dependency paths must resolve inside the inspected root to registered files. |
| `--files` | Verify every recorded deployed file exists on disk |
| `--integrity-only` | Run only database integrity, conflict, and shadow checks |
| `--verify` | Verify SHA-256 checksums of deployed files against the target root |
| `--drift` | Walk the managed filesystem and report unowned file drift |
| `--include-dirs` | With `--drift`, also list unowned directories |
| `--json` | Emit a machine-readable JSON report |

### `wright lint [TARGET...]`

Pure static validation of `plan.toml` syntax, dependency references, graph
cycles, repository structure (`L005`–`L011`), and tier policy
([ADR-0066](../adr/0066-scalable-plan-repository-architecture.md),
[ADR-0067](../adr/0067-folios-live-in-plan-repositories.md); see
[Plan Repositories](plan-manifest.md#plan-repositories)). Never touches the
installed-state database; for deployed-file checksum verification use
`wright doctor --verify`.

```bash
wright lint
wright lint zlib openssl
wright lint --strict @base
wright lint --strict --json -- zlib openssl
```

| Flag | Description |
|------|-------------|
| `--strict` | Require pinned sources and valid local files on selected plans. Check dependency closure, version constraints, incoming references and MVP scheduling. |
| `--json` | Emit one JSON report on stdout for both successful and failed checks. Errors still produce a failing exit status. |

The report contains `strict`, `linted`, `error_count`, `warning_count`,
`diagnostics` and `cycles`. Each finding includes a code, level, optional
plan name, message and optional help. Cycles are lists of members of cyclic
components. A cycle with a viable MVP schedule can pass strict lint.
Source pinning applies to the explicitly selected plans, including plans
listed by selected folios. Omit targets to check every plan. See
[ADR-0080](../adr/0080-strict-repository-lint.md).

| Code | Meaning |
|------|---------|
| `L000` | Discovery or target selection failed |
| `L011` | Invalid folio, plan list or boot path |
| `L012` | Missing dependency, a warning by default and an error in strict mode |
| `L013` | Invalid reference, unknown output or unsatisfied version |
| `L014` | Missing or invalid HTTP SHA-256 |
| `L015` | Git source without a full commit ID |
| `L016` | Missing or unsafe local source |
| `L017` | Unresolvable bootstrap cycle |
| `L018` | Output name collision warning |
| `L019` | Empty strict selection |

---

## Common Workflows

Separated unprivileged build and privileged install:

```bash
wright build --package --package-set ./release zlib
sudo wright install --package-set ./release
# or directly from a single archive path:
wright build --package zlib
sudo wright install ./parts/zlib/zlib-1.3.1-1-x86_64.wright.tar.zst
```

Install with automatic dependency resolution:

```bash
wright install curl
wright install @core
```

Register host-provided parts during bootstrap:

```bash
wright db provide gcc 14.2.0
wright db provide glibc 2.40
```
