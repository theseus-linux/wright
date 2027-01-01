# Configuration

## Directory Layout and Priority

Wright uses a single system-wide configuration directory at `/etc/wright/`
regardless of invoking UID ([ADR-0073](../adr/0073-configuration-layout-and-drop-in-directories.md),
[ADR-0075](../adr/0075-single-system-configuration-root.md)). There is no
per-user `$XDG_CONFIG_HOME` layer and no implicit `./wright.toml` discovery,
so `wright` and `sudo wright` always observe the exact same configuration and
default paths:

```text
/etc/wright/
├── config.toml      # Main configuration ([general], [build], [network], optional [binary] and [[repos]])
├── conf.d/          # Drop-in overrides (*.toml, lexicographical order; no [[repos]])
├── repos.d/         # Declarative plan repositories (*.toml, lexicographical order)
├── executors/       # Custom build executors
└── boot.toml        # Persisted boot contract (written by `wright provision`)
```

Without `--config`, Wright loads configuration in ascending priority order:

1. Built-in defaults (uniform system paths under `/var/lib/wright/`, `/var/log/wright`, `/var/tmp/wright/work`, `/etc/wright/executors`)
2. `/etc/wright/config.toml`
3. `/etc/wright/conf.d/*.toml` (lexicographical order)
4. `/etc/wright/repos.d/*.toml` (lexicographical order; appended after any inline `[[repos]]` in `config.toml`)
5. `WRIGHT_<SECTION>__<KEY>` environment variables

With `--config <path>`, Wright loads only that single file on top of built-in
defaults (skipping `/etc/wright/`). Environment variables still override it.
Use `--config <path>` for isolated development, CI, or unprivileged build
testing.

Every section rejects unknown keys, so a typo or a removed setting (such as
`folios_dir`) fails at load instead of being ignored.

### Drop-in Directories (`conf.d/` and `repos.d/`)

- Files in `conf.d/` and `repos.d/` are loaded in lexicographical filename order
  (e.g. `10-local.toml` before `50-official.toml`). Only regular files (or
  symlinks to regular files) ending in `.toml` are loaded; rename a file to
  `*.toml.disabled` to disable it without deleting it.
- **`conf.d/*.toml`** may contain `[general]`, `[build]`, `[binary]` and `[network]`.
  Declaring `[[repos]]` in `conf.d/` is rejected — use `repos.d/` instead.
- **`repos.d/*.toml`** declares one repository per file (top-level `name`,
  `path`, and optional `[sync]` table):

```toml
# /etc/wright/repos.d/50-official.toml
name = "official"
path = "/var/lib/wright/repos/official"

[sync]
type = "git"
url = "https://github.com/theseus-linux/theseus-repo.git"
ref = "main"
depth = 1
require_https = true
verify_signatures = true
allowed_signers_file = "/etc/wright/trust/git-signers"
require_fast_forward = true
```

Plaintext `http://` and `git://` sync URLs are rejected by default unless
`allow_insecure_transport = true` is explicitly set ([ADR-0087](../adr/0087-signed-git-sync-and-transport-policy.md)).
Inline `allowed_signers = ["ssh-ed25519 AAAA..."]` or `allowed_signers_file`
automatically enables native pure-Rust OpenSSH `SSHSIG` (Ed25519) commit
signature verification. Setting `require_fast_forward = true` blocks remote
branch rollbacks and force-pushed history rewrites on managed checkouts.

Inline `[[repos]]` in `config.toml` precede `repos.d/*.toml` entries.
No URL is built in. The example follows a development branch. Distribution
profiles select their own compatible release ref. Use a full commit ID to
pin a revision. Only an explicit [sync](../how-to/sync-repositories.md)
updates a managed checkout. The parent of each managed directory must be
writable and support atomic directory exchange for updates.

### Environment overrides

A double underscore separates the section from the key, so keys that contain
`_` stay intact:

```bash
WRIGHT_GENERAL__PLANS_DIR=/srv/repo wright lint
WRIGHT_BUILD__WORK_DIR=/fast/work wright build zlib
```

