//! Constrained token packing for skill slices.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::disclosure::PackMode;
use super::skill::{PackContract, SkillSlice, SliceType};

/// Constraints for token packing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackConstraints {
    /// Maximum tokens allowed for packed slices.
    pub budget: usize,
    /// Max slices per coverage group.
    pub max_per_group: usize,
    /// Required coverage quotas.
    pub required_coverage: Vec<CoverageQuota>,
    /// Coverage groups that should never be included.
    pub excluded_groups: Vec<String>,
    /// Maximum improvement iterations.
    pub max_improvement_passes: usize,
    /// Mandatory slices that must be included.
    pub mandatory_slices: Vec<MandatorySlice>,
    /// Fail if any mandatory slices cannot be included.
    pub fail_on_mandatory_omission: bool,
    /// Recently used slices for novelty penalty.
    pub recent_slice_ids: Vec<String>,
    /// Optional pack contract.
    pub contract: Option<PackContract>,
    /// The per-group cap only orders the first selection: budget left after it
    /// is filled from any group. A contract's own cap stays a hard limit.
    pub fill_past_group_cap: bool,
}

impl PackConstraints {
    #[must_use]
    pub const fn new(budget: usize, max_per_group: usize) -> Self {
        Self {
            budget,
            max_per_group,
            required_coverage: Vec::new(),
            excluded_groups: Vec::new(),
            max_improvement_passes: 2,
            mandatory_slices: Vec::new(),
            fail_on_mandatory_omission: true,
            recent_slice_ids: Vec::new(),
            contract: None,
            fill_past_group_cap: false,
        }
    }
}

/// Required coverage quotas.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoverageQuota {
    pub group: String,
    pub min_count: usize,
}

/// Mandatory slice specification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MandatorySlice {
    ById(String),
    ByPredicate(MandatoryPredicate),
}

/// Predicate-based mandatory selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MandatoryPredicate {
    /// Always include policy slices.
    Always,
    /// Require tag match.
    HasTag(String),
    /// Require slice type.
    OfType(SliceType),
    /// Require coverage group.
    InGroup(String),
    /// Custom match (treated as tag or id match).
    Custom(String),
}

/// Packing result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackResult {
    pub slices: Vec<SkillSlice>,
    pub total_tokens: usize,
    pub coverage_satisfied: bool,
}

/// Packing errors.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
pub enum PackError {
    #[error(
        "mandatory slice '{slice_id}' needs {required_tokens} tokens, but only {available_tokens} are available"
    )]
    MandatorySliceOmitted {
        slice_id: String,
        required_tokens: usize,
        available_tokens: usize,
    },
    #[error("token budget is too small: need {required} tokens, have {available}")]
    InsufficientBudget { required: usize, available: usize },
    #[error("mandatory slice '{slice_id}' is missing or unavailable in this context")]
    MissingMandatorySlice { slice_id: String },
    #[error("slice '{slice_id}' requires missing slice '{dependency_id}'")]
    MissingDependency {
        slice_id: String,
        dependency_id: String,
    },
    #[error("slice dependency cycle includes '{slice_id}'")]
    DependencyCycle { slice_id: String },
    #[error("mandatory slice '{slice_id}' belongs to an excluded group")]
    ExcludedMandatorySlice { slice_id: String },
    #[error("group '{group}' requires {required} slices, exceeding its limit of {maximum}")]
    GroupLimitExceeded {
        group: String,
        required: usize,
        maximum: usize,
    },
    #[error(
        "required coverage group '{group}' needs {required} slices, but only {included} can be included within the packing constraints"
    )]
    UnsatisfiedCoverage {
        group: String,
        required: usize,
        included: usize,
    },
    #[error("could not resolve required coverage after trying {limit} alternative selections")]
    CoverageSearchLimit { limit: usize },
}

/// Constrained packer implementation.
pub struct ConstrainedPacker;

impl ConstrainedPacker {
    pub fn pack(
        &self,
        slices: &[SkillSlice],
        constraints: &PackConstraints,
        mode: PackMode,
    ) -> Result<PackResult, PackError> {
        let excluded_groups = normalize_groups(&constraints.excluded_groups);
        let required_coverage = merge_required_coverage(constraints);
        let max_per_group = contract_max_per_group(constraints);
        let contract = constraints.contract.as_ref();
        let mut selected: Vec<SkillSlice> = Vec::new();
        let mut selected_ids: HashSet<String> = HashSet::new();

        let mandatory = collect_mandatory_slices(slices, constraints)?;
        let mandatory_ids: HashSet<String> =
            mandatory.iter().map(|slice| slice.id.clone()).collect();
        for slice in &mandatory {
            if is_excluded(slice, &excluded_groups) {
                return Err(PackError::ExcludedMandatorySlice {
                    slice_id: slice.id.clone(),
                });
            }
        }
        for (group, count) in count_groups(&mandatory) {
            if count > max_per_group {
                return Err(PackError::GroupLimitExceeded {
                    group,
                    required: count,
                    maximum: max_per_group,
                });
            }
        }
        for quota in &required_coverage {
            if quota.min_count > max_per_group {
                return Err(PackError::GroupLimitExceeded {
                    group: quota.group.clone(),
                    required: quota.min_count,
                    maximum: max_per_group,
                });
            }
        }
        let required_tokens = mandatory
            .iter()
            .map(|slice| slice.token_estimate)
            .sum::<usize>();

        if required_tokens > constraints.budget {
            if constraints.fail_on_mandatory_omission || contract.is_some() {
                return Err(PackError::MandatorySliceOmitted {
                    slice_id: "mandatory".to_string(),
                    required_tokens,
                    available_tokens: constraints.budget,
                });
            }
        }

        let mut remaining = constraints.budget;
        for slice in mandatory {
            if remaining < slice.token_estimate || !deps_satisfied(&slice, &selected_ids) {
                continue;
            }
            remaining -= slice.token_estimate;
            selected_ids.insert(slice.id.clone());
            selected.push(slice);
        }

        let mut group_counts = count_groups(&selected);

        reserve_required_coverage(
            slices,
            constraints,
            mode,
            &required_coverage,
            &excluded_groups,
            max_per_group,
            &mut selected,
            &mut selected_ids,
            &mut group_counts,
            &mut remaining,
        )?;

        if let Some(overview) = slices
            .iter()
            .find(|slice| slice.slice_type == SliceType::Overview)
        {
            if !selected_ids.contains(&overview.id)
                && overview.token_estimate <= remaining
                && can_add_slice(overview, &excluded_groups, &group_counts, max_per_group)
                && deps_satisfied(overview, &selected_ids)
            {
                selected_ids.insert(overview.id.clone());
                selected.push(overview.clone());
                remaining -= overview.token_estimate;
                add_group_count(&mut group_counts, overview);
            }
        }

        let candidates: Vec<&SkillSlice> = slices
            .iter()
            .filter(|slice| !selected_ids.contains(&slice.id))
            .filter(|slice| !is_excluded(slice, &excluded_groups))
            .collect();
        celf_select_from_candidates(
            &candidates,
            &mut selected,
            &mut selected_ids,
            &mut group_counts,
            &mut remaining,
            &constraints.recent_slice_ids,
            mode,
            contract,
            max_per_group,
            &excluded_groups,
        );

        for _ in 0..constraints.max_improvement_passes {
            if !try_improve(
                slices,
                &mut selected,
                &mut selected_ids,
                constraints,
                mode,
                max_per_group,
                &excluded_groups,
                &mandatory_ids,
                &required_coverage,
            ) {
                break;
            }
        }

        // Final greedy fill to utilize any remaining budget
        let fill_cap = if constraints.fill_past_group_cap
            && contract
                .and_then(|contract| contract.max_per_group)
                .is_none()
        {
            usize::MAX
        } else {
            max_per_group
        };
        fill_from_candidates(
            slices,
            &mut selected,
            &mut selected_ids,
            constraints,
            mode,
            fill_cap,
            &excluded_groups,
        );

        for quota in &required_coverage {
            let included = count_groups(&selected)
                .get(&quota.group)
                .copied()
                .unwrap_or(0);
            if included < quota.min_count {
                return Err(PackError::UnsatisfiedCoverage {
                    group: quota.group.clone(),
                    required: quota.min_count,
                    included,
                });
            }
        }
        let total_tokens = selected.iter().map(|s| s.token_estimate).sum();

        Ok(PackResult {
            slices: selected,
            total_tokens,
            coverage_satisfied: true,
        })
    }
}

