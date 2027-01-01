pub mod checkpoint;
pub mod executor;
pub mod fetch;
pub mod layers;
pub mod logging;
pub mod pipeline;
pub mod staging_manifest;
pub mod variables;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::info;

use crate::builder::executor::ExecutorRegistry;
use crate::builder::fetch::Fetcher;
use crate::config::GlobalConfig;
use crate::error::{Result, WrightError};
use crate::isolation::IsolationLevel;
use wright_plan::manifest::PlanManifest;

pub use crate::builder::fetch::{FETCH_STAGES, FetchResult, SourceDigest};
pub use crate::builder::pipeline::{Pipeline, PipelineContext};

/// Result of running a plan's user-defined forge stages (`prepare..staging`).
///
/// Forge stops strictly at `staging/`. Slicing `staging/` into `outputs/` and
/// packing `.wright.tar.zst` archives belong to `crate::package` (ADR-0072).
#[derive(Debug)]
pub struct BuildResult {
    pub staging_dir: PathBuf,
    pub build_root: PathBuf,
    pub logs_dir: PathBuf,
    /// Weakest effective isolation policy across the pipeline and its hooks.
    pub isolation: IsolationLevel,
}

/// Options that control source materialization ([`Builder::fetch`]).
#[derive(Debug, Default, Clone)]
pub struct FetchOptions {
    /// Remove the entire `build_root` before fetching.
    pub clean: bool,
    /// Cold build (ADR-0057): forbid every reuse decision for this invocation.
    pub no_cache: bool,
}

/// Options that control user-stage execution ([`Builder::forge`]).
#[derive(Default)]
pub struct BuildOptions {
    pub stages: Vec<String>,
    pub force_stage: Vec<String>,
    pub until_stage: Option<String>,
    pub skip_check: bool,
    pub force: bool,
    /// Cold build (ADR-0057): forbid stage checkpoint and staging-cache reuse.
    pub no_cache: bool,
    pub extra_env: HashMap<String, String>,
    pub verbose: bool,
    pub nproc_per_isolation: Option<u32>,
    pub configure_lock: Option<Arc<Semaphore>>,
    pub compile_lock: Option<Arc<Semaphore>>,
}

/// Workspace coordinator for a plan's fetch and forge steps (ADR-0072).
///
/// Rather than nesting a sub-pipeline inside a monolithic `build` call,
/// `Builder` exposes two independent, composable steps:
///
/// 1. [`Builder::fetch`] — built-in source materialization (`Fetcher`:
///    `fetch → verify → extract`) producing `build_root/source/` and a
///    content-addressed [`SourceDigest`].
/// 2. [`Builder::forge`] — user-defined `[pipeline.<stage>]` execution
///    (`Forge`: `prepare → configure → compile → check → staging`) producing
///    `build_root/staging/`.
///
/// Output slicing (`Mold`) and archive creation are owned by `crate::package`.
pub struct Builder {
    config: GlobalConfig,
    executors: ExecutorRegistry,
    network_pool: Arc<Semaphore>,
}

impl Builder {
    pub fn new(config: GlobalConfig) -> Self {
        let mut executors = ExecutorRegistry::new();
        if let Err(e) = executors.load_from_dir(&config.general.executors_dir) {
            tracing::warn!(
                "Failed to load executors from {}: {}",
                config.general.executors_dir.display(),
                e
            );
        }
        let network_pool = Arc::new(Semaphore::new(
            config.network.max_concurrent_downloads.max(1),
        ));
        Self {
            config,
            executors,
            network_pool,
        }
    }

    fn default_isolation(&self) -> Result<IsolationLevel> {
        self.config
            .build
            .default_isolation
            .parse::<IsolationLevel>()
            .map_err(|error| {
                WrightError::context(
                    format!(
                        "invalid build.default_isolation '{}'",
                        self.config.build.default_isolation
                    ),
                    error,
                )
            })
    }

    pub(crate) fn effective_isolation(
        &self,
        manifest: &PlanManifest,
        build_phase: Option<&str>,
    ) -> Result<IsolationLevel> {
        crate::builder::pipeline::effective_manifest_isolation(
            manifest,
            build_phase,
            &self.executors,
            self.default_isolation()?,
        )
    }

