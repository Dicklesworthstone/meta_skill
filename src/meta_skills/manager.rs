//! `MetaSkill` manager - resolves slices, evaluates conditions, and packs content.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::app::AppContext;
use crate::core::dependencies::DependencyLoadMode;
use crate::core::disclosure::{DisclosureLevel, DisclosurePlan, TokenBudget, disclose_for_project};
use crate::core::overlay::{OverlayContext, apply_overlays_from_dir_with_warnings};
use crate::core::packing::{ConstrainedPacker, MandatorySlice, PackConstraints};
use crate::core::requirements::{
    MetadataRequirementChecker, check_catalog_requirements, is_environment_requirement,
};
use crate::core::resolution::{
    DbSkillRepository, SkillRepository, resolve_full, resolve_skill_reference,
};
use crate::core::skill::{
    PackContract, PackageVersion, SkillAssets, SkillMetadata, SkillSlice, SkillSpec, SliceType,
};
use crate::core::slicing::SkillSlicer;
use crate::error::{MsError, Result};
use crate::suggestions::rules::{self, RuleExposure};

use super::types::{
    MetaDisclosureLevel, MetaSkill, MetaSkillSliceRef, PinPolicy, PinStrategy, SliceCondition,
    SourceSnapshot,
};

type SliceKey = (String, String);

/// Result of loading a meta-skill.
#[derive(Debug)]
pub struct MetaSkillLoadResult {
    /// The meta-skill that was loaded.
    pub meta_skill_id: String,
    /// All resolved slices with their content.
    pub slices: Vec<ResolvedSlice>,
    /// Total tokens used.
    pub tokens_used: usize,
    /// Slices that were skipped (conditions not met or budget exceeded).
    pub skipped: Vec<SkippedSlice>,
    /// Packed content ready for use.
    pub packed_content: String,
    /// Resolution and overlay diagnostics from the source skills.
    pub warnings: Vec<String>,
    /// Exact delivered rule identities, scoped to each effective source skill.
    pub rule_exposures: BTreeMap<String, Vec<RuleExposure>>,
}

/// A resolved slice from a meta-skill.
#[derive(Debug, Clone)]
pub struct ResolvedSlice {
    pub skill_id: String,
    pub slice_id: String,
    pub content: String,
    pub token_estimate: usize,
    pub priority: u8,
    pub required: bool,
    packing: SlicePackingMetadata,
}

impl ResolvedSlice {
    /// Recipe priority and required flags may differ, but shared source content
    /// must retain the same safety and packing semantics throughout a plan.
    pub(crate) fn same_source_snapshot(&self, other: &Self) -> bool {
        self.skill_id == other.skill_id
            && self.slice_id == other.slice_id
            && self.content == other.content
            && self.token_estimate == other.token_estimate
            && self.packing.slice_type == other.packing.slice_type
            && self.packing.utility_score.to_bits() == other.packing.utility_score.to_bits()
            && self.packing.coverage_group == other.packing.coverage_group
            && self.packing.tags == other.packing.tags
    }

    pub(crate) const fn slice_type(&self) -> SliceType {
        self.packing.slice_type
    }

    pub(crate) fn coverage_group(&self) -> Option<&str> {
        self.packing.coverage_group.as_deref()
    }

    pub(crate) fn planning_score(&self, mode: crate::core::disclosure::PackMode) -> f32 {
        crate::core::packing::score_slice(
            &SkillSlice {
                id: self.slice_id.clone(),
                slice_type: self.packing.slice_type,
                token_estimate: self.token_estimate,
                utility_score: self.packing.utility_score,
                coverage_group: self.packing.coverage_group.clone(),
                tags: self.packing.tags.clone(),
                requires: Vec::new(),
                condition: None,
                section_title: None,
                content: String::new(),
            },
            mode,
        )
    }

    pub(crate) fn is_critical(&self) -> bool {
        self.packing.slice_type == SliceType::Policy
            || (self.packing.slice_type == SliceType::Rule
                && (self.slice_id.to_ascii_lowercase().starts_with("critical")
                    || self
                        .packing
                        .tags
                        .iter()
                        .any(|tag| tag.eq_ignore_ascii_case("critical"))
                    || self.content.contains("CRITICAL RULE")))
    }
}

/// Canonical scoring metadata retained when a source becomes part of a task kit.
/// The rendered content remains in `ResolvedSlice`, without a second copy here.
#[derive(Debug, Clone)]
struct SlicePackingMetadata {
    slice_type: SliceType,
    utility_score: f32,
    coverage_group: Option<String>,
    tags: Vec<String>,
    source_aliases: Vec<String>,
}

impl From<&SkillSlice> for SlicePackingMetadata {
    fn from(slice: &SkillSlice) -> Self {
        Self {
            slice_type: slice.slice_type,
            utility_score: slice.utility_score,
            coverage_group: slice.coverage_group.clone(),
            tags: slice.tags.clone(),
            source_aliases: Vec::new(),
        }
    }
}

/// A slice that was skipped during loading.
#[derive(Debug, Clone)]
pub struct SkippedSlice {
    pub skill_id: String,
    pub slice_id: Option<String>,
    pub reason: SkipReason,
}

/// A conditional relationship established while resolving slice references.
#[derive(Debug, Clone)]
struct SliceDependency {
    dependent: SliceKey,
    prerequisite: SliceKey,
}

#[derive(Debug, Clone)]
struct SliceSelection {
    slices: Vec<ResolvedSlice>,
    roots: HashSet<String>,
    dependencies: Vec<SliceDependency>,
    skipped: Vec<SkippedSlice>,
}

/// A reference is one reason to include a fragment. Its conditions require
/// presence, not instruction ordering: a provider may also be explicitly
/// referenced after the source that already depends on it.
#[derive(Debug, Clone)]
struct RequestedRoot {
    key: SliceKey,
    prerequisites: Vec<SliceKey>,
    required: bool,
}

/// Effective provider names and failures for one request. Failed catalog names
/// remain known, so they cannot accidentally be interpreted as PATH binaries.
#[derive(Default)]
struct DependencyCatalog {
    known_references: HashSet<String>,
    references: HashMap<String, String>,
    reference_warnings: HashMap<String, Vec<String>>,
    providers: HashMap<String, Vec<String>>,
    known: HashSet<String>,
    unavailable: HashMap<String, String>,
    warnings: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default)]
struct SkillDependencyPlan {
    selections: HashMap<String, SliceSelection>,
    ordered: Vec<String>,
    edges: Vec<(String, String)>,
    providers: HashMap<String, String>,
    warnings: HashMap<String, Vec<String>>,
}

#[derive(Default)]
struct SourcePins {
    exact: Option<String>,
    versions: HashMap<String, Vec<String>>,
    locked: Option<(PinPolicy, BTreeMap<String, SourceSnapshot>)>,
}

impl SourcePins {
    fn from_strategy(strategy: &PinStrategy, mut canonicalize: impl FnMut(&str) -> String) -> Self {
        let mut pins = Self::default();
        match strategy {
            PinStrategy::ExactVersion(version) => pins.exact = Some(version.clone()),
            PinStrategy::PerSkill(versions) => {
                for (reference, version) in versions {
                    pins.versions
                        .entry(canonicalize(reference))
                        .or_default()
                        .push(version.clone());
                }
            }
            PinStrategy::Locked { policy, sources } => {
                // Snapshots belong to their authored canonical identities.
                // An alias retarget must never transfer a content baseline.
                pins.locked = Some((*policy, sources.clone()));
            }
            PinStrategy::LatestCompatible
            | PinStrategy::FloatingMajor
            | PinStrategy::LocalInstalled => {}
        }
        pins
    }
}

struct PrerequisiteContext<'a, 'b> {
    package_versions: &'a [PackageVersion],
    specs: &'a HashMap<String, SkillSpec>,
    catalog: &'a DependencyCatalog,
    conditions: &'a ConditionContext<'b>,
    mode: DependencyLoadMode,
    pins: &'a SourcePins,
}

/// Reason a slice was skipped.
#[derive(Debug, Clone)]
pub enum SkipReason {
    ConditionNotMet(String),
    BudgetExceeded,
    SkillNotFound,
    SliceNotFound,
    ResolutionError(String),
}

/// Context for condition evaluation.
pub struct ConditionContext<'a> {
    pub working_dir: &'a Path,
    pub tech_stacks: &'a [String],
    pub loaded_slices: &'a HashSet<(String, String)>,
}

impl ConditionContext<'_> {
    #[must_use]
    pub fn evaluate(&self, condition: &SliceCondition) -> bool {
        match condition {
            SliceCondition::TechStack { value } => self
                .tech_stacks
                .iter()
                .any(|s| s.eq_ignore_ascii_case(value)),
            SliceCondition::FileExists { value } => {
                if is_safe_relative_path(value) {
                    crate::core::skill::project_file_matches(self.working_dir, value)
                } else {
                    false
                }
            }
            SliceCondition::EnvVar { value } => std::env::var(value).is_ok(),
            SliceCondition::DependsOn { skill_id, slice_id } => self
                .loaded_slices
                .contains(&(skill_id.clone(), slice_id.clone())),
        }
    }

    #[must_use]
    pub fn evaluate_all(&self, conditions: &[SliceCondition]) -> bool {
        conditions.iter().all(|c| self.evaluate(c))
    }
}

fn is_safe_relative_path(path_str: &str) -> bool {
    let path = Path::new(path_str);
    if path.is_absolute() {
        return false;
    }
    for component in path.components() {
        match component {
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return false;
            }
            _ => {}
        }
    }
    true
}

/// Manager for loading and resolving meta-skills.
pub struct MetaSkillManager<'a> {
    ctx: &'a AppContext,
    package_versions: &'a [PackageVersion],
    /// Automatic discovery may choose only these canonical sources. Explicit
    /// manual compositions keep the unrestricted default.
    allowed_sources: Option<&'a HashSet<String>>,
}

impl<'a> MetaSkillManager<'a> {
    #[must_use]
    pub const fn new(ctx: &'a AppContext) -> Self {
        Self {
            ctx,
            package_versions: &[],
            allowed_sources: None,
        }
    }

    #[must_use]
    pub(crate) const fn with_package_versions(mut self, versions: &'a [PackageVersion]) -> Self {
        self.package_versions = versions;
        self
    }

    #[must_use]
    pub(crate) const fn with_allowed_sources(mut self, sources: &'a HashSet<String>) -> Self {
        self.allowed_sources = Some(sources);
        self
    }

    fn source_allowed(&self, id: &str) -> bool {
        self.allowed_sources
            .is_none_or(|sources| sources.contains(id))
    }

    /// Load a meta-skill and resolve all slices.
    pub fn load(
        &self,
        meta_skill: &MetaSkill,
        budget: &TokenBudget,
        condition_ctx: &ConditionContext,
    ) -> Result<MetaSkillLoadResult> {
        self.load_with_dependencies(meta_skill, budget, condition_ctx, DependencyLoadMode::Auto)
    }

    /// Resolve source prerequisites before selecting any content. Their
    /// disclosure shares the kit's budget, contracts, and source attribution.
    pub fn load_with_dependencies(
        &self,
        meta_skill: &MetaSkill,
        budget: &TokenBudget,
        condition_ctx: &ConditionContext,
        dependency_mode: DependencyLoadMode,
    ) -> Result<MetaSkillLoadResult> {
        let previously_loaded: HashSet<_> = condition_ctx
            .loaded_slices
            .iter()
            .filter_map(|(source, slice)| {
                let canonical = resolve_skill_reference(&self.ctx.db, source)
                    .ok()
                    .flatten()
                    .map_or_else(|| source.clone(), |resolved| resolved.skill.id);
                self.source_allowed(&canonical)
                    .then(|| (canonical, slice.clone()))
            })
            .collect();
        let condition_ctx = &ConditionContext {
            working_dir: condition_ctx.working_dir,
            tech_stacks: condition_ctx.tech_stacks,
            loaded_slices: &previously_loaded,
        };
        let pins = self.canonical_pins(&meta_skill.pin_strategy);
        let locked = pins.locked.is_some();
        let mut resolved_slices: Vec<ResolvedSlice> = Vec::new();
        let mut resolved_positions: HashMap<(String, String), usize> = HashMap::new();
        let mut skipped = Vec::new();
        let mut warnings = Vec::new();
        if let Some(warning) = Self::unanchored_pin_warning(meta_skill) {
            warnings.push(warning);
        }
        let mut loaded_slice_keys: HashSet<(String, String)> = condition_ctx.loaded_slices.clone();
        let mut parsed_skills_cache: HashMap<String, SkillSpec> = HashMap::new();
        let mut slice_dependencies = Vec::new();
        let mut requested_roots = Vec::new();
        let mut dependency_catalog = None;
        let mut chosen_providers = HashMap::new();
        let mut requirement_checker = MetadataRequirementChecker::default();
        let mut reference_warnings: HashMap<String, Vec<String>> = HashMap::new();
        let mut presence_paths: HashMap<SliceKey, Vec<Vec<SliceKey>>> = HashMap::new();

        for requested_ref in &meta_skill.slices {
            let slice_ref = match self.canonical_slice_reference(
                requested_ref,
                condition_ctx,
                &loaded_slice_keys,
                &mut reference_warnings,
            ) {
                Ok(Some(reference)) => reference,
                Ok(None) => {
                    skipped.push(SkippedSlice {
                        skill_id: requested_ref.skill_id.clone(),
                        slice_id: None,
                        reason: SkipReason::ConditionNotMet("conditions not satisfied".into()),
                    });
                    continue;
                }
                Err(error) => {
                    if requested_ref.required || locked {
                        return Err(error);
                    }
                    skipped.push(SkippedSlice {
                        skill_id: requested_ref.skill_id.clone(),
                        slice_id: None,
                        reason: SkipReason::ResolutionError(error.to_string()),
                    });
                    continue;
                }
            };
            let resolution = self.resolve_slice_ref(
                &slice_ref,
                &pins,
                condition_ctx,
                &loaded_slice_keys,
                &mut parsed_skills_cache,
                &mut warnings,
            );

            match resolution {
                SliceResolution::Resolved(mut selection) => {
                    // An inactive reference must not force its metadata
                    // prerequisites, tools, or policies into the kit.
                    if selection.roots.is_empty() {
                        skipped.extend(selection.skipped);
                        continue;
                    }

                    let metadata = &parsed_skills_cache[&slice_ref.skill_id].metadata;
                    let mut environment = metadata.clone();
                    environment
                        .requires
                        .retain(|requirement| is_environment_requirement(requirement));
                    let report = requirement_checker.check(&environment, &HashSet::new());
                    let mut dependency_error = None;
                    if !report.satisfied {
                        if dependency_mode == DependencyLoadMode::Off {
                            warnings.push(format!("{}: {}", slice_ref.skill_id, report.summary()));
                        } else {
                            dependency_error = Some(report.summary());
                        }
                    }

                    let needs_catalog = metadata.requires.iter().any(|requirement| {
                        !requirement.trim().is_empty() && !is_environment_requirement(requirement)
                    });
                    if dependency_error.is_none()
                        && dependency_mode != DependencyLoadMode::Off
                        && needs_catalog
                    {
                        if dependency_catalog.is_none() {
                            dependency_catalog =
                                Some(self.build_dependency_catalog(&mut parsed_skills_cache)?);
                        }
                        let prerequisites = PrerequisiteContext {
                            package_versions: self.package_versions,
                            specs: &parsed_skills_cache,
                            catalog: dependency_catalog.as_ref().expect("catalog initialized"),
                            conditions: condition_ctx,
                            mode: dependency_mode,
                            pins: &pins,
                        };
                        match prerequisites.resolve(&slice_ref.skill_id, &chosen_providers) {
                            Ok(plan) => {
                                chosen_providers = plan.providers.clone();
                                for (source, messages) in &plan.warnings {
                                    reference_warnings
                                        .entry(source.clone())
                                        .or_default()
                                        .extend(messages.iter().cloned());
                                }
                                Self::merge_skill_prerequisites(&mut selection, &plan, &slice_ref);
                            }
                            Err(message) => dependency_error = Some(message),
                        }
                    }

                    if let Some(message) = dependency_error {
                        if slice_ref.required || locked {
                            return Err(MsError::ValidationFailed(format!(
                                "required source '{}' has unavailable prerequisites: {message}",
                                slice_ref.skill_id
                            )));
                        }
                        warnings.push(format!(
                            "optional source '{}' omitted: {message}",
                            slice_ref.skill_id
                        ));
                        skipped.push(SkippedSlice {
                            skill_id: slice_ref.skill_id.clone(),
                            slice_id: None,
                            reason: SkipReason::ResolutionError(message),
                        });
                        continue;
                    }

                    let roots = Self::reference_roots(&selection, &slice_ref);
                    let presence = roots
                        .first()
                        .map(|root| root.prerequisites.clone())
                        .unwrap_or_default();
                    for slice in &selection.slices {
                        let paths = presence_paths
                            .entry((slice.skill_id.clone(), slice.slice_id.clone()))
                            .or_default();
                        if !paths.contains(&presence) {
                            paths.push(presence.clone());
                        }
                    }
                    requested_roots.extend(roots);
                    slice_dependencies.extend(selection.dependencies);
                    skipped.extend(selection.skipped);
                    for slice in selection.slices {
                        let key = (slice.skill_id.clone(), slice.slice_id.clone());
                        loaded_slice_keys.insert(key.clone());
                        if let Some(&position) = resolved_positions.get(&key) {
                            let existing = &mut resolved_slices[position];
                            existing.required |= slice.required;
                            existing.priority = existing.priority.max(slice.priority);
                        } else {
                            resolved_positions.insert(key, resolved_slices.len());
                            resolved_slices.push(slice);
                        }
                    }
                }
                SliceResolution::Skipped(skip) => {
                    if (slice_ref.required || locked)
                        && !matches!(skip.reason, SkipReason::ConditionNotMet(_))
                    {
                        return Err(MsError::ValidationFailed(format!(
                            "required source '{}' could not be loaded: {:?}",
                            slice_ref.skill_id, skip.reason
                        )));
                    }
                    skipped.push(skip);
                }
            }
        }

        Self::expand_reference_requirements(
            &mut requested_roots,
            &presence_paths,
            condition_ctx.loaded_slices,
        )?;

        if budget.contract.is_some() {
            // Saved contracts may still use a retired or aliased source name.
            // Match complete spellings later, since either ID can contain ':'.
            for alias in self.ctx.db.list_aliases(None)? {
                if let Ok(Some(resolved)) = resolve_skill_reference(&self.ctx.db, &alias.alias)
                    && !resolved.skill.is_deprecated
                {
                    for slice in resolved_slices
                        .iter_mut()
                        .filter(|slice| slice.skill_id == resolved.skill.id)
                    {
                        slice.packing.source_aliases.push(alias.alias.clone());
                    }
                }
            }
        }

        let source_ids: HashSet<_> = resolved_slices
            .iter()
            .map(|slice| slice.skill_id.clone())
            .collect();
        for source_id in source_ids {
            let spec = parsed_skills_cache.get(&source_id).ok_or_else(|| {
                MsError::ValidationFailed(format!("missing resolved source {source_id}"))
            })?;
            let weights = rules::calibrated_weights(&self.ctx.db, spec)?;
            for slice in resolved_slices
                .iter_mut()
                .filter(|slice| slice.skill_id == source_id)
            {
                if let Some(weight) = weights.get(&slice.slice_id) {
                    slice.packing.utility_score =
                        (slice.packing.utility_score * weight).clamp(0.0, 1.0);
                }
            }
        }

        // A prerequisite inherits the priority and required status of its
        // dependent, so it cannot be demoted by another, optional reference.
        resolved_slices.sort_by(|a, b| {
            b.required
                .cmp(&a.required)
                .then_with(|| b.priority.cmp(&a.priority))
        });
        requested_roots.sort_by_key(|root| {
            resolved_slices
                .iter()
                .position(|slice| slice.skill_id == root.key.0 && slice.slice_id == root.key.1)
                .unwrap_or(usize::MAX)
        });

        let mut packed_slices = if let Some(contract) = &budget.contract {
            Self::pack_with_contract(
                meta_skill,
                &resolved_slices,
                &slice_dependencies,
                condition_ctx.loaded_slices,
                &requested_roots,
                budget,
                contract,
                &mut skipped,
            )?
        } else {
            // Uncontracted kits retain their curated priority ordering and
            // exact rendered-budget accounting.
            Self::pack_closed_within_budget(
                meta_skill,
                &resolved_slices,
                &slice_dependencies,
                condition_ctx.loaded_slices,
                &requested_roots,
                budget.tokens,
                &mut skipped,
            )?
        };

        // Never leave optional guidance without its source policies or
        // transitive prerequisites. Removing one can make another incomplete.
        loop {
            let previous_count = packed_slices.len();
            Self::omit_unsafe_optional_sources(&resolved_slices, &mut packed_slices, &mut skipped)?;
            Self::omit_incomplete_optional_slices(
                &mut packed_slices,
                &slice_dependencies,
                condition_ctx.loaded_slices,
                &mut skipped,
            );
            if previous_count == packed_slices.len() {
                break;
            }
        }
        Self::validate_packed_dependencies(
            &packed_slices,
            &slice_dependencies,
            condition_ctx.loaded_slices,
        )?;

        Self::order_packed_slices(&mut packed_slices, &slice_dependencies)?;
        let sources: HashSet<_> = packed_slices.iter().map(|slice| &slice.skill_id).collect();
        for source in &sources {
            if let Some(messages) = reference_warnings.get(*source) {
                warnings.extend(messages.iter().cloned());
            }
        }
        if let Some(catalog) = dependency_catalog {
            for source in sources {
                if let Some(source_warnings) = catalog.warnings.get(source) {
                    warnings.extend(source_warnings.iter().cloned());
                }
            }
        }
        warnings.sort();
        warnings.dedup();

        let packed_content = Self::render_packed_content(&packed_slices, meta_skill);
        let tokens_used = packed_content.len().div_ceil(4);
        if tokens_used > budget.tokens {
            return Err(MsError::ValidationFailed(format!(
                "rendered meta-skill needs {tokens_used} tokens but budget is {}",
                budget.tokens
            )));
        }

        let mut rule_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for slice in &packed_slices {
            if matches!(
                slice.packing.slice_type,
                SliceType::Rule | SliceType::Policy
            ) {
                rule_ids
                    .entry(slice.skill_id.clone())
                    .or_default()
                    .push(slice.slice_id.clone());
            }
        }
        let rule_exposures = rule_ids
            .into_iter()
            .map(|(skill_id, ids)| {
                let spec = parsed_skills_cache.get(&skill_id).ok_or_else(|| {
                    MsError::ValidationFailed(format!("missing disclosed source {skill_id}"))
                })?;
                Ok((skill_id, rules::capture_exposures(spec, &ids)?))
            })
            .collect::<Result<_>>()?;

        Ok(MetaSkillLoadResult {
            meta_skill_id: meta_skill.id.clone(),
            slices: packed_slices,
            tokens_used,
            skipped,
            packed_content,
            warnings,
            rule_exposures,
        })
    }