/// Reserve hard quotas before optional content. Try the cheapest closure first,
/// but retain alternatives: a later group may need a different shared
/// prerequisite or the group slot taken by an earlier choice.
fn reserve_required_coverage(
    slices: &[SkillSlice],
    constraints: &PackConstraints,
    mode: PackMode,
    quotas: &[CoverageQuota],
    excluded: &HashSet<String>,
    max_per_group: usize,
    selected: &mut Vec<SkillSlice>,
    selected_ids: &mut HashSet<String>,
    counts: &mut HashMap<String, usize>,
    remaining: &mut usize,
) -> Result<(), PackError> {
    // Bound alternative exploration on infeasible contracts. A successful
    // greedy path never uses this allowance.
    const MAX_BACKTRACKS: usize = 1024;
    if quotas.is_empty() {
        return Ok(());
    }
    for quota in quotas {
        let available = slices
            .iter()
            .filter(|slice| slice.coverage_group.as_deref() == Some(quota.group.as_str()))
            .filter(|slice| !is_excluded(slice, excluded))
            .take(quota.min_count)
            .count();
        if available < quota.min_count {
            return Err(PackError::UnsatisfiedCoverage {
                group: quota.group.clone(),
                required: quota.min_count,
                included: available,
            });
        }
    }
    let coupled_groups = slices.iter().any(|slice| !slice.requires.is_empty());
    let mut backtracks = 0;
    let mut next_choice = 0;
    // Each checkpoint stores just the selected prefix length and a candidate
    // index. Recompute ranked options only when revisiting that branch.
    let mut alternatives = Vec::new();
    while let Some(quota) = quotas
        .iter()
        .find(|quota| counts.get(&quota.group).copied().unwrap_or(0) < quota.min_count)
    {
        let mut options = coverage_options(
            slices,
            &quota.group,
            selected_ids,
            counts,
            *remaining,
            max_per_group,
            excluded,
            constraints,
            mode,
        );
        if options.is_empty() {
            let Some((checkpoint, choice)) = alternatives.pop() else {
                return Err(PackError::UnsatisfiedCoverage {
                    group: quota.group.clone(),
                    required: quota.min_count,
                    included: counts.get(&quota.group).copied().unwrap_or(0),
                });
            };
            if backtracks == MAX_BACKTRACKS {
                return Err(PackError::CoverageSearchLimit {
                    limit: MAX_BACKTRACKS,
                });
            }
            backtracks += 1;
            for slice in selected.drain(checkpoint..) {
                selected_ids.remove(&slice.id);
                *remaining += slice.token_estimate;
                if let Some(count) = slice
                    .coverage_group
                    .as_ref()
                    .and_then(|group| counts.get_mut(group))
                {
                    *count -= 1;
                }
            }
            next_choice = choice;
            continue;
        }
        // Without prerequisites, coverage groups are disjoint and choosing the
        // cheapest members already minimizes the total cost of every quota.
        if coupled_groups && next_choice + 1 < options.len() {
            alternatives.push((selected.len(), next_choice + 1));
        }
        for slice in options.swap_remove(next_choice) {
            *remaining -= slice.token_estimate;
            selected_ids.insert(slice.id.clone());
            add_group_count(counts, slice);
            selected.push(slice.clone());
        }
        next_choice = 0;
    }
    Ok(())
}