    /// Resolve a plan's sources to their content address (ADR-0054).
    ///
    /// Cheap enough to call before every cache decision: reading local source
    /// files is the only filesystem work, and nothing is fetched or extracted.
    pub fn resolve_sources(
        &self,
        manifest: &PlanManifest,
        plan_dir: &Path,
    ) -> Result<SourceDigest> {
        Fetcher::new(&self.config, self.network_pool.clone()).resolve_sources(manifest, plan_dir)
    }

    /// Base root directory passed to the isolation sandbox (`build.sysroot`
    /// when configured, otherwise the host `/`).
    pub fn build_base_root(&self) -> &Path {
        self.config
            .build
            .sysroot
            .as_deref()
            .unwrap_or_else(|| Path::new("/"))
    }

    /// The plan's build key: a content address of everything that determines
    /// the artefact.
    ///
    /// The sources contribute through their [`SourceDigest`], never through
    /// their declaration in the manifest — a plan that hashes its own text
    /// rather than its inputs is exactly the defect ADR-0054 closes.
    pub fn compute_build_key(
        &self,
        manifest: &PlanManifest,
        sources: &SourceDigest,
    ) -> Result<String> {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        let meta = &manifest.metadata;
        for field in [
            "wright-build-v2",
            &meta.name,
            meta.version.as_deref().unwrap_or(""),
            &meta.release.to_string(),
            &meta.arch,
            sources.as_str(),
        ] {
            hasher.update(field);
            hasher.update([0]);
        }
        // Cross builds share a portable CAS key across launch directories (ADR-0077).
        if let Some(root) = &self.config.build.sysroot {
            hasher.update(b"sysroot:");
            hasher.update(root.as_os_str().as_encoded_bytes());
        } else if self.config.build.target_sysroot.is_some() {
            hasher.update(b"cross");
        }
        hasher.update([0]);

        // Use the same ordered hooks, executors, isolation and environment as
        // checkpoint validation, without the local work and staging paths.
        let env = self.declared_env(manifest).collect();
        let isolation = self.default_isolation()?;
        for phase in ["full", "mvp"] {
            if phase == "mvp" && manifest.mvp.is_none() {
                continue;
            }
            let order = pipeline::stage_order_for_manifest(manifest, Some(phase));
            let hashes = pipeline::compute_expected_hashes(
                manifest,
                &order,
                &env,
                Some(phase),
                &self.executors,
                isolation,
                sources.as_str(),
            )?;
            hasher.update(phase);
            for name in order {
                if let Some(hash) = hashes.get(&name) {
                    hasher.update(hash);
                }
            }
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    fn declared_env<'a>(
        &'a self,
        manifest: &'a PlanManifest,
    ) -> impl Iterator<Item = (String, String)> + 'a {
        // Resolve the architecture before injecting variables into scripts or
        // hashing them. A nested ${ARCH} must not depend on HashMap iteration.
        self.config
            .build
            .env
            .iter()
            .chain(&manifest.options.env)
            .filter(|(key, _)| key.as_str() != "ARCH")
            .map(|(key, value)| {
                (
                    key.clone(),
                    value.replace("${ARCH}", &manifest.metadata.arch),
                )
            })
    }

    pub fn build_root(&self, manifest: &PlanManifest) -> Result<PathBuf> {
        let work_dir = if self.config.build.work_dir.is_absolute() {
            self.config.build.work_dir.clone()
        } else {
            std::env::current_dir()
                .map_err(|e| WrightError::context("failed to get cwd", e))?
                .join(&self.config.build.work_dir)
        };
        let arch = &self.config.general.arch;
        if !wright_model::is_target_arch(arch)
            || !wright_model::arch_matches(&manifest.metadata.arch, arch)
        {
            return Err(WrightError::ValidationError(format!(
                "{}: plan architecture {} does not match target {arch}",
                manifest.metadata.name, manifest.metadata.arch
            )));
        }
        // Keep existing x86_64 workspaces usable. Other targets need independent
        // checkpoints, extracted source trees and staging directories.
        let work_dir = if arch == "x86_64" {
            work_dir
        } else {
            work_dir.join(format!("@{arch}"))
        };
        let ver = manifest.metadata.version.as_deref().unwrap_or("");
        if ver.is_empty() {
            Ok(work_dir.join(format!("{}-noversion", manifest.metadata.name)))
        } else {
            Ok(work_dir.join(format!("{}-{}", manifest.metadata.name, ver)))
        }
    }

