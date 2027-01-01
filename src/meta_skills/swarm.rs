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
    ConditionContext, MetaDisclosureLevel, MetaSkill, MetaSkillLoadResult, MetaSkillManager,
    MetaSkillSliceRef, PinStrategy, ResolvedSlice,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmRootKind {
    #[default]
    Skill,
    MetaSkill,
}

/// Requested guidance has a different identity from the sources it discloses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SwarmRootId {
    pub kind: SwarmRootKind,
    pub skill_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slice_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmRootAssignment {
    #[serde(flatten)]
    pub root: SwarmRootId,
    /// The exact source closure kept together for this assignment.
    pub slices: Vec<SwarmSliceId>,
}

/// Kits retain their original recipe; their IDs never become source skill IDs.
pub(crate) enum SwarmInput {
    Skill { skill_id: String, relevance: f32 },
    MetaSkill { meta: MetaSkill, relevance: f32 },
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
    #[serde(default)]
    pub assigned_roots: Vec<SwarmRootAssignment>,
    pub slices: Vec<SwarmSlice>,
    pub token_estimate: usize,
    pub content: String,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmOmission {
    #[serde(default)]
    pub kind: SwarmRootKind,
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
    root: SwarmRootId,
    key: Option<SliceKey>,
    /// A kit is indivisible; ordinary sources retain per-slice assignment.
    meta: Option<MetaSkill>,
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

#[derive(Clone)]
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
    let inputs: Vec<_> = sources
        .iter()
        .map(|(skill_id, relevance)| SwarmInput::Skill {
            skill_id: skill_id.clone(),
            relevance: *relevance,
        })
        .collect();
    plan_swarm_inputs_with_eligibility(
        ctx,
        &inputs,
        context,
        working_dir,
        tech_stacks,
        allowed_sources,
    )
}

pub(crate) fn plan_swarm_inputs_with_eligibility(
    ctx: &AppContext,
    sources: &[SwarmInput],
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
    let catalog = resolve_catalog(ctx, &manager, sources, context, &conditions)?;
    let agents = allocate_catalog(&catalog, context)?;
    render_swarm_plan(&manager, catalog, &agents, context, &conditions)
}

fn allocate_catalog(catalog: &Catalog, context: &SwarmContext) -> Result<Vec<Allocation>> {
    let mut agents: Vec<_> = (0..context.agent_count)
        .map(|index| Allocation {
            role: role_for(index, context.agent_count),
            roots: Vec::new(),
            slices: Vec::new(),
            tokens: 0,
        })
        .collect();

    let mut rejected = BTreeSet::new();
    // A kit carrying replicated guidance must fit coherently on every agent.
    // Reject it atomically if that is impossible and try later candidates.
    for (index, candidate) in catalog.candidates.iter().enumerate() {
        if !candidate.replicate {
            continue;
        }
        let mut proposed = agents.clone();
        for agent in 0..proposed.len() {
            match trial_assignment(catalog, &proposed, context, agent, index, &BTreeSet::new()) {
                Some(trial) => apply_trial(&mut proposed, trial),
                None if candidate.meta.is_some() => {
                    rejected.insert(index);
                    break;
                }
                None => return Err(infeasible(candidate, context, "replicated safety guidance")),
            }
        }
        if !rejected.contains(&index) {
            agents = proposed;
        }
    }

    let mut covered = covered_slices(&agents);
    for (index, candidate) in catalog.candidates.iter().enumerate() {
        if !candidate.critical
            || rejected.contains(&index)
            || candidate_covered(candidate, index, &agents, &covered)
        {
            continue;
        }
        match best_assignment(catalog, &agents, context, &[index], &covered, None) {
            Some(best) => {
                apply_trial(&mut agents, best);
                covered = covered_slices(&agents);
            }
            None if candidate.meta.is_some() => {
                rejected.insert(index);
            }
            None => return Err(infeasible(candidate, context, "critical guidance")),
        }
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
                    (!rejected.contains(&index)
                        && !candidate_covered(candidate, index, &agents, &covered)
                        && !(candidate.meta.is_some()
                            && agents.iter().any(|agent| {
                                candidate
                                    .closure
                                    .iter()
                                    .all(|key| agent.slices.contains(key))
                            })))
                    .then_some(index)
                })
                .collect();
            let preferred: Vec<_> = available
                .iter()
                .copied()
                .filter(|index| {
                    candidate_affinity(&catalog.candidates[*index], catalog, agents[agent].role)
                        > 1.0
                })
                .collect();
            let best =
                best_assignment(catalog, &agents, context, &preferred, &covered, Some(agent))
                    .or_else(|| {
                        best_assignment(
                            catalog,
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
            .filter_map(|(index, candidate)| {
                (!rejected.contains(&index)
                    && !candidate_covered(candidate, index, &agents, &covered))
                .then_some(index)
            })
            .collect();
        let Some(best) = best_assignment(catalog, &agents, context, &remaining, &covered, None)
        else {
            break;
        };
        apply_trial(&mut agents, best);
        covered = covered_slices(&agents);
    }
    Ok(agents)
}

fn render_swarm_plan(
    manager: &MetaSkillManager<'_>,
    mut catalog: Catalog,
    agents: &[Allocation],
    context: &SwarmContext,
    conditions: &ConditionContext<'_>,
) -> Result<SwarmPlan> {
    let mut packs = Vec::with_capacity(agents.len());
    let mut final_covered = BTreeSet::new();
    let mut total_slice_count = 0;
    for (index, agent) in agents.iter().enumerate() {
        let assignments: Vec<_> = agent
            .roots
            .iter()
            .filter_map(|root| catalog.candidates[*root].key.clone())
            .collect();
        let mut pack = AgentPack {
            agent_id: index + 1,
            role: agent.role,
            skill_ids: Vec::new(),
            slice_ids: Vec::new(),
            assignments: assignments.iter().map(SwarmSliceId::from).collect(),
            assigned_roots: agent
                .roots
                .iter()
                .map(|index| {
                    let candidate = &catalog.candidates[*index];
                    SwarmRootAssignment {
                        root: candidate.root.clone(),
                        slices: candidate.closure.iter().map(SwarmSliceId::from).collect(),
                    }
                })
                .collect(),
            slices: Vec::new(),
            token_estimate: 0,
            content: String::new(),
            rationale: format!(
                "{} allocation using {}; source policies and prerequisites are local to this pack",
                agent.role.name(),
                context.objective.name()
            ),
        };
        if agent.roots.is_empty() {
            pack.rationale = "No additional closed slice bundle fits this agent after collective coverage and group limits".into();
            packs.push(pack);
            continue;
        }

        // Re-materialize each original recipe, including kit pins and explicit
        // selection. Another agent's context never satisfies its prerequisites.
        let meta = agent_meta(index + 1, agent.role, &assignments);
        let (slices, warnings) =
            materialize_agent(manager, &catalog, agent, index + 1, context, conditions)?;
        let delivered: BTreeSet<_> = slices.iter().map(slice_key).collect();
        let content = MetaSkillManager::render_packed_content(&slices, &meta);
        let tokens = content.len().div_ceil(4);
        if assignments.iter().any(|key| !delivered.contains(key))
            || !within_group_limits(slices.iter(), context.max_per_group)
            || tokens > context.budget_per_agent
        {
            return Err(MsError::ValidationFailed(format!(
                "agent {} source closure changed during planning; retry the request",
                index + 1
            )));
        }
        catalog.warnings.extend(warnings);
        pack.token_estimate = tokens;
        pack.content = content;
        pack.skill_ids = delivered
            .iter()
            .map(|key| key.0.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for slice in slices {
            let key = slice_key(&slice);
            let replicated = agent
                .roots
                .iter()
                .map(|index| &catalog.candidates[*index])
                .any(|candidate| candidate.replicate && candidate.closure.contains(&key));
            let assignment = if replicated {
                "replicated_safety"
            } else if agent.roots.iter().any(|index| {
                let candidate = &catalog.candidates[*index];
                candidate.meta.is_some() && candidate.closure.contains(&key)
            }) {
                "task_kit"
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

    for (index, candidate) in catalog.candidates.iter().enumerate() {
        if !candidate_covered(candidate, index, agents, &final_covered) {
            if candidate.critical && candidate.meta.is_none() {
                return Err(infeasible(
                    candidate,
                    context,
                    "critical guidance after source resolution",
                ));
            }
            catalog.omissions.push(SwarmOmission {
                kind: candidate.root.kind,
                skill_id: candidate.root.skill_id.clone(),
                slice_id: candidate.root.slice_id.clone(),
                reason: "No remaining agent can fit this complete assignment with its policies and prerequisites within the token and group limits".into(),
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
        candidate_slice_count: catalog
            .candidates
            .iter()
            .flat_map(|candidate| {
                candidate
                    .key
                    .as_ref()
                    .map_or(candidate.closure.as_slice(), std::slice::from_ref)
            })
            .collect::<BTreeSet<_>>()
            .len(),
        unique_slice_count: final_covered.len(),
        duplicated_slice_count: total_slice_count.saturating_sub(final_covered.len()),
        uncovered: catalog.omissions,
        warnings: catalog.warnings.into_iter().collect(),
    })
}

fn materialize_agent(
    manager: &MetaSkillManager<'_>,
    catalog: &Catalog,
    agent: &Allocation,
    agent_id: usize,
    context: &SwarmContext,
    conditions: &ConditionContext<'_>,
) -> Result<(Vec<ResolvedSlice>, Vec<String>)> {
    let mut delivered = BTreeMap::new();
    let mut warnings = Vec::new();
    for index in &agent.roots {
        let candidate = &catalog.candidates[*index];
        let ordinary = candidate
            .key
            .as_ref()
            .map(|key| agent_meta(agent_id, agent.role, std::slice::from_ref(key)));
        let recipe = candidate
            .meta
            .as_ref()
            .or(ordinary.as_ref())
            .expect("candidate has a recipe");
        let budget = TokenBudget {
            tokens: if candidate.meta.is_some() {
                context.budget_per_agent
            } else {
                usize::MAX
            },
            mode: context.mode,
            max_per_group: context.max_per_group,
            contract: None,
            group_cap_is_soft: false,
        };
        let result = manager.load(recipe, &budget, conditions)?;
        let actual: Vec<_> = result.slices.iter().map(slice_key).collect();
        if actual != candidate.closure
            || result.slices.iter().any(|slice| {
                catalog
                    .slices
                    .get(&slice_key(slice))
                    .is_none_or(|old| !old.same_source_snapshot(slice))
            })
        {
            return Err(MsError::ValidationFailed(format!(
                "swarm assignment '{}' changed during planning; retry the request",
                candidate.root.skill_id,
            )));
        }
        warnings.extend(result.warnings);
        for slice in result.slices {
            delivered.entry(slice_key(&slice)).or_insert(slice);
        }
    }
    // Trial accounting and rendering use the same stable, prerequisite-first
    // union. Shared sources occur once even when multiple recipes require them.
    let slices = agent
        .slices
        .iter()
        .map(|key| {
            delivered.remove(key).ok_or_else(|| {
                MsError::ValidationFailed(format!(
                    "agent {agent_id} source closure changed during planning; retry the request"
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((slices, warnings))
}

/// Preview a coherent task kit before a suggestion limit is applied, so an
/// infeasible kit cannot strand a later candidate behind a consumed slot.
pub(crate) fn preview_task_kit(
    ctx: &AppContext,
    meta: &MetaSkill,
    context: &SwarmContext,
    working_dir: &Path,
    tech_stacks: &[String],
    allowed_sources: &HashSet<String>,
) -> Result<MetaSkillLoadResult> {
    context.validate()?;
    let manager = MetaSkillManager::new(ctx).with_allowed_sources(allowed_sources);
    let conditions = ConditionContext {
        working_dir,
        tech_stacks,
        loaded_slices: &HashSet::new(),
    };
    resolve_task_kit(&manager, meta, context, &conditions)
}

fn resolve_task_kit(
    manager: &MetaSkillManager<'_>,
    meta: &MetaSkill,
    context: &SwarmContext,
    conditions: &ConditionContext<'_>,
) -> Result<MetaSkillLoadResult> {
    let budget = TokenBudget {
        tokens: context.budget_per_agent,
        mode: context.mode,
        max_per_group: context.max_per_group,
        contract: None,
        group_cap_is_soft: false,
    };
    let result = manager.load(meta, &budget, conditions)?;
    let fits_agent = |index| {
        MetaSkillManager::rendered_token_count(
            result.slices.iter(),
            &agent_meta(index + 1, role_for(index, context.agent_count), &[]),
        ) <= context.budget_per_agent
    };
    let replicate = result.slices.iter().any(|slice| {
        (context.replicate_pitfalls && slice.slice_type() == SliceType::Pitfall)
            || (context.objective == PackObjective::SafetyFirst
                && (slice.is_critical() || slice.slice_type() == SliceType::Pitfall))
    });
    let fits = if replicate {
        (0..context.agent_count).all(fits_agent)
    } else {
        (0..context.agent_count).any(fits_agent)
    };
    if result.slices.is_empty()
        || !within_group_limits(result.slices.iter(), context.max_per_group)
        || !fits
    {
        return Err(MsError::ValidationFailed(format!(
            "task kit '{}' has no coherent active selection within the per-agent token and group limits",
            meta.id,
        )));
    }
    Ok(result)
}

fn resolve_catalog(
    ctx: &AppContext,
    manager: &MetaSkillManager<'_>,
    sources: &[SwarmInput],
    context: &SwarmContext,
    conditions: &ConditionContext<'_>,
) -> Result<Catalog> {
    let mut catalog = Catalog::default();
    let mut roots: BTreeMap<SliceKey, f32> = BTreeMap::new();
    let mut canonical = BTreeMap::<String, f32>::new();
    let mut kits = BTreeMap::new();
    for input in sources {
        let (reference, relevance) = match input {
            SwarmInput::Skill {
                skill_id,
                relevance,
            } => (skill_id, relevance),
            SwarmInput::MetaSkill { meta, relevance } => {
                if !relevance.is_finite() {
                    return Err(MsError::ValidationFailed(
                        "swarm task-kit relevance must be finite".into(),
                    ));
                }
                kits.entry(meta.id.clone()).or_insert((meta, *relevance));
                continue;
            }
        };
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
    if canonical.len() + kits.len() > MAX_SOURCES {
        return Err(MsError::ValidationFailed(format!(
            "swarm planning supports at most {MAX_SOURCES} source skills and task kits; narrow --limit, --domain or --query"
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
                kind: SwarmRootKind::Skill,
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
                .is_some_and(|old| !old.same_source_snapshot(&slice))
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
            root: SwarmRootId {
                kind: SwarmRootKind::Skill,
                skill_id: key.0.clone(),
                slice_id: Some(key.1.clone()),
            },
            key: Some(key),
            meta: None,
            closure,
            relevance,
            critical,
            replicate,
        });
    }
    for (id, (meta, relevance)) in kits {
        let resolved = match resolve_task_kit(manager, meta, context, conditions) {
            Ok(result) => result,
            Err(error) => {
                catalog.omissions.push(SwarmOmission {
                    kind: SwarmRootKind::MetaSkill,
                    skill_id: id,
                    slice_id: None,
                    reason: error.to_string(),
                });
                continue;
            }
        };
        if catalog.candidates.len() >= MAX_ROOT_SLICES {
            catalog.omissions.push(SwarmOmission {
                kind: SwarmRootKind::MetaSkill,
                skill_id: id,
                slice_id: None,
                reason: format!("swarm candidate limit of {MAX_ROOT_SLICES} reached; narrow --limit, --domain or --query"),
            });
            continue;
        }
        if resolved.slices.iter().any(|slice| {
            catalog
                .slices
                .get(&slice_key(slice))
                .is_some_and(|old| !old.same_source_snapshot(slice))
        }) {
            return Err(MsError::ValidationFailed(format!(
                "task kit '{id}' resolved conflicting source content or metadata; retry the request"
            )));
        }
        let critical = resolved.slices.iter().any(ResolvedSlice::is_critical);
        let has_pitfall = resolved
            .slices
            .iter()
            .any(|slice| slice.slice_type() == SliceType::Pitfall);
        let replicate = (has_pitfall && context.replicate_pitfalls)
            || (context.objective == PackObjective::SafetyFirst && (critical || has_pitfall));
        let closure = resolved.slices.iter().map(slice_key).collect();
        for slice in resolved.slices {
            let identity = slice_key(&slice);
            catalog
                .scores
                .entry(identity.clone())
                .or_insert_with(|| f64::from(slice.planning_score(context.mode)));
            catalog.slices.entry(identity).or_insert(slice);
        }
        catalog.warnings.extend(resolved.warnings);
        catalog.candidates.push(Candidate {
            root: SwarmRootId {
                kind: SwarmRootKind::MetaSkill,
                skill_id: id,
                slice_id: None,
            },
            key: None,
            meta: Some(meta.clone()),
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

fn candidate_covered(
    candidate: &Candidate,
    index: usize,
    agents: &[Allocation],
    covered: &BTreeSet<SliceKey>,
) -> bool {
    match &candidate.key {
        Some(key) => covered.contains(key),
        // Coverage spread across agents does not fulfill a coherent kit.
        None => agents.iter().any(|agent| agent.roots.contains(&index)),
    }
}

fn candidate_affinity(candidate: &Candidate, catalog: &Catalog, role: SwarmRole) -> f64 {
    if let Some(key) = &candidate.key {
        return role.affinity(catalog.slices[key].slice_type());
    }
    candidate
        .closure
        .iter()
        .map(|key| role.affinity(catalog.slices[key].slice_type()))
        .sum::<f64>()
        / candidate.closure.len().max(1) as f64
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

/// Preserve every original recipe's prerequisite-first order. An earlier
/// assignment can move later when a newly assigned recipe introduces one of
/// its prerequisites; contradictory recipe orders cannot share a pack.
fn merge_ordered_closures<'a>(
    preferred: &[SliceKey],
    closures: impl IntoIterator<Item = &'a [SliceKey]>,
) -> Option<Vec<SliceKey>> {
    let closures: Vec<_> = closures.into_iter().collect();
    let mut positions = BTreeMap::new();
    let mut keys = Vec::new();
    for key in preferred
        .iter()
        .chain(closures.iter().flat_map(|closure| closure.iter()))
    {
        if !positions.contains_key(key) {
            positions.insert(key.clone(), keys.len());
            keys.push(key.clone());
        }
    }
    let mut successors = vec![BTreeSet::new(); keys.len()];
    let mut incoming = vec![0_usize; keys.len()];
    for closure in closures {
        for pair in closure.windows(2) {
            let from = positions[&pair[0]];
            let to = positions[&pair[1]];
            if from != to && successors[from].insert(to) {
                incoming[to] += 1;
            }
        }
    }
    let mut ready: BTreeSet<_> = incoming
        .iter()
        .enumerate()
        .filter_map(|(index, count)| (*count == 0).then_some(index))
        .collect();
    let mut ordered = Vec::with_capacity(keys.len());
    while let Some(index) = ready.pop_first() {
        ordered.push(keys[index].clone());
        for next in &successors[index] {
            incoming[*next] -= 1;
            if incoming[*next] == 0 {
                ready.insert(*next);
            }
        }
    }
    (ordered.len() == keys.len()).then_some(ordered)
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
    let keys = merge_ordered_closures(
        &agent.slices,
        agent
            .roots
            .iter()
            .chain(std::iter::once(&candidate_index))
            .map(|index| catalog.candidates[*index].closure.as_slice()),
    )?;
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
    } * candidate_affinity(candidate, catalog, agent.role)
        * (0.5 + f64::from(candidate.relevance.clamp(0.0, 1.0)) * 0.5);
    // Attribute an already coherent kit to this agent without duplicating its
    // content on a second agent merely because its marginal coverage is zero.
    let score = if candidate.meta.is_some() && keys.len() == agent.slices.len() {
        f64::MAX
    } else {
        score
    };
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
                            .root
                            .cmp(&catalog.candidates[trial.candidate].root)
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
        "cannot assign {requirement} '{}{}' with all local policies and prerequisites: budget {} tokens per agent, max_per_group {}; increase --budget or --max-per-group",
        candidate.root.skill_id,
        candidate
            .root
            .slice_id
            .as_ref()
            .map_or_else(String::new, |id| format!(":{id}")),
        context.budget_per_agent,
        context.max_per_group
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str) -> SliceKey {
        ("source".into(), id.into())
    }

    #[test]
    fn merged_recipes_move_new_prerequisites_before_existing_shared_slices() {
        let existing = vec![key("shared")];
        let kit = vec![key("prerequisite"), key("shared")];
        assert_eq!(
            merge_ordered_closures(&existing, [existing.as_slice(), kit.as_slice()]),
            Some(kit),
        );
    }

    #[test]
    fn merged_recipes_preserve_each_order_and_stable_unrelated_slices() {
        let existing = vec![key("unrelated"), key("shared"), key("last")];
        let first = vec![key("shared"), key("last")];
        let second = vec![key("prerequisite"), key("shared")];
        assert_eq!(
            merge_ordered_closures(&existing, [first.as_slice(), second.as_slice()]),
            Some(vec![
                key("unrelated"),
                key("prerequisite"),
                key("shared"),
                key("last"),
            ]),
        );
    }

    #[test]
    fn contradictory_recipe_orders_cannot_share_an_agent() {
        let first = vec![key("first"), key("second")];
        let second = vec![key("second"), key("first")];
        assert!(merge_ordered_closures(&first, [first.as_slice(), second.as_slice()]).is_none());
    }

    #[test]
    fn saved_ordinary_plans_remain_deserializable_without_typed_roots() {
        let pack: AgentPack = serde_json::from_value(serde_json::json!({
            "agent_id": 1, "role": "leader", "skill_ids": [], "slice_ids": [],
            "assignments": [], "slices": [], "token_estimate": 0,
            "content": "", "rationale": "No candidates"
        }))
        .unwrap();
        assert!(pack.assigned_roots.is_empty());
        let omission: SwarmOmission = serde_json::from_value(serde_json::json!({
            "skill_id": "ordinary", "slice_id": "rule", "reason": "No budget"
        }))
        .unwrap();
        assert_eq!(omission.kind, SwarmRootKind::Skill);
    }
}
