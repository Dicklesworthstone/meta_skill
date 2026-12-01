//! `MetaSkill` manager - resolves slices, evaluates conditions, and packs content.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::app::AppContext;
use crate::core::disclosure::TokenBudget;
use crate::core::overlay::{OverlayContext, apply_overlays_from_dir_with_warnings};
use crate::core::packing::{ConstrainedPacker, MandatorySlice, PackConstraints};
use crate::core::resolution::{DbSkillRepository, SkillRepository, resolve_full};
use crate::core::skill::{PackContract, SkillSlice, SkillSpec, SliceType};
use crate::core::slicing::SkillSlicer;
use crate::error::{MsError, Result};
use crate::storage::sqlite::SkillRecord;

use super::types::{MetaDisclosureLevel, MetaSkill, MetaSkillSliceRef, SliceCondition};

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

/// Canonical scoring metadata retained when a source becomes part of a task kit.
/// The rendered content remains in `ResolvedSlice`, without a second copy here.
#[derive(Debug, Clone)]
struct SlicePackingMetadata {
    slice_type: SliceType,
    utility_score: f32,
    coverage_group: Option<String>,
    tags: Vec<String>,
}

impl From<&SkillSlice> for SlicePackingMetadata {
    fn from(slice: &SkillSlice) -> Self {
        Self {
            slice_type: slice.slice_type,
            utility_score: slice.utility_score,
            coverage_group: slice.coverage_group.clone(),
            tags: slice.tags.clone(),
        }
    }
}

/// A slice that was skipped during loading.
#[derive(Debug)]
pub struct SkippedSlice {
    pub skill_id: String,
    pub slice_id: Option<String>,
    pub reason: SkipReason,
}

/// A conditional relationship established while resolving slice references.
struct SliceDependency {
    dependent: (String, String),
    prerequisite: (String, String),
}

struct SliceSelection {
    slices: Vec<ResolvedSlice>,
    roots: HashSet<String>,
    dependencies: Vec<SliceDependency>,
    skipped: Vec<SkippedSlice>,
}

/// Reason a slice was skipped.
#[derive(Debug)]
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
                    self.working_dir.join(value).exists()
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
}

impl<'a> MetaSkillManager<'a> {
    #[must_use]
    pub const fn new(ctx: &'a AppContext) -> Self {
        Self { ctx }
    }