    pub async fn clean(&self, manifest: &PlanManifest) -> Result<()> {
        let build_root = self.build_root(manifest)?;
        if tokio::fs::metadata(&build_root).await.is_ok() {
            crate::builder::layers::force_clean_dir(&build_root).await?;
            tracing::debug!("Removed build directory: {}", build_root.display());
        }
        Ok(())
    }

    pub async fn prefetch_sources(
        &self,
        manifest: &PlanManifest,
        plan_dir: &Path,
        no_cache: bool,
    ) -> Result<()> {
        let charge = Fetcher::with_no_cache(&self.config, self.network_pool.clone(), no_cache);
        charge.prefetch(manifest, plan_dir).await
    }

    /// Step 1: Materialize sources into `build_root/source/` via Fetcher
    /// (`fetch → verify → extract`) and return their content-addressed digest.
    pub async fn fetch(
        &self,
        manifest: &PlanManifest,
        plan_dir: &Path,
        opts: FetchOptions,
    ) -> Result<FetchResult> {
        if opts.clean {
            self.clean(manifest).await?;
        }

        let build_root = self.build_root(manifest)?;
        crate::util::fs::ensure_public_tree_async(&build_root, &self.config.build.work_dir).await?;

        // Reap any stale overlay mounts left behind by a prior crash or
        // forced termination. This prevents EBUSY when cleaning or rewriting
        // the build root.
        if tokio::fs::metadata(&build_root).await.is_ok()
            && let Err(e) = crate::builder::layers::detach_stale_mounts(&build_root).await
        {
            tracing::warn!(
                event = "build.stale_mount_cleanup_failed",
                path = %build_root.display(),
                error = %e,
                "Failed to detach stale mounts; continuing"
            );
        }

        let charge = Fetcher::with_no_cache(&self.config, self.network_pool.clone(), opts.no_cache);
        charge.prepare(manifest, plan_dir, &build_root).await
    }

    /// Step 2: Execute the plan's user-defined forge stages (`prepare..staging`)
    /// from the prepared source tree in `charge`, producing `build_root/staging/`.
    pub async fn forge(
        &self,
        manifest: &PlanManifest,
        charge: &FetchResult,
        base_root: &Path,
        opts: BuildOptions,
    ) -> Result<BuildResult> {
        let timing = crate::util::timing::WorkflowTiming::new();
        let full = opts.stages.is_empty() && opts.until_stage.is_none();
        let result = self
            .forge_inner(manifest, charge, base_root, opts, timing.clone())
            .await;
        self.record_build_ledger(manifest, &timing, full, &result);
        result
    }

    /// Append the attempt's cost record to the plan ledger. Advisory:
    /// failures (read-only ledger for non-root builders, missing dirs) are
    /// logged and dropped — audit data must never fail a build.
    fn record_build_ledger(
        &self,
        manifest: &PlanManifest,
        timing: &crate::util::timing::WorkflowTiming,
        full: bool,
        result: &Result<BuildResult>,
    ) {
        let summary = timing.summary();
        if summary.steps.is_empty() {
            // The attempt bailed before any work ran (argument validation);
            // a zero-work record would only add noise.
            return;
        }
        let staging_dir = self
            .build_root(manifest)
            .map(|root| root.join("staging"))
            .ok();
        let (staging_bytes, staging_files) = staging_dir
            .as_deref()
            .filter(|dir| dir.is_dir())
            .map(crate::ledger::dir_stats)
            .map(|(bytes, files)| (Some(bytes), Some(files)))
            .unwrap_or((None, None));
        let source_bytes =
            Fetcher::new(&self.config, self.network_pool.clone()).sources_bytes(manifest);
        let record = crate::ledger::BuildRecord {
            ts: chrono::Utc::now().to_rfc3339(),
            kind: "build",
            plan: manifest.metadata.name.clone(),
            version: manifest.metadata.version.clone().unwrap_or_default(),
            release: manifest.metadata.release,
            plan_checksum: manifest.plan_checksum.clone(),
            host: wright_package::platform::HostInfo::probe(false),
            wright_version: env!("CARGO_PKG_VERSION").to_string(),
            success: result.is_ok(),
            error: result
                .as_ref()
                .err()
                .map(|e| crate::util::diagnostic::flatten_error_causes(e)),
            full,
            duration_secs: summary.total.as_secs_f64(),
            stages: summary
                .steps
                .iter()
                .map(|s| crate::ledger::StageTiming {
                    name: s.name.clone(),
                    secs: s.elapsed.as_secs_f64(),
                    ok: s.ok,
                })
                .collect(),
            source_bytes: Some(source_bytes),
            staging_bytes,
            staging_files,
        };
        let ledger_dir = self.config.general.ledger_dir.clone();
        if let Err(e) = crate::ledger::append_build_record(&ledger_dir, &record) {
            tracing::warn!(
                event = "ledger.record_failed",
                plan_name = %manifest.metadata.name,
                error = %e,
                "could not append build record to ledger"
            );
        }
    }

