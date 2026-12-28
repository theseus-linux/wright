use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use tracing::{debug, info};

use crate::error::{ResolveError, Result};
use wright_model::version;
use wright_plan::discovery::PlanIndex;
use wright_plan::manifest::PlanManifest;

#[derive(Debug)]
pub(crate) struct PlanGraph {
    pub(crate) name_to_path: HashMap<String, PathBuf>,
    pub(crate) deps_map: HashMap<String, Vec<String>>,
    pub(crate) build_set: HashSet<String>,
    pub(crate) rebuild_reasons: HashMap<String, super::RebuildReason>,
    pub(crate) part_to_plan: HashMap<String, String>,
    /// For bootstrap tasks (key = "{part}:bootstrap"), the deps that were
    /// excluded so the cycle could be broken.
    pub(crate) bootstrap_excluded: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone)]
pub(crate) struct CycleCandidate {
    pub(crate) part: String,
    pub(crate) excluded: Vec<String>,
}

pub(crate) fn collect_phase_deps(
    manifest: &PlanManifest,
    part_to_plan: &HashMap<String, String>,
    is_mvp: bool,
    index: Option<&PlanIndex>,
    dep_domain: super::DepDomain,
) -> Vec<String> {
    let (build, link, runtime) = if is_mvp {
        if let Some(ref mvp) = manifest.mvp {
            (
                if mvp.build_deps.is_empty() {
                    manifest.build_deps.clone()
                } else {
                    mvp.build_deps.clone()
                },
                if mvp.link_deps.is_empty() {
                    manifest.link_deps.clone()
                } else {
                    mvp.link_deps.clone()
                },
                if mvp.runtime_deps.is_empty() {
                    manifest.runtime_deps.clone()
                } else {
                    mvp.runtime_deps.clone()
                },
            )
        } else {
            (
                manifest.build_deps.clone(),
                manifest.link_deps.clone(),
                manifest.runtime_deps.clone(),
            )
        }
    } else {
        (
            manifest.build_deps.clone(),
            manifest.link_deps.clone(),
            manifest.runtime_deps.clone(),
        )
    };

    let mut deps = Vec::new();
    let mut raw_deps = Vec::new();
    if dep_domain.contains(super::DepDomain::BUILD) {
        raw_deps.extend(build.clone());
    }
    if dep_domain.contains(super::DepDomain::RUNTIME) {
        raw_deps.extend(runtime.clone());
    }
    if dep_domain.contains(super::DepDomain::LINK) {
        raw_deps.extend(link.clone());
    }

    for dep in &raw_deps {
        let dep_name = version::parse_dependency(dep)
            .unwrap_or_else(|_| (dep.clone(), None))
            .0;
        let dep_plan_name = version::parse_dep_ref(&dep_name).plan().to_string();

        if let Some(parent_plan) = part_to_plan.get(&dep_plan_name) {
            if parent_plan != &manifest.metadata.name {
                deps.push(parent_plan.clone());
            }
        } else {
            deps.push(dep_plan_name);
        }
    }

    // A build dependency is useless unless its full transitive runtime dep tree is
    // installed first. Use BFS to add ordering edges for the entire closure.
    // Only do this when the domain includes runtime deps (e.g. `wright install`).
    if dep_domain.contains(super::DepDomain::RUNTIME)
        && let Some(idx) = index
    {
        for build_dep in &build {
            let build_dep_name = version::parse_dependency(build_dep)
                .unwrap_or_else(|_| (build_dep.clone(), None))
                .0;
            let build_dep_plan_name = version::parse_dep_ref(&build_dep_name).plan().to_string();
            let build_dep_plan = part_to_plan
                .get(&build_dep_plan_name)
                .cloned()
                .unwrap_or(build_dep_plan_name);

            let mut queue = VecDeque::new();
            queue.push_back(build_dep_plan);
            let mut visited = HashSet::new();

            while let Some(cur) = queue.pop_front() {
                if !visited.insert(cur.clone()) {
                    continue;
                }
                if let Ok(Some(dep_manifest)) = idx.manifest_for(&cur) {
                    for rdep in &dep_manifest.runtime_deps {
                        let rdep_name = version::parse_dependency(rdep)
                            .unwrap_or_else(|_| (rdep.clone(), None))
                            .0;
                        let rdep_plan_name = version::parse_dep_ref(&rdep_name).plan().to_string();
                        let rdep_plan = part_to_plan
                            .get(&rdep_plan_name)
                            .cloned()
                            .unwrap_or(rdep_plan_name);
                        if rdep_plan != manifest.metadata.name {
                            deps.push(rdep_plan.clone());
                        }
                        queue.push_back(rdep_plan);
                    }
                }
            }
        }
    }

    deps
}

