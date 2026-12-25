use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::{Result, WrightError};
use tracing::info;

use tokio::sync::Semaphore;

use crate::config::GlobalConfig;
use crate::foundry::{CHARGE_STAGES, FetchOptions, ForgeOptions, Foundry, SourceDigest};
use crate::operations::drive::drive_batches;
use crate::resolve::{BuildExecutionPlan, BuildPlanOptions, DepDomain, create_execution_plan};
use crate::util::progress::{LiveDeckGuard, deck_fail_plan, deck_finish_plan, deck_start_node};
use wright_model::pipeline::{PipelineNode, PlanOutcome, format_plan_triple};
use wright_plan::manifest::PlanManifest;

async fn finish_build(
    manifest: &PlanManifest,
    config: &GlobalConfig,
    fetch_only: bool,
    seal: bool,
) -> Result<()> {
    let meta = &manifest.metadata;
    let outcome = if fetch_only {
        PlanOutcome::Fetched
    } else if seal {
        deck_start_node(&meta.name, PipelineNode::Seal);
        crate::seal::package_manifest(manifest, config, true)
            .await
            .map_err(|e| WrightError::context(format!("seal {}", meta.name), e))?;
        PlanOutcome::Sealed
    } else {
        PlanOutcome::Built
    };
    let version = format_plan_triple(
        meta.epoch.into(),
        meta.version.as_deref().unwrap_or("-"),
        meta.release.into(),
    );
    deck_finish_plan(&meta.name, outcome, &version);
    Ok(())
}

#[derive(Debug, Clone)]
pub struct BuildRequest {
    pub targets: Vec<String>,
    pub stages: Vec<String>,
    pub force_stages: Vec<String>,
    pub until_stage: Option<String>,
    pub skip_check: bool,
    pub clean: bool,
    pub force: bool,
    /// Cold build (ADR-0057): transactionally purge the source cache and CAS
    /// store before building and forbid every reuse decision for this
    /// invocation.
    pub no_cache: bool,
    pub mvp: bool,
    pub fetch_only: bool,
    pub seal: bool,
    pub checksum: bool,
    /// Preview the cold-build purge and the targets, then return without
    /// purging, fetching, or building.
    pub dry_run: bool,
    /// Optional isolated build sysroot overriding `build.sysroot`.
    pub sysroot: Option<PathBuf>,
    /// Optional read-only target sysroot mounted at `/sysroot` inside host-tool
    /// isolation, overriding `build.target_sysroot`.
    pub target_sysroot: Option<PathBuf>,
}

