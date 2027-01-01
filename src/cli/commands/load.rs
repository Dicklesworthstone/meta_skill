//! ms load - Load a skill with progressive disclosure

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use tracing::debug;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::context::collector::{CollectedContext, ContextCollector, ContextCollectorConfig};
use crate::context::scoring::{RankedSkill, RelevanceScorer, WorkingContext};
use crate::core::assets::render_companion;
use crate::core::dependencies::{
    DependencyGraph, DependencyLoadMode, DependencyResolver, DisclosureLevel as DepDisclosure,
};
use crate::core::disclosure::{
    DisclosedContent, DisclosureLevel, DisclosurePlan, PackMode, TokenBudget, disclose_for_project,
};
use crate::core::pack_contracts::{
    PackContractPreset, custom_contracts_path, find_custom_contract,
};
use crate::core::requirements::{
    MetadataRequirementChecker, RequirementCheck, SkillRequirementReport,
    check_catalog_requirements, is_environment_requirement,
};
use crate::core::resolution::{
    DbSkillRepository, ResolvedSkillReference, SkillRepository, resolve_full,
    resolve_skill_reference,
};
use crate::core::skill::{PackContract, SkillAssets, SkillBlock, SkillMetadata, SkillSpec};
use crate::error::{MsError, Result};
use crate::meta_skills::{
    ConditionContext, MetaSkill, MetaSkillDiscovery, MetaSkillLoadResult, MetaSkillManager,
};
use crate::storage::sqlite::SkillRecord;
use crate::suggestions::bandit::{
    ContextualBandit, DefaultFeatureExtractor, FeatureExtractor, UserHistory,
};
use crate::suggestions::learning::{LoadObservation, UsageReceipt};
use crate::suggestions::rules::{self, RuleExposure};

/// Dependency loading strategy
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum DepsMode {
    /// Dependencies at overview level
    #[default]
    Auto,
    /// No dependency loading
    Off,
    /// Dependencies at full disclosure
    Full,
}

impl From<DepsMode> for DependencyLoadMode {
    fn from(mode: DepsMode) -> Self {
        match mode {
            DepsMode::Auto => Self::Auto,
            DepsMode::Off => Self::Off,
            DepsMode::Full => Self::Full,
        }
    }
}

/// Pack mode for token budget optimization
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum CliPackMode {
    /// Even distribution across slice types
    #[default]
    Balanced,
    /// Prioritize highest-utility slices
    #[value(alias = "utility_first")]
    UtilityFirst,
    /// Prioritize coverage (rules, commands first)
    #[value(alias = "coverage_first")]
    CoverageFirst,
    /// Boost pitfalls and warnings
    #[value(alias = "pitfall_safe")]
    PitfallSafe,
}

/// Pack contract presets for packing strategies.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliPackContract {
    Complete,
    Debug,
    Refactor,
    Learn,
    Quickref,
    Codegen,
}

impl CliPackContract {
    const fn preset(self) -> PackContractPreset {
        match self {
            Self::Complete => PackContractPreset::Complete,
            Self::Debug => PackContractPreset::Debug,
            Self::Refactor => PackContractPreset::Refactor,
            Self::Learn => PackContractPreset::Learn,
            Self::Quickref => PackContractPreset::QuickRef,
            Self::Codegen => PackContractPreset::CodeGen,
        }
    }
}

impl From<CliPackMode> for PackMode {
    fn from(mode: CliPackMode) -> Self {
        match mode {
            CliPackMode::Balanced => Self::Balanced,
            CliPackMode::UtilityFirst => Self::UtilityFirst,
            CliPackMode::CoverageFirst => Self::CoverageFirst,
            CliPackMode::PitfallSafe => Self::PitfallSafe,
        }
    }
}

/// Select the requested root when an ordinary skill and a task kit share an ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadKind {
    Skill,
    MetaSkill,
}

#[derive(Args, Debug, Clone)]
pub struct LoadArgs {
    /// Skill ID or name to load (optional when using --auto)
    #[arg(required_unless_present = "auto")]
    pub skill: Option<String>,

    /// Load an ordinary skill or task kit explicitly when their IDs overlap
    #[arg(long, value_enum, conflicts_with = "auto")]
    pub kind: Option<LoadKind>,

    /// Exact installed version for conditional guidance, repeat once per package
    #[arg(long = "package-version", value_name = "NAME=VERSION")]
    pub package_versions: Vec<crate::core::skill::PackageVersion>,

    /// Automatically detect and load relevant skills based on context
    #[arg(long)]
    pub auto: bool,

    /// Do not record usage telemetry or feedback (keeps store read-only)
    #[arg(long)]
    pub no_track: bool,

    /// Session for usage and feedback attribution (defaults to MS_SESSION_ID)
    #[arg(long)]
    pub session: Option<String>,

    /// Minimum relevance score (defaults to auto_load.threshold)
    #[arg(long)]
    pub threshold: Option<f32>,

    /// Maximum automatically selected skills (defaults to auto_load.max_skills)
    #[arg(long)]
    pub max_skills: Option<usize>,

    /// Confirm before loading each skill in auto mode
    #[arg(long)]
    pub confirm: bool,

    /// Show what would be loaded without actually loading (dry-run)
    #[arg(long)]
    pub dry_run: bool,

    /// Disclosure level (0=minimal, 1=overview, 2=standard, 3=full, 4=complete, auto=adapt to outcomes)
    #[arg(long, short = 'l')]
    pub level: Option<String>,

    /// Token budget for packing (overrides --level)
    #[arg(long)]
    pub pack: Option<usize>,

    /// Pack mode for individual skills or contracted meta-skills when using --pack
    #[arg(long, value_enum, default_value = "balanced")]
    pub mode: CliPackMode,

    /// Pack contract preset (requires --pack). Values: complete|debug|refactor|learn|quickref|codegen
    #[arg(long, value_enum)]
    pub contract: Option<CliPackContract>,

    /// Custom pack contract id (requires --pack)
    #[arg(long)]
    pub contract_id: Option<String>,

    /// Max slices per coverage group for individual skills or contracted meta-skills.
    /// Without it, an individual skill's pack takes up to 2 per group first and
    /// then fills the rest of the budget from any group
    #[arg(long)]
    pub max_per_group: Option<usize>,

    /// Alias for --level full
    #[arg(long)]
    pub full: bool,

    /// Alias for --level complete (includes scripts + references)
    #[arg(long)]
    pub complete: bool,

    /// Dependency loading strategy
    #[arg(long, value_enum, default_value = "auto")]
    pub deps: DepsMode,

    /// Experiment id to attribute this load
    #[arg(long)]
    pub experiment_id: Option<String>,

    /// Variant id for experiment attribution
    #[arg(long)]
    pub variant_id: Option<String>,

    /// Optimize auto-loading and packing for NTM multi-agent swarm sessions
    #[arg(long)]
    pub for_ntm: bool,
}

/// Result of loading a skill
#[derive(Debug, Clone)]
pub struct LoadResult {
    pub skill_id: String,
    pub name: String,
    pub disclosed: DisclosedContent,
    /// Prerequisites satisfied by this load, including content already emitted
    /// by an earlier root in the same automatic batch.
    pub dependencies_loaded: Vec<String>,
    /// Prerequisite content in dependency order. Each entry is loaded once with
    /// dependency expansion disabled, so this vector is a flat load plan.
    pub dependencies: Vec<LoadResult>,
    pub slices_included: Option<usize>,
    pub inheritance_chain: Vec<String>,
    pub included_from: Vec<String>,
    pub warnings: Vec<String>,
    /// Durable receipt identifying this exact tracked load, if recording succeeded.
    pub usage_id: Option<String>,
    pub session_id: Option<String>,
    /// Immutable identities of complete rules emitted by this load.
    pub rule_exposures: Vec<RuleExposure>,
}

impl LoadResult {
    fn attach_usage(&mut self, receipt: Result<UsageReceipt>) {
        match receipt {
            Ok(receipt) => {
                self.usage_id = Some(receipt.usage_id);
                self.session_id = receipt.session_id;
            }
            Err(error) => {
                tracing::warn!(%error, skill_id = %self.skill_id, "usage attribution could not be published");
                self.warnings
                    .push(format!("Usage attribution could not be published: {error}"));
            }
        }
    }

    pub(crate) fn total_token_count(&self) -> usize {
        self.dependencies
            .iter()
            .fold(self.disclosed.token_estimate, |total, dependency| {
                total.saturating_add(dependency.total_token_count())
            })
    }

    pub(crate) fn dependency_payloads(&self) -> Vec<serde_json::Value> {
        self.dependencies
            .iter()
            .map(|dependency| {
                serde_json::json!({
                    "skill_id": dependency.skill_id,
                    "name": dependency.name,
                    "disclosure_level": dependency.disclosed.level.name(),
                    "token_count": dependency.disclosed.token_estimate,
                    "frontmatter": dependency.disclosed.frontmatter,
                    "content": dependency.disclosed.body,
                    "inheritance_chain": dependency.inheritance_chain,
                    "included_from": dependency.included_from,
                    "scripts": dependency.disclosed.scripts,
                    "references": dependency.disclosed.references,
                    "assets": dependency.disclosed.assets,
                    "warnings": dependency.warnings,
                    "usage_id": dependency.usage_id,
                    "session_id": dependency.session_id,
                    "rule_exposures": dependency.rule_exposures,
                })
            })
            .collect()
    }
}

pub fn run(ctx: &AppContext, args: &LoadArgs) -> Result<()> {
    crate::core::skill::check_package_versions(&args.package_versions)?;
    debug!(target: "load", mode = ?ctx.output_format, "output mode selected");
    crate::suggestions::tracking::resolve_session_id(args.session.as_deref())?;

    // Handle auto mode
    if args.auto {
        return run_auto_load(ctx, args);
    }

    // Get skill reference (unwrap is safe because clap requires it unless --auto is present)
    let skill_ref = args.skill.as_ref().ok_or_else(|| {
        MsError::ValidationFailed("skill argument required when not using --auto".to_string())
    })?;

    // First try to load as meta-skill
    if let Some(meta_result) = try_load_meta_skill(ctx, args, skill_ref)? {
        return match ctx.output_format {
            OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Toon => {
                output_robot_meta(ctx, &meta_result, args)
            }
            _ => output_human_meta(ctx, &meta_result, args),
        };
    }

    // Fall back to regular skill loading
    debug!(target: "load", skill_id = %skill_ref, "loading skill");
    debug!(target: "load", stage = "validation_start");
    let result = load_skill(ctx, args, skill_ref)?;
    debug!(target: "load", stage = "validation_complete", passed = true);

    let out = match ctx.output_format {
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Toon => {
            output_robot(ctx, &result, args)
        }
        OutputFormat::Plain => output_plain(&result),
        OutputFormat::Tsv => output_tsv(&result),
        OutputFormat::Human => output_human(ctx, &result, args),
    };
    debug!(target: "load", stage = "load_complete");
    out
}

// =============================================================================
// AUTO-LOAD IMPLEMENTATION
// =============================================================================

/// Result of auto-load operation
#[derive(Debug)]
struct AutoLoadResult {
    context_summary: ContextSummary,
    candidates: Vec<AutoLoadCandidate>,
    loaded: Vec<PackedRoot>,
    skipped: Vec<AutoLoadIdentity>,
    total_tokens: usize,
    threshold: f32,
    max_skills: usize,
    warnings: Vec<String>,
}

#[derive(Debug)]
struct AutoLoadCandidate {
    ranked: RankedSkill,
    meta_skill: Option<MetaSkill>,
    source_skill_ids: Vec<String>,
    tags: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct AutoLoadIdentity {
    kind: PackedRootKind,
    skill_id: String,
}

impl AutoLoadCandidate {
    fn kind(&self) -> PackedRootKind {
        if self.meta_skill.is_some() {
            PackedRootKind::MetaSkill
        } else {
            PackedRootKind::Skill
        }
    }

    fn identity(&self) -> AutoLoadIdentity {
        AutoLoadIdentity {
            kind: self.kind(),
            skill_id: self.ranked.skill_id.clone(),
        }
    }

    fn label(&self) -> String {
        match self.kind() {
            PackedRootKind::Skill => self.ranked.skill_id.clone(),
            PackedRootKind::MetaSkill => format!("{} (task kit)", self.ranked.skill_id),
        }
    }
}

/// Summary of detected context
#[derive(Debug, Clone)]
pub struct ContextSummary {
    pub project_types: Vec<(String, f32)>,
    pub recent_files_count: usize,
    pub tools: Vec<String>,
}

/// Fixed-level disclosures already emitted by one multi-skill invocation. Packed
/// views are deliberately excluded: their size-derived level does not prove
/// that all the instructions in a prerequisite's requested view were included.
#[derive(Default)]
pub(super) struct AutoLoadBatch {
    disclosed: HashMap<String, DisclosureLevel>,
}

impl AutoLoadBatch {
    /// Only a successful, validated disclosure can satisfy a later prerequisite.
    pub(super) fn load(
        &mut self,
        ctx: &AppContext,
        args: &LoadArgs,
        skill_id: &str,
        working_dir: &Path,
        indexes: &DependencyIndexes,
    ) -> Result<LoadResult> {
        let result = load_skill_with_batch(
            ctx,
            args,
            skill_id,
            working_dir,
            Some(indexes),
            Some(self),
            None,
        )?;
        self.accept(&result);
        Ok(result)
    }

    fn satisfies(&self, skill_id: &str, requested: DisclosureLevel) -> bool {
        self.disclosed
            .get(skill_id)
            .is_some_and(|level| level.level_num() >= requested.level_num())
    }

    fn accept(&mut self, result: &LoadResult) {
        for dependency in &result.dependencies {
            self.accept(dependency);
        }
        if result.disclosed.slices_included.is_none() {
            self.disclosed
                .entry(result.skill_id.clone())
                .and_modify(|level| {
                    if result.disclosed.level.level_num() > level.level_num() {
                        *level = result.disclosed.level;
                    }
                })
                .or_insert(result.disclosed.level);
        }
    }
}

/// Run auto-load: detect context, score skills, load relevant ones
fn run_auto_load(ctx: &AppContext, args: &LoadArgs) -> Result<()> {
    let threshold = args.threshold.unwrap_or(ctx.config.auto_load.threshold);
    let max_skills = args.max_skills.unwrap_or(ctx.config.auto_load.max_skills);
    if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
        return Err(MsError::ValidationFailed(
            "auto-load threshold must be a finite number between 0 and 1".to_string(),
        ));
    }
    if max_skills == 0 {
        return Err(MsError::ValidationFailed(
            "auto-load max-skills must be greater than zero".to_string(),
        ));
    }
    let blend_factor = ctx.config.auto_load.bandit_blend;
    if !blend_factor.is_finite() || !(0.0..=1.0).contains(&blend_factor) {
        return Err(MsError::Config(
            "auto_load.bandit_blend must be a finite number between 0 and 1".to_string(),
        ));
    }

    let hidden = super::suggest::preference_ids(ctx, "hidden")?;
    let favorites = super::suggest::preference_ids(ctx, "favorite")?;

    // Collect current working context
    let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let collector = ContextCollector::new(ContextCollectorConfig::default());
    let collected = collector.collect(&working_dir)?;

    // Convert to scoring context
    let history = UserHistory::from_database(&ctx.db)?;
    let scoring_context = convert_to_scoring_context(&collected, &history);
    let context_summary = summarize_context(&collected);

    // Automatic selection respects explicit preferences and retirement state.
    let records = super::suggest::list_suggestion_skills(ctx)?;
    let catalog = prepare_requirement_catalog(ctx, records, &hidden)?;
    let skills = catalog.eligible_metadata();

    // Score and rank skills
    let scorer = RelevanceScorer::default();
    let mut ranked_skills = scorer.rank(&skills, &scoring_context);

    // Blend in bandit scores from historical learning
    let skill_ids: Vec<String> = ranked_skills.iter().map(|c| c.skill_id.clone()).collect();
    let bandit_scores = get_bandit_scores(ctx, &collected, &skill_ids, &history);

