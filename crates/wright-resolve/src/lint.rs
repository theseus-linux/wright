//! Static repository validation. Lint never consults the installed database.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use wright_config::GlobalConfig;
use wright_model::version;
use wright_plan::{LintDiagnostic, LintLevel, PlanIndex, PlanManifest};

use crate::{
    DepDomain, Result, bootstrap, enrich_target_not_found, folio_search_dirs, graph,
    plan_search_dirs, resolve_targets,
};

/// A plan is absent for repository-wide diagnostics.
#[derive(Debug)]
pub struct LintFinding {
    pub plan: Option<String>,
    pub diagnostic: LintDiagnostic,
}

#[derive(Debug, Default)]
pub struct LintReport {
    /// Number of selected plans. Transitive dependencies are checked for
    /// references but do not acquire the selected plans' source policy.
    pub linted: usize,
    pub lines: Vec<String>,
    pub error_count: usize,
    pub warning_count: usize,
    pub diagnostics: Vec<LintFinding>,
    /// Sorted members of each cyclic strongly connected component.
    pub cycles: Vec<Vec<String>>,
}

fn error(code: &'static str, message: String) -> LintDiagnostic {
    LintDiagnostic {
        code,
        level: LintLevel::Error,
        message,
        help: None,
    }
}

impl LintReport {
    /// Keep the text report and the machine-readable findings in lockstep.
    fn record(&mut self, title: &str, plan: Option<&str>, mut findings: Vec<LintDiagnostic>) {
        if findings.is_empty() {
            return;
        }
        findings.sort_by(|a, b| (a.level, a.code, &a.message).cmp(&(b.level, b.code, &b.message)));
        findings.dedup();
        self.lines.push(format!("\n{title}"));
        for diag in findings {
            match diag.level {
                LintLevel::Error => self.error_count += 1,
                LintLevel::Warning => self.warning_count += 1,
                LintLevel::Help => {}
            }
            self.lines.push(format!(
                "  [{}] {}: {}",
                diag.code, diag.level, diag.message
            ));
            if let Some(ref help) = diag.help {
                self.lines.push(format!("    help  {help}"));
            }
            self.diagnostics.push(LintFinding {
                plan: plan.map(str::to_owned),
                diagnostic: diag,
            });
        }
    }

    pub fn failure(message: String) -> Self {
        let mut report = Self::default();
        report.record(
            "Repository Structure Report",
            None,
            vec![error("L000", message)],
        );
        report
    }
}

/// Preserve the permissive library entry point for existing clients.
pub fn lint_dependency_graph_for_targets(
    config: &GlobalConfig,
    targets: &[String],
) -> Result<LintReport> {
    lint_with_policy(config, targets, false)
}

/// A selected path may also be reached through the repository index.
/// Normalize the directory while preserving the plan filename and siblings.
fn plan_path(path: &Path) -> PathBuf {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return path.to_owned();
    };
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    dir.canonicalize()
        .map_or_else(|_| path.to_owned(), |dir| dir.join(name))
}