fn coverage_options<'a>(
    slices: &'a [SkillSlice],
    group: &str,
    selected_ids: &HashSet<String>,
    counts: &HashMap<String, usize>,
    remaining: usize,
    max_per_group: usize,
    excluded: &HashSet<String>,
    constraints: &PackConstraints,
    mode: PackMode,
) -> Vec<Vec<&'a SkillSlice>> {
    let candidates: Vec<_> = slices
        .iter()
        .filter(|slice| slice.coverage_group.as_deref() == Some(group))
        .filter(|slice| !selected_ids.contains(&slice.id) && !is_excluded(slice, excluded))
        .collect();
    let ranked = rank_by_density(
        &candidates,
        counts,
        &constraints.recent_slice_ids,
        mode,
        constraints.contract.as_ref(),
    );
    let mut options = Vec::new();
    for slice in ranked {
        let mut closure = Vec::new();
        if add_with_transitive_requires(
            slice,
            slices,
            &mut selected_ids.clone(),
            &mut HashSet::new(),
            &mut closure,
        )
        .is_err()
        {
            continue;
        }
        let mut budget = remaining;
        let mut next_counts = counts.clone();
        if closure.iter().all(|candidate| {
            if candidate.token_estimate > budget
                || !can_add_slice(candidate, excluded, &next_counts, max_per_group)
            {
                return false;
            }
            budget -= candidate.token_estimate;
            add_group_count(&mut next_counts, candidate);
            true
        }) {
            options.push((remaining - budget, closure));
        }
    }
    // Stable sorting preserves density and ID tie-breaks from the greedy path.
    options.sort_by_key(|(tokens, _)| *tokens);
    options.into_iter().map(|(_, closure)| closure).collect()
}

fn contract_max_per_group(constraints: &PackConstraints) -> usize {
    constraints
        .contract
        .as_ref()
        .and_then(|contract| contract.max_per_group)
        .unwrap_or(constraints.max_per_group)
}

fn merge_required_coverage(constraints: &PackConstraints) -> Vec<CoverageQuota> {
    let mut merged: HashMap<String, usize> = HashMap::new();
    for quota in &constraints.required_coverage {
        merged
            .entry(quota.group.clone())
            .and_modify(|count| *count = (*count).max(quota.min_count))
            .or_insert(quota.min_count);
    }
    if let Some(contract) = &constraints.contract {
        for group in &contract.required_groups {
            merged.entry(group.clone()).or_insert(1);
        }
    }
    let mut items: Vec<CoverageQuota> = merged
        .into_iter()
        .map(|(group, min_count)| CoverageQuota { group, min_count })
        .collect();
    items.sort_by(|a, b| a.group.cmp(&b.group));
    items
}

fn add_with_transitive_requires<'a>(
    slice: &'a SkillSlice,
    all_slices: &'a [SkillSlice],
    seen: &mut HashSet<String>,
    visiting: &mut HashSet<String>,
    mandatory: &mut Vec<&'a SkillSlice>,
) -> Result<(), PackError> {
    if seen.contains(&slice.id) {
        return Ok(());
    }
    if !visiting.insert(slice.id.clone()) {
        return Err(PackError::DependencyCycle {
            slice_id: slice.id.clone(),
        });
    }
    for req_id in &slice.requires {
        let req_slice = all_slices.iter().find(|s| &s.id == req_id).ok_or_else(|| {
            PackError::MissingDependency {
                slice_id: slice.id.clone(),
                dependency_id: req_id.clone(),
            }
        })?;
        add_with_transitive_requires(req_slice, all_slices, seen, visiting, mandatory)?;
    }
    visiting.remove(&slice.id);
    if seen.insert(slice.id.clone()) {
        mandatory.push(slice);
    }
    Ok(())
}

fn collect_mandatory_slices(
    slices: &[SkillSlice],
    constraints: &PackConstraints,
) -> Result<Vec<SkillSlice>, PackError> {
    let mut mandatory_specs = constraints.mandatory_slices.clone();
    if let Some(contract) = &constraints.contract {
        for id in &contract.mandatory_slices {
            mandatory_specs.push(MandatorySlice::ById(id.clone()));
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut visiting: HashSet<String> = HashSet::new();
    let mut mandatory = Vec::new();
    for spec in mandatory_specs {
        match spec {
            MandatorySlice::ById(id) => {
                let slice = slices.iter().find(|slice| slice.id == id).ok_or_else(|| {
                    PackError::MissingMandatorySlice {
                        slice_id: id.clone(),
                    }
                })?;
                add_with_transitive_requires(
                    slice,
                    slices,
                    &mut seen,
                    &mut visiting,
                    &mut mandatory,
                )?;
            }
            MandatorySlice::ByPredicate(predicate) => {
                for slice in slices {
                    if matches_predicate(slice, &predicate) {
                        add_with_transitive_requires(
                            slice,
                            slices,
                            &mut seen,
                            &mut visiting,
                            &mut mandatory,
                        )?;
                    }
                }
            }
        }
    }
    Ok(mandatory.into_iter().cloned().collect())
}

fn matches_predicate(slice: &SkillSlice, predicate: &MandatoryPredicate) -> bool {
    match predicate {
        MandatoryPredicate::Always => slice.slice_type == SliceType::Policy,
        MandatoryPredicate::HasTag(tag) => slice.tags.iter().any(|t| t == tag),
        MandatoryPredicate::OfType(slice_type) => slice.slice_type == *slice_type,
        MandatoryPredicate::InGroup(group) => {
            slice.coverage_group.as_deref() == Some(group.as_str())
        }
        MandatoryPredicate::Custom(value) => {
            slice.id == *value || slice.tags.iter().any(|t| t == value)
        }
    }
}

fn normalize_groups(groups: &[String]) -> HashSet<String> {
    groups
        .iter()
        .map(|group| group.to_lowercase())
        .collect::<HashSet<String>>()
}

fn is_excluded(slice: &SkillSlice, excluded: &HashSet<String>) -> bool {
    slice
        .coverage_group
        .as_ref()
        .is_some_and(|group| excluded.contains(&group.to_lowercase()))
}

fn can_add_slice(
    slice: &SkillSlice,
    excluded: &HashSet<String>,
    group_counts: &HashMap<String, usize>,
    max_per_group: usize,
) -> bool {
    if is_excluded(slice, excluded) {
        return false;
    }
    if let Some(group) = &slice.coverage_group {
        let count = group_counts.get(group).copied().unwrap_or(0);
        if count >= max_per_group {
            return false;
        }
    }
    true
}

fn add_group_count(group_counts: &mut HashMap<String, usize>, slice: &SkillSlice) {
    if let Some(group) = &slice.coverage_group {
        *group_counts.entry(group.clone()).or_insert(0) += 1;
    }
}

fn count_groups(slices: &[SkillSlice]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for slice in slices {
        add_group_count(&mut counts, slice);
    }
    counts
}

fn deps_satisfied(slice: &SkillSlice, selected_ids: &HashSet<String>) -> bool {
    slice.requires.iter().all(|req| selected_ids.contains(req))
}

fn marginal_density(
    slice: &SkillSlice,
    group_counts: &HashMap<String, usize>,
    recent: &HashSet<&str>,
    mode: PackMode,
    contract: Option<&PackContract>,
) -> (f32, usize) {
    let base = score_slice_with_contract(slice, mode, contract);
    let density = base / slice.token_estimate.max(1) as f32;
    let group_count = slice
        .coverage_group
        .as_ref()
        .and_then(|group| group_counts.get(group))
        .copied()
        .unwrap_or(0);
    let group_penalty = 0.8_f32.powi(group_count as i32);
    let novelty_penalty = if recent.contains(slice.id.as_str()) {
        0.6
    } else {
        1.0
    };
    (density * group_penalty * novelty_penalty, group_count)
}

#[derive(Clone, Debug)]
struct CelfEntry<'a> {
    density: f32,
    group_count_at_eval: usize,
    slice: &'a SkillSlice,
}

impl PartialEq for CelfEntry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.density.to_bits() == other.density.to_bits() && self.slice.id == other.slice.id
    }
}

