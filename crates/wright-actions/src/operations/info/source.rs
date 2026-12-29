//! Offline inspection of a deployed output's recorded source. Never resolve
//! today's plan roots or active binary channel to fill historical gaps.
use crate::error::{Result, WrightError};
use crate::identify::{Identifier, resolve};
use wright_registry::database::ReadOnlyDb;

#[derive(serde::Serialize)]
struct Record {
    part: String,
    plan: String,
    part_hash: Option<String>,
    plan_checksum: Option<String>,
    source_checksums: Option<Vec<String>>,
    kind: &'static str,
    declared: bool,
    arch: String,
    repo: Option<String>,
    revision: Option<String>,
    path: Option<String>,
    release: Option<String>,
    channel: Option<String>,
    snapshot: Option<String>,
}

async fn records(db: &ReadOnlyDb, target: &str) -> Result<Vec<Record>> {
    let resolved = resolve(db, &Identifier::parse(target)?).await?;
    let mut records = Vec::new();
    for part in resolved.parts() {
        let source = db.get_part_source(&part.name).await?;
        let plan = db
            .get_plan_by_id(part.plan_id)
            .await?
            .ok_or_else(|| WrightError::PartNotFound(part.plan_name.clone()))?;
        let kind = source.as_ref().map_or("unknown", |s| s.kind.as_str());
        let plan_checksum = match &source {
            Some(delivery) => delivery.plan_checksum.clone(),
            None => plan.plan_checksum.clone(),
        };
        let source_checksums = if plan_checksum == plan.plan_checksum {
            plan.source_checksums
        } else {
            None
        };
        let source =
            source.unwrap_or_else(|| wright_registry::database::PartSource::archive(&part.arch));
        records.push(Record {
            part: part.name.clone(),
            plan: plan.name,
            part_hash: part.part_hash.clone(),
            plan_checksum,
            source_checksums,
            kind,
            declared: false,
            arch: source.arch,
            repo: source.repo,
            revision: source.revision,
            path: source.path,
            release: source.release,
            channel: source.channel,
            snapshot: source.snapshot,
        });
    }
    Ok(records)
}

pub async fn execute_source(db: &ReadOnlyDb, target: &str, json: bool) -> Result<()> {
    print_records(records(db, target).await?, json)
}

/// A standalone archive can describe its recipe, but has no independently
/// authenticated repository binding, channel, or release.
pub fn execute_archive(path: &std::path::Path, json: bool) -> Result<()> {
    let info = wright_part::archive::read_partinfo(path)?;
    let provenance = info.provenance.as_ref();
    let record = Record {
        part: info.name,
        plan: info.plan.name,
        part_hash: Some(crate::util::checksum::sha256_file(path)?),
        plan_checksum: provenance.and_then(|p| p.plan_checksum.clone()),
        source_checksums: provenance.map(|p| p.source_checksums.clone()),
        kind: "archive",
        declared: true,
        arch: info.plan.arch,
        repo: provenance.and_then(|p| p.recipe_repo.clone()),
        path: provenance.and_then(|p| p.recipe_path.clone()),
        revision: None,
        release: None,
        channel: None,
        snapshot: None,
    };
    print_records(vec![record], json)
}

fn print_records(records: Vec<Record>, json: bool) -> Result<()> {
    if json {
        return match records.as_slice() {
            [record] => crate::operations::print_json(record),
            _ => crate::operations::print_json(&records),
        };
    }
    for (i, record) in records.iter().enumerate() {
        if i > 0 {
            crate::outln!("");
        }
        crate::outln!("{:<14}  {}", "part", record.part);
        crate::outln!("{:<14}  {}", "plan", record.plan);
        crate::outln!("{:<14}  {}", "source", record.kind);
        if record.declared {
            crate::outln!("{:<14}  {}", "declared", "archive metadata (unverified)");
        }
        crate::outln!("{:<14}  {}", "arch", record.arch);
        crate::outln!(
            "{:<14}  {}",
            "repo",
            record.repo.as_deref().unwrap_or("unknown")
        );
        for (key, value) in [
            ("revision", &record.revision),
            ("path", &record.path),
            ("channel", &record.channel),
            ("release", &record.release),
            ("snapshot", &record.snapshot),
            ("plan_checksum", &record.plan_checksum),
            ("part_hash", &record.part_hash),
        ] {
            if let Some(value) = value {
                crate::outln!("{:<14}  {}", key, value);
            }
        }
        for input in record.source_checksums.iter().flatten() {
            crate::outln!("{:<14}  {}", "input", input);
        }
    }
    Ok(())
}