Variables without `__` (`WRIGHT_LOG`, `WRIGHT_ROOT`, `WRIGHT_BUILD_PHASE`) are
not configuration and are never read as overrides.

### Release epoch

| Setting or scope | Behavior |
|---|---|
| Process `SOURCE_DATE_EPOCH` or `[build.env].SOURCE_DATE_EPOCH` | Optional decimal string of Unix seconds from `0` through `4294967295`. Configured and inherited values must agree. |
| Default | Ordinary wall clock and build-host diagnostics. |
| Pipeline | Canonical decimal value in every stage. Conflicting plan and stage values fail validation when a release epoch is set. |
| Source preparation | Apply the epoch to the extracted tree. Changes invalidate the fetch marker, stage checkpoints and packaged archive cache. |
| Packaged archives | Use the release time in `.PKGINFO` and member timestamps, UID/GID zero, no host `.BUILDINFO`. Preserve plan and source provenance. |
| Provision | Use the epoch in `system.toml`. Omit this setting from the guest Wright configuration. |
| Image | Fixed SquashFS creation and member timestamps. Image manifest records the epoch and output basename. The private registry snapshot uses stable IDs, session groups and timestamps. |
| Image requirements | Matching schema, completed transactions, `mksquashfs` with `-mkfs-time`, `-all-time`, `-exit-on-error`, `-p`, `/bin/sh` and `cat`. Keep build state excluded for reproducible releases. |
| Verification | [How to reproduce a release image](../how-to/reproduce-release.md) |

## Main Config

- `general.arch` selects a single target architecture for a system root. Its default is the architecture of the Wright executable. Set it explicitly for a cross build.
- `${ARCH}` in `[build.env]` or a plan’s `[options.env]` expands to the selected architecture before stage execution. For example, `TARGET_TRIPLE = "${ARCH}-unknown-linux-musl"` yields `aarch64-unknown-linux-musl` on an AArch64 target.
- The selected architecture must match the plan, installed registry, local archives, binary index and trust root. Archives marked `any` are accepted by the local store. See [How to build for multiple architectures](../how-to/build-for-multiple-architectures.md).

```toml
[general]
arch = "x86_64"
packages_dir = "/var/lib/wright/packages"
store_dir = "/var/lib/wright/store"
source_dir = "/var/lib/wright/sources"
db_path = "/var/lib/wright/wright.db"
logs_dir = "/var/log/wright"
ledger_dir = "/var/lib/wright/ledger"
executors_dir = "/etc/wright/executors"

[build]
default_isolation = "strict"
ccache = false
memory_limit = 8192
cpu_time_limit = 7200
timeout = 14400
nproc_per_isolation = 4
max_cpus = 16
stable_toolchain = ["gcc", "glibc", "binutils", "make", "bison", "flex",
                    "perl", "python", "texinfo", "m4", "sed", "gawk"]
inhibit_abi_rebuild = true
# Optional isolated build sysroot used as OverlayFS lower layer instead of `/`
# sysroot = "/srv/theseus-sysroot"
# Alternative to sysroot. With strict or relaxed isolation the target is
# mounted read-only at /sysroot. With none, WRIGHT_SYSROOT is the host path.
# target_sysroot = "/srv/theseus-target"

# Optional declarative build environment (precedence: stage.env > plan options.env > build.env)
# [build.env]
# CC = "clang"
# CXX = "clang++"
# LD = "ld.lld"
# CFLAGS = "-O2 -flto=thin"
# LDFLAGS = "-fuse-ld=lld -flto=thin"

[network]
download_timeout = 300
retry_count = 3
max_concurrent_downloads = 8

# Optional ordered declarative plan repositories (ADR-0070).
# When non-empty, [[repos]] takes precedence over plans_dir / extra_plans_dirs.
[[repos]]
name = "local"
path = "/data/projects/theseus-repo"

[[repos]]
name = "official"
path = "/var/lib/wright/repos/official"
[repos.sync]
type = "git"
url = "https://github.com/theseus-linux/theseus-repo.git"
ref = "main"
depth = 1
```