    fn canonical_slice_reference(
        &self,
        reference: &MetaSkillSliceRef,
        context: &ConditionContext,
        loaded: &HashSet<SliceKey>,
        warnings: &mut HashMap<String, Vec<String>>,
    ) -> Result<Option<MetaSkillSliceRef>> {
        // Context gates are evaluated before looking up the source or its
        // pins. An inactive reference may intentionally name an absent skill.
        if reference.conditions.iter().any(|condition| {
            !matches!(condition, SliceCondition::DependsOn { .. }) && !context.evaluate(condition)
        }) {
            return Ok(None);
        }
        let mut canonical = reference.clone();
        for condition in &mut canonical.conditions {
            if let SliceCondition::DependsOn { skill_id, .. } = condition {
                match resolve_skill_reference(&self.ctx.db, skill_id) {
                    Ok(Some(resolved)) if !resolved.skill.is_deprecated => {
                        *skill_id = resolved.skill.id;
                    }
                    Ok(None) => {}
                    // An unavailable prerequisite is an unmet condition,
                    // not a reason to look up this inactive source.
                    Ok(Some(_)) | Err(_) => return Ok(None),
                }
            }
        }
        let context = ConditionContext {
            working_dir: context.working_dir,
            tech_stacks: context.tech_stacks,
            loaded_slices: loaded,
        };
        if !context.evaluate_all(&canonical.conditions) {
            return Ok(None);
        }
        let resolved = resolve_skill_reference(&self.ctx.db, &reference.skill_id)?
            .ok_or_else(|| MsError::SkillNotFound(reference.skill_id.clone()))?;
        if resolved.skill.is_deprecated {
            return Err(MsError::ValidationFailed(format!(
                "source '{}' is deprecated without an active replacement",
                reference.skill_id
            )));
        }
        if !self.source_allowed(&resolved.skill.id) {
            return Err(MsError::ValidationFailed(format!(
                "source '{}' is unavailable for automatic disclosure",
                resolved.skill.id
            )));
        }
        canonical.skill_id = resolved.skill.id;
        warnings
            .entry(canonical.skill_id.clone())
            .or_default()
            .extend(resolved.warnings);
        Ok(Some(canonical))
    }

    fn canonical_pins(&self, pins: &PinStrategy) -> SourcePins {
        SourcePins::from_strategy(pins, |reference| {
            // Unused or inactive references must not fail a load just
            // because their pin names an unavailable alias.
            resolve_skill_reference(&self.ctx.db, reference)
                .ok()
                .flatten()
                .map_or_else(|| reference.to_string(), |resolved| resolved.skill.id)
        })
    }

    pub(crate) fn unanchored_pin_warning(meta: &MetaSkill) -> Option<String> {
        matches!(
            meta.pin_strategy,
            PinStrategy::LatestCompatible | PinStrategy::FloatingMajor
        )
        .then(|| {
            format!(
                "meta-skill '{}' has a legacy version policy without a saved baseline; \
                 version/content drift is NOT enforced. Run `ms meta pin {} --policy {}` \
                 to capture a baseline",
                meta.id,
                meta.id,
                if matches!(meta.pin_strategy, PinStrategy::FloatingMajor) {
                    "major"
                } else {
                    "compatible"
                }
            )
        })
    }

    fn reference_roots(
        selection: &SliceSelection,
        reference: &MetaSkillSliceRef,
    ) -> Vec<RequestedRoot> {
        // Use source order, not a HashSet iteration, when several roots share
        // the same priority and only one complete closure fits.
        selection
            .slices
            .iter()
            .filter(|slice| {
                slice.skill_id == reference.skill_id && selection.roots.contains(&slice.slice_id)
            })
            .map(|slice| {
                let key = (slice.skill_id.clone(), slice.slice_id.clone());
                let prerequisites = reference
                    .conditions
                    .iter()
                    .filter_map(|condition| {
                        if let SliceCondition::DependsOn { skill_id, slice_id } = condition {
                            let prerequisite = (skill_id.clone(), slice_id.clone());
                            Some(prerequisite)
                        } else {
                            None
                        }
                    })
                    .collect();
                RequestedRoot {
                    key,
                    prerequisites,
                    required: reference.required,
                }
            })
            .collect()
    }

    fn expand_reference_requirements(
        roots: &mut [RequestedRoot],
        paths: &HashMap<SliceKey, Vec<Vec<SliceKey>>>,
        previously_loaded: &HashSet<SliceKey>,
    ) -> Result<()> {
        fn support(
            key: &SliceKey,
            paths: &HashMap<SliceKey, Vec<Vec<SliceKey>>>,
            loaded: &HashSet<SliceKey>,
            ancestors: &HashSet<SliceKey>,
        ) -> Result<HashSet<SliceKey>> {
            if loaded.contains(key) {
                return Ok(HashSet::new());
            }
            if ancestors.contains(key) || ancestors.len() > 100 {
                return Err(MsError::ValidationFailed(format!(
                    "cyclic or excessively deep reference conditions at '{}:{}'",
                    key.0, key.1
                )));
            }
            let mut alternatives = paths.get(key).cloned().ok_or_else(|| {
                MsError::ValidationFailed(format!(
                    "reference condition requires unavailable fragment '{}:{}'",
                    key.0, key.1
                ))
            })?;
            alternatives.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
            let mut ancestors = ancestors.clone();
            ancestors.insert(key.clone());
            let mut last_error = None;
            for prerequisites in alternatives {
                let mut required = HashSet::from([key.clone()]);
                let mut error = None;
                for prerequisite in prerequisites {
                    match support(&prerequisite, paths, loaded, &ancestors) {
                        Ok(closure) => required.extend(closure),
                        Err(reason) => {
                            error = Some(reason);
                            break;
                        }
                    }
                }
                if let Some(error) = error {
                    last_error = Some(error);
                } else {
                    return Ok(required);
                }
            }
            Err(last_error.unwrap_or_else(|| {
                MsError::ValidationFailed(format!(
                    "reference condition has no supported loading path for '{}:{}'",
                    key.0, key.1
                ))
            }))
        }

        for root in roots {
            let mut required = HashSet::new();
            for prerequisite in &root.prerequisites {
                required.extend(support(
                    prerequisite,
                    paths,
                    previously_loaded,
                    &HashSet::new(),
                )?);
            }
            root.prerequisites = required.into_iter().collect();
            root.prerequisites.sort();
        }
        Ok(())
    }

    fn resolve_slice_ref(
        &self,
        slice_ref: &MetaSkillSliceRef,
        pin_strategy: &SourcePins,
        condition_ctx: &ConditionContext,
        loaded_slices: &HashSet<(String, String)>,
        parsed_skills_cache: &mut HashMap<String, SkillSpec>,
        warnings: &mut Vec<String>,
    ) -> SliceResolution {
        if !slice_ref.conditions.is_empty() {
            let updated_ctx = ConditionContext {
                working_dir: condition_ctx.working_dir,
                tech_stacks: condition_ctx.tech_stacks,
                loaded_slices,
            };
            if !updated_ctx.evaluate_all(&slice_ref.conditions) {
                return SliceResolution::Skipped(SkippedSlice {
                    skill_id: slice_ref.skill_id.clone(),
                    slice_id: None,
                    reason: SkipReason::ConditionNotMet("conditions not satisfied".to_string()),
                });
            }
        }

        if let Err(error) =
            self.cache_source_spec(&slice_ref.skill_id, parsed_skills_cache, warnings)
        {
            return SliceResolution::Skipped(SkippedSlice {
                skill_id: slice_ref.skill_id.clone(),
                slice_id: None,
                reason: match error {
                    MsError::SkillNotFound(_) => SkipReason::SkillNotFound,
                    _ => SkipReason::ResolutionError(error.to_string()),
                },
            });
        }

        let spec = &parsed_skills_cache[&slice_ref.skill_id];
        if let Err(message) = Self::check_source_version(spec, pin_strategy) {
            return SliceResolution::Skipped(SkippedSlice {
                skill_id: slice_ref.skill_id.clone(),
                slice_id: None,
                reason: SkipReason::ResolutionError(message),
            });
        }
        if pin_strategy.locked.is_some() {
            let available: HashSet<_> = SkillSlicer::slice(spec)
                .slices
                .into_iter()
                .map(|slice| slice.id)
                .collect();
            if let Some(id) = slice_ref
                .slice_ids
                .iter()
                .find(|id| !available.contains(*id))
            {
                return SliceResolution::Skipped(SkippedSlice {
                    skill_id: slice_ref.skill_id.clone(),
                    slice_id: Some(id.clone()),
                    reason: SkipReason::SliceNotFound,
                });
            }
        }
        Self::select_source_slices(
            slice_ref,
            SkillSlicer::slice(spec).slices,
            condition_ctx,
            self.package_versions,
        )
    }

    fn select_source_slices(
        slice_ref: &MetaSkillSliceRef,
        all_slices: Vec<SkillSlice>,
        condition_ctx: &ConditionContext,
        versions: &[PackageVersion],
    ) -> SliceResolution {
        let active_ids: HashSet<&str> = all_slices
            .iter()
            .filter(|slice| {
                slice.condition.as_ref().is_none_or(|predicate| {
                    predicate.evaluate_for(condition_ctx.working_dir, versions)
                })
            })
            .map(|slice| slice.id.as_str())
            .collect();

        if slice_ref.required {
            if let Some(missing) = slice_ref
                .slice_ids
                .iter()
                .find(|id| !all_slices.iter().any(|slice| &slice.id == *id))
            {
                return SliceResolution::Skipped(SkippedSlice {
                    skill_id: slice_ref.skill_id.clone(),
                    slice_id: Some(missing.clone()),
                    reason: SkipReason::SliceNotFound,
                });
            }
        }

        let mut selected_slices = if slice_ref.slice_ids.is_empty() {
            Self::select_by_level(&all_slices, slice_ref.level)
        } else {
            all_slices
                .iter()
                .filter(|slice| slice_ref.slice_ids.contains(&slice.id))
                .cloned()
                .collect()
        };

        if selected_slices.is_empty() && !slice_ref.slice_ids.is_empty() {
            return SliceResolution::Skipped(SkippedSlice {
                skill_id: slice_ref.skill_id.clone(),
                slice_id: slice_ref.slice_ids.first().cloned(),
                reason: SkipReason::SliceNotFound,
            });
        }

        let roots = selected_slices
            .iter()
            .filter(|slice| active_ids.contains(slice.id.as_str()))
            .map(|slice| slice.id.clone())
            .collect::<HashSet<_>>();

        // Selecting individual rules must not remove the source's safety
        // invariants. Inactive policies still obey their context predicates.
        for policy in all_slices
            .iter()
            .filter(|slice| !roots.is_empty() && slice.slice_type == SliceType::Policy)
        {
            if !selected_slices.iter().any(|slice| slice.id == policy.id) {
                selected_slices.push(policy.clone());
            }
        }

        let mut selection = SliceSelection {
            slices: Vec::new(),
            roots,
            dependencies: Vec::new(),
            skipped: Vec::new(),
        };
        let mut selected_ids = HashSet::new();
        for slice in &selected_slices {
            if !active_ids.contains(slice.id.as_str()) {
                selection.skipped.push(SkippedSlice {
                    skill_id: slice_ref.skill_id.clone(),
                    slice_id: Some(slice.id.clone()),
                    reason: SkipReason::ConditionNotMet("slice predicate not satisfied".into()),
                });
                continue;
            }

            let closure = match Self::slice_dependency_closure(
                &slice.id,
                &all_slices,
                &active_ids,
                &slice_ref.skill_id,
                condition_ctx.loaded_slices,
            ) {
                Ok(closure) => closure,
                Err(message) => {
                    let skip = SkippedSlice {
                        skill_id: slice_ref.skill_id.clone(),
                        slice_id: Some(slice.id.clone()),
                        reason: SkipReason::ResolutionError(message),
                    };
                    if slice_ref.required || slice.slice_type == SliceType::Policy {
                        return SliceResolution::Skipped(skip);
                    }
                    selection.skipped.push(skip);
                    continue;
                }
            };

            for selected in closure {
                if !selected_ids.insert(selected.id.clone()) {
                    continue;
                }
                for prerequisite in &selected.requires {
                    selection.dependencies.push(SliceDependency {
                        dependent: (slice_ref.skill_id.clone(), selected.id.clone()),
                        prerequisite: (slice_ref.skill_id.clone(), prerequisite.clone()),
                    });
                }
                selection.slices.push(ResolvedSlice {
                    skill_id: slice_ref.skill_id.clone(),
                    slice_id: selected.id.clone(),
                    content: selected.content.clone(),
                    token_estimate: selected.token_estimate,
                    priority: slice_ref.priority,
                    required: slice_ref.required,
                    packing: SlicePackingMetadata::from(selected),
                });
            }
        }

        selection.roots.retain(|id| selected_ids.contains(id));
        if selection.roots.is_empty() {
            selection.slices.clear();
            selection.dependencies.clear();
        }
        SliceResolution::Resolved(selection)
    }

