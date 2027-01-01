//! Target resolution — the first step of a Delivery.
//!
//! Resolve discovers plan files, builds a name→path index, resolves user
//! targets to canonical `plan.toml` paths, expands dependency closures, and
//! constructs a `BuildExecutionPlan` — the batched DAG that the build step
//! executes inside the Builder.
//!
//! This is step 1 of the five-step Delivery flow: resolve → fetch → build → seal → deploy.

mod bootstrap;
pub mod error;
mod graph;
mod lint;
mod resolver;

pub(crate) use ResolveError as WrightError;
pub use error::{ResolveError, Result, ResultExt};
pub use lint::{LintFinding, LintReport, lint_dependency_graph_for_targets, lint_with_policy};
pub use resolver::{
    enrich_target_not_found, folio_search_dirs, format_missing_target, plan_search_dirs,
    resolve_targets, setup_part_store, unsynced_remote_repos,
};
pub use wright_config::GlobalConfig;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use tracing::info;
use wright_model::pipeline::{CausalOrigin, DepKind, ResolutionGroup};
use wright_plan::manifest::PlanManifest;
use wright_registry::database::{InstalledDb, ReadOnlyDb};

use bootstrap::inject_bootstrap_passes;
use graph::{
    build_dep_map, construction_plan_batches, construction_plan_label, expand_missing_dependencies,
    expand_rebuild_deps,
};

