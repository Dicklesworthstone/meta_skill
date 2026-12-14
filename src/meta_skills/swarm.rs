//! Complementary, prerequisite-closed content packs for an agent team.
//!
//! Source resolution and final disclosure belong to `MetaSkillManager`. The
//! planner only allocates its resolved closures; another agent's context never
//! satisfies a prerequisite. Planning does not record loads or recommendations.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::app::AppContext;
use crate::core::disclosure::{PackMode, TokenBudget};
use crate::core::resolution::resolve_skill_reference;
use crate::core::skill::SliceType;
use crate::error::{MsError, Result};

use super::{
    ConditionContext, MetaDisclosureLevel, MetaSkill, MetaSkillManager, MetaSkillSliceRef,
    PinStrategy, ResolvedSlice,
};

const MAX_AGENTS: usize = 32;
const MAX_SOURCES: usize = 64;
const MAX_ROOT_SLICES: usize = 256;
type SliceKey = (String, String);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum PackObjective {
    #[default]
    #[value(alias = "coverage_first")]
    #[serde(alias = "coverage-first")]
    CoverageFirst,
    #[value(alias = "redundancy_min")]
    #[serde(alias = "redundancy-min")]
    RedundancyMin,
    #[value(alias = "safety_first")]
    #[serde(alias = "safety-first")]
    SafetyFirst,
}

impl PackObjective {
    pub const fn name(self) -> &'static str {
        match self {
            Self::CoverageFirst => "coverage_first",
            Self::RedundancyMin => "redundancy_min",
            Self::SafetyFirst => "safety_first",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmRole {
    Leader,
    Worker,
    Reviewer,
}

impl SwarmRole {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Worker => "worker",
            Self::Reviewer => "reviewer",
        }
    }

    fn affinity(self, kind: SliceType) -> f64 {
        if matches!(
            (self, kind),
            (Self::Leader, SliceType::Overview | SliceType::Checklist)
                | (Self::Worker, SliceType::Command | SliceType::Example)
                | (
                    Self::Reviewer,
                    SliceType::Rule | SliceType::Policy | SliceType::Pitfall
                )
        ) {
            1.75
        } else {
            1.0
        }
    }
}

#[derive(Debug, Clone)]
pub struct SwarmContext {
    pub agent_count: usize,
    pub budget_per_agent: usize,
    pub objective: PackObjective,
    pub replicate_pitfalls: bool,
    pub mode: PackMode,
    pub max_per_group: usize,
}