pub fn lint_with_policy(
    config: &GlobalConfig,
    targets: &[String],
    strict: bool,
) -> Result<LintReport> {
    let plan_dirs = plan_search_dirs(config);
    let index = PlanIndex::discover(&plan_dirs)?;
    let expanded = wright_package::folio::expand(targets, &folio_search_dirs(config))?;
    let selected: HashSet<PathBuf> = if targets.is_empty() {
        index.catalog()?.paths().map(plan_path).collect()
    } else {
        resolve_targets(&expanded.plans, &index, &plan_dirs)
            .map_err(|e| enrich_target_not_found(e, config))?
            .iter()
            .map(|path| plan_path(path))
            .collect()
    };
    let provides = expanded
        .provides
        .into_iter()
        .map(|p| (p.name, p.version))
        .collect();
    let mut report = LintReport {
        linted: selected.len(),
        ..Default::default()
    };
    let mut repository = wright_plan::lint_repository(&index)?;
    repository.extend(folio_diagnostics(&index, strict)?);
    if strict && selected.is_empty() {
        repository.push(error("L019", "no plans selected for validation".into()));
    }
    report.record("Repository Structure Report", None, repository);

    let mut pending = BTreeSet::from_iter(selected.iter().cloned());
    let mut checked = HashSet::new();
    let mut roots = HashSet::new();
    let mut parse_failure = false;
    while let Some(path) = pending.pop_first() {
        if !checked.insert(path.clone()) {
            continue;
        }
        let title = format!("Plan Report: {}", path.display());
        let manifest = match PlanManifest::from_file(&path) {
            Ok(manifest) => manifest,
            Err(e) => {
                parse_failure = true;
                report.record(
                    &title,
                    None,
                    vec![error(
                        "L009",
                        format!("failed to parse {}: {e}", path.display()),
                    )],
                );
                continue;
            }
        };
        let name = manifest.metadata.name.as_str();
        let mut diagnostics = Vec::new();
        if selected.contains(&path) {
            roots.insert(name.to_owned());
            diagnostics = match index.entry_for(name)? {
                Some(entry) if same_file(&entry.path, &path) => {
                    wright_plan::lint_plan(&index, &entry, &manifest)?
                }
                _ => wright_plan::lint_manifest(&manifest),
            };
            if strict {
                diagnostics.extend(wright_plan::lint::lint_source_inputs(&manifest));
            }
        }
        let (references, deps) =
            dep_reference_diagnostics(&manifest, &index, strict, &provides, None)?;
        diagnostics.extend(references);
        report.record(&title, Some(name), diagnostics);
        if strict && !targets.is_empty() {
            pending.extend(
                deps.iter()
                    .map(|dep| plan_path(dep))
                    .filter(|dep| !checked.contains(dep)),
            );
        }
    }

    // A changed plan can remove or rename an output or downgrade a version.
    // Inspect edges from unchanged callers to the selected plans only.
    if strict && !targets.is_empty() {
        for (name, manifest) in index.load_all()? {
            if let Some(path) = index.path_for(&name)?
                && !checked.contains(&plan_path(&path))
            {
                let (diagnostics, _) =
                    dep_reference_diagnostics(&manifest, &index, true, &provides, Some(&roots))?;
                report.record(
                    &format!("Plan Report: {}", path.display()),
                    Some(&name),
                    diagnostics,
                );
            }
        }
    }

    let collisions = namespace_collision_warnings(&index)
        .into_iter()
        .map(|message| LintDiagnostic {
            level: LintLevel::Warning,
            code: "L018",
            message,
            help: None,
        })
        .collect();
    report.record("Namespace Report", None, collisions);

    if !checked.is_empty() && !parse_failure && (strict || report.error_count == 0) {
        let graph = graph::build_dep_map(
            &checked,
            false,
            false,
            HashMap::new(),
            &index,
            DepDomain::ALL,
        )?;
        lint_dependency_graph(graph, &mut report, strict);
    }
    Ok(report)
}

/// L011: every active folio must parse, declare its own file name, and list
/// only plans in the index (ADR-0067).
fn folio_diagnostics(
    index: &wright_plan::discovery::PlanIndex,
    strict: bool,
) -> Result<Vec<wright_plan::LintDiagnostic>> {
    use wright_plan::{LintDiagnostic, LintLevel};
    let error = |message: String, help: &str| LintDiagnostic {
        code: "L011",
        level: LintLevel::Error,
        message,
        help: Some(help.to_string()),
    };

    let mut diagnostics = Vec::new();
    for folio in index.catalog()?.folios() {
        let manifest = match wright_package::folio::FolioManifest::load(&folio.path) {
            Ok(manifest) => manifest,
            Err(e) => {
                diagnostics.push(error(
                    format!("folio '@{}': {e}", folio.name),
                    "fix the folio manifest",
                ));
                continue;
            }
        };
        if manifest.folio.name != folio.name {
            diagnostics.push(error(
                format!(
                    "folio {} declares name '{}'",
                    folio.path.display(),
                    manifest.folio.name
                ),
                &format!("set `name = \"{}\"` or rename the file", folio.name),
            ));
        }
        if strict && let Some(boot) = manifest.boot {
            let paths = boot.required_entries();
            if paths.is_empty() {
                diagnostics.push(error(
                    format!("folio '@{}' declares an empty [boot] contract", folio.name),
                    "add a kernel, initramfs, bootloader or required_paths",
                ));
            }
            for (path, _) in paths {
                if !path.starts_with('/')
                    || path.trim_matches('/').is_empty()
                    || path.split('/').any(|component| component == "..")
                {
                    diagnostics.push(error(
                        format!("folio '@{}' has invalid [boot] path '{path}'", folio.name),
                        "use an absolute path inside the target root",
                    ));
                }
            }
        }
        for plan in &manifest.folio.plans {
            if index.entry_for(plan)?.is_none() {
                diagnostics.push(error(
                    format!(
                        "folio '@{}' lists '{plan}', which is not a plan in the index",
                        folio.name
                    ),
                    "fix the plan name or add the plan to a plan root",
                ));
            }
        }
    }
    Ok(diagnostics)
}