pub(crate) fn cycle_candidates_for(cycle: &[String], graph: &PlanGraph) -> Vec<CycleCandidate> {
    // The manifest names plans, even when a previous pass redirected
    // an edge in this component to the plan's bootstrap task.
    let cycle_set: HashSet<&str> = cycle
        .iter()
        .map(|s| super::BuildExecutionPlan::task_base_name(s))
        .collect();
    let mut candidates = Vec::new();

    for part in cycle {
        if part.ends_with(":bootstrap") || graph.build_set.contains(&format!("{part}:bootstrap")) {
            continue;
        }
        let path = match graph.name_to_path.get(part) {
            Some(p) => p,
            None => continue,
        };
        let manifest = match PlanManifest::from_file(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let has_mvp = manifest.mvp.is_some();
        if !has_mvp {
            continue;
        }

        let full_deps = collect_phase_deps(
            &manifest,
            &graph.part_to_plan,
            false,
            None,
            super::DepDomain::ALL,
        );
        let mvp_deps = collect_phase_deps(
            &manifest,
            &graph.part_to_plan,
            true,
            None,
            super::DepDomain::ALL,
        );

        let mut excluded: Vec<String> = full_deps
            .into_iter()
            .filter(|d| cycle_set.contains(d.as_str()) && !mvp_deps.contains(d))
            .collect();
        excluded.sort();
        excluded.dedup();

        if !excluded.is_empty() {
            candidates.push(CycleCandidate {
                part: part.clone(),
                excluded,
            });
        }
    }

    candidates
}

pub(crate) fn pick_candidate(mut candidates: Vec<CycleCandidate>) -> Option<CycleCandidate> {
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(|a, b| {
        let len_cmp = a.excluded.len().cmp(&b.excluded.len());
        if len_cmp == std::cmp::Ordering::Equal {
            a.part.cmp(&b.part)
        } else {
            len_cmp
        }
    });
    Some(candidates.remove(0))
}

struct SccState {
    index: usize,
    stack: Vec<String>,
    on_stack: HashMap<String, bool>,
    indices: HashMap<String, usize>,
    lowlinks: HashMap<String, usize>,
    sccs: Vec<Vec<String>>,
}

/// Return all strongly-connected components with more than one node.
pub(crate) fn find_cycles(graph: &HashMap<String, Vec<String>>) -> Vec<Vec<String>> {
    let mut state = SccState {
        index: 0,
        stack: Vec::new(),
        on_stack: HashMap::new(),
        indices: HashMap::new(),
        lowlinks: HashMap::new(),
        sccs: Vec::new(),
    };
    for node in graph.keys() {
        if !state.indices.contains_key(node.as_str()) {
            tarjan_visit(node, graph, &mut state);
        }
    }
    for component in &mut state.sccs {
        component.sort();
    }
    state.sccs.sort();
    state.sccs
}

fn tarjan_visit(v: &str, graph: &HashMap<String, Vec<String>>, s: &mut SccState) {
    let idx = s.index;
    s.indices.insert(v.to_string(), idx);
    s.lowlinks.insert(v.to_string(), idx);
    s.index += 1;
    s.stack.push(v.to_string());
    s.on_stack.insert(v.to_string(), true);

    let neighbors = graph.get(v).cloned().unwrap_or_default();
    for w in &neighbors {
        if !s.indices.contains_key(w.as_str()) {
            tarjan_visit(w, graph, s);
            let ll_w = s.lowlinks[w.as_str()];
            *s.lowlinks
                .get_mut(v)
                .expect("v was inserted at function entry") = s.lowlinks[v].min(ll_w);
        } else if *s.on_stack.get(w.as_str()).unwrap_or(&false) {
            let idx_w = s.indices[w.as_str()];
            *s.lowlinks
                .get_mut(v)
                .expect("v was inserted at function entry") = s.lowlinks[v].min(idx_w);
        }
    }

    if s.lowlinks[v] == s.indices[v] {
        let mut scc = Vec::new();
        loop {
            let w = s
                .stack
                .pop()
                .expect("stack must contain v and its descendants");
            s.on_stack.insert(w.clone(), false);
            scc.push(w.clone());
            if w == v {
                break;
            }
        }
        if scc.len() > 1 {
            s.sccs.push(scc);
        }
    }
}

/// Given an SCC (unordered set of nodes) and the full dependency graph,
/// trace an actual cycle path via DFS and return a display string like
/// "A → B → C → A". Falls back to joining members if no path is found.
pub(crate) fn format_cycle_path(scc: &[String], graph: &HashMap<String, Vec<String>>) -> String {
    let scc_set: HashSet<&str> = scc.iter().map(|s| s.as_str()).collect();

    let start = &scc[0];
    let mut stack: Vec<(&str, Vec<String>)> = vec![(start.as_str(), vec![start.clone()])];
    let mut visited: HashSet<&str> = HashSet::new();

    while let Some((node, path)) = stack.pop() {
        let neighbors = match graph.get(node) {
            Some(n) => n,
            None => continue,
        };
        for neighbor in neighbors {
            if !scc_set.contains(neighbor.as_str()) {
                continue;
            }
            if neighbor == start && path.len() > 1 {
                let mut display = path.clone();
                display.push(start.clone());
                return display.join(" → ");
            }
            if !visited.contains(neighbor.as_str()) {
                visited.insert(neighbor.as_str());
                let mut new_path = path.clone();
                new_path.push(neighbor.clone());
                stack.push((neighbor.as_str(), new_path));
            }
        }
    }

    let mut members = scc.to_vec();
    members.push(scc[0].clone());
    members.join(" → ")
}

/// For each dependency cycle in the graph, find a part with an
/// `mvp.toml` override that breaks the cycle and insert a two-pass
/// build plan: `{part}:bootstrap` runs first (no cyclic dep), then
/// the rest of the cycle, then `{part}` rebuilds fully with all deps.
pub(crate) fn inject_bootstrap_passes(graph: &mut PlanGraph) -> Result<()> {
    // A single SCC can contain several cycles. Recompute the remaining
    // components after each round. Every pass splits a previously unsplit
    // plan, so at most one bootstrap task per original plan can be added.
    loop {
        let cycles = find_cycles(&graph.deps_map);
        if cycles.is_empty() {
            debug!(event = "mvp.acyclic", "Dependency graph is acyclic");
            return Ok(());
        }
        for cycle in &cycles {
            schedule_bootstrap(graph, cycle)?;
        }
    }
}

fn schedule_bootstrap(graph: &mut PlanGraph, cycle: &[String]) -> Result<()> {
    let cycle_display = format_cycle_path(cycle, &graph.deps_map);
    info!(
        event = "mvp.cycle_detected",
        cycle = %cycle_display,
        "Detected dependency cycle"
    );

    let candidates = cycle_candidates_for(cycle, graph);
    let Some(CycleCandidate { part, excluded }) = pick_candidate(candidates) else {
        return Err(ResolveError::Cycle(format!(
            "Cannot resolve {cycle_display}. Add a sibling 'mvp.toml' that breaks this cycle."
        )));
    };

    let bootstrap_key = format!("{}:bootstrap", part);

    let mvp_manifest = PlanManifest::from_file(&graph.name_to_path[&part])?;
    let mut bootstrap_deps = collect_phase_deps(
        &mvp_manifest,
        &graph.part_to_plan,
        true,
        None,
        super::DepDomain::ALL,
    );

    // Keep redirects already made for this consumer. Unrelated
    // components and external dependents still need the full plan.
    for dep in &mut bootstrap_deps {
        let prior = format!("{dep}:bootstrap");
        if graph.deps_map[&part].contains(&prior) {
            *dep = prior;
        }
    }
    graph.deps_map.insert(bootstrap_key.clone(), bootstrap_deps);
    graph.build_set.insert(bootstrap_key.clone());
    graph
        .name_to_path
        .insert(bootstrap_key.clone(), graph.name_to_path[&part].clone());
    graph
        .bootstrap_excluded
        .insert(bootstrap_key.clone(), excluded.clone());

    if let Some(deps) = graph.deps_map.get_mut(&part) {
        deps.push(bootstrap_key.clone());
    }

    for other in cycle {
        if other == &part {
            continue;
        }
        if let Some(deps) = graph.deps_map.get_mut(other) {
            for dep in deps.iter_mut() {
                if dep == &part {
                    *dep = bootstrap_key.clone();
                }
            }
        }
    }

    info!(
        event = "mvp.cycle_resolution_scheduled",
        part = %part,
        excluded = %excluded.join(", "),
        "Scheduling cycle resolution"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{BuildPlanOptions, DepDomain, GlobalConfig, create_execution_plan};
    use std::fs;

    #[test]
    fn multiple_passes_retain_prior_redirects_and_external_full_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default();
        config.general.plans_dir = temp.path().to_owned();
        for (name, deps) in [
            ("seed", "[]"),
            ("a", "['b']"),
            ("b", "['a', 'c']"),
            ("c", "['b']"),
            ("consumer", "['a', 'b']"),
        ] {
            let dir = temp.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("plan.toml"), format!(
                "name = '{name}'\nversion = '1'\nrelease = 1\ndescription = 'test'\nlicense = 'MIT'\narch = 'x86_64'\nbuild_deps = {deps}\n"
            )).unwrap();
        }

        let schedule = |opts| {
            create_execution_plan(
                &config,
                ["consumer", "c", "b", "a", "seed"]
                    .map(String::from)
                    .to_vec(),
                &opts,
                DepDomain::ALL,
            )
        };
        for opts in [
            BuildPlanOptions {
                fetch_only: true,
                ..Default::default()
            },
            BuildPlanOptions {
                checksum: true,
                ..Default::default()
            },
        ] {
            let plan = schedule(opts).unwrap();
            assert_eq!(plan.batches().len(), 1);
            assert_eq!(plan.build_set().len(), 5);
        }
        assert!(schedule(BuildPlanOptions::default()).is_err());
        fs::write(temp.path().join("a/mvp.toml"), "build_deps = ['seed']\n").unwrap();
        assert!(schedule(BuildPlanOptions::default()).is_err());
        fs::write(temp.path().join("b/mvp.toml"), "build_deps = ['a']\n").unwrap();
        let plan = schedule(BuildPlanOptions::default()).unwrap();
        assert_eq!(plan.deps_for_task("b:bootstrap"), ["a:bootstrap"]);
        assert_eq!(plan.deps_for_task("consumer"), ["a", "b"]);
        assert_eq!(plan.bootstrap_excluded_for("b:bootstrap"), ["c"]);
        assert_eq!(
            plan.batches()
                .iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "seed",
                "a:bootstrap",
                "b:bootstrap",
                "c",
                "b",
                "a",
                "consumer"
            ]
        );
    }
}
