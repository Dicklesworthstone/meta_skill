//! Inspect and restore immutable skill package revisions in the managed Git archive.
//!
//! A package revision includes its canonical spec, provenance, and captured
//! companions. Generated Markdown and usage logs are not version identities.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use git2::{Commit, ErrorCode, Oid, Repository, Tree};
use serde::Serialize;
use serde_json::{Value, json};

use crate::app::AppContext;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::assets::{AssetSnapshot, MAX_ASSET_SNAPSHOT_BYTES};
use crate::core::resolution::{
    DbSkillRepository, RepositorySkillReference, ResolutionWarning, SkillRepository, resolve_full,
};
use crate::core::{SkillEvidenceIndex, SkillLayer, SkillSpec};
use crate::error::{MsError, Result};
use crate::storage::{GitArchive, GlobalLock, TxManager};

mod bump;
mod check;
pub use bump::VersionBumpArgs;
pub use check::VersionCheckArgs;
pub(super) use check::check as check_upgrade;

const ARTIFACTS: [&str; 3] = ["skill.spec.json", "evidence.json", "assets.json"];

#[derive(Args, Debug)]
pub struct VersionArgs {
    #[command(subcommand)]
    pub command: VersionCommand,
}

#[derive(Subcommand, Debug)]
pub enum VersionCommand {
    /// Publish a new semantic version with release notes
    Bump(VersionBumpArgs),
    /// Check for a local archived upgrade and show the intervening releases
    Check(VersionCheckArgs),
    /// List package changes along the archive's first-parent history
    History(VersionHistoryArgs),
    /// Compare canonical content, provenance, and companions at two revisions
    Diff(VersionDiffArgs),
    /// Preview or restore one complete package from an immutable archive revision
    Restore(VersionRestoreArgs),
}

#[derive(Args, Debug)]
pub struct VersionHistoryArgs {
    /// Exact archived skill ID (including a deleted or deprecated ID)
    pub skill: String,

    /// Maximum package revisions to show
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub limit: u32,
}

#[derive(Args, Debug)]
pub struct VersionDiffArgs {
    /// Exact archived skill ID; aliases are not followed
    pub skill: String,

    /// Skill version (e.g. v1.2.0) or archive Git revision
    pub from: String,

    /// Skill version or archive Git revision to compare against (defaults to HEAD)
    #[arg(default_value = "HEAD")]
    pub to: String,
}

#[derive(Args, Debug)]
pub struct VersionRestoreArgs {
    /// Exact archived skill ID; aliases are not followed
    pub skill: String,

    /// Skill version or archive revision containing the complete package to restore
    pub revision: String,

