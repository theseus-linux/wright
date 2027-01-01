//! Explicit pinned or TUF-v1 signed-channel binary installs and upgrades (ADR-0084, ADR-0088).
mod esp;
mod index;
mod transport;
mod trust;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use wright_config::{BinaryRepository, GlobalConfig};
use wright_lock::{LockIdentity, LockMode, acquire_lock_with_timeout};

use crate::error::{Result, WrightError};
use crate::operations::install::archive::deploy_archives;
pub(crate) use esp::check_esp;
use index::{Catalog, Package};
use wright_model::pipeline::format_plan_triple;
use wright_model::version::Version;
use wright_package::store::LocalPackageStore;
use wright_registry::database::{FileType, Origin, PackageWithPlan, ReadOnlyDb};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    PreferBinary,
    Upgrade,
    Switch,
}

fn invalid(message: impl Into<String>) -> WrightError {
    WrightError::ValidationError(message.into())
}

fn compare(
    pkg: &Package,
    current: &PackageWithPlan,
    arch: &str,
    transfer: bool,
) -> Result<Ordering> {
    if current.origin == Origin::External || current.plan_name != pkg.name || current.arch != arch {
        return Err(invalid(format!(
            "cannot replace external or foreign package {}",
            pkg.name
        )));
    }
    let version = Version::parse(&pkg.version)?;
    let installed = Version::parse(&current.version)?;
    let order = i64::from(pkg.epoch)
        .cmp(&current.epoch)
        .then_with(|| version.cmp(&installed))
        .then_with(|| i64::from(pkg.release).cmp(&current.release));
    if order == Ordering::Equal
        && !transfer
        && (current.version != pkg.version
            || current.package_hash.as_deref() != Some(pkg.sha256.as_str()))
    {
        return Err(invalid(format!(
            "{} has different bytes at the same revision",
            pkg.name
        )));
    }
    if order == Ordering::Less {
        return Err(invalid(format!("refusing to downgrade {}", pkg.name)));
    }
    Ok(order)
}

struct Selection {
    changes: BTreeMap<String, &'static str>,
    explicit: HashSet<String>,
    modified: BTreeMap<String, Vec<String>>,
}

struct TargetState {
    db: Option<ReadOnlyDb>,
    installed: BTreeMap<String, PackageWithPlan>,
    split: BTreeSet<String>,
}

async fn inspect_target(config: &GlobalConfig, db_path: &Path) -> Result<TargetState> {
    let db = if db_path.try_exists()? {
        Some(ReadOnlyDb::open_read_only(db_path).await?)
    } else {
        None
    };
    let mut installed = BTreeMap::new();
    let mut split = BTreeSet::new();
    if let Some(db) = &db {
        db.check_target_arch(&config.general.arch).await?;
        for part in db.list_packages().await? {
            if part.name != part.plan_name {
                split.insert(part.plan_name.clone());
            }
            installed.insert(part.name.clone(), part);
        }
    }
    let arch = &config.general.arch;
    if let Some(name) = config
        .binary
        .as_ref()
        .and_then(|repo| repo.require_plan.as_ref())
        && !installed.get(name).is_some_and(|p| {
            p.plan_name == *name && p.arch == *arch && p.origin != Origin::External
        })
    {
        return Err(invalid(format!(
            "target requires the installed base plan {name}"
        )));
    }
    Ok(TargetState {
        db,
        installed,
        split,
    })
}