impl SwarmContext {
    pub fn validate(&self) -> Result<()> {
        if !(1..=MAX_AGENTS).contains(&self.agent_count) {
            return Err(MsError::ValidationFailed(format!(
                "swarm planning requires between 1 and {MAX_AGENTS} agents"
            )));
        }
        if self.budget_per_agent == 0 || self.max_per_group == 0 {
            return Err(MsError::ValidationFailed(
                "swarm budget per agent and max_per_group must both be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmSliceId {
    pub skill_id: String,
    pub slice_id: String,
}

impl From<&SliceKey> for SwarmSliceId {
    fn from(key: &SliceKey) -> Self {
        Self {
            skill_id: key.0.clone(),
            slice_id: key.1.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmSlice {
    #[serde(flatten)]
    pub id: SwarmSliceId,
    pub slice_type: SliceType,
    /// Content-only estimate. The enclosing pack also counts all headings.
    pub token_estimate: usize,
    pub assignment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentPack {
    /// One-based, stable within this plan.
    pub agent_id: usize,
    pub role: SwarmRole,
    pub skill_ids: Vec<String>,
    /// Collision-free `slice:<source byte length>:<source>:<slice>` identities.
    pub slice_ids: Vec<String>,
    pub assignments: Vec<SwarmSliceId>,
    pub slices: Vec<SwarmSlice>,
    pub token_estimate: usize,
    pub content: String,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmOmission {
    pub skill_id: String,
    pub slice_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmPlan {
    pub objective: PackObjective,
    pub agent_count: usize,
    pub budget_per_agent: usize,
    pub replicate_pitfalls: bool,
    pub agents: Vec<AgentPack>,
    pub total_tokens: usize,
    pub candidate_slice_count: usize,
    pub unique_slice_count: usize,
    pub duplicated_slice_count: usize,
    pub uncovered: Vec<SwarmOmission>,
    pub warnings: Vec<String>,
}

struct Candidate {
    key: SliceKey,
    closure: Vec<SliceKey>,
    relevance: f32,
    critical: bool,
    replicate: bool,
}

#[derive(Default)]
struct Catalog {
    slices: BTreeMap<SliceKey, ResolvedSlice>,
    scores: BTreeMap<SliceKey, f64>,
    candidates: Vec<Candidate>,
    warnings: BTreeSet<String>,
    omissions: Vec<SwarmOmission>,
}

struct Allocation {
    role: SwarmRole,
    roots: Vec<usize>,
    slices: Vec<SliceKey>,
    tokens: usize,
}

struct Trial {
    agent: usize,
    candidate: usize,
    slices: Vec<SliceKey>,
    tokens: usize,
    score: f64,
}

/// Rank sources with the ordinary suggester first, then allocate their real
/// slices. At most one resolution per candidate is needed during search;
/// greedy trials use cached closures and the task-kit renderer's accounting.
pub fn plan_swarm_packs(
    ctx: &AppContext,
    sources: &[(String, f32)],
    context: &SwarmContext,
    working_dir: &Path,
    tech_stacks: &[String],
) -> Result<SwarmPlan> {
    plan_swarm_packs_with_eligibility(ctx, sources, context, working_dir, tech_stacks, None)
}

/// Automatic suggestions constrain both assigned roots and every prerequisite.
/// Explicit callers retain the unrestricted public planning entry point.
pub(crate) fn plan_swarm_packs_with_eligibility(
    ctx: &AppContext,
    sources: &[(String, f32)],
    context: &SwarmContext,
    working_dir: &Path,
    tech_stacks: &[String],
    allowed_sources: Option<&HashSet<String>>,
) -> Result<SwarmPlan> {
    context.validate()?;
    let loaded_slices = HashSet::new();
    let conditions = ConditionContext {
        working_dir,
        tech_stacks,
        loaded_slices: &loaded_slices,
    };
    let mut manager = MetaSkillManager::new(ctx);
    if let Some(sources) = allowed_sources {
        manager = manager.with_allowed_sources(sources);
    }
    let mut catalog = resolve_catalog(ctx, &manager, sources, context, &conditions)?;
    let mut agents: Vec<_> = (0..context.agent_count)
        .map(|index| Allocation {
            role: role_for(index, context.agent_count),
            roots: Vec::new(),
            slices: Vec::new(),
            tokens: 0,
        })
        .collect();

    // Replication is an explicit requirement, so a too-small pack must fail
    // rather than return a plausible-looking plan with safety holes.
    for (index, candidate) in catalog.candidates.iter().enumerate() {
        if !candidate.replicate {
            continue;
        }
        for agent in 0..agents.len() {
            let trial =
                trial_assignment(&catalog, &agents, context, agent, index, &BTreeSet::new())
                    .ok_or_else(|| infeasible(candidate, context, "replicated safety guidance"))?;
            apply_trial(&mut agents, trial);
        }
    }

    let mut covered = covered_slices(&agents);
    for (index, candidate) in catalog.candidates.iter().enumerate() {
        if !candidate.critical || covered.contains(&candidate.key) {
            continue;
        }
        let best = best_assignment(&catalog, &agents, context, &[index], &covered, None)
            .ok_or_else(|| infeasible(candidate, context, "critical guidance"))?;
        apply_trial(&mut agents, best);
        covered = covered_slices(&agents);
    }

    // Coverage-oriented plans give each role a useful first assignment when
    // one fits. Otherwise shared prerequisite overhead can make a greedy
    // density comparison put every task on the first occupied agent.
    // RedundancyMin deliberately allows consolidation instead.
    if context.objective != PackObjective::RedundancyMin {
        for agent in 0..agents.len() {
            if !agents[agent].roots.is_empty() {
                continue;
            }
            let available: Vec<_> = catalog
                .candidates
                .iter()
                .enumerate()
                .filter_map(|(index, candidate)| {
                    (!covered.contains(&candidate.key)).then_some(index)
                })
                .collect();
            let preferred: Vec<_> = available
                .iter()
                .copied()
                .filter(|index| {
                    agents[agent]
                        .role
                        .affinity(catalog.slices[&catalog.candidates[*index].key].slice_type())
                        > 1.0
                })
                .collect();
            let best = best_assignment(
                &catalog,
                &agents,
                context,
                &preferred,
                &covered,
                Some(agent),
            )
            .or_else(|| {
                best_assignment(
                    &catalog,
                    &agents,
                    context,
                    &available,
                    &covered,
                    Some(agent),
                )
            });
            if let Some(best) = best {
                apply_trial(&mut agents, best);
                covered = covered_slices(&agents);
            }
        }
    }

    loop {
        let remaining: Vec<_> = catalog
            .candidates
            .iter()
            .enumerate()
            .filter_map(|(index, candidate)| (!covered.contains(&candidate.key)).then_some(index))
            .collect();
        let Some(best) = best_assignment(&catalog, &agents, context, &remaining, &covered, None)
        else {
            break;
        };
        apply_trial(&mut agents, best);
        covered = covered_slices(&agents);
    }

    let mut packs = Vec::with_capacity(agents.len());
    let mut final_covered = BTreeSet::new();
    let mut total_slice_count = 0;
    for (index, agent) in agents.iter().enumerate() {
        let assignments: Vec<_> = agent
            .roots
            .iter()
            .map(|root| catalog.candidates[*root].key.clone())
            .collect();
        let mut pack = AgentPack {
            agent_id: index + 1,
            role: agent.role,
            skill_ids: Vec::new(),
            slice_ids: Vec::new(),
            assignments: assignments.iter().map(SwarmSliceId::from).collect(),
            slices: Vec::new(),
            token_estimate: 0,
            content: String::new(),
            rationale: format!(
                "{} allocation using {}; source policies and prerequisites are local to this pack",
                agent.role.name(),
                context.objective.name()
            ),
        };
        if assignments.is_empty() {
            pack.rationale = "No additional closed slice bundle fits this agent after collective coverage and group limits".into();
            packs.push(pack);
            continue;
        }

        // Reuse the authoritative loader for final ordering, deduplication,
        // conditions and provider choices. These are all required references:
        // it must reject a changed or infeasible source, never silently omit it.
        let meta = agent_meta(index + 1, agent.role, &assignments);
        let budget = TokenBudget {
            tokens: context.budget_per_agent,
            mode: context.mode,
            max_per_group: context.max_per_group,
            contract: None,
        };
        let result = manager.load(&meta, &budget, &conditions)?;
        let delivered: BTreeSet<_> = result.slices.iter().map(slice_key).collect();
        if assignments.iter().any(|key| !delivered.contains(key))
            || !within_group_limits(result.slices.iter(), context.max_per_group)
        {
            return Err(MsError::ValidationFailed(format!(
                "agent {} source closure changed during planning; retry the request",
                index + 1
            )));
        }
        catalog.warnings.extend(result.warnings);
        pack.token_estimate = result.tokens_used;
        pack.content = result.packed_content;
        pack.skill_ids = delivered
            .iter()
            .map(|key| key.0.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for slice in result.slices {
            let key = slice_key(&slice);
            let replicated = catalog
                .candidates
                .iter()
                .any(|candidate| candidate.key == key && candidate.replicate);
            let assignment = if replicated {
                "replicated_safety"
            } else if assignments.contains(&key) {
                "assigned"
            } else {
                "prerequisite_or_policy"
            };
            pack.slice_ids
                .push(format!("slice:{}:{}:{}", key.0.len(), key.0, key.1));
            pack.slices.push(SwarmSlice {
                id: SwarmSliceId::from(&key),
                slice_type: slice.slice_type(),
                token_estimate: slice.content.len().div_ceil(4),
                assignment: assignment.into(),
            });
        }
        total_slice_count += delivered.len();
        final_covered.extend(delivered);
        packs.push(pack);
    }

    for candidate in &catalog.candidates {
        if !final_covered.contains(&candidate.key) {
            if candidate.critical {
                return Err(infeasible(
                    candidate,
                    context,
                    "critical guidance after source resolution",
                ));
            }
            catalog.omissions.push(SwarmOmission {
                skill_id: candidate.key.0.clone(),
                slice_id: Some(candidate.key.1.clone()),
                reason: "No remaining agent can fit this slice with its policies and prerequisites within the token and group limits".into(),
            });
        }
    }
    if packs.iter().any(|pack| pack.slices.is_empty()) {
        catalog.warnings.insert("Some agents have empty packs: there is no additional guidance that fits without unnecessary duplication".into());
    }
    Ok(SwarmPlan {
        objective: context.objective,
        agent_count: context.agent_count,
        budget_per_agent: context.budget_per_agent,
        replicate_pitfalls: context.replicate_pitfalls
            || context.objective == PackObjective::SafetyFirst,
        total_tokens: packs.iter().map(|pack| pack.token_estimate).sum(),
        agents: packs,
        candidate_slice_count: catalog.candidates.len(),
        unique_slice_count: final_covered.len(),
        duplicated_slice_count: total_slice_count.saturating_sub(final_covered.len()),
        uncovered: catalog.omissions,
        warnings: catalog.warnings.into_iter().collect(),
    })
}

fn resolve_catalog(
    ctx: &AppContext,
    manager: &MetaSkillManager<'_>,
    sources: &[(String, f32)],
    context: &SwarmContext,
    conditions: &ConditionContext<'_>,
) -> Result<Catalog> {
    let mut catalog = Catalog::default();
    let mut roots: BTreeMap<SliceKey, f32> = BTreeMap::new();
    let mut canonical = BTreeMap::<String, f32>::new();
    for (reference, relevance) in sources {
        if !relevance.is_finite() {
            return Err(MsError::ValidationFailed(
                "swarm source relevance must be finite".into(),
            ));
        }
        let resolved = resolve_skill_reference(&ctx.db, reference)?
            .ok_or_else(|| MsError::SkillNotFound(reference.clone()))?;
        canonical
            .entry(resolved.skill.id)
            .and_modify(|score| *score = score.max(*relevance))
            .or_insert(*relevance);
        catalog.warnings.extend(resolved.warnings);
    }
    let unlimited = TokenBudget::new(usize::MAX);
    if canonical.len() > MAX_SOURCES {
        return Err(MsError::ValidationFailed(format!(
            "swarm planning supports at most {MAX_SOURCES} source skills; narrow --limit, --domain or --query"
        )));
    }
    for (source, relevance) in canonical {
        let mut meta = agent_meta(1, SwarmRole::Leader, &[]);
        meta.slices.push(MetaSkillSliceRef {
            skill_id: source.clone(),
            slice_ids: Vec::new(),
            level: Some(MetaDisclosureLevel::Deep),
            priority: 0,
            required: true,
            conditions: Vec::new(),
        });
        let resolved = manager.load(&meta, &unlimited, conditions)?;
        catalog.warnings.extend(resolved.warnings);
        let mut active = false;
        for slice in resolved
            .slices
            .iter()
            .filter(|slice| slice.skill_id == source)
        {
            // Prerequisite-only sources can contain generated overview IDs;
            // only a directly enumerated source can contribute assignable roots.
            roots.insert(slice_key(slice), relevance);
            active = true;
        }
        if !active {
            catalog.omissions.push(SwarmOmission {
                skill_id: source,
                slice_id: None,
                reason: "No active slices in this working directory".into(),
            });
        }
        if roots.len() > MAX_ROOT_SLICES {
            return Err(MsError::ValidationFailed(format!(
                "swarm planning supports at most {MAX_ROOT_SLICES} candidate slices; narrow --limit, --domain or --query"
            )));
        }
    }
    for (key, relevance) in roots {
        let meta = agent_meta(1, SwarmRole::Leader, std::slice::from_ref(&key));
        let resolved = manager.load(&meta, &unlimited, conditions)?;
        catalog.warnings.extend(resolved.warnings);
        let root = resolved
            .slices
            .iter()
            .find(|slice| slice_key(slice) == key)
            .ok_or_else(|| {
                MsError::ValidationFailed(format!(
                    "source '{}:{}' changed during swarm planning",
                    key.0, key.1
                ))
            })?;
        let critical = root.is_critical();
        let replicate = (root.slice_type() == SliceType::Pitfall && context.replicate_pitfalls)
            || (context.objective == PackObjective::SafetyFirst
                && (critical || root.slice_type() == SliceType::Pitfall));
        let closure = resolved.slices.iter().map(slice_key).collect();
        for slice in resolved.slices {
            let identity = slice_key(&slice);
            if catalog
                .slices
                .get(&identity)
                .is_some_and(|old| old.content != slice.content)
            {
                return Err(MsError::ValidationFailed(format!(
                    "source '{}:{}' changed during swarm planning",
                    identity.0, identity.1
                )));
            }
            catalog
                .scores
                .entry(identity.clone())
                .or_insert_with(|| f64::from(slice.planning_score(context.mode)));
            catalog.slices.entry(identity).or_insert(slice);
        }
        catalog.candidates.push(Candidate {
            key,
            closure,
            relevance,
            critical,
            replicate,
        });
    }
    Ok(catalog)
}

fn role_for(index: usize, count: usize) -> SwarmRole {
    if index == 0 {
        SwarmRole::Leader
    } else if index + 1 == count {
        SwarmRole::Reviewer
    } else {
        SwarmRole::Worker
    }
}

fn agent_meta(agent_id: usize, role: SwarmRole, roots: &[SliceKey]) -> MetaSkill {
    MetaSkill {
        id: format!("swarm-agent-{agent_id}"),
        name: format!("Swarm agent {agent_id}"),
        description: format!(
            "{} guidance with local policies and prerequisites",
            role.name()
        ),
        slices: roots
            .iter()
            .map(|key| MetaSkillSliceRef {
                skill_id: key.0.clone(),
                slice_ids: vec![key.1.clone()],
                level: None,
                priority: 0,
                required: true,
                conditions: Vec::new(),
            })
            .collect(),
        pin_strategy: PinStrategy::LocalInstalled,
        metadata: Default::default(),
        min_context_tokens: 0,
        recommended_context_tokens: 0,
    }
}

fn slice_key(slice: &ResolvedSlice) -> SliceKey {
    (slice.skill_id.clone(), slice.slice_id.clone())
}

fn covered_slices(agents: &[Allocation]) -> BTreeSet<SliceKey> {
    agents
        .iter()
        .flat_map(|agent| agent.slices.iter().cloned())
        .collect()
}

fn within_group_limits<'s>(
    slices: impl IntoIterator<Item = &'s ResolvedSlice>,
    limit: usize,
) -> bool {
    let mut counts = BTreeMap::new();
    for slice in slices {
        if let Some(group) = slice.coverage_group() {
            let count = counts.entry(group.to_ascii_lowercase()).or_insert(0_usize);
            *count += 1;
            if *count > limit {
                return false;
            }
        }
    }
    true
}

fn trial_assignment(
    catalog: &Catalog,
    agents: &[Allocation],
    context: &SwarmContext,
    agent_index: usize,
    candidate_index: usize,
    covered: &BTreeSet<SliceKey>,
) -> Option<Trial> {
    let candidate = &catalog.candidates[candidate_index];
    let agent = &agents[agent_index];
    let mut keys = agent.slices.clone();
    for key in &candidate.closure {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    if !within_group_limits(
        keys.iter().map(|key| &catalog.slices[key]),
        context.max_per_group,
    ) {
        return None;
    }
    let meta = agent_meta(agent_index + 1, agent.role, &[]);
    let tokens =
        MetaSkillManager::rendered_token_count(keys.iter().map(|key| &catalog.slices[key]), &meta);
    if tokens > context.budget_per_agent {
        return None;
    }
    let seen_groups: BTreeSet<_> = covered
        .iter()
        .filter_map(|key| catalog.slices[key].coverage_group())
        .collect();
    let mut new_groups = BTreeSet::new();
    let mut gain = 0.0_f64;
    let mut duplicate_tokens = 0_usize;
    for key in &keys {
        if agent.slices.contains(key) {
            continue;
        }
        let slice = &catalog.slices[key];
        if covered.contains(key) {
            duplicate_tokens = duplicate_tokens.saturating_add(slice.token_estimate);
        } else {
            gain += catalog.scores[key];
            if let Some(group) = slice
                .coverage_group()
                .filter(|group| !seen_groups.contains(group))
            {
                new_groups.insert(group);
            }
        }
    }
    let marginal = tokens.saturating_sub(agent.tokens).max(1) as f64;
    let score = match context.objective {
        PackObjective::CoverageFirst => (gain + new_groups.len() as f64 * 0.8) / marginal.sqrt(),
        PackObjective::RedundancyMin => gain / (marginal + duplicate_tokens as f64 * 3.0),
        PackObjective::SafetyFirst => gain / marginal.sqrt(),
    } * agent
        .role
        .affinity(catalog.slices[&candidate.key].slice_type())
        * (0.5 + f64::from(candidate.relevance.clamp(0.0, 1.0)) * 0.5);
    Some(Trial {
        agent: agent_index,
        candidate: candidate_index,
        slices: keys,
        tokens,
        score,
    })
}

fn best_assignment(
    catalog: &Catalog,
    agents: &[Allocation],
    context: &SwarmContext,
    candidates: &[usize],
    covered: &BTreeSet<SliceKey>,
    target_agent: Option<usize>,
) -> Option<Trial> {
    let mut best: Option<Trial> = None;
    for &candidate in candidates {
        for agent in 0..agents.len() {
            if target_agent.is_some_and(|target| agent != target) {
                continue;
            }
            let Some(trial) = trial_assignment(catalog, agents, context, agent, candidate, covered)
            else {
                continue;
            };
            let improves = best.as_ref().is_none_or(|previous| {
                trial
                    .score
                    .total_cmp(&previous.score)
                    .then_with(|| {
                        agents[previous.agent]
                            .tokens
                            .cmp(&agents[trial.agent].tokens)
                    })
                    .then_with(|| previous.agent.cmp(&trial.agent))
                    .then_with(|| {
                        catalog.candidates[previous.candidate]
                            .key
                            .cmp(&catalog.candidates[trial.candidate].key)
                    })
                    .is_gt()
            });
            if improves {
                best = Some(trial);
            }
        }
    }
    best
}

fn apply_trial(agents: &mut [Allocation], trial: Trial) {
    let agent = &mut agents[trial.agent];
    if !agent.roots.contains(&trial.candidate) {
        agent.roots.push(trial.candidate);
    }
    agent.slices = trial.slices;
    agent.tokens = trial.tokens;
}

fn infeasible(candidate: &Candidate, context: &SwarmContext, requirement: &str) -> MsError {
    MsError::ValidationFailed(format!(
        "cannot assign {requirement} '{}:{}' with all local policies and prerequisites: budget {} tokens per agent, max_per_group {}; increase --budget or --max-per-group",
        candidate.key.0, candidate.key.1, context.budget_per_agent, context.max_per_group
    ))
}
