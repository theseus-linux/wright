//! Explicit, pinned binary installs and upgrades. No source or part-store fallback.
mod esp;
mod index;
mod transport;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::config::GlobalConfig;
use crate::error::{Result, WrightError};
use crate::operations::install::archive::deploy_archives;
pub(crate) use esp::check_esp;
use index::{Catalog, Package};
use wright_model::pipeline::format_plan_triple;
use wright_model::version::Version;
use wright_part::store::LocalPartStore;
use wright_registry::database::{FileType, Origin, PartWithPlan, ReadOnlyDb};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    Upgrade,
}

fn invalid(message: impl Into<String>) -> WrightError {
    WrightError::ValidationError(message.into())
}

fn compare(pkg: &Package, current: &PartWithPlan, arch: &str) -> Result<Ordering> {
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
        && (current.version != pkg.version
            || current.part_hash.as_deref() != Some(pkg.sha256.as_str()))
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

async fn resolve(
    catalog: &Catalog,
    config: &GlobalConfig,
    root: &Path,
    db_path: &Path,
    action: Action,
    targets: &[String],
) -> Result<Selection> {
    let db = if db_path.try_exists()? {
        Some(ReadOnlyDb::open_read_only(db_path).await?)
    } else {
        None
    };
    let mut installed = BTreeMap::new();
    let mut split = BTreeSet::new();
    if let Some(db) = &db {
        for part in db.list_parts().await? {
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
    let mut modified = BTreeMap::new();
    let mut pending = VecDeque::new();
    let mut explicit = HashSet::new();
    if action == Action::Upgrade && targets == ["all"] {
        pending.extend(
            installed
                .keys()
                .filter(|n| catalog.packages.contains_key(*n))
                .map(|name| (name.clone(), false)),
        );
    } else {
        for name in targets {
            if action == Action::Upgrade && !installed.contains_key(name) {
                return Err(invalid(format!("{name} is not installed")));
            }
            if action == Action::Install {
                explicit.insert(name.clone());
            }
            pending.push_back((name.clone(), action == Action::Upgrade));
        }
    }

    let mut changes = BTreeMap::new();
    let mut visited = BTreeSet::new();
    while let Some((name, follow_consumers)) = pending.pop_front() {
        if !visited.insert((name.clone(), follow_consumers)) {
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
            let equal = compare(pkg, current, arch)? == Ordering::Equal;
            // A previous attempt may have committed this provider but
            // stopped before one of its installed consumers. Reconcile
            // the consumer chain on retry, without expanding every unchanged
            // implicit dependency (e.g. filesystem) into a full upgrade.
            if action == Action::Upgrade && (!equal || follow_consumers) {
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
            changes.insert(name.clone(), "upgrade");
        } else {
            changes.insert(name.clone(), "install");
        }
        if let Some(db) = &db {
            let conflicts = db.find_conflicting_parts(&name).await?;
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
async fn local_changes(root: &Path, db: &ReadOnlyDb, part: &PartWithPlan) -> Result<Vec<String>> {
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

pub async fn execute(
    action: Action,
    targets: Vec<String>,
    config: &GlobalConfig,
    db_path: &Path,
    root: &Path,
    store: &LocalPartStore,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    let source = config
        .binary
        .as_ref()
        .ok_or_else(|| invalid("configure [binary] before using --binary"))?;
    if targets.is_empty()
        || targets.iter().any(|t| {
            !wright_plan::manifest::is_valid_name(t)
                || t.ends_with(".wright.tar.zst")
                || (action == Action::Upgrade && t == "all" && targets.len() != 1)
        })
    {
        return Err(invalid(
            "expected binary package names or upgrade --binary all",
        ));
    }
    let stage = tempfile::Builder::new()
        .prefix("wright-binary-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let arch = &config.general.arch;
    let catalog = Catalog::load(source, &config.network, arch, stage.path()).await?;
    let selection = resolve(&catalog, config, root, db_path, action, &targets).await?;
    crate::cli_action!("binary", "{}  {}", source.repo, source.release);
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
        return Ok(());
    }
    if dry_run {
        crate::cli_action!("dry-run", "{} binary packages", selection.changes.len());
        return Ok(());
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
            .stage(source, &config.network, arch, stage.path())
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
    let verb = if action == Action::Install {
        "install"
    } else {
        "upgrade"
    };
    let command = format!(
        "{verb} --binary {} [{}@{}]",
        targets.join(" "),
        source.repo,
        source.release
    );
    deploy_archives(
        config,
        db_path,
        root,
        store,
        &paths,
        Some(&selection.explicit),
        command,
        false,
        false,
    )
    .await
}