/// Output names declared by a manifest: the `[[output]]` names in
/// multi-output mode, or the plan name itself for single-output plans.
/// (Local copy of `operations::install::manifest_part_names`; kept here so
/// the resolve layer does not depend on the operations layer.)
fn manifest_output_names(manifest: &PlanManifest) -> Vec<String> {
    match manifest.outputs {
        Some(wright_plan::manifest::OutputConfig::Multi(ref parts)) => {
            parts.iter().map(|(n, _)| n.clone()).collect()
        }
        _ => vec![manifest.metadata.name.clone()],
    }
}

/// Validate both ordinary and bootstrap edges. When `incoming` is present,
/// limit validation to callers of the selected plans.
fn dep_reference_diagnostics(
    manifest: &PlanManifest,
    index: &PlanIndex,
    strict: bool,
    provides: &HashMap<String, String>,
    incoming: Option<&HashSet<String>>,
) -> Result<(Vec<LintDiagnostic>, Vec<PathBuf>)> {
    let name = &manifest.metadata.name;
    let mut diagnostics = Vec::new();
    let mut paths = Vec::new();
    let mut fields = vec![
        ("build_deps", &manifest.build_deps),
        ("link_deps", &manifest.link_deps),
        ("runtime_deps", &manifest.runtime_deps),
    ];
    if strict && let Some(mvp) = &manifest.mvp {
        fields.extend([
            ("mvp build_deps", &mvp.build_deps),
            ("mvp link_deps", &mvp.link_deps),
            ("mvp runtime_deps", &mvp.runtime_deps),
        ]);
    }

    for (field, deps) in fields {
        for raw in deps {
            let (dep_ref, constraint) = match version::parse_dependency_ref(raw) {
                Ok(reference) => reference,
                Err(e) => {
                    if incoming.is_none() {
                        diagnostics.push(error("L013", format!("plan '{name}' {field}: {e}")));
                    }
                    continue;
                }
            };
            let plan_name = dep_ref.plan();
            let entry = index.resolve_dependency(&dep_ref)?;
            if let Some(roots) = incoming
                && !roots.contains(entry.as_ref().map_or(plan_name, |entry| &entry.name))
            {
                continue;
            }
            let declared_version = if let Some(entry) = entry {
                paths.push(entry.path);
                if dep_ref.output().is_none() && (!strict || constraint.is_none()) {
                    continue;
                }
                // The closure walk reports malformed manifests with their path.
                let Ok(Some(dep)) = index.manifest_for(&entry.name) else {
                    continue;
                };
                if let Some(output) = dep_ref.output() {
                    let declares = manifest_output_names(&dep);
                    if !declares.iter().any(|n| n == output) {
                        diagnostics.push(error("L013", format!(
                            "plan '{name}' {field}: plan '{plan_name}' declares no output named '{output}' (declares: {})",
                            declares.join(", ")
                        )));
                    }
                }
                dep.metadata.version
            } else if let Some(provided) = provides.get(plan_name) {
                Some(provided.clone())
            } else {
                diagnostics.push(LintDiagnostic {
                    code: "L012",
                    level: if strict { LintLevel::Error } else { LintLevel::Warning },
                    message: format!(
                        "plan '{name}' {field}: referenced plan '{plan_name}' is not in the plan index"
                    ),
                    help: Some("add the plan or explicitly provide it in a selected folio".into()),
                });
                continue;
            };
            if strict
                && let Some(required) = constraint
                && !declared_version
                    .as_deref()
                    .and_then(|value| version::Version::parse(value).ok())
                    .is_some_and(|version| required.satisfies(&version))
            {
                diagnostics.push(error(
                    "L013",
                    format!(
                        "plan '{name}' {field}: '{raw}' is unsatisfied (version: {})",
                        declared_version.as_deref().unwrap_or("unspecified")
                    ),
                ));
            }
        }
    }
    Ok((diagnostics, paths))
}