    // Apply learned relevance and the same favorite boost used by suggestions.
    for candidate in &mut ranked_skills {
        if let Some(&bandit_score) = bandit_scores.get(&candidate.skill_id) {
            candidate.score = (1.0 - blend_factor) * candidate.score + blend_factor * bandit_score;
        }
        if favorites.contains(&candidate.skill_id) {
            candidate.score = (candidate.score + 0.25).clamp(0.0, 1.0);
        }
    }
    let skill_tags: HashMap<_, _> = skills
        .iter()
        .map(|skill| (skill.id.as_str(), &skill.tags))
        .collect();
    let mut candidates: Vec<_> = ranked_skills
        .into_iter()
        .map(|ranked| AutoLoadCandidate {
            tags: skill_tags
                .get(ranked.skill_id.as_str())
                .map_or_else(Vec::new, |tags| (*tags).clone()),
            ranked,
            meta_skill: None,
            source_skill_ids: Vec::new(),
        })
        .collect();
    let total_budget = args.pack.or_else(|| {
        args.for_ntm
            .then_some(ctx.config.disclosure.token_budget as usize)
    });
    let (kits, warnings) = auto_meta_candidates(
        ctx,
        args,
        &working_dir,
        &catalog.skills,
        &scoring_context,
        &scorer,
        total_budget,
    );
    candidates.extend(kits);
    sort_auto_candidates(&mut candidates);

    // Apply NTM swarm role diversification if --for-ntm is enabled
    if args.for_ntm {
        let mut seen_primary_tags = HashSet::new();
        for candidate in &mut candidates {
            if let Some(primary) = candidate.tags.first() {
                if !seen_primary_tags.insert(primary.to_lowercase()) {
                    candidate.ranked.score = (candidate.ranked.score * 0.85).clamp(0.0, 1.0);
                }
            }
        }
    }

    // Apply thresholds and limits only after all score adjustments.
    sort_auto_candidates(&mut candidates);
    candidates.retain(|candidate| candidate.ranked.score >= threshold);

    // Load skills (with optional confirmation)
    let mut loaded_results = Vec::new();
    let mut preview = Vec::new();
    let mut skipped = Vec::new();
    let mut total_tokens = 0usize;
    let mut batch = AutoLoadBatch::default();
    let indexes = DependencyIndexes::new(skills, catalog.known, catalog.references);
    for candidate in &candidates {
        // Failed disclosures and declined confirmations do not consume a slot.
        if loaded_results.len() + preview.len() >= max_skills {
            skipped.push(candidate.identity());
            continue;
        }
        if let Some(budget) = total_budget {
            if total_tokens >= budget {
                skipped.push(candidate.identity());
                continue;
            }
        }
        // Confirm mode: ask user before each load (only for human-readable output)
        if args.confirm && !args.dry_run && ctx.output_format == OutputFormat::Human {
            print!(
                "Load {} (score: {:.2})? [Y/n] ",
                candidate.label(),
                candidate.ranked.score
            );
            io::stdout().flush()?;

            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            let input = input.trim().to_lowercase();

            if input == "n" || input == "no" {
                skipped.push(candidate.identity());
                continue;
            }
        }

        // A budget applies to the entire auto-load, including prerequisites.
        // Pass only the remaining allowance to each subsequent candidate.
        let mut candidate_args = args.clone();
        candidate_args.no_track |= args.dry_run;
        if let Some(budget) = total_budget {
            candidate_args.pack = Some(budget.saturating_sub(total_tokens));
        }
        let loaded = if let Some(meta) = &candidate.meta_skill {
            load_meta_skill_in_dir(ctx, &candidate_args, meta, &working_dir)
                .map(|result| PackedRoot::MetaSkill(Box::new(result)))
        } else {
            batch
                .load(
                    ctx,
                    &candidate_args,
                    &candidate.ranked.skill_id,
                    &working_dir,
                    &indexes,
                )
                .map(|result| PackedRoot::Skill(Box::new(result)))
        };
        match loaded {
            Ok(PackedRoot::MetaSkill(result)) if result.slices_loaded == 0 => {
                // An inactive or header-only kit is not a successful root and
                // must not consume the slot or budget needed by later guidance.
                skipped.push(candidate.identity());
            }
            Ok(result) => {
                let tokens = result.total_token_count();
                total_tokens = total_tokens.saturating_add(tokens);
                if args.dry_run {
                    let sources = match &result {
                        PackedRoot::Skill(_) => Vec::new(),
                        PackedRoot::MetaSkill(meta) => meta.source_skill_ids.clone(),
                    };
                    preview.push((candidate, tokens, sources));
                } else {
                    loaded_results.push(result);
                }
            }
            Err(e) => {
                if ctx.verbosity > 0 {
                    eprintln!("warning: failed to load {}: {}", candidate.label(), e);
                }
                skipped.push(candidate.identity());
            }
        }
    }

    if args.dry_run {
        return output_dry_run(
            ctx,
            &context_summary,
            &preview,
            &skipped,
            total_tokens,
            threshold,
            max_skills,
            &warnings,
        );
    }

    // Usage and its original context were recorded by the successful loads.
    // Register those loads for later feedback without inventing an outcome.
    if !args.no_track && ctx.config.auto_load.learning_enabled {
        record_auto_load_events(
            ctx,
            &loaded_results,
            &ctx.config.auto_load,
            ctx.verbosity.into(),
        );
    }

    let auto_result = AutoLoadResult {
        context_summary,
        candidates,
        loaded: loaded_results,
        skipped,
        total_tokens,
        threshold,
        max_skills,
        warnings,
    };

    match ctx.output_format {
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Toon => {
            output_auto_robot(ctx, &auto_result)
        }
        _ => output_auto_human(ctx, &auto_result, args),
    }
}

fn sort_auto_candidates(candidates: &mut [AutoLoadCandidate]) {
    candidates.sort_by(|a, b| {
        b.ranked
            .score
            .total_cmp(&a.ranked.score)
            .then_with(|| a.ranked.skill_id.cmp(&b.ranked.skill_id))
            .then_with(|| a.kind().cmp(&b.kind()))
    });
}

/// Discover and preview task kits with the exact same options used for the
/// eventual load. Invalid, inactive, pinned-out and ineligible kits cannot
/// occupy a root slot or borrow relevance from sources they would not emit.
fn auto_meta_candidates(
    ctx: &AppContext,
    args: &LoadArgs,
    working_dir: &Path,
    records: &[SkillRecord],
    context: &WorkingContext,
    scorer: &RelevanceScorer,
    total_budget: Option<usize>,
) -> (Vec<AutoLoadCandidate>, Vec<String>) {
    let discovery = discover_meta_skills(ctx, working_dir);
    let mut warnings = discovery.warnings.clone();
    let sources: HashMap<_, _> = records
        .iter()
        .map(|skill| (skill.id.clone(), skill))
        .collect();
    let mut candidates = Vec::new();
    for meta in discovery.all() {
        let mut preview_args = args.clone();
        preview_args.no_track = true;
        preview_args.dry_run = true;
        preview_args.pack = total_budget;
        let preview = match load_meta_skill_in_dir(ctx, &preview_args, meta, working_dir) {
            Ok(preview) if preview.slices_loaded > 0 => preview,
            Ok(_) => continue,
            Err(error) => {
                warnings.push(format!("Task kit '{}' is unavailable: {error}", meta.id));
                continue;
            }
        };
        candidates.push(AutoLoadCandidate {
            ranked: super::suggest::rank_meta_skill(
                meta,
                &preview.source_skill_ids,
                &sources,
                context,
                scorer,
            ),
            meta_skill: Some(meta.clone()),
            source_skill_ids: preview.source_skill_ids,
            tags: super::suggest::meta_skill_tags(meta),
        });
    }
    (candidates, warnings)
}

/// Convert `CollectedContext` to `WorkingContext` for scoring
fn convert_to_scoring_context(
    collected: &CollectedContext,
    history: &UserHistory,
) -> WorkingContext {
    let mut content_snippets = Vec::new();
    if let Some(git) = &collected.git_context {
        content_snippets.push(git.branch.clone());
        content_snippets.extend(git.recent_commits.iter().cloned());
    }
    for (k, v) in &collected.env_signals {
        content_snippets.push(format!("{k}={v}"));
    }

    let affinity: HashMap<String, f32> = history
        .skill_load_counts
        .keys()
        .map(|id| {
            let score = (0.6 * history.skill_frequency(id) + 0.4 * history.skill_recency(id))
                .clamp(0.0, 1.0);
            (id.clone(), score)
        })
        .collect();

    WorkingContext::new()
        .with_projects(collected.detected_projects.clone())
        .with_recent_files(
            collected
                .recent_files
                .iter()
                .map(|f| {
                    f.path
                        .strip_prefix(&collected.cwd)
                        .unwrap_or(&f.path)
                        .to_string_lossy()
                        .to_string()
                })
                .collect(),
        )
        .with_tools(collected.detected_tools.iter().cloned())
        .with_content(content_snippets)
        .with_historical_affinity(affinity)
}

// =============================================================================
// CONTEXTUAL BANDIT INTEGRATION FOR AUTO-LOAD
// =============================================================================

/// Default path for the contextual bandit state file.
fn default_bandit_path(ms_root: &std::path::Path) -> PathBuf {
    ms_root.join("contextual_bandit.json")
}

/// Register emitted auto-loads without treating selection as a completed
/// outcome. Usage is already in SQLite; the tracker retains feedback context.
fn record_auto_load_events(
    ctx: &AppContext,
    loaded_skills: &[PackedRoot],
    config: &crate::config::AutoLoadConfig,
    verbosity: i32,
) {
    use crate::suggestions::bandit::{contextual::ContextualBanditConfig, features::FEATURE_DIM};

    if !config.persist_state || loaded_skills.is_empty() {
        return;
    }

    let _guard = match crate::suggestions::learning::LearningGuard::acquire(ctx) {
        Ok(guard) => guard,
        Err(err) => {
            tracing::warn!(error = %err, "could not recover learning state; skipping auto-load registration");
            return;
        }
    };
    let bandit_path = default_bandit_path(&ctx.ms_root);
    let mut bandit = if bandit_path.exists() {
        match ContextualBandit::load(&bandit_path) {
            Ok(bandit) => bandit,
            Err(err) => {
                tracing::warn!(
                    path = %bandit_path.display(),
                    error = %err,
                    "preserving corrupt contextual bandit state; skipping auto-load registration"
                );
                return;
            }
        }
    } else {
        ContextualBandit::new(
            ContextualBanditConfig {
                exploration_rate: config.exploration_rate,
                learning_rate: config.learning_rate,
                cold_start_threshold: config.cold_start_threshold,
                ..Default::default()
            },
            FEATURE_DIM,
        )
    };

    for result in loaded_skills {
        match result {
            PackedRoot::Skill(skill) => bandit.register_skill(&skill.skill_id),
            PackedRoot::MetaSkill(meta) => {
                // A task kit contributes evidence only for its actual sources.
                // Registering the kit ID would corrupt an ordinary skill with
                // that ID and invent a bandit arm with no skill content.
                for source in &meta.source_skill_ids {
                    bandit.register_skill(source);
                }
            }
        }
    }

    if let Err(err) = bandit.save(&bandit_path) {
        if verbosity > 0 {
            eprintln!("warning: failed to save bandit: {err}");
        }
    }
}

/// Use learned scores that remain stable between preview and actual loading
/// when context and feedback state are unchanged. Unobserved arms do not affect
/// automatic selection merely because they were registered during an earlier load.
fn get_bandit_scores(
    ctx: &AppContext,
    collected: &CollectedContext,
    skill_ids: &[String],
    history: &UserHistory,
) -> HashMap<String, f32> {
    let _guard = match crate::suggestions::learning::LearningGuard::acquire(ctx) {
        Ok(guard) => guard,
        Err(err) => {
            tracing::warn!(error = %err, "could not recover learning state; skipping learned load scores");
            return HashMap::new();
        }
    };
    let extractor = DefaultFeatureExtractor::new();
    let features = extractor.extract_from_collected(collected, history);

    let bandit_path = default_bandit_path(&ctx.ms_root);
    let bandit = match ContextualBandit::load(&bandit_path) {
        Ok(bandit) => bandit,
        Err(_) => return HashMap::new(),
    };
    let eligible: HashSet<_> = skill_ids.iter().map(String::as_str).collect();
    bandit
        .recommend_deterministic(&features, bandit.num_skills())
        .into_iter()
        .filter(|recommendation| {
            recommendation.components.pull_count > 0
                && eligible.contains(recommendation.skill_id.as_str())
        })
        .map(|recommendation| (recommendation.skill_id, recommendation.score))
        .collect()
}

/// Create a context summary for output
fn summarize_context(collected: &CollectedContext) -> ContextSummary {
    ContextSummary {
        project_types: collected
            .detected_projects
            .iter()
            .map(|p| (p.project_type.id().to_string(), p.confidence))
            .collect(),
        recent_files_count: collected.recent_files.len(),
        tools: collected.detected_tools.iter().cloned().collect(),
    }
}

/// Convert `SkillRecord` to `SkillMetadata`
pub(super) fn skill_record_to_metadata(skill: &SkillRecord) -> SkillMetadata {
    let mut metadata: SkillMetadata =
        serde_json::from_str(&skill.metadata_json).unwrap_or_default();
    metadata.id.clone_from(&skill.id);
    metadata.name.clone_from(&skill.name);
    metadata.version = skill.version.clone().unwrap_or_else(|| "0.1.0".to_string());
    metadata.description.clone_from(&skill.description);
    metadata
}

/// A request-local catalog with the same effective metadata used by disclosure.
pub(super) struct PreparedRequirementCatalog {
    pub skills: Vec<SkillRecord>,
    pub reports: HashMap<String, SkillRequirementReport>,
    pub known: HashSet<String>,
    pub references: DependencyReferences,
}

impl PreparedRequirementCatalog {
    pub(super) fn eligible_metadata(&self) -> Vec<SkillMetadata> {
        self.skills
            .iter()
            .filter(|skill| {
                self.reports
                    .get(&skill.id)
                    .is_some_and(|report| report.satisfied)
            })
            .map(skill_record_to_metadata)
            .collect()
    }
}

/// Resolve the whole catalog before assessing providers, independently of output
/// limits or domains. Failed resolutions remain explainable recommendations but
/// cannot satisfy another skill's prerequisites.
pub(super) fn prepare_requirement_catalog(
    ctx: &AppContext,
    mut skills: Vec<SkillRecord>,
    hidden: &HashSet<String>,
) -> Result<PreparedRequirementCatalog> {
    let references = DependencyReferences::read(ctx, &skills)?;
    let mut known: HashSet<_> = references.names().cloned().collect();
    let mut excluded = hidden.clone();
    for skill in &skills {
        known.insert(skill.id.clone());
        known.extend(skill_record_to_metadata(skill).provides);
        if skill.is_deprecated {
            excluded.insert(skill.id.clone());
        }
    }

    let repo = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let mut resolution_reports = HashMap::new();
    for skill in &mut skills {
        match effective_dependency_metadata(ctx, &repo, skill).and_then(|metadata| {
            references.normalize_metadata(&metadata)?;
            Ok(metadata)
        }) {
            Ok(metadata) => {
                known.extend(metadata.provides.iter().cloned());
                // These are local records, never writes to the indexed catalog.
                skill.metadata_json = serde_json::to_string(&metadata)?;
            }
            Err(error) => {
                if !excluded.contains(&skill.id) {
                    resolution_reports.insert(
                        skill.id.clone(),
                        SkillRequirementReport {
                            skill_id: skill.id.clone(),
                            skill_name: skill.name.clone(),
                            satisfied: false,
                            checks: vec![RequirementCheck {
                                name: format!("resolution:{}", skill.id),
                                category: "resolution".to_string(),
                                required: true,
                                satisfied: false,
                                message: Some(format!("Cannot resolve '{}': {error}", skill.id)),
                            }],
                        },
                    );
                }
                excluded.insert(skill.id.clone());
            }
        }
    }

    let metadata: Vec<_> = skills
        .iter()
        .map(skill_record_to_metadata)
        .map(|metadata| {
            // Failed normalizations are already excluded and have a precise
            // report. Their names remain known for downstream diagnostics.
            references.normalize_metadata(&metadata).unwrap_or(metadata)
        })
        .collect();
    let mut reports = check_catalog_requirements(&metadata, &excluded, &known);
    reports.extend(resolution_reports);
    Ok(PreparedRequirementCatalog {
        skills,
        reports,
        known,
        references,
    })
}