#[derive(Debug, Clone)]
pub struct BuildExecutionPlan {
    target_arch: String,
    name_to_path: HashMap<String, PathBuf>,
    deps_map: HashMap<String, Vec<String>>,
    build_set: HashSet<String>,
    bootstrap_excluded: HashMap<String, Vec<String>>,
    rebuild_reasons: HashMap<String, RebuildReason>,
    batches: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildResourceSummary {
    pub total_cpus: usize,
    pub concurrent_tasks: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchPolicy {
    Missing,
    Outdated,
    Installed,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DependentsMode {
    #[default]
    None,
    Link,
    Runtime,
    Build,
    All,
}

/// Bit-flag domain for selecting which dependency fields to traverse.
///
/// Used by dependency resolution to flexibly combine build, link, and
/// runtime dependency expansion.  Multiple domains can be OR'd together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepDomain(u8);

impl Default for DepDomain {
    fn default() -> Self {
        Self::empty()
    }
}

impl DepDomain {
    pub const BUILD: Self = Self(1 << 0);
    pub const LINK: Self = Self(1 << 1);
    pub const RUNTIME: Self = Self(1 << 2);
    pub const ALL: Self = Self(0b111);

    pub fn empty() -> Self {
        Self(0)
    }

    pub fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn from_dependents_mode(mode: DependentsMode) -> Self {
        match mode {
            DependentsMode::None => Self::empty(),
            DependentsMode::Link => Self::LINK,
            DependentsMode::Runtime => Self::RUNTIME,
            DependentsMode::Build => Self::BUILD,
            DependentsMode::All => Self::ALL,
        }
    }

    pub fn from_modes(modes: &[DependentsMode]) -> Self {
        let mut result = Self::empty();
        for mode in modes {
            result.insert(Self::from_dependents_mode(*mode));
        }
        result
    }
}

/// Options for dependency/dependent resolution (`wright info --deps`/`--rdeps`).
#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    pub deps: DepDomain,
    pub rdeps: DepDomain,
    pub match_policies: Vec<MatchPolicy>,
    /// Match policies specifically for forward-expanded dependencies.
    /// When None, defaults to `[MatchPolicy::Missing]`, containing update propagation.
    pub dep_match_policies: Option<Vec<MatchPolicy>>,
    /// Maximum forward dependency traversal depth; 0 or None means unlimited.
    pub deps_depth: Option<usize>,
    /// Maximum reverse dependent traversal depth; 0 or None means unlimited.
    pub rdeps_depth: Option<usize>,
    pub include_targets: bool,
    pub preserve_targets: bool,
}

/// Options for a build run.
#[derive(Debug, Clone, Default)]
pub struct BuildPlanOptions {
    pub stages: Vec<String>,
    pub force_stage: Vec<String>,
    pub until_stage: Option<String>,
    pub fetch_only: bool,
    pub clean: bool,
    pub force: bool,
    /// Cold build (ADR-0057): purge shared caches and forbid every reuse
    /// decision for this invocation. Implies `clean`, but not `force`.
    pub no_cache: bool,
    pub skip_check: bool,
    pub verbose: bool,
    pub quiet: bool,
    pub mvp: bool,
    pub nproc_per_isolation: Option<u32>,
}

impl BuildPlanOptions {
    fn is_build_op(&self) -> bool {
        !self.fetch_only
    }
}

pub fn plan_file_fingerprint(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update(b"\n-- plan.toml --\n");
    let content = std::fs::read(path).map_err(|e| {
        WrightError::context(
            format!("failed to read {} for plan fingerprint", path.display()),
            e,
        )
    })?;
    hasher.update(&content);

    let mvp_path = path.with_file_name("mvp.toml");
    if mvp_path.exists() {
        hasher.update(b"\n-- mvp.toml --\n");
        let mvp_content = std::fs::read(&mvp_path).map_err(|e| {
            WrightError::context(
                format!("failed to read {} for plan fingerprint", mvp_path.display()),
                e,
            )
        })?;
        hasher.update(&mvp_content);
    }

    Ok(format!("{:x}", hasher.finalize()))
}

pub fn resolve_explicit_plan_names(
    plan_dirs: &[PathBuf],
    targets: &[String],
) -> Result<HashSet<String>> {
    let index = wright_plan::discovery::PlanIndex::discover(plan_dirs)?;
    let paths = resolve_targets(targets, &index, plan_dirs)?;
    Ok(paths
        .iter()
        .filter_map(|p| PlanManifest::from_file(p).ok())
        .map(|m| m.metadata.name)
        .collect())
}

/// Outcome of [`resolve_build_set`]: the plan names to build plus, when
/// reverse-dependency expansion ran, why each pulled-in plan is rebuilt and
/// which rebuilt dependency triggered its inclusion.
#[derive(Debug, Clone, Default)]
pub struct ResolvedBuildSet {
    /// External declarations the caller still needs to commit after approval.
    pub pending_provides: BTreeMap<String, String>,
    pub names: Vec<String>,
    pub rebuild_reasons: HashMap<String, RebuildReason>,
    pub rebuild_triggers: HashMap<String, String>,
    pub groups: HashMap<String, ResolutionGroup>,
    pub causal_origins: HashMap<String, CausalOrigin>,
    pub dfs_order: Vec<String>,
}

fn build_parent_chain(
    start: &str,
    parent_map: &HashMap<String, String>,
    roots: &HashSet<String>,
) -> Vec<String> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = start;
    loop {
        if !visited.insert(cur.to_string()) {
            break;
        }
        chain.push(cur.to_string());
        if roots.contains(cur) {
            break;
        }
        match parent_map.get(cur) {
            Some(parent) => cur = parent.as_str(),
            None => break,
        }
    }
    chain.reverse();
    chain
}

fn visit_dfs(
    node: &str,
    children_map: &HashMap<String, Vec<String>>,
    retained: &HashSet<String>,
    visited: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    if !visited.insert(node.to_string()) {
        return;
    }
    if retained.contains(node) {
        out.push(node.to_string());
    }
    if let Some(children) = children_map.get(node) {
        for child in children {
            visit_dfs(child, children_map, retained, visited, out);
        }
    }
}

/// Resolve a target set against the installed state in `db_path`.
///
/// Resolution is a read operation. It must never create or migrate a database:
/// a dry run, a query, and a launch against an empty target all rely on the
/// absence of a database meaning "nothing is installed". When `db_path` does
/// not exist, resolution therefore uses an empty in-memory registry and leaves
/// the filesystem untouched.
pub async fn resolve_build_set(
    config: &GlobalConfig,
    db_path: &Path,
    targets: Vec<String>,
    opts: ResolveOptions,
) -> Result<ResolvedBuildSet> {
    resolve_build_set_with_provides(config, db_path, targets, opts, BTreeMap::new()).await
}

/// Overlay the requested external providers on the installed state without
/// creating a database or persisting any part of the proposed changes.
pub async fn resolve_build_set_with_provides(
    config: &GlobalConfig,
    db_path: &Path,
    targets: Vec<String>,
    opts: ResolveOptions,
    provides: BTreeMap<String, String>,
) -> Result<ResolvedBuildSet> {
    let plan_dirs = plan_search_dirs(config);
    let index = wright_plan::discovery::PlanIndex::discover(&plan_dirs)?;
    let plans_to_build = resolve_targets(&targets, &index, &plan_dirs)
        .map_err(|e| enrich_target_not_found(e, config))?;

    if plans_to_build.is_empty() {
        return Err(ResolveError::TargetNotFound(
            "No targets found matching the requested names.".to_string(),
        ));
    }

    let mut target_roots: Vec<String> = Vec::new();
    let mut target_root_set: HashSet<String> = HashSet::new();
    for path in &plans_to_build {
        let m = PlanManifest::from_file_for_arch(path, &config.general.arch)?;
        if target_root_set.insert(m.metadata.name.clone()) {
            target_roots.push(m.metadata.name);
        }
    }

    let plans_to_build: HashSet<PathBuf> = plans_to_build
        .into_iter()
        .filter_map(|p| p.canonicalize().ok().or(Some(p)))
        .collect();
    let original_plans = plans_to_build.clone();
    let mut plans_to_build = original_plans.clone();
    let mut rebuild_reasons = HashMap::new();
    let mut rebuild_triggers = HashMap::new();
    let mut parent_map: HashMap<String, String> = HashMap::new();
    let mut parent_kinds: HashMap<String, DepKind> = HashMap::new();
    let mut children_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut groups: HashMap<String, ResolutionGroup> = HashMap::new();
    let mut causal_origins: HashMap<String, CausalOrigin> = HashMap::new();

    for name in &target_roots {
        rebuild_reasons.insert(name.clone(), RebuildReason::Explicit);
        groups.insert(name.clone(), ResolutionGroup::Targets);
        causal_origins.insert(name.clone(), CausalOrigin::Target);
    }

    let actual_deps_max = match opts.deps_depth {
        None | Some(0) => usize::MAX,
        Some(d) => d,
    };
    let actual_rdeps_max = match opts.rdeps_depth {
        None | Some(0) => usize::MAX,
        Some(d) => d,
    };

    let pending_provides;
    {
        // Keep the in-memory fallback alive for the whole resolution block.
        let in_memory_db;
        let disk_db;
        let db: &ReadOnlyDb = if db_path.exists() {
            disk_db = ReadOnlyDb::open_read_only(db_path).await.map_err(|e| {
                ResolveError::context("failed to open database for dependency resolution", e)
            })?;
            &disk_db
        } else {
            in_memory_db = InstalledDb::open_in_memory().await.map_err(|e| {
                ResolveError::context("failed to create empty resolution database", e)
            })?;
            &in_memory_db
        };

        db.check_target_arch(&config.general.arch).await?;
        pending_provides = db.pending_provides(provides).await?;
        let state = graph::DependencyState {
            db,
            pending_provides: &pending_provides,
        };
        if !opts.deps.is_empty() {
            let dep_policies = opts
                .dep_match_policies
                .as_deref()
                .unwrap_or(&[MatchPolicy::Missing]);

            let dep_count = expand_missing_dependencies(
                &mut plans_to_build,
                &index,
                state,
                dep_policies,
                opts.deps,
                actual_deps_max,
                &config.build.stable_toolchain,
                &mut rebuild_reasons,
                &mut rebuild_triggers,
                &mut parent_map,
                &mut parent_kinds,
                &mut children_map,
            )
            .await?;
            if dep_count > 0 {
                info!(
                    "resolved {} {}",
                    dep_count,
                    if dep_count == 1 {
                        "dependency"
                    } else {
                        "dependencies"
                    }
                );
            }
            for (name, reason) in &rebuild_reasons {
                if *reason == RebuildReason::Transitive && !groups.contains_key(name) {
                    groups.insert(name.clone(), ResolutionGroup::Dependencies);
                    let direct_parent = parent_map
                        .get(name)
                        .or_else(|| rebuild_triggers.get(name))
                        .cloned()
                        .unwrap_or_default();
                    let chain = if direct_parent.is_empty() {
                        Vec::new()
                    } else {
                        build_parent_chain(&direct_parent, &parent_map, &target_root_set)
                    };
                    let root_target = chain.first().cloned();
                    let kind = parent_kinds.get(name).copied().unwrap_or(DepKind::Link);
                    causal_origins.insert(
                        name.clone(),
                        CausalOrigin::Dependency {
                            kind,
                            direct_parent,
                            target: root_target,
                        },
                    );
                }
            }
        }

        if !opts.match_policies.contains(&MatchPolicy::All) {
            let mut retained = HashSet::new();
            for path in plans_to_build {
                let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                if opts.preserve_targets && original_plans.contains(&canonical) {
                    retained.insert(path);
                    continue;
                }
                if let Ok(m) = PlanManifest::from_file(&path) {
                    let is_target = original_plans.contains(&canonical);
                    let policies = if is_target {
                        &opts.match_policies
                    } else {
                        opts.dep_match_policies
                            .as_deref()
                            .unwrap_or(&[MatchPolicy::Missing])
                    };

                    if graph::dependency_matches_policy(&m.metadata.name, &index, state, policies)
                        .await?
                    {
                        retained.insert(path);
                    }
                } else {
                    retained.insert(path);
                }
            }
            plans_to_build = retained;
        }

        if !opts.rdeps.is_empty() {
            // Deployed plans, not parts: reverse-dependency expansion
            // reasons about plan names, and a plan's name need not appear
            // among deployed part names at all (multi-output plans).
            let mut installed_names: HashSet<String> = HashSet::new();
            for plan in db
                .list_plans()
                .await
                .context("failed to list deployed plans for dependents filter")?
            {
                if !db
                    .get_packages_by_plan_id(plan.id)
                    .await
                    .context("failed to list plan outputs")?
                    .is_empty()
                {
                    installed_names.insert(plan.name);
                }
            }
            let forward_roots: HashSet<String> = groups.keys().cloned().collect();
            let expansion = expand_rebuild_deps(
                &mut plans_to_build,
                &index,
                opts.rdeps,
                actual_rdeps_max,
                &installed_names,
                &config.build.stable_toolchain,
            )
            .await?;
            for (k, v) in &expansion.triggers {
                rebuild_triggers
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
                children_map.entry(v.clone()).or_default().push(k.clone());
            }
            for (k, v) in expansion.reasons {
                rebuild_reasons.entry(k.clone()).or_insert(v);
                if !groups.contains_key(&k) {
                    groups.insert(k.clone(), ResolutionGroup::Dependents);
                    let chain = rebuild_triggers
                        .get(&k)
                        .map(|trig| build_parent_chain(trig, &rebuild_triggers, &forward_roots))
                        .unwrap_or_default();
                    let direct = rebuild_triggers.get(&k).cloned().unwrap_or_default();
                    let trigger_inlined =
                        index.manifest_for(&direct).ok().flatten().is_some_and(|m| {
                            m.metadata.abi_stability == wright_plan::manifest::AbiStability::Inlined
                        });
                    let origin = if trigger_inlined || !matches!(v, RebuildReason::LinkDependency) {
                        CausalOrigin::InlinedInto(direct)
                    } else {
                        CausalOrigin::Links {
                            direct_upstream: direct,
                            trigger: chain.first().cloned(),
                        }
                    };
                    causal_origins.insert(k, origin);
                }
            }
        }
    }

    if !opts.include_targets {
        plans_to_build.retain(|p| !original_plans.contains(p));
    }

    // `plans_to_build` is a set; sort the member list so `ResolvedBuildSet`
    // is deterministic across runs (HashSet iteration is not).
    let mut names: Vec<String> = plans_to_build
        .iter()
        .map(|p| {
            PlanManifest::from_file_for_arch(p, &config.general.arch)
                .map(|m| m.metadata.name)
                .context(format!("failed to parse plan file: {}", p.display()))
        })
        .collect::<Result<Vec<String>>>()?;
    names.sort();

    let retained_set: HashSet<String> = names.iter().cloned().collect();
    let mut visited = HashSet::new();
    let mut dfs_order = Vec::new();
    for root in &target_roots {
        visit_dfs(
            root,
            &children_map,
            &retained_set,
            &mut visited,
            &mut dfs_order,
        );
    }
    let mut remaining: Vec<String> = names
        .iter()
        .filter(|n| !visited.contains(*n))
        .cloned()
        .collect();
    remaining.sort();
    for rem in remaining {
        visit_dfs(
            &rem,
            &children_map,
            &retained_set,
            &mut visited,
            &mut dfs_order,
        );
    }

    Ok(ResolvedBuildSet {
        pending_provides,
        names,
        rebuild_reasons,
        rebuild_triggers,
        groups,
        causal_origins,
        dfs_order,
    })
}

pub fn create_execution_plan(
    config: &GlobalConfig,
    targets: Vec<String>,
    opts: &BuildPlanOptions,
    dep_domain: DepDomain,
) -> Result<BuildExecutionPlan> {
    let plan_dirs = plan_search_dirs(config);
    let index = wright_plan::discovery::PlanIndex::discover(&plan_dirs)?;
    let plans_to_build = resolve_targets(&targets, &index, &plan_dirs)
        .map_err(|e| enrich_target_not_found(e, config))?;

    if plans_to_build.is_empty() {
        return Err(WrightError::ValidationError(
            "No targets specified to build.".to_string(),
        ));
    }

    let reasons: HashMap<String, RebuildReason> = plans_to_build
        .iter()
        .map(|p| {
            let m = PlanManifest::from_file_for_arch(p, &config.general.arch)?;
            Ok((m.metadata.name, RebuildReason::Explicit))
        })
        .collect::<Result<_>>()?;

    // Source-only operations never run a forge stage or consume another
    // target's build outputs, even for a set of mutually dependent plans.
    let mut graph = build_dep_map(
        &plans_to_build,
        !opts.is_build_op(),
        opts.mvp,
        reasons,
        &index,
        dep_domain,
    )?;

    if opts.is_build_op() && !opts.mvp {
        inject_bootstrap_passes(&mut graph)?;
    }

    let mut grouped_batches: Vec<Vec<String>> = Vec::new();
    for (name, batch) in construction_plan_batches(&graph.build_set, &graph.deps_map)? {
        if grouped_batches.len() <= batch {
            grouped_batches.resize_with(batch + 1, Vec::new);
        }
        grouped_batches[batch].push(name);
    }

    Ok(BuildExecutionPlan {
        target_arch: config.general.arch.clone(),
        name_to_path: graph.name_to_path,
        deps_map: graph.deps_map,
        build_set: graph.build_set,
        bootstrap_excluded: graph.bootstrap_excluded,
        rebuild_reasons: graph.rebuild_reasons,
        batches: grouped_batches,
    })
}

impl BuildExecutionPlan {
    pub fn target_arch(&self) -> &str {
        &self.target_arch
    }

