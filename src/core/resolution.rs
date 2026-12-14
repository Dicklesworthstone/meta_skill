//! Skill inheritance and composition resolution
//!
//! Implements single-inheritance resolution for skills using the `extends` field,
//! and composition via the `includes` field. Handles cycle detection, section
//! merging, and inheritance/composition chain tracking.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::core::skill::{
    BlockType, IncludePosition, IncludeTarget, SkillBlock, SkillInclude, SkillSection, SkillSpec,
};
use crate::error::{MsError, Result};

/// Maximum inheritance depth before warning
pub const MAX_INHERITANCE_DEPTH: usize = 5;

/// An indexed reference after aliases and deprecated replacements are resolved.
#[derive(Debug, Clone)]
pub struct ResolvedSkillReference {
    /// The record to load. Active direct IDs always take priority over aliases.
    pub skill: crate::storage::sqlite::SkillRecord,
    /// Requested reference, intermediate aliases, and the final skill ID.
    pub chain: Vec<String>,
    /// Deprecations encountered along the chain, including the replacement ID.
    pub warnings: Vec<String>,
}

/// Resolve an exact skill reference without fuzzy matching or dropping errors.
///
/// A retired skill's replacement takes precedence over its preserved record.
/// Active direct IDs remain authoritative if an older database contains an
/// alias collision. Unknown initial references return None; broken or cyclic
/// alias chains are errors so callers cannot silently load unrelated content.
pub fn resolve_skill_reference(
    db: &crate::storage::Database,
    reference: &str,
) -> Result<Option<ResolvedSkillReference>> {
    let mut current = reference.to_string();
    let mut seen = HashSet::new();
    let mut chain = Vec::new();
    let mut deprecations: Vec<(String, String)> = Vec::new();

    loop {
        chain.push(current.clone());
        if !seen.insert(current.clone()) {
            return Err(MsError::ValidationFailed(format!(
                "cyclic skill alias chain: {}",
                chain.join(" -> ")
            )));
        }
        let skill = db.get_skill(&current)?;
        let deprecated = skill.as_ref().is_some_and(|skill| skill.is_deprecated);
        if let Some(skill) = skill.as_ref().filter(|skill| skill.is_deprecated) {
            let mut warning = format!("Skill '{}' is deprecated", skill.id);
            if let Some(reason) = skill
                .deprecation_reason
                .as_deref()
                .filter(|reason| !reason.trim().is_empty())
            {
                warning.push_str(&format!(": {reason}"));
            }
            deprecations.push((current.clone(), warning));
        }
        let alias = if skill.is_some() && !deprecated {
            None
        } else {
            db.resolve_alias(&current)?
        };
        if let Some(alias) = alias {
            if alias.alias_type == "deprecated" && !deprecated {
                deprecations.push((current.clone(), format!("Alias '{current}' is deprecated")));
            }
            current = alias.canonical_id;
            continue;
        }
        if let Some(skill) = skill {
            if skill.content_hash == "pending" || skill.source_path == "pending" {
                return Err(MsError::ValidationFailed(format!(
                    "skill '{}' has not finished indexing; run ms index before loading it",
                    skill.id
                )));
            }
            let warnings = deprecations
                .into_iter()
                .map(|(id, warning)| {
                    if id == skill.id {
                        warning
                    } else {
                        format!("{warning}; using replacement '{}'", skill.id)
                    }
                })
                .collect();
            return Ok(Some(ResolvedSkillReference {
                skill,
                chain,
                warnings,
            }));
        }
        if chain.len() == 1 {
            return Ok(None);
        }
        return Err(MsError::ValidationFailed(format!(
            "dangling skill alias chain: {} (target '{}' is not indexed)",
            chain.join(" -> "),
            current
        )));
    }
}

/// Validate a user-created alias and return its active canonical destination.
///
/// Callers must hold the global writer lock through validation and insertion.
/// Retirement transactions intentionally create aliases for deprecated IDs.
/// Existing retirement mappings can be repaired, but new aliases cannot
/// shadow skill IDs. Callers must preserve their deprecated alias type.
pub fn validate_skill_alias(
    db: &crate::storage::Database,
    alias: &str,
    target: &str,
) -> Result<ResolvedSkillReference> {
    if alias.trim().is_empty() || alias != alias.trim() || alias.chars().any(char::is_control) {
        return Err(MsError::ValidationFailed(
            "alias must be non-empty without surrounding whitespace or control characters".into(),
        ));
    }
    if alias == target {
        return Err(MsError::ValidationFailed(
            "a skill alias cannot point to itself".into(),
        ));
    }
    if let Some(skill) = db.get_skill(alias)? {
        let existing_retirement = skill.is_deprecated
            && db
                .resolve_alias(alias)?
                .is_some_and(|mapping| mapping.alias_type == "deprecated");
        if !existing_retirement {
            return Err(MsError::ValidationFailed(format!(
                "alias '{alias}' conflicts with an existing skill ID"
            )));
        }
    }
    let resolved = resolve_skill_reference(db, target)?
        .ok_or_else(|| MsError::SkillNotFound(format!("alias target '{target}' is not indexed")))?;
    if resolved.skill.is_deprecated {
        return Err(MsError::ValidationFailed(format!(
            "alias target '{}' is deprecated without an active replacement",
            resolved.skill.id
        )));
    }
    Ok(resolved)
}

/// A repository lookup with an explicit canonical identity and redirect history.
#[derive(Debug, Clone)]
pub struct RepositorySkillReference {
    pub canonical_id: String,
    pub spec: SkillSpec,
    pub chain: Vec<String>,
    pub warnings: Vec<String>,
}

impl RepositorySkillReference {
    fn from_spec(reference: &str, spec: SkillSpec) -> Self {
        let canonical_id = spec.metadata.id.clone();
        let mut chain = vec![reference.to_string()];
        if reference != canonical_id {
            chain.push(canonical_id.clone());
        }
        Self {
            canonical_id,
            spec,
            chain,
            warnings: Vec::new(),
        }
    }

    fn diagnostic(&self, reference: &str) -> Option<ResolutionWarning> {
        (reference != self.canonical_id || self.chain.len() > 1 || !self.warnings.is_empty()).then(
            || ResolutionWarning::ReferenceResolved {
                reference: reference.to_string(),
                canonical_id: self.canonical_id.clone(),
                chain: self.chain.clone(),
                messages: self.warnings.clone(),
            },
        )
    }
}

/// A trait for resolving exact skill references during inheritance and composition.
pub trait SkillRepository {
    /// Get a skill spec by an exact ID or a repository-supported alias.
    fn get(&self, skill_id: &str) -> Result<Option<SkillSpec>>;

    /// Resolve identity before cycle checks, provenance, and source-local links.
    /// Repositories without aliases retain their existing `get` implementation.
    fn resolve_reference(&self, reference: &str) -> Result<Option<RepositorySkillReference>> {
        Ok(self
            .get(reference)?
            .map(|spec| RepositorySkillReference::from_spec(reference, spec)))
    }
}

/// A `SkillRepository` backed by a Git archive.
///
/// Loads skills from the Git archive's `skill.spec.json` files.
pub struct GitSkillRepository<'a> {
    git: &'a crate::storage::GitArchive,
}

impl<'a> GitSkillRepository<'a> {
    /// Create a new repository backed by a Git archive.
    pub const fn new(git: &'a crate::storage::GitArchive) -> Self {
        Self { git }
    }
}

impl<'a> SkillRepository for GitSkillRepository<'a> {
    fn get(&self, skill_id: &str) -> Result<Option<SkillSpec>> {
        let spec = self.git.read_committed_skill(skill_id)?;
        if let Some(spec) = &spec {
            super::validation::validate_conditional_blocks(spec)?;
        }
        Ok(spec)
    }
}

/// A `SkillRepository` backed by the SQLite database.
///
/// Resolves indexed skills from committed canonical specs when available.
/// Database-only records fall back to their markdown bodies and stored metadata.
pub struct DbSkillRepository<'a> {
    db: &'a crate::storage::Database,
    archive: Option<&'a crate::storage::GitArchive>,
}

impl<'a> DbSkillRepository<'a> {
    /// Create a new repository backed by the database.
    pub const fn new(db: &'a crate::storage::Database) -> Self {
        Self { db, archive: None }
    }

    /// Resolve indexed skills from the archive's committed canonical payload.
    pub const fn with_archive(
        db: &'a crate::storage::Database,
        archive: &'a crate::storage::GitArchive,
    ) -> Self {
        Self {
            db,
            archive: Some(archive),
        }
    }

    /// Cache identity includes canonical block types even for legacy indexed rows.
    pub fn content_hash(&self, skill_id: &str) -> Result<Option<String>> {
        self.get(skill_id)?
            .map(|spec| crate::storage::tx::compute_content_hash(&spec))
            .transpose()
    }
}

impl<'a> DbSkillRepository<'a> {
    pub(crate) fn load_indexed_spec(
        &self,
        record: crate::storage::sqlite::SkillRecord,
    ) -> Result<SkillSpec> {
        let skill_id = record.id.clone();
        if record.content_hash == "pending" || record.source_path == "pending" {
            return Err(MsError::ValidationFailed(format!(
                "skill '{skill_id}' has not finished indexing; run ms index before loading it"
            )));
        }
        if let Some(archive) = self.archive {
            if let Some(spec) = archive.read_committed_skill(&skill_id)? {
                if spec.metadata.id != skill_id || spec.format_version != SkillSpec::FORMAT_VERSION
                {
                    return Err(MsError::ValidationFailed(format!(
                        "invalid committed canonical spec for '{skill_id}'; run ms index to repair it"
                    )));
                }
                if !crate::storage::tx::committed_hash_matches(&spec, &record.content_hash)? {
                    return Err(MsError::ValidationFailed(format!(
                        "committed canonical spec for '{skill_id}' does not match the index; run ms index to reconcile it"
                    )));
                }
                let indexed_metadata: crate::core::SkillMetadata =
                    serde_json::from_str(&record.metadata_json)?;
                if serde_json::to_value(&indexed_metadata)? != serde_json::to_value(&spec.metadata)?
                {
                    return Err(MsError::ValidationFailed(format!(
                        "indexed metadata for '{skill_id}' does not match its committed spec; run ms index to reconcile it"
                    )));
                }
                super::validation::validate_conditional_blocks(&spec)?;
                return Ok(spec);
            }
            if archive.skill_exists(&skill_id) {
                return Err(MsError::ValidationFailed(format!(
                    "canonical spec for '{skill_id}' has not been committed; run ms index before loading it"
                )));
            }
        }
        let mut spec = crate::core::spec_lens::parse_markdown(&record.body)?;
        // Preserve database-only integrations without overlaying pending database
        // metadata on the archive's committed payload.
        let mut metadata =
            serde_json::from_str::<crate::core::SkillMetadata>(&record.metadata_json)
                .unwrap_or_else(|_| spec.metadata.clone());
        metadata.id = record.id;
        metadata.name = record.name;
        metadata.description = record.description;
        metadata.version = record
            .version
            .unwrap_or_else(|| spec.metadata.version.clone());
        metadata.author = record.author.or_else(|| spec.metadata.author.clone());
        spec.metadata = metadata;
        super::validation::validate_conditional_blocks(&spec)?;
        Ok(spec)
    }
}

impl<'a> SkillRepository for DbSkillRepository<'a> {
    fn get(&self, skill_id: &str) -> Result<Option<SkillSpec>> {
        Ok(self
            .resolve_reference(skill_id)?
            .map(|reference| reference.spec))
    }

    fn resolve_reference(&self, reference: &str) -> Result<Option<RepositorySkillReference>> {
        let Some(resolved) = resolve_skill_reference(self.db, reference)? else {
            return Ok(None);
        };
        let canonical_id = resolved.skill.id.clone();
        let spec = self.load_indexed_spec(resolved.skill)?;
        Ok(Some(RepositorySkillReference {
            canonical_id,
            spec,
            chain: resolved.chain,
            warnings: resolved.warnings,
        }))
    }
}