    /// Publish the previewed package; without this flag, only show the plan
    #[arg(long)]
    pub approve: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct HistoryReport {
    status: &'static str,
    skill_id: String,
    head: String,
    order: &'static str,
    entries: Vec<HistoryEntry>,
}

#[derive(Debug, Serialize)]
struct HistoryEntry {
    revision: String,
    version: Option<String>,
    timestamp: String,
    message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    breaking_changes: Vec<String>,
    present: bool,
    current: bool,
    changed_artifacts: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
pub(super) struct DiffReport {
    status: &'static str,
    skill_id: String,
    from_revision: String,
    to_revision: String,
    from_version: Option<String>,
    to_version: Option<String>,
    from_present: bool,
    to_present: bool,
    same: bool,
    changes: Vec<PackageChange>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Debug, Serialize)]
struct PackageChange {
    /// JSON Pointer within the package view: spec, evidence, or companions.
    path: String,
    kind: ChangeKind,
    before: Option<Value>,
    after: Option<Value>,
}

#[derive(Debug, Serialize)]
struct RestoreReport {
    status: &'static str,
    skill_id: String,
    source_revision: String,
    previous_revision: String,
    resulting_revision: Option<String>,
    previous_version: Option<String>,
    restored_version: String,
    layer: SkillLayer,
    recreated: bool,
    deprecated: bool,
    changed: bool,
    restored: bool,
    requires_approval: bool,
    companion_files: usize,
    affected_skills: Vec<String>,
    authoring_source: Option<String>,
    authoring_source_note: &'static str,
    warnings: Vec<ResolutionWarning>,
    changes: Vec<PackageChange>,
}

#[derive(Debug)]
struct RestorePackage {
    spec: SkillSpec,
    evidence: SkillEvidenceIndex,
    assets: AssetSnapshot,
}

pub fn run(ctx: &AppContext, args: &VersionArgs) -> Result<()> {
    match &args.command {
        VersionCommand::Bump(args) => bump::run(ctx, args),
        VersionCommand::Check(args) => check::run(ctx, args),
        VersionCommand::History(args) => {
            let report = history(&ctx.git, &args.skill, args.limit)?;
            if !matches!(ctx.output_format, OutputFormat::Human | OutputFormat::Plain) {
                return emit_json_for_format(&report, ctx.output_format);
            }
            println!("Archive history for {} (first parent):", report.skill_id);
            for entry in &report.entries {
                let version = entry.version.as_deref().unwrap_or("unknown version");
                let state = if entry.present { version } else { "deleted" };
                let current = if entry.current { " [current]" } else { "" };
                println!(
                    "{}  {}  {}{}",
                    entry.revision, entry.timestamp, state, current
                );
                println!("  {}", entry.message);
                for change in &entry.breaking_changes {
                    println!("  Breaking change: {change}");
                }
                println!("  Changed: {}", entry.changed_artifacts.join(", "));
            }
            Ok(())
        }
        VersionCommand::Diff(args) => {
            let report = diff(&ctx.git, &args.skill, &args.from, &args.to)?;
            if !matches!(ctx.output_format, OutputFormat::Human | OutputFormat::Plain) {
                return emit_json_for_format(&report, ctx.output_format);
            }
            println!(
                "{}: {} -> {}",
                report.skill_id, report.from_revision, report.to_revision
            );
            if report.same {
                println!("No package differences.");
            }
            for change in &report.changes {
                let path = if change.path.is_empty() {
                    "<package>"
                } else {
                    &change.path
                };
                println!("{:?} {path}", change.kind);
                if let Some(before) = &change.before {
                    println!("  - {before}");
                }
                if let Some(after) = &change.after {
                    println!("  + {after}");
                }
            }
            Ok(())
        }
        VersionCommand::Restore(args) => run_restore(ctx, args),
    }
}

fn run_restore(ctx: &AppContext, args: &VersionRestoreArgs) -> Result<()> {
    let path = package_path(&ctx.git, &args.skill)?;
    // Hold the writer lock through preflight and publication. Preview only
    // reads immutable Git objects and the current indexed metadata.
    let _lock = if args.approve {
        ctx.require_writable_search()?;
        Some(GlobalLock::acquire(&ctx.ms_root)?)
    } else {
        None
    };
    let tx = if args.approve {
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
        // Another writer could have stopped between context initialization and
        // our lock acquisition. Preflight must inspect its recovered state.
        tx.recover()?;
        Some(tx)
    } else {
        None
    };
    ctx.git.require_clean_skill_package(&args.skill)?;
    let existing = ctx.db.get_skill(&args.skill)?;
    if existing.is_none()
        && let Some(alias) = ctx.db.resolve_alias(&args.skill)?
    {
        return Err(MsError::ValidationFailed(format!(
            "'{}' is now an alias for '{}'; restoring that absent ID would shadow the alias. Choose an unambiguous exact archived ID",
            args.skill, alias.canonical_id
        )));
    }
    let layer = existing
        .as_ref()
        .map(|record| restore_layer(&record.source_layer))
        .transpose()?
        .unwrap_or(SkillLayer::Project);
    let repo = ctx.git.repo();
    let source = resolve_revision(repo, &path, &args.skill, &args.revision)?;
    let source_revision = source.id().to_string();
    let package = read_restore_package(repo, &source, &path, &args.skill)?;
    let proposed = RestoreRepository {
        restored: &package.spec,
        existing: DbSkillRepository::with_archive(&ctx.db, &ctx.git),
        // Restoring a retired package does not reactivate its exact ID. Its
        // callers must keep resolving the replacement during preflight too.
        override_exact_reference: !existing.as_ref().is_some_and(|record| record.is_deprecated)
            || ctx.db.resolve_alias(&args.skill)?.is_none(),
    };
    let resolved = resolve_full(&package.spec, &proposed)?;
    validate_restored_slices(&resolved.spec)?;
    validate_restored_include_sections(&package.spec, &proposed, true)?;
    let affected_skills: Vec<_> =
        super::index::affected_search_ids(ctx, std::slice::from_ref(&args.skill))?
            .into_iter()
            .collect();
    for id in &affected_skills {
        if id == &args.skill {
            continue;
        }
        let spec = proposed
            .get(id)?
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        let dependent = resolve_full(&spec, &proposed).map_err(|error| {
            MsError::ValidationFailed(format!(
                "restoring '{}' would break dependent '{id}': {error}",
                args.skill
            ))
        })?;
        validate_restored_slices(&dependent.spec)?;
        validate_restored_include_sections(&spec, &proposed, false)?;
    }
    let previous_revision = repo.head()?.peel_to_commit()?.id().to_string();
    let comparison = diff(&ctx.git, &args.skill, &previous_revision, &source_revision)?;
    let already_current = comparison.same
        && existing
            .as_ref()
            .map(|record| installed_package_matches(ctx, record, &package))
            .transpose()?
            .unwrap_or(false);
    let authoring_source = ctx.db.get_skill_origin(&args.skill)?.map(|(path, _)| path);
    let mut report = RestoreReport {
        status: "ok",
        skill_id: args.skill.clone(),
        source_revision,
        previous_revision,
        resulting_revision: None,
        previous_version: comparison.from_version,
        restored_version: package.spec.metadata.version.clone(),
        layer,
        recreated: existing.is_none(),
        deprecated: existing.as_ref().is_some_and(|record| record.is_deprecated),
        changed: !already_current,
        restored: false,
        requires_approval: !args.approve,
        companion_files: package.assets.files.len(),
        affected_skills,
        authoring_source,
        authoring_source_note: "This restores the managed package. A later index of its authoring source can replace it again; restoration does not pin a version.",
        warnings: resolved.warnings,
        changes: comparison.changes,
    };
    if let Some(tx) = tx {
        if !already_current {
            tx.write_skill_packages(&[(
                &package.spec,
                layer,
                Some(&package.evidence),
                Some(&package.assets),
            )])?;
        }
        super::index::refresh_published_skill(ctx, &report.affected_skills).map_err(
            |error| {
                MsError::TransactionFailed(format!(
                    "skill '{}' was restored from {}, but search refresh did not fully complete: {error}",
                    args.skill, report.source_revision
                ))
            },
        )?;
        report.resulting_revision = Some(repo.head()?.peel_to_commit()?.id().to_string());
        report.restored = true;
    }
    if !matches!(ctx.output_format, OutputFormat::Human | OutputFormat::Plain) {
        return emit_json_for_format(&report, ctx.output_format);
    }
    println!(
        "{} {} from {} (version {}, layer {})",
        if report.restored {
            "Restored"
        } else {
            "Restore plan for"
        },
        report.skill_id,
        report.source_revision,
        report.restored_version,
        report.layer
    );
    println!("Captured companion files: {}", report.companion_files);
    println!("Affected skills: {}", report.affected_skills.join(", "));
    if report.recreated {
        println!("The deleted or unindexed exact ID will be recreated in the project layer.");
    }
    if report.deprecated {
        println!("The existing deprecation status and redirects are preserved.");
    }
    for change in &report.changes {
        println!("  {:?} {}", change.kind, change.path);
        if let Some(before) = &change.before {
            println!("    - {before}");
        }
        if let Some(after) = &change.after {
            println!("    + {after}");
        }
    }
    for warning in &report.warnings {
        println!("Warning: {warning:?}");
    }
    println!("{}", report.authoring_source_note);
    if !args.approve {
        println!(
            "No package was changed. Apply with `ms version restore {} {} --approve`.",
            report.skill_id, report.source_revision
        );
    }
    Ok(())
}

fn validate_restored_slices(spec: &SkillSpec) -> Result<()> {
    let slices = crate::core::slicing::SkillSlicer::slice(spec);
    let ids: HashSet<_> = slices
        .slices
        .iter()
        .map(|slice| slice.id.as_str())
        .collect();
    for slice in &slices.slices {
        for required in &slice.requires {
            if !ids.contains(required.as_str()) {
                return Err(MsError::ValidationFailed(format!(
                    "restore would leave skill '{}' block '{}' without required slice '{required}'",
                    spec.metadata.id, slice.id
                )));
            }
        }
    }
    Ok(())
}

/// Historical roots must still find every explicitly selected section. Existing
/// dependents must retain sections they currently select; an already-invalid
/// dependent filter does not establish a compatibility promise.
fn validate_restored_include_sections(
    spec: &SkillSpec,
    proposed: &RestoreRepository<'_>,
    require_all_selected: bool,
) -> Result<()> {
    for include in &spec.includes {
        let Some(sections) = &include.sections else {
            continue;
        };
        if sections.is_empty() {
            continue;
        }
        let Some(next) = proposed.get(&include.skill)? else {
            if require_all_selected {
                return Err(MsError::ValidationFailed(format!(
                    "historical skill '{}' selects sections from missing skill '{}'",
                    spec.metadata.id, include.skill
                )));
            }
            continue;
        };
        let next = resolve_full(&next, proposed)?;
        let missing: Vec<_> = sections
            .iter()
            .filter(|name| {
                !next
                    .spec
                    .sections
                    .iter()
                    .any(|section| &section.id == *name || &section.title == *name)
            })
            .collect();
        if missing.is_empty() {
            continue;
        }
        if require_all_selected {
            return Err(MsError::ValidationFailed(format!(
                "historical skill '{}' selects missing section '{}' from '{}'",
                spec.metadata.id, missing[0], include.skill
            )));
        }
        let previous = proposed
            .existing
            .get(&include.skill)
            .ok()
            .flatten()
            .and_then(|previous| resolve_full(&previous, &proposed.existing).ok());
        if let Some(previous) = previous {
            for name in missing {
                if previous
                    .spec
                    .sections
                    .iter()
                    .any(|section| &section.id == name || &section.title == name)
                {
                    return Err(MsError::ValidationFailed(format!(
                        "restore would remove section '{name}' selected by skill '{}' from '{}'",
                        spec.metadata.id, include.skill
                    )));
                }
            }
        }
    }
    Ok(())
}

fn installed_package_matches(
    ctx: &AppContext,
    record: &crate::storage::sqlite::SkillRecord,
    package: &RestorePackage,
) -> Result<bool> {
    let metadata = &package.spec.metadata;
    if record.source_path == "pending"
        || record.name != metadata.name
        || record.description != metadata.description
        || record.version.as_deref() != Some(metadata.version.as_str())
        || record.author != metadata.author
        || !crate::storage::tx::committed_hash_matches(&package.spec, &record.content_hash)?
        || record.body != crate::core::spec_lens::compile_markdown(&package.spec)
        || serde_json::from_str::<Value>(&record.metadata_json).ok()
            != Some(serde_json::to_value(metadata)?)
        || serde_json::from_str::<Value>(&record.assets_json).ok()
            != Some(serde_json::to_value(package.assets.metadata())?)
    {
        return Ok(false);
    }
    // get_evidence reconstructs coverage from the references and does not
    // round-trip the canonical total_rules value. Compare the actual stored
    // references; the immutable evidence snapshot was compared above.
    Ok(
        serde_json::to_value(ctx.db.get_evidence(&record.id)?.rules)?
            == serde_json::to_value(&package.evidence.rules)?,
    )
}

fn restore_layer(layer: &str) -> Result<SkillLayer> {
    match layer.to_ascii_lowercase().as_str() {
        "base" | "system" => Ok(SkillLayer::Base),
        "org" | "global" => Ok(SkillLayer::Org),
        "user" | "local" | "session" => Ok(SkillLayer::User),
        "project" => Ok(SkillLayer::Project),
        _ => Err(MsError::ValidationFailed(format!(
            "cannot preserve unknown skill layer '{layer}'"
        ))),
    }
}

/// Evaluate the proposed package against current dependencies, including an
/// alias that resolves back to this skill. Otherwise a historical cycle could
/// be hidden by the currently installed version of the same canonical ID.
struct RestoreRepository<'a> {
    restored: &'a SkillSpec,
    existing: DbSkillRepository<'a>,
    override_exact_reference: bool,
}