    /// Every task, including cache probes and bootstrap passes, uses the same target.
    pub fn manifest(&self, path: &Path) -> wright_plan::Result<PlanManifest> {
        PlanManifest::from_file_for_arch(path, &self.target_arch)
    }

    pub fn batches(&self) -> &[Vec<String>] {
        &self.batches
    }

    pub fn plan_path_for_task(&self, task_name: &str) -> Option<&PathBuf> {
        self.name_to_path.get(task_name)
    }

    pub fn label_for_task(&self, task_name: &str, opts: &BuildPlanOptions) -> &'static str {
        construction_plan_label(task_name, &self.build_set, &self.rebuild_reasons, opts)
    }

    pub fn task_base_name(task: &str) -> &str {
        task.trim_end_matches(":bootstrap")
    }

    pub fn build_set(&self) -> &HashSet<String> {
        &self.build_set
    }

    pub fn deps_for_task(&self, task: &str) -> &[String] {
        self.deps_map.get(task).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn bootstrap_excluded_for(&self, task: &str) -> &[String] {
        self.bootstrap_excluded
            .get(task)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn is_post_bootstrap_full(&self, task: &str) -> bool {
        !task.ends_with(":bootstrap") && self.build_set.contains(&format!("{}:bootstrap", task))
    }
}

pub fn summarize_build_resources(config: &GlobalConfig) -> BuildResourceSummary {
    let available_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let total_cpus = if let Some(cap) = config.build.max_cpus {
        available_cpus.min(cap.max(1))
    } else {
        available_cpus
    };

    BuildResourceSummary {
        total_cpus,
        concurrent_tasks: total_cpus,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildReason {
    Explicit,
    LinkDependency,
    Transitive,
}

use std::ops::BitOr;

impl BitOr for DepDomain {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}