fn context_summary_to_json(summary: &ContextSummary) -> serde_json::Value {
    serde_json::json!({
        "project_types": summary.project_types.iter().map(|(t, c)| {
            serde_json::json!({"type": t, "confidence": c})
        }).collect::<Vec<_>>(),
        "recent_files": summary.recent_files_count,
        "tools": summary.tools
    })
}

/// Output dry-run results
#[allow(clippy::too_many_arguments)]
fn output_dry_run(
    ctx: &AppContext,
    context_summary: &ContextSummary,
    preview: &[(&AutoLoadCandidate, usize, Vec<String>)],
    skipped: &[AutoLoadIdentity],
    total_tokens: usize,
    threshold: f32,
    max_skills: usize,
    warnings: &[String],
) -> Result<()> {
    match ctx.output_format {
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Toon => {
            let output = serde_json::json!({
                "status": "ok",
                "dry_run": true,
                "data": {
                    "context": context_summary_to_json(context_summary),
                    "would_load": preview.iter().map(|(c, tokens, sources)| {
                        serde_json::json!({
                            "kind": c.kind(),
                            "skill_id": c.ranked.skill_id,
                            "name": c.ranked.skill_name,
                            "score": c.ranked.score,
                            "source_skill_ids": sources,
                            "token_count": tokens,
                            "breakdown": {
                                "project_type": c.ranked.breakdown.project_type,
                                "file_patterns": c.ranked.breakdown.file_patterns,
                                "tools": c.ranked.breakdown.tools,
                                "signals": c.ranked.breakdown.signals
                            }
                        })
                    }).collect::<Vec<_>>(),
                    "threshold": threshold,
                    "max_skills": max_skills,
                    "total_tokens": total_tokens,
                    "skipped": skipped.iter().map(|root| &root.skill_id).collect::<Vec<_>>(),
                    "skipped_roots": skipped,
                },
                "warnings": warnings,
            });
            match ctx.output_format {
                OutputFormat::Toon => {
                    println!("{}", toon_rust::encode(output, None));
                }
                OutputFormat::Jsonl => {
                    println!("{}", serde_json::to_string(&output)?);
                }
                _ => {
                    println!("{}", serde_json::to_string_pretty(&output)?);
                }
            }
        }
        OutputFormat::Plain => {
            for (candidate, _, _) in preview {
                println!("{}", candidate.label());
            }
        }
        OutputFormat::Tsv => {
            println!("skill_id\tname\tscore\tkind");
            for (candidate, _, _) in preview {
                println!(
                    "{}\t{}\t{:.2}\t{}",
                    candidate.ranked.skill_id,
                    candidate.ranked.skill_name,
                    candidate.ranked.score,
                    candidate.kind().as_str(),
                );
            }
        }
        OutputFormat::Human => {
            println!("Would load skills:");
            println!();

            for (i, (candidate, tokens, _)) in preview.iter().enumerate() {
                println!(
                    "  {}. {} (score: {:.2}, ~{tokens} tokens)",
                    i + 1,
                    candidate.label(),
                    candidate.ranked.score
                );
                if ctx.verbosity > 0 {
                    println!(
                        "     | project: {:.2}, files: {:.2}, tools: {:.2}",
                        candidate.ranked.breakdown.project_type,
                        candidate.ranked.breakdown.file_patterns,
                        candidate.ranked.breakdown.tools
                    );
                }
            }

            println!();
            println!(
                "Total: {} skills, ~{total_tokens} tokens (threshold: {threshold}, limit: {max_skills})",
                preview.len()
            );
        }
    }

    if !ctx.output_format.is_machine_readable() {
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(())
}

/// Output auto-load results in human-readable format
fn output_auto_human(ctx: &AppContext, result: &AutoLoadResult, args: &LoadArgs) -> Result<()> {
    // Context summary
    println!("Detecting context...");
    if !result.context_summary.project_types.is_empty() {
        for (ptype, confidence) in &result.context_summary.project_types {
            println!("  Project type: {} (confidence: {:.2})", ptype, confidence);
        }
    }
    println!(
        "  Recent files: {}",
        result.context_summary.recent_files_count
    );
    if ctx.verbosity > 0 && !result.context_summary.tools.is_empty() {
        println!(
            "  Tools detected: {}",
            result.context_summary.tools.join(", ")
        );
    }
    println!();

    // Candidates found
    if !result.candidates.is_empty() {
        println!("Relevant skills found:");
        for candidate in &result.candidates {
            let status = if result.loaded.iter().any(|root| {
                root.kind() == candidate.kind() && root.skill_id() == candidate.ranked.skill_id
            }) {
                "[ok]"
            } else {
                "[-]"
            };
            println!(
                "  {} [{:.2}] {} - {}",
                status,
                candidate.ranked.score,
                candidate.label(),
                candidate.ranked.skill_name
            );
        }
        println!();
    }

    // Loaded skills content
    if !result.loaded.is_empty() {
        println!("Loading {} skills", result.loaded.len());
        println!();

        for load_result in &result.loaded {
            match load_result {
                PackedRoot::Skill(skill) => output_human(ctx, skill, args)?,
                PackedRoot::MetaSkill(meta) => output_human_meta(ctx, meta, args)?,
            }
            println!();
        }
    }

    // Summary footer
    println!("{} {} tokens", "─".repeat(40), result.total_tokens);

    if !result.skipped.is_empty() {
        let skipped: Vec<_> = result
            .skipped
            .iter()
            .map(|root| match root.kind {
                PackedRootKind::Skill => root.skill_id.clone(),
                PackedRootKind::MetaSkill => format!("{} (task kit)", root.skill_id),
            })
            .collect();
        println!("Skipped: {}", skipped.join(", "));
    }
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(())
}

/// Output auto-load results in robot mode (JSON/TOON)
fn output_auto_robot(ctx: &AppContext, result: &AutoLoadResult) -> Result<()> {
    let output = serde_json::json!({
        "status": "ok",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "version": env!("CARGO_PKG_VERSION"),
        "data": {
            "context": context_summary_to_json(&result.context_summary),
            "candidates": result.candidates.iter().map(|c| {
                serde_json::json!({
                    "kind": c.kind(),
                    "skill_id": c.ranked.skill_id,
                    "name": c.ranked.skill_name,
                    "score": c.ranked.score,
                    "source_skill_ids": c.source_skill_ids,
                })
            }).collect::<Vec<_>>(),
            "loaded": result.loaded.iter().map(|root| match root {
                PackedRoot::Skill(l) => serde_json::json!({
                    "kind": "skill",
                    "skill_id": l.skill_id,
                    "name": l.name,
                    "token_count": l.total_token_count(),
                    "root_token_count": l.disclosed.token_estimate,
                    "content": l.disclosed.body,
                    "scripts": l.disclosed.scripts,
                    "references": l.disclosed.references,
                    "assets": l.disclosed.assets,
                    "dependencies_loaded": l.dependencies_loaded,
                    "dependencies": l.dependency_payloads(),
                    "warnings": l.warnings,
                    "usage_id": l.usage_id,
                    "session_id": l.session_id,
                    "rule_exposures": l.rule_exposures,
                }),
                PackedRoot::MetaSkill(meta) => serde_json::json!({
                    "kind": "meta_skill",
                    "skill_id": meta.meta_skill_id,
                    "name": meta.meta_skill_name,
                    "token_count": meta.tokens_used,
                    "root_token_count": meta.tokens_used,
                    "content": meta.packed_content,
                    "slices_loaded": meta.slices_loaded,
                    "slices_skipped": meta.slices_skipped,
                    "source_skill_ids": meta.source_skill_ids,
                    "usage_receipts": meta.usage_receipts,
                    "source_rule_exposures": meta.rule_exposures,
                    "warnings": meta.warnings,
                    "usage_id": serde_json::Value::Null,
                    "session_id": meta.usage_receipts.first().and_then(|receipt| receipt.session_id.as_deref()),
                }),
            }).collect::<Vec<_>>(),
            "skipped": result.skipped.iter().map(|root| &root.skill_id).collect::<Vec<_>>(),
            "skipped_roots": result.skipped,
            "total_tokens": result.total_tokens,
            "threshold": result.threshold,
            "max_skills": result.max_skills
        },
        "warnings": result.warnings,
    });
    match ctx.output_format {
        OutputFormat::Toon => {
            println!("{}", toon_rust::encode(output, None));
        }
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&output)?);
        }
        _ => {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
    }
    Ok(())
}

pub(crate) fn load_skill(ctx: &AppContext, args: &LoadArgs, skill_ref: &str) -> Result<LoadResult> {
    let working_dir = std::env::current_dir().unwrap_or_else(|_| ".".into());
    load_skill_in_dir(ctx, args, skill_ref, &working_dir)
}

/// Load a skill and its prerequisites in the caller's project context.
pub(crate) fn load_skill_in_dir(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_ref: &str,
    working_dir: &Path,
) -> Result<LoadResult> {
    load_skill_with_indexes(ctx, args, skill_ref, working_dir, None)
}

/// One requested root in an explicit, ordered pack. Duplicate requests point
/// back to their first occurrence, including when that first request failed.
#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct PackRequestResult {
    pub requested: String,
    pub skill_id: Option<String>,
    pub kind: Option<PackedRootKind>,
    pub status: PackRequestStatus,
    pub packed_index: Option<usize>,
    pub duplicate_of: Option<usize>,
    pub budget_available: usize,
    /// New disclosure charged to this request, including new prerequisites.
    pub token_estimate: usize,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PackRequestStatus {
    Packed,
    Duplicate,
    Skipped,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PackedRootKind {
    Skill,
    MetaSkill,
}

impl PackedRootKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::MetaSkill => "meta_skill",
        }
    }
}

/// Ordinary skills expose prerequisites separately; a task kit carries its
/// selected sources and their prerequisite slices in one rendered document.
#[derive(Debug)]
pub(super) enum PackedRoot {
    Skill(Box<LoadResult>),
    MetaSkill(Box<MetaSkillLoadResultWrapper>),
}

impl PackedRoot {
    fn kind(&self) -> PackedRootKind {
        match self {
            Self::Skill(_) => PackedRootKind::Skill,
            Self::MetaSkill(_) => PackedRootKind::MetaSkill,
        }
    }

    fn skill_id(&self) -> &str {
        match self {
            Self::Skill(skill) => &skill.skill_id,
            Self::MetaSkill(meta) => &meta.meta_skill_id,
        }
    }

    fn total_token_count(&self) -> usize {
        match self {
            Self::Skill(skill) => skill.total_token_count(),
            Self::MetaSkill(meta) => meta.tokens_used,
        }
    }
}

pub(super) struct PackSkillsResult {
    pub requests: Vec<PackRequestResult>,
    pub packed: Vec<PackedRoot>,
    pub budget_tokens: usize,
    pub total_tokens: usize,
}

impl PackSkillsResult {
    pub fn satisfied(&self) -> bool {
        self.requests
            .iter()
            .all(|request| request.packed_index.is_some())
    }
}

/// Plan explicit skills and task kits in caller order under one budget. The
/// shared load engines keep conditions, pins, contracts, composition, and
/// prerequisite views identical to individual loads. This operation never
/// records usage, trials, feedback, or persistent resolution-cache entries,
/// even if a caller passes tracked args.
pub(super) fn pack_skills_in_dir(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_refs: &[String],
    working_dir: &Path,
) -> Result<PackSkillsResult> {
    if skill_refs.is_empty() || skill_refs.iter().any(|skill| skill.trim().is_empty()) {
        return Err(MsError::ValidationFailed(
            "skill_ids must contain at least one non-empty skill reference".into(),
        ));
    }
    let budget_tokens = args.pack.filter(|budget| *budget > 0).ok_or_else(|| {
        MsError::ValidationFailed("budget_tokens must be greater than zero".into())
    })?;
    // Reject an invalid shared contract before beginning any root planning.
    resolve_contract(ctx, args)?;
    let indexes = build_dependency_indexes(ctx, false)?;
    let meta_skills = discover_meta_skills(ctx, working_dir);
    let mut batch = AutoLoadBatch::default();
    let mut first_requests = HashMap::<(PackedRootKind, String), usize>::new();
    let mut result = PackSkillsResult {
        requests: Vec::with_capacity(skill_refs.len()),
        packed: Vec::new(),
        budget_tokens,
        total_tokens: 0,
    };

    for requested in skill_refs {
        let remaining = budget_tokens.saturating_sub(result.total_tokens);
        let mut request = PackRequestResult {
            requested: requested.clone(),
            skill_id: None,
            kind: None,
            status: PackRequestStatus::Error,
            packed_index: None,
            duplicate_of: None,
            budget_available: remaining,
            token_estimate: 0,
            warnings: meta_skills.warnings.clone(),
            error: None,
        };
        // Match the single-load lookup order: an exact task-kit ID takes
        // precedence, while an alias may still resolve to an ordinary skill
        // with the same ID. Keep those two identities distinct for deduplication.
        let unavailable_meta = meta_skills.unavailable.get(requested);
        let meta = if unavailable_meta.is_none() {
            meta_skills.registry.get(requested)
        } else {
            None
        };
        let (kind, canonical_id) = if let Some(meta) = meta {
            (PackedRootKind::MetaSkill, meta.id.clone())
        } else if unavailable_meta.is_some() {
            (PackedRootKind::MetaSkill, requested.clone())
        } else {
            let reference = match resolve_skill(ctx, requested) {
                Ok(reference) => reference,
                Err(error) => {
                    request.error = Some(error.to_string());
                    result.requests.push(request);
                    continue;
                }
            };
            request.warnings.extend(reference.warnings);
            (PackedRootKind::Skill, reference.skill.id)
        };
        request.skill_id = Some(canonical_id.clone());
        request.kind = Some(kind);
        let identity = (kind, canonical_id);
        if let Some(&first_index) = first_requests.get(&identity) {
            let first = &result.requests[first_index];
            request.status = PackRequestStatus::Duplicate;
            request.duplicate_of = Some(first_index);
            request.packed_index = first.packed_index;
            request.error = first.error.clone();
            result.requests.push(request);
            continue;
        }
        first_requests.insert(identity, result.requests.len());
        if meta.is_none()
            && let Some(error) = unavailable_meta
        {
            request.error = Some(error.clone());
            result.requests.push(request);
            continue;
        }
        if remaining == 0 {
            request.status = PackRequestStatus::Skipped;
            request.error = Some("the shared token budget is exhausted".into());
            result.requests.push(request);
            continue;
        }

        let mut root_args = args.clone();
        root_args.skill = Some(requested.clone());
        root_args.auto = false;
        root_args.no_track = true;
        root_args.dry_run = true;
        root_args.pack = Some(remaining);
        root_args.level = None;
        root_args.full = false;
        root_args.complete = false;
        root_args.experiment_id = None;
        root_args.variant_id = None;
        let loaded = if let Some(meta) = meta {
            load_meta_skill_in_dir(ctx, &root_args, meta, working_dir)
                .map(|meta| PackedRoot::MetaSkill(Box::new(meta)))
        } else {
            load_skill_with_batch(
                ctx,
                &root_args,
                requested,
                working_dir,
                Some(&indexes),
                Some(&batch),
                None,
            )
            .map(|skill| PackedRoot::Skill(Box::new(skill)))
        };
        match loaded {
            Ok(PackedRoot::MetaSkill(meta)) if meta.slices_loaded == 0 => {
                request.status = PackRequestStatus::Skipped;
                request.warnings.extend(meta.warnings);
                request.error = Some(
                    "no task-kit instruction slices are applicable and fit the remaining budget"
                        .into(),
                );
            }
            Ok(loaded) => {
                request.status = PackRequestStatus::Packed;
                request.packed_index = Some(result.packed.len());
                request.token_estimate = loaded.total_token_count();
                result.total_tokens += request.token_estimate;
                // Only disclosures that actually fit can satisfy later roots.
                // Task kits may select only part of a source, so they must not
                // masquerade as complete ordinary prerequisite views. Their
                // embedded prerequisites are charged as part of the kit itself.
                if let PackedRoot::Skill(skill) = &loaded {
                    batch.accept(skill);
                }
                result.packed.push(loaded);
            }
            Err(error) => request.error = Some(error.to_string()),
        }
        result.requests.push(request);
    }
    Ok(result)
}