/// A resolved skill with inheritance and composition applied
#[derive(Debug, Clone)]
pub struct ResolvedSkillSpec {
    /// The final resolved spec
    pub spec: SkillSpec,
    /// Chain of canonical skill IDs from root to this skill (oldest first).
    pub inheritance_chain: Vec<String>,
    /// Canonical skill IDs that were included (composed) into this skill.
    pub included_from: Vec<String>,
    /// Warnings encountered during resolution
    pub warnings: Vec<ResolutionWarning>,
}

/// Warnings that can occur during resolution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ResolutionWarning {
    /// Inheritance depth exceeds recommended maximum
    DeepInheritance { depth: usize, chain: Vec<String> },
    /// Section in child shadows parent section completely
    SectionShadowed {
        section_id: String,
        parent_id: String,
    },
    /// Many skills are being included into the same target section
    ManyIncludes {
        target: IncludeTarget,
        count: usize,
        sources: Vec<String>,
    },
    /// An included skill was not found
    IncludedSkillNotFound {
        skill_id: String,
        included_by: String,
    },
    /// A source reference resolved through aliases or carried a deprecation warning.
    ReferenceResolved {
        reference: String,
        canonical_id: String,
        chain: Vec<String>,
        messages: Vec<String>,
    },
}

/// Result of cycle detection
#[derive(Debug, Clone)]
pub enum CycleDetectionResult {
    /// No cycle found
    NoCycle,
    /// Cycle detected, contains the cycle path
    CycleFound(Vec<String>),
}

/// Resolve a repository reference once and reject inconsistent identities before
/// they can bypass cycle checks or disconnect source-local prerequisites.
fn resolve_repository_reference<R: SkillRepository + ?Sized>(
    repository: &R,
    reference: &str,
) -> Result<Option<RepositorySkillReference>> {
    let resolved = repository.resolve_reference(reference)?;
    if let Some(resolved) = &resolved
        && (resolved.canonical_id.is_empty() || resolved.canonical_id != resolved.spec.metadata.id)
    {
        return Err(MsError::ValidationFailed(format!(
            "repository reference '{reference}' has inconsistent canonical identity '{}' for skill '{}'",
            resolved.canonical_id, resolved.spec.metadata.id
        )));
    }
    Ok(resolved)
}

/// Detect if there's a cycle in the inheritance chain starting from a skill.
/// Only checks the `extends` chain (single inheritance).
pub fn detect_inheritance_cycle<R: SkillRepository + ?Sized>(
    skill_id: &str,
    repository: &R,
) -> Result<CycleDetectionResult> {
    let mut visited = HashMap::new();
    let mut chain = Vec::new();
    let mut reference = skill_id.to_string();

    loop {
        let Some(resolved) = resolve_repository_reference(repository, &reference)? else {
            return Ok(CycleDetectionResult::NoCycle);
        };
        let canonical_id = resolved.canonical_id;
        if let Some(&start) = visited.get(&canonical_id) {
            let mut cycle = chain[start..].to_vec();
            cycle.push(canonical_id);
            return Ok(CycleDetectionResult::CycleFound(cycle));
        }
        visited.insert(canonical_id.clone(), chain.len());
        chain.push(canonical_id);
        let Some(parent) = resolved.spec.extends else {
            return Ok(CycleDetectionResult::NoCycle);
        };
        reference = parent;
    }
}

/// Detect cycles from a supplied root, including unsaved changes to that root.
/// The repository may still contain an older root spec, or no root at all.
fn detect_full_cycle_from_spec<R: SkillRepository + ?Sized>(
    skill: &SkillSpec,
    repository: &R,
) -> Result<CycleDetectionResult> {
    fn visit<R: SkillRepository + ?Sized>(
        skill: &SkillSpec,
        root_id: &str,
        repo: &R,
        visited: &mut HashSet<String>,
        path: &mut Vec<String>,
    ) -> Result<Option<Vec<String>>> {
        let id = &skill.metadata.id;
        if let Some(start) = path.iter().position(|previous| previous == id) {
            let mut cycle = path[start..].to_vec();
            cycle.push(id.clone());
            return Ok(Some(cycle));
        }
        if !visited.insert(id.clone()) {
            return Ok(None);
        }
        path.push(id.clone());

        for reference in skill
            .extends
            .iter()
            .chain(skill.includes.iter().map(|include| &include.skill))
        {
            // A supplied root is authoritative even before it is indexed.
            if reference == root_id {
                let mut cycle = path.clone();
                cycle.push(root_id.to_string());
                return Ok(Some(cycle));
            }
            if let Some(resolved) = resolve_repository_reference(repo, reference)?
                && let Some(cycle) = visit(&resolved.spec, root_id, repo, visited, path)?
            {
                return Ok(Some(cycle));
            }
        }
        path.pop();
        Ok(None)
    }

    match visit(
        skill,
        &skill.metadata.id,
        repository,
        &mut HashSet::new(),
        &mut Vec::new(),
    )? {
        Some(cycle) => Ok(CycleDetectionResult::CycleFound(cycle)),
        None => Ok(CycleDetectionResult::NoCycle),
    }
}

/// Detect if there's a cycle involving both extends and includes.
/// Canonical identities, rather than alias spellings, identify graph nodes.
pub fn detect_full_cycle<R: SkillRepository + ?Sized>(
    skill_id: &str,
    repository: &R,
) -> Result<CycleDetectionResult> {
    let Some(resolved) = resolve_repository_reference(repository, skill_id)? else {
        return Ok(CycleDetectionResult::NoCycle);
    };
    detect_full_cycle_from_spec(&resolved.spec, repository)
}

/// Resolve a skill's inheritance, applying the parent's fully composed content.
/// The current skill's own includes remain pending for `resolve_full`.
pub fn resolve_extends<R: SkillRepository + ?Sized>(
    skill: &SkillSpec,
    repository: &R,
) -> Result<ResolvedSkillSpec> {
    validate_unique_block_ids(skill)?;
    let mut warnings = Vec::new();

    // Base case: no extends
    if !skill.has_parent() {
        return Ok(ResolvedSkillSpec {
            spec: skill.clone(),
            inheritance_chain: vec![skill.metadata.id.clone()],
            included_from: Vec::new(),
            warnings,
        });
    }
    let Some(parent_id) = &skill.extends else {
        unreachable!("checked has_parent");
    };

    // Parents contribute their includes too. Check the supplied root's full
    // graph before following either kind of edge through a canonical alias.
    match detect_full_cycle_from_spec(skill, repository)? {
        CycleDetectionResult::NoCycle => {}
        CycleDetectionResult::CycleFound(cycle) => {
            return Err(MsError::CyclicInheritance {
                skill_id: skill.metadata.id.clone(),
                cycle,
            });
        }
    }

    // Preserve the requested spelling in diagnostics while composing the
    // canonical parent's current content and metadata.
    let parent = resolve_repository_reference(repository, parent_id)?.ok_or_else(|| {
        MsError::ParentSkillNotFound {
            parent_id: parent_id.clone(),
            child_id: skill.metadata.id.clone(),
        }
    })?;
    warnings.extend(parent.diagnostic(parent_id));

    // A complete load inherits the parent's effective content, including its
    // includes. Resolve those before applying the child's replacement flags.
    let resolved_parent = resolve_full(&parent.spec, repository)?;

    // Check inheritance depth
    let depth = resolved_parent.inheritance_chain.len() + 1;
    if depth > MAX_INHERITANCE_DEPTH {
        let mut chain = resolved_parent.inheritance_chain.clone();
        chain.push(skill.metadata.id.clone());
        warnings.push(ResolutionWarning::DeepInheritance { depth, chain });
    }

    // Merge child onto parent
    let merged_spec = merge_skills(&resolved_parent.spec, skill);

    // Build inheritance chain
    let mut inheritance_chain = resolved_parent.inheritance_chain;
    inheritance_chain.push(skill.metadata.id.clone());

    // Collect all warnings
    warnings.extend(resolved_parent.warnings);

    Ok(ResolvedSkillSpec {
        spec: merged_spec,
        inheritance_chain,
        included_from: resolved_parent.included_from,
        warnings,
    })
}

/// Merge a child skill onto a parent, applying inheritance rules
fn merge_skills(parent: &SkillSpec, child: &SkillSpec) -> SkillSpec {
    let mut result = parent.clone();

    // Replacement flags apply to all parent blocks of that type, once. Doing
    // this inside the child loop would discard every child block but the last.
    for section in &mut result.sections {
        section
            .blocks
            .retain(|block| !replaces_block_type(child, &block.block_type));
    }

    // Root/child IDs remain addressable by overlays and contracts. Disambiguate
    // inherited IDs before appending either skill's blocks, and rewrite the
    // parent's internal prerequisites to the same IDs.
    let child_ids = child
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .map(|block| block.id.clone())
        .collect();
    let replacements = collision_replacements(
        result.sections.iter().flat_map(|section| &section.blocks),
        &child_ids,
        &parent.metadata.id,
    );
    for block in result
        .sections
        .iter_mut()
        .flat_map(|section| &mut section.blocks)
    {
        remap_block(block, &replacements);
    }

    // Always replace these from child
    result.metadata.id = child.metadata.id.clone();
    result.format_version = child.format_version.clone();

    // Replace metadata if child provides it
    if !child.metadata.name.is_empty() {
        result.metadata.name = child.metadata.name.clone();
    }
    if !child.metadata.description.is_empty() {
        result.metadata.description = child.metadata.description.clone();
    }
    if !child.metadata.version.is_empty() {
        result.metadata.version = child.metadata.version.clone();
    }
    if !child.metadata.tags.is_empty() {
        result.metadata.tags = child.metadata.tags.clone();
    }
    if child.metadata.author.is_some() {
        result.metadata.author = child.metadata.author.clone();
    }
    if child.metadata.license.is_some() {
        result.metadata.license = child.metadata.license.clone();
    }
    if !child.metadata.requires.is_empty() {
        result.metadata.requires = child.metadata.requires.clone();
    }
    if !child.metadata.provides.is_empty() {
        result.metadata.provides = child.metadata.provides.clone();
    }
    if !child.metadata.platforms.is_empty() {
        result.metadata.platforms = child.metadata.platforms.clone();
    }
    if !child.metadata.context.is_empty() {
        result.metadata.context = child.metadata.context.clone();
    }

    // Clear extends from result (it's now resolved)
    result.extends = None;
    result.replace_rules = false;
    result.replace_examples = false;
    result.replace_pitfalls = false;
    result.replace_checklist = false;

    // The parent's includes were applied before replacement. Only the child's
    // own includes remain pending, including for callers that resolve in stages.
    result.includes.clone_from(&child.includes);

    // Merge sections based on replace_* flags
    merge_sections(&mut result.sections, &child.sections);

    result
}

/// Preserve existing identities while assigning deterministic IDs to incoming
/// collisions. Reserve every original incoming ID before choosing replacements
/// so generated names cannot steal another source block's identity.
pub(crate) fn collision_replacements<'a>(
    blocks: impl Iterator<Item = &'a SkillBlock>,
    occupied: &HashSet<String>,
    source_id: &str,
) -> HashMap<String, String> {
    let blocks: Vec<_> = blocks.collect();
    let mut reserved = occupied.clone();
    reserved.extend(blocks.iter().map(|block| block.id.clone()));
    let mut replacements = HashMap::new();
    // Skill IDs in the archive are path components, but in-memory callers may
    // supply other names. Keep generated IDs safe in requires directives too.
    let scope = if source_id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        source_id.to_string()
    } else {
        hex::encode(source_id.as_bytes())
    };
    for block in blocks {
        if !occupied.contains(&block.id) || replacements.contains_key(&block.id) {
            continue;
        }
        // A suffix preserves policy-/invariant- prefixes used by the slicer.
        let base = format!("{}--from-{scope}", block.id);
        let mut candidate = base.clone();
        let mut occurrence = 2usize;
        while !reserved.insert(candidate.clone()) {
            candidate = format!("{base}-{occurrence}");
            occurrence += 1;
        }
        replacements.insert(block.id.clone(), candidate);
    }
    replacements
}

