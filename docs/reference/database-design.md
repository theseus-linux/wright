# Database Design

## Databases

| Database | Default path | Scope | Role |
|----------|--------------|-------|------|
| System DB | `/var/lib/wright/wright.db` | target root | Installed state, file ownership, dependencies, transactions |

## Release image registry

| Operation | Behavior with `SOURCE_DATE_EPOCH` |
|-----------|-------------------------------|
| Source access | Take a shared lock on the existing database lock file. Reject active writers, registry sidecar symlinks and concurrent changes. |
| Snapshot | Copy the registry and any WAL or rollback journal into the private export workspace. Open SQLite only on that copy so the provisioned root stays unchanged. |
| Output | Preserve committed data, normalize timestamps and identifiers, check foreign keys and include only the standalone registry. |

## Archive Metadata

| Artifact | Default path | Lookup method | Role |
|----------|--------------|---------------|------|
| Package archives | `/var/lib/wright/packages/<plan>/*.wright.tar.zst` | scan `packages_dir` and read `.PKGINFO` | Local archive inventory for install, upgrade, and repair |
| Ledger | `/var/lib/wright/ledger/` | plain files per plan (ADR-0041) | build-cost records (`<plan>/builds.jsonl`) and plan-source snapshots (`<plan>/snapshots/`) |

## Migration System

| Item | Value |
|------|-------|
| Migration files | `crates/wright-registry/migrations/*.sql` |
| Migration tracker | SQLite `PRAGMA user_version` (with legacy `_sqlx_migrations` upgrade detection, ADR-0042) |
| Initialization | automatic on read-write database open via Single-Writer Actor; Read-class commands never migrate (ADR-0044) |
| Upgrade | pending migrations run automatically inside an immediate transaction |
| Snapshot | before any pending migration, a `VACUUM INTO` snapshot is written to `<db>.pre-migrate-v<from>-to-v<to>.bak` (the 3 most recent are kept) |
| Rollback | restore the snapshot with `wright db restore <file>` |
| Repair | rebuild the registry from the inventory with `wright db repair` |
| Integrity | `wright doctor` runs `PRAGMA integrity_check` **and** `PRAGMA foreign_key_check` |
| Immutable history | never edit files under `crates/wright-registry/migrations/` |

### Access modes and locking

There are two database handles, split by privilege class (ADR-0044):

| Handle | Used by | Lock | Migrations | Recovery |
|--------|---------|------|------------|----------|
| `ReadOnlyDb` | Read-class commands | none (WAL snapshot isolation) | no | no |
| `InstalledDb` | Local- and System-class commands | exclusive advisory `flock` | yes | System only |

`InstalledDb` derefs to `ReadOnlyDb`, so both share one query surface; only
`InstalledDb` can `write()`. Read-class commands take **no** process lock: a
shared `flock` would still wait on an exclusive writer, so a build or install
would block `wright list`. Read consistency instead comes from SQLite WAL
snapshot isolation — each read opens its own read-only connection and sees a
stable committed snapshot. Schema v22 (`022_package_terminology.sql`) migrates
pre-6.0 schema v21 registries in place to the `packages` / `package_*` layout
after a `VACUUM INTO` snapshot (ADR-0091); older schemas require a write
command to migrate to v22 before read-only queries run.

### Process lock hierarchy

Commands that mutate shared state take process locks in one fixed order
(ADR-0057):

| Order | Lock file | Held by |
|-------|-----------|---------|
| 1 | `cmd-wright.lock` | `install`, `upgrade`, `clean` (not `-n`), `provision` (not `-n`), `db repair` (not `-n`), `db restore`, `db provide`, `remove` |
| 2 | `cmd-build.lock` | `build`; also held by any command that purges caches or deletes build workspaces |
| 3 | `db-<file>.lock` | `InstalledDb::open` |
| — | `sync-<path-hash>.lock` | `sync` (not `-n`); per-repository advisory lock, independent of the database lock (ADR-0070, ADR-0075) |

Locks live under `<db parent>/locks/`. Read-class commands take none. The
startup crash recovery in dispatch acquires and releases the database lock
before the command lock; that exception is narrow and does not invert the
command-level order.

Repair rebuilds file ownership and package metadata from the live root and
the archives in `packages_dir` (ADR-0043). It leaves `history` intact and retains
`packages.package_source` only when both the package name and archive hash still match.
An archive alone cannot recover its delivery history.

`VACUUM INTO` is the snapshot mechanism because the database runs in WAL mode:
a plain file copy can miss pages committed to the `-wal` sidecar but not yet
checkpointed into the main file. Restoring removes the `-wal`/`-shm` sidecars
so the restored main file is authoritative.

## Tables

| Table | Contents |
|-------|----------|
| `plans` | plan identity metadata (name, version, release, epoch, arch) plus package-time provenance (plan_checksum, source_checksums, wright_version, isolation; NULL for packages built before ADR-0023). `source_checksums` is a JSON array of per-source audit lines; a `local` entry carries the SHA-256 of the file's bytes (ADR-0055), which is what lets `wright upgrade` and `wright doctor` see a change to a file bundled beside `plan.toml` |
| `packages` | installed package metadata including origin, plan association, archive hash (`package_hash`) and delivery provenance (`package_source`) |
| `files` | installed file paths, types, checksums, ownership |
| `dependencies` | advisory runtime dependency edges per package (soft TEXT pointer; not enforced) |
| `conflicts` | mutually exclusive package name declarations |
| `replaces` | rename / supersession metadata |
| `shadowed_files` | file collision records used for divert and safe removal |
| `history` | permanent audit log of install, upgrade, remove actions |
| `delivery_transactions` | **Temporary WAL**: user-invoked delivery command status (cleaned after commit/rollback) |
| `transaction_ops` | **Temporary WAL**: per-DAG-node install/remove actions (cleaned after commit/rollback) |