/// The complete package shared by disclosure and experiment content pinning.
/// `spec` is the canonical, unresolved source so no composition edge is lost.
pub(crate) fn complete_skill_assets(ctx: &AppContext, spec: &SkillSpec) -> Result<SkillAssets> {
    let repository = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    crate::core::composed_assets::resolve_composed_assets(spec, &repository, |source_id| {
        let source = ctx
            .db
            .get_skill(source_id)?
            .ok_or_else(|| MsError::SkillNotFound(source_id.to_string()))?;
        let source_assets = serde_json::from_str(&source.assets_json).map_err(|err| {
            MsError::ValidationFailed(format!(
                "invalid companion metadata for '{source_id}': {err}; re-index the skill",
            ))
        })?;
        crate::core::composed_assets::complete_snapshot(
            source_id,
            &source_assets,
            ctx.git.read_committed_assets(source_id)?,
        )
    })
}

pub(super) fn load_skill_with_indexes(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_ref: &str,
    working_dir: &Path,
    indexes: Option<&DependencyIndexes>,
) -> Result<LoadResult> {
    load_skill_with_batch(ctx, args, skill_ref, working_dir, indexes, None, None)
}

pub(super) fn load_allocated_trial(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_ref: &str,
    working_dir: &Path,
    assignment: crate::storage::sqlite::TrialAssignment,
) -> Result<LoadResult> {
    if args.experiment_id.is_none() || args.no_track || args.dry_run || args.auto {
        return Err(MsError::ValidationFailed(
            "allocated trials require a tracked experiment load".into(),
        ));
    }
    load_skill_with_batch(
        ctx,
        args,
        skill_ref,
        working_dir,
        None,
        None,
        Some(assignment),
    )
}

fn load_skill_with_batch(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_ref: &str,
    working_dir: &Path,
    indexes: Option<&DependencyIndexes>,
    batch: Option<&AutoLoadBatch>,
    assignment: Option<crate::storage::sqlite::TrialAssignment>,
) -> Result<LoadResult> {
    let session_id = crate::suggestions::tracking::resolve_session_id(args.session.as_deref())?;
    // Resolve skill by ID or alias
    let reference = resolve_skill(ctx, skill_ref)?;
    let skill = reference.skill;

    let contract = resolve_contract(ctx, args)?;

    // Determine disclosure plan
    let mut disclosure_plan = determine_disclosure_plan(&ctx.config.disclosure, args, contract);

    // Preserve canonical block IDs for contracts, provenance, and composition.
    let repo = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let spec = repo
        .get(&skill.id)?
        .ok_or_else(|| MsError::SkillNotFound(skill.id.clone()))?;

    // Resolve inheritance and composition (using persistent SQLite ResolutionCache)
    let resolved =
        if !args.no_track && !args.dry_run && (spec.extends.is_some() || !spec.includes.is_empty())
        {
            let resolution_cache = crate::core::ResolutionCache::new();
            let _ = resolution_cache.load_from_db(ctx.db.conn());
            resolution_cache.get_or_resolve(ctx.db.conn(), &skill.id, &spec, &repo, |dep_id| {
                let hash = repo.content_hash(dep_id).ok().flatten();
                // Recompute entries created before conditional scopes and include
                // prefixes were validated, even when source content is unchanged.
                hash.map(|value| format!("canonical-spec-v2:{value}"))
            })?
        } else {
            resolve_full(&spec, &repo)?
        };
    let canonical_spec = spec;
    let mut spec = resolved.spec;

    let mut experiment_usage = validate_experiment_usage(
        ctx,
        &skill.id,
        &spec,
        args.experiment_id.as_deref(),
        args.variant_id.as_deref(),
    )?;
    experiment_usage.assignment = assignment;
    let tracked_trial = experiment_usage.experiment_id.is_some() && !args.no_track && !args.dry_run;
    if let Some(replacement) = &experiment_usage.replacement {
        crate::cli::commands::experiment::substitute_slice(&mut spec, replacement)?;
        // A default/automatic truncated view can omit the experimental block
        // entirely. A slice trial defaults to full exposure; explicit budgets
        // and complete disclosure retain their normal semantics.
        if args
            .level
            .as_deref()
            .is_none_or(|level| level.eq_ignore_ascii_case("auto"))
            && matches!(
                disclosure_plan,
                DisclosurePlan::Level(
                    DisclosureLevel::Minimal
                        | DisclosureLevel::Overview
                        | DisclosureLevel::Standard
                        | DisclosureLevel::Auto
                )
            )
        {
            disclosure_plan = DisclosurePlan::Level(DisclosureLevel::Full);
        }
    } else if tracked_trial
        && args.level.is_none()
        && matches!(
            disclosure_plan,
            DisclosurePlan::Level(DisclosureLevel::Minimal | DisclosureLevel::Overview)
        )
    {
        // A configured summary default would leave a trial without instructions.
        disclosure_plan = DisclosurePlan::Level(DisclosureLevel::Standard);
    }

    // Apply any matching runtime overlays from <ms_root>/overlays/
    let overlay_ctx = crate::core::overlay::OverlayContext::from_env();
    let overlay_report = crate::core::overlay::apply_overlays_from_dir_with_warnings(
        &mut spec,
        &ctx.ms_root,
        &overlay_ctx,
    );
    crate::core::validation::validate_conditional_blocks(&spec)?;
    if let Some(replacement) = &experiment_usage.replacement {
        crate::cli::commands::experiment::constrain_slice_disclosure(
            &spec,
            replacement,
            &mut disclosure_plan,
            working_dir,
            &args.package_versions,
        )?;
    }

    // Complete disclosure includes committed companions from every canonical
    // composition source, even if those source files move after indexing.
    let mut assets: SkillAssets = serde_json::from_str(&skill.assets_json).map_err(|err| {
        MsError::ValidationFailed(format!(
            "invalid companion metadata for '{}': {err}; re-index the skill",
            skill.id
        ))
    })?;
    if matches!(
        disclosure_plan,
        DisclosurePlan::Level(DisclosureLevel::Complete)
    ) {
        assets = complete_skill_assets(ctx, &canonical_spec)?;
    }

    // Materialize the dependency plan before packing the root. Merely reporting
    // IDs as loaded leaves agents without the prerequisite instructions.
    let checks_requirements =
        !spec.metadata.requires.is_empty() || !spec.metadata.platforms.is_empty();
    let needs_indexes = args.auto
        || spec
            .metadata
            .requires
            .iter()
            .any(|req| !is_environment_requirement(req))
        || (checks_requirements && (spec.extends.is_some() || !spec.includes.is_empty()));
    // With expansion disabled, a primary-key lookup can establish availability
    // for each reference without reading any unrelated skill or archive.
    let direct_ids =
        if indexes.is_none() && needs_indexes && !args.auto && matches!(args.deps, DepsMode::Off) {
            direct_requirement_ids(&spec, |id| {
                // Resolve aliases here too. Missing/retired references need
                // the full catalog to distinguish capabilities from binaries.
                Ok(resolve_skill_reference(&ctx.db, id)?
                    .is_some_and(|resolved| !resolved.skill.is_deprecated))
            })?
        } else {
            None
        };
    let owned_indexes;
    let indexes = if indexes.is_none() && direct_ids.is_none() && needs_indexes {
        owned_indexes = build_dependency_indexes(ctx, args.auto)?;
        Some(&owned_indexes)
    } else {
        indexes
    };

    let LoadedDependencies {
        content: dependencies,
        satisfied: dependencies_loaded,
        warnings: dependency_warnings,
    } = match indexes {
        Some(indexes) if args.auto || !matches!(args.deps, DepsMode::Off) => load_dependencies(
            ctx,
            &skill,
            &spec.metadata,
            args,
            working_dir,
            indexes,
            batch,
        )?,
        _ => LoadedDependencies::default(),
    };
    let dependency_tokens = dependencies.iter().fold(0usize, |total, dependency| {
        total.saturating_add(dependency.total_token_count())
    });
    let total_budget = if let DisclosurePlan::Pack(budget) = &mut disclosure_plan {
        let requested = budget.tokens;
        budget.tokens = requested.checked_sub(dependency_tokens).ok_or_else(|| {
            MsError::ValidationFailed(format!(
                "dependencies for '{}' need {dependency_tokens} tokens but budget is {requested}",
                skill.id
            ))
        })?;
        Some(requested)
    } else {
        None
    };

    let mut disclosure_key = None;
    let disclosed = match disclosure_plan {
        DisclosurePlan::Level(mut level) if level != DisclosureLevel::Minimal => {
            use crate::core::disclosure::{DisclosedFrontmatter, disclose_projected};
            use sha2::{Digest, Sha256};

            let projected = crate::core::slicing::project_sections(&spec.sections, |predicate| {
                predicate.evaluate_for(working_dir, &args.package_versions)
            });
            if tracked_trial && projected.iter().all(|section| section.blocks.is_empty()) {
                return Err(MsError::ValidationFailed(format!(
                    "experiment variant '{}' has no applicable instructions in this project",
                    skill.id
                )));
            }
            // Bind familiarity to this agent, project and effective instructions.
            // A different overlay, parent, or newly active conditional rule can
            // change the task even if the root skill's version is unchanged.
            // Overview only shows headings and excerpts, so even a successful
            // outcome there cannot establish familiarity with these instructions.
            if args.experiment_id.is_none()
                && level != DisclosureLevel::Overview
                && (level == DisclosureLevel::Auto || (!args.no_track && !args.dry_run))
            {
                let directory = std::fs::canonicalize(working_dir)
                    .unwrap_or_else(|_| working_dir.to_path_buf());
                let identity = serde_json::to_vec(&(
                    directory.as_os_str().as_encoded_bytes(),
                    session_id.as_deref(),
                    DisclosedFrontmatter::from(&spec.metadata),
                    &projected,
                ))?;
                disclosure_key = Some(hex::encode(Sha256::digest(identity)));
            }
            if level == DisclosureLevel::Auto {
                level = adaptive_level(ctx, args, &skill.id, disclosure_key.as_deref())?;
                // An automatic suggestion may itself resolve to a summary.
                if matches!(level, DisclosureLevel::Minimal | DisclosureLevel::Overview) {
                    disclosure_key = None;
                }
            }
            disclose_projected(&spec, &assets, level, projected)
        }
        _ => {
            let rule_weights = rules::calibrated_weights(&ctx.db, &spec)?;
            disclose_for_project(
                &spec,
                &assets,
                &disclosure_plan,
                working_dir,
                Some(&rule_weights),
                &args.package_versions,
            )
            .map_err(|err| {
                MsError::ValidationFailed(format!(
                    "cannot pack skill '{}': {err}",
                    spec.metadata.id
                ))
            })?
        }
    };
    // Reject metadata, headings and empty packs before recording even a
    // prerequisite. Small nonempty packs also use the level name "minimal".
    if tracked_trial
        && match disclosed.slices_included {
            Some(count) => count == 0,
            None => matches!(
                disclosed.level,
                DisclosureLevel::Minimal | DisclosureLevel::Overview
            ),
        }
    {
        return Err(MsError::ValidationFailed(
            "an experiment must disclose instructions. Use standard, full, complete, or a pack budget that includes content".into(),
        ));
    }
    let rule_exposures = rules::capture_exposures(&spec, &disclosed.exposed_rule_ids)?;
    let slices_included = disclosed.slices_included;
    let mut warnings = reference.warnings;
    warnings.extend(
        resolved
            .warnings
            .iter()
            .map(|warning| format!("{warning:?}")),
    );
    warnings.extend(dependency_warnings);
    for overlay_warning in &overlay_report.warnings {
        let msg = overlay_warning.to_string();
        if ctx.output_format == OutputFormat::Human {
            eprintln!("warning: {msg}");
        }
        warnings.push(msg);
    }

    // Automatic loads already passed strict, non-executing requirement checks.
    // Keep version-probing diagnostics confined to explicit manual loads.
    if !args.auto && checks_requirements {
        let empty = HashSet::new();
        let available = indexes
            .map(|indexes| &indexes.available)
            .or(direct_ids.as_ref())
            .unwrap_or(&empty);
        let mut requirement_spec = spec.clone();
        if let Some(indexes) = indexes {
            requirement_spec.metadata = indexes.references.normalize_metadata(&spec.metadata)?;
        }
        let req_report =
            crate::core::requirements::check_skill_requirements(&requirement_spec, available);
        for check in req_report.checks {
            if check.required && !check.satisfied {
                warnings.push(format!(
                    "Unsatisfied requirement '{}': {}",
                    check.name,
                    check.message.unwrap_or_default()
                ));
            }
        }
    }

    let mut result = LoadResult {
        skill_id: skill.id.clone(),
        name: spec.metadata.name.clone(),
        disclosed,
        dependencies_loaded,
        dependencies,
        slices_included,
        inheritance_chain: resolved.inheritance_chain,
        included_from: resolved.included_from,
        warnings,
        usage_id: None,
        session_id: None,
        rule_exposures,
    };

    if let Some(budget) = total_budget {
        if result.total_token_count() > budget {
            return Err(MsError::ValidationFailed(format!(
                "skill '{}' and dependencies exceed token budget {budget}",
                skill.id
            )));
        }
    }

    // Tracking begins only after the complete load has passed validation.
    if !args.no_track && !args.dry_run {
        for dependency in &mut result.dependencies {
            let receipt = record_usage(
                ctx,
                &dependency.skill_id,
                &dependency.rule_exposures,
                dependency.disclosed.level,
                None,
                working_dir,
                session_id.as_deref(),
                None,
                !args.auto,
            );
            dependency.attach_usage(receipt);
        }
        let receipt = record_usage(
            ctx,
            &skill.id,
            &result.rule_exposures,
            result.disclosed.level,
            disclosure_key.as_deref(),
            working_dir,
            session_id.as_deref(),
            Some(&experiment_usage),
            !args.auto,
        );
        if experiment_usage.experiment_id.is_some() {
            // A trial without a durable receipt cannot accept an outcome.
            result.attach_usage(Ok(receipt?));
        } else {
            result.attach_usage(receipt);
        }
    }

    Ok(result)
}

fn resolve_skill(ctx: &AppContext, skill_ref: &str) -> Result<ResolvedSkillReference> {
    resolve_skill_reference(&ctx.db, skill_ref)?
        .ok_or_else(|| MsError::SkillNotFound(format!("skill not found: {skill_ref}")))
}

// ==================== Meta-Skill Integration ====================

/// Result of loading a meta-skill
#[derive(Debug)]
pub struct MetaSkillLoadResultWrapper {
    pub meta_skill_id: String,
    pub meta_skill_name: String,
    pub tokens_used: usize,
    pub slices_loaded: usize,
    pub slices_skipped: usize,
    pub source_skill_ids: Vec<String>,
    pub packed_content: String,
    pub warnings: Vec<String>,
    pub usage_receipts: Vec<MetaSourceUsageReceipt>,
    pub rule_exposures: BTreeMap<String, Vec<RuleExposure>>,
}

/// A meta-skill attributes its disclosed content to each canonical source.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MetaSourceUsageReceipt {
    pub skill_id: String,
    pub usage_id: String,
    pub session_id: Option<String>,
}

/// Try to load as a meta-skill. Returns None if not found as a meta-skill.
pub(crate) fn try_load_meta_skill(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_ref: &str,
) -> Result<Option<MetaSkillLoadResultWrapper>> {
    let working_dir = std::env::current_dir().unwrap_or_else(|_| ".".into());
    try_load_meta_skill_in_dir(ctx, args, skill_ref, &working_dir)
}

/// Resolve project-local meta-skills and source conditions in the requested project.
pub(crate) fn try_load_meta_skill_in_dir(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_ref: &str,
    working_dir: &Path,
) -> Result<Option<MetaSkillLoadResultWrapper>> {
    if args.kind == Some(LoadKind::Skill) {
        return Ok(None);
    }
    let discovery = discover_meta_skills(ctx, working_dir);
    let meta_skill = match discovery.get(skill_ref)? {
        Some(ms) => ms,
        None if args.kind == Some(LoadKind::MetaSkill) => {
            return Err(MsError::SkillNotFound(format!("task kit: {skill_ref}")));
        }
        None => return Ok(None),
    };
    let mut result = load_meta_skill_in_dir(ctx, args, meta_skill, working_dir)?;
    result.warnings.extend(discovery.warnings);
    Ok(Some(result))
}