/// Remap IDs and only real prerequisite directives, leaving fenced examples
/// untouched. Rebuild a guarded block without moving its content outside the
/// conditional scope.
pub(crate) fn remap_block(block: &mut SkillBlock, replacements: &HashMap<String, String>) {
    if let Some(id) = replacements.get(&block.id) {
        block.id.clone_from(id);
    }
    remap_prerequisites(block, replacements);
}

fn remap_prerequisites(block: &mut SkillBlock, replacements: &HashMap<String, String>) {
    let (content, condition, mut requires) =
        super::slicing::extract_block_directives(&block.content);
    let mut changed = false;
    for required in &mut requires {
        if let Some(id) = replacements.get(required) {
            if id.as_str() != required.as_str() {
                required.clone_from(id);
                changed = true;
            }
        }
    }
    if changed {
        let body = format!("::: requires {} :::\n{content}", requires.join(", "));
        block.content = if let Some(condition) = condition {
            format!("::: if {} :::\n{body}\n::: endif :::", condition.expr)
        } else {
            body
        };
    }
}

/// Merge child sections into parent sections
fn merge_sections(parent_sections: &mut Vec<SkillSection>, child_sections: &[SkillSection]) {
    // Build a map of parent sections by ID for efficient lookup
    let mut parent_map: HashMap<String, usize> = parent_sections
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id.clone(), i))
        .collect();

    for child_section in child_sections {
        if let Some(&parent_idx) = parent_map.get(&child_section.id) {
            // Section exists in parent - merge blocks
            let parent_section = &mut parent_sections[parent_idx];
            merge_blocks(&mut parent_section.blocks, &child_section.blocks);
            // Update title if child provides one
            if !child_section.title.is_empty() {
                parent_section.title = child_section.title.clone();
            }
        } else {
            // New section from child - add it
            parent_sections.push(child_section.clone());
            parent_map.insert(child_section.id.clone(), parent_sections.len() - 1);
        }
    }
}

const fn replaces_block_type(child: &SkillSpec, block_type: &BlockType) -> bool {
    match block_type {
        BlockType::Rule => child.replace_rules,
        BlockType::Code => child.replace_examples,
        BlockType::Pitfall => child.replace_pitfalls,
        BlockType::Checklist => child.replace_checklist,
        BlockType::Text | BlockType::Command => false,
    }
}

/// Merge child blocks into the remaining parent blocks in stable type order.
fn merge_blocks(parent_blocks: &mut Vec<SkillBlock>, child_blocks: &[SkillBlock]) {
    // Group parent blocks by type for replacement logic
    let mut blocks_by_type: HashMap<BlockType, Vec<SkillBlock>> = HashMap::new();
    for block in parent_blocks.drain(..) {
        blocks_by_type
            .entry(block.block_type.clone())
            .or_default()
            .push(block);
    }

    // Process child blocks
    for child_block in child_blocks {
        blocks_by_type
            .entry(child_block.block_type.clone())
            .or_default()
            .push(child_block.clone());
    }

    // Rebuild parent_blocks maintaining a reasonable order
    let type_order = [
        BlockType::Text,
        BlockType::Rule,
        BlockType::Code,
        BlockType::Command,
        BlockType::Pitfall,
        BlockType::Checklist,
    ];

    for block_type in &type_order {
        if let Some(blocks) = blocks_by_type.remove(block_type) {
            parent_blocks.extend(blocks);
        }
    }

    // Add any remaining block types not in our order list
    for (_, blocks) in blocks_by_type {
        parent_blocks.extend(blocks);
    }
}

// =============================================================================
// INCLUDES RESOLUTION
// =============================================================================

/// Resolve a skill fully, applying both inheritance and includes.
///
/// Resolution order:
/// 1. Resolve inheritance chain (extends)
/// 2. Apply includes from other skills
/// 3. Clear includes from the resolved spec
pub fn resolve_full<R: SkillRepository + ?Sized>(
    skill: &SkillSpec,
    repository: &R,
) -> Result<ResolvedSkillSpec> {
    super::validation::validate_conditional_blocks(skill)?;
    // Check the complete graph before resolving a parent's includes. Otherwise
    // an includes/extends cycle could recurse before inheritance detects it.
    match detect_full_cycle_from_spec(skill, repository)? {
        CycleDetectionResult::NoCycle => {}
        CycleDetectionResult::CycleFound(cycle) => {
            return Err(MsError::CyclicInheritance {
                skill_id: skill.metadata.id.clone(),
                cycle,
            });
        }
    }

    let mut resolved = resolve_extends(skill, repository)?;

    // Apply includes
    if resolved.spec.has_includes() {
        resolve_includes(&mut resolved, repository)?;

        // Check for conflicts
        check_include_conflicts(skill, &mut resolved.warnings);

        // Clear includes from resolved spec (they're now applied)
        resolved.spec.includes = Vec::new();
    }

    super::validation::validate_conditional_blocks(&resolved.spec)?;
    validate_unique_block_ids(&resolved.spec)?;
    Ok(resolved)
}

/// Slices use block IDs globally, including in prerequisite directives. Section
/// local duplicates cannot be disambiguated safely and would lose packed content.
fn validate_unique_block_ids(skill: &SkillSpec) -> Result<()> {
    let mut sections_by_id = HashMap::new();
    for section in &skill.sections {
        for block in &section.blocks {
            if let Some(previous_section) = sections_by_id.insert(&block.id, &section.id) {
                return Err(MsError::ValidationFailed(format!(
                    "Skill '{}' has duplicate block ID '{}' in sections '{}' and '{}'; block IDs must be unique across the skill so packed content and prerequisites remain unambiguous",
                    skill.metadata.id, block.id, previous_section, section.id
                )));
            }
        }
    }
    Ok(())
}

/// Identity of each projection of an included source. Separate projections may
/// supply prerequisites for one another, but repeated copies keep local links.
struct IncludeProjection {
    source_skill: String,
    source_ids: HashSet<String>,
    block_ids: HashMap<String, String>,
}

/// Apply includes to a resolved skill spec.
fn resolve_includes<R: SkillRepository + ?Sized>(
    resolved: &mut ResolvedSkillSpec,
    repository: &R,
) -> Result<()> {
    let mut projections = Vec::new();
    // Process includes in order
    for include in &resolved.spec.includes.clone() {
        // Get the included skill
        let included_skill = match resolve_repository_reference(repository, &include.skill)? {
            Some(skill) => skill,
            None => {
                resolved
                    .warnings
                    .push(ResolutionWarning::IncludedSkillNotFound {
                        skill_id: include.skill.clone(),
                        included_by: resolved.spec.metadata.id.clone(),
                    });
                continue;
            }
        };

        resolved
            .warnings
            .extend(included_skill.diagnostic(&include.skill));

        // Resolve the canonical included skill first (recursively).
        let resolved_included = resolve_full(&included_skill.spec, repository)?;

        // Apply the include
        projections.push(apply_include(
            &mut resolved.spec,
            &resolved_included.spec,
            include,
        ));

        // Attribution follows the actual source. The optional ID namespace
        // preserves collision suffixes when transport canonicalizes an alias.
        resolved.included_from.push(included_skill.canonical_id);

        // Collect warnings from included skill resolution
        resolved.warnings.extend(resolved_included.warnings);
    }

    resolve_included_prerequisites(&mut resolved.spec, &projections)
}

/// Apply a single include to the target spec.
fn apply_include(
    target: &mut SkillSpec,
    source: &SkillSpec,
    include: &SkillInclude,
) -> IncludeProjection {
    let mut projection = IncludeProjection {
        source_skill: source.metadata.id.clone(),
        source_ids: source
            .sections
            .iter()
            .flat_map(|section| &section.blocks)
            .map(|block| block.id.clone())
            .collect(),
        block_ids: HashMap::new(),
    };
    let target_block_type = include.into.to_block_type();

    // Extract blocks from source that match the target type
    let mut source_blocks: Vec<SkillBlock> = Vec::new();
    for section in &source.sections {
        // Filter by sections if specified
        if let Some(section_filter) = &include.sections {
            if !section_filter
                .iter()
                .any(|s| s == &section.id || s == &section.title)
            {
                continue;
            }
        }

        for block in &section.blocks {
            // For Context target, include Text blocks
            // For other targets, match the specific block type
            let matches = match include.into {
                IncludeTarget::Context => block.block_type == BlockType::Text,
                _ => block.block_type == target_block_type,
            };

            if matches {
                let mut block = block.clone();
                // Prefix the body, never its condition or prerequisites. A
                // label on a directive would turn it into ordinary text and
                // could expose guarded guidance or drop a required slice.
                if let Some(prefix) = &include.prefix {
                    let (content, condition, requires) =
                        super::slicing::extract_block_directives(&block.content);
                    let body = if condition.is_some() || !requires.is_empty() {
                        content.as_str()
                    } else {
                        block.content.as_str()
                    };
                    let prerequisites = if requires.is_empty() {
                        String::new()
                    } else {
                        format!("::: requires {} :::\n", requires.join(", "))
                    };
                    // Keep a leading code fence on its own line so examples
                    // containing directive-shaped text remain literal.
                    let separator = if !prefix.ends_with('\n')
                        && super::slicing::code_fence_start(body.lines().next().unwrap_or_default())
                            .is_some()
                    {
                        "\n"
                    } else {
                        ""
                    };
                    let prefixed = format!("{prerequisites}{prefix}{separator}{body}");
                    block.content = if let Some(condition) = condition {
                        format!("::: if {} :::\n{prefixed}\n::: endif :::", condition.expr)
                    } else {
                        prefixed
                    };
                }
                source_blocks.push(block);
            }
        }
    }

    if source_blocks.is_empty() {
        return projection;
    }

    let occupied = target
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .map(|block| block.id.clone())
        .collect();
    let replacements = collision_replacements(
        source.sections.iter().flat_map(|section| &section.blocks),
        &occupied,
        include.id_namespace.as_deref().unwrap_or(&include.skill),
    );
    for block in &mut source_blocks {
        let original_id = block.id.clone();
        if let Some(id) = replacements.get(&original_id) {
            block.id.clone_from(id);
        }
        projection.block_ids.insert(original_id, block.id.clone());
    }

    // Find or create the target section
    let section_id = match include.into {
        IncludeTarget::Rules => "rules",
        IncludeTarget::Examples => "examples",
        IncludeTarget::Pitfalls => "pitfalls",
        IncludeTarget::Checklist => "checklist",
        IncludeTarget::Context => "context",
    };

    let target_section = target.sections.iter_mut().find(|s| s.id == section_id);

    if let Some(section) = target_section {
        // Apply blocks based on position
        match include.position {
            IncludePosition::Prepend => {
                let mut new_blocks = source_blocks;
                new_blocks.extend(section.blocks.drain(..));
                section.blocks = new_blocks;
            }
            IncludePosition::Append => {
                section.blocks.extend(source_blocks);
            }
        }
    } else {
        // Create new section
        let title = match include.into {
            IncludeTarget::Rules => "Rules",
            IncludeTarget::Examples => "Examples",
            IncludeTarget::Pitfalls => "Pitfalls",
            IncludeTarget::Checklist => "Checklist",
            IncludeTarget::Context => "Context",
        };
        target.sections.push(SkillSection {
            id: section_id.to_string(),
            title: title.to_string(),
            blocks: source_blocks,
        });
    }
    projection
}

