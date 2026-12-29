use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::GlobalConfig;
use crate::error::{BatchFailures, Result, TaskFailure, WrightError};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info, trace, warn};

use crate::foundry::{FetchOptions, ForgeOptions, Foundry};
use crate::resolve::{
    self, BuildExecutionPlan, BuildPlanOptions, MatchPolicy, ResolveOptions, create_execution_plan,
    resolve_build_set, resolve_explicit_plan_names,
};
use wright_cache::BuildCache;
use wright_part::abi::{
    AbiBreakReason, AbiCompatibility, PartAbi, diff_abi, extract_elf_abi,
    extract_elf_imported_symbols, extract_part_abi, symbols_intersect,
};
use wright_part::folio;
use wright_part::store::{LocalPartStore, ResolvedPartVersioned};
use wright_plan::manifest::{AbiStability, OutputConfig, PlanManifest};
use wright_registry::database::{InstalledDb, ReadOnlyDb, SessionContext};

use super::fingerprints::PlanFingerprints;
use super::request::InstallRequest;
use crate::operations::cache_purge;
use crate::util::panel::ResolutionRow;
use crate::util::progress::{
    LiveDeckGuard, deck_fail_plan, deck_finish_node, deck_finish_plan, deck_inhibit_plan,
    deck_start_node,
};
use crate::util::timing::WorkflowTiming;
use wright_model::pipeline::{
    CausalOrigin, DepKind, ExecutionRange, PipelineNode, ResolutionGroup, format_plan_triple,
};

/// Extract the pre-update ABI of an installed plan from its currently deployed files.
async fn snapshot_installed_plan_abi(
    db: &InstalledDb,
    root_dir: &Path,
    plan_name: &str,
) -> Result<Option<PartAbi>> {
    let Some(plan) = db.get_plan(plan_name).await? else {
        return Ok(None);
    };

    let parts = db.get_parts_by_plan_id(plan.id).await?;
    let mut libraries = std::collections::BTreeMap::new();
    let mut imported_symbols = std::collections::BTreeSet::new();

    for part in parts {
        let files = db.get_files(part.id).await?;
        for file in files {
            if file.file_type != wright_registry::database::FileType::File {
                continue;
            }
            let abs_path = root_dir.join(file.path.trim_start_matches('/'));
            if !abs_path.exists() {
                continue;
            }
            if file.path.contains(".so")
                && let Ok(Some(elf_abi)) = extract_elf_abi(&abs_path)
            {
                libraries.insert(file.path.trim_start_matches('/').to_string(), elf_abi);
            }
            if let Ok(Some(imports)) = extract_elf_imported_symbols(&abs_path) {
                imported_symbols.extend(imports);
            }
        }
    }

    if libraries.is_empty() && imported_symbols.is_empty() {
        return Ok(None);
    }

    let mut part_abi = PartAbi {
        libraries,
        imported_symbols,
        abi_hash: String::new(),
    };
    part_abi.recompute_overall_hash();
    Ok(Some(part_abi))
}

/// Evaluate ABI compatibility between old and new snapshots, accounting for
/// plan manifest policy (such as `abi_stability = "inlined"` or `abi_epoch` bumps).
fn evaluate_plan_abi_compatibility(
    old_abi: &PartAbi,
    new_abi: &PartAbi,
    manifest: &PlanManifest,
    previous_epoch: Option<u32>,
) -> AbiCompatibility {
    if manifest.metadata.abi_stability == AbiStability::Inlined {
        return AbiCompatibility::Incompatible(AbiBreakReason::PolicyInlined);
    }

    if let (Some(new_epoch), Some(old_epoch)) = (manifest.metadata.abi_epoch, previous_epoch)
        && new_epoch > old_epoch
    {
        return AbiCompatibility::Incompatible(AbiBreakReason::ExplicitEpochBump {
            old_epoch,
            new_epoch,
        });
    }

    if manifest.metadata.abi_stability == AbiStability::Fixed {
        return AbiCompatibility::Identical;
    }

    diff_abi(old_abi, new_abi)
}

/// Resolve the archive that a just-sealed (or CAS-restored) plan build must
/// have produced.
///
/// Unlike a bare `part_store.resolve(name)`, this pins the originating plan
/// and exact version/release/epoch, so a foreign archive that merely shares
/// the part name — regardless of its version — is never picked up.
pub(crate) async fn resolve_plan_part(
    part_store: &LocalPartStore,
    manifest: &PlanManifest,
    part_name: &str,
) -> Result<Option<ResolvedPartVersioned>> {
    part_store
        .resolve_from_plan(
            part_name,
            &manifest.metadata.name,
            manifest.metadata.version.as_deref().unwrap_or(""),
            manifest.metadata.release,
            manifest.metadata.epoch,
        )
        .await
        .map_err(|e| WrightError::context(format!("resolve part {}", part_name), e))
}

/// Publish a CAS entry into `parts_dir` under the name the deploy step looks
/// for, **replacing** whatever is already there.
///
/// A file that happens to sit at the destination path is not evidence that it
/// holds this content address: the part filename carries only the version
/// triple, so two different builds of the same version collide on one name. A
/// redeploy that reaches a CAS hit — `wright upgrade` after editing a bundled
/// source, or reverting an edit — finds the destination already occupied by the
/// *previous* build's archive, and trusting it deploys the wrong bytes while
/// the command reports success.
///
/// The publish is a hard link (the CAS entry is a hard link to the sealed
/// archive, so both live on the same filesystem) laid down under a temporary
/// name and atomically renamed over the destination. When the destination is
/// already the same inode as the CAS entry — the steady state — nothing is
/// copied at all.
fn publish_cas_entry(cas_path: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    if let (Ok(cas), Ok(existing)) = (std::fs::metadata(cas_path), std::fs::metadata(dest))
        && cas.dev() == existing.dev()
        && cas.ino() == existing.ino()
    {
        return Ok(());
    }

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("cas-publish.tmp");
    let _ = std::fs::remove_file(&tmp);
    match std::fs::hard_link(cas_path, &tmp) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            std::fs::copy(cas_path, &tmp)?;
        }
        Err(e) => return Err(e),
    }
    std::fs::rename(&tmp, dest)
}

/// Verify that a CAS entry actually holds the part expected from this plan
/// build. The fingerprint namespace is shared across plans and wright eras,
/// so a filename hit alone does not prove the content belongs to this plan.
fn cas_entry_matches_manifest(cas_path: &Path, manifest: &PlanManifest, part_name: &str) -> bool {
    match wright_part::archive::read_partinfo(cas_path) {
        Ok(info) => {
            info.name == part_name
                && info.plan.name == manifest.metadata.name
                && info.plan.version == manifest.metadata.version.as_deref().unwrap_or("")
                && info.plan.release == manifest.metadata.release
                && info.plan.epoch == manifest.metadata.epoch
                && info.plan.arch == manifest.metadata.arch
        }
        Err(_) => false,
    }
}

/// Run the install workflow and close every run with the per-step timing
/// report — emitted directly on success, deferred into the process-exit
/// failure report on error (see [`WorkflowTiming::log_report`]). The step
/// in flight when an error hit keeps its elapsed time and is marked failed
/// in the report; see [`WorkflowTiming`].
pub async fn execute_install(request: InstallRequest<'_>) -> Result<()> {
    let timing = WorkflowTiming::new();
    let result = execute_install_inner(request, &timing).await;
    timing.log_report("install", result.is_ok());
    result
}