    /// Expand local slice prerequisites in dependency order without recursion.
    fn slice_dependency_closure<'s>(
        root_id: &str,
        slices: &'s [SkillSlice],
        active_ids: &HashSet<&str>,
        skill_id: &str,
        previously_loaded: &HashSet<(String, String)>,
    ) -> std::result::Result<Vec<&'s SkillSlice>, String> {
        let by_id: HashMap<&str, &SkillSlice> = slices
            .iter()
            .map(|slice| (slice.id.as_str(), slice))
            .collect();
        let root = by_id
            .get(root_id)
            .ok_or_else(|| format!("missing slice '{root_id}'"))?;
        let mut stack = vec![(*root, false)];
        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        let mut ordered = Vec::new();

        while let Some((slice, expanded)) = stack.pop() {
            if visited.contains(slice.id.as_str()) {
                continue;
            }
            if expanded {
                visiting.remove(slice.id.as_str());
                visited.insert(slice.id.as_str());
                ordered.push(slice);
                continue;
            }
            if !visiting.insert(slice.id.as_str()) {
                return Err(format!("slice dependency cycle at '{}'", slice.id));
            }
            if !active_ids.contains(slice.id.as_str()) {
                return Err(format!(
                    "slice '{root_id}' requires inactive slice '{}'",
                    slice.id
                ));
            }

            stack.push((slice, true));
            for dependency in slice.requires.iter().rev() {
                if previously_loaded.contains(&(skill_id.to_string(), dependency.clone())) {
                    continue;
                }
                let prerequisite = by_id.get(dependency.as_str()).ok_or_else(|| {
                    format!("slice '{}' requires missing slice '{dependency}'", slice.id)
                })?;
                stack.push((*prerequisite, false));
            }
        }

        Ok(ordered)
    }

    fn select_by_level(
        slices: &[SkillSlice],
        level: Option<MetaDisclosureLevel>,
    ) -> Vec<SkillSlice> {
        use crate::core::skill::SliceType;

        let level = level.unwrap_or(MetaDisclosureLevel::Core);

        slices
            .iter()
            .filter(|s| {
                match level {
                    MetaDisclosureLevel::Core => {
                        matches!(s.slice_type, SliceType::Overview | SliceType::Policy)
                    }
                    MetaDisclosureLevel::Extended => {
                        matches!(
                            s.slice_type,
                            SliceType::Overview
                                | SliceType::Policy
                                | SliceType::Example
                                | SliceType::Command
                        )
                    }
                    MetaDisclosureLevel::Deep => {
                        // Include all slice types
                        true
                    }
                }
            })
            .cloned()
            .collect()
    }

    /// Explicitly capture the effective sources, including the providers the
    /// normal prerequisite resolver would choose. Loading never creates pins.
    pub(crate) fn capture_pins(
        &self,
        meta: &MetaSkill,
        policy: PinPolicy,
        working_dir: &Path,
    ) -> Result<PinStrategy> {
        let specs = self.pin_sources(meta, working_dir, &SourcePins::default())?;
        let mut sources = BTreeMap::new();
        for (id, spec) in specs {
            if policy != PinPolicy::Content {
                Self::parse_pin_version(&id, &spec.metadata.version)
                    .map_err(MsError::ValidationFailed)?;
            }
            sources.insert(id, Self::snapshot_source(&spec)?);
        }
        Ok(PinStrategy::Locked { policy, sources })
    }

    /// Validate the complete authored kit, including inactive source references.
    /// Normal loading checks only active references and their actual providers.
    pub(crate) fn validate_pins(&self, meta: &MetaSkill, working_dir: &Path) -> Result<()> {
        if !matches!(meta.pin_strategy, PinStrategy::Locked { .. }) {
            return Ok(());
        }
        let pins = self.canonical_pins(&meta.pin_strategy);
        for spec in self.pin_sources(meta, working_dir, &pins)?.values() {
            Self::check_source_version(spec, &pins).map_err(MsError::ValidationFailed)?;
        }
        Ok(())
    }

    /// Resolve every authored source and its chosen prerequisites for portable
    /// distribution, including references inactive in the exporting project.
    /// Return the effective composed, overlaid specs only after enforcing the
    /// existing pins; exporting must never silently capture a fresh baseline.
    pub(crate) fn export_sources(
        &self,
        meta: &MetaSkill,
        working_dir: &Path,
    ) -> Result<BTreeMap<String, SkillSpec>> {
        meta.validate()?;
        let pins = self.canonical_pins(&meta.pin_strategy);
        let sources = self.pin_sources(meta, working_dir, &pins)?;
        for source in sources.values() {
            Self::check_source_version(source, &pins).map_err(MsError::ValidationFailed)?;
        }
        Ok(sources)
    }

    fn pin_sources(
        &self,
        meta: &MetaSkill,
        working_dir: &Path,
        pins: &SourcePins,
    ) -> Result<BTreeMap<String, SkillSpec>> {
        let mut cache = HashMap::new();
        let mut roots = Vec::new();
        for reference in &meta.slices {
            let source = resolve_skill_reference(&self.ctx.db, &reference.skill_id)?
                .ok_or_else(|| MsError::SkillNotFound(reference.skill_id.clone()))?;
            if source.skill.is_deprecated {
                return Err(MsError::ValidationFailed(format!(
                    "cannot pin retired source '{}' without an active replacement",
                    reference.skill_id
                )));
            }
            let id = source.skill.id;
            self.cache_source_spec(&id, &mut cache, &mut Vec::new())?;
            let available: HashSet<_> = SkillSlicer::slice(&cache[&id])
                .slices
                .into_iter()
                .map(|slice| slice.id)
                .collect();
            for slice in &reference.slice_ids {
                if !available.contains(slice) {
                    return Err(MsError::ValidationFailed(format!(
                        "cannot pin missing slice '{id}:{slice}'; edit the source selection first"
                    )));
                }
            }
            if !roots.contains(&id) {
                roots.push(id);
            }
        }
        let needs_catalog = roots.iter().any(|id| {
            cache[id].metadata.requires.iter().any(|requirement| {
                !requirement.trim().is_empty() && !is_environment_requirement(requirement)
            })
        });
        let mut selected: HashSet<_> = roots.iter().cloned().collect();
        if needs_catalog {
            let catalog = self.build_dependency_catalog(&mut cache)?;
            let conditions = ConditionContext {
                working_dir,
                tech_stacks: &[],
                loaded_slices: &HashSet::new(),
            };
            let resolver = PrerequisiteContext {
                package_versions: self.package_versions,
                specs: &cache,
                catalog: &catalog,
                conditions: &conditions,
                mode: DependencyLoadMode::Auto,
                pins,
            };
            let mut providers = HashMap::new();
            for root in &roots {
                let plan = resolver
                    .resolve(root, &providers)
                    .map_err(MsError::ValidationFailed)?;
                providers = plan.providers;
                selected.extend(plan.ordered);
            }
        }
        Ok(cache
            .into_iter()
            .filter(|(id, _)| selected.contains(id))
            .collect())
    }

    pub(crate) fn snapshot_source(spec: &SkillSpec) -> Result<SourceSnapshot> {
        // Explicit sorting also covers a transitively enabled preserve_order
        // feature. Declaration order of sections and blocks stays meaningful.
        let mut value = serde_json::to_value(spec)?;
        value.sort_all_objects();
        let json = serde_json::to_vec(&value)?;
        Ok(SourceSnapshot {
            version: spec.metadata.version.clone(),
            content_hash: format!("sha256:{}", hex::encode(Sha256::digest(json))),
            slice_hashes: SkillSlicer::slice(spec)
                .slices
                .into_iter()
                .map(|slice| {
                    (
                        slice.id,
                        format!(
                            "sha256:{}",
                            hex::encode(Sha256::digest(slice.content.as_bytes()))
                        ),
                    )
                })
                .collect(),
        })
    }

    fn parse_pin_version(id: &str, version: &str) -> std::result::Result<semver::Version, String> {
        semver::Version::parse(version).map_err(|_| {
            format!(
                "source '{id}' needs a declared semantic version for this pin policy; \
                 found {version:?}. Use a content pin for unversioned sources"
            )
        })
    }

    /// List addressable slices, including conditional slices that are inactive here.
    /// Authors select from the same composed, overlaid spec used during loading.
    pub(crate) fn source_slice_ids(
        &self,
        reference: &str,
        pin_strategy: &PinStrategy,
    ) -> Result<Option<(String, Vec<String>)>> {
        let Some(source) = resolve_skill_reference(&self.ctx.db, reference)? else {
            return Ok(None);
        };
        if source.skill.is_deprecated {
            return Err(MsError::ValidationFailed(format!(
                "source '{reference}' is deprecated without an active replacement"
            )));
        }
        let id = source.skill.id;
        let spec = self.read_source_spec(&id, &mut Vec::new())?;
        Self::check_source_version(&spec, &self.canonical_pins(pin_strategy))
            .map_err(MsError::ValidationFailed)?;
        let ids = SkillSlicer::slice(&spec)
            .slices
            .into_iter()
            .map(|slice| slice.id)
            .collect();
        Ok(Some((id, ids)))
    }

    fn cache_source_spec(
        &self,
        skill_id: &str,
        cache: &mut HashMap<String, SkillSpec>,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        if cache.contains_key(skill_id) {
            return Ok(());
        }
        let spec = self.read_source_spec(skill_id, warnings)?;
        cache.insert(skill_id.to_string(), spec);
        Ok(())
    }

    fn read_source_spec(&self, skill_id: &str, warnings: &mut Vec<String>) -> Result<SkillSpec> {
        let repository = DbSkillRepository::with_archive(&self.ctx.db, &self.ctx.git);
        let spec = repository
            .get(skill_id)?
            .ok_or_else(|| MsError::SkillNotFound(skill_id.to_string()))?;
        let resolved = resolve_full(&spec, &repository)?;
        warnings.extend(
            resolved
                .warnings
                .iter()
                .map(|warning| format!("{skill_id}: {warning:?}")),
        );
        let mut spec = resolved.spec;
        let overlay_report = apply_overlays_from_dir_with_warnings(
            &mut spec,
            &self.ctx.ms_root,
            &OverlayContext::from_env(),
        );
        warnings.extend(overlay_report.warnings.iter().map(ToString::to_string));
        crate::core::validation::validate_conditional_blocks(&spec)?;
        Ok(spec)
    }

    /// Apply the same pin policies to a prospective source whose references and
    /// per-skill pin keys have already been normalized to canonical identities.
    pub(crate) fn validate_source_pin(spec: &SkillSpec, strategy: &PinStrategy) -> Result<()> {
        let pins = SourcePins::from_strategy(strategy, str::to_string);
        Self::check_source_version(spec, &pins).map_err(MsError::ValidationFailed)
    }

    fn check_source_version(
        spec: &SkillSpec,
        pins: &SourcePins,
    ) -> std::result::Result<(), String> {
        let mut versions: Vec<_> = pins
            .exact
            .iter()
            .chain(pins.versions.get(&spec.metadata.id).into_iter().flatten())
            .map(String::as_str)
            .collect();
        if versions.iter().any(|version| version.trim().is_empty()) {
            return Err(format!("empty version pin for '{}'", spec.metadata.id));
        }
        versions.sort_unstable();
        versions.dedup();
        if versions.len() > 1 {
            return Err(format!(
                "conflicting version pins for '{}': {}",
                spec.metadata.id,
                versions.join(", ")
            ));
        }
        if let Some(expected) = versions.first()
            && !expected.is_empty()
            && *expected != spec.metadata.version
        {
            return Err(format!(
                "version mismatch for '{}': expected {expected}, found {}",
                spec.metadata.id,
                if spec.metadata.version.is_empty() {
                    "<missing>"
                } else {
                    &spec.metadata.version
                }
            ));
        }
        if let Some((policy, sources)) = &pins.locked {
            let id = &spec.metadata.id;
            let expected = sources.get(id).ok_or_else(|| {
                format!(
                    "source '{id}' has no saved pin (its identity or prerequisite provider may \
                     have changed); review it and run `ms meta pin <id> --refresh`"
                )
            })?;
            let enforce_hash = if *policy == PinPolicy::Content {
                true
            } else {
                let baseline = Self::parse_pin_version(id, &expected.version)?;
                let current = Self::parse_pin_version(id, &spec.metadata.version)?;
                let requirement = match policy {
                    PinPolicy::Compatible => format!("^{baseline}"),
                    PinPolicy::Major => format!(">={baseline}, {}.*", baseline.major),
                    PinPolicy::Content => unreachable!(),
                };
                let compatible = semver::VersionReq::parse(&requirement)
                    .map_err(|error| format!("invalid pin baseline for '{id}': {error}"))?;
                if current.cmp_precedence(&baseline).is_lt() || !compatible.matches(&current) {
                    return Err(format!(
                        "version drift for '{id}': pinned baseline {baseline} with {policy:?} \
                         policy, found {current}; review it and run `ms meta pin <id> --refresh`"
                    ));
                }
                current.cmp_precedence(&baseline).is_eq()
            };
            if enforce_hash {
                let actual = Self::snapshot_source(spec).map_err(|error| error.to_string())?;
                let changed_slice = expected
                    .slice_hashes
                    .iter()
                    .find(|(slice, hash)| actual.slice_hashes.get(*slice) != Some(*hash));
                if actual.content_hash != expected.content_hash || changed_slice.is_some() {
                    let detail = if let Some((slice, hash)) = changed_slice {
                        format!(
                            "slice '{id}:{slice}' expected {hash}, found {}",
                            actual
                                .slice_hashes
                                .get(slice)
                                .map(String::as_str)
                                .unwrap_or("<missing>")
                        )
                    } else {
                        format!(
                            "effective source expected {}, found {} (version {:?} -> {:?})",
                            expected.content_hash,
                            actual.content_hash,
                            expected.version,
                            actual.version
                        )
                    };
                    return Err(format!(
                        "content drift for '{id}': {detail}; review it and run \
                         `ms meta pin <id> --refresh`"
                    ));
                }
            }
        }
        Ok(())
    }

    fn build_dependency_catalog(
        &self,
        cache: &mut HashMap<String, SkillSpec>,
    ) -> Result<DependencyCatalog> {
        let mut known = HashSet::new();
        let mut unavailable = HashMap::new();
        let mut warnings = HashMap::new();
        let mut reference_names = HashSet::new();
        let mut offset = 0;
        loop {
            let records = self.ctx.db.list_skills(200, offset)?;
            if records.is_empty() {
                break;
            }
            offset += records.len();
            for record in records {
                reference_names.insert(record.id.clone());
                known.insert(record.id.clone());
                if let Ok(metadata) = serde_json::from_str::<SkillMetadata>(&record.metadata_json) {
                    known.extend(
                        metadata
                            .provides
                            .into_iter()
                            .map(|name| name.trim().to_string()),
                    );
                }
            }
        }
        reference_names.extend(
            self.ctx
                .db
                .list_aliases(None)?
                .into_iter()
                .map(|alias| alias.alias),
        );
        known.extend(reference_names.iter().cloned());
        let mut names: Vec<_> = reference_names.into_iter().collect();
        names.sort();
        let mut references = HashMap::new();
        let mut reference_warnings = HashMap::new();
        for reference in names {
            match resolve_skill_reference(&self.ctx.db, &reference) {
                Ok(Some(resolved)) if !resolved.skill.is_deprecated => {
                    let id = resolved.skill.id;
                    references.insert(reference.clone(), id.clone());
                    reference_warnings.insert(reference, resolved.warnings);
                    let mut source_warnings = Vec::new();
                    match self.cache_source_spec(&id, cache, &mut source_warnings) {
                        Ok(()) => warnings
                            .entry(id)
                            .or_insert_with(Vec::new)
                            .extend(source_warnings),
                        Err(error) => {
                            unavailable.insert(id, error.to_string());
                        }
                    }
                }
                Ok(Some(_)) => {
                    unavailable
                        .insert(reference, "deprecated without an active replacement".into());
                }
                Ok(None) => {
                    unavailable.insert(reference, "skill reference is unavailable".into());
                }
                Err(error) => {
                    unavailable.insert(reference, error.to_string());
                }
            }
        }
        // Keep excluded IDs, aliases and effective capabilities in the catalog's
        // knowledge. Removing them could turn an exact unavailable reference
        // into a different capability provider or a PATH binary. Exclude them
        // from viable plans before choosing among alternate providers instead.
        for id in cache.keys().filter(|id| !self.source_allowed(id)) {
            unavailable
                .entry(id.clone())
                .or_insert_with(|| "source is unavailable for automatic disclosure".into());
        }
        let mut catalog = DependencyCatalog::new(cache, known, unavailable, references);
        catalog.warnings = warnings;
        catalog.reference_warnings = reference_warnings;
        Ok(catalog)
    }

    fn select_prerequisite_slices(
        spec: &SkillSpec,
        mode: DependencyLoadMode,
        condition_ctx: &ConditionContext,
        versions: &[PackageVersion],
    ) -> std::result::Result<SliceSelection, String> {
        let mut slices = SkillSlicer::slice(spec).slices;
        let active = |slice: &SkillSlice| {
            slice
                .condition
                .as_ref()
                .is_none_or(|predicate| predicate.evaluate_for(condition_ctx.working_dir, versions))
        };
        if !slices.iter().any(active) {
            return Err(format!(
                "prerequisite '{}' has no active content",
                spec.metadata.id
            ));
        }
        if mode != DependencyLoadMode::Full
            && !slices
                .iter()
                .any(|slice| slice.slice_type == SliceType::Overview && active(slice))
        {
            // Rule-only skills still have an overview. Reuse ordinary
            // disclosure's projected headings and summaries, never an empty
            // placeholder that claims to have supplied a capability.
            let disclosed = disclose_for_project(
                spec,
                &SkillAssets::default(),
                &DisclosurePlan::Level(DisclosureLevel::Overview),
                condition_ctx.working_dir,
                None,
                versions,
            )
            .map_err(|error| error.to_string())?;
            let summary = disclosed.body.unwrap_or_default();
            if summary.trim().is_empty() {
                return Err(format!(
                    "prerequisite '{}' has no usable overview",
                    spec.metadata.id
                ));
            }
            let mut id = "meta-dependency-overview".to_string();
            while slices.iter().any(|slice| slice.id == id) {
                id.push('-');
            }
            let content = format!("{}\n\n{}", spec.metadata.description, summary)
                .trim()
                .to_string();
            let mut tags = spec.metadata.tags.clone();
            tags.push("overview".to_string());
            slices.push(SkillSlice {
                id,
                slice_type: SliceType::Overview,
                token_estimate: content.len().div_ceil(4),
                utility_score: 0.55,
                coverage_group: Some("overview".to_string()),
                tags,
                requires: Vec::new(),
                condition: None,
                section_title: None,
                content,
            });
        }
        let reference = MetaSkillSliceRef {
            skill_id: spec.metadata.id.clone(),
            slice_ids: Vec::new(),
            level: Some(if mode == DependencyLoadMode::Full {
                MetaDisclosureLevel::Deep
            } else {
                MetaDisclosureLevel::Core
            }),
            priority: 0,
            required: true,
            conditions: Vec::new(),
        };
        match Self::select_source_slices(&reference, slices, condition_ctx, versions) {
            SliceResolution::Resolved(selection) if !selection.slices.is_empty() => Ok(selection),
            SliceResolution::Resolved(_) => Err(format!(
                "prerequisite '{}' has no active content",
                spec.metadata.id
            )),
            SliceResolution::Skipped(skip) => Err(format!(
                "cannot load prerequisite '{}': {:?}",
                spec.metadata.id, skip.reason
            )),
        }
    }

    fn merge_skill_prerequisites(
        selection: &mut SliceSelection,
        plan: &SkillDependencyPlan,
        reference: &MetaSkillSliceRef,
    ) {
        for skill_id in &plan.ordered {
            if skill_id == &reference.skill_id {
                continue;
            }
            let Some(prerequisite) = plan.selections.get(skill_id) else {
                continue;
            };
            selection
                .dependencies
                .extend(prerequisite.dependencies.iter().cloned());
            selection
                .skipped
                .extend(prerequisite.skipped.iter().cloned());
            selection
                .slices
                .extend(prerequisite.slices.iter().cloned().map(|mut slice| {
                    slice.priority = reference.priority;
                    slice.required = reference.required;
                    slice
                }));
        }
        for (dependent, prerequisite) in &plan.edges {
            for slice in selection
                .slices
                .iter()
                .filter(|slice| &slice.skill_id == dependent)
            {
                for required in selection
                    .slices
                    .iter()
                    .filter(|slice| &slice.skill_id == prerequisite)
                {
                    selection.dependencies.push(SliceDependency {
                        dependent: (slice.skill_id.clone(), slice.slice_id.clone()),
                        prerequisite: (required.skill_id.clone(), required.slice_id.clone()),
                    });
                }
            }
        }
    }

    /// Source IDs and block IDs may contain separators. Length-prefixing the
    /// source keeps the core packer's identities collision-free.
    fn packing_id(skill_id: &str, slice_id: &str) -> String {
        format!("slice:{}:{skill_id}:{slice_id}", skill_id.len())
    }

    fn qualify_contract(contract: &PackContract, slices: &[ResolvedSlice]) -> Result<PackContract> {
        let mut qualified = contract.clone();
        qualified.mandatory_slices = contract
            .mandatory_slices
            .iter()
            .map(|id| {
                let matching: Vec<_> = slices
                    .iter()
                    .filter(|slice| {
                        slice.slice_id == *id
                            || format!("{}:{}", slice.skill_id, slice.slice_id) == *id
                            || slice.packing.source_aliases.iter().any(|alias| {
                                format!("{alias}:{}", slice.slice_id) == *id
                            })
                    })
                    .collect();
                match matching.as_slice() {
                    [slice] => Ok(Self::packing_id(&slice.skill_id, &slice.slice_id)),
                    [] => Err(MsError::ValidationFailed(format!(
                        "meta-skill contract '{}' requires missing or inactive slice '{id}'",
                        contract.id
                    ))),
                    _ => Err(MsError::ValidationFailed(format!(
                        "meta-skill contract '{}' has ambiguous mandatory slice '{id}'; use a unique skill_id:slice_id reference",
                        contract.id
                    ))),
                }
            })
            .collect::<Result<_>>()?;
        Ok(qualified)
    }

    fn pack_with_contract(
        meta_skill: &MetaSkill,
        slices: &[ResolvedSlice],
        dependencies: &[SliceDependency],
        previously_loaded: &HashSet<(String, String)>,
        requested_roots: &[RequestedRoot],
        budget: &TokenBudget,
        contract: &PackContract,
        skipped: &mut Vec<SkippedSlice>,
    ) -> Result<Vec<ResolvedSlice>> {
        let header_tokens = Self::render_header(meta_skill).len().div_ceil(4);
        let available = budget.tokens.checked_sub(header_tokens).ok_or_else(|| {
            MsError::ValidationFailed(format!(
                "meta-skill header needs {header_tokens} tokens but budget is {}",
                budget.tokens
            ))
        })?;
        let mut constraints = PackConstraints::new(available, budget.max_per_group);
        constraints.contract = Some(Self::qualify_contract(contract, slices)?);
        for root in requested_roots.iter().filter(|root| root.required) {
            let closure = Self::root_closure(root, slices, dependencies, previously_loaded)?;
            constraints.mandatory_slices.extend(
                closure
                    .iter()
                    .map(|key| MandatorySlice::ById(Self::packing_id(&key.0, &key.1))),
            );
        }

        let mut prerequisites: HashMap<_, Vec<_>> = HashMap::new();
        for dependency in dependencies {
            if !previously_loaded.contains(&dependency.prerequisite) {
                prerequisites
                    .entry(dependency.dependent.clone())
                    .or_default()
                    .push(Self::packing_id(
                        &dependency.prerequisite.0,
                        &dependency.prerequisite.1,
                    ));
            }
        }

        let mut candidates = Vec::new();
        let mut resolved_by_id = HashMap::new();
        let mut candidate_sources = HashMap::new();
        let mut policy_ids: HashMap<&str, Vec<String>> = HashMap::new();
        for slice in slices {
            let id = Self::packing_id(&slice.skill_id, &slice.slice_id);
            let mut requires = prerequisites
                .remove(&(slice.skill_id.clone(), slice.slice_id.clone()))
                .unwrap_or_default();
            requires.sort();
            requires.dedup();
            if slice.required {
                constraints
                    .mandatory_slices
                    .push(MandatorySlice::ById(id.clone()));
            }
            if slice.packing.slice_type == SliceType::Policy {
                policy_ids
                    .entry(slice.skill_id.as_str())
                    .or_default()
                    .push(id.clone());
            }
            // As in ordinary disclosure, reserve an independent rendering
            // upper bound per slice. Shared headings may use fewer tokens,
            // but changing selection order can never exceed the hard budget.
            let rendered_bytes = Self::source_heading(&slice.skill_id)
                .len()
                .saturating_add(slice.content.len())
                .saturating_add(2);
            candidates.push(SkillSlice {
                id: id.clone(),
                slice_type: slice.packing.slice_type,
                token_estimate: rendered_bytes.div_ceil(4),
                utility_score: slice.packing.utility_score * (1.0 + f32::from(slice.priority)),
                coverage_group: slice.packing.coverage_group.clone(),
                tags: slice.packing.tags.clone(),
                requires,
                condition: None,
                section_title: None,
                content: slice.content.clone(),
            });
            candidate_sources.insert(id.clone(), slice.skill_id.as_str());
            resolved_by_id.insert(id, slice);
        }

        let pack = |candidates: &[SkillSlice], constraints: &PackConstraints| {
            ConstrainedPacker
                .pack(candidates, constraints, budget.mode)
                .map_err(|error| {
                    MsError::ValidationFailed(format!(
                        "meta-skill contract '{}': {error}",
                        contract.id
                    ))
                })
        };
        let mut packed = pack(&candidates, &constraints)?;
        loop {
            let included_ids: HashSet<_> = packed
                .slices
                .iter()
                .map(|slice| slice.id.as_str())
                .collect();
            let included_sources: HashSet<_> = included_ids
                .iter()
                .filter_map(|id| resolved_by_id.get(*id).map(|slice| slice.skill_id.as_str()))
                .collect();
            let unsafe_source = slices
                .iter()
                .map(|slice| slice.skill_id.as_str())
                .find(|source| {
                    included_sources.contains(*source)
                        && policy_ids.get(*source).is_some_and(|ids| {
                            ids.iter().any(|id| !included_ids.contains(id.as_str()))
                        })
                });
            if let Some(source) = unsafe_source {
                // A policy can itself require ordinary guidance. Reciprocal
                // "requires policy" edges would create cycles, so refine hard
                // constraints instead. Each pass protects or removes a source.
                let mut guarded = constraints.clone();
                guarded
                    .mandatory_slices
                    .extend(policy_ids[source].iter().cloned().map(MandatorySlice::ById));
                match pack(&candidates, &guarded) {
                    Ok(safe_pack) => {
                        constraints = guarded;
                        packed = safe_pack;
                    }
                    Err(error) => {
                        let required_source = slices
                            .iter()
                            .any(|slice| slice.skill_id == source && slice.required)
                            || constraints.contract.as_ref().is_some_and(|contract| {
                                contract.mandatory_slices.iter().any(|id| {
                                    candidate_sources
                                        .get(id)
                                        .is_some_and(|candidate| *candidate == source)
                                })
                            });
                        if required_source {
                            return Err(error);
                        }
                        candidates.retain(|slice| {
                            candidate_sources
                                .get(&slice.id)
                                .is_none_or(|candidate| *candidate != source)
                        });
                        packed = pack(&candidates, &constraints)?;
                    }
                }
                continue;
            }

            // Core packing expands mandatory/coverage closures atomically,
            // but optional selection can leave a provider without a consumer.
            // Either admit an owning root with its complete safety closure or
            // withdraw that root and return the unused budget to the packer.
            let mandatory_roots: Vec<_> = constraints
                .contract
                .as_ref()
                .into_iter()
                .flat_map(|contract| &contract.mandatory_slices)
                .filter_map(|id| resolved_by_id.get(id))
                .map(|slice| (slice.skill_id.clone(), slice.slice_id.clone()))
                .collect();
            let selected_keys: HashSet<_> = packed
                .slices
                .iter()
                .filter_map(|slice| resolved_by_id.get(&slice.id))
                .map(|slice| (slice.skill_id.clone(), slice.slice_id.clone()))
                .collect();
            let independent_mandatory: Vec<_> = mandatory_roots
                .iter()
                .filter(|key| !requested_roots.iter().any(|root| &root.key == *key))
                .cloned()
                .collect();
            let selected_roots = requested_roots
                .iter()
                .filter(|root| {
                    selected_keys.contains(&root.key)
                        && root.prerequisites.iter().all(|key| {
                            selected_keys.contains(key) || previously_loaded.contains(key)
                        })
                })
                .flat_map(|root| {
                    std::iter::once(root.key.clone()).chain(
                        root.prerequisites
                            .iter()
                            .filter(|key| !previously_loaded.contains(*key))
                            .cloned(),
                    )
                })
                .chain(independent_mandatory.iter().cloned());
            let owned =
                Self::selection_closure(selected_roots, slices, dependencies, previously_loaded)?;
            let orphan = packed
                .slices
                .iter()
                .filter_map(|slice| resolved_by_id.get(&slice.id))
                .map(|slice| (slice.skill_id.clone(), slice.slice_id.clone()))
                .find(|key| !owned.contains(key));
            let Some(orphan) = orphan else {
                break;
            };
            let candidate_ids: HashSet<_> =
                candidates.iter().map(|slice| slice.id.clone()).collect();
            let mut owners = Vec::new();
            let mut rescued = None;
            for (index, root) in requested_roots.iter().enumerate() {
                if !candidate_ids.contains(&Self::packing_id(&root.key.0, &root.key.1)) {
                    continue;
                }
                let Ok(closure) = Self::root_closure(root, slices, dependencies, previously_loaded)
                else {
                    continue;
                };
                if !closure.contains(&orphan) {
                    continue;
                }
                owners.push(index);
                let mut guarded = constraints.clone();
                guarded.mandatory_slices.extend(
                    closure
                        .iter()
                        .map(|key| MandatorySlice::ById(Self::packing_id(&key.0, &key.1))),
                );
                if let Ok(complete_pack) = pack(&candidates, &guarded) {
                    rescued = Some((guarded, complete_pack));
                    break;
                }
            }
            if let Some((guarded, complete_pack)) = rescued {
                constraints = guarded;
                packed = complete_pack;
                continue;
            }

            let mut live = Self::selection_closure(
                independent_mandatory,
                slices,
                dependencies,
                previously_loaded,
            )?;
            for (index, root) in requested_roots.iter().enumerate() {
                if !owners.contains(&index)
                    && candidate_ids.contains(&Self::packing_id(&root.key.0, &root.key.1))
                {
                    if let Ok(closure) =
                        Self::root_closure(root, slices, dependencies, previously_loaded)
                    {
                        live.extend(closure);
                    }
                }
            }
            let live_ids: HashSet<_> = live
                .iter()
                .map(|key| Self::packing_id(&key.0, &key.1))
                .collect();
            candidates.retain(|slice| live_ids.contains(&slice.id));
            constraints
                .mandatory_slices
                .retain(|mandatory| match mandatory {
                    MandatorySlice::ById(id) => live_ids.contains(id),
                    MandatorySlice::ByPredicate(_) => true,
                });
            // Repacking rechecks every required coverage group and group cap;
            // pruning alone must never turn a contract violation into success.
            packed = pack(&candidates, &constraints)?;
        }

        let mut included = HashSet::new();
        let mut selected = Vec::new();
        for slice in packed.slices {
            if let Some(resolved) = resolved_by_id.get(&slice.id) {
                included.insert((resolved.skill_id.as_str(), resolved.slice_id.as_str()));
                selected.push((*resolved).clone());
            }
        }
        for slice in slices {
            if !included.contains(&(slice.skill_id.as_str(), slice.slice_id.as_str())) {
                skipped.push(SkippedSlice {
                    skill_id: slice.skill_id.clone(),
                    slice_id: Some(slice.slice_id.clone()),
                    reason: SkipReason::ResolutionError(
                        "omitted by the contract's budget or group constraints".into(),
                    ),
                });
            }
        }
        Ok(selected)
    }

    fn omit_unsafe_optional_sources(
        all_slices: &[ResolvedSlice],
        selected: &mut Vec<ResolvedSlice>,
        skipped: &mut Vec<SkippedSlice>,
    ) -> Result<()> {
        let included: HashSet<_> = selected
            .iter()
            .map(|slice| (slice.skill_id.as_str(), slice.slice_id.as_str()))
            .collect();
        let included_sources: HashSet<_> = selected
            .iter()
            .map(|slice| slice.skill_id.as_str())
            .collect();
        let unsafe_sources: HashSet<_> = all_slices
            .iter()
            .filter(|slice| {
                slice.packing.slice_type == SliceType::Policy
                    && included_sources.contains(slice.skill_id.as_str())
                    && !included.contains(&(slice.skill_id.as_str(), slice.slice_id.as_str()))
            })
            .map(|slice| slice.skill_id.clone())
            .collect();
        if let Some(required) = selected
            .iter()
            .find(|slice| slice.required && unsafe_sources.contains(&slice.skill_id))
        {
            return Err(MsError::ValidationFailed(format!(
                "required source '{}' cannot be loaded without its active policies",
                required.skill_id
            )));
        }
        selected.retain(|slice| {
            if unsafe_sources.contains(&slice.skill_id) {
                skipped.push(SkippedSlice {
                    skill_id: slice.skill_id.clone(),
                    slice_id: Some(slice.slice_id.clone()),
                    reason: SkipReason::ResolutionError(
                        "the source's active policies did not fit the token budget".into(),
                    ),
                });
                false
            } else {
                true
            }
        });
        Ok(())
    }

    /// A source's policies are part of its closure, without reciprocal graph
    /// edges that could falsely turn a policy prerequisite into a cycle.
    fn selection_closure(
        roots: impl IntoIterator<Item = SliceKey>,
        slices: &[ResolvedSlice],
        dependencies: &[SliceDependency],
        previously_loaded: &HashSet<SliceKey>,
    ) -> Result<HashSet<SliceKey>> {
        let by_key: HashMap<_, _> = slices
            .iter()
            .map(|slice| ((slice.skill_id.clone(), slice.slice_id.clone()), slice))
            .collect();
        let mut prerequisites: HashMap<&SliceKey, Vec<&SliceKey>> = HashMap::new();
        for dependency in dependencies {
            prerequisites
                .entry(&dependency.dependent)
                .or_default()
                .push(&dependency.prerequisite);
        }
        let mut policies: HashMap<&str, Vec<SliceKey>> = HashMap::new();
        for slice in slices
            .iter()
            .filter(|slice| slice.packing.slice_type == SliceType::Policy)
        {
            policies
                .entry(&slice.skill_id)
                .or_default()
                .push((slice.skill_id.clone(), slice.slice_id.clone()));
        }
        let mut pending: Vec<_> = roots.into_iter().collect();
        let mut included = HashSet::new();
        while let Some(key) = pending.pop() {
            if included.contains(&key) {
                continue;
            }
            let slice = by_key.get(&key).ok_or_else(|| {
                MsError::ValidationFailed(format!(
                    "missing prerequisite slice '{}:{}'",
                    key.0, key.1
                ))
            })?;
            if let Some(required) = prerequisites.get(&key) {
                pending.extend(
                    required
                        .iter()
                        .filter(|required| !previously_loaded.contains(**required))
                        .map(|required| (**required).clone()),
                );
            }
            if let Some(source_policies) = policies.get(slice.skill_id.as_str()) {
                pending.extend(source_policies.iter().cloned());
            }
            included.insert(key);
        }
        Ok(included)
    }

    fn root_closure(
        root: &RequestedRoot,
        slices: &[ResolvedSlice],
        dependencies: &[SliceDependency],
        previously_loaded: &HashSet<SliceKey>,
    ) -> Result<HashSet<SliceKey>> {
        Self::selection_closure(
            std::iter::once(root.key.clone()).chain(
                root.prerequisites
                    .iter()
                    .filter(|key| !previously_loaded.contains(*key))
                    .cloned(),
            ),
            slices,
            dependencies,
            previously_loaded,
        )
    }

    /// Preserve prerequisites before dependents while keeping ready fragments
    /// from the same source together. Unlike alphabetical source grouping, this
    /// also handles a reference to an earlier source's individual fragment.
    fn order_packed_slices(
        slices: &mut Vec<ResolvedSlice>,
        dependencies: &[SliceDependency],
    ) -> Result<()> {
        let positions: HashMap<_, _> = slices
            .iter()
            .enumerate()
            .map(|(index, slice)| ((slice.skill_id.clone(), slice.slice_id.clone()), index))
            .collect();
        let mut remaining = vec![0_usize; slices.len()];
        let mut dependents = vec![Vec::new(); slices.len()];
        let mut edges = HashSet::new();
        for dependency in dependencies {
            if let (Some(&dependent), Some(&prerequisite)) = (
                positions.get(&dependency.dependent),
                positions.get(&dependency.prerequisite),
            ) && edges.insert((dependent, prerequisite))
            {
                remaining[dependent] += 1;
                dependents[prerequisite].push(dependent);
            }
        }
        let mut ready: std::collections::BTreeSet<_> = remaining
            .iter()
            .enumerate()
            .filter_map(|(index, count)| (*count == 0).then_some(index))
            .collect();
        let mut order = Vec::with_capacity(slices.len());
        let mut current_source: Option<&str> = None;
        while !ready.is_empty() {
            let next = ready
                .iter()
                .copied()
                .find(|&index| current_source == Some(slices[index].skill_id.as_str()))
                .or_else(|| ready.first().copied())
                .expect("ready is nonempty");
            ready.remove(&next);
            current_source = Some(&slices[next].skill_id);
            order.push(next);
            for &dependent in &dependents[next] {
                remaining[dependent] -= 1;
                if remaining[dependent] == 0 {
                    ready.insert(dependent);
                }
            }
        }
        if order.len() != slices.len() {
            return Err(MsError::ValidationFailed(
                "meta-skill slice dependency cycle".into(),
            ));
        }
        let mut slots: Vec<_> = std::mem::take(slices).into_iter().map(Some).collect();
        *slices = order
            .into_iter()
            .map(|index| slots[index].take().expect("unique slice"))
            .collect();
        Ok(())
    }

    fn pack_closed_within_budget(
        meta_skill: &MetaSkill,
        slices: &[ResolvedSlice],
        dependencies: &[SliceDependency],
        previously_loaded: &HashSet<SliceKey>,
        requested_roots: &[RequestedRoot],
        budget: usize,
        skipped: &mut Vec<SkippedSlice>,
    ) -> Result<Vec<ResolvedSlice>> {
        let mut included = Self::selection_closure(
            slices
                .iter()
                .filter(|slice| slice.required)
                .map(|slice| (slice.skill_id.clone(), slice.slice_id.clone()))
                .chain(
                    requested_roots
                        .iter()
                        .filter(|root| root.required)
                        .flat_map(|root| root.prerequisites.iter())
                        .filter(|key| !previously_loaded.contains(*key))
                        .cloned(),
                ),
            slices,
            dependencies,
            previously_loaded,
        )?;
        let materialize = |included: &HashSet<SliceKey>| -> Result<Vec<ResolvedSlice>> {
            let mut selected: Vec<_> = slices
                .iter()
                .filter(|slice| {
                    included.contains(&(slice.skill_id.clone(), slice.slice_id.clone()))
                })
                .cloned()
                .collect();
            Self::order_packed_slices(&mut selected, dependencies)?;
            Ok(selected)
        };
        let mut packed = materialize(&included)?;
        let required_tokens = Self::render_packed_content(&packed, meta_skill)
            .len()
            .div_ceil(4);
        if required_tokens > budget {
            return Err(MsError::ValidationFailed(format!(
                "required meta-skill content and prerequisites need {required_tokens} tokens but budget is {budget}"
            )));
        }
        let mut invalid = HashMap::new();
        for root in requested_roots {
            let key = root.key.clone();
            if included.contains(&key) {
                continue;
            }
            let closure = match Self::root_closure(root, slices, dependencies, previously_loaded) {
                Ok(closure) => closure,
                Err(error) => {
                    invalid.insert(key, error.to_string());
                    continue;
                }
            };
            let mut candidate = included.clone();
            candidate.extend(closure);
            let selected = materialize(&candidate)?;
            if Self::render_packed_content(&selected, meta_skill)
                .len()
                .div_ceil(4)
                <= budget
            {
                included = candidate;
                packed = selected;
            }
        }
        for slice in slices {
            let key = (slice.skill_id.clone(), slice.slice_id.clone());
            if !included.contains(&key) {
                skipped.push(SkippedSlice {
                    skill_id: slice.skill_id.clone(),
                    slice_id: Some(slice.slice_id.clone()),
                    reason: invalid
                        .remove(&key)
                        .map_or(SkipReason::BudgetExceeded, SkipReason::ResolutionError),
                });
            }
        }
        Ok(Self::pack_within_budget(meta_skill, packed, budget, &mut Vec::new())?.0)
    }

    fn pack_within_budget(
        meta_skill: &MetaSkill,
        slices: Vec<ResolvedSlice>,
        budget: usize,
        skipped: &mut Vec<SkippedSlice>,
    ) -> Result<(Vec<ResolvedSlice>, usize)> {
        let header_bytes = Self::render_header(meta_skill).len();
        let mut required_bytes = header_bytes;
        let mut required_source = None;
        for slice in slices.iter().filter(|slice| slice.required) {
            if required_source != Some(&slice.skill_id) {
                required_bytes =
                    required_bytes.saturating_add(Self::source_heading(&slice.skill_id).len());
                required_source = Some(&slice.skill_id);
            }
            required_bytes = required_bytes
                .saturating_add(slice.content.len())
                .saturating_add(2);
        }
        let required_tokens = required_bytes.div_ceil(4);
        if required_tokens > budget {
            return Err(MsError::ValidationFailed(format!(
                "required meta-skill content and rendering need {required_tokens} tokens but budget is {budget}"
            )));
        }

        let mut packed = Vec::new();
        let mut used_bytes = header_bytes;
        let mut current_source = None;

        for slice in slices {
            let heading_bytes = if current_source.as_ref() == Some(&slice.skill_id) {
                0
            } else {
                Self::source_heading(&slice.skill_id).len()
            };
            let candidate_bytes = used_bytes
                .saturating_add(heading_bytes)
                .saturating_add(slice.content.len())
                .saturating_add(2);
            if candidate_bytes.div_ceil(4) <= budget {
                used_bytes = candidate_bytes;
                current_source = Some(slice.skill_id.clone());
                packed.push(slice);
            } else if slice.required {
                return Err(MsError::ValidationFailed(format!(
                    "required slice '{}' exceeds meta-skill token budget {budget}",
                    slice.slice_id
                )));
            } else {
                skipped.push(SkippedSlice {
                    skill_id: slice.skill_id,
                    slice_id: Some(slice.slice_id),
                    reason: SkipReason::BudgetExceeded,
                });
            }
        }

        Ok((packed, used_bytes.div_ceil(4)))
    }

    fn omit_incomplete_optional_slices(
        slices: &mut Vec<ResolvedSlice>,
        dependencies: &[SliceDependency],
        previously_loaded: &HashSet<(String, String)>,
        skipped: &mut Vec<SkippedSlice>,
    ) {
        loop {
            let included: HashSet<_> = slices
                .iter()
                .map(|slice| (slice.skill_id.clone(), slice.slice_id.clone()))
                .collect();
            let incomplete: HashSet<_> = dependencies
                .iter()
                .filter(|dependency| {
                    included.contains(&dependency.dependent)
                        && !included.contains(&dependency.prerequisite)
                        && !previously_loaded.contains(&dependency.prerequisite)
                })
                .map(|dependency| dependency.dependent.clone())
                .collect();

            let before = slices.len();
            slices.retain(|slice| {
                if !slice.required
                    && incomplete.contains(&(slice.skill_id.clone(), slice.slice_id.clone()))
                {
                    skipped.push(SkippedSlice {
                        skill_id: slice.skill_id.clone(),
                        slice_id: Some(slice.slice_id.clone()),
                        reason: SkipReason::ResolutionError(
                            "a prerequisite was omitted by the token budget".into(),
                        ),
                    });
                    false
                } else {
                    true
                }
            });
            if slices.len() == before {
                break;
            }
        }
    }

    fn validate_packed_dependencies(
        slices: &[ResolvedSlice],
        dependencies: &[SliceDependency],
        previously_loaded: &HashSet<(String, String)>,
    ) -> Result<()> {
        let included: HashSet<_> = slices
            .iter()
            .map(|slice| (slice.skill_id.clone(), slice.slice_id.clone()))
            .collect();
        for dependency in dependencies {
            if included.contains(&dependency.dependent)
                && !included.contains(&dependency.prerequisite)
                && !previously_loaded.contains(&dependency.prerequisite)
            {
                return Err(MsError::ValidationFailed(format!(
                    "packed slice '{}:{}' requires '{}:{}', but the token budget omitted that prerequisite",
                    dependency.dependent.0,
                    dependency.dependent.1,
                    dependency.prerequisite.0,
                    dependency.prerequisite.1,
                )));
            }
        }
        Ok(())
    }

    fn render_header(meta_skill: &MetaSkill) -> String {
        format!(
            "# Meta-Skill: {}\n\n{}\n\n---\n\n",
            meta_skill.name, meta_skill.description
        )
    }

    fn source_heading(skill_id: &str) -> String {
        format!("## From: {skill_id}\n\n")
    }

    /// The same rendered accounting used by task kits, without allocating a
    /// copy of every candidate pack during collective planning.
    pub(crate) fn rendered_token_count<'s>(
        slices: impl IntoIterator<Item = &'s ResolvedSlice>,
        meta_skill: &MetaSkill,
    ) -> usize {
        let mut bytes = Self::render_header(meta_skill).len();
        let mut source = None;
        for slice in slices {
            if source != Some(slice.skill_id.as_str()) {
                bytes = bytes.saturating_add(Self::source_heading(&slice.skill_id).len());
                source = Some(slice.skill_id.as_str());
            }
            bytes = bytes.saturating_add(slice.content.len()).saturating_add(2);
        }
        bytes.div_ceil(4)
    }

    pub(crate) fn render_packed_content(
        slices: &[ResolvedSlice],
        meta_skill: &MetaSkill,
    ) -> String {
        let mut output = Self::render_header(meta_skill);
        let mut source = None;
        for slice in slices {
            if source != Some(slice.skill_id.as_str()) {
                output.push_str(&Self::source_heading(&slice.skill_id));
                source = Some(slice.skill_id.as_str());
            }
            output.push_str(&slice.content);
            output.push_str("\n\n");
        }

        output
    }
}