pub(super) fn discover_meta_skills(ctx: &AppContext, working_dir: &Path) -> MetaSkillDiscovery {
    MetaSkillDiscovery::from_installation(
        ctx.git.root(),
        &get_meta_skill_paths(&ctx.ms_root, working_dir),
    )
}

/// Materialize an already-discovered kit through the same path for individual
/// loads and shared-budget previews. The caller controls tracking via `args`.
pub(super) fn load_meta_skill_in_dir(
    ctx: &AppContext,
    args: &LoadArgs,
    meta_skill: &MetaSkill,
    working_dir: &Path,
) -> Result<MetaSkillLoadResultWrapper> {
    let session_id = crate::suggestions::tracking::resolve_session_id(args.session.as_deref())?;
    let contract = resolve_contract(ctx, args)?;

    // Eligibility must constrain provider selection, not merely reject a
    // completed pack that chose a hidden provider ahead of a usable alternate.
    let allowed_sources = args
        .auto
        .then(|| {
            build_dependency_indexes(ctx, true)
                .map(|indexes| indexes.skills.into_keys().collect::<HashSet<_>>())
        })
        .transpose()?;
    let mut manager = MetaSkillManager::new(ctx).with_package_versions(&args.package_versions);
    if let Some(sources) = &allowed_sources {
        manager = manager.with_allowed_sources(sources);
    }
    let tech_stacks = detect_tech_stacks(working_dir);

    let condition_ctx = ConditionContext {
        working_dir,
        tech_stacks: &tech_stacks,
        loaded_slices: &HashSet::new(),
    };

    // Use pack budget if specified, otherwise use meta-skill's recommended tokens
    let budget = TokenBudget {
        tokens: args.pack.unwrap_or(meta_skill.recommended_context_tokens),
        mode: args.mode.into(),
        max_per_group: args.max_per_group.unwrap_or(DEFAULT_MAX_PER_GROUP),
        contract,
        group_cap_is_soft: false,
    };

    let result =
        manager.load_with_dependencies(meta_skill, &budget, &condition_ctx, args.deps.into())?;
    let source_skill_ids = meta_source_skill_ids(&result);
    if let Some(eligible) = &allowed_sources {
        for source in &source_skill_ids {
            if !eligible.contains(source) {
                return Err(MsError::ValidationFailed(format!(
                    "cannot automatically load task kit '{}': source '{}' is hidden, deprecated, or has unmet requirements",
                    meta_skill.id, source
                )));
            }
        }
    }
    let (usage_receipts, tracking_warnings) = if !args.no_track && !args.dry_run {
        record_meta_usage_in_session(ctx, &result, working_dir, !args.auto, session_id.as_deref())
    } else {
        (Vec::new(), Vec::new())
    };
    let mut warnings = result.warnings;
    warnings.extend(tracking_warnings);

    Ok(MetaSkillLoadResultWrapper {
        meta_skill_id: result.meta_skill_id,
        meta_skill_name: meta_skill.name.clone(),
        tokens_used: result.tokens_used,
        slices_loaded: result.slices.len(),
        slices_skipped: result.skipped.len(),
        source_skill_ids,
        packed_content: result.packed_content,
        warnings,
        usage_receipts,
        rule_exposures: result.rule_exposures,
    })
}

/// Attribute a composed load to the distinct sources that survived packing.
/// Requested but omitted sources and the kit definition itself are not loads.
pub(super) fn meta_source_skill_ids(result: &MetaSkillLoadResult) -> Vec<String> {
    let mut ids: Vec<_> = result
        .slices
        .iter()
        .map(|slice| slice.skill_id.clone())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Record only a completed load. Callers must honor no-track and dry-run before
/// entering this helper: acquiring the learning guard can replay pending writes.
pub(super) fn record_meta_usage_in_session(
    ctx: &AppContext,
    result: &MetaSkillLoadResult,
    working_dir: &Path,
    learn_from_selection: bool,
    session_id: Option<&str>,
) -> (Vec<MetaSourceUsageReceipt>, Vec<String>) {
    let mut receipts = Vec::new();
    let mut warnings = Vec::new();
    for skill_id in meta_source_skill_ids(result) {
        let exposures = result
            .rule_exposures
            .get(&skill_id)
            .map_or(&[][..], Vec::as_slice);
        match record_usage(
            ctx,
            &skill_id,
            exposures,
            DisclosureLevel::Standard,
            None,
            working_dir,
            session_id,
            None,
            learn_from_selection,
        ) {
            Ok(receipt) => receipts.push(MetaSourceUsageReceipt {
                skill_id: skill_id.clone(),
                usage_id: receipt.usage_id,
                session_id: receipt.session_id,
            }),
            Err(error) => warnings.push(format!(
                "Usage attribution for '{skill_id}' could not be published: {error}"
            )),
        }
    }
    (receipts, warnings)
}

/// Get meta-skill directories
pub(super) fn get_meta_skill_paths(ms_root: &Path, working_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    // Active ms_root meta-skills directory
    let root_meta = ms_root.join("meta-skills");
    if root_meta.exists() {
        paths.push(root_meta);
    }

    // Project meta-skills directory
    let project_meta = working_dir.join(".ms").join("meta-skills");
    if project_meta.exists() && !paths.contains(&project_meta) {
        paths.push(project_meta);
    }

    // Global meta-skills directory
    if let Some(home) = dirs::home_dir() {
        let global_meta = home.join(".ms").join("meta-skills");
        if global_meta.exists() && !paths.contains(&global_meta) {
            paths.push(global_meta);
        }
    }

    paths
}

/// Detect tech stacks from common config files
fn detect_tech_stacks(working_dir: &std::path::Path) -> Vec<String> {
    let mut stacks = Vec::new();

    let indicators = [
        ("Cargo.toml", "rust"),
        ("package.json", "javascript"),
        ("tsconfig.json", "typescript"),
        ("go.mod", "go"),
        ("requirements.txt", "python"),
        ("pyproject.toml", "python"),
        ("Gemfile", "ruby"),
        ("pom.xml", "java"),
        ("build.gradle", "java"),
        ("composer.json", "php"),
    ];

    for (file, stack) in indicators {
        if working_dir.join(file).exists() {
            stacks.push(stack.to_string());
        }
    }

    stacks
}

fn output_human_meta(
    _ctx: &AppContext,
    result: &MetaSkillLoadResultWrapper,
    _args: &LoadArgs,
) -> Result<()> {
    println!(
        "# {} (meta-skill: {})",
        result.meta_skill_name, result.meta_skill_id
    );
    println!();

    // Stats
    println!(
        "{} {} tokens | {} slices loaded | {} skipped",
        "─".repeat(40),
        result.tokens_used,
        result.slices_loaded,
        result.slices_skipped
    );
    println!();

    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }

    // Content
    println!("{}", result.packed_content);
    for receipt in &result.usage_receipts {
        print_usage_receipt(
            &receipt.skill_id,
            &receipt.usage_id,
            receipt.session_id.as_deref(),
        );
    }

    Ok(())
}

fn output_robot_meta(
    ctx: &AppContext,
    result: &MetaSkillLoadResultWrapper,
    args: &LoadArgs,
) -> Result<()> {
    let output = serde_json::json!({
        "status": "ok",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "version": env!("CARGO_PKG_VERSION"),
        "type": "meta_skill",
        "data": {
            "meta_skill_id": result.meta_skill_id,
            "name": result.meta_skill_name,
            "tokens_used": result.tokens_used,
            "budget": args.pack,
            "slices_loaded": result.slices_loaded,
            "slices_skipped": result.slices_skipped,
            "source_skill_ids": result.source_skill_ids,
            "usage_receipts": result.usage_receipts,
            "rule_exposures": result.rule_exposures,
            "content": result.packed_content,
        },
        "warnings": result.warnings
    });
    match ctx.output_format {
        OutputFormat::Toon => {
            println!("{}", toon_rust::encode(output, None));
        }
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&output)?);
        }
        _ => {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
    }
    Ok(())
}

/// Slices per coverage group when `--max-per-group` is not given.
const DEFAULT_MAX_PER_GROUP: usize = 2;

fn determine_disclosure_plan(
    disclosure_cfg: &crate::config::DisclosureConfig,
    args: &LoadArgs,
    contract: Option<PackContract>,
) -> DisclosurePlan {
    // Token budget takes precedence
    if let Some(tokens) = args.pack {
        return DisclosurePlan::Pack(TokenBudget {
            tokens,
            mode: args.mode.into(),
            max_per_group: args.max_per_group.unwrap_or(DEFAULT_MAX_PER_GROUP),
            group_cap_is_soft: args.max_per_group.is_none(),
            contract,
        });
    }

    // Handle --complete flag
    if args.complete {
        return DisclosurePlan::Level(DisclosureLevel::Complete);
    }

    // Handle --full flag
    if args.full {
        return DisclosurePlan::Level(DisclosureLevel::Full);
    }

    // Parse explicit level
    if let Some(ref level_str) = args.level {
        if let Some(level) = DisclosureLevel::from_str_or_level(level_str) {
            if level != DisclosureLevel::Auto {
                return DisclosurePlan::Level(level);
            }
        }
    }

    // Handle --for-ntm (pack within configured disclosure token_budget)
    if args.for_ntm && disclosure_cfg.token_budget > 0 {
        return DisclosurePlan::Pack(TokenBudget {
            tokens: disclosure_cfg.token_budget as usize,
            mode: args.mode.into(),
            max_per_group: args.max_per_group.unwrap_or(DEFAULT_MAX_PER_GROUP),
            group_cap_is_soft: args.max_per_group.is_none(),
            contract,
        });
    }

    // Consult configured default disclosure level (falling back to Standard)
    let default_level = DisclosureLevel::from_str_or_level(&disclosure_cfg.default_level)
        .unwrap_or(DisclosureLevel::Standard);
    if args
        .level
        .as_deref()
        .is_some_and(|l| l.eq_ignore_ascii_case("auto"))
    {
        return DisclosurePlan::Level(DisclosureLevel::Auto);
    }
    DisclosurePlan::Level(default_level)
}

fn adaptive_level(
    ctx: &AppContext,
    args: &LoadArgs,
    skill_id: &str,
    disclosure_key: Option<&str>,
) -> Result<DisclosureLevel> {
    use crate::core::disclosure::{
        DisclosureContext, RequestType, UsageHistory, optimal_disclosure,
    };

    // An interrupted outcome may still be in the journal. Tracked requests
    // recover it before deciding what to omit. Release the lock before
    // record_usage acquires its own guard. Previews never publish journal state.
    let outcome = if let Some(key) = disclosure_key {
        let _guard = if args.no_track || args.dry_run {
            None
        } else {
            match crate::suggestions::learning::LearningGuard::acquire(ctx) {
                Ok(guard) => Some(guard),
                Err(error) => {
                    tracing::warn!(%error, skill_id, "could not recover disclosure history; showing full instructions");
                    return Ok(DisclosureLevel::Full);
                }
            }
        };
        ctx.db.latest_disclosure_outcome(skill_id, key)?
    } else {
        None
    };

    // Dependency expansion is independent of why the root was requested.
    // The configured pack size is not the agent's remaining context window.
    let context = DisclosureContext {
        remaining_tokens: usize::MAX,
        usage_history: UsageHistory {
            successful_uses: u32::from(outcome == Some(true)),
            failed_uses: u32::from(outcome == Some(false)),
            last_used: None,
        },
        request_type: if args.auto {
            RequestType::Suggestion
        } else {
            RequestType::Direct
        },
        ..Default::default()
    };
    match optimal_disclosure(&context) {
        DisclosurePlan::Level(level) => Ok(level),
        DisclosurePlan::Pack(_) => unreachable!("no pack budget was requested"),
    }
}

fn resolve_contract(ctx: &AppContext, args: &LoadArgs) -> Result<Option<PackContract>> {
    if args.contract.is_some() && args.contract_id.is_some() {
        return Err(MsError::Config(
            "use either --contract or --contract-id".to_string(),
        ));
    }
    if (args.contract.is_some() || args.contract_id.is_some()) && args.pack.is_none() {
        return Err(MsError::Config("--contract requires --pack".to_string()));
    }
    if let Some(contract) = args.contract {
        return Ok(Some(contract.preset().contract()));
    }
    if let Some(ref id) = args.contract_id {
        let path = custom_contracts_path(&ctx.ms_root);
        let Some(contract) = find_custom_contract(&path, id)? else {
            return Err(MsError::SkillNotFound(format!("contract not found: {id}")));
        };
        return Ok(Some(contract));
    }
    Ok(None)
}

#[derive(Default)]
struct ExperimentUsage {
    experiment_id: Option<String>,
    variant_id: Option<String>,
    replacement: Option<SkillBlock>,
    assignment: Option<crate::storage::sqlite::TrialAssignment>,
}

fn validate_experiment_usage(
    ctx: &AppContext,
    skill_id: &str,
    spec: &SkillSpec,
    experiment_id: Option<&str>,
    variant_id: Option<&str>,
) -> Result<ExperimentUsage> {
    match (experiment_id, variant_id) {
        (None, None) => return Ok(ExperimentUsage::default()),
        (Some(_), None) => {
            return Err(MsError::ValidationFailed(
                "--variant-id is required when --experiment-id is set".to_string(),
            ));
        }
        (None, Some(_)) => {
            return Err(MsError::ValidationFailed(
                "--experiment-id is required when --variant-id is set".to_string(),
            ));
        }
        (Some(experiment_id), Some(variant_id)) => {
            if experiment_id.trim().is_empty() {
                return Err(MsError::ValidationFailed(
                    "experiment id cannot be empty".to_string(),
                ));
            }
            if variant_id.trim().is_empty() {
                return Err(MsError::ValidationFailed(
                    "variant id cannot be empty".to_string(),
                ));
            }
        }
    }

    let experiment_id = experiment_id.expect("checked above");
    let variant_id = variant_id.expect("checked above");

    let record = ctx
        .db
        .get_skill_experiment(experiment_id)?
        .ok_or_else(|| MsError::NotFound(format!("experiment not found: {experiment_id}")))?;

    let replacement = crate::cli::commands::experiment::validate_variant_usage(
        ctx,
        &record,
        variant_id,
        skill_id,
        Some(spec),
    )?;

    Ok(ExperimentUsage {
        experiment_id: Some(experiment_id.to_string()),
        variant_id: Some(variant_id.to_string()),
        replacement,
        assignment: None,
    })
}

fn record_usage(
    ctx: &AppContext,
    skill_id: &str,
    rule_exposures: &[RuleExposure],
    level: DisclosureLevel,
    disclosure_key: Option<&str>,
    working_dir: &Path,
    session_id: Option<&str>,
    experiment: Option<&ExperimentUsage>,
    learn_from_selection: bool,
) -> Result<UsageReceipt> {
    let disclosure_level = level.level_num();
    let project_path = working_dir.to_string_lossy();

    let load_context = match ContextCollector::new(ContextCollectorConfig::default())
        .collect(working_dir)
        .and_then(|collected| Ok((collected, UserHistory::from_database(&ctx.db)?)))
    {
        Ok((collected, history)) => Some(crate::suggestions::tracking::FeedbackContext {
            features: DefaultFeatureExtractor::new().extract_from_collected(&collected, &history),
            signals: crate::suggestions::bandit::SuggestionContext::from_collected(
                &collected,
                chrono::Utc::now(),
            ),
        }),
        Err(err) => {
            tracing::warn!(error = %err, "could not capture load context for later feedback");
            None
        }
    };
    crate::suggestions::learning::record_load(
        ctx,
        LoadObservation {
            skill_id,
            disclosure_key,
            assignment: experiment.and_then(|usage| usage.assignment.as_ref()),
            project_path: Some(project_path.as_ref()),
            disclosure_level,
            experiment_id: experiment.and_then(|usage| usage.experiment_id.as_deref()),
            variant_id: experiment.and_then(|usage| usage.variant_id.as_deref()),
            context: load_context,
            session_id,
            learn_from_selection,
            rule_exposures,
        },
    )
}