async fn execute_install_inner(request: InstallRequest<'_>, timing: &WorkflowTiming) -> Result<()> {
    let InstallRequest {
        switching,
        targets,
        deps,
        rdeps,
        match_policies,
        dep_match_policies,
        deps_depth,
        rdeps_depth,
        force,
        clean,
        no_cache,
        config,
        db_path,
        root_dir,
        verbose,
        quiet,
        part_store,
        build_opts,
        run_hooks,
        dry_run,
        assume_yes,
        resolved_build_set,
        inhibit_rebuild,
        reject_outdated_targets,
        prebuilt_dirs,
        no_build,
    } = request;

    if targets.is_empty() {
        return Err(WrightError::ForgeError(
            "no targets specified (pass plan names, folio names prefixed with '@', or paths as arguments or via stdin)".into()
        ));
    }

    let resolve_step = timing.step("resolve");

    let folio_dirs = crate::resolve::folio_search_dirs(config);
    let expansion = folio::expand(&targets, &folio_dirs)?;

    if expansion.plans.is_empty() {
        return Err(WrightError::ForgeError(
            "no plans to forge after expanding folios".into(),
        ));
    }
    let targets = expansion.plans;

    // A dry run must not create or migrate the registry. The assumptions are
    // part of the predicted state, but writing them here would turn a preview
    // into a mutation before the dry-run branch is reached.
    if !dry_run {
        register_folio_assumptions(db_path, &expansion.provides).await?;
    }

    let (target_policies, dep_policies) = if match_policies.is_empty() {
        let dep_pol = if let Some(dp) = dep_match_policies {
            Some(dp)
        } else {
            Some(vec![MatchPolicy::Missing])
        };
        (vec![MatchPolicy::Outdated], dep_pol)
    } else {
        let dep_pol = dep_match_policies.or_else(|| Some(match_policies.clone()));
        (match_policies.clone(), dep_pol)
    };

    let resolve_opts = ResolveOptions {
        deps,
        rdeps,
        match_policies: target_policies,
        dep_match_policies: dep_policies,
        deps_depth,
        rdeps_depth,
        include_targets: true,
        preserve_targets: force || no_cache,
    };

    let mut build_opts = build_opts.unwrap_or_else(|| BuildPlanOptions {
        clean: force || clean || no_cache,
        force,
        no_cache,
        verbose: verbose > 0,
        quiet,
        nproc_per_isolation: config.build.nproc_per_isolation,
        ..Default::default()
    });
    // A caller-supplied option set must not weaken the cold-build contract.
    if no_cache {
        build_opts.no_cache = true;
        build_opts.clean = true;
    }

    if resolved_build_set.is_none() && reject_outdated_targets && db_path.exists() {
        validate_install_targets(&targets, config, db_path).await?;
    }

    let upgrading = resolved_build_set.is_some();
    let resolved_set = if let Some(rbs) = resolved_build_set {
        rbs
    } else {
        resolve_build_set(config, db_path, targets.clone(), resolve_opts.clone())
            .await
            .map_err(|e| WrightError::context("failed to resolve build set", e))?
    };

    let build_set: Vec<String> = resolved_set.names;
    let rebuild_reasons = resolved_set.rebuild_reasons;
    let rebuild_triggers = resolved_set.rebuild_triggers;
    let resolved_groups = resolved_set.groups;
    let resolved_origins = resolved_set.causal_origins;
    let resolved_dfs_order = resolved_set.dfs_order;

    if build_set.is_empty() {
        if !quiet {
            crate::cli_action!(
                if dry_run { "dry-run" } else { "done" },
                "{} already installed and up to date (use --force to reinstall)",
                targets.join(", ")
            );
        }
        resolve_step.success();
        return Ok(());
    }

    let plan_dirs = resolve::plan_search_dirs(config);
    let explicit_plan_names = resolve_explicit_plan_names(&plan_dirs, &targets)
        .map_err(|e| WrightError::context("explicit plan names", e))?;

    let plan = create_execution_plan(config, build_set, &build_opts, deps | rdeps)
        .map_err(|e| WrightError::context("create_execution_plan", e))?;

    let foundry = Arc::new(Foundry::new(config.clone()));
    if db_path.exists() && (upgrading || reject_outdated_targets) {
        let db = ReadOnlyDb::open_read_only(db_path).await?;
        let mut checked = HashSet::new();
        for task in plan.batches().iter().flatten() {
            let base = BuildExecutionPlan::task_base_name(task);
            if checked.insert(base) {
                let path = plan
                    .plan_path_for_task(base)
                    .or_else(|| plan.plan_path_for_task(task))
                    .ok_or_else(|| {
                        WrightError::ValidationError(format!("missing resolved plan {base}"))
                    })?;
                crate::operations::upgrade::check_candidate(&db, config, path, switching).await?;
                if switching {
                    let manifest = plan.manifest(path)?;
                    foundry.effective_isolation(&manifest, None)?;
                    if manifest.mvp.is_some() {
                        foundry.effective_isolation(&manifest, Some("mvp"))?;
                    }
                }
            }
        }
    }
    let total_batches = plan.batches().len();

    resolve_step.success();

    // Resolve each plan's CAS hit status before the confirmation prompt so the
    // preview table can report exact start..end ranges (`deploy`,
    // `compile..deploy`, `fetch..deploy`, ADR-0068). The fingerprints are
    // reused by the execution phase; a cold build defers them until after its
    // purge (ADR-0057).
    let build_cache = BuildCache::new(config.general.store_dir.clone());
    let use_prebuilt = no_build || (!prebuilt_dirs.is_empty() && !force && !no_cache);
    let prebuilt_matches = if use_prebuilt {
        resolve_prebuilt_matches(&plan, &prebuilt_dirs, part_store, no_build).await?
    } else {
        HashMap::new()
    };
    // A complete offline pool is authoritative. Computing CAS keys here
    // would require the builder's executors and original source files on
    // the installation medium. Partial pools still need the full closure
    // fingerprint to authenticate any fallback to a local build cache.
    let offline_pool =
        no_build
            && plan.batches().iter().flatten().all(|task| {
                prebuilt_matches.contains_key(BuildExecutionPlan::task_base_name(task))
            });
    let precomputed_fps = if offline_pool {
        Some(PlanFingerprints::default())
    } else if no_cache {
        None
    } else {
        Some(PlanFingerprints::compute(&plan, &foundry)?)
    };
    let mut display_cached: HashSet<String> = match (&precomputed_fps, force || no_cache) {
        (Some(fps), false) => compute_cas_hits(&plan, fps, &build_cache),
        _ => HashSet::new(),
    };
    for base in prebuilt_matches.keys() {
        display_cached.insert(base.clone());
    }

    if no_build {
        let mut missing = Vec::new();
        let mut checked = HashSet::new();
        for batch in plan.batches() {
            for task in batch {
                let base = BuildExecutionPlan::task_base_name(task);
                if !checked.insert(base.to_string()) {
                    continue;
                }
                if prebuilt_matches.contains_key(base) || display_cached.contains(base) {
                    continue;
                }
                let detail = plan
                    .plan_path_for_task(task)
                    .and_then(|p| plan.manifest(p).ok())
                    .map(|m| {
                        let ver = m.metadata.version.as_deref().unwrap_or("-");
                        format!("{base} ({ver}-{})", m.metadata.release)
                    })
                    .unwrap_or_else(|| base.to_string());
                missing.push(detail);
            }
        }
        if !missing.is_empty() {
            missing.sort();
            return Err(WrightError::PartNotFound(format!(
                "--no-build requires prebuilt archives for every missing plan; not found: {}",
                missing.join(", ")
            )));
        }
    }

    // ── Preview & Confirmation (ADR-0068) ───────────────────────────
    let resolution_rows = if dry_run || !quiet {
        build_resolution_rows(
            &plan,
            &foundry,
            &explicit_plan_names,
            &resolved_groups,
            &resolved_origins,
            &resolved_dfs_order,
            &rebuild_reasons,
            &rebuild_triggers,
            &display_cached,
            force,
            clean,
            no_cache,
            db_path,
        )
        .await
    } else {
        Vec::new()
    };
    if !quiet || dry_run {
        if no_cache {
            let keep = cache_purge::keep_entries(config, &plan)?;
            let purge = cache_purge::plan(config, db_path, &keep, &config.general.parts_dir)?;
            crate::cli_action!("purge", "{}", cache_purge::summary(&purge));
        }
        let interactive =
            !dry_run && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let prompt = interactive && !assume_yes;
        for line in crate::util::panel::format_resolution_report(&resolution_rows) {
            crate::cli_output!("{line}");
        }
        if prompt {
            let prompt_line = crate::util::panel::format_confirmation_prompt(&resolution_rows);
            crate::util::progress::term_print(&prompt_line);
            let mut answer = String::new();
            match std::io::stdin().read_line(&mut answer) {
                Ok(0) => {
                    crate::cli_output!("");
                    crate::cli_output!("Transaction cancelled.");
                    return Err(WrightError::ForgeError(
                        "installation cancelled by user".into(),
                    ));
                }
                Ok(_) => {
                    if answer.trim().to_ascii_lowercase().starts_with('n') {
                        crate::cli_output!("Transaction cancelled.");
                        return Err(WrightError::ForgeError(
                            "installation cancelled by user".into(),
                        ));
                    }
                }
                Err(error) => {
                    crate::cli_output!("");
                    return Err(WrightError::diagnostic_with_source(
                        crate::error::Diagnostic::new(
                            "failed to read the installation confirmation",
                        )
                        .help("run with `--yes` to skip the prompt"),
                        error,
                    ));
                }
            }
        }
    }

    // Pre-render every batch's task list once for debug logging.
    let batch_entries: Vec<Vec<String>> = plan
        .batches()
        .iter()
        .map(|batch| {
            batch
                .iter()
                .map(|t| {
                    let base = BuildExecutionPlan::task_base_name(t);
                    let label = plan.label_for_task(t, &build_opts);
                    if label == "build" || label == "build:full" {
                        base.to_string()
                    } else {
                        format!("{} ({})", base, label)
                    }
                })
                .collect()
        })
        .collect();
    for (idx, entries) in batch_entries.iter().enumerate() {
        tracing::debug!(
            event = "plan.batch",
            batch_num = idx + 1,
            total_batches = total_batches,
            tasks = %entries.join(", "),
            "plan batch contents",
        );
    }

    if dry_run {
        crate::cli_output!(
            "{}",
            crate::util::panel::format_dry_run_summary(&resolution_rows)
        );
        return Ok(());
    }

    // Bind launch pools to the matching recipe's repository, but never
    // attribute the external build to a Git revision from this machine.
    let mut roots = crate::operations::provenance::PlanSources::default();
    let mut sources = HashMap::new();
    for task in plan.batches().iter().flatten() {
        let base = BuildExecutionPlan::task_base_name(task);
        if !sources.contains_key(base)
            && let Some(path) = plan.plan_path_for_task(task)
        {
            let manifest = plan.manifest(path)?;
            let arch = &manifest.metadata.arch;
            let mut source = if prebuilt_matches.contains_key(base) {
                roots.archive(config, path, arch)?
            } else {
                roots.resolve(config, path, arch)?
            };
            source.plan_checksum = manifest.plan_checksum;
            sources.insert(base.to_owned(), source);
        }
    }

    let prepare_step = timing.step("prepare");

    let plan = Arc::new(plan);
    let resources = resolve::summarize_build_resources(config);
    // configure_lock = 1 permit (serializes autotools-style configure scripts).
    // compile_lock   = total_cpus permits; each compile stage takes N permits
    //                  matching its declared CPU usage, so the pool stays at
    //                  exactly total_cpus in flight across the whole batch.
    let configure_lock = Arc::new(Semaphore::new(1));
    let compile_lock = Arc::new(Semaphore::new(resources.total_cpus));

    let db = InstalledDb::open(db_path)
        .await
        .map_err(|e| WrightError::context("open database", e))?;
    let ledger_dir = crate::ledger::dir(config, Some(db_path));

    // ── Crash recovery ──────────────────────────────────────────────
    wright_registry::delivery::recover_if_needed(&db).await?;
    crate::transaction::recover_transactions(root_dir, &db).await?;

    // ── Cold build purge (ADR-0057) ─────────────────────────────────
    // Recover first, purge second, start the delivery third. Recovery settles
    // any interrupted purge; the purge must precede fingerprint resolution so
    // a `sha256 = "SKIP"` source cannot be addressed from a cached artefact.
    cache_purge::recover(config, db_path)?;
    if no_cache {
        let keep = cache_purge::keep_entries(config, plan.as_ref())?;
        let purge = cache_purge::plan(config, db_path, &keep, &config.general.parts_dir)?;
        let purge_step = timing.step("purge");
        cache_purge::execute(&purge).await?;
        purge_step.success();
    }

    // ── Signal handling ─────────────────────────────────────────────
    // First Ctrl-C / SIGTERM reaps the build subprocess tree and flips the
    // cancel flag so the batch loop rolls back; a second one force-quits.
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    crate::cancellation::spawn_signal_handler(cancel_tx, quiet);

    // ── Begin delivery transaction ──────────────────────────────────
    let verb = if switching {
        "switch --source"
    } else if upgrading {
        "upgrade"
    } else {
        "install"
    };
    let command_str = format!("{verb} {}", targets.join(" "));
    let tx_id = wright_registry::delivery::begin_delivery(&db, &command_str).await?;

    // Roll back the delivery transaction and abort the moment the user
    // cancels.  Invoked at every sequential boundary (between batches, before
    // sealing each package, before deploy) so a single Ctrl-C bails promptly
    // instead of finishing the current phase first.
    macro_rules! bail_if_cancelled {
        () => {
            if *cancel_rx.borrow() {
                let _ = wright_registry::delivery::rollback_delivery(&db, tx_id).await;
                let _ = wright_registry::delivery::cleanup_delivery(&db, tx_id).await;
                return Err(WrightError::Cancelled);
            }
        };
    }

    let session = SessionContext {
        id: format!(
            "{:x}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ),
        command: command_str.clone(),
    };

    let session = crate::transaction::DeploymentSession::plans(session, sources);

    // ── Compute plan fingerprints & CAS resolution ──────────────────
    // Reuse the fingerprints computed for the resolution table. A cold build
    // could not compute them until after its purge (ADR-0057).
    let plan_fps = match precomputed_fps {
        Some(fps) => fps,
        None => PlanFingerprints::compute(&plan, &foundry)?,
    };

    // Pre-compute every part name that will be deployed across all batches,
    // so that per-batch runtime-dependency checks can distinguish "scheduled
    // in a later batch" from genuinely missing dependencies.
    let mut all_upcoming_outputs: HashSet<String> = HashSet::new();
    for batch in plan.batches() {
        for task in batch {
            let base = BuildExecutionPlan::task_base_name(task);
            let plan_path = plan
                .plan_path_for_task(task)
                .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)));
            if let Some(path) = plan_path
                && let Ok(manifest) = plan.manifest(path)
            {
                for pn in manifest_part_names(&manifest) {
                    all_upcoming_outputs.insert(pn);
                }
            }
        }
    }

    // Pre-compute CAS hits across all waves so cached tasks skip source
    // pre-fetching and the live deck agrees with the per-batch restore check.
    let all_cas_hit_tasks = if force || no_cache {
        HashSet::new()
    } else {
        compute_cas_hits(&plan, &plan_fps, &build_cache)
    };

    prepare_step.success();

    // ── Execution (Append-Only Ledger + Live Deck + Parallel Pre-Fetch) ──
    let total_unique_plans = plan
        .build_set()
        .iter()
        .map(|t| BuildExecutionPlan::task_base_name(t))
        .collect::<HashSet<_>>()
        .len();
    let mut deck_guard = LiveDeckGuard::begin(total_unique_plans, quiet);

    // Spawn cross-wave parallel source pre-fetch tasks for non-cached plans in
    // future waves (wave_idx >= 1), bounded by Foundry's network_pool semaphore.
    let mut prefetch_by_wave: HashMap<usize, Vec<tokio::task::JoinHandle<()>>> = HashMap::new();
    if !no_build {
        for (wave_idx, batch) in plan.batches().iter().enumerate().skip(1) {
            let mut handles = Vec::new();
            let mut seen_bases = HashSet::new();
            for task in batch {
                let base = BuildExecutionPlan::task_base_name(task).to_string();
                if !seen_bases.insert(base.clone())
                    || all_cas_hit_tasks.contains(task)
                    || prebuilt_matches.contains_key(&base)
                {
                    continue;
                }
                let Some(plan_path) = plan
                    .plan_path_for_task(task)
                    .or_else(|| plan.plan_path_for_task(&base))
                    .cloned()
                else {
                    continue;
                };
                let foundry_clone = Arc::clone(&foundry);
                let plan = Arc::clone(&plan);
                let no_cache_flag = build_opts.no_cache;
                let cancel_rx_clone = cancel_rx.clone();
                handles.push(tokio::spawn(async move {
                    if *cancel_rx_clone.borrow() {
                        return;
                    }
                    let Ok(manifest) = plan.manifest(&plan_path) else {
                        return;
                    };
                    let Some(plan_dir) = plan_path.parent().map(Path::to_path_buf) else {
                        return;
                    };
                    deck_start_node(&base, PipelineNode::Fetch);
                    let _ = foundry_clone
                        .prefetch_sources(&manifest, &plan_dir, no_cache_flag)
                        .await;
                    deck_finish_node(&base, PipelineNode::Fetch);
                }));
            }
            if !handles.is_empty() {
                prefetch_by_wave.insert(wave_idx, handles);
            }
        }
    }

    macro_rules! abort_all_prefetch {
        () => {
            for (_, handles) in prefetch_by_wave.drain() {
                for h in handles {
                    h.abort();
                }
            }
        };
    }

    // ── Pre-update ABI snapshots for rebuild inhibition ─────────────
    let mut pre_update_abis: HashMap<String, Option<PartAbi>> = HashMap::new();
    let mut previous_epochs: HashMap<String, Option<u32>> = HashMap::new();
    if inhibit_rebuild && !force && !no_cache {
        for task in plan.build_set() {
            let base = BuildExecutionPlan::task_base_name(task);
            if !pre_update_abis.contains_key(base) {
                if let Ok(Some(plan_rec)) = db.get_plan(base).await {
                    previous_epochs.insert(base.to_string(), Some(plan_rec.epoch as u32));
                }
                let abi_snapshot = snapshot_installed_plan_abi(&db, root_dir, base)
                    .await
                    .unwrap_or(None);
                pre_update_abis.insert(base.to_string(), abi_snapshot);
            }
        }
    }

    let mut inhibited_tasks: HashSet<String> = HashSet::new();
    let mut deployed_prebuilt: HashSet<String> = HashSet::new();

    for (batch_idx, batch) in plan.batches().iter().enumerate() {
        if *cancel_rx.borrow() {
            abort_all_prefetch!();
        }
        bail_if_cancelled!();

        // Settle any background pre-fetch tasks for this wave before starting
        // its foreground Charge::prepare so they never race on the same archive.
        if let Some(handles) = prefetch_by_wave.remove(&batch_idx) {
            for handle in handles {
                if *cancel_rx.borrow() {
                    handle.abort();
                } else {
                    let _ = handle.await;
                }
            }
        }

        let active_tasks: Vec<String> = batch
            .iter()
            .filter(|t| !inhibited_tasks.contains(BuildExecutionPlan::task_base_name(t)))
            .cloned()
            .collect();

        if active_tasks.is_empty() {
            continue;
        }

        let forge_step = timing.step("forge");

        // Collect which bases in this batch have CAS hits.
        // When --force or --no-cache is set, skip CAS lookup entirely so that
        // forge and seal always run from scratch.
        let mut cas_hit_bases: HashSet<String> = HashSet::new();
        if !force && !no_cache {
            let mut bases_seen = HashSet::new();
            for task in &active_tasks {
                let base = BuildExecutionPlan::task_base_name(task).to_string();
                if !bases_seen.insert(base.clone()) {
                    continue;
                }
                // A volatile plan has no content address (ADR-0054, [INV-SRC-04]):
                // nothing in the CAS can be proven to correspond to its current
                // inputs.
                if plan_fps.is_volatile(&base) {
                    debug!(
                        event = "cas.skipped_volatile",
                        plan_name = %base,
                        "Sources are not content-addressable — bypassing the build cache"
                    );
                    continue;
                }
                // Check if ALL parts of this plan exist in CAS.
                let plan_path = plan
                    .plan_path_for_task(task)
                    .and_then(|p| plan.manifest(p).ok());
                if let Some(ref manifest) = plan_path {
                    let fp_key = if let Some(fp) = plan_fps.get(task) {
                        fp.clone()
                    } else {
                        continue;
                    };
                    trace!(event = "fingerprint.cas_check", plan_name = %base, fp_key = %&fp_key[..8], "CAS check key computed");
                    let part_names = manifest_part_names(manifest);
                    let all_in_cas = part_names.iter().all(|pn| {
                        build_cache
                            .resolve(pn, &fp_key)
                            .is_some_and(|path| cas_entry_matches_manifest(&path, manifest, pn))
                    });
                    if all_in_cas && !part_names.is_empty() {
                        info!(event = "cas.hit", plan_name = %base, "Using cached build");
                        debug!(event = "cas.found", plan_name = %base, "Found in cache");
                        cas_hit_bases.insert(base);
                    }
                }
            }
        }

        let mut prebuilt_hit_bases: HashSet<String> = HashSet::new();
        for task in &active_tasks {
            let base = BuildExecutionPlan::task_base_name(task).to_string();
            if !cas_hit_bases.contains(&base)
                && prebuilt_matches.contains_key(&base)
                && !deployed_prebuilt.contains(&base)
            {
                prebuilt_hit_bases.insert(base);
            }
        }

        // 1. Forge all tasks in this batch in parallel.
        //    Skip tasks whose base has a CAS hit or prebuilt archive match.
        //
        //    Tasks within a batch have no inter-dependencies, so a failing
        //    task never interrupts its siblings: each failure is announced
        //    the moment it happens, every task runs to completion, and the
        //    failures are settled together once no task is left running.
        let mut join_set: JoinSet<(String, Result<()>)> = JoinSet::new();
        let mut task_ids: HashMap<tokio::task::Id, String> = HashMap::new();
        for task in &active_tasks {
            let base = BuildExecutionPlan::task_base_name(task).to_string();
            if cas_hit_bases.contains(&base) || prebuilt_matches.contains_key(&base) {
                // CAS or prebuilt archive hit — skip forge for this task.
                continue;
            }

            if no_build {
                // A CAS entry can disappear between preview and execution.
                return Err(WrightError::PartNotFound(format!(
                    "--no-build lost the cached archive for {base}"
                )));
            }
            let plan = Arc::clone(&plan);
            let foundry = Arc::clone(&foundry);
            let build_opts = build_opts.clone();
            let configure_lock = Arc::clone(&configure_lock);
            let compile_lock = Arc::clone(&compile_lock);
            let config = config.clone();
            let task = task.clone();
            let task_for_handle = task.clone();

            let abort_handle = join_set.spawn(async move {
                let outcome: Result<()> = async {
                    let plan_path = plan.plan_path_for_task(&task_for_handle).ok_or_else(|| {
                        WrightError::ForgeError(format!("no path for task {}", task_for_handle))
                    })?;
                    let base = BuildExecutionPlan::task_base_name(&task_for_handle);
                    let is_bootstrap = task_for_handle.ends_with(":bootstrap");
                    let bootstrap_excluded = plan.bootstrap_excluded_for(&task_for_handle).to_vec();

                    let manifest = plan
                        .manifest(plan_path)
                        .map_err(|e| WrightError::context(format!("read plan {}", base), e))?;

                    let mut extra_env = HashMap::new();
                    if is_bootstrap || build_opts.mvp {
                        extra_env.insert("WRIGHT_BUILD_PHASE".to_string(), "mvp".to_string());
                        for dep in &bootstrap_excluded {
                            let key = format!(
                                "WRIGHT_BOOTSTRAP_WITHOUT_{}",
                                dep.to_uppercase().replace('-', "_")
                            );
                            extra_env.insert(key, "1".to_string());
                        }
                    } else {
                        extra_env.insert("WRIGHT_BUILD_PHASE".to_string(), "full".to_string());
                    }

                    let force = if !is_bootstrap && plan.is_post_bootstrap_full(&task_for_handle) {
                        true
                    } else {
                        build_opts.force
                    };

                    // Bootstrap phase: the foundry's hash-chain checkpoint system
                    // handles stage invalidation internally.

                    let plan_dir = plan_path
                        .parent()
                        .ok_or_else(|| WrightError::ForgeError("plan path has no parent".into()))?
                        .to_path_buf();

                    let charge = foundry
                        .fetch(
                            &manifest,
                            &plan_dir,
                            FetchOptions {
                                clean: build_opts.clean,
                                no_cache: build_opts.no_cache,
                            },
                        )
                        .await?;

                    foundry
                        .forge(
                            &manifest,
                            &charge,
                            foundry.build_base_root(),
                            ForgeOptions {
                                stages: build_opts.stages.clone(),
                                force_stage: build_opts.force_stage.clone(),
                                until_stage: build_opts.until_stage.clone(),
                                skip_check: build_opts.skip_check,
                                force,
                                no_cache: build_opts.no_cache,
                                extra_env,
                                verbose: build_opts.verbose,
                                nproc_per_isolation: config.build.nproc_per_isolation,
                                configure_lock: Some(configure_lock),
                                compile_lock: Some(compile_lock),
                            },
                        )
                        .await
                        .map(|_| ())
                    // NB: no `forge {base}` context wrap here — batch
                    // settlement attaches the task name to the failure
                    // report itself.
                }
                .await;
                (task_for_handle, outcome)
            });
            task_ids.insert(abort_handle.id(), task.clone());
        }

        let seal_and_cache = async |base: &str| -> Result<()> {
            deck_start_node(base, PipelineNode::Seal);
            let plan_path = plan
                .plan_path_for_task(base)
                .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)))
                .ok_or_else(|| WrightError::ForgeError(format!("no plan path for {}", base)))?;
            let manifest = plan
                .manifest(plan_path)
                .map_err(|e| WrightError::context(format!("parse plan {}", base), e))?;

            crate::seal::package_manifest(&manifest, config, false)
                .await
                .map_err(|e| WrightError::context(format!("seal {}", base), e))?;
            deck_finish_node(base, PipelineNode::Seal);

            // Store freshly-sealed parts in CAS. Volatile plans are not stored:
            // a key that cannot be trusted to change when the inputs change
            // must never be written, or a later build would read it back.
            if let Some(fp) = plan_fps.get(base)
                && !plan_fps.is_volatile(base)
            {
                let part_names = manifest_part_names(&manifest);
                for pn in &part_names {
                    match resolve_plan_part(part_store, &manifest, pn).await {
                        Ok(Some(resolved)) => {
                            if let Err(e) = build_cache.store(&resolved.path, pn, fp) {
                                warn!(event = "cas.store_failed", part_name = %pn, error = %e, "Failed to store part in CAS");
                            }
                        }
                        Ok(None) => {
                            warn!(event = "cas.store_part_missing", plan_name = %base, part_name = %pn, "Sealed part not found in part store; skipping CAS store");
                        }
                        Err(e) => {
                            warn!(event = "cas.store_failed", part_name = %pn, error = %e, "Failed to store part in CAS");
                        }
                    }
                }
            }
            Ok(())
        };

        let mut completed = Vec::new();
        // Settle the batch in completion order so a failure is reported the
        // moment it happens rather than when its predecessors finish.
        let mut failures: Vec<TaskFailure> = Vec::new();
        let mut cancelled = false;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((task, Ok(()))) => {
                    let base = BuildExecutionPlan::task_base_name(&task);
                    deck_finish_node(base, PipelineNode::Build);
                    if !task.ends_with(":bootstrap") && !plan_fps.is_volatile(base) {
                        completed.push(base.to_owned());
                    }
                }
                Ok((task, Err(error))) => {
                    if *cancel_rx.borrow() {
                        cancelled = true;
                        continue;
                    }
                    let base = BuildExecutionPlan::task_base_name(&task);
                    deck_fail_plan(base, &error);
                    failures.push(TaskFailure::failed(task, error));
                }
                Err(join_error) => {
                    if *cancel_rx.borrow() {
                        cancelled = true;
                        continue;
                    }
                    let task = task_ids
                        .remove(&join_error.id())
                        .unwrap_or_else(|| "<unknown>".to_string());
                    let base = BuildExecutionPlan::task_base_name(&task);
                    let err_obj = WrightError::ForgeError(join_error.to_string());
                    deck_fail_plan(base, &err_obj);
                    failures.push(TaskFailure::panicked(task, err_obj));
                }
            }
        }

        // The batch is the unit of progression: any failure rolls the
        // delivery transaction back and blocks the next batch.
        if cancelled || !failures.is_empty() {
            abort_all_prefetch!();
            let _ = wright_registry::delivery::rollback_delivery(&db, tx_id).await;
            let _ = wright_registry::delivery::cleanup_delivery(&db, tx_id).await;
            if cancelled {
                return Err(WrightError::Cancelled);
            }
            // Delivery has rolled back. Keep immutable results of completed peers
            // without publishing any part or hiding the original forge errors.
            for base in completed {
                if *cancel_rx.borrow() {
                    return Err(WrightError::Cancelled);
                }
                if let Err(error) = seal_and_cache(&base).await {
                    warn!(%base, %error, "Could not cache completed build for retry");
                }
            }
            let blocked = plan
                .batches()
                .iter()
                .skip(batch_idx + 1)
                .flat_map(|b| b.iter())
                .map(|t| BuildExecutionPlan::task_base_name(t))
                .filter(|base| !inhibited_tasks.contains(*base))
                .collect::<HashSet<_>>()
                .len();
            deck_guard.finish(timing.elapsed(), blocked);
            BatchFailures::settle(batch_idx + 1, total_batches, failures)?;
        }

        forge_step.success();

        // 2. Seal distinct non-bootstrap bases in this batch.
        //    Skip bases with CAS hits (they don't need re-sealing).
        let seal_step = timing.step("seal");
        let mut bases_in_batch: Vec<String> = Vec::new();
        let mut bases_seen: HashSet<String> = HashSet::new();
        for task in &active_tasks {
            let base = BuildExecutionPlan::task_base_name(task).to_string();
            if task.ends_with(":bootstrap")
                || !bases_seen.insert(base.clone())
                || cas_hit_bases.contains(&base)
                || prebuilt_matches.contains_key(&base)
            {
                continue;
            }
            bases_in_batch.push(base);
        }

        bail_if_cancelled!();
        for base in &bases_in_batch {
            bail_if_cancelled!();
            if let Err(error) = seal_and_cache(base).await {
                abort_all_prefetch!();
                let _ = wright_registry::delivery::rollback_delivery(&db, tx_id).await;
                let _ = wright_registry::delivery::cleanup_delivery(&db, tx_id).await;
                deck_fail_plan(base, &error);
                deck_guard.finish_failed(timing.elapsed());
                return Err(error);
            }
        }

        seal_step.success();

        // ── Physical ABI evaluation for reverse rebuild inhibition ────
        if inhibit_rebuild && !force && !no_cache {
            for base in &bases_in_batch {
                if let Some(Some(old_abi)) = pre_update_abis.get(base) {
                    let plan_path = plan
                        .plan_path_for_task(base)
                        .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)));
                    if let Some(path) = plan_path
                        && let Ok(manifest) = plan.manifest(path)
                        && let Ok(build_root) = foundry.build_root(&manifest)
                    {
                        let staging_dir = build_root.join("staging");
                        if let Ok(new_abi) = extract_part_abi(&staging_dir) {
                            let compat = evaluate_plan_abi_compatibility(
                                old_abi,
                                &new_abi,
                                &manifest,
                                previous_epochs.get(base).copied().flatten(),
                            );
                            if compat.is_compatible() {
                                let mut newly_inhibited = Vec::new();
                                for (downstream, trigger) in &rebuild_triggers {
                                    if trigger == base
                                        && rebuild_reasons.get(downstream)
                                            == Some(&crate::resolve::RebuildReason::LinkDependency)
                                        && !inhibited_tasks.contains(downstream)
                                    {
                                        inhibited_tasks.insert(downstream.clone());
                                        newly_inhibited.push(downstream.clone());
                                    }
                                }
                                let mut queue = newly_inhibited.clone();
                                while let Some(parent) = queue.pop() {
                                    for (downstream, trigger) in &rebuild_triggers {
                                        if trigger == &parent
                                            && rebuild_reasons.get(downstream)
                                                == Some(
                                                    &crate::resolve::RebuildReason::LinkDependency,
                                                )
                                            && !inhibited_tasks.contains(downstream)
                                        {
                                            inhibited_tasks.insert(downstream.clone());
                                            queue.push(downstream.clone());
                                            newly_inhibited.push(downstream.clone());
                                        }
                                    }
                                }
                                for item in &newly_inhibited {
                                    deck_inhibit_plan(item);
                                }
                                if !newly_inhibited.is_empty() {
                                    info!(
                                        verb = "Inhibiting",
                                        event = "abi.inhibit_rebuild",
                                        trigger = %base,
                                        inhibited = %newly_inhibited.join(", "),
                                        "ABI backward compatible; inhibited reverse rebuild of {} dependent(s)",
                                        newly_inhibited.len()
                                    );
                                }
                            } else if let AbiCompatibility::Incompatible(ref reason) = compat {
                                match reason {
                                    AbiBreakReason::SymbolsRemoved {
                                        library: _,
                                        missing,
                                    } => {
                                        let mut newly_inhibited = Vec::new();
                                        let mut cascading = Vec::new();

                                        for (downstream, trigger) in &rebuild_triggers {
                                            if trigger == base
                                                && rebuild_reasons.get(downstream)
                                                    == Some(
                                                        &crate::resolve::RebuildReason::LinkDependency,
                                                    )
                                                && !inhibited_tasks.contains(downstream)
                                            {
                                                let downstream_imports = pre_update_abis
                                                    .get(downstream)
                                                    .and_then(|opt| opt.as_ref())
                                                    .map(|abi| &abi.imported_symbols);

                                                let conflicts = if let Some(imports) =
                                                    downstream_imports
                                                    && !imports.is_empty()
                                                {
                                                    symbols_intersect(missing, imports)
                                                } else {
                                                    // Fail closed if consumer imports are unknown or empty
                                                    missing.clone()
                                                };

                                                if conflicts.is_empty() {
                                                    inhibited_tasks.insert(downstream.clone());
                                                    newly_inhibited.push(downstream.clone());
                                                    info!(
                                                        verb = "Inhibiting",
                                                        event = "abi.inhibit_rebuild",
                                                        trigger = %base,
                                                        consumer = %downstream,
                                                        "None of {} removed symbol(s) are imported by consumer; inhibited reverse rebuild",
                                                        missing.len()
                                                    );
                                                } else {
                                                    cascading.push(downstream.clone());
                                                    info!(
                                                        verb = "Cascading",
                                                        event = "abi.break_detected",
                                                        trigger = %base,
                                                        consumer = %downstream,
                                                        conflicts = %conflicts.join(", "),
                                                        "ABI break: consumer imports removed symbol(s); cascading rebuild"
                                                    );
                                                }
                                            }
                                        }

                                        let mut queue = newly_inhibited.clone();
                                        while let Some(parent) = queue.pop() {
                                            for (downstream, trigger) in &rebuild_triggers {
                                                if trigger == &parent
                                                    && rebuild_reasons.get(downstream)
                                                        == Some(
                                                            &crate::resolve::RebuildReason::LinkDependency,
                                                        )
                                                    && !inhibited_tasks.contains(downstream)
                                                {
                                                    inhibited_tasks.insert(downstream.clone());
                                                    queue.push(downstream.clone());
                                                    newly_inhibited.push(downstream.clone());
                                                }
                                            }
                                        }
                                        for item in &newly_inhibited {
                                            deck_inhibit_plan(item);
                                        }
                                    }
                                    _ => {
                                        info!(
                                            verb = "Cascading",
                                            event = "abi.break_detected",
                                            trigger = %base,
                                            reason = %reason,
                                            "ABI break detected; cascading rebuild to reverse dependents"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // 3. Deploy this wave.
        //    Also restore CAS parts for bases with CAS hits (they weren't
        //    freshly sealed above, so we need to make them available in
        //    parts_dir for the deploy step).
        let deploy_step = timing.step("deploy");
        bail_if_cancelled!();
        if !bases_in_batch.is_empty() || !cas_hit_bases.is_empty() || !prebuilt_hit_bases.is_empty()
        {
            // Publish CAS parts for bases with CAS hits.
            for base in &cas_hit_bases {
                deck_start_node(base, PipelineNode::Deploy);
                if let Some(fp) = plan_fps.get(base) {
                    let plan_path = plan
                        .plan_path_for_task(base)
                        .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)))
                        .ok_or_else(|| {
                            WrightError::ForgeError(format!("no plan path for {}", base))
                        })?;
                    let Ok(manifest) = plan.manifest(plan_path) else {
                        continue;
                    };
                    let part_names = manifest_part_names(&manifest);
                    for pn in &part_names {
                        if let Some(cas_path) = build_cache.resolve(pn, fp) {
                            // Copy CAS archive to parts_dir so the deploy
                            // step can find it via the normal part_store.
                            // Restore into the same plan subdirectory the
                            // seal step would have written.
                            let ver = manifest.metadata.version.as_deref().unwrap_or("");
                            let full_name = if manifest.metadata.epoch > 0 {
                                if ver.is_empty() {
                                    format!(
                                        "{}-{}:{}-{}.wright.tar.zst",
                                        pn,
                                        manifest.metadata.epoch,
                                        manifest.metadata.release,
                                        manifest.metadata.arch
                                    )
                                } else {
                                    format!(
                                        "{}-{}:{}-{}-{}.wright.tar.zst",
                                        pn,
                                        manifest.metadata.epoch,
                                        ver,
                                        manifest.metadata.release,
                                        manifest.metadata.arch
                                    )
                                }
                            } else if ver.is_empty() {
                                format!(
                                    "{}-{}-{}.wright.tar.zst",
                                    pn, manifest.metadata.release, manifest.metadata.arch
                                )
                            } else {
                                format!(
                                    "{}-{}-{}-{}.wright.tar.zst",
                                    pn, ver, manifest.metadata.release, manifest.metadata.arch
                                )
                            };
                            let plan_dir = config.general.parts_dir.join(&manifest.metadata.name);
                            let dest = plan_dir.join(full_name);
                            publish_cas_entry(&cas_path, &dest).map_err(|e| {
                                WrightError::context(
                                    format!(
                                        "failed to publish cached build for {pn} to {}",
                                        dest.display()
                                    ),
                                    e,
                                )
                            })?;
                        }
                    }
                }
            }

            let mut archive_paths: Vec<PathBuf> = Vec::new();
            let mut explicit: HashSet<String> = HashSet::new();

            // Collect parts from newly-sealed bases.
            for base in &bases_in_batch {
                let plan_path = plan
                    .plan_path_for_task(base)
                    .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)))
                    .ok_or_else(|| WrightError::ForgeError(format!("no plan path for {}", base)))?;
                let manifest = plan
                    .manifest(plan_path)
                    .map_err(|e| WrightError::context(format!("parse plan {}", base), e))?;

                let part_names = manifest_part_names(&manifest);
                for pn in &part_names {
                    let resolved = resolve_plan_part(part_store, &manifest, pn)
                        .await
                        .map_err(|e| {
                            WrightError::context(format!("resolve part {} after packaging", pn), e)
                        })?
                        .ok_or_else(|| {
                            WrightError::PartNotFound(format!(
                                "part {} not found after sealing",
                                pn
                            ))
                        })?;
                    archive_paths.push(resolved.path);
                    if !upgrading && explicit_plan_names.contains(base) {
                        explicit.insert(pn.clone());
                    }
                }
            }

            // Collect parts from CAS-hit bases.
            for base in &cas_hit_bases {
                if !bases_in_batch.contains(base) {
                    let plan_path = plan
                        .plan_path_for_task(base)
                        .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)))
                        .ok_or_else(|| {
                            WrightError::ForgeError(format!("no plan path for {}", base))
                        })?;
                    let manifest = plan
                        .manifest(plan_path)
                        .map_err(|e| WrightError::context(format!("parse plan {}", base), e))?;

                    let part_names = manifest_part_names(&manifest);
                    for pn in &part_names {
                        let resolved = resolve_plan_part(part_store, &manifest, pn)
                            .await
                            .map_err(|e| {
                                WrightError::context(
                                    format!("resolve part {} after CAS restore", pn),
                                    e,
                                )
                            })?
                            .ok_or_else(|| {
                                WrightError::PartNotFound(format!(
                                    "CAS part {} not found after restore",
                                    pn
                                ))
                            })?;
                        if !archive_paths.contains(&resolved.path) {
                            archive_paths.push(resolved.path);
                            if !upgrading && explicit_plan_names.contains(base) {
                                explicit.insert(pn.clone());
                            }
                        }
                    }
                }
            }

            // Collect parts from prebuilt-hit bases.
            for base in &prebuilt_hit_bases {
                if let Some(paths) = prebuilt_matches.get(base) {
                    let plan_path = plan
                        .plan_path_for_task(base)
                        .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)))
                        .ok_or_else(|| {
                            WrightError::ForgeError(format!("no plan path for {}", base))
                        })?;
                    let manifest = plan
                        .manifest(plan_path)
                        .map_err(|e| WrightError::context(format!("parse plan {}", base), e))?;
                    let part_names = manifest_part_names(&manifest);
                    for (pn, path) in part_names.iter().zip(paths.iter()) {
                        if !archive_paths.contains(path) {
                            archive_paths.push(path.clone());
                            if !upgrading && explicit_plan_names.contains(base) {
                                explicit.insert(pn.clone());
                            }
                        }
                    }
                    deployed_prebuilt.insert(base.clone());
                }
            }

            if !archive_paths.is_empty() {
                for base in &bases_in_batch {
                    deck_start_node(base, PipelineNode::Deploy);
                }
                for base in &cas_hit_bases {
                    deck_start_node(base, PipelineNode::Deploy);
                }
                for base in &prebuilt_hit_bases {
                    deck_start_node(base, PipelineNode::Deploy);
                }

                // Mark delivery as READY (all forge+seal done) before applying.
                wright_registry::delivery::delivery_ready(&db, tx_id).await?;
                wright_registry::delivery::begin_applying(&db, tx_id).await?;

                let result = crate::transaction::deploy_parts_with_explicit_targets(
                    &db,
                    &archive_paths,
                    &explicit,
                    root_dir,
                    part_store,
                    force || no_cache,
                    false,
                    Some(&all_upcoming_outputs),
                    run_hooks,
                    session.clone(),
                    &ledger_dir,
                )
                .await;

                match result {
                    Ok(results) => {
                        for (base, result) in results {
                            deck_finish_plan(&base, result.outcome, &result.version);
                        }
                    }
                    Err(e) => {
                        abort_all_prefetch!();
                        wright_registry::delivery::rollback_delivery(&db, tx_id).await?;
                        let _ = wright_registry::delivery::cleanup_delivery(&db, tx_id).await;
                        return Err(WrightError::context("deploy batch", e));
                    }
                }
            }
        }
        deploy_step.success();
    }

    abort_all_prefetch!();

    // ── Mark delivery as COMPLETED ──────────────────────────────────
    wright_registry::delivery::complete_delivery(&db, tx_id).await?;
    let _ = wright_registry::delivery::cleanup_delivery(&db, tx_id).await;

    // ── Closing summary ─────────────────────────────────────────────
    deck_guard.finish(timing.elapsed(), 0);

    Ok(())
}