impl DependencyCatalog {
    fn new(
        specs: &HashMap<String, SkillSpec>,
        mut known: HashSet<String>,
        mut unavailable: HashMap<String, String>,
        mut references: HashMap<String, String>,
    ) -> Self {
        let mut providers: HashMap<String, Vec<String>> = HashMap::new();
        let mut metadata = Vec::new();
        for id in specs.keys() {
            references.entry(id.clone()).or_insert_with(|| id.clone());
        }
        let mut known_references: HashSet<_> = references.keys().cloned().collect();
        known_references.extend(unavailable.keys().cloned());
        known.extend(known_references.iter().cloned());
        for (id, spec) in specs {
            let mut source = spec.metadata.clone();
            source.id = id.clone();
            source.requires = source
                .requires
                .iter()
                .map(|name| {
                    let name = name.trim();
                    if is_environment_requirement(name) {
                        name.to_string()
                    } else {
                        references
                            .get(name)
                            .cloned()
                            .unwrap_or_else(|| name.to_string())
                    }
                })
                .collect();
            source.provides = source
                .provides
                .iter()
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect();
            for capability in &source.provides {
                known.insert(capability.clone());
                providers
                    .entry(capability.clone())
                    .or_default()
                    .push(id.clone());
            }
            metadata.push(source);
        }
        for ids in providers.values_mut() {
            ids.sort();
            ids.dedup();
        }
        let excluded = unavailable.keys().cloned().collect();
        for (id, report) in check_catalog_requirements(&metadata, &excluded, &known) {
            if !report.satisfied {
                unavailable.insert(id, report.summary());
            }
        }
        Self {
            known_references,
            references,
            reference_warnings: HashMap::new(),
            providers,
            known,
            unavailable,
            warnings: HashMap::new(),
        }
    }
}