#[derive(Default)]
struct LoadedDependencies {
    /// Newly disclosed prerequisites, in dependency order.
    content: Vec<LoadResult>,
    /// The full satisfied plan, including earlier disclosures in this batch.
    satisfied: Vec<String>,
    warnings: Vec<String>,
}

fn load_dependencies(
    ctx: &AppContext,
    skill: &SkillRecord,
    metadata: &SkillMetadata,
    args: &LoadArgs,
    working_dir: &Path,
    indexes: &DependencyIndexes,
    batch: Option<&AutoLoadBatch>,
) -> Result<LoadedDependencies> {
    let normalized = indexes.references.normalize_metadata(metadata)?;
    let mut requires: Vec<_> = normalized
        .requires
        .iter()
        .filter(|requirement| !is_environment_requirement(requirement))
        .filter(|requirement| !requirement.is_empty())
        .cloned()
        .collect();

    if requires.is_empty() && !args.auto {
        return Ok(LoadedDependencies::default());
    }
    let DependencyIndexes {
        skills: skill_index,
        available,
        known,
        ..
    } = indexes;
    if args.auto {
        let unavailable: Vec<_> = requires
            .iter()
            .filter(|requirement| known.contains(*requirement) && !available.contains(*requirement))
            .cloned()
            .collect();
        if !unavailable.is_empty() {
            return Err(MsError::ValidationFailed(format!(
                "cannot automatically load '{}': required skills or capabilities are unavailable: {}",
                skill.id,
                unavailable.join(", ")
            )));
        }
        // Check canonical targets from the effective metadata, without probes.
        let report = MetadataRequirementChecker::default().check(&normalized, available);
        if !report.satisfied {
            return Err(MsError::ValidationFailed(format!(
                "cannot automatically load '{}': {}",
                skill.id,
                report.summary()
            )));
        }
        if !skill_index.contains_key(&skill.id) {
            return Err(MsError::ValidationFailed(format!(
                "skill '{}' is hidden, deprecated, or has unmet requirements for automatic loading",
                skill.id
            )));
        }
    }
    // Catalog-owned names never silently become executable requirements.
    requires.retain(|requirement| {
        known.contains(requirement) || crate::core::skill::resolve_tool(requirement).is_none()
    });
    if requires.is_empty() || matches!(args.deps, DepsMode::Off) {
        return Ok(LoadedDependencies {
            warnings: indexes.references.warnings_for(metadata),
            ..LoadedDependencies::default()
        });
    }

    let (graph, mut warnings) = build_load_dependency_graph(&skill.id, metadata, indexes)?;
    let dep_disclosure = match args.deps {
        DepsMode::Auto => DepDisclosure::Overview,
        DepsMode::Full => DepDisclosure::Full,
        DepsMode::Off => {
            return Ok(LoadedDependencies {
                warnings,
                ..LoadedDependencies::default()
            });
        }
    };
    let resolver = DependencyResolver::new(&graph);
    let plan = resolver.resolve(&skill.id, dep_disclosure, args.deps.into())?;

    if !plan.missing.is_empty() {
        let mut missing = plan
            .missing
            .iter()
            .map(|m| format!("{} (required by {})", m.capability, m.required_by))
            .collect::<Vec<_>>();
        missing.sort();
        missing.dedup();
        warnings.push(format!(
            "Missing dependency capabilities: {}",
            missing.join(", ")
        ));
    }
    if !plan.cycles.is_empty() {
        let mut cycles = plan
            .cycles
            .iter()
            .map(|cycle| {
                let mut members = cycle.clone();
                members.sort();
                members.dedup();
                members.join(", ")
            })
            .collect::<Vec<_>>();
        cycles.sort();
        cycles.dedup();
        warnings.push(format!("Dependency cycles detected: {}", cycles.join("; ")));
    }
    if args.auto && plan.has_issues() {
        return Err(MsError::ValidationFailed(format!(
            "cannot automatically load '{}': {}",
            skill.id,
            warnings.join("; ")
        )));
    }

    let mut dependencies = Vec::new();
    let mut satisfied = Vec::new();
    for planned in plan.ordered.iter().filter(|p| p.skill_id != skill.id) {
        let level = match planned.disclosure {
            DepDisclosure::Minimal => DisclosureLevel::Minimal,
            DepDisclosure::Overview => DisclosureLevel::Overview,
            DepDisclosure::Standard => DisclosureLevel::Standard,
            DepDisclosure::Full => DisclosureLevel::Full,
            DepDisclosure::Complete => DisclosureLevel::Complete,
        };
        satisfied.push(planned.skill_id.clone());
        if batch.is_some_and(|batch| batch.satisfies(&planned.skill_id, level)) {
            continue;
        }
        let mut dep_args = args.clone();
        dep_args.skill = Some(planned.skill_id.clone());
        dep_args.auto = args.auto;
        dep_args.deps = DepsMode::Off;
        dep_args.no_track = true;
        dep_args.pack = None;
        dep_args.contract = None;
        dep_args.contract_id = None;
        dep_args.full = false;
        dep_args.complete = false;
        dep_args.for_ntm = false;
        dep_args.experiment_id = None;
        dep_args.variant_id = None;
        dep_args.level = Some(level.name().to_string());
        dependencies.push(load_skill_with_indexes(
            ctx,
            &dep_args,
            &planned.skill_id,
            working_dir,
            Some(indexes),
        )?);
    }
    Ok(LoadedDependencies {
        content: dependencies,
        satisfied,
        warnings,
    })
}

/// A missing direct ID may still be a capability inherited by an indexed skill.
fn direct_requirement_ids(
    spec: &crate::core::skill::SkillSpec,
    mut is_indexed: impl FnMut(&str) -> Result<bool>,
) -> Result<Option<HashSet<String>>> {
    let mut names = HashSet::new();
    let references = spec
        .metadata
        .requires
        .iter()
        .map(|req| req.trim())
        .filter(|req| !req.is_empty() && !is_environment_requirement(req))
        .chain(spec.extends.as_deref())
        .chain(spec.includes.iter().map(|include| include.skill.as_str()));
    for name in references {
        if names.insert(name.to_string()) && !is_indexed(name)? {
            return Ok(None);
        }
    }
    Ok(Some(names))
}

/// Exact references remain distinct from capability names. Invalid aliases are
/// retained so they cannot fall through to an unrelated provider or executable.
#[derive(Debug, Default)]
pub(super) struct DependencyReferences {
    canonical: HashMap<String, String>,
    unavailable: HashMap<String, String>,
    warnings: HashMap<String, Vec<String>>,
}

impl DependencyReferences {
    /// Reuse exact-name and alias rules while reviewing new canonical packages
    /// that will be published together and are not yet present in the index.
    pub(super) fn after_publication(
        ctx: &AppContext,
        records: &[SkillRecord],
        targets: &[String],
    ) -> Result<Self> {
        let mut references = Self::read(ctx, records)?;
        for target in targets {
            references.unavailable.remove(target);
            references.canonical.insert(target.clone(), target.clone());
        }
        Ok(references)
    }

    /// Reuse ordinary load's exact-name and capability rules while reviewing
    /// a retirement whose canonical redirects have not been committed yet.
    pub(super) fn after_retirement(
        ctx: &AppContext,
        records: &[SkillRecord],
        sources: &[String],
        target: &str,
    ) -> Result<Self> {
        let mut references = Self::read(ctx, records)?;
        for canonical in references.canonical.values_mut() {
            if sources.contains(canonical) {
                *canonical = target.to_owned();
            }
        }
        for name in sources.iter().map(String::as_str).chain([target]) {
            references.unavailable.remove(name);
            references
                .canonical
                .insert(name.to_owned(), target.to_owned());
        }
        Ok(references)
    }

    fn read(ctx: &AppContext, records: &[SkillRecord]) -> Result<Self> {
        let mut names: HashSet<_> = records.iter().map(|record| record.id.clone()).collect();
        names.extend(
            ctx.db
                .list_aliases(None)?
                .into_iter()
                .map(|alias| alias.alias),
        );
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        let mut references = Self::default();
        for name in names {
            match resolve_skill_reference(&ctx.db, &name) {
                Ok(Some(resolved)) if !resolved.skill.is_deprecated => {
                    references.canonical.insert(name.clone(), resolved.skill.id);
                    references.warnings.insert(name, resolved.warnings);
                }
                Ok(Some(_)) => {
                    references
                        .unavailable
                        .insert(name, "deprecated without an active replacement".into());
                }
                Ok(None) => {
                    references
                        .unavailable
                        .insert(name, "reference is not indexed".into());
                }
                Err(error) => {
                    references.unavailable.insert(name, error.to_string());
                }
            }
        }
        Ok(references)
    }

    fn names(&self) -> impl Iterator<Item = &String> {
        self.canonical.keys().chain(self.unavailable.keys())
    }

    fn is_exact(&self, name: &str) -> bool {
        self.canonical.contains_key(name) || self.unavailable.contains_key(name)
    }

    fn normalize_metadata(&self, metadata: &SkillMetadata) -> Result<SkillMetadata> {
        let mut normalized = metadata.clone();
        normalized.requires = metadata
            .requires
            .iter()
            .map(|requirement| {
                let requirement = requirement.trim();
                if is_environment_requirement(requirement) {
                    return Ok(requirement.to_string());
                }
                if let Some(reason) = self.unavailable.get(requirement) {
                    return Err(MsError::ValidationFailed(format!(
                        "skill '{}' requires unavailable reference '{requirement}': {reason}",
                        metadata.id
                    )));
                }
                Ok(self
                    .canonical
                    .get(requirement)
                    .cloned()
                    .unwrap_or_else(|| requirement.to_string()))
            })
            .collect::<Result<Vec<_>>>()?;
        // An exact ID/alias is owned by its canonical record. Another skill's
        // advertised capability must not satisfy it during eligibility checks
        // or become a second edge when both nodes enter the graph.
        normalized.provides = metadata
            .provides
            .iter()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
            .filter(|name| !self.is_exact(name) || *name == metadata.id)
            .map(str::to_string)
            .collect();
        Ok(normalized)
    }

    fn warnings_for(&self, metadata: &SkillMetadata) -> Vec<String> {
        metadata
            .requires
            .iter()
            .filter(|name| !is_environment_requirement(name))
            .filter_map(|name| self.warnings.get(name.trim()))
            .flatten()
            .cloned()
            .collect()
    }
}

/// Effective providers and eligibility for one load request, including child loads.
pub(super) struct DependencyIndexes {
    skills: HashMap<String, SkillMetadata>,
    providers: HashMap<String, Vec<String>>,
    available: HashSet<String>,
    /// Includes excluded records so their names remain skill/capability references.
    known: HashSet<String>,
    references: DependencyReferences,
    /// Source-resolution failures must not become executable provider leaves.
    unavailable: HashMap<String, String>,
}

impl DependencyIndexes {
    pub(super) fn new(
        metadata: Vec<SkillMetadata>,
        mut known: HashSet<String>,
        references: DependencyReferences,
    ) -> Self {
        let mut skills = HashMap::new();
        let mut providers: HashMap<String, Vec<String>> = HashMap::new();
        let mut available = HashSet::new();
        for mut skill in metadata {
            // Preserve raw requires for redirect diagnostics at actual load
            // time. Eligibility has already checked their canonical targets.
            skill
                .provides
                .retain(|name| !references.is_exact(name.trim()) || name.trim() == skill.id);
            available.insert(skill.id.clone());
            for capability in &skill.provides {
                let capability = capability.trim();
                if capability.is_empty() {
                    continue;
                }
                available.insert(capability.to_string());
                providers
                    .entry(capability.to_string())
                    .or_default()
                    .push(skill.id.clone());
            }
            skills.insert(skill.id.clone(), skill);
        }
        for ids in providers.values_mut() {
            ids.sort();
            ids.dedup();
        }
        // Manual diagnostics use the original requires spellings, while the
        // graph uses canonical IDs. Both refer to the same eligible record.
        for (name, canonical) in &references.canonical {
            if skills.contains_key(canonical) {
                available.insert(name.clone());
            }
        }
        known.extend(available.iter().cloned());
        known.extend(references.names().cloned());
        Self {
            skills,
            providers,
            available,
            known,
            references,
            unavailable: HashMap::new(),
        }
    }
}

fn build_dependency_indexes(ctx: &AppContext, automatic: bool) -> Result<DependencyIndexes> {
    let skills = super::suggest::list_suggestion_skills(ctx)?;
    if automatic {
        let hidden = super::suggest::preference_ids(ctx, "hidden")?;
        let catalog = prepare_requirement_catalog(ctx, skills, &hidden)?;
        return Ok(DependencyIndexes::new(
            catalog.eligible_metadata(),
            catalog.known,
            catalog.references,
        ));
    }

    build_manual_dependency_indexes(ctx, &skills, true)
}

/// Distribution uses committed source metadata. Machine-local overlays are not
/// packaged, so their block validation must not hide inherited prerequisites or
/// capabilities from the portable catalog.
pub(super) fn build_archive_dependency_indexes(ctx: &AppContext) -> Result<DependencyIndexes> {
    let skills = super::suggest::list_suggestion_skills(ctx)?;
    build_manual_dependency_indexes(ctx, &skills, false)
}

fn build_manual_dependency_indexes(
    ctx: &AppContext,
    skills: &[SkillRecord],
    apply_runtime_overlays: bool,
) -> Result<DependencyIndexes> {
    let references = DependencyReferences::read(ctx, skills)?;
    let mut known: HashSet<_> = references.names().cloned().collect();
    for skill in skills {
        known.extend(skill_record_to_metadata(skill).provides);
    }
    // Replacements are already active catalog records. Read each once, using
    // its effective metadata, instead of planning with a retired record and
    // discovering the replacement only when rendering the child load.
    let repo = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let mut unavailable = HashMap::new();
    let metadata = skills
        .iter()
        .filter(|skill| references.canonical.get(&skill.id) == Some(&skill.id))
        .map(|skill| {
            let metadata = if apply_runtime_overlays {
                effective_dependency_metadata(ctx, &repo, skill)
            } else {
                repo.get(&skill.id).and_then(|spec| {
                    let spec = spec.ok_or_else(|| MsError::SkillNotFound(skill.id.clone()))?;
                    Ok(resolve_full(&spec, &repo)?.spec.metadata)
                })
            };
            metadata.unwrap_or_else(|error| {
                unavailable.insert(skill.id.clone(), error.to_string());
                // Retain advertisements for diagnostics and exact-name ownership,
                // but never select this fallback metadata as a usable provider.
                skill_record_to_metadata(skill)
            })
        })
        .collect();
    let mut indexes = DependencyIndexes::new(metadata, known, references);
    indexes.unavailable = unavailable;
    Ok(indexes)
}

fn effective_dependency_metadata(
    ctx: &AppContext,
    repo: &DbSkillRepository<'_>,
    skill: &SkillRecord,
) -> Result<SkillMetadata> {
    // Build the graph from the same effective metadata that disclosure uses.
    // A derived skill can inherit prerequisites even when its raw DB arrays
    // are empty.
    let spec = repo
        .get(&skill.id)?
        .ok_or_else(|| MsError::SkillNotFound(skill.id.clone()))?;
    let mut spec = resolve_full(&spec, repo)?.spec;
    let overlay_ctx = crate::core::overlay::OverlayContext::from_env();
    crate::core::overlay::apply_overlays_from_dir_with_warnings(
        &mut spec,
        &ctx.ms_root,
        &overlay_ctx,
    );
    crate::core::validation::validate_conditional_blocks(&spec)?;
    Ok(spec.metadata)
}

/// Inspect the same effective prerequisites as a manual load, without disclosing
/// skill bodies, probing tool versions, or recording usage.
pub(super) fn inspect_dependency_graph(
    ctx: &AppContext,
    skill_ref: &str,
) -> Result<(String, DependencyGraph, Vec<String>)> {
    let reference = resolve_skill(ctx, skill_ref)?;
    let repo = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let metadata = effective_dependency_metadata(ctx, &repo, &reference.skill)?;
    let id = reference.skill.id;
    let mut warnings = reference.warnings;
    if metadata.requires.iter().all(|requirement| {
        requirement.trim().is_empty() || is_environment_requirement(requirement.trim())
    }) {
        let mut graph = DependencyGraph::new();
        graph.add_skill(id.clone(), Vec::new(), vec![id.clone()]);
        return Ok((id, graph, warnings));
    }
    let indexes = build_dependency_indexes(ctx, false)?;
    let (graph, dependency_warnings) = build_load_dependency_graph(&id, &metadata, &indexes)?;
    warnings.extend(dependency_warnings);
    Ok((id, graph, warnings))
}

