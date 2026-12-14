//! Reviewed merge proposals and recoverable publication of a new canonical skill.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::AppContext;
use crate::core::dependencies::{DependencyLoadMode, DependencyResolver, DisclosureLevel};
use crate::core::recovery::atomic_write;
use crate::core::resolution::{
    DbSkillRepository, RepositorySkillReference, SkillRepository, resolve_full,
};
use crate::core::spec_lens::{compile_markdown, import_markdown_edits};
use crate::core::{SkillLayer, SkillMetadata, SkillSpec};
use crate::error::{MsError, Result};
use crate::storage::{GlobalLock, TxManager};

use super::super::dedup::{
    MergePackage, load_package_for_merge, merge_layer, merge_packages, validate_merge_package,
};
use super::{ApplyOutcome, merge_draft_path};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MergeSource {
    package: MergePackage,
    layer: SkillLayer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MergePlan {
    format_version: u32,
    sources: Vec<MergeSource>,
    package: MergePackage,
    reason: String,
}

impl MergePlan {
    fn target(&self) -> &str {
        &self.package.spec.metadata.id
    }

    fn source_ids(&self) -> Vec<String> {
        self.sources
            .iter()
            .map(|source| source.package.spec.metadata.id.clone())
            .collect()
    }
}

/// The exact reviewed package is frozen before the first registry write. A
/// retry may finish its remaining retirements, but cannot adopt later edits.
#[derive(Debug, Serialize, Deserialize)]
struct MergeIntent {
    format_version: u32,
    plan: MergePlan,
    reviewed: MergePackage,
    draft_hash: String,
    reason: String,
    archive_base: Option<String>,
    completed: bool,
}

fn invalid(message: impl Into<String>) -> MsError {
    MsError::ValidationFailed(message.into())
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn archive_head(ctx: &AppContext) -> Result<Option<String>> {
    match ctx.git.repo().head() {
        Ok(head) => Ok(Some(head.peel_to_commit()?.id().to_string())),
        Err(error)
            if matches!(
                error.code(),
                git2::ErrorCode::UnbornBranch | git2::ErrorCode::NotFound
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// A committed target can be removed before the first donor is retired.
/// Its publication still appears in archive history, even when the per-package
/// transaction has completed and the outer intent has no later checkpoint.
fn target_was_published(ctx: &AppContext, intent: &MergeIntent) -> Result<bool> {
    let Some(head) = archive_head(ctx)? else {
        if intent.archive_base.is_some() {
            return Err(invalid(
                "archive history changed after merge approval; retry cannot prove that the target was never published",
            ));
        }
        return Ok(false);
    };
    let repository = ctx.git.repo();
    let head = git2::Oid::from_str(&head)?;
    let base = intent
        .archive_base
        .as_deref()
        .map(git2::Oid::from_str)
        .transpose()?;
    if let Some(base) = base {
        if head == base {
            return Ok(false);
        }
        if !repository.graph_descendant_of(head, base)? {
            return Err(invalid(
                "archive history changed after merge approval; retry cannot prove that the target was never published",
            ));
        }
    }
    let mut history = repository.revwalk()?;
    history.push(head)?;
    if let Some(base) = base {
        history.hide(base)?;
    }
    let path = Path::new("skills/by-id").join(intent.plan.target());
    for revision in history {
        let commit = repository.find_commit(revision?)?;
        let tree = commit.tree()?;
        match tree.get_path(&path) {
            Ok(_) => return Ok(true),
            Err(error) if error.code() == git2::ErrorCode::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid(format!(
            "merge proposal path is not a regular file: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn proposal_directory(ctx: &AppContext, create: bool) -> Result<()> {
    let directory = super::proposals_dir(&ctx.ms_root);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(invalid("the proposals path must be a regular directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if create {
                fs::create_dir_all(directory)?;
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn request(ctx: &AppContext, sources: &[String], target: &str) -> Result<()> {
    let unique: HashSet<_> = sources.iter().collect();
    if sources.len() < 2 || unique.len() != sources.len() {
        return Err(invalid("merge requires at least two distinct source IDs"));
    }
    for id in sources.iter().map(String::as_str).chain([target]) {
        if id.trim() != id || ctx.git.skill_path(id).is_none() {
            return Err(invalid(format!("invalid merge skill ID: {id}")));
        }
    }
    if sources.iter().any(|source| source == target) {
        return Err(invalid(
            "merge --target must name a new skill; original source packages are preserved",
        ));
    }
    Ok(())
}

fn require_new_target(ctx: &AppContext, target: &str) -> Result<()> {
    let path = ctx
        .git
        .skill_path(target)
        .ok_or_else(|| invalid("invalid merge target ID"))?;
    let occupied = match fs::symlink_metadata(&path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if occupied
        || ctx.db.get_skill(target)?.is_some()
        || ctx.db.resolve_alias(target)?.is_some()
        || ctx.git.read_committed_skill(target)?.is_some()
    {
        return Err(invalid(format!(
            "merge target '{target}' already exists; choose a new --target ID"
        )));
    }
    Ok(())
}

fn merged_package(sources: &[MergeSource], target: &str) -> Result<MergePackage> {
    let first = sources
        .first()
        .ok_or_else(|| invalid("merge proposal has no sources"))?;
    let mut merged = first.package.clone();
    for source in &sources[1..] {
        merged = merge_packages(merged, &source.package)?.0;
    }
    // The new result must also provide the former primary's exact capability.
    if !merged
        .spec
        .metadata
        .provides
        .contains(&first.package.spec.metadata.id)
    {
        merged
            .spec
            .metadata
            .provides
            .push(first.package.spec.metadata.id.clone());
    }
    merged.spec.metadata.id = target.to_owned();
    validate_merge_package(&merged)?;
    Ok(merged)
}

fn build_plan(
    ctx: &AppContext,
    sources: &[String],
    target: &str,
    reason: Option<&str>,
) -> Result<MergePlan> {
    require_new_target(ctx, target)?;
    let mut packages = Vec::with_capacity(sources.len());
    for id in sources {
        let record = ctx
            .db
            .get_skill(id)?
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        if record.is_deprecated || ctx.db.resolve_alias(id)?.is_some() {
            return Err(invalid(format!(
                "merge source '{id}' must be an active canonical skill ID"
            )));
        }
        packages.push(MergeSource {
            package: load_package_for_merge(ctx, &record)?,
            layer: merge_layer(&record)?,
        });
    }
    let package = merged_package(&packages, target)?;
    let plan = MergePlan {
        format_version: 1,
        sources: packages,
        package,
        reason: reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map_or_else(|| format!("Merged into {target}"), str::to_owned),
    };
    validate_candidate(ctx, &plan, &plan.package)?;
    Ok(plan)
}

fn validate_plan(
    ctx: &AppContext,
    plan: &MergePlan,
    sources: &[String],
    target: &str,
) -> Result<()> {
    request(ctx, sources, target)?;
    if plan.format_version != 1 || plan.source_ids() != sources || plan.target() != target {
        return Err(invalid(
            "saved merge proposal belongs to a different request; choose a new --target ID",
        ));
    }
    let expected = merged_package(&plan.sources, target)?;
    if serde_json::to_value(&expected)? != serde_json::to_value(&plan.package)? {
        return Err(invalid(
            "canonical merge proposal was modified; edit its Markdown review draft instead",
        ));
    }
    Ok(())
}

fn load_or_prepare(
    ctx: &AppContext,
    sources: &[String],
    target: &str,
    reason: Option<&str>,
    persist: bool,
) -> Result<(MergePlan, PathBuf)> {
    request(ctx, sources, target)?;
    proposal_directory(ctx, persist)?;
    let draft = merge_draft_path(&ctx.ms_root, target, sources);
    let snapshot = draft.with_extension("plan.json");
    let plan = if regular_file(&snapshot)? {
        let plan: MergePlan = serde_json::from_slice(&fs::read(&snapshot)?)?;
        validate_plan(ctx, &plan, sources, target)?;
        plan
    } else {
        if regular_file(&draft)? {
            return Err(invalid(format!(
                "{} has no canonical proposal snapshot; preserved this draft. Choose a new --target ID to prepare a new merge",
                draft.display()
            )));
        }
        let plan = build_plan(ctx, sources, target, reason)?;
        if persist {
            write_new(&snapshot, &serde_json::to_vec_pretty(&plan)?)?;
        }
        plan
    };
    if persist && !regular_file(&draft)? {
        write_new(&draft, compile_markdown(&plan.package.spec).as_bytes())?;
    }
    Ok((plan, draft))
}

/// Proposal generation never replaces an existing Markdown review or snapshot.
pub(super) fn prepare(
    ctx: &AppContext,
    sources: &[String],
    target: &str,
    reason: Option<&str>,
    dry_run: bool,
) -> Result<PathBuf> {
    let _lock = if dry_run {
        None
    } else {
        Some(GlobalLock::acquire(&ctx.ms_root)?)
    };
    let (_, draft) = load_or_prepare(ctx, sources, target, reason, !dry_run)?;
    Ok(draft)
}

struct ProposedRepository<'a> {
    plan: &'a MergePlan,
    merged: &'a SkillSpec,
    existing: DbSkillRepository<'a>,
}

impl SkillRepository for ProposedRepository<'_> {
    fn get(&self, reference: &str) -> Result<Option<SkillSpec>> {
        Ok(self
            .resolve_reference(reference)?
            .map(|resolved| resolved.spec))
    }

    fn resolve_reference(&self, reference: &str) -> Result<Option<RepositorySkillReference>> {
        let is_source = |id: &str| {
            self.plan
                .sources
                .iter()
                .any(|source| source.package.spec.metadata.id == id)
        };
        let mut resolved = if reference == self.plan.target() || is_source(reference) {
            RepositorySkillReference {
                canonical_id: reference.to_owned(),
                spec: self.merged.clone(),
                chain: vec![reference.to_owned()],
                warnings: Vec::new(),
            }
        } else {
            let Some(resolved) = self.existing.resolve_reference(reference)? else {
                return Ok(None);
            };
            resolved
        };
        if resolved.canonical_id == self.plan.target() || is_source(&resolved.canonical_id) {
            if resolved.chain.last().map(String::as_str) != Some(self.plan.target()) {
                resolved.chain.push(self.plan.target().to_owned());
            }
            resolved.canonical_id = self.plan.target().to_owned();
            resolved.spec = self.merged.clone();
        }
        Ok(Some(resolved))
    }
}

/// Resolve the original section bindings through intermediate compositions,
/// even after some exact donor IDs have acquired retirement aliases.
struct OriginalRepository<'a> {
    plan: &'a MergePlan,
    existing: &'a DbSkillRepository<'a>,
}

impl SkillRepository for OriginalRepository<'_> {
    fn get(&self, reference: &str) -> Result<Option<SkillSpec>> {
        if let Some(source) = self
            .plan
            .sources
            .iter()
            .find(|source| source.package.spec.metadata.id == reference)
        {
            return Ok(Some(source.package.spec.clone()));
        }
        let Some(resolved) = self.existing.resolve_reference(reference)? else {
            return Ok(None);
        };
        Ok(Some(
            self.plan
                .sources
                .iter()
                .find(|source| source.package.spec.metadata.id == resolved.canonical_id)
                .map_or(resolved.spec, |source| source.package.spec.clone()),
        ))
    }
}

fn validate_slices(spec: &SkillSpec) -> Result<()> {
    let slices = crate::core::slicing::SkillSlicer::slice(spec);
    let mut available = HashSet::new();
    loop {
        let before = available.len();
        for slice in &slices.slices {
            if slice.requires.iter().all(|id| available.contains(id)) {
                available.insert(slice.id.clone());
            }
        }
        if before == available.len() {
            break;
        }
    }
    if let Some(slice) = slices
        .slices
        .iter()
        .find(|slice| !available.contains(&slice.id))
    {
        return Err(invalid(format!(
            "merge would leave '{}' block '{}' with a missing or cyclic prerequisite",
            spec.metadata.id, slice.id
        )));
    }
    Ok(())
}

fn validate_includes(spec: &SkillSpec, repository: &ProposedRepository<'_>) -> Result<()> {
    let original_repository = OriginalRepository {
        plan: repository.plan,
        existing: &repository.existing,
    };
    let mut pending = vec![spec.clone()];
    let mut visited = HashSet::new();
    while let Some(spec) = pending.pop() {
        if !visited.insert(spec.metadata.id.clone()) {
            continue;
        }
        if let Some(parent) = &spec.extends {
            pending.push(
                repository
                    .get(parent)?
                    .ok_or_else(|| MsError::ParentSkillNotFound {
                        parent_id: parent.clone(),
                        child_id: spec.metadata.id.clone(),
                    })?,
            );
        }
        for include in &spec.includes {
            let source = repository.get(&include.skill)?.ok_or_else(|| {
                invalid(format!(
                    "merge would leave '{}' including missing skill '{}'",
                    spec.metadata.id, include.skill
                ))
            })?;
            let resolved = resolve_full(&source, repository)?;
            if let Some(selected) = &include.sections {
                let original = original_repository
                    .get(&include.skill)?
                    .map(|source| resolve_full(&source, &original_repository))
                    .transpose()?;
                for name in selected {
                    let after = selected_section_titles(&resolved.spec, name);
                    if after.is_empty() {
                        return Err(invalid(format!(
                            "merge would remove section '{name}' selected by '{}' from '{}'",
                            spec.metadata.id, include.skill
                        )));
                    }
                    if original.as_ref().is_some_and(|original| {
                        selected_section_titles(&original.spec, name) != after
                    }) {
                        return Err(invalid(format!(
                            "merge would change the section identity of '{name}' selected by '{}' from '{}'; reconcile the include before merging",
                            spec.metadata.id, include.skill
                        )));
                    }
                }
            }
            pending.push(source);
        }
    }
    Ok(())
}

fn selected_section_titles(spec: &SkillSpec, name: &str) -> BTreeSet<String> {
    spec.sections
        .iter()
        .filter(|section| section.id == name || section.title == name)
        .map(|section| section.title.to_ascii_lowercase())
        .collect()
}

fn dependency_indexes(
    ctx: &AppContext,
    repository: &ProposedRepository<'_>,
    merged: &SkillMetadata,
) -> Result<super::super::load::DependencyIndexes> {
    use super::super::load::{DependencyIndexes, DependencyReferences, skill_record_to_metadata};

    let records = super::super::suggest::list_suggestion_skills(ctx)?;
    let sources = repository.plan.source_ids();
    let references =
        DependencyReferences::after_retirement(ctx, &records, &sources, repository.plan.target())?;
    let mut known = HashSet::new();
    let mut metadata = vec![merged.clone()];
    for record in records {
        let stored = skill_record_to_metadata(&record);
        known.extend(stored.provides.iter().cloned());
        if record.is_deprecated
            || sources.contains(&record.id)
            || record.id == repository.plan.target()
        {
            continue;
        }
        // Match ordinary archive dependency planning: an unrelated broken
        // composition may retain its raw metadata for a useful diagnostic.
        let effective = repository
            .get(&record.id)
            .and_then(|spec| {
                let spec = spec.ok_or_else(|| MsError::SkillNotFound(record.id.clone()))?;
                Ok(resolve_full(&spec, repository)?.spec.metadata)
            })
            .unwrap_or(stored);
        metadata.push(effective);
    }
    Ok(DependencyIndexes::new(metadata, known, references))
}

fn validate_prerequisites(
    metadata: &SkillMetadata,
    indexes: &super::super::load::DependencyIndexes,
) -> Result<()> {
    let (graph, _) =
        super::super::load::build_load_dependency_graph(&metadata.id, metadata, indexes)?;
    let resolved = DependencyResolver::new(&graph).resolve(
        &metadata.id,
        DisclosureLevel::Overview,
        DependencyLoadMode::Auto,
    )?;
    if !resolved.cycles.is_empty() {
        return Err(invalid(format!(
            "merge would introduce a prerequisite cycle while loading '{}': {:?}",
            metadata.id, resolved.cycles
        )));
    }
    Ok(())
}

fn validate_complete_assets(
    ctx: &AppContext,
    spec: &SkillSpec,
    repository: &ProposedRepository<'_>,
    package: &MergePackage,
) -> Result<()> {
    crate::core::composed_assets::resolve_composed_assets(spec, repository, |id| {
        if id == package.spec.metadata.id {
            return Ok(package.assets.clone());
        }
        let record = ctx
            .db
            .get_skill(id)?
            .ok_or_else(|| MsError::SkillNotFound(id.to_owned()))?;
        let metadata = serde_json::from_str(&record.assets_json)?;
        crate::core::composed_assets::complete_snapshot(
            id,
            &metadata,
            ctx.git.read_committed_assets(id)?,
        )
    })?;
    Ok(())
}

fn validate_candidate(ctx: &AppContext, plan: &MergePlan, package: &MergePackage) -> Result<()> {
    validate_merge_package(package)?;
    if package.spec.metadata.id != plan.target() {
        return Err(invalid(
            "reviewed merge draft changed the target ID; use --target for a new proposal",
        ));
    }
    let repository = ProposedRepository {
        plan,
        merged: &package.spec,
        existing: DbSkillRepository::with_archive(&ctx.db, &ctx.git),
    };
    let resolved = resolve_full(&package.spec, &repository)?;
    validate_slices(&resolved.spec)?;
    validate_includes(&package.spec, &repository)?;
    validate_complete_assets(ctx, &package.spec, &repository, package)?;
    let indexes = dependency_indexes(ctx, &repository, &resolved.spec.metadata)?;
    validate_prerequisites(&resolved.spec.metadata, &indexes)?;
    let sources = plan.source_ids();
    for id in super::super::index::affected_search_ids(ctx, &sources)? {
        if id == plan.target() || sources.contains(&id) {
            continue;
        }
        if ctx
            .db
            .get_skill(&id)?
            .is_some_and(|record| record.is_deprecated)
        {
            continue;
        }
        let spec = repository
            .get(&id)?
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        let resolved = resolve_full(&spec, &repository)?;
        validate_slices(&resolved.spec)?;
        validate_includes(&spec, &repository)?;
        validate_complete_assets(ctx, &spec, &repository, package)?;
        validate_prerequisites(&resolved.spec.metadata, &indexes)?;
    }
    Ok(())
}

/// Verify exact preserved packages, including evidence and captured companions.
/// Retirement aliases are read separately and cannot hide a changed source.
fn verify_sources(ctx: &AppContext, plan: &MergePlan, reason: Option<&str>) -> Result<Vec<String>> {
    let mut pending = Vec::new();
    for source in &plan.sources {
        let id = &source.package.spec.metadata.id;
        let record = ctx
            .db
            .get_skill(id)?
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        let actual = load_package_for_merge(ctx, &record)?;
        if merge_layer(&record)? != source.layer
            || serde_json::to_value(&actual)? != serde_json::to_value(&source.package)?
        {
            return Err(invalid(format!(
                "merge source '{id}' changed since this proposal was prepared; preserved the draft. Review a new proposal with a new --target ID"
            )));
        }
        let alias = ctx.db.resolve_alias(id)?;
        if record.is_deprecated {
            if reason.is_none()
                || record.deprecation_reason.as_deref() != reason
                || !alias.is_some_and(|alias| {
                    alias.canonical_id == plan.target() && alias.alias_type == "deprecated"
                })
            {
                return Err(invalid(format!(
                    "merge source '{id}' was retired or redirected by another operation"
                )));
            }
        } else if alias.is_some() {
            return Err(invalid(format!("merge source '{id}' acquired an alias")));
        } else {
            pending.push(id.clone());
        }
    }
    Ok(pending)
}

fn verify_target(ctx: &AppContext, intent: &MergeIntent) -> Result<bool> {
    let target = intent.plan.target();
    let Some(record) = ctx.db.get_skill(target)? else {
        if intent.completed {
            return Err(invalid(
                "the published merge result was removed; retry will not recreate it",
            ));
        }
        require_new_target(ctx, target)?;
        if target_was_published(ctx, intent)? {
            return Err(invalid(
                "the merge result was removed after publication; retry will not recreate it",
            ));
        }
        return Ok(false);
    };
    let actual = load_package_for_merge(ctx, &record)?;
    if record.is_deprecated
        || ctx.db.resolve_alias(target)?.is_some()
        || merge_layer(&record)? != SkillLayer::Project
        || serde_json::to_value(&actual)? != serde_json::to_value(&intent.reviewed)?
    {
        return Err(invalid(format!(
            "merge result '{target}' changed after publication began; preserved the newer package"
        )));
    }
    Ok(true)
}

pub(super) fn apply(
    ctx: &AppContext,
    sources: &[String],
    target: &str,
    reason: Option<&str>,
    dry_run: bool,
) -> Result<ApplyOutcome> {
    request(ctx, sources, target)?;
    let _lock = if dry_run {
        None
    } else {
        Some(super::super::alias::alias_write_lock(ctx)?)
    };
    proposal_directory(ctx, !dry_run)?;
    let draft = merge_draft_path(&ctx.ms_root, target, sources);
    let journal = draft.with_extension("apply.json");
    let saved = regular_file(&journal)?;
    let mut intent = if saved {
        let intent: MergeIntent = serde_json::from_slice(&fs::read(&journal)?)?;
        validate_plan(ctx, &intent.plan, sources, target)?;
        if intent.format_version != 1 || intent.reviewed.spec.metadata.id != target {
            return Err(invalid("invalid merge publication intent"));
        }
        if reason.is_some_and(|reason| reason.trim() != intent.reason) {
            return Err(invalid(
                "a merge retry must use its original retirement reason",
            ));
        }
        if !regular_file(&draft)? || hash(&fs::read(&draft)?) != intent.draft_hash {
            return Err(invalid(
                "merge draft changed after approval; preserved the edits and frozen publication intent",
            ));
        }
        intent
    } else {
        let (plan, _) = load_or_prepare(ctx, sources, target, reason, !dry_run)?;
        require_new_target(ctx, target)?;
        verify_sources(ctx, &plan, None)?;
        let markdown = if regular_file(&draft)? {
            fs::read_to_string(&draft)?
        } else {
            compile_markdown(&plan.package.spec)
        };
        let mut reviewed = plan.package.clone();
        reviewed.spec = import_markdown_edits(&plan.package.spec, &markdown)?;
        super::super::edit::reconcile_evidence(
            &plan.package.spec,
            &reviewed.spec,
            &mut reviewed.evidence,
        );
        let reason = reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .unwrap_or(&plan.reason)
            .to_owned();
        MergeIntent {
            format_version: 1,
            plan,
            reviewed,
            draft_hash: hash(markdown.as_bytes()),
            reason,
            archive_base: archive_head(ctx)?,
            completed: false,
        }
    };
    validate_candidate(ctx, &intent.plan, &intent.reviewed)?;
    let pending = verify_sources(ctx, &intent.plan, saved.then_some(intent.reason.as_str()))?;
    let target_exists = if saved {
        verify_target(ctx, &intent)?
    } else {
        false
    };
    if !target_exists && pending.len() != intent.plan.sources.len() {
        return Err(invalid(
            "the merge result disappeared after source retirement; retry will not recreate a removed package",
        ));
    }
    if intent.completed && !pending.is_empty() {
        return Err(invalid(
            "a completed merge source was reactivated; retry will not retire it again",
        ));
    }
    let already_applied = intent.completed;
    if !dry_run {
        if !saved {
            if hash(&fs::read(&draft)?) != intent.draft_hash {
                return Err(invalid(
                    "merge review draft changed during approval; review it before retrying",
                ));
            }
            atomic_write(&journal, &serde_json::to_vec_pretty(&intent)?)?;
        }
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
        let publication = (|| -> Result<()> {
            if !target_exists {
                tx.write_skill_packages(&[(
                    &intent.reviewed.spec,
                    SkillLayer::Project,
                    Some(&intent.reviewed.evidence),
                    Some(&intent.reviewed.assets),
                )])?;
            }
            for source in &intent.plan.sources {
                if !pending.contains(&source.package.spec.metadata.id) {
                    continue;
                }
                // Each pair transaction pins both exact packages and commits
                // the retirement plus alias redirects with its SQLite finalize.
                tx.merge_skill_packages(
                    (
                        &intent.reviewed.spec,
                        SkillLayer::Project,
                        &intent.reviewed.evidence,
                        &intent.reviewed.assets,
                    ),
                    (
                        &source.package.spec,
                        source.layer,
                        &source.package.evidence,
                        &source.package.assets,
                    ),
                    &intent.reason,
                )?;
            }
            let mut changed = intent.plan.source_ids();
            changed.push(target.to_owned());
            super::super::index::refresh_published_skill(ctx, &changed)?;
            intent.completed = true;
            atomic_write(&journal, &serde_json::to_vec_pretty(&intent)?)
        })();
        publication.map_err(|error| MsError::TransactionFailed(format!(
            "merge publication is saved for recovery: {error}. Retry prune apply merge:{} --target {target} --approve to finish the frozen result",
            sources.join(",")
        )))?;
    }
    Ok(ApplyOutcome {
        action: "merge".into(),
        dry_run,
        message: if dry_run {
            format!("Would publish {target} and retire {}", sources.join(", "))
        } else if already_applied {
            format!("Merge already published: {target}; preserved source packages verified")
        } else {
            format!(
                "Published {target} and retired {}. Load with: ms load {target} --complete",
                sources.join(", ")
            )
        },
        drafts: vec![draft],
        warnings: Vec::new(),
        details: Some(serde_json::json!({
            "skill_id": target,
            "source_skill_ids": sources,
            "published": !dry_run,
            "already_applied": already_applied,
            "companion_files": intent.reviewed.assets.files.len(),
            "content": dry_run.then(|| compile_markdown(&intent.reviewed.spec)),
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::output::OutputFormat;
    use crate::core::{BlockType, SkillBlock, SkillSection};
    use std::sync::Arc;

    fn context() -> (tempfile::TempDir, AppContext, Vec<String>) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let ctx = AppContext {
            ms_root: root.clone(),
            config_path: root.join("config.toml"),
            config: crate::config::Config::default(),
            db: Arc::new(crate::storage::Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(crate::search::SearchIndex::open(root.join("index")).unwrap()),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: true,
            output_format: OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: false,
        };
        let sources: Vec<String> = ["merge-first", "merge-second", "merge-third"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), root).unwrap();
        for id in &sources {
            let mut spec = SkillSpec::new(id, id);
            spec.metadata.description = format!("Workflow from {id}");
            spec.sections = vec![SkillSection {
                id: "rules".into(),
                title: "Rules".into(),
                blocks: vec![SkillBlock {
                    id: "policy-guard".into(),
                    block_type: BlockType::Rule,
                    content: format!("Preserve the distinct instruction from {id}."),
                }],
            }];
            tx.write_skill(&spec).unwrap();
        }
        (directory, ctx, sources)
    }

    #[test]
    fn merge_refuses_an_indirect_prerequisite_cycle_before_publication() {
        let (_directory, ctx, sources) = context();
        let mut first = ctx.git.read_committed_skill(&sources[0]).unwrap().unwrap();
        let mut helper = ctx.git.read_committed_skill(&sources[2]).unwrap().unwrap();
        first.metadata.requires = vec![sources[2].clone()];
        helper.metadata.requires = vec![sources[1].clone()];
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        tx.write_skill(&first).unwrap();
        tx.write_skill(&helper).unwrap();

        let error = apply(&ctx, &sources[..2], "merged-result", None, false).unwrap_err();
        assert!(error.to_string().contains("prerequisite cycle"));
        assert!(ctx.db.get_skill("merged-result").unwrap().is_none());
        for source in sources {
            assert!(!ctx.db.get_skill(&source).unwrap().unwrap().is_deprecated);
            assert!(ctx.db.resolve_alias(&source).unwrap().is_none());
        }
    }

    fn include_sections(skill: &str, section: &str) -> crate::core::skill::SkillInclude {
        crate::core::skill::SkillInclude {
            skill: skill.into(),
            id_namespace: None,
            into: crate::core::skill::IncludeTarget::Rules,
            prefix: None,
            sections: Some(vec![section.into()]),
            position: crate::core::skill::IncludePosition::Append,
        }
    }

    #[test]
    fn merge_checks_includes_in_a_retired_ancestor_of_an_active_consumer() {
        let (_directory, ctx, sources) = context();
        let mut first = ctx.git.read_committed_skill(&sources[0]).unwrap().unwrap();
        let mut second = ctx.git.read_committed_skill(&sources[1]).unwrap().unwrap();
        first.sections[0].id = "primary-rules".into();
        second.sections[0].id = "donor-rules".into();
        let mut intermediate = SkillSpec::new("retired-intermediate", "Intermediate");
        intermediate.metadata.description = "Preserved composition ancestor".into();
        intermediate.includes = vec![include_sections(&sources[1], "donor-rules")];
        let mut consumer = SkillSpec::new("active-consumer", "Consumer");
        consumer.metadata.description = "Active consumer of the preserved ancestor".into();
        consumer.extends = Some(intermediate.metadata.id.clone());
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        for spec in [&first, &second, &intermediate, &consumer] {
            tx.write_skill(spec).unwrap();
        }
        ctx.db
            .update_skill_deprecation(&intermediate.metadata.id, true, Some("Preserved ancestor"))
            .unwrap();

        let error = apply(&ctx, &sources[..2], "merged-result", None, false).unwrap_err();
        assert!(error.to_string().contains("remove section 'donor-rules'"));
        assert!(ctx.db.get_skill("merged-result").unwrap().is_none());
        for source in &sources[..2] {
            assert!(!ctx.db.get_skill(source).unwrap().unwrap().is_deprecated);
            assert!(ctx.db.resolve_alias(source).unwrap().is_none());
        }
    }

    #[test]
    fn merge_refuses_to_rebind_a_selected_section_to_another_heading() {
        for (use_alias, through_parent) in [(false, false), (true, false), (false, true)] {
            let (_directory, ctx, sources) = context();
            let mut first = ctx.git.read_committed_skill(&sources[0]).unwrap().unwrap();
            let mut second = ctx.git.read_committed_skill(&sources[1]).unwrap().unwrap();
            first.sections[0].id = "guide".into();
            first.sections[0].title = "General".into();
            second.sections[0].id = "guide".into();
            second.sections[0].title = "Safety".into();
            let reference = if through_parent {
                "derived-donor"
            } else if use_alias {
                "selected-donor"
            } else {
                &sources[1]
            };
            if use_alias {
                ctx.db
                    .upsert_alias(
                        reference,
                        &sources[1],
                        "custom",
                        &chrono::Utc::now().to_rfc3339(),
                    )
                    .unwrap();
            }
            let mut consumer = SkillSpec::new("selected-consumer", "Consumer");
            consumer.metadata.description = "Select an original donor heading".into();
            consumer.includes = vec![include_sections(reference, "guide")];
            let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
            if through_parent {
                let mut derived = SkillSpec::new("derived-donor", "Derived donor");
                derived.metadata.description = "Inherit the donor section identity".into();
                derived.extends = Some(sources[1].clone());
                tx.write_skill(&derived).unwrap();
            }
            for spec in [&first, &second, &consumer] {
                tx.write_skill(spec).unwrap();
            }

            let error = apply(&ctx, &sources[..2], "merged-result", None, false).unwrap_err();
            assert!(error.to_string().contains("section identity"));
            assert!(ctx.db.get_skill("merged-result").unwrap().is_none());
            for source in &sources[..2] {
                assert!(!ctx.db.get_skill(source).unwrap().unwrap().is_deprecated);
                assert!(ctx.db.resolve_alias(source).unwrap().is_none());
            }
        }
    }

    fn frozen_intent(ctx: &AppContext, sources: &[String]) -> MergeIntent {
        let (plan, draft) = load_or_prepare(ctx, sources, "merged-result", None, true).unwrap();
        let intent = MergeIntent {
            format_version: 1,
            reviewed: plan.package.clone(),
            draft_hash: hash(&fs::read(&draft).unwrap()),
            reason: plan.reason.clone(),
            plan,
            archive_base: archive_head(ctx).unwrap(),
            completed: false,
        };
        atomic_write(
            &draft.with_extension("apply.json"),
            &serde_json::to_vec_pretty(&intent).unwrap(),
        )
        .unwrap();
        intent
    }

    fn published_target(ctx: &AppContext, sources: &[String]) -> MergeIntent {
        let intent = frozen_intent(ctx, sources);
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        tx.write_skill_packages(&[(
            &intent.reviewed.spec,
            SkillLayer::Project,
            Some(&intent.reviewed.evidence),
            Some(&intent.reviewed.assets),
        )])
        .unwrap();
        intent
    }

    /// Recreate the real durable boundary after a target and one retirement
    /// committed, before the other sources or the outer intent completed.
    fn interrupted(ctx: &AppContext, sources: &[String]) -> MergeIntent {
        let intent = published_target(ctx, sources);
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        let first = &intent.plan.sources[0];
        tx.merge_skill_packages(
            (
                &intent.reviewed.spec,
                SkillLayer::Project,
                &intent.reviewed.evidence,
                &intent.reviewed.assets,
            ),
            (
                &first.package.spec,
                first.layer,
                &first.package.evidence,
                &first.package.assets,
            ),
            &intent.reason,
        )
        .unwrap();
        intent
    }

    #[test]
    fn target_removed_before_first_retirement_is_not_recreated() {
        let (_directory, ctx, sources) = context();
        published_target(&ctx, &sources);
        TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .delete_skill_locked("merged-result")
            .unwrap();
        assert!(ctx.db.get_skill("merged-result").unwrap().is_none());
        let error = apply(&ctx, &sources, "merged-result", None, false).unwrap_err();
        assert!(error.to_string().contains("removed after publication"));
        assert!(ctx.db.get_skill("merged-result").unwrap().is_none());
        assert!(
            ctx.git
                .read_committed_skill("merged-result")
                .unwrap()
                .is_none()
        );
        for source in sources {
            assert!(!ctx.db.get_skill(&source).unwrap().unwrap().is_deprecated);
            assert!(ctx.db.resolve_alias(&source).unwrap().is_none());
        }
    }

    #[test]
    fn frozen_intent_can_retry_when_target_was_never_published() {
        let (_directory, ctx, sources) = context();
        frozen_intent(&ctx, &sources);
        let outcome = apply(&ctx, &sources, "merged-result", None, false).unwrap();
        assert_eq!(outcome.details.as_ref().unwrap()["published"], true);
        for source in sources {
            assert!(ctx.db.get_skill(&source).unwrap().unwrap().is_deprecated);
        }
    }

    #[test]
    fn interrupted_multi_source_merge_resumes_exact_retirements_and_is_idempotent() {
        let (_directory, ctx, sources) = context();
        let intent = interrupted(&ctx, &sources);
        assert!(
            ctx.db
                .get_skill(&sources[0])
                .unwrap()
                .unwrap()
                .is_deprecated
        );
        assert!(
            !ctx.db
                .get_skill(&sources[1])
                .unwrap()
                .unwrap()
                .is_deprecated
        );
        let resumed = apply(&ctx, &sources, "merged-result", None, false).unwrap();
        assert_eq!(resumed.details.as_ref().unwrap()["already_applied"], false);
        for source in &intent.plan.sources {
            let id = &source.package.spec.metadata.id;
            assert!(ctx.db.get_skill(id).unwrap().unwrap().is_deprecated);
            assert_eq!(
                ctx.db.resolve_alias(id).unwrap().unwrap().canonical_id,
                "merged-result",
            );
            assert!(
                ctx.git
                    .skill_package_committed(
                        &source.package.spec,
                        Some(&source.package.evidence),
                        Some(&source.package.assets),
                    )
                    .unwrap()
            );
        }
        let committed = ctx
            .git
            .repo()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();
        let repeated = apply(&ctx, &sources, "merged-result", None, false).unwrap();
        assert_eq!(repeated.details.as_ref().unwrap()["already_applied"], true);
        assert_eq!(
            ctx.git
                .repo()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id(),
            committed,
            "replay must not publish another package generation",
        );

        let mut edited = intent.reviewed.spec.clone();
        edited.metadata.description = "A later author revision".into();
        TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skill(&edited)
            .unwrap();
        assert!(apply(&ctx, &sources, "merged-result", None, false).is_err());
        assert_eq!(
            ctx.git
                .read_committed_skill("merged-result")
                .unwrap()
                .unwrap()
                .metadata
                .description,
            "A later author revision",
        );
    }

    #[test]
    fn partial_merge_checks_every_remaining_source_before_retiring_another() {
        let (_directory, ctx, sources) = context();
        let intent = interrupted(&ctx, &sources);
        let mut changed = intent.plan.sources[2].package.spec.clone();
        changed.metadata.description = "Source edited after interrupted approval".into();
        TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skill(&changed)
            .unwrap();

        let error = apply(&ctx, &sources, "merged-result", None, false).unwrap_err();
        assert!(error.to_string().contains("changed since"));
        assert!(
            !ctx.db
                .get_skill(&sources[1])
                .unwrap()
                .unwrap()
                .is_deprecated
        );
        assert!(
            !ctx.db
                .get_skill(&sources[2])
                .unwrap()
                .unwrap()
                .is_deprecated
        );
        assert_eq!(
            ctx.git
                .read_committed_skill(&sources[2])
                .unwrap()
                .unwrap()
                .metadata
                .description,
            changed.metadata.description,
        );
        assert!(
            ctx.git
                .skill_package_committed(
                    &intent.reviewed.spec,
                    Some(&intent.reviewed.evidence),
                    Some(&intent.reviewed.assets),
                )
                .unwrap()
        );
    }
}