impl Eq for CelfEntry<'_> {}

impl PartialOrd for CelfEntry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CelfEntry<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.density
            .partial_cmp(&other.density)
            .unwrap_or(Ordering::Equal)
            .then_with(|| other.slice.id.cmp(&self.slice.id))
    }
}

/// CELF (Cost-Effective Lazy Forward) submodular greedy selection.
///
/// Exploits diminishing marginal returns (`0.8^group_count`) by lazily re-evaluating
/// the top priority-queue candidate only when its coverage group's count has increased
/// since the entry's upper-bound density was computed. Also re-queues slices whose
/// `requires` dependencies become satisfied as earlier slices are selected.
fn celf_select_from_candidates(
    candidates: &[&SkillSlice],
    selected: &mut Vec<SkillSlice>,
    selected_ids: &mut HashSet<String>,
    group_counts: &mut HashMap<String, usize>,
    remaining: &mut usize,
    recent_slice_ids: &[String],
    mode: PackMode,
    contract: Option<&PackContract>,
    max_per_group: usize,
    excluded: &HashSet<String>,
) {
    let recent: HashSet<&str> = recent_slice_ids
        .iter()
        .map(std::string::String::as_str)
        .collect();
    let mut heap = std::collections::BinaryHeap::with_capacity(candidates.len());
    for &slice in candidates {
        let (density, group_count_at_eval) =
            marginal_density(slice, group_counts, &recent, mode, contract);
        heap.push(CelfEntry {
            density,
            group_count_at_eval,
            slice,
        });
    }

    let mut deferred_for_deps: Vec<&SkillSlice> = Vec::new();

    while let Some(entry) = heap.pop() {
        let slice = entry.slice;
        if selected_ids.contains(&slice.id) {
            continue;
        }
        if slice.token_estimate > *remaining {
            continue;
        }
        if !can_add_slice(slice, excluded, group_counts, max_per_group) {
            continue;
        }
        if !deps_satisfied(slice, selected_ids) {
            deferred_for_deps.push(slice);
            continue;
        }

        let current_group_count = slice
            .coverage_group
            .as_ref()
            .and_then(|group| group_counts.get(group))
            .copied()
            .unwrap_or(0);

        if entry.group_count_at_eval != current_group_count {
            let (new_density, new_count) =
                marginal_density(slice, group_counts, &recent, mode, contract);
            heap.push(CelfEntry {
                density: new_density,
                group_count_at_eval: new_count,
                slice,
            });
            continue;
        }

        selected_ids.insert(slice.id.clone());
        selected.push(slice.clone());
        *remaining -= slice.token_estimate;
        add_group_count(group_counts, slice);

        if !deferred_for_deps.is_empty() {
            let mut still_deferred = Vec::new();
            for def_slice in std::mem::take(&mut deferred_for_deps) {
                if deps_satisfied(def_slice, selected_ids) {
                    let (density, group_count_at_eval) =
                        marginal_density(def_slice, group_counts, &recent, mode, contract);
                    heap.push(CelfEntry {
                        density,
                        group_count_at_eval,
                        slice: def_slice,
                    });
                } else {
                    still_deferred.push(def_slice);
                }
            }
            deferred_for_deps = still_deferred;
        }
    }
}