    async fn forge_inner(
        &self,
        manifest: &PlanManifest,
        charge: &FetchResult,
        base_root: &Path,
        opts: BuildOptions,
        timing: crate::util::timing::WorkflowTiming,
    ) -> Result<BuildResult> {
        let build_phase = opts.extra_env.get("WRIGHT_BUILD_PHASE").map(String::as_str);
        let default_isolation = self.default_isolation()?;
        let effective_isolation = crate::builder::pipeline::effective_manifest_isolation(
            manifest,
            build_phase,
            &self.executors,
            default_isolation,
        )?;

        let build_root = self.build_root(manifest)?;
        crate::util::fs::ensure_public_tree_async(&build_root, &self.config.build.work_dir).await?;

        if tokio::fs::metadata(&build_root).await.is_ok()
            && let Err(e) = crate::builder::layers::detach_stale_mounts(&build_root).await
        {
            tracing::warn!(
                event = "build.stale_mount_cleanup_failed",
                path = %build_root.display(),
                error = %e,
                "Failed to detach stale mounts; continuing"
            );
        }

        let staging_dir = build_root.join("staging");
        let logs_dir = build_root.join("logs");
        let output_dir = staging_dir.clone();
        let partial = !opts.stages.is_empty() || opts.until_stage.is_some();

        if !opts.stages.is_empty() && opts.until_stage.is_some() {
            return Err(WrightError::BuildError(
                "cannot combine --stage with --until-stage".to_string(),
            ));
        }

        if let Some(ref stage_name) = opts.until_stage {
            let order = crate::builder::pipeline::stage_order_for_manifest(manifest, build_phase);
            if !order.iter().any(|stage| stage == stage_name) {
                return Err(WrightError::BuildError(format!(
                    "stage '{stage_name}' not found in build order"
                )));
            }
        }

        if !opts.stages.is_empty() && !build_root.join("layers").exists() {
            return Err(WrightError::BuildError(
                "cannot use --stage: no previous build found (layers/ does not exist). Run a full build first.".to_string()
            ));
        }

        ensure_clean_dir(&staging_dir).await?;
        ensure_clean_dir(&logs_dir).await?;

        let rlimits = crate::isolation::ResourceLimits {
            memory_mb: manifest
                .options
                .memory_limit
                .or(self.config.build.memory_limit),
            cpu_time_secs: manifest
                .options
                .cpu_time_limit
                .or(self.config.build.cpu_time_limit),
            timeout_secs: manifest.options.timeout.or(self.config.build.timeout),
        };

        let available = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        let total_cpus = if let Some(cap) = self.config.build.max_cpus {
            available.min(cap.max(1) as u32)
        } else {
            available
        };
        let cpu_count = opts
            .nproc_per_isolation
            .or(self.config.build.nproc_per_isolation)
            .unwrap_or(total_cpus);

        if let Some(epoch) = self.config.build.env.get(wright_config::SOURCE_DATE_EPOCH)
            && opts
                .extra_env
                .get(wright_config::SOURCE_DATE_EPOCH)
                .is_some_and(|value| value != epoch)
        {
            return Err(WrightError::ValidationError(format!(
                "{} overrides the release SOURCE_DATE_EPOCH",
                manifest.metadata.name
            )));
        }
        let vars = self.stage_variables(manifest, &build_root, &opts.extra_env);

        let mut forge = crate::builder::pipeline::Pipeline::new(PipelineContext {
            manifest,
            source_dir: charge.dir.clone(),
            vars,
            working_dir: &build_root,
            logs_dir: &logs_dir,
            base_root: base_root.to_path_buf(),
            target_sysroot: self.config.build.target_sysroot.clone(),
            work_dir: build_root.clone(),
            output_dir: output_dir.clone(),
            stages: opts.stages,
            force_stage: opts.force_stage,
            stop_after_stage: opts.until_stage,
            skip_check: opts.skip_check,
            force: opts.force,
            no_cache: opts.no_cache,
            executors: &self.executors,
            default_isolation,
            rlimits: rlimits.clone(),
            verbose: opts.verbose,
            cpu_count: Some(cpu_count),
            configure_lock: opts.configure_lock,
            compile_cpu_count: Some(total_cpus),
            compile_lock: opts.compile_lock,
            source_digest: charge.digest.clone(),
            timing: timing.clone(),
        })?;

        let plan_name = &manifest.metadata.name;
        crate::util::progress::deck_start_node(
            plan_name,
            wright_model::pipeline::PipelineNode::Build,
        );
        info!(
            verb = "Building",
            event = "build.started",
            plan_name = %plan_name,
            "{}",
            plan_name,
        );
        if let Err(e) = forge.run().await {
            info!(
                event = "build.failed",
                plan_name = %plan_name,
                error = %crate::util::diagnostic::flatten_error_causes(&e),
                "Build failed"
            );
            return Err(e);
        }
        info!(
            event = "build.completed",
            plan_name = %plan_name,
            "build completed"
        );

        // Fail fast on an empty staging tree. A successful forge that produces
        // zero output almost always means a stale checkpoint, a broken install
        // stage, or output corruption — shipping it would publish a part that
        // deploys nothing. Only enforce this for full (non-partial) forges
        // that are expected to reach staging.
        if !partial && !dir_is_populated(&staging_dir) {
            return Err(WrightError::BuildError(format!(
                "forge completed but staging tree {} contains no files \
                 (stale checkpoint, broken install stage, or output corruption — \
                 re-run with --force --clean)",
                staging_dir.display()
            )));
        }

        crate::util::progress::deck_finish_node(
            plan_name,
            wright_model::pipeline::PipelineNode::Build,
        );

        Ok(BuildResult {
            staging_dir,
            build_root,
            logs_dir,
            isolation: effective_isolation,
        })
    }