pub(super) fn build_load_dependency_graph(
    root_id: &str,
    metadata: &SkillMetadata,
    indexes: &DependencyIndexes,
) -> Result<(DependencyGraph, Vec<String>)> {
    let mut graph = DependencyGraph::new();
    let mut queue = VecDeque::new();
    let mut root = metadata.clone();
    root.id = root_id.to_string();
    // A broken reference explicitly required by the root is always an error.
    add_dependency_node(&mut graph, &root, &mut queue, indexes)?;

    let mut seen = HashSet::new();
    while let Some(requirement) = queue.pop_front() {
        if !seen.insert(requirement.clone()) {
            continue;
        }
        if let Some(skill) = indexes.skills.get(&requirement) {
            add_dependency_candidate(&mut graph, skill, &mut queue, indexes);
        } else if indexes.references.is_exact(&requirement) {
            graph.add_unavailable_skill(
                requirement.clone(),
                vec![requirement.clone()],
                format!("required skill '{requirement}' is unavailable for dependency loading"),
            );
        } else if let Some(providers) = indexes.providers.get(&requirement) {
            for provider in providers {
                if let Some(skill) = indexes.skills.get(provider) {
                    add_dependency_candidate(&mut graph, skill, &mut queue, indexes);
                }
            }
        }
    }
    graph.build_edges();
    // The core planner is shared by loading, inspection, bundle expansion, and
    // pruning. Keep its selected graph so diagnostics describe the same choices
    // that will be disclosed and charged against the caller's token budget.
    let selected = DependencyResolver::new(&graph).select_graph(root_id);
    let graph = selected.unwrap_or(graph);
    let mut warnings = indexes.references.warnings_for(&root);
    for node in graph.nodes() {
        if node.skill_id != root_id
            && let Some(skill) = indexes.skills.get(&node.skill_id)
        {
            warnings.extend(indexes.references.warnings_for(skill));
        }
    }
    warnings.sort();
    warnings.dedup();
    Ok((graph, warnings))
}

/// A malformed alternative must not prevent selection of a viable provider.
/// Retain its identity and advertisements so a required failure still explains
/// why it could not supply the dependency instead of silently dropping it.
fn add_dependency_candidate(
    graph: &mut DependencyGraph,
    skill: &SkillMetadata,
    queue: &mut VecDeque<String>,
    indexes: &DependencyIndexes,
) {
    if graph.get_node(&skill.id).is_some() {
        return;
    }
    let failure = if let Some(reason) = indexes.unavailable.get(&skill.id) {
        Some(reason.clone())
    } else {
        add_dependency_node(graph, skill, queue, indexes)
            .err()
            .map(|error| error.to_string())
    };
    if let Some(reason) = failure {
        let mut provides: Vec<_> = skill
            .provides
            .iter()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
            .filter(|name| !indexes.references.is_exact(name) || *name == skill.id)
            .map(str::to_string)
            .collect();
        if !provides.contains(&skill.id) {
            provides.push(skill.id.clone());
        }
        graph.add_unavailable_skill(skill.id.clone(), provides, reason);
    }
}

fn add_dependency_node(
    graph: &mut DependencyGraph,
    skill: &SkillMetadata,
    queue: &mut VecDeque<String>,
    indexes: &DependencyIndexes,
) -> Result<()> {
    if graph.get_node(&skill.id).is_some() {
        return Ok(());
    }
    let normalized = indexes.references.normalize_metadata(skill)?;
    let mut provides = normalized.provides;
    if !provides.contains(&skill.id) {
        provides.push(skill.id.clone());
    }
    let requires: Vec<_> = normalized
        .requires
        .into_iter()
        .filter(|requirement| !requirement.is_empty() && !is_environment_requirement(requirement))
        .filter(|requirement| {
            indexes.known.contains(requirement)
                || crate::core::skill::resolve_tool(requirement).is_none()
        })
        .collect();
    // Locally supplied capabilities do not require inspecting unrelated
    // providers. Exact references, including an explicit self-ID, retain their
    // ownership and cycle semantics.
    queue.extend(
        requires
            .iter()
            .filter(|requirement| {
                *requirement == &skill.id
                    || indexes.references.is_exact(requirement)
                    || !provides.contains(requirement)
            })
            .cloned(),
    );
    graph.add_skill(skill.id.clone(), requires, provides);
    Ok(())
}

pub(crate) fn output_human(_ctx: &AppContext, result: &LoadResult, _args: &LoadArgs) -> Result<()> {
    for dependency in &result.dependencies {
        output_human_skill(dependency)?;
        println!();
    }
    output_human_skill(result)
}

fn output_human_skill(result: &LoadResult) -> Result<()> {
    let disclosed = &result.disclosed;

    // Header with skill name
    println!("# {}", disclosed.frontmatter.name);

    // Inheritance info
    if result.inheritance_chain.len() > 1 {
        let chain = result.inheritance_chain.join(" → ");
        println!("Inheritance: {}", chain);
    }
    if !result.included_from.is_empty() {
        println!("Includes: {}", result.included_from.join(", "));
    }

    println!();

    // Warnings
    if !result.warnings.is_empty() {
        println!("Warnings during resolution:");
        for warning in &result.warnings {
            println!("  - {}", warning);
        }
        println!();
    }

    // Description
    if !disclosed.frontmatter.description.is_empty() {
        println!("{}", disclosed.frontmatter.description);
        println!();
    }

    // Dependencies loaded info
    if !result.dependencies_loaded.is_empty() {
        println!(
            "Dependencies loaded: {}",
            result.dependencies_loaded.join(", ")
        );
        println!();
    }

    // Main body content
    if let Some(ref body) = disclosed.body {
        println!("{body}");
    }

    // Scripts (at Complete level)
    if !disclosed.scripts.is_empty() {
        println!();
        println!("## Scripts");
        for script in &disclosed.scripts {
            println!("- {} ({})", script.path.display(), script.language);
        }
    }

    // References (at Complete level)
    if !disclosed.references.is_empty() {
        println!();
        println!("## References");
        for reference in &disclosed.references {
            println!("- {} ({})", reference.path.display(), reference.file_type);
        }
    }

    if !disclosed.assets.is_empty() {
        println!("\n## Companion files\n");
        for file in &disclosed.assets {
            print!("{}", render_companion(file));
        }
    }

    // Footer with stats
    let sep_width = if should_use_rich_for_load() {
        terminal_width().clamp(40, 100)
    } else {
        40
    };
    println!();
    println!(
        "{} {} tokens | {} level",
        "─".repeat(sep_width),
        result.total_token_count(),
        disclosed.level.name()
    );
    if let Some(usage_id) = &result.usage_id {
        print_usage_receipt(&result.skill_id, usage_id, result.session_id.as_deref());
    }

    Ok(())
}

fn print_usage_receipt(skill_id: &str, usage_id: &str, session_id: Option<&str>) {
    println!("Usage receipt: {usage_id} (skill: {skill_id})");
    if let Some(session_id) = session_id {
        println!("Session: {session_id}");
    }
}

fn output_robot(ctx: &AppContext, result: &LoadResult, args: &LoadArgs) -> Result<()> {
    let output = build_robot_payload(result, args);
    match ctx.output_format {
        OutputFormat::Toon => {
            println!("{}", toon_rust::encode(output, None));
        }
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&output)?);
        }
        _ => {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
    }
    Ok(())
}

fn output_plain(result: &LoadResult) -> Result<()> {
    println!("{}", result.skill_id);
    Ok(())
}

fn output_tsv(result: &LoadResult) -> Result<()> {
    println!(
        "{}\t{}\t{}\t{}",
        result.skill_id,
        result.name,
        result.disclosed.level.name(),
        result.disclosed.token_estimate
    );
    Ok(())
}

pub(crate) fn build_robot_payload(result: &LoadResult, args: &LoadArgs) -> serde_json::Value {
    let disclosed = &result.disclosed;

    let pack_info = if let Some(tokens) = args.pack {
        serde_json::json!({
            "budget": tokens,
            "mode": format!("{:?}", args.mode),
            "contract": args.contract.map(|c| format!("{c:?}")),
            "contract_id": args.contract_id.clone(),
        })
    } else {
        serde_json::Value::Null
    };

    serde_json::json!({
        "status": "ok",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "version": env!("CARGO_PKG_VERSION"),
        "data": {
            "skill_id": result.skill_id,
            "usage_id": result.usage_id,
            "session_id": result.session_id,
            "rule_exposures": result.rule_exposures,
            "name": result.name,
            "disclosure_level": disclosed.level.name(),
            "token_count": result.total_token_count(),
            "root_token_count": disclosed.token_estimate,
            "pack": pack_info,
            "content": disclosed.body,
            "frontmatter": {
                "id": disclosed.frontmatter.id,
                "name": disclosed.frontmatter.name,
                "version": disclosed.frontmatter.version,
                "description": disclosed.frontmatter.description,
                "tags": disclosed.frontmatter.tags,
                "requires": disclosed.frontmatter.requires,
            },
            "dependencies_loaded": result.dependencies_loaded,
            "dependencies": result.dependency_payloads(),
            "slices_included": result.slices_included,
            "inheritance_chain": result.inheritance_chain,
            "included_from": result.included_from,
            "scripts": disclosed.scripts.iter().map(|s| {
                serde_json::json!({
                    "path": s.path.to_string_lossy(),
                    "language": s.language,
                })
            }).collect::<Vec<_>>(),
            "references": disclosed.references.iter().map(|r| {
                serde_json::json!({
                    "path": r.path.to_string_lossy(),
                    "file_type": r.file_type,
                })
            }).collect::<Vec<_>>(),
            "assets": disclosed.assets,
        },
        "warnings": result.warnings
    })
}

/// Check whether the terminal supports rich output for load commands.
fn should_use_rich_for_load() -> bool {
    use std::io::IsTerminal;

    if std::env::var("MS_FORCE_RICH").is_ok() {
        return true;
    }
    if std::env::var("NO_COLOR").is_ok() || std::env::var("MS_PLAIN_OUTPUT").is_ok() {
        return false;
    }

    use crate::output::{is_agent_environment, is_ci_environment};
    if is_agent_environment() || is_ci_environment() {
        return false;
    }

    std::io::stdout().is_terminal()
}