impl PrerequisiteContext<'_, '_> {
    fn resolve(
        &self,
        source: &str,
        providers: &HashMap<String, String>,
    ) -> std::result::Result<SkillDependencyPlan, String> {
        let mut plan = SkillDependencyPlan {
            providers: providers.clone(),
            ..Default::default()
        };
        self.visit(source, &mut plan, &[])?;
        Ok(plan)
    }

    fn visit(
        &self,
        source: &str,
        plan: &mut SkillDependencyPlan,
        ancestors: &[String],
    ) -> std::result::Result<(), String> {
        if ancestors.iter().any(|ancestor| ancestor == source) {
            let mut cycle = ancestors.to_vec();
            cycle.push(source.to_string());
            return Err(format!("skill dependency cycle: {}", cycle.join(" -> ")));
        }
        if plan.ordered.iter().any(|loaded| loaded == source) {
            return Ok(());
        }
        if ancestors.len() > 100 {
            return Err(format!(
                "skill dependency depth limit 100 exceeded at '{source}'"
            ));
        }
        if let Some(reason) = self.catalog.unavailable.get(source) {
            return Err(format!("prerequisite '{source}' is unavailable: {reason}"));
        }
        let spec = self
            .specs
            .get(source)
            .ok_or_else(|| format!("required skill '{source}' is unavailable"))?;
        let mut ancestors = ancestors.to_vec();
        ancestors.push(source.to_string());
        let mut requirements: Vec<_> = spec
            .metadata
            .requires
            .iter()
            .map(|requirement| requirement.trim())
            .filter(|requirement| {
                !requirement.is_empty() && !is_environment_requirement(requirement)
            })
            .collect();
        requirements.sort_unstable();
        requirements.dedup();

        for requirement in requirements {
            if requirement == source
                || self
                    .catalog
                    .references
                    .get(requirement)
                    .is_some_and(|id| id == source)
            {
                if let Some(warnings) = self.catalog.reference_warnings.get(requirement) {
                    plan.warnings
                        .entry(source.to_string())
                        .or_default()
                        .extend(warnings.iter().cloned());
                }
                continue;
            }
            if !self.catalog.known_references.contains(requirement)
                && spec
                    .metadata
                    .provides
                    .iter()
                    .any(|provided| provided.trim() == requirement)
            {
                continue;
            }
            if !self.catalog.known.contains(requirement)
                && crate::core::skill::resolve_tool(requirement).is_some()
            {
                continue;
            }
            let candidates = if let Some(provider) = plan.providers.get(requirement) {
                vec![provider.clone()]
            } else if self.catalog.known_references.contains(requirement) {
                // An exact ID is not interchangeable with a different skill
                // that happens to provide a capability of the same name.
                let provider = self.catalog.references.get(requirement).ok_or_else(|| {
                    format!(
                        "required reference '{requirement}' is unavailable: {}",
                        self.catalog
                            .unavailable
                            .get(requirement)
                            .map(String::as_str)
                            .unwrap_or("invalid alias")
                    )
                })?;
                vec![provider.clone()]
            } else {
                self.catalog
                    .providers
                    .get(requirement)
                    .cloned()
                    .unwrap_or_default()
            };
            if candidates.is_empty() {
                return Err(format!(
                    "'{source}' requires missing skill or capability '{requirement}'"
                ));
            }

            let mut selected = None;
            let mut failures = Vec::new();
            for provider in candidates {
                let mut trial = plan.clone();
                // Recursive requirements must see this choice immediately.
                // Otherwise a child can pick another provider and have its
                // choice silently overwritten after returning to this frame.
                trial
                    .providers
                    .insert(requirement.to_string(), provider.clone());
                let attempt = (|| {
                    self.visit(&provider, &mut trial, &ancestors)?;
                    let provider_spec = self
                        .specs
                        .get(&provider)
                        .ok_or_else(|| format!("required skill '{provider}' is unavailable"))?;
                    MetaSkillManager::check_source_version(provider_spec, self.pins)?;
                    if !trial.selections.contains_key(&provider) {
                        let selection = MetaSkillManager::select_prerequisite_slices(
                            provider_spec,
                            self.mode,
                            self.conditions,
                            self.package_versions,
                        )?;
                        trial.selections.insert(provider.clone(), selection);
                    }
                    Ok::<(), String>(())
                })();
                match attempt {
                    Ok(()) => {
                        if let Some(warnings) = self.catalog.reference_warnings.get(requirement) {
                            trial
                                .warnings
                                .entry(provider.clone())
                                .or_default()
                                .extend(warnings.iter().cloned());
                        }
                        let edge = (source.to_string(), provider);
                        if !trial.edges.contains(&edge) {
                            trial.edges.push(edge);
                        }
                        selected = Some(trial);
                        break;
                    }
                    Err(message) => failures.push(format!("{provider}: {message}")),
                }
            }
            *plan = selected.ok_or_else(|| {
                format!(
                    "'{source}' requires '{requirement}', but no usable provider is available: {}",
                    failures.join("; ")
                )
            })?;
        }
        plan.ordered.push(source.to_string());
        Ok(())
    }
}