/// Resolve source-local links after every include projection has an identity.
/// This also handles rules and examples included separately, in either order.
fn resolve_included_prerequisites(
    target: &mut SkillSpec,
    projections: &[IncludeProjection],
) -> Result<()> {
    for projection in projections {
        for output_id in projection.block_ids.values() {
            let block = target
                .sections
                .iter_mut()
                .flat_map(|section| &mut section.blocks)
                .find(|block| &block.id == output_id)
                .expect("included block was just inserted");
            let (_, _, requires) = super::slicing::extract_block_directives(&block.content);
            let mut replacements = HashMap::new();
            for required in requires {
                if let Some(local_id) = projection.block_ids.get(&required) {
                    replacements.insert(required, local_id.clone());
                    continue;
                }
                if !projection.source_ids.contains(&required) {
                    continue;
                }
                let candidates: HashSet<_> = projections
                    .iter()
                    .filter(|other| other.source_skill == projection.source_skill)
                    .filter_map(|other| other.block_ids.get(&required))
                    .collect();
                if candidates.len() != 1 {
                    let problem = if candidates.is_empty() {
                        "was omitted by the include filters; include its section and block type too"
                    } else {
                        "was included more than once in separate projections; include the requiring block and its prerequisite together to disambiguate the copies"
                    };
                    return Err(MsError::ValidationFailed(format!(
                        "Skill '{}' includes block '{}' from '{}', but its source-local prerequisite '{}' {problem}",
                        target.metadata.id, output_id, projection.source_skill, required
                    )));
                }
                replacements.insert(
                    required,
                    (*candidates.into_iter().next().expect("one candidate")).clone(),
                );
            }
            remap_prerequisites(block, &replacements);
        }
    }
    Ok(())
}

/// Check for potential conflicts with includes and add warnings.
fn check_include_conflicts(skill: &SkillSpec, warnings: &mut Vec<ResolutionWarning>) {
    // Group includes by target
    let mut by_target: HashMap<IncludeTarget, Vec<&str>> = HashMap::new();

    for include in &skill.includes {
        by_target
            .entry(include.into.clone())
            .or_default()
            .push(&include.skill);
    }

    // Warn if many skills include into the same target
    const MANY_INCLUDES_THRESHOLD: usize = 3;
    for (target, sources) in by_target {
        if sources.len() > MANY_INCLUDES_THRESHOLD {
            warnings.push(ResolutionWarning::ManyIncludes {
                target,
                count: sources.len(),
                sources: sources.iter().map(|s| s.to_string()).collect(),
            });
        }
    }
}