/// Warn about cross-plan name collisions in the index: an output shadowing
/// another plan's name, or one output name declared by several plans. Both
/// are tolerated at deploy time (the universal identifier disambiguates
/// user targets), but they are flagged so plan authors opt in deliberately.
fn namespace_collision_warnings(index: &wright_plan::discovery::PlanIndex) -> Vec<String> {
    let Ok(all_manifests) = index.load_all() else {
        return Vec::new();
    };

    let mut plan_names = std::collections::HashSet::new();
    let mut output_owners: HashMap<String, Vec<String>> = HashMap::new();
    for (plan_name, manifest) in &all_manifests {
        plan_names.insert(plan_name.clone());
        for output in manifest_output_names(manifest) {
            output_owners
                .entry(output)
                .or_default()
                .push(plan_name.clone());
        }
    }

    let mut warnings = Vec::new();
    for (output, mut owners) in output_owners {
        owners.sort();
        owners.dedup();
        if owners.len() > 1 {
            warnings.push(format!(
                "output name '{}' is declared by plans {}; deployed part names are globally \
                 unique, so these outputs can never coexist on one system",
                output,
                owners.join(", ")
            ));
        }
        if plan_names.contains(&output)
            && let Some(foreign) = owners.iter().find(|o| *o != &output)
        {
            warnings.push(format!(
                "output '{}' of plan '{}' shadows the plan named '{}'; bare references \
                 resolve to the plan — write '{}:{}' where the output is meant",
                output, foreign, output, foreign, output
            ));
        }
    }
    warnings
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

fn lint_dependency_graph(mut graph: bootstrap::PlanGraph, report: &mut LintReport, strict: bool) {
    use bootstrap::{cycle_candidates_for, find_cycles, format_cycle_path};
    let cycles = find_cycles(&graph.deps_map);
    let lines = &mut report.lines;
    lines.push("Dependency Analysis Report".to_string());
    lines.push(format!(
        "Status: {}",
        if cycles.is_empty() {
            "acyclic"
        } else {
            "cyclic"
        }
    ));

    if cycles.is_empty() {
        return;
    }

    lines.push(String::new());
    lines.push(format!("Cycles ({}):", cycles.len()));
    for (idx, cycle) in cycles.iter().enumerate() {
        lines.push(format!(
            "{}: {}",
            idx + 1,
            format_cycle_path(cycle, &graph.deps_map)
        ));
    }

    lines.push(String::new());
    lines.push(
        "MVP Candidates (deterministic pick = fewest excluded edges, then name):".to_string(),
    );
    lines.push("Cycle | Candidate | Excludes | Selected".to_string());
    lines.push("----- | --------- | -------- | --------".to_string());
    let mut errors = Vec::new();
    let candidates_by_cycle: Vec<_> = cycles
        .iter()
        .map(|cycle| cycle_candidates_for(cycle, &graph))
        .collect();
    // Show every pass actually scheduled, including picks in residual SCCs.
    let scheduled = bootstrap::inject_bootstrap_passes(&mut graph);
    for (idx, candidates) in candidates_by_cycle.into_iter().enumerate() {
        if candidates.is_empty() {
            if strict {
                errors.push(error(
                    "L017",
                    format!(
                        "no viable MVP candidate for cycle {}",
                        format_cycle_path(&cycles[idx], &graph.deps_map)
                    ),
                ));
            }
            lines.push(format!("{} | - | - | no candidates", idx + 1));
            continue;
        }
        for cand in candidates {
            let selected = if graph
                .build_set
                .contains(&format!("{}:bootstrap", cand.part))
            {
                "yes"
            } else {
                "no"
            };
            lines.push(format!(
                "{} | {} | {} | {}",
                idx + 1,
                cand.part,
                cand.excluded.join(", "),
                selected
            ));
        }
    }
    report.cycles = cycles;
    // A candidate may break only one of several cycles in the same SCC.
    // Exercise the same scheduling steps as create_execution_plan.
    if strict
        && errors.is_empty()
        && let Err(e) = scheduled
            .and_then(|()| graph::construction_plan_batches(&graph.build_set, &graph.deps_map))
    {
        errors.push(error("L017", format!("cannot schedule MVP passes: {e}")));
    }
    report.record("Bootstrap Report", None, errors);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_plan(plans_dir: &Path, name: &str, extra: &str) -> PathBuf {
        let plan_dir = plans_dir.join(name);
        std::fs::create_dir_all(&plan_dir).unwrap();
        let path = plan_dir.join("plan.toml");
        std::fs::write(
            &path,
            format!(
                "name = \"{name}\"\nversion = \"1.0.0\"\nrelease = 1\ndescription = \"d\"\nlicense = \"MIT\"\narch = \"x86_64\"\n{extra}"
            ),
        )
        .unwrap();
        path
    }

    fn lint_index(plans_dir: &Path) -> wright_plan::discovery::PlanIndex {
        wright_plan::discovery::PlanIndex::discover(&[plans_dir.to_path_buf()]).unwrap()
    }

    #[test]
    fn dep_reference_diagnostics_flags_missing_and_undeclared() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        write_plan(
            &plans_dir,
            "a",
            "[[output]]\nname = \"x\"\ndescription = \"x\"\ninclude = [\"/usr/lib/**\"]\n",
        );
        let c_path = write_plan(&plans_dir, "c", "");
        // c: build dep on a missing plan (warning), link dep on an
        // undeclared output (error), runtime deps on a declared output and
        // a constrained in-index plan (both clean).
        std::fs::write(
            &c_path,
            "name = \"c\"\nversion = \"1.0.0\"\nrelease = 1\ndescription = \"d\"\nlicense = \"MIT\"\narch = \"x86_64\"\nbuild_deps = [\"nope\"]\nlink_deps = [\"a:y\"]\nruntime_deps = [\"a:x\", \"a >= 1.0\"]\n",
        )
        .unwrap();

        let index = lint_index(&plans_dir);
        let manifest = PlanManifest::from_file(&c_path).unwrap();
        let (findings, _) =
            dep_reference_diagnostics(&manifest, &index, false, &HashMap::new(), None).unwrap();
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].level, LintLevel::Warning);
        assert!(findings[0].message.contains("nope"));
        assert_eq!(findings[1].level, LintLevel::Error);
        assert!(findings[1].message.contains("no output named 'y'"));
    }

    #[test]
    fn namespace_collision_warnings_cover_shadowing_and_coexistence() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        write_plan(
            &plans_dir,
            "a",
            "[[output]]\nname = \"x\"\ndescription = \"x\"\ninclude = [\"/usr/lib/**\"]\n",
        );
        write_plan(&plans_dir, "x", "");

        let warnings = namespace_collision_warnings(&lint_index(&plans_dir));
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("shadows the plan named 'x'")),
            "shadowing warning present: {:?}",
            warnings
        );
        assert!(
            warnings.iter().any(|w| w.contains("declared by plans")),
            "coexistence warning present: {:?}",
            warnings
        );
    }

    #[test]
    fn namespace_collision_warnings_ignore_coinciding_single_output() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        write_plan(&plans_dir, "zlib", "");

        let warnings = namespace_collision_warnings(&lint_index(&plans_dir));
        assert!(
            warnings.is_empty(),
            "no warnings for the coincide case: {:?}",
            warnings
        );
    }

    #[test]
    fn folio_diagnostics_check_name_parse_and_plan_references() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        write_plan(&root, "glibc", "");
        let folios = root.join("folios");
        std::fs::create_dir_all(&folios).unwrap();
        std::fs::write(
            folios.join("base.toml"),
            "[folio]\nname = \"base\"\nversion = \"1\"\nplans = [\"glibc\", \"ghost\"]\n",
        )
        .unwrap();
        std::fs::write(
            folios.join("renamed.toml"),
            "[folio]\nname = \"other\"\nversion = \"1\"\nplans = [\"glibc\"]\n",
        )
        .unwrap();
        std::fs::write(folios.join("broken.toml"), "[folio]\nname = \"broken\"\n").unwrap();
        std::fs::write(
            folios.join("clean.toml"),
            "[folio]\nname = \"clean\"\nversion = \"1\"\nplans = [\"glibc\"]\n",
        )
        .unwrap();

        let diagnostics = folio_diagnostics(&lint_index(&root), false).unwrap();
        let messages: Vec<_> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(diagnostics.len(), 3, "{messages:?}");
        assert!(diagnostics.iter().all(|d| d.code == "L011"));
        assert!(messages.iter().any(|m| m.contains("'@base' lists 'ghost'")));
        assert!(messages.iter().any(|m| m.contains("declares name 'other'")));
        assert!(messages.iter().any(|m| m.starts_with("folio '@broken'")));
    }
}