## Important Paths

| Field | Default | Meaning |
|------|---------|---------|
| `plans_dir` | `/var/lib/wright/repo` | primary plan repository root |
| `extra_plans_dirs` | `[]` | additional plan repository roots, searched in order after `plans_dir` |
| `repos` | `[]` | ordered declarative plan repositories (`[[repos]]`, ADR-0070); when non-empty, supersedes `plans_dir` and `extra_plans_dirs` |
| `packages_dir` | `/var/lib/wright/packages` | local archive store |
| `store_dir` | `/var/lib/wright/store` | content-addressed storage for delivery recovery |
| `source_dir` | `/var/lib/wright/sources` | source cache (downloads and git source snapshots) |
| `db_path` | `/var/lib/wright/wright.db` | system state database |
| `logs_dir` | `/var/log/wright` | reserved operation log directory |
| `ledger_dir` | `/var/lib/wright/ledger` | per-plan audit ledger: build-cost records and plan-source snapshots (ADR-0041) |
| `executors_dir` | `/etc/wright/executors` | custom executor directory |
| `work_dir` | `/var/tmp/wright/work` | build workspace root |
| `default_isolation` | `strict` | fallback isolation after stage and executor defaults |
| `ccache` | `false` | global ccache default |
| `memory_limit` | unset | virtual memory limit in MB |
| `cpu_time_limit` | unset | per-process CPU seconds |
| `timeout` | unset | per-stage wall-clock seconds |
| `nproc_per_isolation` | unset | fixed CPU budget exposed as `NPROC` |
| `max_cpus` | unset | maximum total CPUs Wright may use |
| `stable_toolchain` | (see below) | part names treated as stable for rebuild cascade decisions |
| `inhibit_abi_rebuild` | `true` | skip reverse-dependency rebuilds when ELF ABI analysis proves backward compatibility |
| `download_timeout` | `300` | per-phase network timeout in seconds (connect capped at 30s, response head, and body idle) |
| `retry_count` | `3` | maximum HTTP download attempts for transient errors (with exponential backoff and `Retry-After` support) |
| `max_concurrent_downloads` | `8` | upper bound on parallel source downloads across the whole process (prevents thundering-herd on mirror servers when many plans fetch at once) |

## Storage Layout Safety

Wright rejects a configuration in which a cache root overlaps durable state.
`source_dir` and `store_dir` must be disjoint from each other; they must not be
equal to, contain, or be contained by `packages_dir`, `db_path`, `ledger_dir`,
`logs_dir`, or `build.work_dir`; and they must not contain `plans_dir`,
`executors_dir`, any `extra_plans_dirs` entry, or any `repos[].path` entry. Existing paths
are canonicalised before comparison, so symlinks cannot hide an overlap. The
check runs at config load and again before a cold purge (ADR-0057).

## Notes

- HTTP(S) downloads honor `http_proxy` / `HTTP_PROXY`, `https_proxy` / `HTTPS_PROXY`, `all_proxy` / `ALL_PROXY`, and `no_proxy` / `NO_PROXY` (`*`, exact host, `.domain` / `*.domain` suffix, `host:port`, IPv4/IPv6 literals, and CIDR ranges). `http://` and `socks5://` proxy URLs are supported; `https://` proxy URLs fail fast rather than downgrading to plaintext.
- `stable_toolchain` lists part names that are never treated as "outdated" when computing dependency rebuild cascades. The default list covers the core LFS bootstrap toolchain (`gcc`, `glibc`, `binutils`, `make`, etc.). Add or replace entries when your distribution uses different package names (e.g. `gcc-14` or `musl`).

- `plans_dir` defaults to `/var/lib/wright/repo` and normally does not need to
  be declared. Override it (or declare `repos.d/*.toml`) when using a custom
  plan tree.