    fn stage_variables(
        &self,
        manifest: &PlanManifest,
        build_root: &Path,
        extra_env: &HashMap<String, String>,
    ) -> HashMap<String, String> {
        let staging_dir = build_root.join("staging");
        let target_dir = build_root.join("target");

        let mut vars = variables::standard_variables(variables::VariableContext {
            name: &manifest.metadata.name,
            version: manifest.metadata.version.as_deref().unwrap_or(""),
            release: manifest.metadata.release,
            arch: &manifest.metadata.arch,
            workdir: &target_dir.to_string_lossy(),
            part_dir: &staging_dir.to_string_lossy(),
            main_part_name: &manifest.metadata.name,
            main_part_dir: &staging_dir.to_string_lossy(),
        });

        vars.extend(self.declared_env(manifest));
        vars.extend(extra_env.clone());
        vars
    }

    fn checkpoint_inputs(
        &self,
        manifest: &PlanManifest,
        build_root: &Path,
        digest: &SourceDigest,
        extra_env: &HashMap<String, String>,
    ) -> Result<(Vec<String>, HashMap<String, String>)> {
        let phase = extra_env.get("WRIGHT_BUILD_PHASE").map(String::as_str);
        let mut order = pipeline::stage_order_for_manifest(manifest, phase);
        let expected = pipeline::compute_expected_hashes(
            manifest,
            &order,
            &self.stage_variables(manifest, build_root, extra_env),
            phase,
            &self.executors,
            self.default_isolation()?,
            &pipeline::checkpoint_seed(
                digest,
                self.build_base_root(),
                self.config.build.target_sysroot.as_deref(),
            ),
        )?;
        order.retain(|stage| expected.contains_key(stage));
        Ok((order, expected))
    }