enum SliceResolution {
    Resolved(SliceSelection),
    Skipped(SkippedSlice),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn budget_meta_skill() -> MetaSkill {
        MetaSkill {
            id: "budget-meta".into(),
            name: "Budget Meta".into(),
            description: "Keep required content".into(),
            slices: vec![],
            pin_strategy: Default::default(),
            metadata: Default::default(),
            min_context_tokens: 0,
            recommended_context_tokens: 1000,
        }
    }

    fn budget_slice(skill: &str, id: &str, content: &str, required: bool) -> ResolvedSlice {
        ResolvedSlice {
            skill_id: skill.into(),
            slice_id: id.into(),
            content: content.into(),
            token_estimate: 1, // Deliberately stale: packing must count rendered content.
            priority: 10,
            required,
            packing: SlicePackingMetadata {
                slice_type: SliceType::Rule,
                utility_score: 1.0,
                coverage_group: Some("rules".into()),
                tags: Vec::new(),
                source_aliases: Vec::new(),
            },
        }
    }

    #[test]
    fn shared_source_snapshot_rejects_planning_metadata_drift() {
        let source = budget_slice("source", "rule", "Unchanged text", true);
        let mut recipe = source.clone();
        recipe.required = false;
        recipe.priority = 0;
        assert!(source.same_source_snapshot(&recipe));

        let mut critical = source.clone();
        critical.packing.tags.push("critical".into());
        let mut group = source.clone();
        group.packing.coverage_group = Some("different".into());
        let mut kind = source.clone();
        kind.packing.slice_type = SliceType::Pitfall;
        let mut utility = source.clone();
        utility.packing.utility_score = 0.25;
        let mut estimate = source.clone();
        estimate.token_estimate += 1;
        for changed in [critical, group, kind, utility, estimate] {
            assert!(!source.same_source_snapshot(&changed));
        }
    }

    #[test]
    fn meta_pack_reserves_required_content_and_all_rendering_overhead() {
        let meta = budget_meta_skill();
        let slices = vec![
            budget_slice("first-source", "a", "REQUIRED_A", true),
            budget_slice("second-source", "b", "REQUIRED_B", true),
        ];
        let expected = "# Meta-Skill: Budget Meta\n\nKeep required content\n\n---\n\n## From: first-source\n\nREQUIRED_A\n\n## From: second-source\n\nREQUIRED_B\n\n";
        let required = expected.len().div_ceil(4);
        for budget in [0, 1, required - 1] {
            assert!(
                MetaSkillManager::pack_within_budget(&meta, slices.clone(), budget, &mut vec![])
                    .is_err()
            );
        }
        let (packed, used) =
            MetaSkillManager::pack_within_budget(&meta, slices, required, &mut vec![]).unwrap();
        assert_eq!(packed.len(), 2);
        assert_eq!(used, required);
        assert_eq!(
            MetaSkillManager::render_packed_content(&packed, &meta),
            expected
        );
    }

    #[test]
    fn meta_pack_optional_slices_never_exceed_the_rendered_budget() {
        let meta = budget_meta_skill();
        let slices = vec![
            budget_slice("source", "required", "CRITICAL", true),
            budget_slice(
                "source",
                "optional-a",
                &"Optional detail. ".repeat(12),
                false,
            ),
            budget_slice(
                "another-source",
                "optional-b",
                &"More detail. ".repeat(15),
                false,
            ),
        ];
        for budget in 50..150 {
            let mut skipped = Vec::new();
            let (packed, used) =
                MetaSkillManager::pack_within_budget(&meta, slices.clone(), budget, &mut skipped)
                    .unwrap();
            assert!(packed.iter().any(|slice| slice.slice_id == "required"));
            let rendered = MetaSkillManager::render_packed_content(&packed, &meta);
            assert_eq!(used, rendered.len().div_ceil(4));
            assert!(used <= budget);
            assert_eq!(packed.len() + skipped.len(), slices.len());
        }
    }

    #[test]
    fn meta_pack_rejects_dependents_after_optional_prerequisite_is_dropped() {
        let meta = budget_meta_skill();
        let dependent = budget_slice("source", "dependent", "REQUIRED_STEP", true);
        let prerequisite = budget_slice(
            "source",
            "prerequisite",
            &"Prerequisite detail. ".repeat(40),
            false,
        );
        let required_only =
            MetaSkillManager::render_packed_content(std::slice::from_ref(&dependent), &meta);
        let budget = required_only.len().div_ceil(4);
        let dependencies = vec![SliceDependency {
            dependent: ("source".into(), "dependent".into()),
            prerequisite: ("source".into(), "prerequisite".into()),
        }];
        let slices = vec![dependent, prerequisite];
        let (packed, _) =
            MetaSkillManager::pack_within_budget(&meta, slices.clone(), budget, &mut vec![])
                .unwrap();
        assert_eq!(packed.len(), 1);
        let error =
            MetaSkillManager::validate_packed_dependencies(&packed, &dependencies, &HashSet::new())
                .unwrap_err();
        assert!(error.to_string().contains("omitted that prerequisite"));

        let (packed, _) =
            MetaSkillManager::pack_within_budget(&meta, slices, 1000, &mut vec![]).unwrap();
        assert_eq!(packed.len(), 2);
        assert!(
            MetaSkillManager::validate_packed_dependencies(&packed, &dependencies, &HashSet::new())
                .is_ok()
        );
    }

    fn contract_budget(tokens: usize, contract: PackContract) -> TokenBudget {
        TokenBudget {
            tokens,
            mode: crate::core::disclosure::PackMode::Balanced,
            max_per_group: 10,
            contract: Some(contract),
            group_cap_is_soft: false,
        }
    }

    fn pack_contract_slices(
        slices: &[ResolvedSlice],
        dependencies: &[SliceDependency],
        budget: &TokenBudget,
    ) -> Result<Vec<ResolvedSlice>> {
        MetaSkillManager::pack_with_contract(
            &budget_meta_skill(),
            slices,
            dependencies,
            &HashSet::new(),
            &slices
                .iter()
                .map(|slice| RequestedRoot {
                    key: (slice.skill_id.clone(), slice.slice_id.clone()),
                    prerequisites: Vec::new(),
                    required: slice.required,
                })
                .collect::<Vec<_>>(),
            budget,
            budget.contract.as_ref().expect("test contract"),
            &mut Vec::new(),
        )
    }

    #[test]
    fn meta_contract_requires_collective_coverage_and_counts_rendered_output() {
        use crate::core::pack_contracts::PackContractPreset;

        let rule = budget_slice("rules-source", "rule", "Check the inputs.", false);
        let mut command = budget_slice("commands-source", "command", "Run the check.", false);
        command.packing.slice_type = SliceType::Command;
        command.packing.coverage_group = Some("commands".into());
        let mut pitfall = budget_slice("pitfalls-source", "pitfall", "Avoid stale output.", false);
        pitfall.packing.slice_type = SliceType::Pitfall;
        pitfall.packing.coverage_group = Some("pitfalls".into());
        let slices = vec![rule, command, pitfall];
        let budget = contract_budget(500, PackContractPreset::Debug.contract());
        let packed = pack_contract_slices(&slices, &[], &budget).unwrap();
        assert_eq!(packed.len(), 3);
        let content = MetaSkillManager::render_packed_content(&packed, &budget_meta_skill());
        assert!(content.len().div_ceil(4) <= budget.tokens);

        let error = pack_contract_slices(&slices[..2], &[], &budget).unwrap_err();
        assert!(error.to_string().contains("pitfalls"));
    }