- `extra_plans_dirs` are searched after `plans_dir`, in configured order. The
  first root that has a plan wins; copies in later roots are shadowed and
  reported by `wright lint`. Each root may carry a `repo.toml`
  (see [Plan Repositories](plan-manifest.md#plan-repositories)).
- `packages_dir` is the local stock of built archives.
- `db_path` tracks the authoritative state of installed parts, files, and dependencies.
- Lock files live under the Wright lock directory derived from `db_path`, typically `/var/lib/wright/locks/`.
- `ledger_dir` holds append-only audit data as plain files: `<plan>/builds.jsonl` (per-build cost records) and `<plan>/snapshots/` (plan-source history). Writes are advisory and never fail a build or deploy. A database redirected via `--root`/`--db` uses `<db dir>/ledger` instead of this path. Retention is opt-in via `wright clean --ledger` (preview with `-n`).
- `source_dir` caches downloaded sources and git source snapshots. It is a pure cache: `wright clean --sources` removes it (optionally `--older-than-days N`), and `--no-cache` transactionally purges it before a cold build (keeping verified pinned `http` inputs).
- `store_dir` holds the content-addressed build cache. It is also a pure cache: `wright clean --store` reclaims orphaned entries, and `--no-cache` purges the whole directory before any cold build. Neither flag deletes `packages_dir` archives.
- A cold purge journals its transaction under `<db parent>/purge/` and stages entries in hidden `.wright-purge-*` directories. An interrupted purge is restored or finalized by the next lock-holding cache command (`install`, `upgrade`, `build --no-cache`, `provision`, cache-cleaning `clean`, `db repair`).
- Process locks follow a fixed order: `wright` → `build` → `db`. `install`, `upgrade`, `clean` (not `-n`), `provision` (not `-n`), and `db` maintenance commands participate; `wright sync` additionally acquires per-repository `sync-<hash>.lock` files in the same lock directory; Read-class commands (`list`, `info`, `doctor`, `lint`) take none (ADR-0044, ADR-0057, ADR-0069, ADR-0070, ADR-0075).
- `work_dir` has a default and normally does not need to be declared.
  Override it only when build workspaces must live on another filesystem or
  volume.

## Binary repository

The optional `[binary]` table configures
[explicit binary commands](../how-to/use-binary-packages.md) in either
**pinned mode** ([ADR-0084](../adr/0084-pinned-binary-repositories.md)) or
**signed channel discovery mode** ([ADR-0088](../adr/0088-tuf-binary-channels-and-trust-roots.md)).
It is independent of Git synchronization and local plan directories.

| Key | Contract |
| --- | --- |
| `repo` | Expected repository name in the binary index and trust root |
| `base` | HTTPS base URL without redirects or an absolute local mirror directory |
| `release` | Pinned mode: SHA-256 of the trusted `SHA256SUMS` (64 lowercase hex). Mutually exclusive with `channel`. |
| `channel` | Channel mode: signed release channel name (e.g. `stable`) synchronized via `wright sync --binary`. Requires `trust_root`; mutually exclusive with `release`. |
| `trust_root` | Path to locally provisioned `theseus-tuf-v1` Ed25519 `root.v1.json` anchor. Required in channel mode; optional in pinned mode to enforce `revoked_releases`. |
| `require_plan` | Optional installed base plan required on the target system |

In channel mode, `wright sync --binary` verifies the `trust/root.v<N>.json`
chain, `channels/<channel>.json`, `approvals/<id>/approval.json`,
`releases/<release>/release.sig.json`, and `binary-index.json`, and persists
durable anti-rollback state in `/var/lib/wright/binary-state/<repo>@<arch>.json`.
Wright reads a legacy `<repo>.json` only for the target in its signed root.
The next successful sync migrates that state, preserving channel sequence numbers.
`install --binary` and `upgrade --binary` consume that verified local state
without contacting the channel pointer implicitly.

Wright resolves `releases/<release>/SHA256SUMS` and its single
`binary-index.json` entry (format 1 or 2). Parts reside under
`releases/<release>/parts/<sha256>.wright.tar.zst`. The checksum list,
index and individual part limits are 1 MiB, 16 MiB and 4 GiB respectively.