    /// Load a meta-skill and resolve all slices.
    pub fn load(
        &self,
        meta_skill: &MetaSkill,
        budget: &TokenBudget,
        condition_ctx: &ConditionContext,
    ) -> Result<MetaSkillLoadResult> {
        let mut resolved_slices: Vec<ResolvedSlice> = Vec::new();
        let mut resolved_positions: HashMap<(String, String), usize> = HashMap::new();
        let mut skipped = Vec::new();
        let mut warnings = Vec::new();
        let mut loaded_slice_keys: HashSet<(String, String)> = condition_ctx.loaded_slices.clone();
        let mut parsed_skills_cache: HashMap<String, SkillSpec> = HashMap::new();
        let mut slice_dependencies = Vec::new();

        for slice_ref in &meta_skill.slices {
            let resolution = self.resolve_slice_ref(
                slice_ref,
                &meta_skill.pin_strategy,
                condition_ctx,
                &loaded_slice_keys,
                &mut parsed_skills_cache,
                &mut warnings,
            );

            match resolution {
                SliceResolution::Resolved(selection) => {
                    slice_dependencies.extend(selection.dependencies);
                    skipped.extend(selection.skipped);
                    for slice in selection.slices {
                        for condition in &slice_ref.conditions {
                            if let SliceCondition::DependsOn { skill_id, slice_id } = condition
                                && selection.roots.contains(&slice.slice_id)
                                && (slice.skill_id != *skill_id || slice.slice_id != *slice_id)
                            {
                                // Only requested roots inherit the reference's
                                // conditions. Applying them to auto-included
                                // prerequisites can invent dependency cycles.
                                slice_dependencies.push(SliceDependency {
                                    dependent: (slice.skill_id.clone(), slice.slice_id.clone()),
                                    prerequisite: (skill_id.clone(), slice_id.clone()),
                                });
                            }
                        }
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
                    if slice_ref.required && !matches!(skip.reason, SkipReason::ConditionNotMet(_))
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

        // A prerequisite inherits the priority and required status of its
        // dependent, so it cannot be demoted by another, optional reference.
        resolved_slices.sort_by(|a, b| {
            b.required
                .cmp(&a.required)
                .then_with(|| b.priority.cmp(&a.priority))
        });

        let mut packed_slices = if let Some(contract) = &budget.contract {
            Self::pack_with_contract(
                meta_skill,
                &resolved_slices,
                &slice_dependencies,
                condition_ctx.loaded_slices,
                budget,
                contract,
                &mut skipped,
            )?
        } else {
            // Uncontracted kits retain their curated priority ordering and
            // exact rendered-budget accounting.
            Self::pack_within_budget(
                meta_skill,
                resolved_slices.clone(),
                budget.tokens,
                &mut skipped,
            )?
            .0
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

        let packed_content = Self::render_packed_content(&packed_slices, meta_skill);
        let tokens_used = packed_content.len().div_ceil(4);

        Ok(MetaSkillLoadResult {
            meta_skill_id: meta_skill.id.clone(),
            slices: packed_slices,
            tokens_used,
            skipped,
            packed_content,
            warnings,
        })
    }

    fn resolve_slice_ref(
        &self,
        slice_ref: &MetaSkillSliceRef,
        pin_strategy: &super::types::PinStrategy,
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

        if !parsed_skills_cache.contains_key(&slice_ref.skill_id) {
            let skill_record = match self.lookup_skill(&slice_ref.skill_id) {
                Some(record) => record,
                None => {
                    return SliceResolution::Skipped(SkippedSlice {
                        skill_id: slice_ref.skill_id.clone(),
                        slice_id: None,
                        reason: SkipReason::SkillNotFound,
                    });
                }
            };

            if let Some(actual_ver) = skill_record.version.as_deref() {
                use super::types::PinStrategy;
                let required_ver = match pin_strategy {
                    PinStrategy::ExactVersion(v) => Some(v.as_str()),
                    PinStrategy::PerSkill(map) => map.get(&slice_ref.skill_id).map(String::as_str),
                    PinStrategy::LatestCompatible
                    | PinStrategy::FloatingMajor
                    | PinStrategy::LocalInstalled => None,
                };
                if let Some(req) = required_ver {
                    if !req.is_empty() && !actual_ver.is_empty() && req != actual_ver {
                        return SliceResolution::Skipped(SkippedSlice {
                            skill_id: slice_ref.skill_id.clone(),
                            slice_id: None,
                            reason: SkipReason::ResolutionError(format!(
                                "version mismatch: expected {req}, found {actual_ver}"
                            )),
                        });
                    }
                }
            }

            let repository = DbSkillRepository::with_archive(&self.ctx.db, &self.ctx.git);
            let spec = match repository.get(&skill_record.id) {
                Ok(Some(spec)) => spec,
                Ok(None) => {
                    return SliceResolution::Skipped(SkippedSlice {
                        skill_id: slice_ref.skill_id.clone(),
                        slice_id: None,
                        reason: SkipReason::SkillNotFound,
                    });
                }
                Err(e) => {
                    return SliceResolution::Skipped(SkippedSlice {
                        skill_id: slice_ref.skill_id.clone(),
                        slice_id: None,
                        reason: SkipReason::ResolutionError(e.to_string()),
                    });
                }
            };

            // Kits use the same effective canonical source as an ordinary
            // load, including inherited blocks, includes, and runtime overlays.
            let resolved = match resolve_full(&spec, &repository) {
                Ok(resolved) => resolved,
                Err(e) => {
                    return SliceResolution::Skipped(SkippedSlice {
                        skill_id: slice_ref.skill_id.clone(),
                        slice_id: None,
                        reason: SkipReason::ResolutionError(e.to_string()),
                    });
                }
            };
            warnings.extend(
                resolved
                    .warnings
                    .iter()
                    .map(|warning| format!("{}: {warning:?}", slice_ref.skill_id)),
            );
            let mut spec = resolved.spec;
            let overlay_report = apply_overlays_from_dir_with_warnings(
                &mut spec,
                &self.ctx.ms_root,
                &OverlayContext::from_env(),
            );
            warnings.extend(overlay_report.warnings.iter().map(ToString::to_string));
            if let Err(error) = crate::core::validation::validate_conditional_blocks(&spec) {
                return SliceResolution::Skipped(SkippedSlice {
                    skill_id: slice_ref.skill_id.clone(),
                    slice_id: None,
                    reason: SkipReason::ResolutionError(error.to_string()),
                });
            }
            parsed_skills_cache.insert(slice_ref.skill_id.clone(), spec);
        }

        let spec = &parsed_skills_cache[&slice_ref.skill_id];
        let all_slices = SkillSlicer::slice(spec).slices;
        let active_ids: HashSet<&str> = all_slices
            .iter()
            .filter(|slice| {
                slice
                    .condition
                    .as_ref()
                    .is_none_or(|predicate| predicate.evaluate(condition_ctx.working_dir))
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
            self.select_by_level(&all_slices, slice_ref.level)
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
            .map(|slice| slice.id.clone())
            .collect();

        // Selecting individual rules must not remove the source's safety
        // invariants. Inactive policies still obey their context predicates.
        for policy in all_slices
            .iter()
            .filter(|slice| slice.slice_type == SliceType::Policy)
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
        &self,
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

    fn lookup_skill(&self, skill_id: &str) -> Option<SkillRecord> {
        // Only use exact match for meta-skill resolution to ensure deterministic
        // and safe dependency loading. Fuzzy search (FTS) is appropriate for
        // user queries but not for spec resolution.
        self.ctx.db.get_skill(skill_id).ok().flatten()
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
            let Some(source) = unsafe_source else {
                break;
            };

            // A policy can itself require ordinary guidance. Reciprocal
            // "requires policy" edges would create cycles, so refine hard
            // constraints instead. Each pass protects or removes one source.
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

    fn pack_within_budget(
        meta_skill: &MetaSkill,
        slices: Vec<ResolvedSlice>,
        budget: usize,
        skipped: &mut Vec<SkippedSlice>,
    ) -> Result<(Vec<ResolvedSlice>, usize)> {
        let header_bytes = Self::render_header(meta_skill).len();
        let mut required_bytes = header_bytes;
        let mut required_sources = HashSet::new();
        for slice in slices.iter().filter(|slice| slice.required) {
            if required_sources.insert(slice.skill_id.clone()) {
                required_bytes =
                    required_bytes.saturating_add(Self::source_heading(&slice.skill_id).len());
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
        let mut included_sources = HashSet::new();

        for slice in slices {
            let heading_bytes = if included_sources.contains(&slice.skill_id) {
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
                included_sources.insert(slice.skill_id.clone());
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

    fn render_packed_content(slices: &[ResolvedSlice], meta_skill: &MetaSkill) -> String {
        let mut output = Self::render_header(meta_skill);

        // Group slices by skill for better readability
        let mut by_skill: std::collections::HashMap<&str, Vec<&ResolvedSlice>> =
            std::collections::HashMap::new();
        for slice in slices {
            by_skill.entry(&slice.skill_id).or_default().push(slice);
        }

        // Sort skills by ID for deterministic output
        let mut skill_ids: Vec<&str> = by_skill.keys().copied().collect();
        skill_ids.sort_unstable();

        for skill_id in skill_ids {
            let skill_slices = &by_skill[skill_id];
            output.push_str(&Self::source_heading(skill_id));
            for slice in skill_slices {
                output.push_str(&slice.content);
                output.push_str("\n\n");
            }
        }

        output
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
            },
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
        };
        let debug = format!("{:?}", result);
        assert!(debug.contains("MetaSkillLoadResult"));
        assert!(debug.contains("meta-1"));
    }
}