    #[test]
    fn meta_contract_qualifies_mandatory_ids_and_rejects_ambiguity() {
        use crate::core::pack_contracts::PackContractPreset;

        let slices = vec![
            budget_slice("alpha", "rule", "ALPHA", false),
            budget_slice("bravo", "rule", "BRAVO", false),
        ];
        let mut contract = PackContractPreset::Complete.contract();
        contract.mandatory_slices = vec!["alpha:rule".into()];
        contract.max_per_group = Some(1);
        let budget = contract_budget(200, contract.clone());
        let packed = pack_contract_slices(&slices, &[], &budget).unwrap();
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].skill_id, "alpha");

        contract.mandatory_slices = vec!["rule".into()];
        assert!(
            MetaSkillManager::qualify_contract(&contract, &slices)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        contract.mandatory_slices = vec!["alpha:absent".into()];
        assert!(
            MetaSkillManager::qualify_contract(&contract, &slices)
                .unwrap_err()
                .to_string()
                .contains("missing or inactive")
        );

        let colliding_display_ids = vec![
            budget_slice("a:b", "c", "FIRST", false),
            budget_slice("a", "b:c", "SECOND", false),
        ];
        assert_ne!(
            MetaSkillManager::packing_id("a:b", "c"),
            MetaSkillManager::packing_id("a", "b:c")
        );
        contract.mandatory_slices = vec!["a:b:c".into()];
        assert!(
            MetaSkillManager::qualify_contract(&contract, &colliding_display_ids)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );

        let mut aliased = budget_slice("canonical", "rule:step", "CANONICAL", false);
        aliased.packing.source_aliases = vec!["retired:source".into()];
        contract.mandatory_slices = vec!["retired:source:rule:step".into()];
        let qualified = MetaSkillManager::qualify_contract(&contract, &[aliased.clone()]).unwrap();
        assert_eq!(
            qualified.mandatory_slices,
            [MetaSkillManager::packing_id("canonical", "rule:step")]
        );
        let collision = budget_slice("retired:source:rule", "step", "OTHER", false);
        assert!(
            MetaSkillManager::qualify_contract(&contract, &[aliased, collision])
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
    }

    #[test]
    fn meta_contract_preserves_source_tags_and_group_limits() {
        use crate::core::pack_contracts::PackContractPreset;

        let ordinary = budget_slice("alpha", "rule", "EQUAL_CONTENT", false);
        let mut preferred = budget_slice("bravo", "rule", "EQUAL_CONTENT", false);
        preferred.packing.tags.push("preferred".into());
        let slices = vec![ordinary, preferred];
        let mut contract = PackContractPreset::Complete.contract();
        contract.max_per_group = Some(1);
        contract.tag_weights = Some(HashMap::from([("preferred".into(), 5.0)]));
        let budget = contract_budget(200, contract);
        let packed = pack_contract_slices(&slices, &[], &budget).unwrap();
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].skill_id, "bravo");
    }

    #[test]
    fn meta_contract_drops_optional_source_when_its_policy_closure_cannot_fit() {
        use crate::core::pack_contracts::PackContractPreset;

        let optional = budget_slice("optional", "step", "OPTIONAL_STEP", false);
        let mut policy = budget_slice(
            "optional",
            "policy-confirm",
            &"SAFETY_POLICY ".repeat(100),
            false,
        );
        policy.packing.slice_type = SliceType::Policy;
        policy.packing.coverage_group = Some("policy".into());
        let mut prerequisite = budget_slice("optional", "preflight", "PREFLIGHT", false);
        prerequisite.packing.slice_type = SliceType::Command;
        prerequisite.packing.coverage_group = Some("commands".into());
        let required = budget_slice("foundation", "rule", "REQUIRED_FOUNDATION", true);
        let mut slices = vec![optional, policy, prerequisite, required];
        let dependencies = vec![SliceDependency {
            dependent: ("optional".into(), "policy-confirm".into()),
            prerequisite: ("optional".into(), "preflight".into()),
        }];
        let budget = contract_budget(100, PackContractPreset::Complete.contract());
        let packed = pack_contract_slices(&slices, &dependencies, &budget).unwrap();
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].skill_id, "foundation");

        let generous = contract_budget(1000, PackContractPreset::Complete.contract());
        let packed = pack_contract_slices(&slices, &dependencies, &generous).unwrap();
        for id in ["step", "policy-confirm", "preflight"] {
            assert!(packed.iter().any(|slice| slice.slice_id == id));
        }
        let rendered = MetaSkillManager::render_packed_content(&packed, &budget_meta_skill());
        assert!(rendered.len().div_ceil(4) <= generous.tokens);

        slices[0].required = true;
        assert!(pack_contract_slices(&slices, &dependencies, &budget).is_err());
    }

    #[test]
    fn uncontracted_meta_pack_never_emits_optional_guidance_without_its_policy() {
        let optional = budget_slice("optional", "step", "OPTIONAL_STEP", false);
        let mut policy = budget_slice("optional", "policy", &"SAFETY_POLICY ".repeat(100), false);
        policy.packing.slice_type = SliceType::Policy;
        let foundation = budget_slice("foundation", "rule", "REQUIRED_FOUNDATION", true);
        let slices = vec![foundation, optional, policy];
        let mut skipped = Vec::new();
        let (mut packed, _) = MetaSkillManager::pack_within_budget(
            &budget_meta_skill(),
            slices.clone(),
            100,
            &mut skipped,
        )
        .unwrap();
        MetaSkillManager::omit_unsafe_optional_sources(&slices, &mut packed, &mut skipped).unwrap();
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].skill_id, "foundation");
        assert!(
            skipped
                .iter()
                .any(|slice| slice.slice_id.as_deref() == Some("step"))
        );
    }

    fn prerequisite_spec(id: &str, requires: &[&str], provides: &[&str]) -> SkillSpec {
        use crate::core::skill::{BlockType, SkillBlock, SkillSection};

        let mut spec = SkillSpec::new(id, id);
        spec.metadata.description = format!("Guidance from {id}");
        spec.metadata.requires = requires.iter().map(|id| (*id).to_string()).collect();
        spec.metadata.provides = provides.iter().map(|id| (*id).to_string()).collect();
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![SkillBlock {
                id: "rule".into(),
                block_type: BlockType::Rule,
                content: format!("{id} overview line\n{id} full instructions"),
            }],
        });
        spec
    }

    fn prerequisite_plan(
        specs: &[SkillSpec],
        root: &str,
        mode: DependencyLoadMode,
        chosen: &HashMap<String, String>,
    ) -> std::result::Result<SkillDependencyPlan, String> {
        let specs: HashMap<_, _> = specs
            .iter()
            .cloned()
            .map(|spec| (spec.metadata.id.clone(), spec))
            .collect();
        let catalog =
            DependencyCatalog::new(&specs, HashSet::new(), HashMap::new(), HashMap::new());
        let conditions = ConditionContext {
            working_dir: Path::new("."),
            tech_stacks: &[],
            loaded_slices: &HashSet::new(),
        };
        PrerequisiteContext {
            package_versions: &[],
            specs: &specs,
            catalog: &catalog,
            conditions: &conditions,
            mode,
            pins: &SourcePins::default(),
        }
        .resolve(root, chosen)
    }

    fn requested_root(skill: &str, slice: &str, required: bool) -> RequestedRoot {
        RequestedRoot {
            key: (skill.into(), slice.into()),
            prerequisites: Vec::new(),
            required,
        }
    }

    #[test]
    fn meta_automatic_catalog_retries_capabilities_without_reinterpreting_exact_names() {
        let specs: HashMap<_, _> = [
            prerequisite_spec("consumer", &["runtime"], &[]),
            prerequisite_spec("exact-consumer", &["a-hidden"], &[]),
            prerequisite_spec("alias-consumer", &["hidden-alias"], &[]),
            prerequisite_spec("a-hidden", &[], &["runtime"]),
            prerequisite_spec("z-usable", &[], &["runtime", "a-hidden", "hidden-alias"]),
        ]
        .into_iter()
        .map(|spec| (spec.metadata.id.clone(), spec))
        .collect();
        let references = HashMap::from([("hidden-alias".into(), "a-hidden".into())]);
        let automatic = DependencyCatalog::new(
            &specs,
            HashSet::new(),
            HashMap::from([(
                "a-hidden".into(),
                "excluded from automatic disclosure".into(),
            )]),
            references.clone(),
        );
        let conditions = ConditionContext {
            working_dir: Path::new("."),
            tech_stacks: &[],
            loaded_slices: &HashSet::new(),
        };
        let context = PrerequisiteContext {
            package_versions: &[],
            specs: &specs,
            catalog: &automatic,
            conditions: &conditions,
            mode: DependencyLoadMode::Auto,
            pins: &SourcePins::default(),
        };
        let selected = context.resolve("consumer", &HashMap::new()).unwrap();
        assert_eq!(selected.providers["runtime"], "z-usable");
        assert_eq!(selected.ordered, ["z-usable", "consumer"]);
        for source in ["exact-consumer", "alias-consumer"] {
            assert!(
                context.resolve(source, &HashMap::new()).is_err(),
                "{source}"
            );
        }
        let manual = DependencyCatalog::new(&specs, HashSet::new(), HashMap::new(), references);
        let context = PrerequisiteContext {
            catalog: &manual,
            ..context
        };
        for source in ["consumer", "exact-consumer", "alias-consumer"] {
            let selected = context.resolve(source, &HashMap::new()).unwrap();
            assert_eq!(selected.ordered, ["a-hidden", source]);
            assert!(!selected.selections.contains_key("z-usable"));
        }
    }

    #[test]
    fn meta_prerequisites_pin_provider_choices_before_recursing() {
        // The first X provider can only work by secretly changing X's
        // provider inside its own closure. Reject that whole trial, then use
        // the viable alternative consistently for later roots as well.
        let specs = vec![
            prerequisite_spec("consumer", &["x"], &[]),
            prerequisite_spec("a-provider", &["y"], &["x"]),
            prerequisite_spec("middle", &["x"], &["y"]),
            prerequisite_spec("z-provider", &[], &["x"]),
        ];
        let plan = prerequisite_plan(
            &specs,
            "consumer",
            DependencyLoadMode::Full,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(plan.providers["x"], "z-provider");
        assert_eq!(plan.ordered, ["z-provider", "consumer"]);
        assert!(!plan.selections.contains_key("a-provider"));
        assert!(!plan.selections.contains_key("middle"));
        let later =
            prerequisite_plan(&specs, "middle", DependencyLoadMode::Full, &plan.providers).unwrap();
        assert_eq!(later.providers["x"], "z-provider");
        assert_eq!(later.ordered, ["z-provider", "middle"]);
    }

    #[test]
    fn meta_prerequisites_prefer_exact_ids_over_self_provided_capabilities() {
        let mut specs = vec![
            prerequisite_spec("consumer", &["foundation"], &["foundation"]),
            prerequisite_spec("foundation", &[], &[]),
        ];
        let plan = prerequisite_plan(
            &specs,
            "consumer",
            DependencyLoadMode::Full,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(plan.ordered, ["foundation", "consumer"]);
        assert_eq!(plan.providers["foundation"], "foundation");

        specs[1].metadata.platforms = vec!["not-a-supported-os".into()];
        let error = prerequisite_plan(
            &specs,
            "consumer",
            DependencyLoadMode::Full,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(
            error.contains("foundation") && error.contains("platform"),
            "{error}"
        );

        specs.pop();
        let plan = prerequisite_plan(
            &specs,
            "consumer",
            DependencyLoadMode::Full,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(plan.ordered, ["consumer"]);
    }

    #[test]
    fn meta_prerequisites_try_viable_providers_and_supply_rule_only_overviews() {
        use crate::core::skill::{BlockType, SkillBlock};

        let mut unavailable = prerequisite_spec("a-unavailable", &[], &["capability"]);
        unavailable.metadata.platforms = vec!["not-a-supported-os".into()];
        let mut invalid = prerequisite_spec("b-invalid", &[], &["capability"]);
        invalid.sections[0].blocks[0].content = "::: requires missing :::\nINVALID_GUIDANCE".into();
        let mut valid = prerequisite_spec("z-valid", &[], &["capability"]);
        valid.sections[0].blocks.extend([
            SkillBlock {
                id: "setup".into(),
                block_type: BlockType::Command,
                content: "SETUP_CHECK".into(),
            },
            SkillBlock {
                id: "policy-confirm".into(),
                block_type: BlockType::Rule,
                content: "::: requires setup :::\nCOMPLETE_SAFETY_POLICY".into(),
            },
        ]);
        let specs = vec![
            prerequisite_spec("consumer", &["capability"], &[]),
            unavailable,
            invalid,
            valid,
        ];
        let plan = prerequisite_plan(
            &specs,
            "consumer",
            DependencyLoadMode::Auto,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(plan.providers["capability"], "z-valid");
        let selected = &plan.selections["z-valid"].slices;
        assert!(
            selected
                .iter()
                .any(|slice| slice.packing.slice_type == SliceType::Overview
                    && slice.content.contains("z-valid overview line"))
        );
        assert!(selected.iter().any(|slice| slice.slice_id == "setup"));
        assert!(
            selected
                .iter()
                .any(|slice| slice.content == "COMPLETE_SAFETY_POLICY")
        );
        assert!(
            !selected
                .iter()
                .any(|slice| slice.content.contains("z-valid full instructions"))
        );

        let full = prerequisite_plan(
            &specs,
            "consumer",
            DependencyLoadMode::Full,
            &HashMap::new(),
        )
        .unwrap();
        assert!(
            full.selections["z-valid"]
                .slices
                .iter()
                .any(|slice| slice.content.contains("z-valid full instructions"))
        );
    }

    #[test]
    fn meta_prerequisites_fail_on_missing_capabilities_and_real_cycles() {
        let missing = vec![prerequisite_spec(
            "consumer",
            &["ms-nonexistent-capability-for-test"],
            &[],
        )];
        let error = prerequisite_plan(
            &missing,
            "consumer",
            DependencyLoadMode::Full,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(
            error.contains("ms-nonexistent-capability-for-test"),
            "{error}"
        );
        let cyclic = vec![
            prerequisite_spec("alpha", &["bravo"], &[]),
            prerequisite_spec("bravo", &["alpha"], &[]),
        ];
        let error = prerequisite_plan(&cyclic, "alpha", DependencyLoadMode::Full, &HashMap::new())
            .unwrap_err();
        assert!(error.contains("dependency cycle"), "{error}");
    }

    #[test]
    fn meta_prerequisite_closures_share_budget_without_orphaning_optional_providers() {
        let meta = budget_meta_skill();
        let slices = vec![
            budget_slice("a-consumer", "root", "REQUIRED_CONSUMER", true),
            budget_slice("z-provider", "base", "SHARED_PROVIDER", false),
            budget_slice("zz-foundation", "setup", "TRANSITIVE_SETUP", false),
            budget_slice("optional", "large", &"TOO_LARGE ".repeat(200), false),
            budget_slice("orphan", "detail", "ORPHAN_PROVIDER", false),
            budget_slice("small", "rule", "USE_REMAINING_BUDGET", false),
        ];
        let dependencies = vec![
            SliceDependency {
                dependent: ("a-consumer".into(), "root".into()),
                prerequisite: ("z-provider".into(), "base".into()),
            },
            SliceDependency {
                dependent: ("z-provider".into(), "base".into()),
                prerequisite: ("zz-foundation".into(), "setup".into()),
            },
            SliceDependency {
                dependent: ("optional".into(), "large".into()),
                prerequisite: ("z-provider".into(), "base".into()),
            },
            SliceDependency {
                dependent: ("optional".into(), "large".into()),
                prerequisite: ("orphan".into(), "detail".into()),
            },
        ];
        let roots = vec![
            requested_root("a-consumer", "root", true),
            requested_root("optional", "large", false),
            requested_root("small", "rule", false),
        ];
        let mut expected = vec![
            slices[0].clone(),
            slices[1].clone(),
            slices[2].clone(),
            slices[5].clone(),
        ];
        MetaSkillManager::order_packed_slices(&mut expected, &dependencies).unwrap();
        let budget = MetaSkillManager::render_packed_content(&expected, &meta)
            .len()
            .div_ceil(4);
        let packed = MetaSkillManager::pack_closed_within_budget(
            &meta,
            &slices,
            &dependencies,
            &HashSet::new(),
            &roots,
            budget,
            &mut Vec::new(),
        )
        .unwrap();
        let content = MetaSkillManager::render_packed_content(&packed, &meta);
        assert_eq!(packed.len(), 4);
        assert!(content.contains("USE_REMAINING_BUDGET"));
        assert!(!content.contains("ORPHAN_PROVIDER") && !content.contains("TOO_LARGE"));
        assert_eq!(content.matches("SHARED_PROVIDER").count(), 1);
        assert!(content.find("TRANSITIVE_SETUP") < content.find("SHARED_PROVIDER"));
        assert!(content.find("SHARED_PROVIDER") < content.find("REQUIRED_CONSUMER"));
        assert_eq!(content.len().div_ceil(4), budget);
    }

    #[test]
    fn meta_contract_reclaims_orphan_budget_and_rechecks_coverage() {
        use crate::core::pack_contracts::PackContractPreset;

        let mut root = budget_slice("large", "root", &"UNAFFORDABLE ".repeat(200), false);
        root.packing.coverage_group = Some("examples".into());
        let provider = budget_slice("provider", "rule", "P", false);
        let independent = budget_slice("independent", "rule", "INDEPENDENT_RULE", false);
        let slices = vec![root, provider, independent];
        let dependencies = vec![SliceDependency {
            dependent: ("large".into(), "root".into()),
            prerequisite: ("provider".into(), "rule".into()),
        }];
        let roots = vec![
            requested_root("large", "root", false),
            requested_root("independent", "rule", false),
        ];
        let mut contract = PackContractPreset::Complete.contract();
        contract.required_groups = vec!["rules".into()];
        contract.max_per_group = Some(1);
        let budget = contract_budget(150, contract.clone());
        let packed = MetaSkillManager::pack_with_contract(
            &budget_meta_skill(),
            &slices,
            &dependencies,
            &HashSet::new(),
            &roots,
            &budget,
            &contract,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].skill_id, "independent");
        assert!(
            MetaSkillManager::pack_with_contract(
                &budget_meta_skill(),
                &slices[..2],
                &dependencies,
                &HashSet::new(),
                &roots[..1],
                &budget,
                &contract,
                &mut Vec::new(),
            )
            .is_err(),
            "coverage supplied only by an orphan must not count"
        );
    }

    #[test]
    fn meta_conditional_provider_references_keep_presence_without_false_ordering_cycles() {
        use crate::core::pack_contracts::PackContractPreset;

        let meta = budget_meta_skill();
        let mut slices = vec![
            budget_slice("a-consumer", "root", "CONSUMER_GUIDANCE", false),
            budget_slice("z-provider", "rule", "PROVIDER_GUIDANCE", false),
        ];
        let dependencies = vec![SliceDependency {
            dependent: ("a-consumer".into(), "root".into()),
            prerequisite: ("z-provider".into(), "rule".into()),
        }];
        let mut provider_ref = requested_root("z-provider", "rule", false);
        provider_ref
            .prerequisites
            .push(("a-consumer".into(), "root".into()));
        let mut roots = vec![requested_root("a-consumer", "root", false), provider_ref];
        let budget = contract_budget(1000, PackContractPreset::Complete.contract());
        for contracted in [false, true] {
            let mut packed = if contracted {
                MetaSkillManager::pack_with_contract(
                    &meta,
                    &slices,
                    &dependencies,
                    &HashSet::new(),
                    &roots,
                    &budget,
                    budget.contract.as_ref().unwrap(),
                    &mut Vec::new(),
                )
                .unwrap()
            } else {
                MetaSkillManager::pack_closed_within_budget(
                    &meta,
                    &slices,
                    &dependencies,
                    &HashSet::new(),
                    &roots,
                    1000,
                    &mut Vec::new(),
                )
                .unwrap()
            };
            MetaSkillManager::order_packed_slices(&mut packed, &dependencies).unwrap();
            assert_eq!(packed.len(), 2);
            assert_eq!(packed[0].skill_id, "z-provider");
        }

        slices[0].content = "UNAFFORDABLE_CONSUMER ".repeat(100);
        let tight = contract_budget(100, PackContractPreset::Complete.contract());
        let packed = MetaSkillManager::pack_with_contract(
            &meta,
            &slices,
            &dependencies,
            &HashSet::new(),
            &roots,
            &tight,
            tight.contract.as_ref().unwrap(),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(
            packed.is_empty(),
            "a conditional reference cannot orphan its provider"
        );

        // Another consumer is an independent reason to retain the provider;
        // the optional reference's reverse condition must not poison it.
        slices.push(budget_slice("independent", "root", "OTHER_CONSUMER", true));
        let mut dependencies = dependencies;
        dependencies.push(SliceDependency {
            dependent: ("independent".into(), "root".into()),
            prerequisite: ("z-provider".into(), "rule".into()),
        });
        roots.push(requested_root("independent", "root", true));
        let packed = MetaSkillManager::pack_closed_within_budget(
            &meta,
            &slices,
            &dependencies,
            &HashSet::new(),
            &roots,
            100,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(packed.iter().any(|slice| slice.skill_id == "z-provider"));
        assert!(!packed.iter().any(|slice| slice.skill_id == "a-consumer"));

        roots[1].required = true;
        assert!(
            MetaSkillManager::pack_closed_within_budget(
                &meta,
                &slices,
                &dependencies,
                &HashSet::new(),
                &roots,
                100,
                &mut Vec::new(),
            )
            .is_err(),
            "a required conditional reference must retain its condition"
        );
    }

    #[test]
    fn meta_reference_presence_closes_transitively_and_accepts_independent_paths() {
        use crate::core::pack_contracts::PackContractPreset;

        let slices = vec![
            budget_slice("a", "root", "REQUIRED_A", true),
            budget_slice("b", "rule", "CONDITIONAL_B", false),
            budget_slice("c", "large", &"UNAFFORDABLE_C ".repeat(150), false),
        ];
        let a = ("a".to_string(), "root".to_string());
        let b = ("b".to_string(), "rule".to_string());
        let c = ("c".to_string(), "large".to_string());
        let roots = vec![
            RequestedRoot {
                key: a.clone(),
                prerequisites: vec![b.clone()],
                required: true,
            },
            RequestedRoot {
                key: b.clone(),
                prerequisites: vec![c.clone()],
                required: false,
            },
            requested_root("c", "large", false),
        ];
        let mut paths = HashMap::from([
            (a, vec![vec![b.clone()]]),
            (b.clone(), vec![vec![c.clone()]]),
            (c.clone(), vec![Vec::new()]),
        ]);
        let mut dependent = roots.clone();
        MetaSkillManager::expand_reference_requirements(&mut dependent, &paths, &HashSet::new())
            .unwrap();
        assert!(dependent[0].prerequisites.contains(&c));
        let budget = contract_budget(100, PackContractPreset::Complete.contract());
        assert!(
            MetaSkillManager::pack_closed_within_budget(
                &budget_meta_skill(),
                &slices,
                &[],
                &HashSet::new(),
                &dependent,
                100,
                &mut Vec::new(),
            )
            .is_err()
        );
        assert!(
            MetaSkillManager::pack_with_contract(
                &budget_meta_skill(),
                &slices,
                &[],
                &HashSet::new(),
                &dependent,
                &budget,
                budget.contract.as_ref().unwrap(),
                &mut Vec::new(),
            )
            .is_err()
        );

        // A later unconditional reference or intrinsic provider path is an
        // independent justification for B. Its earlier condition must not
        // become a global requirement attached to every use of B.
        paths.get_mut(&b).unwrap().push(Vec::new());
        let mut independent = roots;
        independent.push(requested_root("b", "rule", false));
        MetaSkillManager::expand_reference_requirements(&mut independent, &paths, &HashSet::new())
            .unwrap();
        assert_eq!(independent[0].prerequisites, [b]);
        let packed = MetaSkillManager::pack_closed_within_budget(
            &budget_meta_skill(),
            &slices,
            &[],
            &HashSet::new(),
            &independent,
            100,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(packed.len(), 2);
        assert!(!packed.iter().any(|slice| slice.skill_id == "c"));
        let packed = MetaSkillManager::pack_with_contract(
            &budget_meta_skill(),
            &slices,
            &[],
            &HashSet::new(),
            &independent,
            &budget,
            budget.contract.as_ref().unwrap(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(packed.len(), 2);
    }

    #[test]
    fn meta_dependency_aliases_outrank_capabilities_and_broken_aliases_stay_unavailable() {
        let specs: HashMap<_, _> = [
            prerequisite_spec("consumer", &["legacy"], &[]),
            prerequisite_spec("canonical", &[], &[]),
            prerequisite_spec("unrelated", &[], &["legacy"]),
        ]
        .into_iter()
        .map(|spec| (spec.metadata.id.clone(), spec))
        .collect();
        let mut catalog = DependencyCatalog::new(
            &specs,
            HashSet::new(),
            HashMap::new(),
            HashMap::from([("legacy".into(), "canonical".into())]),
        );
        catalog
            .reference_warnings
            .insert("legacy".into(), vec!["using canonical replacement".into()]);
        let conditions = ConditionContext {
            working_dir: Path::new("."),
            tech_stacks: &[],
            loaded_slices: &HashSet::new(),
        };
        let context = PrerequisiteContext {
            package_versions: &[],
            specs: &specs,
            catalog: &catalog,
            conditions: &conditions,
            mode: DependencyLoadMode::Full,
            pins: &SourcePins::default(),
        };
        let plan = context.resolve("consumer", &HashMap::new()).unwrap();
        assert_eq!(plan.ordered, ["canonical", "consumer"]);
        assert_eq!(plan.providers["legacy"], "canonical");
        assert_eq!(plan.warnings["canonical"], ["using canonical replacement"]);

        let unavailable = DependencyCatalog::new(
            &specs,
            HashSet::from(["legacy".into()]),
            HashMap::from([("legacy".into(), "dangling alias".into())]),
            HashMap::new(),
        );
        let context = PrerequisiteContext {
            catalog: &unavailable,
            ..context
        };
        let error = context.resolve("consumer", &HashMap::new()).unwrap_err();
        assert!(
            error.contains("dangling alias"),
            "must not select unrelated capability: {error}"
        );
    }

    #[test]
    fn meta_canonical_source_pins_preserve_conflicts() {
        let mut spec = prerequisite_spec("canonical", &[], &[]);
        spec.metadata.version = "2.0.0".into();
        let pins = SourcePins::from_strategy(
            &PinStrategy::PerSkill(HashMap::from([
                ("legacy".into(), "1.0.0".into()),
                ("canonical".into(), "2.0.0".into()),
            ])),
            |_| "canonical".to_string(),
        );
        let error = MetaSkillManager::check_source_version(&spec, &pins).unwrap_err();
        assert!(error.contains("conflicting version pins"), "{error}");
    }

    #[test]
    fn prospective_sources_enforce_exact_and_per_skill_versions() {
        let mut source = prerequisite_spec("canonical", &[], &[]);
        source.metadata.version = "1.2.3".into();
        assert!(
            MetaSkillManager::validate_source_pin(
                &source,
                &PinStrategy::ExactVersion("1.2.3".into()),
            )
            .is_ok()
        );
        for strategy in [
            PinStrategy::ExactVersion("1.2.4".into()),
            PinStrategy::PerSkill(HashMap::from([("canonical".into(), "1.2.4".into())])),
        ] {
            let error = MetaSkillManager::validate_source_pin(&source, &strategy).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("version mismatch for 'canonical'")
            );
        }
        assert!(
            MetaSkillManager::validate_source_pin(
                &source,
                &PinStrategy::PerSkill(HashMap::from([
                    ("canonical".into(), "1.2.3".into()),
                    ("unselected".into(), String::new()),
                ])),
            )
            .is_ok()
        );
        let error = MetaSkillManager::validate_source_pin(
            &source,
            &PinStrategy::ExactVersion(String::new()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("empty version pin"));
        for strategy in [
            PinStrategy::LocalInstalled,
            PinStrategy::LatestCompatible,
            PinStrategy::FloatingMajor,
        ] {
            assert!(MetaSkillManager::validate_source_pin(&source, &strategy).is_ok());
        }
    }

    #[test]
    fn prospective_sources_preserve_locked_content_versions_and_identity() {
        let mut source = prerequisite_spec("canonical", &[], &[]);
        source.metadata.version = "1.2.3".into();
        let snapshot = MetaSkillManager::snapshot_source(&source).unwrap();
        let content_pin = PinStrategy::Locked {
            policy: PinPolicy::Content,
            sources: BTreeMap::from([("canonical".into(), snapshot.clone())]),
        };
        assert!(MetaSkillManager::validate_source_pin(&source, &content_pin).is_ok());

        let mut changed = source.clone();
        changed.sections[0].blocks[0].content = "Changed effective guidance".into();
        let error = MetaSkillManager::validate_source_pin(&changed, &content_pin).unwrap_err();
        assert!(error.to_string().contains("content drift for 'canonical'"));

        let compatible_pin = PinStrategy::Locked {
            policy: PinPolicy::Compatible,
            sources: BTreeMap::from([("canonical".into(), snapshot)]),
        };
        assert!(MetaSkillManager::validate_source_pin(&changed, &compatible_pin).is_err());
        changed.metadata.version = "1.2.4".into();
        assert!(MetaSkillManager::validate_source_pin(&changed, &compatible_pin).is_ok());
        changed.metadata.version = "2.0.0".into();
        let error = MetaSkillManager::validate_source_pin(&changed, &compatible_pin).unwrap_err();
        assert!(error.to_string().contains("version drift"));

        let pins = SourcePins::from_strategy(&content_pin, |_| "replacement".into());
        source.metadata.id = "replacement".into();
        assert!(
            MetaSkillManager::check_source_version(&source, &pins)
                .unwrap_err()
                .contains("no saved pin")
        );
        let error = MetaSkillManager::validate_source_pin(&source, &content_pin).unwrap_err();
        assert!(error.to_string().contains("no saved pin"));
    }

    fn locked_source(spec: &SkillSpec, policy: PinPolicy) -> SourcePins {
        SourcePins {
            locked: Some((
                policy,
                BTreeMap::from([(
                    spec.metadata.id.clone(),
                    MetaSkillManager::snapshot_source(spec).unwrap(),
                )]),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn content_pins_detect_stable_slice_and_metadata_drift_without_a_version() {
        let mut source = prerequisite_spec("unversioned", &[], &[]);
        source.metadata.version.clear();
        let pins = locked_source(&source, PinPolicy::Content);
        assert!(MetaSkillManager::check_source_version(&source, &pins).is_ok());

        let mut changed = source.clone();
        changed.sections[0].blocks[0].content = "REPLACEMENT_GUIDANCE".into();
        let error = MetaSkillManager::check_source_version(&changed, &pins).unwrap_err();
        assert!(error.contains("content drift"), "{error}");
        assert!(error.contains("unversioned:rule"), "{error}");

        changed = source.clone();
        changed.metadata.requires.push("new-prerequisite".into());
        let error = MetaSkillManager::check_source_version(&changed, &pins).unwrap_err();
        assert!(error.contains("effective source"), "{error}");
        let refreshed = locked_source(&changed, PinPolicy::Content);
        assert!(MetaSkillManager::check_source_version(&changed, &refreshed).is_ok());
        assert!(MetaSkillManager::check_source_version(&source, &refreshed).is_err());
    }

    #[test]
    fn floating_pins_allow_newer_compatible_content_but_reject_republished_versions() {
        let mut source = prerequisite_spec("versioned", &[], &[]);
        source.metadata.version = "1.2.3".into();
        for policy in [PinPolicy::Compatible, PinPolicy::Major] {
            let pins = locked_source(&source, policy);
            let mut changed = source.clone();
            changed.sections[0].blocks[0].content = "NEW_GUIDANCE".into();
            assert!(MetaSkillManager::check_source_version(&changed, &pins).is_err());
            for version in ["1.2.4", "1.9.0"] {
                changed.metadata.version = version.into();
                assert!(
                    MetaSkillManager::check_source_version(&changed, &pins).is_ok(),
                    "{policy:?}: {version}"
                );
            }
            for version in ["1.2.2", "2.0.0", "", "unversioned", "2.0.0-beta.1"] {
                changed.metadata.version = version.into();
                assert!(
                    MetaSkillManager::check_source_version(&changed, &pins).is_err(),
                    "{policy:?}: {version}"
                );
            }
        }
        source.metadata.version = "0.2.3".into();
        let compatible = locked_source(&source, PinPolicy::Compatible);
        let major = locked_source(&source, PinPolicy::Major);
        source.metadata.version = "0.3.0".into();
        assert!(MetaSkillManager::check_source_version(&source, &compatible).is_err());
        assert!(MetaSkillManager::check_source_version(&source, &major).is_ok());
    }

    #[test]
    fn explicit_pins_reject_missing_source_identity_and_missing_versions() {
        let mut source = prerequisite_spec("original", &[], &[]);
        let pins = locked_source(&source, PinPolicy::Content);
        source.metadata.id = "replacement".into();
        let error = MetaSkillManager::check_source_version(&source, &pins).unwrap_err();
        assert!(error.contains("no saved pin"), "{error}");

        source.metadata.version.clear();
        let exact = SourcePins {
            exact: Some("1.0.0".into()),
            ..Default::default()
        };
        let error = MetaSkillManager::check_source_version(&source, &exact).unwrap_err();
        assert!(error.contains("<missing>"), "{error}");
        let empty = SourcePins {
            exact: Some(String::new()),
            ..Default::default()
        };
        assert!(
            MetaSkillManager::check_source_version(&source, &empty)
                .unwrap_err()
                .contains("empty version pin")
        );

        let mut legacy = budget_meta_skill();
        assert!(
            MetaSkillManager::unanchored_pin_warning(&legacy)
                .unwrap()
                .contains("NOT enforced")
        );
        legacy.pin_strategy = PinStrategy::LocalInstalled;
        assert!(MetaSkillManager::unanchored_pin_warning(&legacy).is_none());
    }

    #[test]
    fn condition_evaluates_tech_stack() {
        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &["rust".to_string(), "typescript".to_string()],
            loaded_slices: &HashSet::new(),
        };

        assert!(ctx.evaluate(&SliceCondition::TechStack {
            value: "rust".to_string()
        }));
        assert!(ctx.evaluate(&SliceCondition::TechStack {
            value: "RUST".to_string()
        }));
        assert!(!ctx.evaluate(&SliceCondition::TechStack {
            value: "python".to_string()
        }));
    }

    #[test]
    fn condition_evaluates_env_var() {
        // Test that existing env vars are detected correctly.
        // We check a variable that is typically set in all environments.
        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &[],
            loaded_slices: &HashSet::new(),
        };

        // PATH is almost always set
        assert!(ctx.evaluate(&SliceCondition::EnvVar {
            value: "PATH".to_string()
        }));
        // This variable should not exist
        assert!(!ctx.evaluate(&SliceCondition::EnvVar {
            value: "MS_TEST_NONEXISTENT_VAR_12345".to_string()
        }));
    }

    #[test]
    fn condition_evaluates_depends_on() {
        let mut loaded = HashSet::new();
        loaded.insert(("skill-a".to_string(), "slice-1".to_string()));

        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &[],
            loaded_slices: &loaded,
        };

        assert!(ctx.evaluate(&SliceCondition::DependsOn {
            skill_id: "skill-a".to_string(),
            slice_id: "slice-1".to_string(),
        }));
        assert!(!ctx.evaluate(&SliceCondition::DependsOn {
            skill_id: "skill-b".to_string(),
            slice_id: "slice-2".to_string(),
        }));
    }

    #[test]
    fn condition_file_exists_blocks_traversal() {
        let ctx = ConditionContext {
            working_dir: Path::new("/tmp/project"),
            tech_stacks: &[],
            loaded_slices: &HashSet::new(),
        };

        // Should return false (safe default) for unsafe paths, even if they exist
        assert!(!ctx.evaluate(&SliceCondition::FileExists {
            value: "/etc/passwd".to_string()
        }));
        assert!(!ctx.evaluate(&SliceCondition::FileExists {
            value: "../outside".to_string()
        }));

        // Safe relative path
        // Note: we can't easily test true positive without fs, but false positive on unsafe is key
    }

    // =========================================
    // is_safe_relative_path Tests
    // =========================================

    #[test]
    fn safe_relative_path_simple() {
        assert!(is_safe_relative_path("file.txt"));
        assert!(is_safe_relative_path("src/main.rs"));
        assert!(is_safe_relative_path("a/b/c/d.txt"));
    }

    #[test]
    fn safe_relative_path_blocks_absolute() {
        assert!(!is_safe_relative_path("/etc/passwd"));
        assert!(!is_safe_relative_path("/home/user/file.txt"));
    }

    #[test]
    fn safe_relative_path_blocks_parent_traversal() {
        assert!(!is_safe_relative_path("../file.txt"));
        assert!(!is_safe_relative_path("a/../../../etc/passwd"));
        assert!(!is_safe_relative_path(".."));
    }

    #[test]
    fn safe_relative_path_allows_current_dir() {
        assert!(is_safe_relative_path("./file.txt"));
        assert!(is_safe_relative_path("./src/main.rs"));
    }

    // =========================================
    // ConditionContext evaluate_all Tests
    // =========================================

    #[test]
    fn evaluate_all_empty_conditions() {
        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &[],
            loaded_slices: &HashSet::new(),
        };

        // Empty conditions should return true (all satisfied)
        assert!(ctx.evaluate_all(&[]));
    }

    #[test]
    fn evaluate_all_single_condition_true() {
        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &["rust".to_string()],
            loaded_slices: &HashSet::new(),
        };

        let conditions = vec![SliceCondition::TechStack {
            value: "rust".to_string(),
        }];
        assert!(ctx.evaluate_all(&conditions));
    }

    #[test]
    fn evaluate_all_single_condition_false() {
        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &[],
            loaded_slices: &HashSet::new(),
        };

        let conditions = vec![SliceCondition::TechStack {
            value: "rust".to_string(),
        }];
        assert!(!ctx.evaluate_all(&conditions));
    }

    #[test]
    fn evaluate_all_multiple_conditions_all_true() {
        let mut loaded = HashSet::new();
        loaded.insert(("skill-a".to_string(), "slice-1".to_string()));

        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &["rust".to_string()],
            loaded_slices: &loaded,
        };

        let conditions = vec![
            SliceCondition::TechStack {
                value: "rust".to_string(),
            },
            SliceCondition::DependsOn {
                skill_id: "skill-a".to_string(),
                slice_id: "slice-1".to_string(),
            },
        ];
        assert!(ctx.evaluate_all(&conditions));
    }

    #[test]
    fn evaluate_all_multiple_conditions_one_false() {
        let ctx = ConditionContext {
            working_dir: Path::new("/tmp"),
            tech_stacks: &["rust".to_string()],
            loaded_slices: &HashSet::new(),
        };

        let conditions = vec![
            SliceCondition::TechStack {
                value: "rust".to_string(),
            }, // true
            SliceCondition::TechStack {
                value: "python".to_string(),
            }, // false
        ];
        assert!(!ctx.evaluate_all(&conditions));
    }

    // =========================================
    // SkipReason Tests
    // =========================================

    #[test]
    fn skip_reason_variants() {
        let _ = SkipReason::ConditionNotMet("test".to_string());
        let _ = SkipReason::BudgetExceeded;
        let _ = SkipReason::SkillNotFound;
        let _ = SkipReason::SliceNotFound;
        let _ = SkipReason::ResolutionError("error".to_string());
    }

    #[test]
    fn skip_reason_debug() {
        let reason = SkipReason::BudgetExceeded;
        let debug = format!("{:?}", reason);
        assert!(debug.contains("BudgetExceeded"));
    }

    // =========================================
    // SkippedSlice Tests
    // =========================================

    #[test]
    fn skipped_slice_debug() {
        let skipped = SkippedSlice {
            skill_id: "skill-a".to_string(),
            slice_id: Some("slice-1".to_string()),
            reason: SkipReason::BudgetExceeded,
        };
        let debug = format!("{:?}", skipped);
        assert!(debug.contains("SkippedSlice"));
        assert!(debug.contains("skill-a"));
    }

    // =========================================
    // ResolvedSlice Tests
    // =========================================

    #[test]
    fn resolved_slice_clone() {
        let mut slice = budget_slice("skill-a", "slice-1", "content", true);
        slice.token_estimate = 100;
        let cloned = slice.clone();
        assert_eq!(cloned.skill_id, "skill-a");
        assert_eq!(cloned.token_estimate, 100);
    }

    #[test]
    fn resolved_slice_debug() {
        let slice = budget_slice("skill-a", "slice-1", "content", true);
        let debug = format!("{:?}", slice);
        assert!(debug.contains("ResolvedSlice"));
        assert!(debug.contains("skill-a"));
    }

    // =========================================
    // MetaSkillLoadResult Tests
    // =========================================

    #[test]
    fn load_result_debug() {
        let result = MetaSkillLoadResult {
            meta_skill_id: "meta-1".to_string(),
            slices: vec![],
            tokens_used: 500,
            skipped: vec![],
            packed_content: "content".to_string(),
            warnings: vec![],
            rule_exposures: BTreeMap::new(),
        };
        let debug = format!("{:?}", result);
        assert!(debug.contains("MetaSkillLoadResult"));
        assert!(debug.contains("meta-1"));
    }
}