    pub(crate) fn staging_matches_checkpoint(
        &self,
        manifest: &PlanManifest,
        sources: &SourceDigest,
        extra_env: &HashMap<String, String>,
    ) -> Result<bool> {
        if sources.is_volatile() {
            return Ok(false);
        }
        let root = self.build_root(manifest)?;
        let Ok(cp) = checkpoint::Checkpoint::load(
            root.clone(),
            &manifest.metadata.name,
            manifest.metadata.version.as_deref().unwrap_or(""),
            sources.as_str(),
        ) else {
            return Ok(false);
        };
        let Some(stored) = cp.output_manifest_hash("staging") else {
            return Ok(false);
        };
        if cp.recorded_source_digest() != sources.as_str() {
            return Ok(false);
        }
        let (order, expected) = self.checkpoint_inputs(manifest, &root, sources, extra_env)?;
        if !expected.contains_key("staging") || cp.find_rewind_point(&order, &expected).is_some() {
            return Ok(false);
        }
        Ok(
            staging_manifest::compute_dir_manifest(&root.join("staging"))
                .is_ok_and(|actual| actual == stored),
        )
    }

    /// Predict the start-to-end [`wright_model::pipeline::ExecutionRange`] for
    /// a plan before execution (ADR-0068), using the exact same CAS and
    /// hash-chain checkpoint predicates that the executor relies on.
    pub fn predict_execution_range(
        &self,
        manifest: &PlanManifest,
        plan_dir: &Path,
        is_cas_hit: bool,
        force: bool,
        clean: bool,
        no_cache: bool,
        end_step: &str,
    ) -> wright_model::pipeline::ExecutionRange {
        use wright_model::pipeline::ExecutionRange;

        if is_cas_hit && !force && !no_cache && end_step == "install" {
            return ExecutionRange::install_only();
        }
        if force || clean || no_cache {
            return if end_step == "fetch" {
                ExecutionRange::single("fetch")
            } else {
                ExecutionRange::span("fetch", end_step)
            };
        }

        let Ok(digest) = self.resolve_sources(manifest, plan_dir) else {
            return ExecutionRange::span("fetch", end_step);
        };
        if digest.is_volatile() {
            return ExecutionRange::span("fetch", end_step);
        }

        let Ok(build_root) = self.build_root(manifest) else {
            return ExecutionRange::span("fetch", end_step);
        };
        if !build_root.join(".wright-checkpoint.json").exists() {
            return ExecutionRange::span("fetch", end_step);
        }

        let version = manifest.metadata.version.as_deref().unwrap_or("");
        let Ok(cp) = crate::builder::checkpoint::Checkpoint::load(
            build_root.clone(),
            &manifest.metadata.name,
            version,
            digest.as_str(),
        ) else {
            return ExecutionRange::span("fetch", end_step);
        };
        if cp.recorded_source_digest() != digest.as_str() {
            return ExecutionRange::span("fetch", end_step);
        }

        let extra_env = HashMap::from([("WRIGHT_BUILD_PHASE".into(), "full".into())]);
        let Ok((active_stages, expected)) =
            self.checkpoint_inputs(manifest, &build_root, &digest, &extra_env)
        else {
            return ExecutionRange::span("fetch", end_step);
        };
        if active_stages.is_empty() {
            return ExecutionRange::span("fetch", end_step);
        }

        match cp.find_rewind_point(&active_stages, &expected) {
            None => {
                if end_step == "install" {
                    ExecutionRange::span("package", "install")
                } else {
                    ExecutionRange::single(end_step)
                }
            }
            Some(0) => ExecutionRange::span("fetch", end_step),
            Some(idx) => ExecutionRange::span(active_stages[idx].clone(), end_step),
        }
    }
}