fn rank_by_density<'a>(
    slices: &[&'a SkillSlice],
    group_counts: &HashMap<String, usize>,
    recent_slice_ids: &[String],
    mode: PackMode,
    contract: Option<&PackContract>,
) -> Vec<&'a SkillSlice> {
    let recent: HashSet<&str> = recent_slice_ids
        .iter()
        .map(std::string::String::as_str)
        .collect();
    let mut scored: Vec<(f32, &'a SkillSlice)> = slices
        .iter()
        .map(|slice| {
            let (score, _) = marginal_density(slice, group_counts, &recent, mode, contract);
            (score, *slice)
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    scored.into_iter().map(|(_, slice)| slice).collect()
}

pub(crate) fn score_slice(slice: &SkillSlice, mode: PackMode) -> f32 {
    match mode {
        // Balanced: uniform small boosts to encourage even type distribution
        PackMode::Balanced => match slice.slice_type {
            SliceType::Rule => slice.utility_score + 0.08,
            SliceType::Command => slice.utility_score + 0.08,
            SliceType::Example => slice.utility_score + 0.08,
            SliceType::Pitfall => slice.utility_score + 0.08,
            SliceType::Overview => slice.utility_score + 0.05,
            _ => slice.utility_score,
        },
        // UtilityFirst: pure utility score, no type bonuses
        PackMode::UtilityFirst => slice.utility_score,
        PackMode::CoverageFirst => match slice.slice_type {
            SliceType::Rule => slice.utility_score + 0.2,
            SliceType::Command => slice.utility_score + 0.15,
            SliceType::Example => slice.utility_score + 0.1,
            _ => slice.utility_score,
        },
        PackMode::PitfallSafe => match slice.slice_type {
            SliceType::Pitfall => slice.utility_score + 0.25,
            SliceType::Rule => slice.utility_score + 0.1,
            _ => slice.utility_score,
        },
    }
}

fn score_slice_with_contract(
    slice: &SkillSlice,
    mode: PackMode,
    contract: Option<&PackContract>,
) -> f32 {
    let base = score_slice(slice, mode);
    base * contract_weight(slice, contract)
}

fn contract_weight(slice: &SkillSlice, contract: Option<&PackContract>) -> f32 {
    let Some(contract) = contract else {
        return 1.0;
    };
    let mut weight = 1.0;

    if let Some(group_weights) = &contract.group_weights {
        if let Some(group) = &slice.coverage_group {
            let key = group.to_lowercase();
            if let Some(value) = group_weights.get(&key) {
                weight *= *value;
            }
        }
    }

    if let Some(tag_weights) = &contract.tag_weights {
        let mut best = 1.0;
        for tag in &slice.tags {
            if let Some(value) = tag_weights.get(&tag.to_lowercase()) {
                if *value > best {
                    best = *value;
                }
            }
        }
        weight *= best;
    }

    weight.max(0.0)
}

fn try_improve(
    slices: &[SkillSlice],
    selected: &mut Vec<SkillSlice>,
    selected_ids: &mut HashSet<String>,
    constraints: &PackConstraints,
    mode: PackMode,
    max_per_group: usize,
    excluded: &HashSet<String>,
    mandatory_ids: &HashSet<String>,
    required_coverage: &[CoverageQuota],
) -> bool {
    if selected.is_empty() {
        return false;
    }

    let mut group_counts = count_groups(selected);
    let remaining_budget = constraints
        .budget
        .saturating_sub(selected.iter().map(|s| s.token_estimate).sum::<usize>());

    let candidates: Vec<&SkillSlice> = slices
        .iter()
        .filter(|slice| !selected_ids.contains(&slice.id))
        .filter(|slice| !is_excluded(slice, excluded))
        .filter(|slice| deps_satisfied(slice, selected_ids))
        .collect();
    if candidates.is_empty() {
        return false;
    }

    let ranked = rank_by_density(
        &candidates,
        &group_counts,
        &constraints.recent_slice_ids,
        mode,
        constraints.contract.as_ref(),
    );

    // Optimization: Compute removable scores once since they don't change relative to candidates.
    // We only swap once and return, so selected doesn't change during iteration.
    let mut removable: Vec<(f32, usize)> = selected
        .iter()
        .enumerate()
        .filter(|(_, slice)| !mandatory_ids.contains(&slice.id))
        .map(|(idx, slice)| {
            (
                score_slice_with_contract(slice, mode, constraints.contract.as_ref()),
                idx,
            )
        })
        .collect();

    if removable.is_empty() {
        return false;
    }
    removable.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));

    for candidate in ranked {
        let candidate_score =
            score_slice_with_contract(candidate, mode, constraints.contract.as_ref());

        for (score, remove_idx) in &removable {
            // Optimization: removable is sorted by score (ascending).
            // If candidate_score <= *score, we don't gain utility.
            // And for all subsequent items, score will be even higher, so we can stop checking.
            if candidate_score <= *score {
                break;
            }

            let remove_idx = *remove_idx;
            // Extract fields before removal to satisfy borrow checker
            let removed_id = selected[remove_idx].id.clone();
            let removed_tokens = selected[remove_idx].token_estimate;
            let removed_group = selected[remove_idx].coverage_group.clone();

            if selected
                .iter()
                .any(|slice| slice.requires.contains(&removed_id))
            {
                continue;
            }
            if candidate.requires.contains(&removed_id) {
                continue;
            }

            let tokens_after = remaining_budget + removed_tokens;
            if candidate.token_estimate > tokens_after {
                continue;
            }

            // Update group counts BEFORE can_add_slice check to account for the removal.
            // This allows same-group swaps where the candidate replaces the removed slice.
            let mut temp_group_counts = group_counts.clone();
            if let Some(group) = &removed_group {
                if let Some(count) = temp_group_counts.get_mut(group) {
                    *count = count.saturating_sub(1);
                }
            }

            if !can_add_slice(candidate, excluded, &temp_group_counts, max_per_group) {
                continue;
            }
            // A utility improvement must preserve every hard coverage quota.
            let mut replacement_counts = temp_group_counts.clone();
            add_group_count(&mut replacement_counts, candidate);
            if required_coverage.iter().any(|quota| {
                replacement_counts.get(&quota.group).copied().unwrap_or(0) < quota.min_count
            }) {
                continue;
            }

            selected_ids.remove(&removed_id);
            selected.remove(remove_idx);

            group_counts = temp_group_counts;
            selected.push(candidate.clone());
            selected_ids.insert(candidate.id.clone());
            add_group_count(&mut group_counts, candidate);

            return true;
        }
    }

    false
}