async fn resolve(
    catalog: &Catalog,
    config: &GlobalConfig,
    root: &Path,
    state: TargetState,
    action: Action,
    targets: &[String],
) -> Result<Selection> {
    let TargetState {
        db,
        installed,
        split,
    } = state;
    let arch = &config.general.arch;
    let mut modified = BTreeMap::new();
    let mut pending = VecDeque::new();
    let mut explicit = HashSet::new();
    let mut sources = BTreeMap::new();
    if let Some(db) = &db {
        for name in installed.keys() {
            if let Some(source) = db.get_package_source(name).await? {
                sources.insert(name.clone(), source);
            }
        }
    }
    use wright_registry::database::SourceKind;
    if action != Action::Install && targets == ["all"] {
        for (name, part) in &installed {
            if part.origin == Origin::External {
                continue;
            }
            let tracked = sources.get(name).map(|s| &s.kind);
            if action == Action::Upgrade && tracked == Some(&SourceKind::Source) {
                continue;
            }
            if action == Action::Switch
                || tracked == Some(&SourceKind::Binary)
                || catalog.packages.contains_key(name)
            {
                pending.push_back((name.clone(), action == Action::Switch));
            }
        }
    } else {
        for name in targets {
            if action != Action::Install && !installed.contains_key(name) {
                return Err(invalid(format!("{name} is not installed")));
            }
            if action == Action::Install {
                explicit.insert(name.clone());
            }
            pending.push_back((name.clone(), action != Action::Install));
        }
    }

    let mut changes = BTreeMap::new();
    let mut visited = BTreeSet::new();
    while let Some((name, follow_consumers)) = pending.pop_front() {
        if (!follow_consumers && visited.contains(&(name.clone(), true)))
            || !visited.insert((name.clone(), follow_consumers))
        {
            continue;
        }
        let pkg = catalog.packages.get(&name).ok_or_else(|| {
            invalid(format!(
                "no package for {name} in the pinned binary release"
            ))
        })?;
        if split.contains(&name) {
            return Err(invalid(format!("cannot replace split-output plan {name}")));
        }
        pending.extend(catalog.forward[&name].iter().map(|n| (n.clone(), false)));
        if let Some(current) = installed.get(&name) {
            let previous = sources.get(&name);
            let from_source = previous.is_some_and(|s| s.kind == SourceKind::Source);
            let transfer = action == Action::Switch
                && (follow_consumers || current.package_hash.as_ref() != Some(&pkg.sha256))
                && previous.is_some_and(|s| s.kind != SourceKind::Binary);
            let same_version = compare(pkg, current, arch, transfer)? == Ordering::Equal;
            // A legacy row can adopt a verified, identical part explicitly.
            // Keep compare's byte check for any unknown same-version build.
            let adopt = action == Action::Switch && follow_consumers && previous.is_none();
            let transfer = transfer || adopt;
            let equal = same_version && !transfer;
            if let Some(repo) = previous.and_then(|s| s.repo.as_deref())
                && !config.binary.as_ref().is_some_and(|b| b.repo == repo)
            {
                return Err(invalid(format!(
                    "{name} belongs to another repository ({repo})"
                )));
            }
            if from_source && !transfer && (!equal || follow_consumers) {
                return Err(invalid(format!(
                    "{name} follows source builds; use wright switch --binary {name}"
                )));
            }
            // A previous attempt may have committed this provider but
            // stopped before one of its installed consumers. Reconcile
            // the consumer chain on retry, without expanding every unchanged
            // implicit dependency (e.g. filesystem) into a full upgrade.
            if action != Action::Install && (!equal || follow_consumers) {
                if let Some(db) = &db {
                    pending.extend(
                        db.get_dependents(&name)
                            .await?
                            .into_iter()
                            .map(|n| (n, true)),
                    );
                }
                if let Some(consumers) = catalog.consumers.get(&name) {
                    pending.extend(
                        consumers
                            .iter()
                            .filter(|n| installed.contains_key(*n))
                            .map(|n| (n.clone(), true)),
                    );
                }
            }
            if equal {
                if explicit.contains(&name) && current.origin != Origin::Manual {
                    changes.insert(name, "manual");
                }
                continue;
            }
            if action == Action::Install {
                return Err(invalid(format!(
                    "run wright upgrade --binary {name} before installing"
                )));
            }
            if let Some(db) = &db {
                let edits = local_changes(root, db, current).await?;
                if !edits.is_empty() {
                    modified.insert(name.clone(), edits);
                }
            }
            changes.insert(name.clone(), if transfer { "switch" } else { "upgrade" });
        } else {
            changes.insert(name.clone(), "install");
        }
        if let Some(db) = &db {
            let conflicts = db.find_conflicting_packages(&name).await?;
            if !conflicts.is_empty() {
                return Err(invalid(format!(
                    "{name} conflicts with {}",
                    conflicts.join(", ")
                )));
            }
        }
    }
    Ok(Selection {
        changes,
        explicit,
        modified,
    })
}