/// Resolve prebuilt `.wright.tar.zst` archives matching each plan in `plan`.
///
/// A plan is satisfied only when every declared output resolves by
/// `(part_name, plan_name, version, release, epoch)` and, when both the plan
/// manifest and `.PARTINFO` provenance carry a `plan_checksum`, the checksums
/// agree. This prevents stale prebuilt archives from silently deploying after
/// `plan.toml` changes.
async fn resolve_prebuilt_matches(
    plan: &BuildExecutionPlan,
    prebuilt_dirs: &[PathBuf],
    part_store: &LocalPartStore,
    include_target_parts: bool,
) -> Result<HashMap<String, Vec<PathBuf>>> {
    let mut store = LocalPartStore::for_arch(plan.target_arch());
    for dir in prebuilt_dirs {
        store.add_search_dir(dir.clone());
    }
    if include_target_parts {
        for dir in &part_store.search_dirs {
            if !store.search_dirs.contains(dir) {
                store.add_search_dir(dir.clone());
            }
        }
    }
    if store.search_dirs.is_empty() {
        return Ok(HashMap::new());
    }

    let mut matches: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for batch in plan.batches() {
        for task in batch {
            let base = BuildExecutionPlan::task_base_name(task).to_string();
            if !seen.insert(base.clone()) {
                continue;
            }
            let Some(plan_path) = plan
                .plan_path_for_task(&base)
                .or_else(|| plan.plan_path_for_task(task))
            else {
                continue;
            };
            let manifest = plan
                .manifest(plan_path)
                .map_err(|e| WrightError::context(format!("read plan {base}"), e))?;
            let part_names = manifest_part_names(&manifest);
            if part_names.is_empty() {
                continue;
            }
            let mut resolved_paths = Vec::with_capacity(part_names.len());
            let mut complete = true;
            for pn in &part_names {
                let candidates = store
                    .resolve_all_from_plan(pn, &manifest.metadata.name)
                    .await
                    .map_err(|e| WrightError::context(format!("resolve prebuilt part {pn}"), e))?;
                let expected_ver = manifest.metadata.version.as_deref().unwrap_or("");
                let matched = candidates.into_iter().find(|cand| {
                    if cand.version != expected_ver
                        || cand.release != manifest.metadata.release
                        || cand.epoch != manifest.metadata.epoch
                    {
                        return false;
                    }
                    if let Some(ref expected_checksum) = manifest.plan_checksum
                        && let Ok(info) = wright_part::archive::read_partinfo(&cand.path)
                        && let Some(ref recorded) =
                            info.provenance.and_then(|prov| prov.plan_checksum)
                    {
                        return recorded == expected_checksum;
                    }
                    true
                });
                match matched {
                    Some(cand) => resolved_paths.push(cand.path),
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if complete {
                info!(
                    event = "prebuilt.hit",
                    plan_name = %base,
                    parts = resolved_paths.len(),
                    "Using prebuilt archive(s)"
                );
                matches.insert(base, resolved_paths);
            }
        }
    }
    Ok(matches)
}

/// Resolve which tasks have every sealed output already present in the
/// content-addressed store. A task is a hit only when all of its part names
/// resolve under the same closure fingerprint and match the manifest.
fn compute_cas_hits(
    plan: &BuildExecutionPlan,
    plan_fps: &PlanFingerprints,
    build_cache: &BuildCache,
) -> HashSet<String> {
    let mut hits = HashSet::new();
    for batch in plan.batches() {
        for task in batch {
            let base = BuildExecutionPlan::task_base_name(task);
            if plan_fps.is_volatile(base) {
                continue;
            }
            if let Some(manifest) = plan
                .plan_path_for_task(task)
                .and_then(|p| plan.manifest(p).ok())
                && let Some(fp_key) = plan_fps.get(task)
            {
                let part_names = manifest_part_names(&manifest);
                let all_in_cas = !part_names.is_empty()
                    && part_names.iter().all(|pn| {
                        build_cache
                            .resolve(pn, fp_key)
                            .is_some_and(|path| cas_entry_matches_manifest(&path, &manifest, pn))
                    });
                if all_in_cas {
                    hits.insert(task.clone());
                    hits.insert(base.to_string());
                }
            }
        }
    }
    hits
}

/// Build the flat 4-column preview rows (ADR-0068), preserving DFS order and
/// computing each plan's exact start-to-end execution range from CAS and forge
/// checkpoints.
async fn build_resolution_rows(
    plan: &BuildExecutionPlan,
    foundry: &Foundry,
    explicit_plan_names: &HashSet<String>,
    resolved_groups: &HashMap<String, ResolutionGroup>,
    resolved_origins: &HashMap<String, CausalOrigin>,
    resolved_dfs_order: &[String],
    rebuild_reasons: &HashMap<String, crate::resolve::RebuildReason>,
    rebuild_triggers: &HashMap<String, String>,
    cached_tasks: &HashSet<String>,
    force: bool,
    clean: bool,
    no_cache: bool,
    db_path: &Path,
) -> Vec<ResolutionRow> {
    let old_db = wright_registry::database::ReadOnlyDb::open_read_only(db_path)
        .await
        .ok();

    let in_plan: HashSet<String> = plan
        .build_set()
        .iter()
        .map(|t| BuildExecutionPlan::task_base_name(t).to_string())
        .collect();

    let mut ordered_bases: Vec<String> = Vec::with_capacity(in_plan.len());
    let mut seen = HashSet::new();
    for name in resolved_dfs_order {
        let base = BuildExecutionPlan::task_base_name(name).to_string();
        if in_plan.contains(&base) && seen.insert(base.clone()) {
            ordered_bases.push(base);
        }
    }
    for task in plan.build_set() {
        let base = BuildExecutionPlan::task_base_name(task).to_string();
        if seen.insert(base.clone()) {
            ordered_bases.push(base);
        }
    }

    let mut rows = Vec::with_capacity(ordered_bases.len());
    for base in ordered_bases {
        let plan_path = plan
            .plan_path_for_task(&base)
            .or_else(|| plan.plan_path_for_task(&format!("{}:bootstrap", base)));
        let manifest_opt = plan_path.and_then(|path| plan.manifest(path).ok());

        let new_version = manifest_opt
            .as_ref()
            .map(|manifest| {
                format_plan_triple(
                    manifest.metadata.epoch.into(),
                    manifest.metadata.version.as_deref().unwrap_or("-"),
                    manifest.metadata.release.into(),
                )
            })
            .unwrap_or_else(|| "-".to_string());

        let old_version = match &old_db {
            Some(db) => match db.get_plan(&base).await {
                Ok(Some(record)) => Some(format_plan_triple(
                    record.epoch,
                    &record.version,
                    record.release,
                )),
                _ => None,
            },
            None => None,
        };

        let group = resolved_groups.get(&base).copied().unwrap_or_else(|| {
            if explicit_plan_names.contains(&base) {
                ResolutionGroup::Targets
            } else if matches!(
                rebuild_reasons.get(&base),
                Some(
                    crate::resolve::RebuildReason::LinkDependency
                        | crate::resolve::RebuildReason::Transitive
                )
            ) {
                ResolutionGroup::Dependents
            } else {
                ResolutionGroup::Dependencies
            }
        });

        let origin = resolved_origins
            .get(&base)
            .cloned()
            .unwrap_or_else(|| match group {
                ResolutionGroup::Targets => CausalOrigin::Target,
                ResolutionGroup::Dependencies => {
                    let fallback = explicit_plan_names
                        .iter()
                        .next()
                        .cloned()
                        .unwrap_or_else(|| "target".to_string());
                    CausalOrigin::Dependency {
                        kind: DepKind::Link,
                        direct_parent: fallback,
                        target: None,
                    }
                }
                ResolutionGroup::Dependents => {
                    let trigger = rebuild_triggers
                        .get(&base)
                        .cloned()
                        .unwrap_or_else(|| "upstream".to_string());
                    CausalOrigin::Links {
                        direct_upstream: trigger,
                        trigger: None,
                    }
                }
            });

        let is_cas_hit = cached_tasks.contains(&base);
        let range = match (manifest_opt.as_ref(), plan_path.and_then(|p| p.parent())) {
            (Some(manifest), Some(plan_dir)) => foundry.predict_execution_range(
                manifest, plan_dir, is_cas_hit, force, clean, no_cache, "deploy",
            ),
            _ if is_cas_hit => ExecutionRange::deploy_only(),
            _ => ExecutionRange::full_install(),
        };

        let has_bootstrap = plan
            .build_set()
            .iter()
            .any(|t| t == &format!("{base}:bootstrap"));
        let display_name = if has_bootstrap {
            format!("{base} (bootstrap)")
        } else {
            base.clone()
        };

        rows.push(ResolutionRow::new(
            group,
            display_name,
            old_version.as_deref(),
            &new_version,
            range,
            origin,
        ));
    }
    rows
}

async fn register_folio_assumptions(
    db_path: &Path,
    provides: &[folio::FolioProvide],
) -> Result<()> {
    if provides.is_empty() {
        return Ok(());
    }

    let db = InstalledDb::open(db_path)
        .await
        .map_err(|e| WrightError::context("failed to open database for folio assumptions", e))?;
    for provide in provides {
        db.provide_part(&provide.name, &provide.version)
            .await
            .map_err(|e| WrightError::context(format!("failed to assume {}", provide.name), e))?;
    }
    Ok(())
}

pub(crate) fn manifest_part_names(manifest: &PlanManifest) -> Vec<String> {
    match manifest.outputs {
        Some(OutputConfig::Multi(ref parts)) => parts.iter().map(|(n, _)| n.clone()).collect(),
        _ => vec![manifest.metadata.name.clone()],
    }
}

/// Reject targets that are already installed and outdated so `wright install`
/// never silently performs an unguarded upgrade (ADR-0065).
async fn validate_install_targets(
    targets: &[String],
    config: &GlobalConfig,
    db_path: &Path,
) -> Result<()> {
    let db = ReadOnlyDb::open_read_only(db_path)
        .await
        .map_err(|e| WrightError::context("open database", e))?;

    let plan_dirs = resolve::plan_search_dirs(config);
    let index = wright_plan::discovery::PlanIndex::discover(&plan_dirs)?;
    let plan_paths = crate::resolve::resolve_targets(targets, &index, &plan_dirs)
        .map_err(|e| crate::resolve::enrich_target_not_found(e, config))
        .map_err(|e| WrightError::context("failed to resolve install targets", e))?;

    let mut outdated = Vec::new();
    for plan_path in plan_paths {
        let manifest =
            PlanManifest::from_file_for_arch(&plan_path, &config.general.arch).map_err(|e| {
                WrightError::context(format!("failed to parse plan {}", plan_path.display()), e)
            })?;
        let Some(plan) = db.get_plan(&manifest.metadata.name).await? else {
            continue;
        };
        if crate::operations::upgrade::plan_is_outdated(&db, &manifest, &plan).await? {
            let installed = format_plan_triple(plan.epoch, &plan.version, plan.release);
            let available = format_plan_triple(
                manifest.metadata.epoch as i64,
                manifest.metadata.version.as_deref().unwrap_or(""),
                manifest.metadata.release as i64,
            );
            let detail = if installed == available {
                format!("installed {installed}, plan or source changed")
            } else {
                format!("{installed} -> {available}")
            };
            outdated.push((manifest.metadata.name, detail));
        }
    }

    if outdated.is_empty() {
        return Ok(());
    }

    if outdated.len() == 1 {
        let (name, detail) = &outdated[0];
        return Err(WrightError::ValidationError(format!(
            "plan '{name}' is already installed and outdated ({detail}; use 'wright upgrade {name}' to update it)"
        )));
    }

    let names: Vec<&str> = outdated.iter().map(|(n, _)| n.as_str()).collect();
    let summary: Vec<String> = outdated.iter().map(|(n, d)| format!("{n} ({d})")).collect();
    Err(WrightError::ValidationError(format!(
        "the following plans are already installed and outdated: {}; use 'wright upgrade {}' to update them",
        summary.join(", "),
        names.join(" ")
    )))
}