impl SkillRepository for RestoreRepository<'_> {
    fn get(&self, id: &str) -> Result<Option<SkillSpec>> {
        Ok(self.resolve_reference(id)?.map(|reference| reference.spec))
    }

    fn resolve_reference(&self, id: &str) -> Result<Option<RepositorySkillReference>> {
        if self.override_exact_reference && id == self.restored.metadata.id {
            return Ok(Some(RepositorySkillReference {
                canonical_id: id.into(),
                spec: self.restored.clone(),
                chain: vec![id.into()],
                warnings: Vec::new(),
            }));
        }
        let mut reference = self.existing.resolve_reference(id)?;
        if let Some(reference) = &mut reference
            && reference.canonical_id == self.restored.metadata.id
        {
            reference.spec = self.restored.clone();
        }
        Ok(reference)
    }
}

fn read_restore_package(
    repo: &Repository,
    commit: &Commit<'_>,
    path: &Path,
    skill_id: &str,
) -> Result<RestorePackage> {
    let tree = commit.tree()?;
    let spec_json = read_spec(repo, &tree, path, skill_id)?.ok_or_else(|| {
        MsError::SkillNotFound(format!(
            "exact skill ID '{skill_id}' is absent at archive revision {}",
            commit.id()
        ))
    })?;
    let evidence_json = read_json(repo, &tree, &path.join("evidence.json"))?.ok_or_else(|| {
        MsError::ValidationFailed(
            "historical package has no provenance snapshot; complete restoration requires evidence.json".into(),
        )
    })?;
    let assets_json = read_json(repo, &tree, &path.join("assets.json"))?.ok_or_else(|| {
        MsError::ValidationFailed(
            "historical package has unknown companion contents; complete restoration requires a captured assets.json snapshot".into(),
        )
    })?;
    let spec: SkillSpec = serde_json::from_value(spec_json.clone())?;
    let markdown = crate::core::spec_lens::compile_markdown(&spec);
    let (spec, evidence) = crate::core::validation::parse_skill_package(
        &path.join("SKILL.md"),
        &markdown,
        Some(&serde_json::to_string(&spec_json)?),
        Some(&serde_json::to_string(&evidence_json)?),
    )?;
    let evidence = evidence.ok_or_else(|| {
        MsError::ValidationFailed("historical package has no decoded provenance".into())
    })?;
    let assets: AssetSnapshot = serde_json::from_value(assets_json)?;
    assets.validate()?;
    Ok(RestorePackage {
        spec,
        evidence,
        assets,
    })
}