fn fill_from_candidates(
    slices: &[SkillSlice],
    selected: &mut Vec<SkillSlice>,
    selected_ids: &mut HashSet<String>,
    constraints: &PackConstraints,
    mode: PackMode,
    max_per_group: usize,
    excluded: &HashSet<String>,
) {
    let mut group_counts = count_groups(selected);
    let used_tokens: usize = selected.iter().map(|s| s.token_estimate).sum();
    let mut remaining = constraints.budget.saturating_sub(used_tokens);

    // Candidates are anything not yet selected and not excluded
    let candidates: Vec<&SkillSlice> = slices
        .iter()
        .filter(|slice| !selected_ids.contains(&slice.id))
        .filter(|slice| !is_excluded(slice, excluded))
        .collect();

    if candidates.is_empty() {
        return;
    }

    celf_select_from_candidates(
        &candidates,
        selected,
        selected_ids,
        &mut group_counts,
        &mut remaining,
        &constraints.recent_slice_ids,
        mode,
        constraints.contract.as_ref(),
        max_per_group,
        excluded,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_slice(
        id: &str,
        slice_type: SliceType,
        tokens: usize,
        utility: f32,
        group: &str,
    ) -> SkillSlice {
        SkillSlice {
            id: id.to_string(),
            slice_type,
            token_estimate: tokens,
            utility_score: utility,
            coverage_group: Some(group.to_string()),
            tags: vec![],
            requires: vec![],
            condition: None,
            section_title: None,
            content: format!("slice {id}"),
        }
    }

    #[test]
    fn test_mandatory_policy_included() {
        let slices = vec![
            make_slice("policy-1", SliceType::Policy, 20, 0.2, "policy"),
            make_slice("rule-1", SliceType::Rule, 20, 0.9, "rules"),
        ];
        let mut constraints = PackConstraints::new(50, 2);
        constraints
            .mandatory_slices
            .push(MandatorySlice::ByPredicate(MandatoryPredicate::Always));
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();
        let ids: HashSet<String> = result.slices.into_iter().map(|s| s.id).collect();
        assert!(ids.contains("policy-1"));
    }

    #[test]
    fn test_required_coverage_respected() {
        let slices = vec![
            make_slice("rule-1", SliceType::Rule, 20, 0.8, "rules"),
            make_slice("command-1", SliceType::Command, 20, 0.6, "commands"),
        ];
        let mut constraints = PackConstraints::new(40, 2);
        constraints.required_coverage.push(CoverageQuota {
            group: "commands".to_string(),
            min_count: 1,
        });
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();
        assert!(result.slices.iter().any(|s| s.id == "command-1"));
    }

    #[test]
    fn test_contract_required_groups_enforced() {
        let slices = vec![
            make_slice("rule-1", SliceType::Rule, 20, 0.8, "rules"),
            make_slice("command-1", SliceType::Command, 20, 0.6, "commands"),
        ];
        let mut constraints = PackConstraints::new(40, 2);
        constraints.contract = Some(PackContract {
            id: "debug".to_string(),
            description: "debug".to_string(),
            required_groups: vec!["commands".to_string()],
            mandatory_slices: Vec::new(),
            max_per_group: None,
            group_weights: None,
            tag_weights: None,
        });
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();
        assert!(result.slices.iter().any(|s| s.id == "command-1"));
    }

    #[test]
    fn test_contract_weights_influence_selection() {
        let slices = vec![
            make_slice("rule-1", SliceType::Rule, 10, 0.5, "rules"),
            make_slice("pitfall-1", SliceType::Pitfall, 10, 0.5, "pitfalls"),
        ];
        let mut weights = std::collections::HashMap::new();
        weights.insert("pitfalls".to_string(), 2.0);
        let mut constraints = PackConstraints::new(10, 2);
        constraints.contract = Some(PackContract {
            id: "debug".to_string(),
            description: "debug".to_string(),
            required_groups: Vec::new(),
            mandatory_slices: Vec::new(),
            max_per_group: None,
            group_weights: Some(weights),
            tag_weights: None,
        });
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();
        assert!(result.slices.iter().any(|s| s.id == "pitfall-1"));
        assert!(!result.slices.iter().any(|s| s.id == "rule-1"));
    }

    #[test]
    fn test_contract_tag_weights_influence_selection() {
        let mut favored = make_slice("rule-1", SliceType::Rule, 10, 0.5, "rules");
        favored.tags.push("preferred".to_string());
        let other = make_slice("rule-2", SliceType::Rule, 10, 0.5, "rules");
        let slices = vec![favored, other];

        let mut tag_weights = std::collections::HashMap::new();
        tag_weights.insert("preferred".to_string(), 2.0);
        let mut constraints = PackConstraints::new(10, 2);
        constraints.contract = Some(PackContract {
            id: "tag".to_string(),
            description: "tag".to_string(),
            required_groups: Vec::new(),
            mandatory_slices: Vec::new(),
            max_per_group: None,
            group_weights: None,
            tag_weights: Some(tag_weights),
        });
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();
        assert_eq!(result.slices.len(), 1);
        assert_eq!(result.slices[0].id, "rule-1");
    }

    #[test]
    fn test_max_per_group_enforced() {
        let slices = vec![
            make_slice("rule-1", SliceType::Rule, 10, 0.9, "rules"),
            make_slice("rule-2", SliceType::Rule, 10, 0.8, "rules"),
            make_slice("rule-3", SliceType::Rule, 10, 0.7, "rules"),
        ];
        let constraints = PackConstraints::new(50, 1);
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::UtilityFirst)
            .unwrap();
        let count = result
            .slices
            .iter()
            .filter(|slice| slice.coverage_group.as_deref() == Some("rules"))
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_mandatory_budget_failure() -> Result<(), PackError> {
        let slices = vec![
            make_slice("policy-1", SliceType::Policy, 40, 0.2, "policy"),
            make_slice("policy-2", SliceType::Policy, 40, 0.2, "policy"),
        ];
        let mut constraints = PackConstraints::new(50, 2);
        constraints
            .mandatory_slices
            .push(MandatorySlice::ByPredicate(MandatoryPredicate::Always));
        let packer = ConstrainedPacker;
        let err = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap_err();
        if matches!(err, PackError::MandatorySliceOmitted { .. }) {
            Ok(())
        } else {
            Err(err)
        }
    }

    #[test]
    fn test_zero_budget_still_enforces_mandatory_content() {
        let slices = vec![make_slice("policy-1", SliceType::Policy, 1, 1.0, "policy")];
        let mut constraints = PackConstraints::new(0, 2);
        let empty = ConstrainedPacker
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();
        assert!(empty.slices.is_empty());
        constraints
            .mandatory_slices
            .push(MandatorySlice::ByPredicate(MandatoryPredicate::Always));
        assert!(matches!(
            ConstrainedPacker.pack(&slices, &constraints, PackMode::Balanced),
            Err(PackError::MandatorySliceOmitted {
                available_tokens: 0,
                ..
            })
        ));
    }

    #[test]
    fn test_required_coverage_fails_when_missing_excluded_or_over_budget() {
        let command = make_slice("cmd", SliceType::Command, 20, 0.5, "commands");
        for (slices, budget, excluded) in [
            (vec![], 100, vec![]),
            (vec![command.clone()], 0, vec![]),
            (vec![command.clone()], 19, vec![]),
            (vec![command], 100, vec!["commands".to_string()]),
        ] {
            let mut constraints = PackConstraints::new(budget, 2);
            constraints.required_coverage.push(CoverageQuota {
                group: "commands".into(),
                min_count: 1,
            });
            constraints.excluded_groups = excluded;
            assert!(matches!(
                ConstrainedPacker.pack(&slices, &constraints, PackMode::Balanced),
                Err(PackError::UnsatisfiedCoverage { group, .. }) if group == "commands"
            ));
        }
    }

    #[test]
    fn coverage_can_reuse_a_shared_prerequisite_to_fit_the_contract() {
        let policy = make_slice("policy", SliceType::Policy, 2, 1.0, "policy");
        let cheap = make_slice("cheap", SliceType::Command, 3, 1.0, "commands");
        let shared = make_slice("setup", SliceType::Rule, 4, 0.2, "rules");
        let mut command = make_slice("command", SliceType::Command, 1, 0.2, "commands");
        command.requires.push("setup".into());
        let mut pitfall = make_slice("pitfall", SliceType::Pitfall, 2, 0.2, "pitfalls");
        pitfall.requires.push("setup".into());
        let mut slices = vec![cheap, shared, command, pitfall, policy];

        let mut constraints = PackConstraints::new(9, 1);
        constraints.contract = Some(PackContract {
            id: "investigate".into(),
            description: String::new(),
            required_groups: vec!["commands".into(), "pitfalls".into()],
            mandatory_slices: vec!["policy".into()],
            max_per_group: None,
            group_weights: None,
            tag_weights: None,
        });
        for _ in 0..2 {
            let result = ConstrainedPacker
                .pack(&slices, &constraints, PackMode::Balanced)
                .unwrap();
            let ids: Vec<_> = result
                .slices
                .iter()
                .map(|slice| slice.id.as_str())
                .collect();
            assert_eq!(ids, ["policy", "setup", "command", "pitfall"]);
            assert_eq!(result.total_tokens, 9);
            slices.reverse();
        }
        constraints.budget = 8;
        assert!(matches!(
            ConstrainedPacker.pack(&slices, &constraints, PackMode::Balanced),
            Err(PackError::UnsatisfiedCoverage { .. })
        ));
    }

    #[test]
    fn coverage_releases_group_slots_when_retrying_an_earlier_choice() {
        let left = make_slice("left", SliceType::Rule, 1, 1.0, "setup");
        let right = make_slice("right", SliceType::Rule, 1, 1.0, "setup");
        let mut fast = make_slice("fast", SliceType::Command, 1, 0.8, "commands");
        fast.requires.push("left".into());
        let standalone = make_slice("standalone", SliceType::Command, 5, 0.2, "commands");
        let mut pitfall = make_slice("pitfall", SliceType::Pitfall, 1, 1.0, "pitfalls");
        pitfall.requires.push("right".into());
        let slices = [left, right, fast, standalone, pitfall];
        let mut constraints = PackConstraints::new(100, 1);
        constraints.required_coverage = ["commands", "pitfalls"]
            .into_iter()
            .map(|group| CoverageQuota {
                group: group.into(),
                min_count: 1,
            })
            .collect();
        let result = ConstrainedPacker
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();
        let ids: Vec<_> = result
            .slices
            .iter()
            .map(|slice| slice.id.as_str())
            .collect();
        assert_eq!(ids, ["standalone", "right", "pitfall"]);
        assert_eq!(result.total_tokens, 7);
    }

    #[test]
    fn test_coverage_reserves_prerequisites_before_optional_overview() {
        let overview = make_slice("overview", SliceType::Overview, 20, 1.0, "overview");
        let base = make_slice("base", SliceType::Rule, 10, 0.1, "rules");
        let mut command = make_slice("cmd", SliceType::Command, 10, 0.1, "commands");
        command.requires.push("base".into());
        let mut constraints = PackConstraints::new(20, 2);
        constraints.required_coverage.push(CoverageQuota {
            group: "commands".into(),
            min_count: 1,
        });
        let packed = ConstrainedPacker
            .pack(
                &[overview, command, base],
                &constraints,
                PackMode::UtilityFirst,
            )
            .unwrap();
        let ids: Vec<_> = packed
            .slices
            .iter()
            .map(|slice| slice.id.as_str())
            .collect();
        assert_eq!(ids, ["base", "cmd"]);
        assert_eq!(packed.total_tokens, 20);
        assert!(packed.coverage_satisfied);
    }

    #[test]
    fn test_utility_improvement_preserves_required_coverage() {
        let required = make_slice("required", SliceType::Command, 20, 0.1, "commands");
        let attractive = make_slice("attractive", SliceType::Rule, 20, 100.0, "rules");
        let mut constraints = PackConstraints::new(20, 2);
        constraints.required_coverage.push(CoverageQuota {
            group: "commands".into(),
            min_count: 1,
        });
        let packed = ConstrainedPacker
            .pack(
                &[required, attractive],
                &constraints,
                PackMode::UtilityFirst,
            )
            .unwrap();
        assert_eq!(packed.slices.len(), 1);
        assert_eq!(packed.slices[0].id, "required");
        assert!(packed.coverage_satisfied);
    }

    #[test]
    fn test_contract_mandatory_ids_cannot_be_silently_omitted() {
        let mut constraints = PackConstraints::new(10, 2);
        constraints.fail_on_mandatory_omission = false;
        constraints.contract = Some(PackContract {
            id: "safety".into(),
            description: "Require a specific safety policy".into(),
            required_groups: vec![],
            mandatory_slices: vec!["policy-1".into()],
            max_per_group: None,
            group_weights: None,
            tag_weights: None,
        });
        assert!(matches!(
            ConstrainedPacker.pack(&[], &constraints, PackMode::Balanced),
            Err(PackError::MissingMandatorySlice { .. })
        ));
        let slices = [make_slice("policy-1", SliceType::Policy, 20, 1.0, "policy")];
        assert!(matches!(
            ConstrainedPacker.pack(&slices, &constraints, PackMode::Balanced),
            Err(PackError::MandatorySliceOmitted { .. })
        ));
    }

    #[test]
    fn test_mandatory_dependencies_reject_missing_cycles_and_exclusions() {
        let mut policy = make_slice("policy", SliceType::Policy, 10, 0.9, "policy");
        policy.requires.push("base".into());
        let mut constraints = PackConstraints::new(100, 2);
        constraints
            .mandatory_slices
            .push(MandatorySlice::ById("policy".into()));
        assert!(matches!(
            ConstrainedPacker.pack(&[policy.clone()], &constraints, PackMode::Balanced),
            Err(PackError::MissingDependency { dependency_id, .. }) if dependency_id == "base"
        ));
        let mut base = make_slice("base", SliceType::Rule, 10, 0.1, "rules");
        base.requires.push("policy".into());
        assert!(matches!(
            ConstrainedPacker.pack(
                &[policy.clone(), base.clone()],
                &constraints,
                PackMode::Balanced
            ),
            Err(PackError::DependencyCycle { .. })
        ));
        base.requires.clear();
        constraints.excluded_groups.push("rules".into());
        assert!(matches!(
            ConstrainedPacker.pack(&[policy, base], &constraints, PackMode::Balanced),
            Err(PackError::ExcludedMandatorySlice { slice_id }) if slice_id == "base"
        ));
    }

    #[test]
    fn test_required_group_limit_conflicts_are_explicit() {
        let slices = [make_slice("rule", SliceType::Rule, 10, 0.5, "rules")];
        let mut constraints = PackConstraints::new(100, 0);
        constraints.required_coverage.push(CoverageQuota {
            group: "rules".into(),
            min_count: 1,
        });
        assert!(matches!(
            ConstrainedPacker.pack(&slices, &constraints, PackMode::Balanced),
            Err(PackError::GroupLimitExceeded { maximum: 0, .. })
        ));
    }

    #[test]
    fn test_optimization_local_minimum_trap() {
        // Budget 100
        // Slices:
        // A (Worst): Score 0.1, Tokens 1 -> Fits
        // B (Victim): Score 20.0, Tokens 10 -> Fits
        // C (Candidate): Score 105.0, Tokens 99 -> Does not fit initially

        // Greedy steps:
        // 1. Pick B (Highest density 2.0). Rem 90.
        // 2. C needs 99. Skip.
        // 3. Pick A (Density 0.1). Rem 89.
        // Selected: [B, A].

        // Improve:
        // Candidate C (105u).
        // Removable: A (0.1), B (20.0).
        // Try remove A (1t). Freed 1 + Slack 89 = 90. C needs 99. Fail.
        // Try remove B (10t). Freed 10 + Slack 89 = 99. C needs 99. Success!
        // Swap B for C.
        // Result: A, C.

        let slices = vec![
            make_slice("A", SliceType::Example, 1, 0.1, "g1"),
            make_slice("B", SliceType::Rule, 10, 20.0, "g2"),
            make_slice("C", SliceType::Rule, 99, 105.0, "g3"),
        ];

        let constraints = PackConstraints::new(100, 1);
        let packer = ConstrainedPacker;

        let result = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();

        assert!(
            result.slices.iter().any(|s| s.id == "C"),
            "Optimization failed to swap B for C"
        );
        assert!(
            !result.slices.iter().any(|s| s.id == "B"),
            "B should have been removed"
        );
        assert!(result.slices.iter().any(|s| s.id == "A"), "A should remain");
    }

    #[test]
    fn test_improvement_iterates_candidates() {
        // Budget 12.
        // A (2t, 6s). D=3.
        // B (13t, 100s). D=7.6.
        // C (12t, 30s). D=2.5.

        // Greedy:
        // Ranked: B, A, C.
        // 1. B (13t). > 12. Skip.
        // 2. A (2t). <= 12. Sel [A]. Rem 10.
        // 3. C (12t). > 10. Skip.
        // Result [A]. Score 6.

        // Improvement:
        // Candidates: [B, C].
        // Top: B.
        // Removable: A (2t).
        // Avail: 10 + 2 = 12.
        // B needs 13. Fail.
        // BUG: Stops here.

        // Expected: Check C.
        // Swap A (2t) for C (12t)?
        // Avail: 12.
        // C needs 12. Fits.
        // C score 30 > A score 6. Swap!

        let slices = vec![
            make_slice("A", SliceType::Rule, 2, 6.0, "g1"),
            make_slice("B", SliceType::Rule, 13, 100.0, "g2"),
            make_slice("C", SliceType::Rule, 12, 30.0, "g3"),
        ];

        let constraints = PackConstraints::new(12, 1);
        let packer = ConstrainedPacker;

        let result = packer
            .pack(&slices, &constraints, PackMode::Balanced)
            .unwrap();

        assert!(
            result.slices.iter().any(|s| s.id == "C"),
            "Should have swapped A for C"
        );
        assert!(
            !result.slices.iter().any(|s| s.id == "A"),
            "A should be removed"
        );
    }

    #[test]
    fn test_celf_submodular_group_diminishing_returns() {
        // Without CELF lazy re-evaluation:
        // rule-1 (0.9) and rule-2 (0.85) in group "rules" would both be ranked ahead of cmd-1 (0.75)
        // in group "commands" because group_counts["rules"] == 0 at initial ranking time.
        // With CELF: after rule-1 is selected, rule-2's marginal density becomes 0.85 * 0.8 / 10 = 0.068,
        // which is lower than cmd-1's 0.75 / 10 = 0.075.
        let mut constraints = PackConstraints::new(20, 3);
        constraints.max_improvement_passes = 0;
        let slices = vec![
            make_slice("rule-1", SliceType::Rule, 10, 0.9, "rules"),
            make_slice("rule-2", SliceType::Rule, 10, 0.85, "rules"),
            make_slice("cmd-1", SliceType::Command, 10, 0.75, "commands"),
        ];
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::UtilityFirst)
            .unwrap();
        let ids: Vec<String> = result.slices.into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["rule-1".to_string(), "cmd-1".to_string()]);
    }

    #[test]
    fn test_transitive_mandatory_requires_closure() {
        let base = make_slice("base-rule", SliceType::Rule, 10, 0.5, "rules");
        let mut policy = make_slice("policy-1", SliceType::Policy, 10, 0.2, "policy");
        policy.requires = vec!["base-rule".to_string()];
        let slices = vec![policy, base];

        let mut constraints = PackConstraints::new(25, 2);
        constraints
            .mandatory_slices
            .push(MandatorySlice::ByPredicate(MandatoryPredicate::Always));
        let packer = ConstrainedPacker;
        let result = packer
            .pack(&slices, &constraints, PackMode::UtilityFirst)
            .unwrap();
        let ids: Vec<String> = result.slices.into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["base-rule".to_string(), "policy-1".to_string()]);
    }
}