async fn ensure_clean_dir(dir: &Path) -> Result<()> {
    if tokio::fs::metadata(dir).await.is_ok() {
        match tokio::fs::remove_dir_all(dir).await {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                let _ = nix::mount::umount2(&dir.join("target"), nix::mount::MntFlags::MNT_DETACH);
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if let Err(e2) = tokio::fs::remove_dir_all(dir).await {
                    // A directory we cannot clean (root-owned leftovers, stale
                    // mounts) would silently poison the next build.  Fail
                    // loudly so the user knows to intervene rather than
                    // shipping a partial or empty result.
                    return Err(WrightError::BuildError(format!(
                        "could not clean {} (busy after retry): {e2} \
                         (stale overlayfs or root-owned leftovers — re-run with --clean or as root)",
                        dir.display()
                    )));
                }
            }
            Err(e) => {
                return Err(WrightError::BuildError(format!(
                    "could not clean {}: {e} \
                     (root-owned leftovers or permission denied — re-run with --clean or as root)",
                    dir.display()
                )));
            }
        }
    }
    tokio::fs::create_dir_all(dir).await.map_err(|e| {
        WrightError::context(
            format!("failed to create build directory {}", dir.display()),
            e,
        )
    })?;
    crate::util::fs::ensure_public_dir_async(dir).await.ok();
    Ok(())
}

