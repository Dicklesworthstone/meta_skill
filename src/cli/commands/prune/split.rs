//! Reviewed, atomic publication of focused children from a preserved source.

use std::collections::{BTreeMap, HashMap, HashSet};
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
use crate::core::skill::SliceType;
use crate::core::slicing::SkillSlicer;
use crate::core::spec_lens::{compile_markdown, import_markdown_edits};
use crate::core::{SkillLayer, SkillSpec};
use crate::error::{MsError, Result};
use crate::storage::{GlobalLock, TxManager};

use super::super::dedup::{
    MergePackage, load_package_for_merge, merge_layer, validate_merge_package,
};
use super::{ApplyOutcome, SplitChildDraft};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceSnapshot {
    package: MergePackage,
    layer: SkillLayer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CompositionContext {
    packages: Vec<SourceSnapshot>,
    /// The package set alone cannot distinguish two aliases whose destinations
    /// were swapped between an inheritance edge and an include edge.
    bindings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SplitPlan {
    format_version: u32,
    source: SourceSnapshot,
    context: CompositionContext,
    children: Vec<MergePackage>,
    reason: String,
}

impl SplitPlan {
    fn source_id(&self) -> &str {
        &self.source.package.spec.metadata.id
    }

    fn child_ids(&self) -> Vec<String> {
        self.children
            .iter()
            .map(|child| child.spec.metadata.id.clone())
            .collect()
    }
}

/// One complete reviewed batch, frozen before any child is published. The
/// transaction manager makes the Git/SQLite publication atomic; this intent
/// additionally binds retries to the review and records search completion.
#[derive(Debug, Serialize, Deserialize)]
struct SplitIntent {
    format_version: u32,
    plan: SplitPlan,
    reviewed: Vec<MergePackage>,
    context: CompositionContext,
    draft_hashes: Vec<String>,
    archive_base: Option<String>,
    completed: bool,
}

fn invalid(message: impl Into<String>) -> MsError {
    MsError::ValidationFailed(message.into())
}

fn same(left: &impl Serialize, right: &impl Serialize) -> Result<bool> {
    Ok(serde_json::to_value(left)? == serde_json::to_value(right)?)
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn plan_path(ctx: &AppContext, id: &str) -> PathBuf {
    super::proposals_dir(&ctx.ms_root).join(format!("split-{}.plan.json", super::safe_filename(id)))
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid(format!(
            "split proposal path is not a regular file: {}",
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

fn validate_id(ctx: &AppContext, id: &str) -> Result<()> {
    if id.trim() != id || ctx.git.skill_path(id).is_none() {
        return Err(invalid(format!("invalid split skill ID: {id}")));
    }
    Ok(())
}

fn read_source(ctx: &AppContext, id: &str) -> Result<SourceSnapshot> {
    let record = ctx
        .db
        .get_skill(id)?
        .ok_or_else(|| MsError::SkillNotFound(id.to_owned()))?;
    Ok(SourceSnapshot {
        package: load_package_for_merge(ctx, &record)?,
        layer: merge_layer(&record)?,
    })
}

fn require_active_source(ctx: &AppContext, id: &str) -> Result<()> {
    let record = ctx
        .db
        .get_skill(id)?
        .ok_or_else(|| MsError::SkillNotFound(id.to_owned()))?;
    if record.is_deprecated || ctx.db.resolve_alias(id)?.is_some() {
        return Err(invalid(format!(
            "split source '{id}' must be an active canonical skill ID"
        )));
    }
    Ok(())
}

fn require_new_target(ctx: &AppContext, id: &str) -> Result<()> {
    validate_id(ctx, id)?;
    let path = ctx
        .git
        .skill_path(id)
        .ok_or_else(|| invalid("invalid split child ID"))?;
    let occupied = match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if occupied
        || ctx.db.get_skill(id)?.is_some()
        || ctx.db.resolve_alias(id)?.is_some()
        || ctx.git.read_committed_skill(id)?.is_some()
    {
        return Err(invalid(format!(
            "split child '{id}' already exists; preserved the existing package"
        )));
    }
    Ok(())
}

/// Copy the source's canonical blocks, including explicit policy guards and
/// transitive source-local prerequisites. Keep their IDs and source ordering so
/// evidence and prerequisite directives still refer to the same instructions.
fn derive_children(source: &MergePackage, count: usize, reason: &str) -> Result<Vec<MergePackage>> {
    let spec = &source.spec;
    if count < 2 || count > spec.sections.len() {
        return Err(invalid(format!(
            "split requires between 2 and {} children, with at least one source section each",
            spec.sections.len()
        )));
    }
    let slices = SkillSlicer::slice(spec);
    let dependencies: HashMap<_, _> = slices
        .slices
        .iter()
        .map(|slice| (&slice.id, &slice.requires))
        .collect();
    let guards: HashSet<_> = slices
        .slices
        .iter()
        .filter(|slice| slice.slice_type == SliceType::Policy)
        .map(|slice| slice.id.clone())
        .collect();
    let mut children = Vec::with_capacity(count);
    for index in 0..count {
        let start = index * spec.sections.len() / count;
        let end = (index + 1) * spec.sections.len() / count;
        let selected = &spec.sections[start..end];
        let mut needed = guards.clone();
        needed.extend(
            selected
                .iter()
                .flat_map(|section| section.blocks.iter())
                .map(|block| block.id.clone()),
        );
        let mut pending: Vec<_> = needed.iter().cloned().collect();
        while let Some(id) = pending.pop() {
            if let Some(requires) = dependencies.get(&id) {
                for requirement in *requires {
                    if dependencies.contains_key(requirement) && needed.insert(requirement.clone())
                    {
                        pending.push(requirement.clone());
                    }
                }
            }
        }
        let mut child = source.clone();
        child.spec.metadata.id = format!("{}-part-{}", spec.metadata.id, index + 1);
        child.spec.metadata.name = format!("{} (Part {})", spec.metadata.name, index + 1);
        child.spec.metadata.description = format!(
            "{} — part {} of {}. {}",
            spec.metadata.description,
            index + 1,
            spec.metadata.id,
            reason
        );
        // A subset cannot claim the broad source's complete capabilities.
        // Existing inheritance and all source requirements remain intact.
        child.spec.metadata.provides.clear();
        child.spec.sections = spec
            .sections
            .iter()
            .filter_map(|section| {
                let blocks: Vec<_> = section
                    .blocks
                    .iter()
                    .filter(|block| needed.contains(&block.id))
                    .cloned()
                    .collect();
                if blocks.is_empty() && !selected.iter().any(|selected| selected.id == section.id) {
                    None
                } else {
                    Some(crate::core::SkillSection {
                        blocks,
                        ..section.clone()
                    })
                }
            })
            .collect();
        super::super::edit::reconcile_evidence(spec, &child.spec, &mut child.evidence);
        validate_merge_package(&child)?;
        children.push(child);
    }
    Ok(children)
}

struct ProposedRepository<'a> {
    children: &'a [MergePackage],
    existing: DbSkillRepository<'a>,
}

impl SkillRepository for ProposedRepository<'_> {
    fn get(&self, reference: &str) -> Result<Option<SkillSpec>> {
        Ok(self
            .resolve_reference(reference)?
            .map(|resolved| resolved.spec))
    }

    fn resolve_reference(&self, reference: &str) -> Result<Option<RepositorySkillReference>> {
        if let Some(child) = self
            .children
            .iter()
            .find(|child| child.spec.metadata.id == reference)
        {
            return Ok(Some(RepositorySkillReference {
                canonical_id: reference.to_owned(),
                spec: child.spec.clone(),
                chain: vec![reference.to_owned()],
                warnings: Vec::new(),
            }));
        }
        self.existing.resolve_reference(reference)
    }
}

/// Pin inherited and included packages as well as the direct source. A review
/// cannot silently adopt later edits to a parent or an alias's new destination.
fn composition_context(
    ctx: &AppContext,
    roots: &[SkillSpec],
    repository: &ProposedRepository<'_>,
) -> Result<CompositionContext> {
    let mut snapshots = BTreeMap::new();
    let mut bindings = BTreeMap::new();
    let mut visited = HashSet::new();
    let mut pending = roots.to_vec();
    while let Some(spec) = pending.pop() {
        if !visited.insert(spec.metadata.id.clone()) {
            continue;
        }
        for reference in spec
            .extends
            .iter()
            .chain(spec.includes.iter().map(|include| &include.skill))
        {
            let source = repository.resolve_reference(reference)?.ok_or_else(|| {
                invalid(format!(
                    "split source '{}' refers to missing composition skill '{reference}'",
                    spec.metadata.id
                ))
            })?;
            bindings.insert(reference.clone(), source.canonical_id.clone());
            if !repository
                .children
                .iter()
                .any(|child| child.spec.metadata.id == source.canonical_id)
            {
                snapshots
                    .entry(source.canonical_id.clone())
                    .or_insert(read_source(ctx, &source.canonical_id)?);
            }
            pending.push(source.spec);
        }
    }
    Ok(CompositionContext {
        packages: snapshots.into_values().collect(),
        bindings,
    })
}

fn validate_slices(spec: &SkillSpec) -> Result<()> {
    let slices = SkillSlicer::slice(spec);
    let mut available = HashSet::new();
    loop {
        let before = available.len();
        for slice in &slices.slices {
            if slice
                .requires
                .iter()
                .all(|required| available.contains(required))
            {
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
            "split child '{}' block '{}' has a missing or cyclic prerequisite",
            spec.metadata.id, slice.id
        )));
    }
    Ok(())
}

fn validate_includes(spec: &SkillSpec, repository: &ProposedRepository<'_>) -> Result<()> {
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
                    .ok_or_else(|| MsError::SkillNotFound(parent.clone()))?,
            );
        }
        for include in &spec.includes {
            let source = repository
                .get(&include.skill)?
                .ok_or_else(|| MsError::SkillNotFound(include.skill.clone()))?;
            let resolved = resolve_full(&source, repository)?;
            if let Some(selected) = &include.sections {
                for name in selected {
                    if !resolved
                        .spec
                        .sections
                        .iter()
                        .any(|section| section.id == *name || section.title == *name)
                    {
                        return Err(invalid(format!(
                            "split child '{}' includes missing section '{name}' from '{}'",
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

fn validate_children(
    ctx: &AppContext,
    plan: &SplitPlan,
    children: &[MergePackage],
) -> Result<CompositionContext> {
    if children.len() != plan.children.len() {
        return Err(invalid(
            "split publication has a different child count from its frozen proposal",
        ));
    }
    let repository = ProposedRepository {
        children,
        existing: DbSkillRepository::with_archive(&ctx.db, &ctx.git),
    };
    let mut effective = Vec::with_capacity(children.len());
    for (child, original) in children.iter().zip(&plan.children) {
        validate_merge_package(child)?;
        if child.spec.metadata.id != original.spec.metadata.id {
            return Err(invalid(
                "reviewed split draft changed a child ID; preserve the proposal's child IDs",
            ));
        }
        if child.spec.metadata.provides.iter().any(|capability| {
            capability == plan.source_id()
                || plan
                    .source
                    .package
                    .spec
                    .metadata
                    .provides
                    .contains(capability)
        }) {
            return Err(invalid(format!(
                "split child '{}' cannot claim the complete source's capabilities; give focused children their own capabilities",
                child.spec.metadata.id
            )));
        }
        let resolved = resolve_full(&child.spec, &repository)?;
        validate_slices(&resolved.spec)?;
        validate_includes(&child.spec, &repository)?;
        crate::core::composed_assets::resolve_composed_assets(&child.spec, &repository, |id| {
            if let Some(child) = children.iter().find(|child| child.spec.metadata.id == id) {
                return Ok(child.assets.clone());
            }
            Ok(read_source(ctx, id)?.package.assets)
        })?;
        effective.push(resolved.spec.metadata);
    }

    use super::super::load::{DependencyIndexes, DependencyReferences, skill_record_to_metadata};
    let records = super::super::suggest::list_suggestion_skills(ctx)?;
    let references = DependencyReferences::after_publication(ctx, &records, &plan.child_ids())?;
    let mut known = HashSet::new();
    let mut metadata = effective.clone();
    for record in records {
        let stored = skill_record_to_metadata(&record);
        known.extend(stored.provides.iter().cloned());
        if record.is_deprecated
            || children
                .iter()
                .any(|child| child.spec.metadata.id == record.id)
        {
            continue;
        }
        let current = repository
            .get(&record.id)
            .and_then(|spec| {
                let spec = spec.ok_or_else(|| MsError::SkillNotFound(record.id.clone()))?;
                Ok(resolve_full(&spec, &repository)?.spec.metadata)
            })
            .unwrap_or(stored);
        metadata.push(current);
    }
    let indexes = DependencyIndexes::new(metadata, known, references);
    for metadata in effective {
        let (graph, _) =
            super::super::load::build_load_dependency_graph(&metadata.id, &metadata, &indexes)?;
        let dependencies = DependencyResolver::new(&graph).resolve(
            &metadata.id,
            DisclosureLevel::Overview,
            DependencyLoadMode::Auto,
        )?;
        if !dependencies.is_ok() {
            return Err(invalid(format!(
                "split child '{}' has unresolved prerequisites: missing {:?}, cycles {:?}",
                metadata.id, dependencies.missing, dependencies.cycles
            )));
        }
    }
    let roots: Vec<_> = children.iter().map(|child| child.spec.clone()).collect();
    composition_context(ctx, &roots, &repository)
}

fn validate_plan(ctx: &AppContext, plan: &SplitPlan, id: &str) -> Result<()> {
    validate_id(ctx, id)?;
    if plan.format_version != 1 || plan.source_id() != id {
        return Err(invalid(
            "saved split proposal belongs to a different source",
        ));
    }
    let expected = derive_children(&plan.source.package, plan.children.len(), &plan.reason)?;
    if !same(&expected, &plan.children)? {
        return Err(invalid(
            "canonical split proposal was modified; edit its Markdown review drafts instead",
        ));
    }
    for child in &plan.children {
        validate_id(ctx, &child.spec.metadata.id)?;
    }
    Ok(())
}

fn verify_source(ctx: &AppContext, plan: &SplitPlan) -> Result<()> {
    require_active_source(ctx, plan.source_id())?;
    let actual = read_source(ctx, plan.source_id())?;
    let repository = ProposedRepository {
        children: &[],
        existing: DbSkillRepository::with_archive(&ctx.db, &ctx.git),
    };
    let context = composition_context(ctx, &[actual.package.spec.clone()], &repository)?;
    if !same(&actual, &plan.source)? || !same(&context, &plan.context)? {
        return Err(invalid(
            "split source or its composition changed since the proposal was prepared; preserved the review drafts and published packages",
        ));
    }
    Ok(())
}

fn load_or_prepare(
    ctx: &AppContext,
    id: &str,
    count: Option<usize>,
    reason: Option<&str>,
    persist: bool,
) -> Result<SplitPlan> {
    validate_id(ctx, id)?;
    proposal_directory(ctx, persist)?;
    let snapshot = plan_path(ctx, id);
    let plan = if regular_file(&snapshot)? {
        let plan: SplitPlan = serde_json::from_slice(&fs::read(&snapshot)?)?;
        validate_plan(ctx, &plan, id)?;
        plan
    } else {
        require_active_source(ctx, id)?;
        let source = read_source(ctx, id)?;
        let count = count
            .unwrap_or_else(|| super::split_child_count(source.package.spec.sections.len(), 3));
        let reason = reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .unwrap_or("Publish focused children while preserving the original skill")
            .to_owned();
        let children = derive_children(&source.package, count, &reason)?;
        for child in &children {
            require_new_target(ctx, &child.spec.metadata.id)?;
        }
        let repository = ProposedRepository {
            children: &[],
            existing: DbSkillRepository::with_archive(&ctx.db, &ctx.git),
        };
        let context = composition_context(ctx, &[source.package.spec.clone()], &repository)?;
        let plan = SplitPlan {
            format_version: 1,
            source,
            context,
            children,
            reason,
        };
        validate_children(ctx, &plan, &plan.children)?;
        if persist {
            write_new(&snapshot, &serde_json::to_vec_pretty(&plan)?)?;
        }
        plan
    };
    if persist {
        for (child, draft) in plan.children.iter().zip(super::split_draft_paths(
            &ctx.ms_root,
            id,
            plan.children.len(),
        )) {
            // A pre-existing draft from the earlier draft-only workflow is
            // preserved and reconciled against this canonical source on approval.
            if !regular_file(&draft)? {
                write_new(&draft, compile_markdown(&child.spec).as_bytes())?;
            }
        }
    }
    Ok(plan)
}

pub(super) fn prepare(
    ctx: &AppContext,
    id: &str,
    count: usize,
    reason: Option<&str>,
    dry_run: bool,
) -> Result<(Vec<SplitChildDraft>, Vec<PathBuf>)> {
    let _lock = if dry_run {
        None
    } else {
        Some(GlobalLock::acquire(&ctx.ms_root)?)
    };
    let plan = load_or_prepare(ctx, id, Some(count), reason, !dry_run)?;
    verify_source(ctx, &plan)?;
    let children = plan
        .children
        .iter()
        .map(|child| SplitChildDraft {
            id: child.spec.metadata.id.clone(),
            name: child.spec.metadata.name.clone(),
            sections: child
                .spec
                .sections
                .iter()
                .map(|section| section.title.clone())
                .collect(),
        })
        .collect();
    let drafts = super::split_draft_paths(&ctx.ms_root, id, plan.children.len());
    Ok((children, drafts))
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

fn children_were_published(ctx: &AppContext, intent: &SplitIntent) -> Result<bool> {
    let Some(head) = archive_head(ctx)? else {
        if intent.archive_base.is_some() {
            return Err(invalid("archive history changed after split approval"));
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
                "archive history changed after split approval; retry cannot prove the children were never published",
            ));
        }
    }
    let mut history = repository.revwalk()?;
    history.push(head)?;
    if let Some(base) = base {
        history.hide(base)?;
    }
    for revision in history {
        let tree = repository.find_commit(revision?)?.tree()?;
        for child in &intent.reviewed {
            let path = Path::new("skills/by-id").join(&child.spec.metadata.id);
            match tree.get_path(&path) {
                Ok(_) => return Ok(true),
                Err(error) if error.code() == git2::ErrorCode::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(false)
}

fn verify_targets(ctx: &AppContext, intent: &SplitIntent) -> Result<bool> {
    let mut existing = 0;
    for child in &intent.reviewed {
        let id = &child.spec.metadata.id;
        let Some(record) = ctx.db.get_skill(id)? else {
            require_new_target(ctx, id)?;
            continue;
        };
        if record.is_deprecated
            || ctx.db.resolve_alias(id)?.is_some()
            || merge_layer(&record)? != SkillLayer::Project
            || !same(&load_package_for_merge(ctx, &record)?, child)?
        {
            return Err(invalid(format!(
                "split child '{id}' changed after approval; preserved the newer package"
            )));
        }
        existing += 1;
    }
    if existing == intent.reviewed.len() {
        return Ok(true);
    }
    if existing != 0 || intent.completed || children_were_published(ctx, intent)? {
        return Err(invalid(
            "published split children were removed or changed; retry will not recreate them",
        ));
    }
    Ok(false)
}

fn review_plan(ctx: &AppContext, plan: SplitPlan, drafts: &[PathBuf]) -> Result<SplitIntent> {
    let mut reviewed = Vec::with_capacity(plan.children.len());
    let mut draft_hashes = Vec::with_capacity(plan.children.len());
    for (child, draft) in plan.children.iter().zip(drafts) {
        let markdown = if regular_file(draft)? {
            fs::read_to_string(draft)?
        } else {
            compile_markdown(&child.spec)
        };
        let mut package = child.clone();
        package.spec = import_markdown_edits(&child.spec, &markdown)?;
        super::super::edit::reconcile_evidence(&child.spec, &package.spec, &mut package.evidence);
        draft_hashes.push(hash(markdown.as_bytes()));
        reviewed.push(package);
    }
    let context = validate_children(ctx, &plan, &reviewed)?;
    Ok(SplitIntent {
        format_version: 1,
        plan,
        reviewed,
        context,
        draft_hashes,
        archive_base: archive_head(ctx)?,
        completed: false,
    })
}

fn verify_drafts(drafts: &[PathBuf], hashes: &[String]) -> Result<()> {
    if drafts.len() != hashes.len() {
        return Err(invalid("invalid split review fingerprints"));
    }
    for (draft, expected) in drafts.iter().zip(hashes) {
        if !regular_file(draft)? || hash(&fs::read(draft)?) != *expected {
            return Err(invalid(
                "split draft changed after approval; preserved the edits and frozen publication intent",
            ));
        }
    }
    Ok(())
}

pub(super) fn apply(
    ctx: &AppContext,
    id: &str,
    count: Option<usize>,
    reason: Option<&str>,
    dry_run: bool,
) -> Result<ApplyOutcome> {
    validate_id(ctx, id)?;
    let _lock = if dry_run {
        None
    } else {
        Some(super::super::alias::alias_write_lock(ctx)?)
    };
    proposal_directory(ctx, !dry_run)?;
    let journal = plan_path(ctx, id).with_extension("apply.json");
    let saved = regular_file(&journal)?;
    let mut intent = if saved {
        let intent: SplitIntent = serde_json::from_slice(&fs::read(&journal)?)?;
        if intent.format_version != 1 {
            return Err(invalid("invalid split publication intent"));
        }
        validate_plan(ctx, &intent.plan, id)?;
        let drafts = super::split_draft_paths(&ctx.ms_root, id, intent.plan.children.len());
        verify_drafts(&drafts, &intent.draft_hashes)?;
        intent
    } else {
        let plan = load_or_prepare(ctx, id, count, reason, !dry_run)?;
        for child in &plan.children {
            require_new_target(ctx, &child.spec.metadata.id)?;
        }
        verify_source(ctx, &plan)?;
        let drafts = super::split_draft_paths(&ctx.ms_root, id, plan.children.len());
        review_plan(ctx, plan, &drafts)?
    };
    if count.is_some_and(|count| count != intent.plan.children.len()) {
        return Err(invalid(
            "--children must match the saved split proposal's child count",
        ));
    }
    if reason
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .is_some_and(|reason| reason != intent.plan.reason)
    {
        return Err(invalid(
            "a saved split proposal keeps its original reason; edit its review drafts to change child descriptions",
        ));
    }
    verify_source(ctx, &intent.plan)?;
    let context = validate_children(ctx, &intent.plan, &intent.reviewed)?;
    if !same(&context, &intent.context)? {
        return Err(invalid(
            "a reviewed split child's composition changed after approval; preserved the frozen publication intent",
        ));
    }
    let published = saved && verify_targets(ctx, &intent)?;
    let drafts = super::split_draft_paths(&ctx.ms_root, id, intent.plan.children.len());
    let already_applied = intent.completed;
    if !dry_run {
        verify_drafts(&drafts, &intent.draft_hashes)?;
        if !saved {
            atomic_write(&journal, &serde_json::to_vec_pretty(&intent)?)?;
        }
        let publication = (|| -> Result<()> {
            if !published {
                let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
                let packages: Vec<_> = intent
                    .reviewed
                    .iter()
                    .map(|child| {
                        (
                            &child.spec,
                            SkillLayer::Project,
                            Some(&child.evidence),
                            Some(&child.assets),
                        )
                    })
                    .collect();
                tx.write_skill_packages(&packages)?;
            }
            super::super::index::refresh_published_skill(ctx, &intent.plan.child_ids())?;
            intent.completed = true;
            atomic_write(&journal, &serde_json::to_vec_pretty(&intent)?)
        })();
        publication.map_err(|error| MsError::TransactionFailed(format!(
            "split publication is saved for recovery: {error}. Retry prune apply split:{id} --approve to finish the frozen batch"
        )))?;
    }
    Ok(ApplyOutcome {
        action: "split".into(),
        dry_run,
        message: if dry_run {
            format!(
                "Would publish {} focused children and preserve {id}",
                intent.reviewed.len()
            )
        } else if already_applied {
            format!(
                "Split already published: {}; source {id} remains active",
                intent.plan.child_ids().join(", ")
            )
        } else {
            format!(
                "Published {}. Source {id} remains active for existing references",
                intent.plan.child_ids().join(", ")
            )
        },
        drafts,
        warnings: Vec::new(),
        details: Some(serde_json::json!({
            "source_skill_id": id,
            "source_retained": true,
            "skill_ids": intent.plan.child_ids(),
            "published": !dry_run,
            "already_applied": already_applied,
            "companion_files": intent.reviewed.iter().map(|child| child.assets.files.len()).sum::<usize>(),
            "content": dry_run.then(|| intent.reviewed.iter().map(|child| compile_markdown(&child.spec)).collect::<Vec<_>>()),
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::output::OutputFormat;
    use crate::core::{BlockType, SkillBlock, SkillSection};
    use std::sync::Arc;

    fn context() -> (tempfile::TempDir, AppContext) {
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
        let mut source = SkillSpec::new("split-source", "Split Source");
        source.metadata.description = "A broad canonical skill".into();
        for index in 0..6 {
            source.sections.push(SkillSection {
                id: format!("section-{index}"),
                title: format!("Section {index}"),
                blocks: vec![SkillBlock {
                    id: format!("rule-{index}"),
                    block_type: BlockType::Rule,
                    content: format!("Preserve original instruction {index}."),
                }],
            });
        }
        TxManager::new(ctx.db.clone(), ctx.git.clone(), root)
            .unwrap()
            .write_skill(&source)
            .unwrap();
        (directory, ctx)
    }

    fn freeze(ctx: &AppContext) -> SplitIntent {
        let plan = load_or_prepare(ctx, "split-source", Some(2), None, true).unwrap();
        let drafts = super::super::split_draft_paths(&ctx.ms_root, "split-source", 2);
        let intent = review_plan(ctx, plan, &drafts).unwrap();
        atomic_write(
            &plan_path(ctx, "split-source").with_extension("apply.json"),
            &serde_json::to_vec_pretty(&intent).unwrap(),
        )
        .unwrap();
        intent
    }

    fn publish_batch(ctx: &AppContext, intent: &SplitIntent) {
        let children: Vec<_> = intent
            .reviewed
            .iter()
            .map(|child| {
                (
                    &child.spec,
                    SkillLayer::Project,
                    Some(&child.evidence),
                    Some(&child.assets),
                )
            })
            .collect();
        TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skill_packages(&children)
            .unwrap();
    }

    #[test]
    fn split_recovery_resumes_before_or_after_atomic_publication_without_new_generations() {
        for committed in [false, true] {
            let (_directory, ctx) = context();
            let intent = freeze(&ctx);
            if committed {
                publish_batch(&ctx, &intent);
            }
            let outcome = apply(&ctx, "split-source", None, None, false).unwrap();
            assert_eq!(outcome.details.as_ref().unwrap()["published"], true);
            assert_eq!(outcome.details.as_ref().unwrap()["source_retained"], true);
            for child in &intent.reviewed {
                assert!(
                    ctx.git
                        .skill_package_committed(
                            &child.spec,
                            Some(&child.evidence),
                            Some(&child.assets),
                        )
                        .unwrap()
                );
            }
            assert!(
                !ctx.db
                    .get_skill("split-source")
                    .unwrap()
                    .unwrap()
                    .is_deprecated
            );
            let head = archive_head(&ctx).unwrap();
            let repeated = apply(&ctx, "split-source", None, None, false).unwrap();
            assert_eq!(repeated.details.as_ref().unwrap()["already_applied"], true);
            assert_eq!(archive_head(&ctx).unwrap(), head);
        }
    }

    #[test]
    fn split_recovery_never_recreates_children_deleted_before_outer_completion() {
        for remove_all in [false, true] {
            let (_directory, ctx) = context();
            let intent = freeze(&ctx);
            publish_batch(&ctx, &intent);
            let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
            tx.delete_skill_locked("split-source-part-1").unwrap();
            if remove_all {
                tx.delete_skill_locked("split-source-part-2").unwrap();
            }
            let error = apply(&ctx, "split-source", None, None, false).unwrap_err();
            assert!(error.to_string().contains("removed"));
            assert!(ctx.db.get_skill("split-source-part-1").unwrap().is_none());
            assert!(
                ctx.git
                    .read_committed_skill("split-source-part-1")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                ctx.db.get_skill("split-source-part-2").unwrap().is_none(),
                remove_all
            );
            assert!(
                !ctx.db
                    .get_skill("split-source")
                    .unwrap()
                    .unwrap()
                    .is_deprecated
            );
        }
    }

    #[test]
    fn split_recovery_preserves_later_child_and_review_edits() {
        for edit_draft in [false, true] {
            let (_directory, ctx) = context();
            let intent = freeze(&ctx);
            if edit_draft {
                let draft =
                    super::super::split_draft_paths(&ctx.ms_root, "split-source", 2).remove(0);
                let reviewed = fs::read_to_string(&draft)
                    .unwrap()
                    .replace("original instruction", "later reviewed instruction");
                fs::write(&draft, &reviewed).unwrap();
                let error = apply(&ctx, "split-source", None, None, false).unwrap_err();
                assert!(error.to_string().contains("draft changed after approval"));
                assert_eq!(fs::read_to_string(draft).unwrap(), reviewed);
                assert!(ctx.db.get_skill("split-source-part-1").unwrap().is_none());
            } else {
                publish_batch(&ctx, &intent);
                let mut edited = intent.reviewed[0].spec.clone();
                edited.metadata.description = "A later child revision".into();
                TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                    .unwrap()
                    .write_skill(&edited)
                    .unwrap();
                let error = apply(&ctx, "split-source", None, None, false).unwrap_err();
                assert!(error.to_string().contains("changed after approval"));
                assert_eq!(
                    ctx.git
                        .read_committed_skill("split-source-part-1")
                        .unwrap()
                        .unwrap()
                        .metadata
                        .description,
                    "A later child revision"
                );
            }
        }
    }

    #[test]
    fn split_freezes_inherited_context_and_blocks_parent_edits_before_any_child_is_published() {
        let (_directory, ctx) = context();
        let mut parent = SkillSpec::new("split-parent", "Split Parent");
        parent.metadata.description = "Inherited context".into();
        parent.sections = vec![SkillSection {
            id: "context".into(),
            title: "Context".into(),
            blocks: vec![SkillBlock {
                id: "parent-context".into(),
                block_type: BlockType::Text,
                content: "Original inherited context.".into(),
            }],
        }];
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        tx.write_skill(&parent).unwrap();
        let mut source = ctx
            .git
            .read_committed_skill("split-source")
            .unwrap()
            .unwrap();
        source.extends = Some("split-parent".into());
        tx.write_skill(&source).unwrap();
        freeze(&ctx);
        parent.sections[0].blocks[0].content = "New inherited context after review.".into();
        tx.write_skill(&parent).unwrap();
        let error = apply(&ctx, "split-source", None, None, false).unwrap_err();
        assert!(error.to_string().contains("composition changed since"));
        assert!(ctx.db.get_skill("split-source-part-1").unwrap().is_none());
        assert!(ctx.db.get_skill("split-source-part-2").unwrap().is_none());
        assert_eq!(
            ctx.git
                .read_committed_skill("split-parent")
                .unwrap()
                .unwrap()
                .sections[0]
                .blocks[0]
                .content,
            "New inherited context after review."
        );
    }

    #[test]
    fn split_detects_alias_swaps_even_when_the_composed_package_set_is_unchanged() {
        use crate::core::skill::{IncludePosition, IncludeTarget, SkillInclude};

        for reviewed_only in [false, true] {
            let (_directory, ctx) = context();
            let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
            for (id, block_type, content) in [
                (
                    "base-rules",
                    BlockType::Rule,
                    "Inherited rule that must remain present.",
                ),
                (
                    "extra-context",
                    BlockType::Text,
                    "Included background context.",
                ),
            ] {
                let mut spec = SkillSpec::new(id, id);
                spec.metadata.description = content.into();
                spec.sections = vec![SkillSection {
                    id: id.into(),
                    title: id.into(),
                    blocks: vec![SkillBlock {
                        id: id.into(),
                        block_type,
                        content: content.into(),
                    }],
                }];
                tx.write_skill(&spec).unwrap();
            }
            let created_at = chrono::Utc::now().to_rfc3339();
            ctx.db
                .upsert_alias("parent-choice", "base-rules", "manual", &created_at)
                .unwrap();
            ctx.db
                .upsert_alias("include-choice", "extra-context", "manual", &created_at)
                .unwrap();
            let include = SkillInclude {
                skill: "include-choice".into(),
                id_namespace: None,
                into: IncludeTarget::Context,
                prefix: None,
                sections: None,
                position: IncludePosition::Append,
            };
            if reviewed_only {
                let plan = load_or_prepare(&ctx, "split-source", Some(2), None, true).unwrap();
                let drafts = super::super::split_draft_paths(&ctx.ms_root, "split-source", 2);
                let mut reviewed = plan.children[0].spec.clone();
                reviewed.extends = Some("parent-choice".into());
                reviewed.includes = vec![include];
                fs::write(&drafts[0], compile_markdown(&reviewed)).unwrap();
                let intent = review_plan(&ctx, plan, &drafts).unwrap();
                atomic_write(
                    &plan_path(&ctx, "split-source").with_extension("apply.json"),
                    &serde_json::to_vec_pretty(&intent).unwrap(),
                )
                .unwrap();
            } else {
                let mut source = ctx
                    .git
                    .read_committed_skill("split-source")
                    .unwrap()
                    .unwrap();
                source.extends = Some("parent-choice".into());
                source.includes = vec![include];
                tx.write_skill(&source).unwrap();
                freeze(&ctx);
            }
            ctx.db
                .upsert_alias("parent-choice", "extra-context", "manual", &created_at)
                .unwrap();
            ctx.db
                .upsert_alias("include-choice", "base-rules", "manual", &created_at)
                .unwrap();
            let error = apply(&ctx, "split-source", None, None, false).unwrap_err();
            assert!(error.to_string().contains("composition changed"), "{error}");
            assert!(ctx.db.get_skill("split-source-part-1").unwrap().is_none());
            assert!(ctx.db.get_skill("split-source-part-2").unwrap().is_none());
        }
    }
}