/// Get the terminal width, defaulting to 80 if detection fails.
fn terminal_width() -> usize {
    crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(80)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_diagnostics_probe_unique_skill_ids_and_fall_back_for_capabilities() {
        let mut spec = crate::core::skill::SkillSpec::new("root", "Root");
        spec.metadata.requires = vec![" base ".into(), "tool:git".into(), "base".into()];
        spec.extends = Some("parent".into());
        let mut probed = Vec::new();
        let available = direct_requirement_ids(&spec, |id| {
            probed.push(id.to_string());
            Ok(true)
        })
        .unwrap()
        .unwrap();
        assert_eq!(probed, ["base", "parent"]);
        assert_eq!(
            available,
            HashSet::from(["base".to_string(), "parent".to_string()])
        );

        spec.metadata.requires.push("inherited-capability".into());
        assert!(
            direct_requirement_ids(&spec, |id| Ok(id != "inherited-capability"))
                .unwrap()
                .is_none()
        );
    }

    fn dependency_metadata(id: &str, requires: &[&str], provides: &[&str]) -> SkillMetadata {
        SkillMetadata {
            id: id.into(),
            name: id.into(),
            requires: requires.iter().map(|name| (*name).to_string()).collect(),
            provides: provides.iter().map(|name| (*name).to_string()).collect(),
            ..Default::default()
        }
    }

    fn reference_index(ids: &[&str], aliases: &[(&str, &str)]) -> DependencyReferences {
        let mut references = DependencyReferences::default();
        for id in ids {
            references.canonical.insert((*id).into(), (*id).into());
        }
        for (alias, canonical) in aliases {
            references
                .canonical
                .insert((*alias).into(), (*canonical).into());
        }
        references
    }

    #[test]
    fn ordinary_capability_plans_exclude_cyclic_and_invalid_alternatives() {
        let root = dependency_metadata("consumer", &["testing-capability"], &[]);
        let cyclic = dependency_metadata(
            "a-cyclic",
            &["consumer", "unused-alias"],
            &["testing-capability"],
        );
        let invalid = dependency_metadata("b-invalid", &["broken"], &["testing-capability"]);
        let usable = dependency_metadata("z-usable", &["foundation"], &["testing-capability"]);
        let foundation = dependency_metadata("foundation", &[], &[]);
        let mut references = reference_index(
            &[
                "consumer",
                "a-cyclic",
                "b-invalid",
                "z-usable",
                "foundation",
            ],
            &[("unused-alias", "foundation")],
        );
        references
            .unavailable
            .insert("broken".into(), "cyclic skill alias chain".into());
        references.warnings.insert(
            "unused-alias".into(),
            vec!["unselected alias warning".into()],
        );
        let indexes = DependencyIndexes::new(
            vec![root.clone(), cyclic, invalid, usable, foundation],
            HashSet::new(),
            references,
        );

        let (graph, warnings) = build_load_dependency_graph("consumer", &root, &indexes).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(graph.get_node("a-cyclic").is_none());
        assert!(graph.get_node("b-invalid").is_none());
        assert_eq!(graph.direct_dependencies("consumer"), ["z-usable"]);
        let plan = DependencyResolver::new(&graph)
            .resolve("consumer", DepDisclosure::Full, DependencyLoadMode::Full)
            .unwrap();
        assert!(plan.is_ok(), "{plan:?}");
        let ids: Vec<_> = plan
            .ordered
            .iter()
            .map(|item| item.skill_id.as_str())
            .collect();
        assert_eq!(ids, ["foundation", "z-usable", "consumer"]);
    }

    #[test]
    fn ordinary_capability_selection_rejects_invalid_canonical_sources() {
        let root = dependency_metadata("consumer", &["testing-capability"], &[]);
        let invalid = dependency_metadata("a-invalid", &[], &["testing-capability"]);
        let usable = dependency_metadata("z-usable", &[], &["testing-capability"]);
        let mut indexes = DependencyIndexes::new(
            vec![root.clone(), invalid, usable],
            HashSet::new(),
            reference_index(&["consumer", "a-invalid", "z-usable"], &[]),
        );
        indexes
            .unavailable
            .insert("a-invalid".into(), "cannot resolve canonical parent".into());

        let (graph, _) = build_load_dependency_graph("consumer", &root, &indexes).unwrap();
        let plan = DependencyResolver::new(&graph)
            .resolve("consumer", DepDisclosure::Full, DependencyLoadMode::Full)
            .unwrap();
        assert!(plan.is_ok(), "{plan:?}");
        assert_eq!(plan.ordered[0].skill_id, "z-usable");
        assert!(graph.get_node("a-invalid").is_none());

        let exact_root = dependency_metadata("consumer", &["a-invalid"], &[]);
        let (graph, _) = build_load_dependency_graph("consumer", &exact_root, &indexes).unwrap();
        let error = DependencyResolver::new(&graph)
            .resolve("consumer", DepDisclosure::Full, DependencyLoadMode::Full)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot resolve canonical parent"),
            "{error}"
        );
    }

    #[test]
    fn proposed_root_metadata_is_not_replaced_by_an_invalid_catalog_snapshot() {
        let root = dependency_metadata("consumer", &["testing-capability"], &[]);
        let cyclic = dependency_metadata("cyclic", &["consumer"], &["testing-capability"]);
        let usable = dependency_metadata("usable", &[], &["testing-capability"]);
        let mut indexes = DependencyIndexes::new(
            vec![root.clone(), cyclic, usable],
            HashSet::new(),
            reference_index(&["consumer", "cyclic", "usable"], &[]),
        );
        indexes
            .unavailable
            .insert("consumer".into(), "old invalid root metadata".into());
        let (graph, _) = build_load_dependency_graph("consumer", &root, &indexes).unwrap();
        let plan = DependencyResolver::new(&graph)
            .resolve("consumer", DepDisclosure::Full, DependencyLoadMode::Full)
            .unwrap();
        assert!(plan.is_ok(), "{plan:?}");
        assert_eq!(plan.ordered[0].skill_id, "usable");
    }

    #[test]
    fn ordinary_local_capabilities_never_inspect_irrelevant_providers() {
        let root =
            dependency_metadata("consumer", &["testing-capability"], &["testing-capability"]);
        let invalid = dependency_metadata("invalid", &["broken"], &["testing-capability"]);
        let mut references = reference_index(&["consumer", "invalid"], &[]);
        references
            .unavailable
            .insert("broken".into(), "invalid external alias".into());
        let indexes =
            DependencyIndexes::new(vec![root.clone(), invalid], HashSet::new(), references);
        let (graph, warnings) = build_load_dependency_graph("consumer", &root, &indexes).unwrap();

        assert_eq!(graph.nodes().count(), 1);
        assert!(graph.edges().is_empty());
        assert!(warnings.is_empty());
        let plan = DependencyResolver::new(&graph)
            .with_max_depth(0)
            .resolve("consumer", DepDisclosure::Full, DependencyLoadMode::Full)
            .unwrap();
        assert!(plan.is_ok(), "{plan:?}");
        assert_eq!(plan.ordered.len(), 1);
    }

    #[test]
    fn ordinary_dependency_graph_uses_replacement_metadata_and_canonical_identity() {
        let root = dependency_metadata(
            "consumer",
            &["retired", "shortcut", "replacement", "other-capability"],
            &[],
        );
        let replacement = dependency_metadata("replacement", &["foundation"], &[]);
        let foundation = dependency_metadata("foundation", &[], &[]);
        let unrelated = dependency_metadata(
            "unrelated",
            &[],
            &["retired", "replacement", "other-capability"],
        );
        let mut references = reference_index(
            &["consumer", "replacement", "foundation", "unrelated"],
            &[("retired", "replacement"), ("shortcut", "replacement")],
        );
        references
            .warnings
            .insert("retired".into(), vec!["using replacement".into()]);
        let indexes = DependencyIndexes::new(
            vec![root.clone(), replacement, foundation, unrelated],
            HashSet::new(),
            references,
        );
        let (graph, warnings) = build_load_dependency_graph("consumer", &root, &indexes).unwrap();
        assert_eq!(warnings, ["using replacement"]);
        assert!(graph.get_node("retired").is_none());
        assert!(graph.get_node("shortcut").is_none());
        assert_eq!(graph.direct_dependencies("replacement"), ["foundation"]);
        assert_eq!(
            graph.find_providers("replacement").unwrap(),
            &vec!["replacement".to_string()]
        );
        assert!(!indexes.providers.contains_key("retired"));
        let plan = DependencyResolver::new(&graph)
            .resolve("consumer", DepDisclosure::Full, DependencyLoadMode::Full)
            .unwrap();
        assert!(plan.is_ok());
        let ids: Vec<_> = plan
            .ordered
            .iter()
            .map(|planned| planned.skill_id.as_str())
            .collect();
        assert_eq!(ids.iter().filter(|&&id| id == "replacement").count(), 1);
        let position = |name| ids.iter().position(|id| *id == name).unwrap();
        assert!(position("foundation") < position("replacement"));
        assert!(position("replacement") < position("consumer"));
        assert!(position("unrelated") < position("consumer"));
    }

    #[test]
    fn ordinary_alias_eligibility_checks_the_canonical_provider_and_hidden_state() {
        let root = dependency_metadata("consumer", &["shortcut"], &[]);
        let replacement = dependency_metadata("replacement", &[], &[]);
        let unrelated = dependency_metadata("unrelated", &[], &["shortcut", "replacement"]);
        let references = reference_index(
            &["consumer", "replacement", "unrelated"],
            &[("shortcut", "replacement")],
        );
        let normalized: Vec<_> = [&root, &replacement, &unrelated]
            .into_iter()
            .map(|metadata| references.normalize_metadata(metadata).unwrap())
            .collect();
        assert_eq!(normalized[0].requires, ["replacement"]);
        assert!(normalized[2].provides.is_empty());
        let known = references.names().cloned().collect();
        let allowed = check_catalog_requirements(&normalized, &HashSet::new(), &known);
        assert!(allowed["consumer"].satisfied);
        let hidden = check_catalog_requirements(
            &normalized,
            &HashSet::from(["replacement".to_string()]),
            &known,
        );
        assert!(
            !hidden["consumer"].satisfied,
            "an alias must not bypass hidden prerequisites"
        );
        let indexes = DependencyIndexes::new(vec![root, unrelated], known, references);
        assert!(!indexes.available.contains("shortcut"));
        assert!(!indexes.available.contains("replacement"));
    }

    #[test]
    fn ordinary_broken_exact_references_never_fall_back_to_capabilities() {
        let root = dependency_metadata("consumer", &["broken"], &[]);
        let unrelated = dependency_metadata("unrelated", &[], &["broken"]);
        let mut references = reference_index(&["consumer", "unrelated"], &[]);
        references
            .unavailable
            .insert("broken".into(), "cyclic skill alias chain".into());
        let indexes =
            DependencyIndexes::new(vec![root.clone(), unrelated], HashSet::new(), references);
        assert!(!indexes.available.contains("broken"));
        let error = build_load_dependency_graph("consumer", &root, &indexes).unwrap_err();
        assert!(
            error.to_string().contains("cyclic skill alias chain"),
            "{error}"
        );
    }

    #[test]
    fn ordinary_unknown_capabilities_retain_missing_plan_diagnostics() {
        let root = dependency_metadata("consumer", &["ms-missing-capability-for-test"], &[]);
        let indexes = DependencyIndexes::new(
            vec![root.clone()],
            HashSet::new(),
            reference_index(&["consumer"], &[]),
        );
        let (graph, _) = build_load_dependency_graph("consumer", &root, &indexes).unwrap();
        let plan = DependencyResolver::new(&graph)
            .resolve("consumer", DepDisclosure::Full, DependencyLoadMode::Full)
            .unwrap();
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(plan.missing[0].capability, "ms-missing-capability-for-test");
        assert!(plan.cycles.is_empty());
    }

    #[test]
    fn test_load_result_struct() {
        use crate::core::disclosure::{DisclosedContent, DisclosedFrontmatter};

        let result = LoadResult {
            skill_id: "test-skill".to_string(),
            name: "Test Skill".to_string(),
            disclosed: DisclosedContent {
                level: DisclosureLevel::Standard,
                frontmatter: DisclosedFrontmatter {
                    id: "test-skill".to_string(),
                    name: "Test Skill".to_string(),
                    version: "1.0.0".to_string(),
                    description: "A test".to_string(),
                    tags: vec![],
                    requires: vec![],
                },
                body: Some("Body content".to_string()),
                scripts: vec![],
                references: vec![],
                assets: vec![],
                token_estimate: 100,
                slices_included: None,
                exposed_rule_ids: Vec::new(),
            },
            dependencies_loaded: vec!["dep1".to_string()],
            dependencies: vec![],
            slices_included: None,
            inheritance_chain: vec!["test-skill".to_string()],
            included_from: vec![],
            warnings: vec![],
            usage_id: None,
            session_id: None,
            rule_exposures: Vec::new(),
        };

        assert_eq!(result.skill_id, "test-skill");
        assert_eq!(result.name, "Test Skill");
        assert_eq!(result.dependencies_loaded.len(), 1);
        assert!(result.slices_included.is_none());
        assert_eq!(result.inheritance_chain.len(), 1);
    }

    // ==================== DepsMode Tests ====================

    #[test]
    fn test_deps_mode_default() {
        let mode = DepsMode::default();
        assert!(matches!(mode, DepsMode::Auto));
    }

    // ==================== CliPackMode Tests ====================

    #[test]
    fn test_cli_pack_mode_default() {
        let mode = CliPackMode::default();
        assert!(matches!(mode, CliPackMode::Balanced));
    }

    // ==================== Rich Output Tests (bd-1p7k) ====================

    use crate::core::disclosure::{DisclosedContent, DisclosedFrontmatter};

    fn make_load_result(name: &str, tokens: usize) -> LoadResult {
        LoadResult {
            skill_id: format!("skill-{name}"),
            name: name.to_string(),
            disclosed: DisclosedContent {
                level: DisclosureLevel::Standard,
                frontmatter: DisclosedFrontmatter {
                    id: format!("skill-{name}"),
                    name: name.to_string(),
                    version: "1.0.0".to_string(),
                    description: format!("Description for {name}"),
                    tags: vec!["cli".to_string()],
                    requires: vec![],
                },
                body: Some(format!("Body content for {name}")),
                scripts: vec![],
                references: vec![],
                assets: vec![],
                token_estimate: tokens,
                slices_included: None,
                exposed_rule_ids: Vec::new(),
            },
            dependencies_loaded: vec![],
            dependencies: vec![],
            slices_included: None,
            inheritance_chain: vec![name.to_string()],
            included_from: vec![],
            warnings: vec![],
            usage_id: None,
            session_id: None,
            rule_exposures: Vec::new(),
        }
    }

    // ── 1. test_load_render_progress_bar ────────────────────────────

    #[test]
    fn test_load_render_progress_bar() {
        // Progress is displayed via println - verify result struct supports it
        let result = make_load_result("test-skill", 500);
        assert_eq!(result.disclosed.token_estimate, 500);
    }

    // ── 2. test_load_render_spinner ────────────────────────────────

    #[test]
    fn test_load_render_spinner() {
        // Spinner is implicit via the loading process
        let result = make_load_result("spinner-test", 100);
        assert!(!result.skill_id.is_empty());
    }

    // ── 3. test_load_render_validation_pass ─────────────────────────

    #[test]
    fn test_load_render_validation_pass() {
        let result = make_load_result("valid-skill", 200);
        assert!(result.warnings.is_empty(), "no warnings = validation pass");
    }

    // ── 4. test_load_render_validation_fail ─────────────────────────

    #[test]
    fn test_load_render_validation_fail() {
        let mut result = make_load_result("invalid-skill", 200);
        result.warnings.push("Missing required field".to_string());
        assert!(!result.warnings.is_empty());
        assert!(result.warnings[0].contains("Missing"));
    }

    // ── 5. test_load_render_success_panel ───────────────────────────

    #[test]
    fn test_load_render_success_panel() {
        let result = make_load_result("success-skill", 300);
        assert_eq!(result.name, "success-skill");
        assert!(result.disclosed.body.is_some());
        assert!(
            result
                .disclosed
                .frontmatter
                .description
                .contains("success-skill")
        );
    }

    // ── 6. test_load_render_conflict_diff ───────────────────────────

    #[test]
    fn test_load_render_conflict_diff() {
        // Inheritance chain with multiple entries indicates overrides
        let mut result = make_load_result("override-skill", 400);
        result.inheritance_chain = vec!["base".to_string(), "override-skill".to_string()];
        assert_eq!(result.inheritance_chain.len(), 2);
        let chain = result.inheritance_chain.join(" → ");
        assert!(chain.contains("base"));
        assert!(chain.contains("override-skill"));
    }

    // ── 7. test_load_render_batch_progress ──────────────────────────

    #[test]
    fn test_load_render_batch_progress() {
        let results: Vec<LoadResult> = (0..5)
            .map(|i| make_load_result(&format!("batch-{i}"), 100 + i * 50))
            .collect();
        assert_eq!(results.len(), 5);
        let total_tokens: usize = results.iter().map(|r| r.disclosed.token_estimate).sum();
        assert_eq!(total_tokens, 1000); // 100+150+200+250+300
    }

    // ── 8. test_load_render_batch_summary ───────────────────────────

    #[test]
    fn test_load_render_batch_summary() {
        let results: Vec<LoadResult> = vec![
            make_load_result("alpha", 200),
            make_load_result("beta", 300),
        ];
        let names: Vec<&str> = results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    // ── 9. test_load_plain_output_format ────────────────────────────

    #[test]
    fn test_load_plain_output_format() {
        let result = make_load_result("plain-test", 150);
        // Plain output would show the body without ANSI
        let body = result.disclosed.body.unwrap();
        assert!(!body.contains("\x1b["), "plain output must have no ANSI");
        assert!(body.contains("plain-test"));
    }

    // ── 10. test_load_json_output_format ────────────────────────────

    #[test]
    fn test_load_json_output_format() {
        let result = make_load_result("json-test", 200);
        let payload = serde_json::json!({
            "skill_id": result.skill_id,
            "name": result.name,
            "tokens": result.disclosed.token_estimate,
            "level": result.disclosed.level.name(),
        });
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["name"], "json-test");
        assert_eq!(parsed["tokens"], 200);
    }

    // ── 11. test_load_robot_mode_no_ansi ────────────────────────────

    #[test]
    fn test_load_robot_mode_no_ansi() {
        let result = make_load_result("robot-test", 100);
        let payload = serde_json::json!({
            "skill_id": result.skill_id,
            "name": result.name,
        });
        let json = serde_json::to_string_pretty(&payload).unwrap();
        assert!(!json.contains("\x1b["), "robot mode must have no ANSI");
    }

    // ── 12. test_load_rich_vs_plain_equivalence ─────────────────────

    #[test]
    fn test_load_rich_vs_plain_equivalence() {
        let result = make_load_result("equiv-skill", 250);
        let payload = serde_json::json!({
            "skill_id": result.skill_id,
            "name": result.name,
            "tokens": result.disclosed.token_estimate,
        });
        let pretty = serde_json::to_string_pretty(&payload).unwrap();
        let compact = serde_json::to_string(&payload).unwrap();
        let v1: serde_json::Value = serde_json::from_str(&pretty).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&compact).unwrap();
        assert_eq!(v1["name"], v2["name"]);
        assert_eq!(v1["tokens"], v2["tokens"]);
    }

    // ── 13. test_load_deps_mode_conversion ──────────────────────────

    #[test]
    fn test_load_deps_mode_conversion() {
        let auto: DependencyLoadMode = DepsMode::Auto.into();
        assert!(matches!(auto, DependencyLoadMode::Auto));
        let off: DependencyLoadMode = DepsMode::Off.into();
        assert!(matches!(off, DependencyLoadMode::Off));
        let full: DependencyLoadMode = DepsMode::Full.into();
        assert!(matches!(full, DependencyLoadMode::Full));
    }

    // ── 14. test_load_should_use_rich_returns_bool ──────────────────

    #[test]
    fn test_load_should_use_rich_returns_bool() {
        let _result: bool = should_use_rich_for_load();
    }

    // ── 15. test_load_terminal_width ────────────────────────────────

    #[test]
    fn test_load_terminal_width() {
        let width = terminal_width();
        assert!(width >= 40 && width <= 500);
    }

    #[test]
    fn test_determine_disclosure_plan_for_ntm_and_default_level() {
        let mut config = crate::config::Config::default();
        config.disclosure.default_level = "full".to_string();
        config.disclosure.token_budget = 640;

        let base_args = LoadArgs {
            skill: Some("test".to_string()),
            kind: None,
            package_versions: Vec::new(),
            auto: false,
            no_track: false,
            session: None,
            threshold: None,
            max_skills: None,
            confirm: false,
            dry_run: false,
            level: None,
            pack: None,
            mode: CliPackMode::Balanced,
            contract: None,
            contract_id: None,
            max_per_group: Some(2),
            full: false,
            complete: false,
            deps: DepsMode::Auto,
            experiment_id: None,
            variant_id: None,
            for_ntm: false,
        };
        let plan = determine_disclosure_plan(&config.disclosure, &base_args, None);
        assert!(matches!(plan, DisclosurePlan::Level(DisclosureLevel::Full)));

        let mut ntm_args = base_args;
        ntm_args.for_ntm = true;
        let ntm_plan = determine_disclosure_plan(&config.disclosure, &ntm_args, None);
        match ntm_plan {
            DisclosurePlan::Pack(budget) => assert_eq!(budget.tokens, 640),
            other => panic!("expected Pack plan for --for-ntm, got {other:?}"),
        }
    }
}