pub async fn execute_build(
    request: BuildRequest,
    config: &GlobalConfig,
    db_path: &Path,
    verbose: u8,
    quiet: bool,
) -> Result<()> {
    let owned_config;
    let config = if request.sysroot.is_some() || request.target_sysroot.is_some() {
        let mut cloned = config.clone();
        if let Some(ref sysroot) = request.sysroot {
            if !sysroot.is_absolute() {
                return Err(WrightError::ValidationError(format!(
                    "--sysroot must be an absolute path: {}",
                    sysroot.display()
                )));
            }
            cloned.build.sysroot = Some(sysroot.clone());
            cloned.build.target_sysroot = None;
        }
        if let Some(ref ts) = request.target_sysroot {
            if !ts.is_absolute() {
                return Err(WrightError::ValidationError(format!(
                    "--target-sysroot must be an absolute path: {}",
                    ts.display()
                )));
            }
            cloned.build.target_sysroot = Some(ts.clone());
            cloned.build.sysroot = None;
        }
        cloned.validate_storage_layout(db_path)?;
        owned_config = cloned;
        &owned_config
    } else {
        config
    };
    // A cold build deletes the shared source cache, so it must serialize
    // against every other state-changing command, not just other builds.
    // Lock order is fixed as `wright` then `build`; install/upgrade take the
    // same pair in the same order when they need to purge (ADR-0057).
    let _cache_lock = if request.no_cache {
        Some(
            wright_lock::acquire_lock(
                &wright_lock::lock_dir_from_db(db_path),
                wright_lock::LockIdentity::Command("wright"),
                wright_lock::LockMode::Exclusive,
            )
            .map_err(|e| WrightError::context("failed to acquire cold-build cache lock", e))?,
        )
    } else {
        None
    };

    let _command_lock = wright_lock::acquire_lock(
        &wright_lock::lock_dir_from_db(db_path),
        wright_lock::LockIdentity::Command("build"),
        wright_lock::LockMode::Exclusive,
    )
    .map_err(|e| WrightError::context("failed to acquire build command lock", e))?;

    let all_targets = crate::util::stdin::collect_stdin_args(request.targets)?;

    if all_targets.is_empty() {
        return Err(WrightError::ValidationError("no targets specified".into()));
    }

    // The batch options are built before the fast path so `--dry-run` can
    // resolve the same execution plan a real run would use.
    let options = BuildPlanOptions {
        stages: request.stages.clone(),
        force_stage: request.force_stages.clone(),
        until_stage: request.until_stage.clone(),
        fetch_only: request.fetch_only,
        clean: request.clean || request.no_cache,
        force: request.force,
        no_cache: request.no_cache,
        checksum: request.checksum,
        skip_check: request.skip_check,
        verbose: verbose > 0,
        quiet,
        mvp: request.mvp,
        nproc_per_isolation: config.build.nproc_per_isolation,
    };

    let fetch_only = request.fetch_only
        || request
            .until_stage
            .as_deref()
            .is_some_and(|stage| CHARGE_STAGES.contains(&stage));
    let seal = request.seal && !fetch_only;

    if request.dry_run {
        let plan_dirs = crate::resolve::plan_search_dirs(config);
        let explicit_targets =
            crate::resolve::resolve_explicit_plan_names(&plan_dirs, &all_targets)
                .unwrap_or_default();
        let plan = create_execution_plan(
            config,
            all_targets,
            &options,
            DepDomain::BUILD | DepDomain::LINK,
        )
        .map_err(|e| WrightError::context("create execution plan", e))?;
        let foundry = Foundry::new(config.clone());
        if request.no_cache {
            let keep = crate::operations::cache_purge::keep_entries(config, &plan)?;
            let purge = crate::operations::cache_purge::plan(
                config,
                db_path,
                &keep,
                &config.general.parts_dir,
            )?;
            crate::cli_action!(
                "purge",
                "{}",
                crate::operations::cache_purge::summary(&purge)
            );
        }
        let end_step = if request.fetch_only {
            "fetch"
        } else if let Some(ref until) = request.until_stage {
            until.as_str()
        } else if request.seal {
            "seal"
        } else {
            "staging"
        };
        let mut seen = std::collections::HashSet::new();
        let mut rows = Vec::new();
        for task in plan.build_set() {
            let base = BuildExecutionPlan::task_base_name(task).to_string();
            if !seen.insert(base.clone()) {
                continue;
            }
            let plan_path = plan.plan_path_for_task(task);
            let manifest_opt = plan_path.and_then(|p| PlanManifest::from_file(p).ok());
            let ver = manifest_opt
                .as_ref()
                .map(|m| {
                    format_plan_triple(
                        m.metadata.epoch.into(),
                        m.metadata.version.as_deref().unwrap_or("-"),
                        m.metadata.release.into(),
                    )
                })
                .unwrap_or_else(|| "-".to_string());
            let range = match (manifest_opt.as_ref(), plan_path.and_then(|p| p.parent())) {
                (Some(manifest), Some(plan_dir)) => foundry.predict_execution_range(
                    manifest,
                    plan_dir,
                    false,
                    request.force,
                    request.clean,
                    request.no_cache,
                    end_step,
                ),
                _ => wright_model::pipeline::ExecutionRange::span("fetch", end_step),
            };
            let is_target = explicit_targets.is_empty() || explicit_targets.contains(&base);
            let group = if is_target {
                wright_model::pipeline::ResolutionGroup::Targets
            } else {
                wright_model::pipeline::ResolutionGroup::Dependencies
            };
            let has_bootstrap = plan
                .build_set()
                .iter()
                .any(|t| t == &format!("{base}:bootstrap"));
            let display_name = if has_bootstrap {
                format!("{base} (bootstrap)")
            } else {
                base
            };
            rows.push(crate::util::panel::ResolutionRow::new(
                group,
                display_name,
                None,
                &ver,
                range,
                wright_model::pipeline::CausalOrigin::Target,
            ));
        }
        for line in crate::util::panel::format_resolution_report(&rows) {
            crate::cli_output!("{line}");
        }
        crate::cli_output!("{}", crate::util::panel::format_dry_run_summary(&rows));
        return Ok(());
    }

    // Fast path: single target with no dep resolution needed.
    let can_fast_path = all_targets.len() == 1
        && !all_targets[0].starts_with('@')
        && request.stages.is_empty()
        && request.until_stage.is_none()
        && !request.fetch_only
        && !request.checksum;

    if can_fast_path {
        let target = &all_targets[0];
        let plan_path = std::path::Path::new(target);
        if plan_path.is_dir() {
            let manifest = PlanManifest::from_file(&plan_path.join("plan.toml"))
                .map_err(|e| WrightError::context(format!("read plan {}", target), e))?;
            // Purge only after the target has proven to be a readable plan: a
            // typo must not destroy the shared caches before failing.
            if request.no_cache {
                crate::operations::cache_purge::recover(config, db_path)?;
                let keep =
                    crate::operations::cache_purge::keep_entries_for_manifest(config, &manifest);
                let purge = crate::operations::cache_purge::plan(
                    config,
                    db_path,
                    &keep,
                    &config.general.parts_dir,
                )?;
                crate::operations::cache_purge::execute(&purge).await?;
            }
            let started = std::time::Instant::now();
            let mut deck_guard = LiveDeckGuard::begin(1, quiet);
            let foundry = Foundry::new(config.clone());
            let mut extra_env = HashMap::new();
            if request.mvp {
                extra_env.insert("WRIGHT_BUILD_PHASE".to_string(), "mvp".to_string());
            }
            let step_result: Result<()> = async {
                let charge = foundry
                    .fetch(
                        &manifest,
                        plan_path,
                        FetchOptions {
                            clean: request.clean || request.no_cache,
                            no_cache: request.no_cache,
                        },
                    )
                    .await?;
                if !fetch_only {
                    foundry
                        .forge(
                            &manifest,
                            &charge,
                            foundry.build_base_root(),
                            ForgeOptions {
                                stages: request.stages,
                                force_stage: request.force_stages,
                                until_stage: request.until_stage,
                                skip_check: request.skip_check,
                                force: request.force,
                                no_cache: request.no_cache,
                                extra_env,
                                verbose: verbose > 0,
                                nproc_per_isolation: config.build.nproc_per_isolation,
                                configure_lock: None,
                                compile_lock: None,
                            },
                        )
                        .await?;
                }
                finish_build(&manifest, config, fetch_only, seal).await
            }
            .await;
            if let Err(err) = step_result {
                deck_fail_plan(&manifest.metadata.name, &err);
                deck_guard.finish(started.elapsed(), 0);
                return Err(err);
            }
            deck_guard.finish(started.elapsed(), 0);
            return Ok(());
        }
    }

    let plan = create_execution_plan(
        config,
        all_targets,
        &options,
        DepDomain::BUILD | DepDomain::LINK,
    )
    .map_err(|e| WrightError::context("create execution plan", e))?;

    // Purge only after every target resolved into the execution plan.
    if request.no_cache {
        crate::operations::cache_purge::recover(config, db_path)?;
        let keep = crate::operations::cache_purge::keep_entries(config, &plan)?;
        let purge = crate::operations::cache_purge::plan(
            config,
            db_path,
            &keep,
            &config.general.parts_dir,
        )?;
        crate::operations::cache_purge::execute(&purge).await?;
    }

    let plan = Arc::new(plan);
    let foundry = Arc::new(Foundry::new(config.clone()));
    let resources = crate::resolve::summarize_build_resources(config);
    let configure_lock = Arc::new(Semaphore::new(1));
    let compile_lock = Arc::new(Semaphore::new(resources.total_cpus));

    // First Ctrl-C / SIGTERM reaps the build subprocess tree and flips the
    // cancel flag so the batch loop stops; a second one force-quits.
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    crate::cancellation::spawn_signal_handler(cancel_tx, quiet);

    let total = plan
        .build_set()
        .iter()
        .map(|task| BuildExecutionPlan::task_base_name(task))
        .collect::<std::collections::HashSet<_>>()
        .len();
    let started = std::time::Instant::now();
    let mut deck = LiveDeckGuard::begin(total, quiet);
    // Keep the original manifests until every forge succeeds. Archive paths
    // on stdout can feed another command, so never publish them prematurely.
    let pending = std::sync::Mutex::new(HashMap::new());
    let result = drive_batches(
        &plan,
        quiet,
        resources.concurrent_tasks,
        |task| {
            let plan = Arc::clone(&plan);
            let foundry = Arc::clone(&foundry);
            let options = options.clone();
            let configure_lock = Arc::clone(&configure_lock);
            let compile_lock = Arc::clone(&compile_lock);
            let pending = &pending;

            async move {
                let plan_path = plan
                    .plan_path_for_task(&task)
                    .ok_or_else(|| WrightError::ForgeError(format!("no path for task {}", task)))?;
                let base = BuildExecutionPlan::task_base_name(&task);
                let is_bootstrap = task.ends_with(":bootstrap");
                let bootstrap_excluded = plan.bootstrap_excluded_for(&task).to_vec();

                let manifest = PlanManifest::from_file(plan_path)
                    .map_err(|e| WrightError::context(format!("read plan {}", base), e))?;

                let mut extra_env = HashMap::new();
                if is_bootstrap || options.mvp {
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

                // Post-bootstrap full forges need to invalidate mvp checkpoints
                let force = if !is_bootstrap && plan.is_post_bootstrap_full(&task) {
                    true
                } else {
                    options.force
                };

                // Bootstrap phase: the foundry's hash-chain checkpoint system
                // handles stage invalidation internally.

                let plan_dir = plan_path
                    .parent()
                    .ok_or_else(|| WrightError::ForgeError("plan path has no parent".into()))?
                    .to_path_buf();

                // A checkpoint hit skips forging, but a requested seal still runs.
                // When declarative `[build.env]` or a custom `sysroot` is configured,
                // let `Forge::run()` verify the full stage input hash chain rather
                // than short-circuiting before `Forge`.
                let reuse = !force
                    && !options.no_cache
                    && !options.clean
                    && config.build.env.is_empty()
                    && config.build.sysroot.is_none()
                    && config.build.target_sysroot.is_none()
                    && options.stages.is_empty()
                    && options.force_stage.is_empty()
                    && options.until_stage.is_none()
                    && !fetch_only
                    && staging_matches_checkpoint(
                        &foundry.build_root(&manifest)?,
                        &manifest,
                        &foundry.resolve_sources(&manifest, &plan_dir)?,
                    );
                if reuse {
                    info!(
                        event = "build.short_circuited",
                        plan_name = %base,
                        reason = "staging_verified",
                        "Verified staging checkpoint"
                    );
                } else {
                    let charge = foundry
                        .fetch(
                            &manifest,
                            &plan_dir,
                            FetchOptions {
                                clean: options.clean,
                                no_cache: options.no_cache,
                            },
                        )
                        .await?;

                    if !fetch_only {
                        foundry
                            .forge(
                                &manifest,
                                &charge,
                                foundry.build_base_root(),
                                ForgeOptions {
                                    stages: options.stages.clone(),
                                    force_stage: options.force_stage.clone(),
                                    until_stage: options.until_stage.clone(),
                                    skip_check: options.skip_check,
                                    force,
                                    no_cache: options.no_cache,
                                    extra_env,
                                    verbose: options.verbose,
                                    nproc_per_isolation: config.build.nproc_per_isolation,
                                    configure_lock: Some(configure_lock),
                                    compile_lock: Some(compile_lock),
                                },
                            )
                            .await?;
                    }
                }
                // A bootstrap is an intermediate of the full plan.
                if is_bootstrap && plan.build_set().contains(base) {
                    return Ok(());
                }
                if seal {
                    pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(base.to_owned(), manifest);
                    Ok(())
                } else {
                    finish_build(&manifest, config, fetch_only, false).await
                }
            }
        },
        cancel_rx.clone(),
    )
    .await;
    if let Err(error) = result {
        if !matches!(error, WrightError::Cancelled) {
            deck.finish_failed(started.elapsed());
        }
        return Err(error);
    }
    let mut pending = pending.into_inner().unwrap_or_else(|e| e.into_inner());
    for task in plan.batches().iter().flatten() {
        let base = BuildExecutionPlan::task_base_name(task);
        if let Some(manifest) = pending.remove(base) {
            if *cancel_rx.borrow() {
                return Err(WrightError::Cancelled);
            }
            if let Err(error) = finish_build(&manifest, config, false, true).await {
                deck_fail_plan(base, &error);
                deck.finish_failed(started.elapsed());
                return Err(error);
            }
        }
    }
    deck.finish(started.elapsed(), 0);
    Ok(())
}

/// Verify that `staging/` on disk matches the output manifest stored in the
/// checkpoint **and** that the checkpoint was built from the current sources
/// (ADR-0054).  Returns `false` when there is no checkpoint, no recorded
/// manifest, the recorded inputs differ from the current ones, or the on-disk
/// tree does not match — in every such case the caller must run a real build
/// rather than trust the short-circuit.
fn staging_matches_checkpoint(
    build_root: &std::path::Path,
    manifest: &PlanManifest,
    sources: &SourceDigest,
) -> bool {
    use crate::foundry::checkpoint::Checkpoint;
    use crate::foundry::staging_manifest::compute_dir_manifest;

    // A volatile plan has no content address, so no recorded output can be
    // proven to belong to the current inputs.
    if sources.is_volatile() {
        return false;
    }

    let staging_dir = build_root.join("staging");
    let checkpoint = match Checkpoint::load(
        build_root.to_path_buf(),
        &manifest.metadata.name,
        manifest.metadata.version.as_deref().unwrap_or(""),
        sources.as_str(),
    ) {
        Ok(ck) => ck,
        Err(_) => return false,
    };

    if checkpoint.recorded_source_digest() != sources.as_str() {
        return false;
    }

    let Some(stored) = checkpoint.output_manifest_hash("staging") else {
        return false;
    };

    match compute_dir_manifest(&staging_dir) {
        Ok(actual) => actual == stored,
        Err(_) => false,
    }
}