// Account files and fstab may have been changed by the installer. Never
// silently replace those bytes, or update an EFI tree on the root partition.
async fn local_changes(
    root: &Path,
    db: &ReadOnlyDb,
    part: &PackageWithPlan,
) -> Result<Vec<String>> {
    let mut edits = Vec::new();
    let mut checked_esp = false;
    for file in db.get_files(part.id).await? {
        if file.file_type == FileType::Directory {
            continue;
        }
        if file.path.starts_with("/boot/efi/") {
            if !checked_esp {
                check_esp(root)?;
                checked_esp = true;
            }
        } else if !file.path.starts_with("/etc/") {
            continue;
        }
        let path = root.join(file.path.trim_start_matches('/'));
        let content = match path.symlink_metadata() {
            Ok(meta) if meta.is_file() && file.file_type == FileType::File => {
                Some(crate::util::checksum::sha256_file(&path)?)
            }
            Ok(meta) if meta.is_symlink() && file.file_type == FileType::Symlink => {
                Some(path.read_link()?.to_string_lossy().into_owned())
            }
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if content.is_none() || content != file.file_hash {
            edits.push(file.path);
        }
    }
    Ok(edits)
}

#[derive(Debug, Clone, Default)]
pub struct BinarySyncOptions {
    pub dry_run: bool,
    pub json: bool,
    pub approval_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BinarySyncReport {
    pub dry_run: bool,
    pub repo: String,
    pub channel: String,
    pub root_version: u64,
    pub previous_root_version: u64,
    pub seq: u64,
    pub previous_seq: Option<u64>,
    pub approval_id: String,
    pub release: String,
    pub previous_release: Option<String>,
    pub expires: i64,
    pub packages: usize,
    pub reproduced_by: u64,
    pub status: &'static str,
}

fn check_root_matches_source(
    root: &trust::TrustRoot,
    source: &BinaryRepository,
    arch: &str,
) -> Result<()> {
    if root.repo != source.repo || root.arch != arch {
        return Err(invalid(format!(
            "trust root ({}/{}) does not match configured binary repository ({}/{arch})",
            root.repo, root.arch, source.repo
        )));
    }
    if source.base.starts_with("https://") && root.mirror != source.base.trim_end_matches('/') {
        return Err(invalid(format!(
            "trust root mirror `{}` differs from configured binary.base `{}`",
            root.mirror, source.base
        )));
    }
    Ok(())
}

/// Explicitly synchronize and verify a TUF-v1 signed binary channel (ADR-0088).
///
/// Walks `trust/root.v<N>.json` rotations, verifies single-file Ed25519 channel and
/// approval envelopes, enforces anti-rollback (`seq`), anti-equivocation, anti-freeze
/// (`expires` / `max_channel_ttl`), release revocations, release threshold signatures,
/// and catalog integrity before atomically persisting verified state.
pub async fn sync_binary(
    options: BinarySyncOptions,
    config: &GlobalConfig,
    db_path: &Path,
    root_dir: &Path,
) -> Result<BinarySyncReport> {
    let result = sync_binary_inner(&options, config, db_path, root_dir).await;
    match &result {
        Ok(report) if options.json => super::print_json(report)?,
        Ok(report) => {
            crate::cli_action!(
                report.status,
                "{}:{}  root=v{}  seq={}  release={}",
                report.repo,
                report.channel,
                report.root_version,
                report.seq,
                &report.release[..12]
            );
        }
        Err(error) if options.json => super::print_json(&serde_json::json!({
            "dry_run": options.dry_run,
            "error": error.to_string(),
        }))?,
        Err(_) => {}
    }
    result
}

async fn sync_binary_inner(
    options: &BinarySyncOptions,
    config: &GlobalConfig,
    db_path: &Path,
    root_dir: &Path,
) -> Result<BinarySyncReport> {
    config.validate_repos()?;
    let source = config
        .binary
        .as_ref()
        .ok_or_else(|| invalid("configure [binary] before using `wright sync --binary`"))?;
    let trust_root_path = source.trust_root.as_ref().ok_or_else(|| {
        invalid("configure [binary].trust_root before using `wright sync --binary`")
    })?;
    if source.channel.is_none() && options.approval_id.is_none() {
        return Err(invalid(
            "configure [binary].channel or pass --approval-id to `wright sync --binary`",
        ));
    }

    let _lock = if options.dry_run {
        None
    } else {
        let lock_dir = wright_lock::lock_dir_from_db(db_path);
        let key = format!("binary-{}", source.repo);
        Some(
            acquire_lock_with_timeout(
                &lock_dir,
                LockIdentity::Sync(&key),
                LockMode::Exclusive,
                Duration::from_secs(30),
            )
            .map_err(|e| WrightError::context("failed to acquire binary sync lock", e))?,
        )
    };

    // Reject staging-only mirrors unconditionally in production channel sync.
    if transport::fetch_optional_bytes(&config.network, &source.base, ".staging-only", 1024, true)
        .await?
        .is_some()
    {
        return Err(invalid(
            "refusing to synchronize binary trust metadata from a staging-only mirror",
        ));
    }

    let anchor_env = trust::read_root_file(trust_root_path)?;
    let mut current_root = trust::verify_initial_root(&anchor_env, None)?;
    check_root_matches_source(&current_root, source, &config.general.arch)?;
    let prev_state = trust::load_trust_state(root_dir, &source.repo, &config.general.arch)?;
    if let Some(saved) = &prev_state {
        let saved_root = trust::verify_initial_root(&saved.root, None)?;
        if saved_root.version > current_root.version {
            current_root = saved_root;
        }
    }
    let previous_root_version = current_root.version;
    check_root_matches_source(&current_root, source, &config.general.arch)?;

    // Walk trust/root.v(N+1).json until missing, verifying BOTH old and new thresholds.
    for _ in 0..trust::MAX_ROOT_STEPS {
        let next_ver = current_root.version + 1;
        let rel = format!("trust/root.v{next_ver}.json");
        let Some(raw) = transport::fetch_optional_bytes(
            &config.network,
            &source.base,
            &rel,
            trust::MAX_METADATA_BYTES,
            true,
        )
        .await?
        else {
            break;
        };
        let next_env = trust::parse_strict_json(&raw)?;
        current_root = trust::verify_root_transition(&current_root, &next_env)?;
        check_root_matches_source(&current_root, source, &config.general.arch)?;
    }

    let now = trust::now_unix();
    if !(current_root.issued <= now && now < current_root.expires) {
        return Err(invalid(format!(
            "trust root v{} is expired or not yet valid",
            current_root.version
        )));
    }

    let (selected_channel, approval_id, verified_channel) =
        if let Some(explicit_id) = &options.approval_id {
            (source.channel.clone(), explicit_id.clone(), None)
        } else {
            let ch_name = source
                .channel
                .as_ref()
                .expect("validated channel presence")
                .clone();
            let raw = transport::fetch_optional_bytes(
                &config.network,
                &source.base,
                &format!("channels/{ch_name}.json"),
                trust::MAX_METADATA_BYTES,
                false,
            )
            .await?
            .ok_or_else(|| invalid(format!("missing channel metadata for `{ch_name}`")))?;
            let env = trust::parse_strict_json(&raw)?;
            let ch = trust::authenticate_channel(&current_root, &env, &ch_name, now)?;
            (Some(ch_name), ch.approval_id.clone(), Some(ch))
        };

    let app_raw = transport::fetch_optional_bytes(
        &config.network,
        &source.base,
        &format!("approvals/{approval_id}/approval.json"),
        trust::MAX_METADATA_BYTES,
        false,
    )
    .await?
    .ok_or_else(|| invalid(format!("missing approval metadata for `{approval_id}`")))?;
    let app_env = trust::parse_strict_json(&app_raw)?;
    let approval = trust::authenticate_approval(&current_root, &app_env, &approval_id, now)?;

    if let Some(ch_name) = &selected_channel
        && approval.channel != *ch_name
    {
        return Err(invalid(format!(
            "approval belongs to channel `{}`, expected `{ch_name}`",
            approval.channel
        )));
    }
    if let Some(ch) = &verified_channel
        && (ch.seq != approval.seq
            || ch.release != approval.release
            || ch.issued != approval.issued
            || ch.expires != approval.expires)
    {
        return Err(invalid(
            "approval metadata does not match signed channel head",
        ));
    }

    // Anti-rollback & anti-equivocation against local durable high-water mark.
    let prev_ch = prev_state
        .as_ref()
        .and_then(|s| s.channels.get(&approval.channel));
    let previous_seq = prev_ch.map(|c| c.seq);
    let previous_release = prev_ch.map(|c| c.release.clone());
    if let Some(prev) = prev_ch {
        if approval.seq < prev.seq {
            return Err(invalid(format!(
                "rollback rejected on channel `{}`: seq {} < local high-water mark {}",
                approval.channel, approval.seq, prev.seq
            )));
        }
        if approval.seq == prev.seq && approval.approval_id != prev.approval_id {
            return Err(invalid(format!(
                "equivocation rejected on channel `{}`: conflicting approval at seq {}",
                approval.channel, approval.seq
            )));
        }
    }

    // Verify release.sig.json threshold + signers match approval + catalog integrity.
    let rel_sig_raw = transport::fetch_optional_bytes(
        &config.network,
        &source.base,
        &format!("releases/{}/release.sig.json", approval.release),
        trust::MAX_METADATA_BYTES,
        false,
    )
    .await?
    .ok_or_else(|| invalid("missing release.sig.json for approved release"))?;
    let rel_sig_env = trust::parse_strict_json(&rel_sig_raw)?;
    let rel_signers =
        trust::verify_release_envelope(&current_root, &rel_sig_env, &approval.release)?;
    if rel_signers != approval.release_signers {
        return Err(invalid(
            "release.sig.json signers differ from approved release_signers",
        ));
    }

    let stage = tempfile::Builder::new()
        .prefix("wright-binary-sync-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let catalog = Catalog::load(
        source,
        &approval.release,
        &config.network,
        &config.general.arch,
        stage.path(),
    )
    .await?;

    let unchanged = previous_seq == Some(approval.seq)
        && previous_root_version == current_root.version
        && prev_ch.is_some_and(|c| c.expires == approval.expires);
    let status = match (options.dry_run, unchanged) {
        (true, true) => "up-to-date",
        (true, false) => "would-update",
        (false, true) => "up-to-date",
        (false, false) => "updated",
    };

    if !options.dry_run {
        let mut channels = prev_state.map(|s| s.channels).unwrap_or_default();
        channels.insert(
            approval.channel.clone(),
            trust::ChannelHeadState {
                seq: approval.seq,
                approval_id: approval.approval_id.clone(),
                release: approval.release.clone(),
                issued: approval.issued,
                expires: approval.expires,
            },
        );
        let new_state = trust::BinaryTrustState {
            format: 1,
            root: current_root.raw_envelope.clone(),
            channels,
        };
        trust::save_trust_state(root_dir, &source.repo, &config.general.arch, &new_state)?;
    }

    Ok(BinarySyncReport {
        dry_run: options.dry_run,
        repo: source.repo.clone(),
        channel: approval.channel,
        root_version: current_root.version,
        previous_root_version,
        seq: approval.seq,
        previous_seq,
        approval_id: approval.approval_id,
        release: approval.release,
        previous_release,
        expires: approval.expires,
        packages: catalog.packages.len(),
        reproduced_by: approval.reproduced_by,
        status,
    })
}

fn load_best_local_root(
    source: &BinaryRepository,
    root_dir: &Path,
    arch: &str,
) -> Result<Option<(trust::TrustRoot, Option<trust::BinaryTrustState>)>> {
    let state = trust::load_trust_state(root_dir, &source.repo, arch)?;
    let mut best: Option<trust::TrustRoot> = None;
    if let Some(path) = &source.trust_root {
        let env = trust::read_root_file(path)?;
        let anchor = trust::verify_initial_root(&env, None)?;
        check_root_matches_source(&anchor, source, arch)?;
        best = Some(anchor);
    }
    if let Some(saved) = &state {
        let saved_root = trust::verify_initial_root(&saved.root, None)?;
        if best
            .as_ref()
            .is_none_or(|b| saved_root.version >= b.version)
        {
            best = Some(saved_root);
        }
    }
    if let Some(r) = &best {
        check_root_matches_source(r, source, arch)?;
    }
    Ok(best.map(|r| (r, state)))
}

fn resolve_active_release(
    source: &BinaryRepository,
    root_dir: &Path,
    arch: &str,
) -> Result<String> {
    let now = trust::now_unix();
    if let Some(pinned) = &source.release {
        // Even in static pinned mode, if a local trust root/state exists, enforce revocations!
        if let Some((root, _)) = load_best_local_root(source, root_dir, arch)?
            && root.revoked_releases.contains(pinned)
        {
            return Err(invalid(format!(
                "pinned release {pinned} has been revoked by trust root v{}",
                root.version
            )));
        }
        return Ok(pinned.clone());
    }

    let channel = source
        .channel
        .as_deref()
        .ok_or_else(|| invalid("[binary] requires `release` or `channel` + `trust_root`"))?;
    let Some((root, Some(state))) = load_best_local_root(source, root_dir, arch)? else {
        return Err(invalid(format!(
            "binary channel `{channel}` has not been synchronized; run `wright sync --binary` first"
        )));
    };
    if !(root.issued <= now && now < root.expires) {
        return Err(invalid(format!(
            "verified trust root v{} expired; run `wright sync --binary` to refresh",
            root.version
        )));
    }
    let head = state.channels.get(channel).ok_or_else(|| {
        invalid(format!(
            "binary channel `{channel}` has no verified state; run `wright sync --binary` first"
        ))
    })?;
    let min_seq = root.min_channel_seq.get(channel).copied().unwrap_or(1);
    if head.seq < min_seq {
        return Err(invalid(format!(
            "synced channel `{channel}` seq {} is below trust root minimum {min_seq}; run `wright sync --binary`",
            head.seq
        )));
    }
    if root.revoked_releases.contains(&head.release) {
        return Err(invalid(format!(
            "synced release {} on channel `{channel}` was revoked by trust root v{}; run `wright sync --binary`",
            head.release, root.version
        )));
    }
    if !(head.issued <= now && now < head.expires) {
        return Err(invalid(format!(
            "synced metadata for channel `{channel}` expired; run `wright sync --binary` to refresh"
        )));
    }
    Ok(head.release.clone())
}

/// Read-only audit of configured binary trust root, channel freshness, and revocations for `wright doctor`.
pub(crate) fn doctor_check(
    config: &GlobalConfig,
    root_dir: &Path,
) -> crate::operations::doctor::DoctorCheck {
    let mut check = crate::operations::doctor::DoctorCheck::default();
    let Some(source) = &config.binary else {
        return check;
    };
    let now = trust::now_unix();
    let best = match load_best_local_root(source, root_dir, &config.general.arch) {
        Ok(val) => val,
        Err(e) => {
            check.issues.push(format!(
                "binary trust state invalid for `{}`: {e}",
                source.repo
            ));
            return check;
        }
    };
    if let Some((root, state)) = best {
        if !(root.issued <= now && now < root.expires) {
            check.issues.push(format!(
                "binary trust root v{} for `{}` is expired or not yet valid",
                root.version, source.repo
            ));
        }
        if let Some(pinned) = &source.release
            && root.revoked_releases.contains(pinned)
        {
            check.issues.push(format!(
                "pinned binary release {pinned} is revoked by trust root v{}",
                root.version
            ));
        }
        if let Some(channel) = &source.channel {
            match state.and_then(|s| s.channels.get(channel).cloned()) {
                None => check.notes.push(format!(
                    "binary channel `{}:{channel}` has not been synced yet (run `wright sync --binary`)",
                    source.repo
                )),
                Some(head) => {
                    let min_seq = root.min_channel_seq.get(channel).copied().unwrap_or(1);
                    if head.seq < min_seq {
                        check.issues.push(format!(
                            "binary channel `{}:{channel}` seq {} is below trust root minimum {min_seq}",
                            source.repo, head.seq
                        ));
                    }
                    if root.revoked_releases.contains(&head.release) {
                        check.issues.push(format!(
                            "binary channel `{}:{channel}` active release {} is revoked by trust root v{}",
                            source.repo, head.release, root.version
                        ));
                    }
                    if !(head.issued <= now && now < head.expires) {
                        check.issues.push(format!(
                            "binary channel `{}:{channel}` metadata expired (run `wright sync --binary`)",
                            source.repo
                        ));
                    }
                }
            }
        }
    }
    check
}

/// An authenticated absence is distinct from any failed verification, fetch,
/// dependency resolution, or deployment. Only the former permits a local build.
#[derive(PartialEq, Eq)]
pub enum Outcome {
    Complete,
    BuildFromPlan,
}

pub async fn execute(
    action: Action,
    targets: Vec<String>,
    config: &GlobalConfig,
    db_path: &Path,
    root: &Path,
    store: &LocalPackageStore,
    dry_run: bool,
    yes: bool,
) -> Result<Outcome> {
    let source = config
        .binary
        .as_ref()
        .ok_or_else(|| invalid("configure [binary] before using --binary"))?;
    if targets.is_empty()
        || targets.iter().any(|t| {
            !wright_plan::manifest::is_valid_name(t)
                || t.ends_with(".wright.tar.zst")
                || (action != Action::Install && t == "all" && targets.len() != 1)
        })
    {
        return Err(invalid(
            "expected binary package names or upgrade --binary all",
        ));
    }
    let release = resolve_active_release(source, root, &config.general.arch)?;
    let stage = tempfile::Builder::new()
        .prefix("wright-binary-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let arch = &config.general.arch;
    let catalog = Catalog::load(source, &release, &config.network, arch, stage.path()).await?;
    let state = inspect_target(config, db_path).await?;
    let action = if action == Action::PreferBinary {
        let [name] = targets.as_slice() else {
            return Err(invalid("--prefer-binary requires exactly one plan name"));
        };
        if !catalog.packages.contains_key(name) {
            let index = wright_plan::discovery::PlanIndex::discover(&config.plan_dirs())?;
            let path = index.path_for(name)?.ok_or_else(|| {
                let missing = crate::resolve::format_missing_target(name, config);
                invalid(format!(
                    "{missing} is absent from both the binary release and plan repositories"
                ))
            })?;
            if super::provenance::plan_repo(config, &path)?.as_ref() != Some(&source.repo) {
                return Err(invalid(format!(
                    "refusing source fallback for {name} outside {}",
                    source.repo
                )));
            }
            // Never treat a bare name as a path in the current directory.
            if Path::new(name).exists() {
                return Err(invalid(format!("ambiguous local path for {name}")));
            }
            crate::cli_action!(
                "source",
                "{name} absent from {}@{release}; using local plan",
                source.repo
            );
            return Ok(Outcome::BuildFromPlan);
        }
        Action::Install
    } else {
        action
    };
    let selection = resolve(&catalog, config, root, state, action, &targets).await?;
    crate::cli_action!("binary", "{}  {}", source.repo, release);
    for (name, label) in &selection.changes {
        let pkg = &catalog.packages[name];
        crate::cli_action!(
            label,
            "{}  {}",
            name,
            format_plan_triple(pkg.epoch.into(), &pkg.version, pkg.release.into())
        );
    }
    if selection.changes.is_empty() {
        crate::cli_action!("done", "no binary changes");
        return Ok(Outcome::Complete);
    }
    if dry_run {
        crate::cli_action!("dry-run", "{} binary packages", selection.changes.len());
        return Ok(Outcome::Complete);
    }
    if !yes && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        crate::util::progress::term_print("Apply binary transaction? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(invalid("binary transaction cancelled"));
        }
    }

    // Do not enter the per-part delivery loop until the entire selected set
    // has passed its byte, identity and dependency checks.
    let mut paths = Vec::new();
    for name in selection.changes.keys() {
        let (path, backups) = catalog.packages[name]
            .stage(source, &release, &config.network, arch, stage.path())
            .await?;
        if let Some(edits) = selection.modified.get(name) {
            for file in edits {
                if !backups
                    .iter()
                    .any(|backup| backup.trim_start_matches('/') == file.trim_start_matches('/'))
                {
                    return Err(invalid(format!(
                        "{name} would overwrite a local change to {file} without backup"
                    )));
                }
            }
        }
        paths.push(path);
    }
    esp::check_incoming(root, &paths)?;
    let verb = match action {
        Action::Install | Action::PreferBinary => "install",
        Action::Upgrade => "upgrade",
        Action::Switch => "switch",
    };
    let command = format!(
        "{verb} --binary {} [{}@{}]",
        targets.join(" "),
        source.repo,
        release
    );
    deploy_archives(
        config,
        db_path,
        root,
        store,
        &paths,
        Some(&selection.explicit),
        command,
        action == Action::Switch,
        false,
        Some(catalog.part_source(source, &release, arch)),
    )
    .await?;
    Ok(Outcome::Complete)
}