/// Get the canonical inheritance chain for a skill (root to leaf).
pub fn get_inheritance_chain<R: SkillRepository + ?Sized>(
    skill_id: &str,
    repository: &R,
) -> Result<Vec<String>> {
    let mut chain = Vec::new();
    let mut visited = HashMap::new();
    let mut reference = skill_id.to_string();

    loop {
        let Some(resolved) = resolve_repository_reference(repository, &reference)? else {
            // Preserve the existing helper's missing-parent attribution.
            chain.push(reference);
            break;
        };
        let canonical_id = resolved.canonical_id;
        if let Some(&start) = visited.get(&canonical_id) {
            let mut cycle = chain[start..].to_vec();
            cycle.push(canonical_id);
            return Err(MsError::CyclicInheritance {
                skill_id: skill_id.to_string(),
                cycle,
            });
        }
        visited.insert(canonical_id.clone(), chain.len());
        chain.push(canonical_id);
        let Some(parent) = resolved.spec.extends else {
            break;
        };
        reference = parent;
    }

    chain.reverse();
    Ok(chain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert_reference_record(db: &crate::storage::Database, id: &str, retired: bool) {
        let spec = SkillSpec::new(id, id);
        db.upsert_skill_pending(&spec, crate::core::SkillLayer::Project, 1)
            .unwrap();
        db.finalize_skill_commit(id, "/fixture", "test-hash", "Stored content")
            .unwrap();
        if retired {
            db.update_skill_deprecation(id, true, Some("Consolidated into a newer skill"))
                .unwrap();
        }
    }

    #[test]
    fn skill_reference_resolution_preserves_active_id_priority() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::Database::open(dir.path().join("test.db")).unwrap();
        insert_reference_record(&db, "active", false);
        insert_reference_record(&db, "other", false);
        // Historical collisions must not shadow an active canonical record.
        db.upsert_alias("active", "other", "alternate", "before")
            .unwrap();
        db.upsert_alias("shortcut", "active", "short", "before")
            .unwrap();
        let direct = resolve_skill_reference(&db, "active").unwrap().unwrap();
        assert_eq!(direct.skill.id, "active");
        assert_eq!(direct.chain, ["active"]);
        assert!(direct.warnings.is_empty());
        let alias = resolve_skill_reference(&db, "shortcut").unwrap().unwrap();
        assert_eq!(alias.skill.id, "active");
        assert_eq!(alias.chain, ["shortcut", "active"]);
        assert!(alias.warnings.is_empty());
        assert!(resolve_skill_reference(&db, "unknown").unwrap().is_none());
    }

    #[test]
    fn skill_reference_resolution_follows_retirement_chains_and_keeps_records() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::Database::open(dir.path().join("test.db")).unwrap();
        insert_reference_record(&db, "current", false);
        insert_reference_record(&db, "retired-one", true);
        insert_reference_record(&db, "retired-two", true);
        db.upsert_alias("retired-one", "retired-two", "deprecated", "before")
            .unwrap();
        db.upsert_alias("retired-two", "current", "deprecated", "before")
            .unwrap();
        db.upsert_alias("shortcut", "retired-one", "legacy", "before")
            .unwrap();
        let resolved = resolve_skill_reference(&db, "shortcut").unwrap().unwrap();
        assert_eq!(resolved.skill.id, "current");
        assert_eq!(
            resolved.chain,
            ["shortcut", "retired-one", "retired-two", "current"]
        );
        assert_eq!(resolved.warnings.len(), 2);
        assert!(
            resolved
                .warnings
                .iter()
                .all(|warning| warning.contains("current") && warning.contains("deprecated"))
        );
        assert!(
            resolved
                .warnings
                .iter()
                .any(|warning| warning.contains("Consolidated"))
        );
        assert!(db.get_skill("retired-one").unwrap().unwrap().is_deprecated);
        assert_eq!(
            db.get_skill("retired-one").unwrap().unwrap().body,
            "Stored content"
        );

        db.upsert_alias("old-name", "current", "deprecated", "before")
            .unwrap();
        let legacy = resolve_skill_reference(&db, "old-name").unwrap().unwrap();
        assert_eq!(legacy.warnings.len(), 1);
        assert!(legacy.warnings[0].contains("old-name") && legacy.warnings[0].contains("current"));
    }

    #[test]
    fn skill_reference_resolution_distinguishes_retired_missing_and_cyclic_targets() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::Database::open(dir.path().join("test.db")).unwrap();
        insert_reference_record(&db, "retired", true);
        let retired = resolve_skill_reference(&db, "retired").unwrap().unwrap();
        assert_eq!(retired.skill.id, "retired");
        assert_eq!(retired.chain, ["retired"]);
        assert_eq!(retired.warnings.len(), 1);

        insert_reference_record(&db, "cycle-one", true);
        insert_reference_record(&db, "cycle-two", true);
        db.upsert_alias("cycle-one", "cycle-two", "deprecated", "before")
            .unwrap();
        db.upsert_alias("cycle-two", "cycle-one", "deprecated", "before")
            .unwrap();
        let cycle = resolve_skill_reference(&db, "cycle-one")
            .unwrap_err()
            .to_string();
        assert!(cycle.contains("cyclic") && cycle.contains("cycle-one -> cycle-two -> cycle-one"));

        // Simulate a legacy/corrupt catalog created without foreign-key checks.
        db.conn().execute("PRAGMA foreign_keys = OFF").unwrap();
        db.upsert_alias("broken", "missing-target", "legacy", "before")
            .unwrap();
        let missing = resolve_skill_reference(&db, "broken")
            .unwrap_err()
            .to_string();
        assert!(missing.contains("dangling") && missing.contains("missing-target"));
        assert!(
            resolve_skill_reference(&db, "missing-target")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn alias_validation_canonicalizes_targets_and_rejects_new_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::Database::open(dir.path().join("test.db")).unwrap();
        insert_reference_record(&db, "active", false);
        insert_reference_record(&db, "other", false);
        insert_reference_record(&db, "retired", true);
        db.upsert_alias("old-name", "active", "deprecated", "before")
            .unwrap();
        let target = validate_skill_alias(&db, "new-name", "old-name").unwrap();
        assert_eq!(target.skill.id, "active");
        assert_eq!(target.chain, ["old-name", "active"]);
        assert!(validate_skill_alias(&db, "active", "other").is_err());
        assert!(validate_skill_alias(&db, "retired", "active").is_err());
        assert!(validate_skill_alias(&db, "self", "self").is_err());
        assert!(validate_skill_alias(&db, "alias", "missing").is_err());
        assert!(validate_skill_alias(&db, "alias", "retired").is_err());
        for invalid in ["", " ", " padded ", "line\nbreak"] {
            assert!(validate_skill_alias(&db, invalid, "active").is_err());
        }
        // An explicit assignment can retarget an ordinary alias.
        db.upsert_alias("shortcut", "active", "short", "before")
            .unwrap();
        assert_eq!(
            validate_skill_alias(&db, "shortcut", "other")
                .unwrap()
                .skill
                .id,
            "other"
        );
        // Validation itself never changes a mapping.
        assert_eq!(
            db.resolve_alias("shortcut").unwrap().unwrap().canonical_id,
            "active"
        );
    }

    #[test]
    fn alias_validation_allows_explicit_repairs_to_existing_retirement_mappings() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::Database::open(dir.path().join("test.db")).unwrap();
        insert_reference_record(&db, "active", false);
        insert_reference_record(&db, "retired-one", true);
        insert_reference_record(&db, "retired-two", true);
        db.upsert_alias("retired-one", "retired-two", "deprecated", "before")
            .unwrap();
        db.upsert_alias("retired-two", "retired-one", "deprecated", "before")
            .unwrap();
        let target = validate_skill_alias(&db, "retired-one", "active").unwrap();
        assert_eq!(target.skill.id, "active");
        assert!(validate_skill_alias(&db, "new-name", "retired-two").is_err());
        db.upsert_alias("retired-one", &target.skill.id, "deprecated", "after")
            .unwrap();
        let repaired = resolve_skill_reference(&db, "retired-two")
            .unwrap()
            .unwrap();
        assert_eq!(repaired.skill.id, "active");
        assert_eq!(
            db.resolve_alias("retired-one").unwrap().unwrap().alias_type,
            "deprecated"
        );

        db.conn().execute("PRAGMA foreign_keys = OFF").unwrap();
        db.upsert_alias("broken", "absent", "legacy", "before")
            .unwrap();
        assert_eq!(
            validate_skill_alias(&db, "broken", "active")
                .unwrap()
                .skill
                .id,
            "active"
        );
    }

    /// A simple in-memory skill repository for testing
    struct TestRepository {
        skills: HashMap<String, SkillSpec>,
    }

    impl TestRepository {
        fn new() -> Self {
            Self {
                skills: HashMap::new(),
            }
        }

        fn add(&mut self, spec: SkillSpec) {
            self.skills.insert(spec.metadata.id.clone(), spec);
        }
    }

    impl SkillRepository for TestRepository {
        fn get(&self, skill_id: &str) -> Result<Option<SkillSpec>> {
            Ok(self.skills.get(skill_id).cloned())
        }
    }

    /// Supplies resolved lookup outcomes without simulating a database or alias walker.
    #[derive(Default)]
    struct ReferenceRepository {
        skills: HashMap<String, SkillSpec>,
        references: HashMap<String, (String, Vec<String>, Vec<String>)>,
        failures: HashMap<String, String>,
    }

    impl ReferenceRepository {
        fn add(&mut self, spec: SkillSpec) {
            self.skills.insert(spec.metadata.id.clone(), spec);
        }

        fn redirect(&mut self, reference: &str, canonical_id: &str, chain: &[&str]) {
            self.references.insert(
                reference.to_string(),
                (
                    canonical_id.to_string(),
                    chain.iter().map(|id| (*id).to_string()).collect(),
                    vec![format!(
                        "'{reference}' was consolidated into '{canonical_id}'"
                    )],
                ),
            );
        }
    }

    impl SkillRepository for ReferenceRepository {
        fn get(&self, reference: &str) -> Result<Option<SkillSpec>> {
            Ok(self
                .resolve_reference(reference)?
                .map(|resolved| resolved.spec))
        }

        fn resolve_reference(&self, reference: &str) -> Result<Option<RepositorySkillReference>> {
            if let Some(message) = self.failures.get(reference) {
                return Err(MsError::ValidationFailed(message.clone()));
            }
            if let Some((canonical_id, chain, warnings)) = self.references.get(reference) {
                return Ok(self.skills.get(canonical_id).cloned().map(|spec| {
                    RepositorySkillReference {
                        canonical_id: canonical_id.clone(),
                        spec,
                        chain: chain.clone(),
                        warnings: warnings.clone(),
                    }
                }));
            }
            Ok(self
                .skills
                .get(reference)
                .cloned()
                .map(|spec| RepositorySkillReference::from_spec(reference, spec)))
        }
    }

    fn make_skill(id: &str, name: &str) -> SkillSpec {
        SkillSpec::new(id, name)
    }

    fn make_skill_with_parent(id: &str, name: &str, parent: &str) -> SkillSpec {
        let mut spec = SkillSpec::new(id, name);
        spec.extends = Some(parent.to_string());
        spec
    }

    #[test]
    fn canonical_references_inherit_replacement_content_metadata_and_diagnostics() {
        let mut repo = ReferenceRepository::default();
        let mut current = make_skill_with_rules(
            "current-parent",
            "Current",
            vec!["CURRENT_GUIDANCE", "PRESERVED_LEGACY_GUIDANCE"],
        );
        current.metadata.requires = vec!["foundation".into()];
        repo.add(current);
        repo.add(make_skill_with_rules(
            "retired-parent",
            "Retired",
            vec!["OBSOLETE_SNAPSHOT"],
        ));
        repo.redirect(
            "retired-parent",
            "current-parent",
            &["retired-parent", "current-parent"],
        );
        repo.redirect(
            "parent-shortcut",
            "current-parent",
            &["parent-shortcut", "retired-parent", "current-parent"],
        );

        for reference in ["retired-parent", "parent-shortcut"] {
            let child = make_skill_with_parent("child", "Child", reference);
            repo.add(child.clone());
            repo.redirect("child-shortcut", "child", &["child-shortcut", "child"]);
            let resolved = resolve_full(&child, &repo).unwrap();
            assert_eq!(resolved.spec.metadata.id, "child");
            assert_eq!(resolved.spec.metadata.requires, vec!["foundation"]);
            assert_eq!(resolved.inheritance_chain, vec!["current-parent", "child"]);
            assert_eq!(
                get_inheritance_chain("child-shortcut", &repo).unwrap(),
                vec!["current-parent", "child"],
            );
            let content = packed_body(&resolved.spec);
            assert!(content.contains("CURRENT_GUIDANCE"));
            assert!(content.contains("PRESERVED_LEGACY_GUIDANCE"));
            assert!(!content.contains("OBSOLETE_SNAPSHOT"));
            assert!(resolved.warnings.iter().any(|warning| matches!(
                warning,
                ResolutionWarning::ReferenceResolved {
                    reference: requested,
                    canonical_id,
                    chain,
                    messages,
                } if requested == reference
                    && canonical_id == "current-parent"
                    && chain.first().is_some_and(|id| id == reference)
                    && chain.last().is_some_and(|id| id == "current-parent")
                    && !messages.is_empty()
            )));
        }
    }

    #[test]
    fn canonical_include_projections_share_prerequisites_without_renaming_requested_suffixes() {
        let mut repo = ReferenceRepository::default();
        let mut source = make_skill("current-source", "Current");
        source.sections.push(SkillSection {
            id: "guide".into(),
            title: "Guide".into(),
            blocks: vec![
                SkillBlock {
                    id: "rule".into(),
                    block_type: BlockType::Rule,
                    content: "::: requires sample :::\nCANONICAL_RULE".into(),
                },
                SkillBlock {
                    id: "sample".into(),
                    block_type: BlockType::Code,
                    content: "```text\nCANONICAL_SAMPLE\n```".into(),
                },
            ],
        });
        repo.add(source);
        repo.add(make_skill_with_rules(
            "retired-source",
            "Retired",
            vec!["OBSOLETE_SOURCE"],
        ));
        repo.redirect(
            "retired-source",
            "current-source",
            &["retired-source", "current-source"],
        );

        for reverse in [false, true] {
            let mut target = make_skill("target", "Target");
            target.sections.push(SkillSection {
                id: "existing".into(),
                title: "Existing".into(),
                blocks: vec![
                    SkillBlock {
                        id: "rule".into(),
                        block_type: BlockType::Rule,
                        content: "ROOT_RULE".into(),
                    },
                    SkillBlock {
                        id: "sample".into(),
                        block_type: BlockType::Code,
                        content: "```text\nROOT_SAMPLE\n```".into(),
                    },
                ],
            });
            target.includes = vec![
                include_rules("retired-source", Some("Legacy label: ")),
                SkillInclude {
                    skill: "current-source".into(),
                    id_namespace: None,
                    into: IncludeTarget::Examples,
                    sections: None,
                    prefix: None,
                    position: IncludePosition::Append,
                },
            ];
            if reverse {
                target.includes.reverse();
            }
            let resolved = resolve_full(&target, &repo).unwrap();
            assert_eq!(
                resolved.included_from,
                vec!["current-source", "current-source"],
            );
            let slices = crate::core::slicing::SkillSlicer::slice(&resolved.spec).slices;
            let rule = slices
                .iter()
                .find(|slice| slice.id == "rule--from-retired-source")
                .unwrap();
            assert_eq!(rule.requires, vec!["sample--from-current-source"]);
            assert!(rule.content.contains("Legacy label: CANONICAL_RULE"));
            assert!(slices.iter().any(|slice| {
                slice.id == "sample--from-current-source"
                    && slice.content.contains("CANONICAL_SAMPLE")
            }));
            let content = packed_body(&resolved.spec);
            assert!(content.contains("CANONICAL_RULE"));
            assert!(content.contains("CANONICAL_SAMPLE"));
            assert!(!content.contains("OBSOLETE_SOURCE"));
            assert!(resolved.warnings.iter().any(|warning| matches!(
                warning,
                ResolutionWarning::ReferenceResolved { reference, canonical_id, .. }
                    if reference == "retired-source" && canonical_id == "current-source"
            )));
        }
    }

    #[test]
    fn canonical_reference_cycles_report_actual_skill_identities() {
        for mixed_edges in [false, true] {
            let mut repo = ReferenceRepository::default();
            let mut a = make_skill("a", "A");
            if mixed_edges {
                a.includes.push(include_rules("retired-b", None));
            } else {
                a.extends = Some("retired-b".into());
            }
            let b = make_skill_with_parent("b", "B", "retired-a");
            repo.add(a.clone());
            repo.add(b);
            repo.add(make_skill("retired-a", "Stale A"));
            repo.add(make_skill("retired-b", "Stale B"));
            repo.redirect("retired-a", "a", &["retired-a", "a"]);
            repo.redirect("retired-b", "b", &["retired-b", "b"]);

            assert!(matches!(
                detect_full_cycle("retired-a", &repo).unwrap(),
                CycleDetectionResult::CycleFound(cycle)
                    if cycle == vec!["a", "b", "a"]
            ));
            assert!(matches!(
                resolve_full(&a, &repo).unwrap_err(),
                MsError::CyclicInheritance { cycle, .. }
                    if cycle == vec!["a", "b", "a"]
            ));
            if !mixed_edges {
                assert!(matches!(
                    detect_inheritance_cycle("retired-a", &repo).unwrap(),
                    CycleDetectionResult::CycleFound(cycle)
                        if cycle == vec!["a", "b", "a"]
                ));
                assert!(matches!(
                    get_inheritance_chain("retired-a", &repo).unwrap_err(),
                    MsError::CyclicInheritance { cycle, .. }
                        if cycle == vec!["a", "b", "a"]
                ));
            }
        }
    }

    #[test]
    fn supplied_root_cycles_are_checked_even_when_the_index_is_missing_or_stale() {
        for indexed in [false, true] {
            let mut repo = ReferenceRepository::default();
            let child = make_skill_with_parent("child", "Child", "parent");
            let mut parent = make_skill("parent", "Parent");
            if indexed {
                // The caller's new extends edge must not be replaced by this
                // previously indexed root while checking a canonical back-edge.
                repo.add(make_skill("child", "Old child"));
                repo.redirect("child-alias", "child", &["child-alias", "child"]);
                parent.includes.push(include_rules("child-alias", None));
            } else {
                parent.includes.push(include_rules("child", None));
            }
            repo.add(parent);
            for result in [resolve_full(&child, &repo), resolve_extends(&child, &repo)] {
                assert!(matches!(
                    result.unwrap_err(),
                    MsError::CyclicInheritance { cycle, .. }
                        if cycle == vec!["child", "parent", "child"]
                ));
            }
        }
    }

    #[test]
    fn composition_keeps_broken_references_and_identity_mismatches_as_errors() {
        let mut repo = ReferenceRepository::default();
        repo.failures.insert(
            "broken-alias".into(),
            "dangling skill alias chain: broken-alias -> absent".into(),
        );
        let mut target = make_skill("target", "Target");
        target.includes.push(include_rules("unknown", None));
        let unresolved = resolve_full(&target, &repo).unwrap();
        assert!(unresolved.warnings.iter().any(|warning| matches!(
            warning,
            ResolutionWarning::IncludedSkillNotFound { skill_id, .. }
                if skill_id == "unknown"
        )));
        target.includes[0].skill = "broken-alias".into();
        assert!(
            resolve_full(&target, &repo)
                .unwrap_err()
                .to_string()
                .contains("dangling skill alias chain")
        );
        target.includes.clear();
        target.extends = Some("broken-alias".into());
        assert!(
            resolve_full(&target, &repo)
                .unwrap_err()
                .to_string()
                .contains("dangling skill alias chain")
        );
        target.extends = Some("unknown".into());
        assert!(matches!(
            resolve_full(&target, &repo).unwrap_err(),
            MsError::ParentSkillNotFound { parent_id, .. } if parent_id == "unknown"
        ));

        repo.skills
            .insert("wrong-identity".into(), make_skill("actual", "Actual"));
        repo.redirect(
            "mismatched",
            "wrong-identity",
            &["mismatched", "wrong-identity"],
        );
        target.extends = Some("mismatched".into());
        assert!(
            resolve_full(&target, &repo)
                .unwrap_err()
                .to_string()
                .contains("inconsistent canonical identity")
        );
    }

    #[test]
    fn test_no_inheritance() {
        let repo = TestRepository::new();
        let skill = make_skill("standalone", "Standalone Skill");

        let resolved = resolve_extends(&skill, &repo).unwrap();

        assert_eq!(resolved.spec.metadata.id, "standalone");
        assert_eq!(resolved.inheritance_chain, vec!["standalone"]);
        assert!(resolved.warnings.is_empty());
    }

    #[test]
    fn test_simple_inheritance() {
        let mut repo = TestRepository::new();

        let mut parent = make_skill("parent", "Parent Skill");
        parent.sections.push(SkillSection {
            id: "intro".to_string(),
            title: "Introduction".to_string(),
            blocks: vec![SkillBlock {
                id: "intro-1".to_string(),
                block_type: BlockType::Text,
                content: "Parent intro".to_string(),
            }],
        });
        repo.add(parent);

        let child = make_skill_with_parent("child", "Child Skill", "parent");

        let resolved = resolve_extends(&child, &repo).unwrap();

        assert_eq!(resolved.spec.metadata.id, "child");
        assert_eq!(resolved.spec.metadata.name, "Child Skill");
        assert_eq!(resolved.inheritance_chain, vec!["parent", "child"]);
        assert_eq!(resolved.spec.sections.len(), 1);
        assert_eq!(resolved.spec.sections[0].id, "intro");
    }

    #[test]
    fn test_cycle_detection() {
        let mut repo = TestRepository::new();

        // Create a cycle: A -> B -> C -> A
        let a = make_skill_with_parent("a", "A", "b");
        let b = make_skill_with_parent("b", "B", "c");
        let c = make_skill_with_parent("c", "C", "a");

        repo.add(a.clone());
        repo.add(b);
        repo.add(c);

        let result = detect_inheritance_cycle("a", &repo).unwrap();
        match result {
            CycleDetectionResult::CycleFound(cycle) => {
                assert!(cycle.contains(&"a".to_string()));
                assert!(cycle.contains(&"b".to_string()));
                assert!(cycle.contains(&"c".to_string()));
            }
            CycleDetectionResult::NoCycle => assert!(false, "Expected cycle to be detected"),
        }

        // resolve_extends should fail with a cycle error
        let err = resolve_extends(&a, &repo).unwrap_err();
        match err {
            MsError::CyclicInheritance { skill_id, cycle } => {
                assert_eq!(skill_id, "a");
                assert!(!cycle.is_empty());
            }
            _ => assert!(false, "Expected CyclicInheritance error"),
        }
    }

    #[test]
    fn test_missing_parent() {
        let repo = TestRepository::new();
        let child = make_skill_with_parent("child", "Child", "nonexistent");

        let err = resolve_extends(&child, &repo).unwrap_err();
        match err {
            MsError::ParentSkillNotFound {
                parent_id,
                child_id,
            } => {
                assert_eq!(parent_id, "nonexistent");
                assert_eq!(child_id, "child");
            }
            _ => assert!(false, "Expected ParentSkillNotFound error"),
        }
    }

    #[test]
    fn test_deep_inheritance_warning() {
        let mut repo = TestRepository::new();

        // Create a chain deeper than MAX_INHERITANCE_DEPTH
        let mut prev_id = None;
        for i in 0..=MAX_INHERITANCE_DEPTH + 1 {
            let id = format!("skill-{}", i);
            let mut skill = make_skill(&id, &format!("Skill {}", i));
            if let Some(parent) = prev_id {
                skill.extends = Some(parent);
            }
            repo.add(skill);
            prev_id = Some(id);
        }

        // Get the deepest skill
        let deepest_id = format!("skill-{}", MAX_INHERITANCE_DEPTH + 1);
        let deepest = repo.get(&deepest_id).unwrap().unwrap();

        let resolved = resolve_extends(&deepest, &repo).unwrap();

        // Should have a deep inheritance warning
        let has_warning = resolved
            .warnings
            .iter()
            .any(|w| matches!(w, ResolutionWarning::DeepInheritance { .. }));
        assert!(has_warning, "Expected DeepInheritance warning");
    }

    #[test]
    fn test_section_merging() {
        let mut repo = TestRepository::new();

        let mut parent = make_skill("parent", "Parent");
        parent.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: vec![SkillBlock {
                id: "rule-1".to_string(),
                block_type: BlockType::Rule,
                content: "Parent rule".to_string(),
            }],
        });
        repo.add(parent);

        let mut child = make_skill_with_parent("child", "Child", "parent");
        child.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "Child Rules".to_string(),
            blocks: vec![SkillBlock {
                id: "rule-2".to_string(),
                block_type: BlockType::Rule,
                content: "Child rule".to_string(),
            }],
        });

        let resolved = resolve_extends(&child, &repo).unwrap();

        // Should have merged rules section with both blocks (append mode)
        assert_eq!(resolved.spec.sections.len(), 1);
        let rules_section = &resolved.spec.sections[0];
        assert_eq!(rules_section.title, "Child Rules"); // Child title takes precedence
        assert_eq!(rules_section.blocks.len(), 2); // Both rules
    }

    #[test]
    fn test_replace_rules_flag() {
        let mut repo = TestRepository::new();

        let mut parent = make_skill("parent", "Parent");
        parent.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: vec![SkillBlock {
                id: "rule-1".to_string(),
                block_type: BlockType::Rule,
                content: "Parent rule".to_string(),
            }],
        });
        repo.add(parent);

        let mut child = make_skill_with_parent("child", "Child", "parent");
        child.replace_rules = true; // Replace instead of append
        child.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "".to_string(),
            blocks: vec![SkillBlock {
                id: "rule-2".to_string(),
                block_type: BlockType::Rule,
                content: "Child rule only".to_string(),
            }],
        });

        let resolved = resolve_extends(&child, &repo).unwrap();

        // Should only have child's rule (replaced parent's)
        let rules_section = &resolved.spec.sections[0];
        assert_eq!(rules_section.blocks.len(), 1);
        assert_eq!(rules_section.blocks[0].content, "Child rule only");
    }

    #[test]
    fn test_replacements_keep_every_child_block_and_clear_all_parent_sections() {
        let mut repo = TestRepository::new();
        let mut parent = make_skill("parent", "Parent");
        let replaced_types = [
            BlockType::Rule,
            BlockType::Code,
            BlockType::Pitfall,
            BlockType::Checklist,
        ];
        for section_id in ["shared", "parent-only"] {
            parent.sections.push(SkillSection {
                id: section_id.into(),
                title: section_id.into(),
                blocks: replaced_types
                    .iter()
                    .enumerate()
                    .map(|(index, block_type)| SkillBlock {
                        id: format!("{section_id}-{index}"),
                        block_type: block_type.clone(),
                        content: format!("OLD_{section_id}_{index}"),
                    })
                    .chain(std::iter::once(SkillBlock {
                        id: format!("{section_id}-text"),
                        block_type: BlockType::Text,
                        content: format!("KEPT_{section_id}"),
                    }))
                    .collect(),
            });
        }
        repo.add(parent);
        let mut child = make_skill_with_parent("child", "Child", "parent");
        child.replace_rules = true;
        child.replace_examples = true;
        child.replace_pitfalls = true;
        child.replace_checklist = true;
        child.sections.push(SkillSection {
            id: "shared".into(),
            title: "Child content".into(),
            blocks: replaced_types
                .iter()
                .enumerate()
                .flat_map(|(index, block_type)| {
                    (0..2).map(move |occurrence| SkillBlock {
                        id: format!("child-{index}-{occurrence}"),
                        block_type: block_type.clone(),
                        content: format!("CHILD_{index}_{occurrence}"),
                    })
                })
                .collect(),
        });

        let resolved = resolve_full(&child, &repo).unwrap();
        let body = packed_body(&resolved.spec);
        assert!(!body.contains("OLD_"));
        assert!(body.contains("KEPT_shared"));
        assert!(body.contains("KEPT_parent-only"));
        for index in 0..4 {
            for occurrence in 0..2 {
                assert!(body.contains(&format!("CHILD_{index}_{occurrence}")));
            }
        }

        // Replacing a type with no child blocks means removing it, too.
        child.sections.clear();
        let resolved = resolve_full(&child, &repo).unwrap();
        let body = packed_body(&resolved.spec);
        assert!(!body.contains("OLD_"));
        assert!(body.contains("KEPT_shared"));
    }

    #[test]
    fn test_parent_includes_are_inherited_and_replaced_as_effective_content() {
        let mut repo = TestRepository::new();
        repo.add(make_skill_with_rules(
            "shared",
            "Shared",
            vec!["INHERITED_INCLUDE"],
        ));
        repo.add(make_skill_with_rules(
            "local",
            "Local",
            vec!["CHILD_INCLUDE"],
        ));
        let mut parent = make_skill_with_rules("parent", "Parent", vec!["PARENT_RULE"]);
        parent.includes.push(include_rules("shared", None));
        repo.add(parent);
        let mut child = make_skill_with_rules("child", "Child", vec!["CHILD_RULE"]);
        child.extends = Some("parent".into());
        child.includes.push(include_rules("local", None));
        repo.add(child.clone());
        let grandchild = make_skill_with_parent("grandchild", "Grandchild", "child");

        let inherited = resolve_full(&grandchild, &repo).unwrap();
        let body = packed_body(&inherited.spec);
        for marker in [
            "PARENT_RULE",
            "INHERITED_INCLUDE",
            "CHILD_RULE",
            "CHILD_INCLUDE",
        ] {
            assert_eq!(
                body.matches(marker).count(),
                1,
                "missing or duplicated {marker}"
            );
        }
        assert!(inherited.included_from.contains(&"shared".into()));
        assert!(inherited.included_from.contains(&"local".into()));

        let pending = resolve_extends(&child, &repo).unwrap();
        assert_eq!(pending.spec.includes.len(), 1);
        let staged = resolve_full(&pending.spec, &repo).unwrap();
        assert_eq!(
            serde_json::to_value(&staged.spec).unwrap(),
            serde_json::to_value(&resolve_full(&child, &repo).unwrap().spec).unwrap(),
        );

        child.replace_rules = true;
        repo.add(child.clone());
        let pending = resolve_extends(&child, &repo).unwrap();
        let staged = resolve_full(&pending.spec, &repo).unwrap();
        assert_eq!(
            serde_json::to_value(&staged.spec).unwrap(),
            serde_json::to_value(&resolve_full(&child, &repo).unwrap().spec).unwrap(),
            "staged resolution must not reintroduce replaced inherited includes"
        );
        let replaced = resolve_full(&grandchild, &repo).unwrap();
        let body = packed_body(&replaced.spec);
        assert!(!body.contains("PARENT_RULE"));
        assert!(!body.contains("INHERITED_INCLUDE"));
        assert!(body.contains("CHILD_RULE"));
        assert!(body.contains("CHILD_INCLUDE"));
    }

    #[test]
    fn test_new_section_from_child() {
        let mut repo = TestRepository::new();

        let parent = make_skill("parent", "Parent");
        repo.add(parent);

        let mut child = make_skill_with_parent("child", "Child", "parent");
        child.sections.push(SkillSection {
            id: "new-section".to_string(),
            title: "New Section".to_string(),
            blocks: vec![],
        });

        let resolved = resolve_extends(&child, &repo).unwrap();

        assert_eq!(resolved.spec.sections.len(), 1);
        assert_eq!(resolved.spec.sections[0].id, "new-section");
    }

    #[test]
    fn test_inheritance_chain() {
        let mut repo = TestRepository::new();

        let root = make_skill("root", "Root");
        let middle = make_skill_with_parent("middle", "Middle", "root");
        let leaf = make_skill_with_parent("leaf", "Leaf", "middle");

        repo.add(root);
        repo.add(middle);
        repo.add(leaf.clone());

        let chain = get_inheritance_chain("leaf", &repo).unwrap();
        assert_eq!(chain, vec!["root", "middle", "leaf"]);
    }

    #[test]
    fn test_extends_field_cleared_after_resolution() {
        let mut repo = TestRepository::new();

        let parent = make_skill("parent", "Parent");
        repo.add(parent);

        let child = make_skill_with_parent("child", "Child", "parent");
        let resolved = resolve_extends(&child, &repo).unwrap();

        // extends should be cleared in the resolved spec
        assert!(resolved.spec.extends.is_none());
    }

    #[test]
    fn test_has_parent_and_parent_id() {
        let standalone = make_skill("standalone", "Standalone");
        assert!(!standalone.has_parent());
        assert!(standalone.parent_id().is_none());

        let child = make_skill_with_parent("child", "Child", "parent");
        assert!(child.has_parent());
        assert_eq!(child.parent_id(), Some("parent"));
    }

    // =========================================================================
    // INCLUDES TESTS
    // =========================================================================

    fn make_skill_with_rules(id: &str, name: &str, rules: Vec<&str>) -> SkillSpec {
        let mut spec = SkillSpec::new(id, name);
        spec.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: rules
                .into_iter()
                .enumerate()
                .map(|(i, content)| SkillBlock {
                    id: format!("rule-{}", i + 1),
                    block_type: BlockType::Rule,
                    content: content.to_string(),
                })
                .collect(),
        });
        spec
    }

    fn include_rules(skill: &str, prefix: Option<&str>) -> SkillInclude {
        SkillInclude {
            skill: skill.into(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: prefix.map(str::to_string),
            sections: None,
            position: IncludePosition::Append,
        }
    }

    fn packed_body(spec: &SkillSpec) -> String {
        use crate::core::disclosure::{DisclosurePlan, TokenBudget, disclose};
        let mut budget = TokenBudget::new(10_000);
        budget.max_per_group = 100;
        disclose(spec, &Default::default(), &DisclosurePlan::Pack(budget))
            .unwrap()
            .body
            .unwrap()
    }

    #[test]
    fn include_namespace_preserves_aliased_ids_conditions_and_prerequisites() {
        let source = make_skill_with_rules(
            "canonical-source",
            "Source",
            vec![
                "INCLUDED_BASE",
                "::: requires rule-1 :::\n::: if file:enabled.flag :::\nINCLUDED_STEP\n::: endif :::",
            ],
        );
        let mut authored_repo = ReferenceRepository::default();
        authored_repo.add(source.clone());
        authored_repo.redirect(
            "legacy-source",
            "canonical-source",
            &["legacy-source", "canonical-source"],
        );
        let mut target = make_skill_with_rules("target", "Target", vec!["ROOT_BASE", "ROOT_STEP"]);
        target
            .includes
            .push(include_rules("legacy-source", Some("Included: ")));
        let authored = resolve_full(&target, &authored_repo).unwrap();
        let legacy = serde_json::to_value(&target.includes[0]).unwrap();
        assert!(legacy.get("id_namespace").is_none());
        let decoded: SkillInclude = serde_json::from_value(legacy).unwrap();
        assert!(decoded.id_namespace.is_none());

        target.includes[0].skill = "canonical-source".into();
        target.includes[0].id_namespace = Some("legacy-source".into());
        let encoded = serde_json::to_vec(&target).unwrap();
        let transported: SkillSpec = serde_json::from_slice(&encoded).unwrap();
        let mut recipient = TestRepository::new();
        recipient.add(source);
        assert!(recipient.get("legacy-source").unwrap().is_none());
        let portable = resolve_full(&transported, &recipient).unwrap();
        assert_eq!(
            serde_json::to_value(&authored.spec).unwrap(),
            serde_json::to_value(&portable.spec).unwrap(),
            "transport must preserve the complete effective source, not just visible text"
        );
        let slices = crate::core::slicing::SkillSlicer::slice(&portable.spec).slices;
        let step = slices
            .iter()
            .find(|slice| slice.id == "rule-2--from-legacy-source")
            .unwrap();
        assert_eq!(step.requires, ["rule-1--from-legacy-source"]);
        assert!(step.condition.is_some());
        assert!(step.content.contains("Included: INCLUDED_STEP"));
        assert!(
            slices
                .iter()
                .any(|slice| slice.id == "rule-1--from-legacy-source")
        );
    }

    #[test]
    fn test_composed_packs_keep_colliding_ids_and_their_own_prerequisites() {
        let mut repo = TestRepository::new();
        repo.add(make_skill_with_rules(
            "parent",
            "Parent",
            vec!["PARENT_BASE", "::: requires rule-1 :::\nPARENT_STEP"],
        ));
        repo.add(make_skill_with_rules(
            "source",
            "Source",
            vec!["SOURCE_BASE", "::: requires rule-1 :::\nSOURCE_STEP"],
        ));
        let mut root = make_skill_with_rules(
            "root",
            "Root",
            vec!["ROOT_BASE", "::: requires rule-1 :::\nROOT_STEP"],
        );
        root.extends = Some("parent".into());
        root.includes.push(include_rules("source", Some("FIRST ")));
        root.includes.push(include_rules("source", Some("SECOND ")));

        let resolved = resolve_full(&root, &repo).unwrap();
        let slices = crate::core::slicing::SkillSlicer::slice(&resolved.spec).slices;
        assert_eq!(slices.len(), 8);
        let unique: HashSet<_> = slices.iter().map(|slice| &slice.id).collect();
        assert_eq!(unique.len(), slices.len());
        for (base_marker, step_marker) in [
            ("ROOT_BASE", "ROOT_STEP"),
            ("PARENT_BASE", "PARENT_STEP"),
            ("FIRST SOURCE_BASE", "FIRST SOURCE_STEP"),
            ("SECOND SOURCE_BASE", "SECOND SOURCE_STEP"),
        ] {
            let base = slices
                .iter()
                .find(|slice| slice.content == base_marker)
                .unwrap();
            let step = slices
                .iter()
                .find(|slice| slice.content == step_marker)
                .unwrap();
            assert_eq!(step.requires, [base.id.clone()]);
        }
        assert_eq!(
            slices
                .iter()
                .find(|slice| slice.content == "ROOT_BASE")
                .unwrap()
                .id,
            "rule-1"
        );
        let again = resolve_full(&root, &repo).unwrap();
        assert_eq!(
            serde_json::to_value(&resolved.spec).unwrap(),
            serde_json::to_value(&again.spec).unwrap(),
            "identities must be deterministic across loads"
        );
        let body = packed_body(&resolved.spec);
        for marker in [
            "ROOT_BASE",
            "ROOT_STEP",
            "PARENT_BASE",
            "PARENT_STEP",
            "FIRST SOURCE_BASE",
            "FIRST SOURCE_STEP",
            "SECOND SOURCE_BASE",
            "SECOND SOURCE_STEP",
        ] {
            assert_eq!(
                body.matches(marker).count(),
                1,
                "missing or duplicated {marker}"
            );
        }
    }

    #[test]
    fn test_include_collision_keeps_policy_identity_and_literal_fenced_requires() {
        let mut repo = TestRepository::new();
        let mut source =
            make_skill_with_rules("source", "Source", vec!["SOURCE_POLICY", "SOURCE_STEP"]);
        source.sections[0].blocks[0].id = "policy-guard".into();
        source.sections[0].blocks[1].content =
            "::: requires policy-guard :::\nSOURCE_STEP\n\n~~~markdown\n::: requires policy-guard :::\n~~~".into();
        repo.add(source);
        let mut root = make_skill_with_rules("root", "Root", vec!["ROOT_POLICY", "RESERVED_ID"]);
        root.sections[0].blocks[0].id = "policy-guard".into();
        root.sections[0].blocks[1].id = "policy-guard--from-source".into();
        root.includes.push(include_rules("source", None));

        let resolved = resolve_full(&root, &repo).unwrap();
        let slices = crate::core::slicing::SkillSlicer::slice(&resolved.spec).slices;
        let policy = slices
            .iter()
            .find(|slice| slice.content == "SOURCE_POLICY")
            .unwrap();
        assert_eq!(policy.slice_type, crate::core::skill::SliceType::Policy);
        assert_ne!(policy.id, "policy-guard");
        assert_ne!(policy.id, "policy-guard--from-source");
        let step = slices
            .iter()
            .find(|slice| slice.content.starts_with("SOURCE_STEP"))
            .unwrap();
        assert_eq!(step.requires, [policy.id.clone()]);
        assert!(
            step.content
                .contains("~~~markdown\n::: requires policy-guard :::\n~~~")
        );
        let body = packed_body(&resolved.spec);
        for marker in ["SOURCE_POLICY", "ROOT_POLICY", "RESERVED_ID", "SOURCE_STEP"] {
            assert!(body.contains(marker));
        }
    }

    #[test]
    fn test_include_projections_remap_cross_type_and_section_prerequisites_in_either_order() {
        for cross_type in [false, true] {
            for reverse_order in [false, true] {
                let mut source = make_skill_with_rules(
                    "source",
                    "Source",
                    vec!["::: requires example-1 :::\nSOURCE_RULE"],
                );
                source.sections.push(SkillSection {
                    id: "prerequisites".into(),
                    title: "Prerequisites".into(),
                    blocks: vec![SkillBlock {
                        id: "example-1".into(),
                        block_type: if cross_type {
                            BlockType::Code
                        } else {
                            BlockType::Rule
                        },
                        content: "SOURCE_EXAMPLE".into(),
                    }],
                });
                let mut root = make_skill_with_rules("root", "Root", vec!["ROOT_EXAMPLE"]);
                root.sections[0].blocks[0].id = "example-1".into();
                let mut rule_include = include_rules("source", None);
                rule_include.sections = Some(vec!["rules".into()]);
                let mut prerequisite_include = include_rules("source", None);
                prerequisite_include.sections = Some(vec!["prerequisites".into()]);
                if cross_type {
                    prerequisite_include.into = IncludeTarget::Examples;
                }
                root.includes = if reverse_order {
                    vec![prerequisite_include, rule_include]
                } else {
                    vec![rule_include, prerequisite_include]
                };
                let mut repo = TestRepository::new();
                repo.add(source);

                let resolved = resolve_full(&root, &repo).unwrap();
                let slices = crate::core::slicing::SkillSlicer::slice(&resolved.spec).slices;
                let prerequisite = slices
                    .iter()
                    .find(|s| s.content == "SOURCE_EXAMPLE")
                    .unwrap();
                let rule = slices.iter().find(|s| s.content == "SOURCE_RULE").unwrap();
                assert_eq!(rule.requires, [prerequisite.id.clone()]);
                assert_ne!(prerequisite.id, "example-1");
                let body = packed_body(&resolved.spec);
                for marker in ["ROOT_EXAMPLE", "SOURCE_EXAMPLE", "SOURCE_RULE"] {
                    assert_eq!(body.matches(marker).count(), 1);
                }
            }
        }
    }

    #[test]
    fn test_include_filters_reject_missing_or_ambiguous_source_local_prerequisites() {
        let mut source = make_skill_with_rules(
            "source",
            "Source",
            vec!["::: requires example-1 :::\nSOURCE_RULE"],
        );
        source.sections.push(SkillSection {
            id: "examples".into(),
            title: "Examples".into(),
            blocks: vec![SkillBlock {
                id: "example-1".into(),
                block_type: BlockType::Code,
                content: "SOURCE_EXAMPLE".into(),
            }],
        });
        let mut root = make_skill_with_rules("root", "Root", vec!["UNRELATED_ROOT_BLOCK"]);
        root.sections[0].blocks[0].id = "example-1".into();
        root.includes.push(include_rules("source", None));
        let mut repo = TestRepository::new();
        repo.add(source);
        let error = resolve_full(&root, &repo).unwrap_err().to_string();
        assert!(error.contains("example-1"));
        assert!(error.contains("omitted by the include filters"));

        for prefix in ["FIRST ", "SECOND "] {
            let mut include = include_rules("source", Some(prefix));
            include.into = IncludeTarget::Examples;
            root.includes.push(include);
        }
        let error = resolve_full(&root, &repo).unwrap_err().to_string();
        assert!(error.contains("example-1"));
        assert!(error.contains("included more than once"));
    }

    #[test]
    fn test_duplicate_block_ids_across_sections_fail_before_packing() {
        let mut source = make_skill_with_rules("source", "Source", vec!["FIRST_RULE"]);
        source.sections.push(SkillSection {
            id: "other-rules".into(),
            title: "Other rules".into(),
            blocks: vec![SkillBlock {
                id: "rule-1".into(),
                block_type: BlockType::Rule,
                content: "SECOND_RULE".into(),
            }],
        });
        let mut repo = TestRepository::new();
        let error = resolve_full(&source, &repo).unwrap_err().to_string();
        assert!(error.contains("duplicate block ID 'rule-1'"));
        assert!(error.contains("other-rules"));
        repo.add(source);
        let mut root = make_skill("root", "Root");
        root.includes.push(include_rules("source", None));
        assert!(resolve_full(&root, &repo).is_err());
        root.includes.clear();
        root.extends = Some("source".into());
        assert!(resolve_full(&root, &repo).is_err());
    }

    #[test]
    fn test_simple_include() {
        let mut repo = TestRepository::new();

        // Create a skill to include
        let error_skill = make_skill_with_rules(
            "error-handling",
            "Error Handling",
            vec!["Always handle errors", "Log errors with context"],
        );
        repo.add(error_skill);

        // Create a skill that includes it
        let mut main_skill = SkillSpec::new("main", "Main Skill");
        main_skill.includes.push(SkillInclude {
            skill: "error-handling".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });
        main_skill.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: vec![SkillBlock {
                id: "main-rule-1".to_string(),
                block_type: BlockType::Rule,
                content: "Main rule".to_string(),
            }],
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        // Should have main rule + 2 included rules
        let rules_section = resolved
            .spec
            .sections
            .iter()
            .find(|s| s.id == "rules")
            .unwrap();
        assert_eq!(rules_section.blocks.len(), 3);
        assert_eq!(rules_section.blocks[0].content, "Main rule");
        assert_eq!(rules_section.blocks[1].content, "Always handle errors");
        assert_eq!(rules_section.blocks[2].content, "Log errors with context");

        // Should track included skills
        assert_eq!(resolved.included_from, vec!["error-handling"]);
    }

    #[test]
    fn test_include_with_prepend() {
        let mut repo = TestRepository::new();

        let error_skill =
            make_skill_with_rules("error-handling", "Error Handling", vec!["Error rule"]);
        repo.add(error_skill);

        let mut main_skill = make_skill_with_rules("main", "Main", vec!["Main rule"]);
        main_skill.includes.push(SkillInclude {
            skill: "error-handling".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Prepend,
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        let rules_section = resolved
            .spec
            .sections
            .iter()
            .find(|s| s.id == "rules")
            .unwrap();
        // Error rule should come first (prepended)
        assert_eq!(rules_section.blocks[0].content, "Error rule");
        assert_eq!(rules_section.blocks[1].content, "Main rule");
    }

    #[test]
    fn test_include_with_prefix() {
        let mut repo = TestRepository::new();

        let error_skill =
            make_skill_with_rules("error-handling", "Error Handling", vec!["Handle errors"]);
        repo.add(error_skill);

        let mut main_skill = SkillSpec::new("main", "Main");
        main_skill.includes.push(SkillInclude {
            skill: "error-handling".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: Some("[Error] ".to_string()),
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        let rules_section = resolved
            .spec
            .sections
            .iter()
            .find(|s| s.id == "rules")
            .unwrap();
        assert_eq!(rules_section.blocks[0].content, "[Error] Handle errors");
    }

    #[test]
    fn test_include_prefix_preserves_conditions_and_prerequisites() {
        let mut repo = TestRepository::new();
        repo.add(make_skill_with_rules(
            "source",
            "Source",
            vec![
                "BASE",
                "::: requires rule-1 :::\nSTEP",
                "::: if file:enabled.flag :::\n::: requires rule-2 :::\nGUARDED\n::: endif :::",
            ],
        ));
        let mut skill = SkillSpec::new("main", "Main");
        skill.includes.push(SkillInclude {
            skill: "source".into(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: Some("[Included] ".into()),
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&skill, &repo).unwrap();
        let slices = crate::core::slicing::SkillSlicer::slice(&resolved.spec).slices;
        assert_eq!(slices.len(), 3);
        assert_eq!(slices[0].content, "[Included] BASE");
        assert_eq!(slices[1].content, "[Included] STEP");
        assert_eq!(slices[1].requires, ["rule-1"]);
        assert!(slices[1].condition.is_none());
        assert_eq!(slices[2].content, "[Included] GUARDED");
        assert_eq!(slices[2].requires, ["rule-2"]);
        let condition = slices[2].condition.as_ref().unwrap();
        assert_eq!(condition.expr, "file:enabled.flag");
        let dir = tempfile::tempdir().unwrap();
        assert!(!condition.evaluate(dir.path()));
        std::fs::write(dir.path().join("enabled.flag"), "enabled").unwrap();
        assert!(condition.evaluate(dir.path()));
    }

    #[test]
    fn test_include_prefix_keeps_fenced_directives_literal() {
        let literal = "~~~markdown\n::: if unknown:example :::\nLITERAL\n::: endif :::\n~~~";
        let guarded = format!("::: if file:enabled.flag :::\n{literal}\n::: endif :::");
        let mut repo = TestRepository::new();
        repo.add(make_skill_with_rules(
            "source",
            "Source",
            vec![literal, &guarded],
        ));
        let mut skill = SkillSpec::new("main", "Main");
        skill.includes.push(SkillInclude {
            skill: "source".into(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: Some("[Included] ".into()),
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&skill, &repo).unwrap();
        let slices = crate::core::slicing::SkillSlicer::slice(&resolved.spec).slices;
        assert_eq!(slices.len(), 2);
        for slice in &slices {
            assert!(slice.content.contains(literal));
            assert!(slice.content.starts_with("[Included] \n"));
        }
        assert!(slices[0].condition.is_none());
        assert_eq!(
            slices[1].condition.as_ref().unwrap().expr,
            "file:enabled.flag"
        );
    }

    #[test]
    fn test_include_prefix_cannot_introduce_a_nested_scope() {
        let mut repo = TestRepository::new();
        repo.add(make_skill_with_rules(
            "source",
            "Source",
            vec!["::: if file:enabled.flag :::\nGUARDED\n::: endif :::"],
        ));
        let mut skill = SkillSpec::new("main", "Main");
        skill.includes.push(SkillInclude {
            skill: "source".into(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: Some("::: if file:other.flag :::\n".into()),
            sections: None,
            position: IncludePosition::Append,
        });

        let error = resolve_full(&skill, &repo).unwrap_err();
        assert!(error.to_string().contains("nested conditional scopes"));
    }

    #[test]
    fn test_resolve_full_validates_canonical_and_inherited_scopes() {
        let mut repo = TestRepository::new();
        let invalid = make_skill_with_rules(
            "invalid",
            "Invalid",
            vec!["::: if file:absent.flag :::\nMUST_NOT_ESCAPE"],
        );
        repo.add(invalid.clone());
        let child = make_skill_with_parent("child", "Child", "invalid");
        for spec in [&invalid, &child] {
            let error = resolve_full(spec, &repo).unwrap_err();
            let diagnostic = error.to_string();
            assert!(diagnostic.contains("unterminated conditional block"));
            assert!(diagnostic.contains("rule-1"));
        }
    }

    #[test]
    fn test_multiple_includes() {
        let mut repo = TestRepository::new();

        let error_skill = make_skill_with_rules("error-handling", "Errors", vec!["Error rule"]);
        let testing_skill = make_skill_with_rules("testing", "Testing", vec!["Test rule"]);
        repo.add(error_skill);
        repo.add(testing_skill);

        let mut main_skill = SkillSpec::new("main", "Main");
        main_skill.includes.push(SkillInclude {
            skill: "error-handling".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });
        main_skill.includes.push(SkillInclude {
            skill: "testing".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        let rules_section = resolved
            .spec
            .sections
            .iter()
            .find(|s| s.id == "rules")
            .unwrap();
        assert_eq!(rules_section.blocks.len(), 2);
        assert_eq!(resolved.included_from, vec!["error-handling", "testing"]);
    }

    #[test]
    fn test_include_creates_section_if_missing() {
        let mut repo = TestRepository::new();

        let error_skill = make_skill_with_rules("error-handling", "Errors", vec!["Error rule"]);
        repo.add(error_skill);

        // Main skill has no rules section
        let mut main_skill = SkillSpec::new("main", "Main");
        main_skill.includes.push(SkillInclude {
            skill: "error-handling".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        // Should have created a rules section
        let rules_section = resolved.spec.sections.iter().find(|s| s.id == "rules");
        assert!(rules_section.is_some());
        assert_eq!(rules_section.unwrap().blocks.len(), 1);
    }

    #[test]
    fn test_include_missing_skill_warning() {
        let repo = TestRepository::new();

        let mut main_skill = SkillSpec::new("main", "Main");
        main_skill.includes.push(SkillInclude {
            skill: "nonexistent".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        // Should have a warning about missing skill
        let has_warning = resolved.warnings.iter().any(|w| {
            matches!(w, ResolutionWarning::IncludedSkillNotFound { skill_id, .. } if skill_id == "nonexistent")
        });
        assert!(has_warning);
    }

    #[test]
    fn test_include_with_inheritance() {
        let mut repo = TestRepository::new();

        // Parent skill
        let parent = make_skill_with_rules("parent", "Parent", vec!["Parent rule"]);
        repo.add(parent);

        // Skill to include
        let error_skill = make_skill_with_rules("errors", "Errors", vec!["Error rule"]);
        repo.add(error_skill);

        // Child extends parent and includes errors
        let mut child = make_skill_with_parent("child", "Child", "parent");
        child.includes.push(SkillInclude {
            skill: "errors".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&child, &repo).unwrap();

        // Should have parent rule + error rule
        let rules_section = resolved
            .spec
            .sections
            .iter()
            .find(|s| s.id == "rules")
            .unwrap();
        assert_eq!(rules_section.blocks.len(), 2);
        assert_eq!(resolved.inheritance_chain, vec!["parent", "child"]);
        assert_eq!(resolved.included_from, vec!["errors"]);
    }

    #[test]
    fn test_include_cycle_detection() {
        let mut repo = TestRepository::new();

        // A includes B, B includes A
        let mut skill_a = SkillSpec::new("a", "A");
        skill_a.includes.push(SkillInclude {
            skill: "b".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        let mut skill_b = SkillSpec::new("b", "B");
        skill_b.includes.push(SkillInclude {
            skill: "a".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        repo.add(skill_a.clone());
        repo.add(skill_b);

        let result = detect_full_cycle("a", &repo).unwrap();
        assert!(matches!(result, CycleDetectionResult::CycleFound(_)));

        let err = resolve_full(&skill_a, &repo).unwrap_err();
        assert!(matches!(err, MsError::CyclicInheritance { .. }));
    }

    #[test]
    fn test_many_includes_warning() {
        let mut repo = TestRepository::new();

        // Create 5 skills to include
        for i in 1..=5 {
            let skill = make_skill_with_rules(
                &format!("skill-{}", i),
                &format!("Skill {}", i),
                vec!["Rule"],
            );
            repo.add(skill);
        }

        let mut main_skill = SkillSpec::new("main", "Main");
        for i in 1..=5 {
            main_skill.includes.push(SkillInclude {
                skill: format!("skill-{}", i),
                id_namespace: None,
                into: IncludeTarget::Rules,
                prefix: None,
                sections: None,
                position: IncludePosition::Append,
            });
        }

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        // Should have warning about many includes to same target
        let has_warning = resolved
            .warnings
            .iter()
            .any(|w| matches!(w, ResolutionWarning::ManyIncludes { count, .. } if *count == 5));
        assert!(has_warning);
    }

    #[test]
    fn test_includes_cleared_after_resolution() {
        let mut repo = TestRepository::new();

        let error_skill = make_skill_with_rules("errors", "Errors", vec!["Error rule"]);
        repo.add(error_skill);

        let mut main_skill = SkillSpec::new("main", "Main");
        main_skill.includes.push(SkillInclude {
            skill: "errors".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        // Includes should be cleared from resolved spec
        assert!(resolved.spec.includes.is_empty());
    }

    #[test]
    fn test_include_into_different_targets() {
        let mut repo = TestRepository::new();

        // Create a skill with both rules and pitfalls
        let mut source_skill = SkillSpec::new("source", "Source");
        source_skill.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: vec![SkillBlock {
                id: "rule-1".to_string(),
                block_type: BlockType::Rule,
                content: "Source rule".to_string(),
            }],
        });
        source_skill.sections.push(SkillSection {
            id: "pitfalls".to_string(),
            title: "Pitfalls".to_string(),
            blocks: vec![SkillBlock {
                id: "pitfall-1".to_string(),
                block_type: BlockType::Pitfall,
                content: "Source pitfall".to_string(),
            }],
        });
        repo.add(source_skill);

        // Include rules and pitfalls separately
        let mut main_skill = SkillSpec::new("main", "Main");
        main_skill.includes.push(SkillInclude {
            skill: "source".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });
        main_skill.includes.push(SkillInclude {
            skill: "source".to_string(),
            id_namespace: None,
            into: IncludeTarget::Pitfalls,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });

        let resolved = resolve_full(&main_skill, &repo).unwrap();

        // Should have both sections
        let rules = resolved
            .spec
            .sections
            .iter()
            .find(|s| s.id == "rules")
            .unwrap();
        let pitfalls = resolved
            .spec
            .sections
            .iter()
            .find(|s| s.id == "pitfalls")
            .unwrap();

        assert_eq!(rules.blocks.len(), 1);
        assert_eq!(pitfalls.blocks.len(), 1);
    }

    #[test]
    fn test_has_includes() {
        let standalone = make_skill("standalone", "Standalone");
        assert!(!standalone.has_includes());

        let mut with_includes = SkillSpec::new("with-includes", "With Includes");
        with_includes.includes.push(SkillInclude {
            skill: "other".to_string(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });
        assert!(with_includes.has_includes());
    }
}