fn package_path(archive: &GitArchive, skill_id: &str) -> Result<PathBuf> {
    let path = archive.skill_path(skill_id).ok_or_else(|| {
        MsError::ValidationFailed("version commands require a valid exact skill ID".into())
    })?;
    path.strip_prefix(archive.root())
        .map(Path::to_path_buf)
        .map_err(|err| MsError::ValidationFailed(format!("invalid archive path: {err}")))
}

fn artifact_key(tree: &Tree<'_>, path: &Path) -> Result<Option<(Oid, i32)>> {
    match tree.get_path(path) {
        Ok(entry) => {
            if !matches!(entry.filemode(), 0o100_644 | 0o100_755) {
                return Err(MsError::ValidationFailed(format!(
                    "archived artifact {} is not a regular file",
                    path.display()
                )));
            }
            Ok(Some((entry.id(), entry.filemode())))
        }
        Err(err) if err.code() == ErrorCode::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn read_json(repo: &Repository, tree: &Tree<'_>, path: &Path) -> Result<Option<Value>> {
    let Some((oid, _)) = artifact_key(tree, path)? else {
        return Ok(None);
    };
    let blob = repo.find_blob(oid)?;
    // Historical objects are untrusted too; bound them before JSON allocation.
    if blob.size() > MAX_ASSET_SNAPSHOT_BYTES {
        return Err(MsError::ValidationFailed(format!(
            "archived artifact {} exceeds the size limit",
            path.display()
        )));
    }
    serde_json::from_slice(blob.content())
        .map(Some)
        .map_err(|err| {
            MsError::ValidationFailed(format!(
                "invalid archived artifact {}: {err}",
                path.display()
            ))
        })
}

fn read_spec(
    repo: &Repository,
    tree: &Tree<'_>,
    path: &Path,
    skill_id: &str,
) -> Result<Option<Value>> {
    let spec = read_json(repo, tree, &path.join(ARTIFACTS[0]))?;
    if let Some(spec) = &spec {
        if spec.pointer("/metadata/id").and_then(Value::as_str) != Some(skill_id) {
            return Err(MsError::ValidationFailed(format!(
                "archived spec identity does not match '{skill_id}'"
            )));
        }
    } else if ARTIFACTS[1..]
        .iter()
        .map(|name| artifact_key(tree, &path.join(name)))
        .collect::<Result<Vec<_>>>()?
        .iter()
        .any(Option::is_some)
    {
        return Err(MsError::ValidationFailed(format!(
            "archived package '{skill_id}' has artifacts but no canonical spec"
        )));
    }
    Ok(spec)
}

fn version(spec: Option<&Value>) -> Option<String> {
    spec.and_then(|value| value.pointer("/metadata/version"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn changed_artifacts(
    path: &Path,
    tree: &Tree<'_>,
    parent_tree: Option<&Tree<'_>>,
) -> Result<Vec<&'static str>> {
    let mut changed_artifacts = Vec::new();
    for name in ARTIFACTS {
        let artifact_path = path.join(name);
        let current = artifact_key(tree, &artifact_path)?;
        let previous = parent_tree
            .map(|tree| artifact_key(tree, &artifact_path))
            .transpose()?
            .flatten();
        if current != previous {
            changed_artifacts.push(name);
        }
    }
    Ok(changed_artifacts)
}

fn release_notes(commit: &Commit<'_>) -> (String, Vec<String>) {
    let message = commit
        .summary()
        .ok()
        .flatten()
        .unwrap_or_default()
        .to_string();
    let breaking = String::from_utf8_lossy(commit.message_bytes())
        .lines()
        .skip(1)
        .filter_map(|line| line.strip_prefix("Breaking change: "))
        .map(str::to_owned)
        .collect();
    (message, breaking)
}

pub(super) fn history(archive: &GitArchive, skill_id: &str, limit: u32) -> Result<HistoryReport> {
    let path = package_path(archive, skill_id)?;
    if !(1..=1000).contains(&limit) {
        return Err(MsError::ValidationFailed(
            "history limit must be between 1 and 1000".into(),
        ));
    }
    let repo = archive.repo();
    let mut commit = repo.head()?.peel_to_commit()?;
    let head = commit.id().to_string();
    let mut entries = Vec::new();
    loop {
        let tree = commit.tree()?;
        let parent = if commit.parent_count() == 0 {
            None
        } else {
            Some(commit.parent(0)?)
        };
        let parent_tree = parent.as_ref().map(Commit::tree).transpose()?;
        let changed_artifacts = changed_artifacts(&path, &tree, parent_tree.as_ref())?;
        if !changed_artifacts.is_empty() {
            let spec = read_spec(repo, &tree, &path, skill_id)?;
            let timestamp =
                chrono::DateTime::<chrono::Utc>::from_timestamp(commit.time().seconds(), 0)
                    .ok_or_else(|| MsError::ValidationFailed("invalid archive commit time".into()))?
                    .to_rfc3339();
            let (message, breaking_changes) = release_notes(&commit);
            entries.push(HistoryEntry {
                revision: commit.id().to_string(),
                version: version(spec.as_ref()),
                timestamp,
                message,
                breaking_changes,
                present: spec.is_some(),
                current: entries.is_empty(),
                changed_artifacts,
            });
        }
        if entries.len() >= limit as usize {
            break;
        }
        let Some(previous) = parent else {
            break;
        };
        commit = previous;
    }
    if entries.is_empty() {
        return Err(MsError::SkillNotFound(format!(
            "no archived history for exact skill ID '{skill_id}'"
        )));
    }
    Ok(HistoryReport {
        status: "ok",
        skill_id: skill_id.into(),
        head,
        order: "first_parent_newest_first",
        entries,
    })
}

/// Keep the historical JSON intact, including older schema versions and unknown
/// fields. Captured companion bytes are verified, then represented by metadata.
/// A null companion snapshot means unknown legacy contents, not an empty package.
fn package_view(
    repo: &Repository,
    commit: &Commit<'_>,
    path: &Path,
    skill_id: &str,
) -> Result<Value> {
    let tree = commit.tree()?;
    let Some(spec) = read_spec(repo, &tree, path, skill_id)? else {
        return Ok(Value::Null);
    };
    let evidence = read_json(repo, &tree, &path.join(ARTIFACTS[1]))?;
    let companions = match read_json(repo, &tree, &path.join(ARTIFACTS[2]))? {
        None => Value::Null,
        Some(value) => {
            let snapshot: AssetSnapshot = serde_json::from_value(value)?;
            snapshot.validate()?;
            let mut files = serde_json::Map::new();
            for mut file in snapshot.files {
                file.content = None;
                files.insert(
                    file.path.to_string_lossy().into_owned(),
                    serde_json::to_value(file)?,
                );
            }
            Value::Object(files)
        }
    };
    Ok(json!({ "spec": spec, "evidence": evidence, "companions": companions }))
}

fn resolve_revision<'repo>(
    repo: &'repo Repository,
    path: &Path,
    skill_id: &str,
    revision: &str,
) -> Result<Commit<'repo>> {
    // Version-like names refer to this skill. Fully qualified Git refs remain
    // available, including refs/tags/v1.0.0 when multiple skills share a tag.
    let label = revision.strip_prefix('v').unwrap_or(revision);
    if semver::Version::parse(label).is_ok() {
        let mut commit = repo.head()?.peel_to_commit()?;
        loop {
            let tree = commit.tree()?;
            let parent = if commit.parent_count() == 0 {
                None
            } else {
                Some(commit.parent(0)?)
            };
            let parent_tree = parent.as_ref().map(Commit::tree).transpose()?;
            if !changed_artifacts(path, &tree, parent_tree.as_ref())?.is_empty() {
                let spec = read_spec(repo, &tree, path, skill_id)?;
                if let Some(stored) = version(spec.as_ref())
                    && stored.strip_prefix('v').unwrap_or(&stored) == label
                {
                    return Ok(commit);
                }
            }
            let Some(previous) = parent else { break };
            commit = previous;
        }
        return Err(MsError::SkillNotFound(format!(
            "no archived version '{revision}' for exact skill ID '{skill_id}'"
        )));
    }

    repo.revparse_single(revision)
        .and_then(|object| object.peel_to_commit())
        .map_err(|err| {
            MsError::ValidationFailed(format!(
                "cannot resolve archive revision '{revision}': {err}; use a revision from ms version history"
            ))
        })
}

pub(super) fn diff(
    archive: &GitArchive,
    skill_id: &str,
    from: &str,
    to: &str,
) -> Result<DiffReport> {
    let path = package_path(archive, skill_id)?;
    let repo = archive.repo();
    let from_commit = resolve_revision(repo, &path, skill_id, from)?;
    let to_commit = resolve_revision(repo, &path, skill_id, to)?;
    let before = package_view(repo, &from_commit, &path, skill_id)?;
    let after = package_view(repo, &to_commit, &path, skill_id)?;
    if before.is_null() && after.is_null() {
        return Err(MsError::SkillNotFound(format!(
            "exact skill ID '{skill_id}' is absent at both archive revisions"
        )));
    }
    let mut changes = Vec::new();
    compare_values(
        "",
        (!before.is_null()).then_some(&before),
        (!after.is_null()).then_some(&after),
        &mut changes,
    );
    Ok(DiffReport {
        status: "ok",
        skill_id: skill_id.into(),
        from_revision: from_commit.id().to_string(),
        to_revision: to_commit.id().to_string(),
        from_version: version(before.get("spec")),
        to_version: version(after.get("spec")),
        from_present: !before.is_null(),
        to_present: !after.is_null(),
        same: changes.is_empty(),
        changes,
    })
}

fn pointer_child(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn compare_values(
    path: &str,
    before: Option<&Value>,
    after: Option<&Value>,
    changes: &mut Vec<PackageChange>,
) {
    if before == after {
        return;
    }
    match (before, after) {
        (Some(Value::Object(left)), Some(Value::Object(right))) => {
            let keys: BTreeSet<_> = left.keys().chain(right.keys()).collect();
            for key in keys {
                compare_values(
                    &pointer_child(path, key),
                    left.get(key),
                    right.get(key),
                    changes,
                );
            }
        }
        (Some(Value::Array(left)), Some(Value::Array(right))) => {
            for index in 0..left.len().max(right.len()) {
                compare_values(
                    &format!("{path}/{index}"),
                    left.get(index),
                    right.get(index),
                    changes,
                );
            }
        }
        _ => changes.push(PackageChange {
            path: path.to_string(),
            kind: match (before, after) {
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Removed,
                _ => ChangeKind::Modified,
            },
            before: report_value(path, before),
            after: report_value(path, after),
        }),
    }
}

/// Compare the original archive bytes, but apply the same excerpt redaction as
/// evidence inspection when rendering changes. A change can be a single JSON
/// leaf, a reference, a rule, or an entire newly added or removed package.
fn report_value(path: &str, value: Option<&Value>) -> Option<Value> {
    let mut value = value?.clone();
    if path.is_empty() {
        if let Some(evidence) = value.get_mut("evidence") {
            redact_archived_excerpts("evidence", evidence);
        }
    } else if path == "/evidence" || path.starts_with("/evidence/") {
        redact_archived_excerpts(path.rsplit('/').next().unwrap_or_default(), &mut value);
    }
    Some(value)
}

fn redact_archived_excerpts(key: &str, value: &mut Value) {
    match value {
        Value::String(text) if key == "excerpt" => *text = crate::security::redact_secrets(text),
        Value::Object(fields) => {
            for (field, child) in fields {
                redact_archived_excerpts(field, child);
            }
        }
        Value::Array(items) => {
            for child in items {
                redact_archived_excerpts("", child);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::{AssetEncoding, CompanionFile, CompanionKind};
    use crate::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
    use sha2::{Digest, Sha256};

    fn spec() -> SkillSpec {
        let mut spec = SkillSpec::new("versioned", "Versioned skill");
        spec.metadata.version = "1.0.0".into();
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![SkillBlock {
                id: "stable-rule".into(),
                block_type: BlockType::Rule,
                content: "Keep the original instruction.".into(),
            }],
        });
        spec
    }

    #[test]
    fn diffs_preserve_changes_without_exposing_archived_evidence_secrets() {
        let first = format!("ghp_{}", "A".repeat(36));
        let second = format!("ghp_{}", "B".repeat(36));
        let package = |secret: &str| {
            json!({
                "spec": {"metadata": {"id": "example"}},
                "evidence": {"rules": {"rule/1": [{"excerpt": format!("Run with {secret}"), "session_id": "test"}]}}
            })
        };
        let old = package(&first);
        let new = package(&second);
        let mut changes = Vec::new();
        compare_values("", Some(&old), Some(&new), &mut changes);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "/evidence/rules/rule~11/0/excerpt");
        assert_eq!(changes[0].kind, ChangeKind::Modified);
        let redacted = crate::security::redact_secrets(&format!("Run with {first}"));
        assert!(!redacted.contains(&first));
        assert_eq!(changes[0].before, Some(json!(redacted)));
        for (left, right) in [(None, Some(&old)), (Some(&old), None)] {
            let mut changes = Vec::new();
            compare_values("", left, right, &mut changes);
            let rendered = serde_json::to_string(&changes).unwrap();
            assert!(rendered.contains("session_id"));
            assert!(!rendered.contains(&first));
        }
        let reference = &old["evidence"]["rules"]["rule/1"][0];
        let added = report_value("/evidence/rules/rule~11/0", Some(reference)).unwrap();
        assert_eq!(added["session_id"], "test");
        assert_eq!(added["excerpt"], redacted);
        assert_eq!(reference["excerpt"], format!("Run with {first}"));
    }

    fn snapshot(content: &str, executable: bool) -> AssetSnapshot {
        AssetSnapshot {
            format_version: AssetSnapshot::FORMAT_VERSION,
            files: vec![CompanionFile {
                path: "scripts/run.sh".into(),
                kind: CompanionKind::Script,
                encoding: AssetEncoding::Utf8,
                size_bytes: content.len() as u64,
                sha256: hex::encode(Sha256::digest(content.as_bytes())),
                executable,
                content: Some(content.into()),
            }],
        }
    }

    fn commit_fixture_artifact(archive: &GitArchive, name: &str) -> String {
        let repo = archive.repo();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_path(&Path::new("skills/by-id/versioned").join(name))
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("version-test", "version@example.test").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Publish malformed fixture",
            &tree,
            &[&parent],
        )
        .unwrap()
        .to_string()
    }

    #[test]
    fn restore_package_requires_complete_validated_historical_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let legacy = archive.write_skill(&skill).unwrap();
        let path = package_path(&archive, "versioned").unwrap();
        let commit = resolve_revision(archive.repo(), &path, "versioned", &legacy.oid).unwrap();
        let error = read_restore_package(archive.repo(), &commit, &path, "versioned")
            .err()
            .unwrap();
        assert!(error.to_string().contains("unknown companion contents"));

        let assets = snapshot("echo exact-original-bytes\n", true);
        let complete = archive
            .write_skill_packages(&[(&skill, None, Some(&assets))])
            .unwrap();
        let commit = resolve_revision(archive.repo(), &path, "versioned", &complete.oid).unwrap();
        let restored = read_restore_package(archive.repo(), &commit, &path, "versioned").unwrap();
        assert_eq!(
            serde_json::to_value(&restored.spec).unwrap(),
            serde_json::to_value(&skill).unwrap()
        );
        assert_eq!(restored.assets, assets);

        for malformed in ["spec", "evidence", "assets"] {
            let dir = tempfile::tempdir().unwrap();
            let archive = GitArchive::open(dir.path()).unwrap();
            archive
                .write_skill_packages(&[(&skill, None, Some(&assets))])
                .unwrap();
            let (name, bytes) = match malformed {
                "spec" => {
                    let mut unsupported = skill.clone();
                    unsupported.format_version = "future-schema".into();
                    ("skill.spec.json", serde_json::to_vec(&unsupported).unwrap())
                }
                "evidence" => {
                    let mut invalid = SkillEvidenceIndex::default();
                    invalid.rules.insert("missing-block".into(), Vec::new());
                    ("evidence.json", serde_json::to_vec(&invalid).unwrap())
                }
                _ => {
                    let mut invalid = assets.clone();
                    invalid.files[0].sha256 = "0".repeat(64);
                    ("assets.json", serde_json::to_vec(&invalid).unwrap())
                }
            };
            std::fs::write(archive.skill_path("versioned").unwrap().join(name), bytes).unwrap();
            let malformed_revision = commit_fixture_artifact(&archive, name);
            let commit =
                resolve_revision(archive.repo(), &path, "versioned", &malformed_revision).unwrap();
            assert!(
                read_restore_package(archive.repo(), &commit, &path, "versioned").is_err(),
                "{malformed}"
            );
            // The new parser is a read-only preflight, even for corrupt history.
            assert_eq!(archive.repo().head().unwrap().target(), Some(commit.id()));
        }
    }

    #[test]
    fn history_filters_unrelated_and_identical_publications() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let mut skill = spec();
        let first = archive.write_skill(&skill).unwrap();
        archive
            .write_skill(&SkillSpec::new("other", "Other"))
            .unwrap();
        skill.metadata.version = "2.0.0".into();
        skill.sections[0].blocks[0].content = "Use the new instruction.".into();
        let second = archive.write_skill(&skill).unwrap();
        let unchanged = archive.write_skill(&skill).unwrap();

        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.head, unchanged.oid);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].revision, second.oid);
        assert_eq!(report.entries[0].version.as_deref(), Some("2.0.0"));
        assert!(report.entries[0].current);
        assert_eq!(report.entries[1].revision, first.oid);
        assert!(!report.entries[1].current);
        assert_eq!(history(&archive, "versioned", 1).unwrap().entries.len(), 1);
        assert_eq!(
            archive.repo().head().unwrap().target().unwrap().to_string(),
            unchanged.oid
        );
    }

    #[test]
    fn version_selectors_follow_the_latest_package_change_for_the_exact_id() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let mut skill = spec();
        let original = archive.write_skill(&skill).unwrap();
        let assets = snapshot("echo changed companion", false);
        let refreshed = archive
            .write_skill_packages(&[(&skill, None, Some(&assets))])
            .unwrap();
        let mut other = SkillSpec::new("other", "Other");
        other.metadata.version = "1.0.0".into();
        archive.write_skill(&other).unwrap();
        skill.metadata.version = "2.0.0-rc.1+build.7".into();
        let second = archive.write_skill(&skill).unwrap();
        archive
            .repo()
            .tag_lightweight(
                "v1.0.0",
                &archive
                    .repo()
                    .find_object(Oid::from_str(&second.oid).unwrap(), None)
                    .unwrap(),
                false,
            )
            .unwrap();

        let report = diff(&archive, "versioned", "v1.0.0", "2.0.0-rc.1+build.7").unwrap();
        assert_eq!(report.from_revision, refreshed.oid);
        assert_ne!(report.from_revision, original.oid);
        assert_eq!(report.to_revision, second.oid);
        assert!(
            diff(&archive, "versioned", "refs/tags/v1.0.0", &second.oid)
                .unwrap()
                .same
        );
        assert!(diff(&archive, "other", "2.0.0-rc.1+build.7", "HEAD").is_err());
    }

    #[test]
    fn diff_preserves_canonical_identity_and_companion_changes() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let mut skill = spec();
        let old_assets = snapshot("echo original-secret-payload\n", true);
        let first = archive
            .write_skill_packages(&[(&skill, None, Some(&old_assets))])
            .unwrap();
        skill.metadata.version = "1.1.0".into();
        skill.sections[0].blocks[0].id = "replacement-rule".into();
        skill.sections[0].blocks[0].block_type = BlockType::Command;
        let new_assets = snapshot("echo updated-secret-payload\n", false);
        let second = archive
            .write_skill_packages(&[(&skill, None, Some(&new_assets))])
            .unwrap();

        let report = diff(&archive, "versioned", &first.oid, &second.oid).unwrap();
        assert!(!report.same);
        assert_eq!(report.from_version.as_deref(), Some("1.0.0"));
        assert_eq!(report.to_version.as_deref(), Some("1.1.0"));
        for path in [
            "/spec/metadata/version",
            "/spec/sections/0/blocks/0/id",
            "/spec/sections/0/blocks/0/block_type",
            "/companions/scripts~1run.sh/sha256",
            "/companions/scripts~1run.sh/executable",
        ] {
            assert!(
                report.changes.iter().any(|change| change.path == path),
                "{path}"
            );
        }
        let output = serde_json::to_string(&report).unwrap();
        assert!(!output.contains("secret-payload"));
        assert!(
            diff(&archive, "versioned", &second.oid, "HEAD")
                .unwrap()
                .same
        );
    }

    #[test]
    fn companion_only_change_is_a_revision_and_empty_diff_retires_file() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let assets = snapshot("echo companion\n", true);
        let first = archive
            .write_skill_packages(&[(&skill, None, Some(&assets))])
            .unwrap();
        let empty = AssetSnapshot::default();
        let second = archive
            .write_skill_packages(&[(&skill, None, Some(&empty))])
            .unwrap();
        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].changed_artifacts, ["assets.json"]);
        let differences = diff(&archive, "versioned", &first.oid, &second.oid).unwrap();
        assert_eq!(differences.changes.len(), 1);
        assert_eq!(differences.changes[0].path, "/companions/scripts~1run.sh");
        assert_eq!(differences.changes[0].kind, ChangeKind::Removed);
    }

    #[test]
    fn provenance_only_change_is_visible_without_a_spec_change() {
        use crate::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillEvidenceIndex};

        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let first = archive.write_skill(&skill).unwrap();
        let evidence = SkillEvidenceIndex {
            rules: std::collections::BTreeMap::from([(
                "stable-rule".into(),
                vec![EvidenceRef {
                    session_id: "source-session".into(),
                    message_range: (12, 15),
                    snippet_hash: "snippet-hash".into(),
                    source_hash: None,
                    excerpt: None,
                    level: EvidenceLevel::Pointer,
                    confidence: 0.9,
                }],
            )]),
            coverage: EvidenceCoverage {
                total_rules: 1,
                rules_with_evidence: 1,
                avg_confidence: 0.9,
            },
        };
        archive
            .write_skills_batch_with_evidence(&[(&skill, Some(&evidence))])
            .unwrap();
        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.entries[0].changed_artifacts, ["evidence.json"]);
        let differences = diff(&archive, "versioned", &first.oid, "HEAD").unwrap();
        assert!(
            differences
                .changes
                .iter()
                .all(|change| change.path.starts_with("/evidence/"))
        );
        let added = differences
            .changes
            .iter()
            .find(|change| change.path == "/evidence/rules/stable-rule")
            .unwrap();
        assert_eq!(added.kind, ChangeKind::Added);
        assert_eq!(
            added.after.as_ref().unwrap()[0]["session_id"],
            "source-session"
        );
    }

    #[test]
    fn deleted_skill_history_and_diff_remain_available() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let first = archive.write_skill(&spec()).unwrap();
        let deletion = archive.delete_skill("versioned").unwrap();
        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].revision, deletion.oid);
        assert!(!report.entries[0].present);
        let differences = diff(&archive, "versioned", &first.oid, "HEAD").unwrap();
        assert!(differences.from_present);
        assert!(!differences.to_present);
        assert!(!differences.same);
        assert_eq!(differences.changes[0].kind, ChangeKind::Removed);
    }

    #[test]
    fn historical_read_ignores_dirty_archive_and_rejects_bad_references() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let first = archive.write_skill(&spec()).unwrap();
        let path = archive
            .skill_path("versioned")
            .unwrap()
            .join("skill.spec.json");
        std::fs::write(path, "not the committed package").unwrap();
        assert!(
            diff(&archive, "versioned", &first.oid, "HEAD")
                .unwrap()
                .same
        );
        assert_eq!(history(&archive, "versioned", 20).unwrap().entries.len(), 1);
        assert!(diff(&archive, "versioned", "does-not-exist", "HEAD").is_err());
        assert!(diff(&archive, "versioned", "HEAD^{tree}", "HEAD").is_err());
        assert!(diff(&archive, "absent", "HEAD", "HEAD").is_err());
        assert!(history(&archive, "../versioned", 20).is_err());
        assert!(history(&archive, "versioned", 0).is_err());
    }

    #[test]
    fn legacy_unknown_companions_are_distinct_from_captured_empty_package() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let first = archive.write_skill(&skill).unwrap();
        let empty = AssetSnapshot::default();
        archive
            .write_skill_packages(&[(&skill, None, Some(&empty))])
            .unwrap();
        let report = diff(&archive, "versioned", &first.oid, "HEAD").unwrap();
        let change = report
            .changes
            .iter()
            .find(|change| change.path == "/companions")
            .unwrap();
        assert_eq!(change.before, Some(Value::Null));
        assert_eq!(change.after, Some(json!({})));
    }

    #[test]
    fn corrupt_historical_specs_and_companion_hashes_are_rejected() {
        for bytes in [
            "not valid json",
            r#"{"metadata":{"id":"another-skill","version":"1.0.0"}}"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let archive = GitArchive::open(dir.path()).unwrap();
            let first = archive.write_skill(&spec()).unwrap();
            let source = archive
                .skill_path("versioned")
                .unwrap()
                .join("skill.spec.json");
            std::fs::write(source, bytes).unwrap();
            commit_fixture_artifact(&archive, "skill.spec.json");
            assert!(history(&archive, "versioned", 20).is_err());
            assert!(diff(&archive, "versioned", &first.oid, "HEAD").is_err());
        }

        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let mut assets = snapshot("echo verified\n", true);
        let first = archive
            .write_skill_packages(&[(&skill, None, Some(&assets))])
            .unwrap();
        assets.files[0].sha256 = "0".repeat(64);
        std::fs::write(
            archive.skill_path("versioned").unwrap().join("assets.json"),
            serde_json::to_vec(&assets).unwrap(),
        )
        .unwrap();
        commit_fixture_artifact(&archive, "assets.json");
        let error = diff(&archive, "versioned", &first.oid, "HEAD").unwrap_err();
        assert!(error.to_string().contains("SHA-256"));
    }

    #[cfg(unix)]
    #[test]
    fn a_committed_symlink_cannot_supply_a_canonical_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let first = archive.write_skill(&spec()).unwrap();
        let package = archive.skill_path("versioned").unwrap();
        std::fs::rename(
            package.join("skill.spec.json"),
            package.join("original.spec.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink("original.spec.json", package.join("skill.spec.json")).unwrap();
        commit_fixture_artifact(&archive, "skill.spec.json");
        assert!(history(&archive, "versioned", 20).is_err());
        let error = diff(&archive, "versioned", &first.oid, "HEAD").unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
    }
}