Build deps and link deps are deliberately not persisted. See
[Dependency DAG](../explanation/dependency-dag.md) and
[ADR-0016](../adr/0016-advisory-runtime-dependencies.md).

## Entity Relationship Diagram

```mermaid
erDiagram
    plans ||--o{ packages : contains
    packages ||--o{ files : owns
    packages ||--o{ dependencies : "runtime deps (advisory)"
    packages ||--o{ conflicts : conflicts
    packages ||--o{ replaces : replaces
    packages ||--o{ shadowed_files : "original owner"
    packages ||--o{ shadowed_files : "shadowed by"
    delivery_transactions ||--o{ transaction_ops : contains
    plans {
        INTEGER id PK
        TEXT name UK
        TEXT version
        INTEGER release
        INTEGER epoch
        TEXT arch
        DATETIME registered_at
        TEXT plan_checksum
        TEXT source_checksums
        TEXT wright_version
        TEXT isolation
    }

    packages {
        INTEGER id PK
        TEXT name UK
        INTEGER plan_id FK
        DATETIME installed_at
        TEXT package_hash
        TEXT package_source
        TEXT deploy_scripts
        TEXT origin
    }

    files {
        INTEGER id PK
        INTEGER package_id FK
        TEXT path
        TEXT file_hash
        TEXT file_type
        INTEGER file_mode
        INTEGER file_size
        BOOLEAN is_config
    }

    dependencies {
        INTEGER id PK
        INTEGER package_id FK
        TEXT depends_on
        TEXT version_constraint
    }

    conflicts {
        INTEGER id PK
        INTEGER package_id FK
        TEXT name
    }

    replaces {
        INTEGER id PK
        INTEGER package_id FK
        TEXT name
    }

    shadowed_files {
        INTEGER id PK
        TEXT path
        INTEGER original_owner_id FK
        INTEGER shadowed_by_id FK
        TEXT diverted_to
        DATETIME timestamp
    }

    history {
        INTEGER id PK
        DATETIME timestamp
        TEXT session_id
        TEXT command
        TEXT package_name
        TEXT action
        TEXT old_version
        TEXT new_version
        TEXT old_hash
        TEXT new_hash
        TEXT status
        TEXT details
    }

    delivery_transactions {
        INTEGER id PK
        TEXT command
        TEXT status
        DATETIME created_at
        DATETIME updated_at
    }

    transaction_ops {
        INTEGER id PK
        INTEGER transaction_id FK
        TEXT package_name
        TEXT package_hash
        TEXT action_type
        INTEGER execution_order
        TEXT status
        TEXT old_hash
        TEXT error_msg
    }
```

## Key Constraints

| Table | Constraint | Rationale |
|-------|------------|-----------|
| `packages.name` | `UNIQUE` | Package names are globally unique identifiers |
| `packages.package_source` | Nullable JSON (v21, renamed in v22) | Records delivery mode, architecture and known repository details alongside `package_hash` in the same write. A legacy or external row can be NULL. |
| `packages.origin` | `CHECK(origin IN ('dependency','build','manual','external'))` | Enforces valid provenance values at the DB layer |
| `plans.name` | `UNIQUE` | Each plan name maps to exactly one plan record |
| `transaction_ops.transaction_id` | `REFERENCES delivery_transactions(id)` | Operations belong to one delivery (temporary) |

## Non-Foreign-Key References

| Field | References | Purpose |
|-------|------------|---------|
| `dependencies.depends_on` | `packages.name` (or `replaces.name`) | Advisory runtime-dependency target, keyed by the bare output (package) name — `plan:output` declarations are normalized at registration and existing rows were rewritten by migration V19. Soft pointer — target may be unresolved (treated as "unsatisfied" rather than an error). |
| `history.package_name` | `packages.name` at transaction time | Historical install, upgrade, remove subject |
| `history.session_id` | `delivery_transactions.id` (legacy) | Logical grouping for history records |
| `plans.plan_checksum` | ledger snapshot file `<plan>/snapshots/*-<checksum>.toml` | Package-time provenance hash; the ledger file holds the matching raw plan source when a deployed part carried `.PLANSRC` (ADR-0041). Soft pointer — NULL or a missing file is valid. |
| `plans.source_checksums` | `.PKGINFO` `[provenance] source_checksums` in the deployed parts | Per-source audit lines, content-addressed for `local` sources (ADR-0023, ADR-0055). Rebuilt from part archives by `wright db repair` (ADR-0043). A set that is absent or not content-addressed makes drift comparison abstain rather than report a false "up to date". |

## Removed Databases

| Removed artifact | Current replacement |
|------------------|---------------------|
| `archives.db` | direct `packages_dir` scan plus `.PKGINFO` reads |
| `installed.db` default name | `/var/lib/wright/wright.db` |
| `plan_snapshots` table | ledger snapshot files (`<ledger_dir>/<plan>/snapshots/`), exported on open before migration V20 drops the table (ADR-0041) |