fn dir_is_populated(dir: &Path) -> bool {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                return true;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && dir_is_populated(&p) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_manifest(path: &str) -> PlanManifest {
        PlanManifest::parse(&format!(
            r#"
name = "demo"
version = "1.0.0"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "local"
path = "{path}"

[pipeline.compile]
executor = "shell"
isolation = "none"
script = "true"
"#
        ))
        .expect("valid manifest")
    }

    /// ADR-0054 `[INV-SRC-01]`: the build key — the sole input to the closure
    /// fingerprint that addresses the CAS — must follow a local source's bytes.
    /// A key that does not move is a CAS hit that redeploys the stale part.
    #[test]
    fn build_key_follows_local_source_content() {
        let root = tempfile::tempdir().unwrap();
        let plan_dir = root.path().join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let unit = plan_dir.join("demo.service");
        std::fs::write(&unit, "ExecStart=/bin/old\n").unwrap();

        let mut config = GlobalConfig::default().rooted_for_target(root.path());
        config.general.source_dir = root.path().join("sources");
        let foundry = Builder::new(config);
        let manifest = local_manifest("demo.service");

        let before = foundry
            .compute_build_key(
                &manifest,
                &foundry.resolve_sources(&manifest, &plan_dir).unwrap(),
            )
            .unwrap();

        // Same length, different bytes, and a bumped mtime: content is what counts.
        std::fs::write(&unit, "ExecStart=/bin/new\n").unwrap();
        let after = foundry
            .compute_build_key(
                &manifest,
                &foundry.resolve_sources(&manifest, &plan_dir).unwrap(),
            )
            .unwrap();

        assert_ne!(
            before, after,
            "editing a local source must change the build key"
        );

        // Re-resolving identical content (even after a re-stat) must be stable,
        // or every build would miss the CAS.
        let stable = foundry
            .compute_build_key(
                &manifest,
                &foundry.resolve_sources(&manifest, &plan_dir).unwrap(),
            )
            .unwrap();
        assert_eq!(after, stable);
    }

    #[test]
    fn build_key_tracks_environment_and_keeps_cross_roots_portable() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("input"), "data").unwrap();
        let mut foundry = Builder::new(GlobalConfig::default().rooted_for_target(root.path()));
        let mut manifest = local_manifest("input");
        let sources = foundry.resolve_sources(&manifest, root.path()).unwrap();
        let key = |foundry: &Builder, plan: &PlanManifest| {
            foundry.compute_build_key(plan, &sources).unwrap()
        };
        let native = key(&foundry, &manifest);
        foundry.config.build.target_sysroot = Some("/a".into());
        let cross = key(&foundry, &manifest);
        assert_ne!(native, cross);
        foundry.config.build.target_sysroot = Some("/b".into());
        assert_eq!(cross, key(&foundry, &manifest));
        manifest.options.env.insert("CC".into(), "clang".into());
        let plan_key = key(&foundry, &manifest);
        assert_ne!(cross, plan_key);
        manifest
            .pipeline
            .get_mut("compile")
            .unwrap()
            .env
            .insert("CFLAGS".into(), "-O2".into());
        assert_ne!(plan_key, key(&foundry, &manifest));
    }

    /// ADR-0054 `[INV-SRC-04]`: a plan with a non-content-addressable source is
    /// reported volatile, which is what denies it CAS and checkpoint reuse.
    #[test]
    fn volatile_sources_are_reported_for_abstention() {
        let root = tempfile::tempdir().unwrap();
        let plan_dir = root.path().join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();

        let mut config = GlobalConfig::default().rooted_for_target(root.path());
        config.general.source_dir = root.path().join("sources");
        let foundry = Builder::new(config);

        let manifest = PlanManifest::parse(
            r#"
name = "demo"
version = "1.0.0"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "git"
url = "https://example.invalid/demo.git"
ref = "main"
git_metadata = true
"#,
        )
        .unwrap();

        assert!(
            foundry
                .resolve_sources(&manifest, &plan_dir)
                .unwrap()
                .is_volatile()
        );
    }

    /// ADR-0072: `Builder::fetch` only materializes `source/` and writes
    /// `.charge_prepared`; it never creates `staging/` or `outputs/`.
    #[tokio::test]
    async fn fetch_materializes_sources_without_creating_staging_or_outputs() {
        let root = tempfile::tempdir().unwrap();
        let plan_dir = root.path().join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(plan_dir.join("hello.txt"), "hello\n").unwrap();

        let mut config = GlobalConfig::default().rooted_for_target(root.path());
        config.general.source_dir = root.path().join("sources");
        config.build.work_dir = root.path().join("forge");
        let foundry = Builder::new(config);

        let manifest = local_manifest("hello.txt");
        let charge = foundry
            .fetch(&manifest, &plan_dir, FetchOptions::default())
            .await
            .unwrap();

        let build_root = foundry.build_root(&manifest).unwrap();
        assert_eq!(charge.dir, build_root.join("source"));
        assert!(charge.dir.join("hello.txt").exists());
        assert!(build_root.join(".charge_prepared").exists());
        assert!(!build_root.join("staging").exists());
        assert!(!build_root.join("outputs").exists());
    }

    /// ADR-0072: `Builder::forge` stops strictly at `staging/`; output slicing
    /// (`outputs/`) belongs exclusively to `crate::package`.
    #[tokio::test]
    async fn forge_stops_at_staging_without_creating_outputs() {
        let root = tempfile::tempdir().unwrap();
        let plan_dir = root.path().join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(plan_dir.join("hello.txt"), "hello\n").unwrap();

        let mut config = GlobalConfig::default().rooted_for_target(root.path());
        config.general.source_dir = root.path().join("sources");
        config.build.work_dir = root.path().join("forge");
        let foundry = Builder::new(config);

        let manifest = PlanManifest::parse(
            r#"
name = "forge-only"
version = "1.0.0"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "local"
path = "hello.txt"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 hello.txt ${STAGING_DIR}/usr/share/forge-only/hello.txt"

[[output]]
name = "forge-only"
"#,
        )
        .unwrap();

        let charge = foundry
            .fetch(&manifest, &plan_dir, FetchOptions::default())
            .await
            .unwrap();
        let result = foundry
            .forge(&manifest, &charge, Path::new("/"), BuildOptions::default())
            .await
            .unwrap();

        assert!(
            result
                .staging_dir
                .join("usr/share/forge-only/hello.txt")
                .exists()
        );
        assert!(
            !result.build_root.join("outputs").exists(),
            "Builder::forge must not slice or create outputs/"
        );
    }

    /// ADR-0072: Fetcher stage names (`fetch`, `verify`, `extract`) are owned
    /// by `Builder::fetch`, not `Builder::forge`.
    #[tokio::test]
    async fn forge_rejects_charge_stage_as_until_stage() {
        let root = tempfile::tempdir().unwrap();
        let plan_dir = root.path().join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(plan_dir.join("hello.txt"), "hello\n").unwrap();

        let mut config = GlobalConfig::default().rooted_for_target(root.path());
        config.general.source_dir = root.path().join("sources");
        config.build.work_dir = root.path().join("forge");
        let foundry = Builder::new(config);

        let manifest = local_manifest("hello.txt");
        let charge = foundry
            .fetch(&manifest, &plan_dir, FetchOptions::default())
            .await
            .unwrap();
        let err = foundry
            .forge(
                &manifest,
                &charge,
                Path::new("/"),
                BuildOptions {
                    until_stage: Some("fetch".to_string()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("charge stage 'fetch' must not be accepted as a forge until_stage");

        assert!(
            err.to_string().contains("not found in build order"),
            "unexpected error: {err}"
        );
    }
}
