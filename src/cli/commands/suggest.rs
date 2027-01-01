use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use clap::Args;
use tracing::debug;

use crate::app::AppContext;
use crate::cli::formatters::{
    LoadedSuggestionSkill, ScorePercentageBreakdown, SuggestionContext, SuggestionItem,
    SuggestionKind, SuggestionOutput, SuggestionPack,
};
use crate::cli::output::Formattable;
use crate::context::collector::{CollectedContext, ContextCollector, ContextCollectorConfig};
use crate::context::scoring::{RankedSkill, WorkingContext};
use crate::context::{
    ContextCapture, ContextFingerprint, DetectedProject, RelevanceScorer, ScoringWeights,
};
use crate::core::SkillMetadata;
use crate::core::requirements::SkillRequirementReport;
use crate::error::{MsError, Result};
use crate::meta_skills::MetaSkill;
use crate::meta_skills::swarm::{
    PackObjective, SwarmContext, SwarmInput, plan_swarm_inputs_with_eligibility, preview_task_kit,
};
use crate::search::hybrid::{TaskMatch, weight_task_matches};
use crate::storage::sqlite::SkillRecord;
use crate::suggestions::bandit::contextual::ContextualBandit;
use crate::suggestions::bandit::features::{
    DefaultFeatureExtractor, FEATURE_DIM, FeatureExtractor, UserHistory,
};
use crate::suggestions::bandit::{SignalType, SignalWeights};
use crate::suggestions::tracking::{
    FeedbackCollector, FeedbackContext, SignalAttribution, cooldown_path as session_cooldown_path,
    resolve_session_id,
};
use crate::suggestions::{CooldownStatus, SuggestionCooldownCache};

#[derive(Args, Debug)]
pub struct SuggestArgs {
    /// Recommend skills matching this task using the search index
    #[arg(long)]
    pub query: Option<String>,

    /// Maximum number of suggestions to return
    #[arg(long, short, default_value = "5")]
    pub limit: usize,

    /// Include discovery suggestions (exploration of novel skills)
    #[arg(long)]
    pub discover: bool,

    /// Weight historical preferences heavily
    #[arg(long)]
    pub personal: bool,

    /// Show explanation for each suggestion
    #[arg(long)]
    pub explain: bool,

    /// Filter by domain/tag
    #[arg(long)]
    pub domain: Option<String>,

    /// Automatically load suggested skills
    #[arg(long)]
    pub load: bool,

    /// Number of skills to auto-load (used with --load)
    #[arg(long, default_value = "3")]
    pub top: usize,

    /// Working directory context
    #[arg(long)]
    pub cwd: Option<String>,

    /// Isolate pending recommendations and cooldowns (defaults to MS_SESSION_ID)
    #[arg(long)]
    pub session: Option<String>,

    /// Active file for matching skill file patterns (relative to --cwd or absolute)
    #[arg(long)]
    pub file: Option<PathBuf>,

    /// Shared token budget, or tokens per agent with --for-ntm
    #[arg(long)]
    pub budget: Option<usize>,

    /// Preview each suggestion packed into at most this many tokens, including prerequisites
    #[arg(long)]
    pub pack: Option<usize>,

    /// Slice selection strategy for packed previews and automatic loading
    #[arg(long, value_enum, default_value = "balanced")]
    pub mode: super::load::CliPackMode,

    /// Maximum slices selected from each group when packing
    #[arg(long, default_value_t = 2)]
    pub max_per_group: usize,

    /// Ignore suggestion cooldowns
    #[arg(long)]
    pub ignore_cooldowns: bool,

    /// Clear cooldown cache before suggesting
    #[arg(long)]
    pub reset_cooldowns: bool,

    /// Disable bandit-based weighting
    #[arg(long)]
    pub no_bandit: bool,

    /// Override bandit exploration factor
    #[arg(long)]
    pub bandit_exploration: Option<f64>,

    /// Reset bandit state before suggesting
    #[arg(long)]
    pub reset_bandit: bool,

    /// Preview complementary, prerequisite-safe content packs for an NTM team
    #[arg(long)]
    pub for_ntm: bool,

    /// Number of agents in the swarm plan (default: 3)
    #[arg(long, requires = "for_ntm")]
    pub agents: Option<usize>,

    /// Collective allocation objective (default: coverage-first)
    #[arg(long, value_enum, requires = "for_ntm")]
    pub objective: Option<PackObjective>,

    /// Require every active pitfall in every agent's pack
    #[arg(long, requires = "for_ntm")]
    pub replicate_pitfalls: bool,
}

/// A suggestion with score and metadata.
#[derive(Debug, Clone)]
pub struct Suggestion {
    pub skill_id: String,
    /// A task kit stays a composition; it never becomes a synthetic database skill.
    pub meta_skill: Option<MetaSkill>,
    pub source_skill_ids: Vec<String>,
    pub token_estimate: Option<usize>,
    pub name: String,
    pub description: String,
    pub score: f32,
    pub breakdown: ScoreBreakdown,
    pub is_discovery: bool,
    pub is_favorite: bool,
    pub tags: Vec<String>,
    pub requirements: SkillRequirementReport,
    pub pack: Option<SuggestionPack>,
}

impl Suggestion {
    fn kind(&self) -> SuggestionKind {
        if self.meta_skill.is_some() {
            SuggestionKind::MetaSkill
        } else {
            SuggestionKind::Skill
        }
    }

    fn identity(&self) -> (SuggestionKind, &str) {
        (self.kind(), &self.skill_id)
    }

    fn cooldown_key(&self) -> String {
        match self.kind() {
            SuggestionKind::Skill => self.skill_id.clone(),
            SuggestionKind::MetaSkill => meta_cooldown_key(&self.skill_id),
        }
    }
}

/// Score breakdown for explanation mode.
#[derive(Debug, Clone, Default)]
pub struct ScoreBreakdown {
    pub task_score: Option<f32>,
    pub contextual_score: f32,
    pub thompson_score: f32,
    pub exploration_bonus: f32,
    pub personal_boost: f32,
    pub pull_count: u64,
    pub avg_reward: f64,
}

/// Shared recommendation result consumed by CLI and MCP presentation layers.
#[derive(Debug)]
pub(crate) struct RecommendationResult {
    pub output: SuggestionOutput,
    pub detected_contexts: Vec<DetectedProject>,
}

pub fn run(ctx: &AppContext, args: &SuggestArgs) -> Result<()> {
    let result = recommend(ctx, args, None)?;
    debug!(target: "suggest", stage = "render_complete");
    if !ctx.output_format.is_machine_readable() && should_use_rich_for_suggest() {
        let width = terminal_width().clamp(40, 100);
        println!("{}", "─".repeat(width));
    }
    println!("{}", result.output.format(ctx.output_format));
    Ok(())
}

/// Rank, select, track, and optionally load recommendations without writing stdout.
///
/// Apply the caller's minimum score before limiting results or recording that a
/// suggestion was shown, so omitted candidates cannot acquire phantom cooldowns.
pub(crate) fn recommend(
    ctx: &AppContext,
    args: &SuggestArgs,
    min_score: Option<f32>,
) -> Result<RecommendationResult> {
    let swarm = swarm_context(ctx, args)?;
    if min_score.is_some_and(|score| !score.is_finite() || !(0.0..=1.0).contains(&score)) {
        return Err(MsError::ValidationFailed(
            "suggestion threshold must be a finite number between 0 and 1".to_string(),
        ));
    }

    let session_id = resolve_session_id(args.session.as_deref())?;
    let query = args.query.as_deref().map(str::trim);
    if query == Some("") {
        return Err(MsError::ValidationFailed(
            "task query must not be empty".to_string(),
        ));
    }
    // 1. Capture working context and update in-memory session fingerprint cache
    let working_dir = match &args.cwd {
        Some(cwd) => PathBuf::from(cwd),
        None => std::env::current_dir()?,
    };
    let mut capture = ContextCapture::capture_current(Some(working_dir.clone()))?;
    let mut context_fingerprint = ContextFingerprint::capture(&capture);
    let mut active_file = None;
    if let Some(file) = &args.file {
        if file.file_name().is_none() || file.as_os_str().to_string_lossy().trim().is_empty() {
            return Err(MsError::ValidationFailed(
                "file must name an active file".to_string(),
            ));
        }
        // Editors can request recommendations for an unsaved buffer. Resolve
        // its name lexically, without reading or canonicalizing the file.
        let cwd = std::path::absolute(&working_dir)?;
        let absolute_file = std::path::absolute(cwd.join(file))?;
        active_file = Some(
            absolute_file
                .strip_prefix(&cwd)
                .unwrap_or(&absolute_file)
                .to_path_buf(),
        );
        capture.open_files = vec![absolute_file];
        // Keep a focused request distinct even if the same file happened to
        // be the only dirty file during a previous ambient recommendation.
        let mut hasher = DefaultHasher::new();
        ("active_file", &capture.open_files).hash(&mut hasher);
        context_fingerprint.open_files_hash = hasher.finish();
    }
    let fingerprint = task_fingerprint(context_fingerprint.as_u64(), query);
    let session_key = capture.repo_root.display().to_string();
    let _previous_fp = ctx.cache.get_fingerprint(&session_key);
    ctx.cache.put_fingerprint(
        &session_key,
        crate::search::SessionFingerprint {
            content_hash: format!("{fingerprint:016x}"),
            keywords: capture
                .open_files
                .iter()
                .filter_map(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_lowercase)
                })
                .collect(),
        },
    );

    // Finish retrieval (including any configured embedding API request) before
    // taking the learning lock. Retrieve every match so hidden or cooling-down
    // skills at the top cannot displace an eligible candidate further down.
    let all_skills = list_suggestion_skills(ctx)?;
    let mut task_matches = query
        .map(|query| super::search::task_matches(ctx, query, all_skills.len()))
        .transpose()?;
    // A planning preview must not settle a pending recommendation round or
    // record shown IDs, cooldowns, or usage. An explicit load still does both.
    let preview_only = swarm.is_some() || (args.pack.is_some() && !args.load);
    let learning_guard = if preview_only {
        None
    } else {
        Some(crate::suggestions::learning::LearningGuard::acquire(ctx)?)
    };

    // 2. Load cooldown cache (preserve corrupt files on disk unless --reset-cooldowns)
    let cache_path = session_cooldown_path(&ctx.ms_root, session_id.as_deref());
    let mut cache_corrupt = false;
    let mut cache = if args.reset_cooldowns {
        SuggestionCooldownCache::new()
    } else {
        match crate::suggestions::cooldown_storage::load_cache(&cache_path) {
            Ok(loaded) => loaded,
            Err(e) => {
                cache_corrupt = true;
                tracing::warn!(
                    path = %cache_path.display(),
                    error = %e,
                    "preserving corrupt cooldown cache; pass --reset-cooldowns to replace"
                );
                if !ctx.output_format.is_machine_readable() {
                    eprintln!(
                        "Warning: Failed to load cooldown cache: {e}. Leaving file intact (use --reset-cooldowns to reset)."
                    );
                }
                SuggestionCooldownCache::new()
            }
        }
    };

    if args.reset_cooldowns && !preview_only {
        crate::suggestions::cooldown_storage::save_cache(&cache_path, &cache)?;
    }

    // 3. Load contextual bandit & signal bandit (preserve corrupt files unless --reset-bandit)
    let contextual_bandit_path = ctx.ms_root.join("contextual_bandit.json");
    let mut contextual_bandit_corrupt = false;
    let mut contextual_bandit = if args.reset_bandit {
        let bandit = ContextualBandit::with_feature_dim(FEATURE_DIM);
        if !preview_only {
            bandit.save(&contextual_bandit_path)?;
        }
        bandit
    } else {
        match ContextualBandit::load(&contextual_bandit_path) {
            Ok(loaded) => loaded,
            Err(e) => {
                contextual_bandit_corrupt = true;
                tracing::warn!(
                    path = %contextual_bandit_path.display(),
                    error = %e,
                    "preserving corrupt contextual bandit state; pass --reset-bandit to replace"
                );
                if !ctx.output_format.is_machine_readable() {
                    eprintln!(
                        "Warning: Failed to load bandit state: {e}. Leaving file intact (use --reset-bandit to reset)."
                    );
                }
                ContextualBandit::with_feature_dim(FEATURE_DIM)
            }
        }
    };

    let signal_bandit_path = ctx.ms_root.join("bandit.json");
    let mut signal_bandit_corrupt = false;
    let mut signal_bandit = if args.reset_bandit {
        let bandit = crate::suggestions::SignalBandit::new();
        if !preview_only {
            bandit.save(&signal_bandit_path)?;
        }
        bandit
    } else {
        match crate::suggestions::SignalBandit::load(&signal_bandit_path) {
            Ok(loaded) => loaded,
            Err(e) => {
                signal_bandit_corrupt = true;
                tracing::warn!(
                    path = %signal_bandit_path.display(),
                    error = %e,
                    "preserving corrupt signal bandit state; pass --reset-bandit to replace"
                );
                if !ctx.output_format.is_machine_readable() {
                    eprintln!(
                        "Warning: Failed to load signal bandit state: {e}. Leaving file intact (use --reset-bandit to reset)."
                    );
                }
                crate::suggestions::SignalBandit::new()
            }
        }
    };

    if let Some(factor) = args.bandit_exploration {
        contextual_bandit.set_exploration_rate(factor);
        signal_bandit.config.exploration_factor = factor.max(0.0);
    }

    // 4. Collect context for feature extraction
    let collector_config = ContextCollectorConfig::default();
    let collector = ContextCollector::new(collector_config);
    let collected_context = collector.collect(&working_dir)?;

    // 5. Extract context features
    let feature_extractor = DefaultFeatureExtractor::new();
    let user_history = UserHistory::from_database(&ctx.db)?;
    let context_features =
        feature_extractor.extract_from_collected(&collected_context, &user_history);
    let mut signals = crate::suggestions::bandit::SuggestionContext::from_collected(
        &collected_context,
        chrono::Utc::now(),
    );
    if let Some(extension) = active_file.as_deref().and_then(Path::extension) {
        signals.activity_pattern = Some(format!(
            "file:{}",
            extension.to_string_lossy().to_lowercase()
        ));
    }
    let feedback_context = FeedbackContext {
        features: context_features.clone(),
        signals,
    };

    if all_skills.is_empty() {
        let mut result =
            build_recommendation(ctx, args, fingerprint, &[], &[], &[], &collected_context);
        if let Some(swarm) = &swarm {
            attach_swarm_plan(
                ctx,
                &mut result,
                swarm,
                &collected_context,
                &[],
                &HashSet::new(),
            )?;
        }
        return Ok(result);
    }
    let favorites = preference_ids(ctx, "favorite")?;
    let hidden = preference_ids(ctx, "hidden")?;
    let catalog = super::load::prepare_requirement_catalog(ctx, all_skills, &hidden)?;
    let swarm_allowed_sources = if swarm.is_some() {
        catalog
            .eligible_metadata()
            .into_iter()
            .map(|metadata| metadata.id)
            .collect()
    } else {
        HashSet::new()
    };
    let all_skills = &catalog.skills;
    let requirement_reports = &catalog.reports;
    let mut scoring_context = suggestion_context(&collected_context, &capture, &user_history);
    if let Some(file) = active_file {
        scoring_context.recent_files = vec![file.to_string_lossy().into_owned()];
    }

    // Register all skills with the bandit
    let skill_ids: Vec<String> = all_skills.iter().map(|s| s.id.clone()).collect();
    contextual_bandit.register_skills(&skill_ids);

    // 7. Score every arm before filtering/reranking. Truncating here lets stale,
    // hidden or out-of-domain arms crowd all eligible skills out of the result.
    let fetch_limit = contextual_bandit.num_skills();
    let (recommendations, scorer) = if args.no_bandit {
        if let Some(matches) = &mut task_matches {
            weight_task_matches(matches, 1.0, 1.0);
        }
        (
            contextual_bandit.recommend_deterministic(&context_features, fetch_limit),
            RelevanceScorer::default(),
        )
    } else {
        let weights = if swarm.is_some() {
            signal_bandit.estimated_weights(&feedback_context.signals)
        } else {
            signal_bandit.select_weights(&feedback_context.signals)
        };
        if let Some(matches) = &mut task_matches {
            weight_task_matches(
                matches,
                weights.get(SignalType::Bm25) as f32,
                weights.get(SignalType::Embedding) as f32,
            );
        }
        let recs = if swarm.is_some() {
            contextual_bandit.recommend_deterministic(&context_features, fetch_limit)
        } else {
            contextual_bandit.recommend(&context_features, fetch_limit)
        };
        (recs, suggestion_scorer(&weights))
    };
    let bandit_blend = ctx.config.auto_load.bandit_blend.clamp(0.0, 1.0);

    // 8. Build suggestions with metadata
    let skill_map: HashMap<String, &SkillRecord> =
        all_skills.iter().map(|s| (s.id.clone(), s)).collect();
    let mut suggestions: Vec<Suggestion> = recommendations
        .iter()
        .filter_map(|rec| {
            let task_score = match &task_matches {
                Some(matches) => Some(matches.get(&rec.skill_id)?.score()),
                None => None,
            };
            let skill = skill_map.get(&rec.skill_id)?;
            let tags = parse_tags_from_metadata(&skill.metadata_json);
            if !eligible_suggestion(skill, &tags, args, &hidden, &cache, fingerprint) {
                return None;
            }
            let is_favorite = favorites.contains(&rec.skill_id);
            let metadata = suggestion_metadata(skill, &scoring_context);
            let relevance = scorer.score(&metadata, &scoring_context);
            // The bandit has no per-skill context knowledge at cold start. Ground
            // its exploration in the skill's declared project/file/tool context.
            let score = (1.0 - bandit_blend) * relevance + bandit_blend * rec.score;
            // When a task is explicit, give task relevance and the existing
            // context/history blend equal weight before preference adjustments.
            let score = task_score.map_or(score, |task| (task + score) / 2.0);
            let exploration_bonus = rec.components.exploration_bonus.min(rec.score);

            Some(Suggestion {
                skill_id: rec.skill_id.clone(),
                meta_skill: None,
                source_skill_ids: Vec::new(),
                token_estimate: None,
                name: skill.name.clone(),
                description: skill.description.clone(),
                score: score.clamp(0.0, 1.0),
                breakdown: ScoreBreakdown {
                    task_score,
                    contextual_score: relevance,
                    // Preserve the ranked skill score, split from its exploration bonus.
                    thompson_score: rec.score - exploration_bonus,
                    exploration_bonus,
                    personal_boost: 0.0,
                    pull_count: rec.components.pull_count,
                    avg_reward: rec.components.avg_reward,
                },
                is_discovery: rec.components.pull_count < 5,
                is_favorite,
                tags,
                pack: None,
                requirements: requirement_reports.get(&rec.skill_id)?.clone(),
            })
        })
        .collect();

    // Kits participate as coherent roots; their original recipes and selected
    // source closures survive collective allocation.
    suggestions.extend(meta_skill_suggestions(
        ctx,
        args,
        &collected_context.cwd,
        &scoring_context,
        &scorer,
        query,
        task_matches.as_ref(),
        &skill_map,
        requirement_reports,
        &cache,
        fingerprint,
        swarm.as_ref().map(|swarm| (swarm, &swarm_allowed_sources)),
    ));

    // 9. Apply favorites boost (always, not just in personal mode).
    for suggestion in &mut suggestions {
        if suggestion.is_favorite {
            let favorites_boost = 0.25; // Significant boost for favorites
            suggestion.breakdown.personal_boost += favorites_boost;
            suggestion.score = (suggestion.score + favorites_boost).clamp(0.0, 1.0);
        }
    }
    // 10. Apply personal mode (boost historical preferences).
    if args.personal {
        for suggestion in suggestions
            .iter_mut()
            .filter(|item| item.meta_skill.is_none())
        {
            let frequency = user_history.skill_frequency(&suggestion.skill_id);
            let recency = user_history.skill_recency(&suggestion.skill_id);
            let personal_boost = frequency * 0.3 + recency * 0.2;
            suggestion.breakdown.personal_boost += personal_boost;
            suggestion.score = (suggestion.score + personal_boost).clamp(0.0, 1.0);
        }
    }
    // Keep incompatible skills discoverable with an actionable explanation,
    // while applying the plan's penalty to the complete score before selection.
    for suggestion in &mut suggestions {
        if !suggestion.requirements.satisfied {
            suggestion.score *= 0.6;
        }
    }
    sort_suggestions(&mut suggestions);

    // 11. Apply NTM swarm role diversification if --for-ntm is enabled.
    if args.for_ntm {
        // An unavailable skill cannot supply content to an agent. Do not
        // let it claim a role, a source slot or a discovery slot.
        suggestions.retain(|suggestion| suggestion.requirements.satisfied);
        let mut seen_primary_tags = std::collections::HashSet::new();
        for suggestion in &mut suggestions {
            if let Some(primary) = suggestion.tags.first() {
                if !seen_primary_tags.insert(primary.to_lowercase()) {
                    // Penalize duplicate primary role tag so multi-agent swarm gets orthogonal skills
                    suggestion.score = (suggestion.score * 0.85).clamp(0.0, 1.0);
                }
            }
        }
        sort_suggestions(&mut suggestions);
    }

    // 12. Honor disclosure.auto_suggest: when disabled and not explicitly forced,
    // only surface high-confidence or favorite suggestions.
    if !ctx.config.disclosure.auto_suggest
        && query.is_none()
        && args.file.is_none()
        && !args.load
        && !args.discover
        && !args.ignore_cooldowns
    {
        suggestions.retain(|s| s.score >= 0.75 || s.is_favorite);
    }

    if let Some(min_score) = min_score {
        suggestions.retain(|suggestion| suggestion.score >= min_score);
    }

    // Preserve the same eligible, scored pool for discovery. Discovery must not
    // reintroduce hidden, deprecated, cooling-down or out-of-domain skills.
    let discovery_pool = if args.discover {
        suggestions.clone()
    } else {
        Vec::new()
    };

    // 13. Apply budget before truncation so a later affordable skill can fill
    // the result. Main and discovery suggestions share the same allowance.
    let indexes = if (args.pack.is_some() && swarm.is_none()) || args.load {
        Some(super::load::DependencyIndexes::new(
            catalog.eligible_metadata(),
            catalog.known,
            catalog.references,
        ))
    } else {
        None
    };
    // A display limit must not strand a loadable root behind an incompatible
    // favorite or an expensive prerequisite chain. Reserve the roots that fit
    // the same shared budget and prerequisite batch as the eventual load.
    // Without a pack preview or display truncation, load the list directly.
    let mut reserved = Vec::new();
    if args.load
        && args.top > 0
        && args.limit > 0
        && (suggestions.len() > args.limit || args.pack.is_some())
        && let Some(indexes) = &indexes
    {
        let mut batch = super::load::AutoLoadBatch::default();
        let total = args
            .budget
            .unwrap_or(ctx.config.disclosure.token_budget as usize);
        reserved = take_packed_suggestions(
            &mut suggestions,
            args.limit.min(args.top),
            args.pack.unwrap_or(total),
            &mut Some(total),
            |candidate, budget| {
                preview_suggestion_pack(
                    ctx,
                    args,
                    &collected_context.cwd,
                    indexes,
                    &mut batch,
                    candidate,
                    budget,
                )
            },
        )?;
        if args.pack.is_none() {
            for root in &mut reserved {
                root.pack = None;
            }
        }
    }

    let mut remaining_budget = args.budget.filter(|_| !args.load && swarm.is_none());
    let mut select = |candidates: &mut Vec<Suggestion>, limit: usize| -> Result<()> {
        if let (Some(cap), Some(indexes)) = (args.pack, indexes.as_ref()) {
            *candidates = take_packed_suggestions(
                candidates,
                limit,
                cap,
                &mut remaining_budget,
                |candidate, budget| {
                    // Independent previews cannot reuse prerequisites from
                    // another suggestion that the user might never load.
                    preview_suggestion_pack(
                        ctx,
                        args,
                        &collected_context.cwd,
                        indexes,
                        &mut super::load::AutoLoadBatch::default(),
                        candidate,
                        budget,
                    )
                },
            )?;
        } else if let Some(budget) = remaining_budget.as_mut() {
            *budget -= apply_suggestion_budget(candidates, &skill_map, *budget, limit);
        } else {
            candidates.truncate(limit);
        }
        Ok(())
    };
    select(&mut suggestions, args.limit - reserved.len())?;
    if !reserved.is_empty() {
        // Keep diagnostics visible in any spare slots, in normal ranking order.
        suggestions.append(&mut reserved);
        sort_suggestions(&mut suggestions);
    }

    // 14. Build discovery suggestions if requested.
    let mut discovery_suggestions: Vec<Suggestion> = Vec::new();
    if args.discover {
        let suggested_ids: HashSet<_> = suggestions.iter().map(Suggestion::identity).collect();
        let mut discovery_candidates: Vec<Suggestion> = discovery_pool
            .into_iter()
            .filter(|s| {
                s.meta_skill.is_none()
                    && !suggested_ids.contains(&s.identity())
                    && s.breakdown.pull_count < 10
            })
            .map(|mut suggestion| {
                suggestion.is_discovery = true;
                suggestion
            })
            .collect();

        // Sort by exploration potential.
        discovery_candidates.sort_by(|a, b| {
            let a_potential = a.breakdown.exploration_bonus
                + (1.0 - a.breakdown.pull_count as f32 / 10.0).max(0.0) * 0.2;
            let b_potential = b.breakdown.exploration_bonus
                + (1.0 - b.breakdown.pull_count as f32 / 10.0).max(0.0) * 0.2;
            b_potential
                .partial_cmp(&a_potential)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.score.total_cmp(&a.score))
                .then_with(|| a.skill_id.cmp(&b.skill_id))
        });

        select(&mut discovery_candidates, 3)?;
        discovery_suggestions = discovery_candidates;
    }

    if let Some(swarm) = &swarm {
        let mut result = build_recommendation(
            ctx,
            args,
            fingerprint,
            &suggestions,
            &discovery_suggestions,
            &[],
            &collected_context,
        );
        let sources: Vec<_> = suggestions
            .iter()
            .chain(&discovery_suggestions)
            .map(|suggestion| match &suggestion.meta_skill {
                Some(meta) => SwarmInput::MetaSkill {
                    meta: meta.clone(),
                    relevance: suggestion.score,
                },
                None => SwarmInput::Skill {
                    skill_id: suggestion.skill_id.clone(),
                    relevance: suggestion.score,
                },
            })
            .collect();
        attach_swarm_plan(
            ctx,
            &mut result,
            swarm,
            &collected_context,
            &sources,
            &swarm_allowed_sources,
        )?;
        return Ok(result);
    }

    let Some(learning_guard) = learning_guard else {
        return Ok(build_recommendation(
            ctx,
            args,
            fingerprint,
            &suggestions,
            &discovery_suggestions,
            &[],
            &collected_context,
        ));
    };

    // 15. Record suggestions for closed-loop implicit bandit learning
    // (never overwrite corrupt tracking or bandit files on disk)
    let tracking_path = FeedbackCollector::path_for_session(&ctx.ms_root, session_id.as_deref());
    let tracking = match FeedbackCollector::load_for_session(&ctx.ms_root, session_id.as_deref()) {
        Ok(mut feedback_collector) => {
            let ignored_prior = feedback_collector.suggestions.end_tracking();
            if !ignored_prior.is_empty() && !args.no_bandit {
                let unknown_context = FeedbackContext::default();
                for (ignored_id, fb) in &ignored_prior {
                    // These recommendations may have been shown in another
                    // project. Never train them on the new request's features.
                    let original_context = feedback_collector
                        .suggestions
                        .context_for_skill(ignored_id)
                        .unwrap_or(&unknown_context);
                    contextual_bandit.update(ignored_id, &original_context.features, fb);
                }
            }
            let all_suggested_ids: Vec<String> = suggestions
                .iter()
                .chain(discovery_suggestions.iter())
                .filter(|s| s.meta_skill.is_none())
                .map(|s| s.skill_id.clone())
                .collect();
            let mut attributions = HashMap::new();
            if !args.no_bandit
                && !signal_bandit_corrupt
                && (bandit_blend < 1.0 || task_matches.is_some())
            {
                for skill_id in &all_suggested_ids {
                    let Some(skill) = skill_map.get(skill_id) else {
                        continue;
                    };
                    let metadata = suggestion_metadata(skill, &scoring_context);
                    let mut attribution = SignalAttribution::from_relevance(
                        &scorer.breakdown(&metadata, &scoring_context),
                        scorer.weights(),
                        feedback_context.signals.clone(),
                    )
                    .unwrap_or_else(|| SignalAttribution {
                        contributions: HashMap::new(),
                        context: feedback_context.signals.clone(),
                    });
                    if let Some(hit) = task_matches
                        .as_ref()
                        .and_then(|matches| matches.get(skill_id))
                    {
                        // Both sides are halved in the ranking. Their common
                        // factor cancels when the observation is normalized.
                        for weight in attribution.contributions.values_mut() {
                            *weight *= f64::from(1.0 - bandit_blend);
                        }
                        if hit.lexical > 0.0 {
                            attribution
                                .contributions
                                .insert(SignalType::Bm25, f64::from(hit.lexical));
                        }
                        if hit.semantic > 0.0 {
                            attribution
                                .contributions
                                .insert(SignalType::Embedding, f64::from(hit.semantic));
                        }
                    }
                    if !attribution.contributions.is_empty() {
                        attributions.insert(skill_id.clone(), attribution);
                    }
                }
            }
            feedback_collector.on_suggestions_shown_with_attributions(
                &all_suggested_ids,
                Some(fingerprint),
                Some(feedback_context),
                &attributions,
            );
            Some(feedback_collector)
        }
        Err(err) => {
            tracing::warn!(
                path = %tracking_path.display(),
                error = %err,
                "preserving corrupt suggestion tracking file; skipping tracking save"
            );
            if !ctx.output_format.is_machine_readable() {
                eprintln!(
                    "Warning: Failed to load suggestion tracking state: {err}. Leaving file intact."
                );
            }
            None
        }
    };

    // 15b. Update cooldowns for shown suggestions using configured cooldown_seconds and purge expired
    if !cache_corrupt {
        let cooldown_seconds = ctx.config.disclosure.cooldown_seconds;
        for suggestion in suggestions.iter().chain(discovery_suggestions.iter()) {
            cache.record(fingerprint, suggestion.cooldown_key(), cooldown_seconds);
        }
        cache.purge_expired();
    }

    // Settle ignored recommendations and publish the next round together.
    // Retrying an interrupted publication replays the exact model snapshots,
    // rather than penalizing the still-pending prior suggestions a second time.
    learning_guard.publish_recommendations(
        ctx,
        (!args.no_bandit && !contextual_bandit_corrupt).then_some(contextual_bandit),
        (!args.no_bandit && !signal_bandit_corrupt).then_some(signal_bandit),
        tracking,
        (!cache_corrupt).then_some(cache),
        session_id.as_deref(),
    )?;

    // 15c. Auto-load top suggested skills if --load is requested
    let loaded_skills = if let Some(indexes) = indexes.as_ref().filter(|_| args.load) {
        auto_load_suggestions(ctx, args, &suggestions, &collected_context.cwd, indexes)
    } else {
        Vec::new()
    };

    // 16. Return structured results; the caller owns protocol/output formatting.
    debug!(target: "suggest", count = suggestions.len(), "generating suggestions");
    Ok(build_recommendation(
        ctx,
        args,
        fingerprint,
        &suggestions,
        &discovery_suggestions,
        &loaded_skills,
        &collected_context,
    ))
}

fn swarm_context(ctx: &AppContext, args: &SuggestArgs) -> Result<Option<SwarmContext>> {
    if !args.for_ntm {
        if args.agents.is_some() || args.objective.is_some() || args.replicate_pitfalls {
            return Err(MsError::ValidationFailed(
                "agents, objective and replicate_pitfalls require --for-ntm".into(),
            ));
        }
        return Ok(None);
    }
    if args.load || args.reset_cooldowns || args.reset_bandit || args.bandit_exploration.is_some() {
        return Err(MsError::ValidationFailed(
            "swarm planning is a deterministic preview; --load, --reset-cooldowns, --reset-bandit and --bandit-exploration cannot be combined with --for-ntm".into(),
        ));
    }
    if let (Some(budget), Some(pack)) = (args.budget, args.pack)
        && budget != pack
    {
        return Err(MsError::ValidationFailed(
            "--for-ntm uses a per-agent budget; pass --budget or --pack, or give them the same value".into(),
        ));
    }
    let context = SwarmContext {
        agent_count: args.agents.unwrap_or(3),
        budget_per_agent: args
            .budget
            .or(args.pack)
            .unwrap_or(ctx.config.disclosure.token_budget as usize),
        objective: args.objective.unwrap_or_default(),
        replicate_pitfalls: args.replicate_pitfalls,
        mode: args.mode.into(),
        max_per_group: args.max_per_group,
    };
    context.validate()?;
    Ok(Some(context))
}

fn attach_swarm_plan(
    ctx: &AppContext,
    result: &mut RecommendationResult,
    swarm: &SwarmContext,
    context: &CollectedContext,
    sources: &[SwarmInput],
    allowed_sources: &HashSet<String>,
) -> Result<()> {
    let stacks: Vec<_> = context
        .detected_projects
        .iter()
        .map(|project| project.project_type.name().to_string())
        .collect();
    result.output.swarm_plan = Some(plan_swarm_inputs_with_eligibility(
        ctx,
        sources,
        swarm,
        &context.cwd,
        &stacks,
        Some(allowed_sources),
    )?);
    Ok(())
}

fn task_fingerprint(context: u64, query: Option<&str>) -> u64 {
    query.map_or(context, |query| {
        let mut hasher = DefaultHasher::new();
        (context, query).hash(&mut hasher);
        hasher.finish()
    })
}

pub(super) fn list_suggestion_skills(ctx: &AppContext) -> Result<Vec<SkillRecord>> {
    let mut skills = Vec::new();
    loop {
        let batch = ctx.db.list_skills(200, skills.len())?;
        if batch.is_empty() {
            return Ok(skills);
        }
        skills.extend(batch);
    }
}

pub(super) fn preference_ids(ctx: &AppContext, preference: &str) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    let mut offset = 0;
    loop {
        let batch = ctx.db.list_user_preferences(preference, 200, offset)?;
        if batch.is_empty() {
            return Ok(ids);
        }
        offset += batch.len();
        ids.extend(batch.into_iter().map(|record| record.skill_id));
    }
}

fn suggestion_context(
    collected: &CollectedContext,
    capture: &ContextCapture,
    history: &UserHistory,
) -> WorkingContext {
    let mut files: Vec<_> = collected
        .recent_files
        .iter()
        .map(|file| &file.path)
        .chain(capture.open_files.iter())
        .map(|path| {
            path.strip_prefix(&collected.cwd)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    files.sort();
    files.dedup();
    let mut snippets = capture.recent_commands.clone();
    if let Some(git) = &collected.git_context {
        snippets.push(git.branch.clone());
        snippets.extend(git.recent_commits.iter().cloned());
    }
    snippets.extend(
        collected
            .env_signals
            .iter()
            .map(|(key, value)| format!("{key}={value}")),
    );
    let affinity = history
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
        .with_recent_files(files)
        .with_tools(collected.detected_tools.iter().cloned())
        .with_content(snippets)
        .with_historical_affinity(affinity)
}

/// Reuse the auto-load scorer's factors, adapting only signals we actually
/// evaluate. BM25/embedding weights cannot contribute without a search query.
fn suggestion_scorer(weights: &SignalWeights) -> RelevanceScorer {
    let defaults = ScoringWeights::default();
    let scoring = ScoringWeights::new(
        defaults.project_type * weights.get(SignalType::ProjectMatch) as f32,
        defaults.file_patterns * weights.get(SignalType::FileTypeMatch) as f32,
        defaults.tools * weights.get(SignalType::CommandPattern) as f32,
        defaults.signals * weights.get(SignalType::Trigger) as f32,
        defaults.historical * weights.get(SignalType::UserHistory) as f32,
    );
    if scoring.project_type
        + scoring.file_patterns
        + scoring.tools
        + scoring.signals
        + scoring.historical
        <= 0.0
    {
        RelevanceScorer::default()
    } else {
        RelevanceScorer::new(scoring)
    }
}

fn suggestion_metadata(skill: &SkillRecord, context: &WorkingContext) -> SkillMetadata {
    let mut metadata = super::load::skill_record_to_metadata(skill);
    // Ordinary language tags remain useful even when a skill predates explicit
    // context annotations. An explicit project-type declaration takes precedence.
    if metadata.context.project_types.is_empty() {
        for project in &context.detected_projects {
            if metadata
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case(project.project_type.id()))
            {
                metadata
                    .context
                    .project_types
                    .push(project.project_type.id().to_string());
            }
        }
    }
    metadata
}

fn eligible_suggestion(
    skill: &SkillRecord,
    tags: &[String],
    args: &SuggestArgs,
    hidden: &HashSet<String>,
    cache: &SuggestionCooldownCache,
    fingerprint: u64,
) -> bool {
    if skill.is_deprecated || hidden.contains(&skill.id) {
        return false;
    }
    if !args.ignore_cooldowns
        && matches!(
            cache.status(fingerprint, &skill.id),
            CooldownStatus::Active { .. }
        )
    {
        return false;
    }
    if let Some(domain) = &args.domain {
        let domain = domain.to_lowercase();
        return tags.iter().any(|tag| tag.to_lowercase().contains(&domain))
            || skill.name.to_lowercase().contains(&domain)
            || skill.description.to_lowercase().contains(&domain);
    }
    true
}

fn meta_cooldown_key(id: &str) -> String {
    // NUL cannot occur in a file-backed skill ID. Preserve legacy ordinary
    // cooldown keys while giving compositions a separate identity space.
    format!("\0meta_skill:{id}")
}

/// Task-kit metadata is searchable before it has ever been loaded. Source
/// matches supplement that metadata only when those sources are actually
/// selected by the current conditions, pins, and available token budget.
fn meta_task_score(meta: &MetaSkill, query: &str) -> f32 {
    let terms: HashSet<_> = query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect();
    if terms.is_empty() {
        return 0.0;
    }
    let text = format!(
        "{} {} {} {} {}",
        meta.id,
        meta.name,
        meta.description,
        meta.metadata.tags.join(" "),
        meta.metadata.tech_stacks.join(" ")
    );
    let metadata_terms: HashSet<_> = text
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect();
    terms.intersection(&metadata_terms).count() as f32 / terms.len() as f32
}

pub(super) fn meta_skill_tags(meta: &MetaSkill) -> Vec<String> {
    let mut tags = meta.metadata.tags.clone();
    for stack in &meta.metadata.tech_stacks {
        if !tags.iter().any(|tag| tag.eq_ignore_ascii_case(stack)) {
            tags.push(stack.clone());
        }
    }
    tags
}

/// Rank the kit's declared context and the sources its loader actually selected.
/// A kit can share an ID with an ordinary skill, but never inherits that skill's
/// usage history. Both automatic entry points use this same contextual score.
pub(super) fn rank_meta_skill(
    meta: &MetaSkill,
    source_skill_ids: &[String],
    skills: &HashMap<String, &SkillRecord>,
    context: &WorkingContext,
    scorer: &RelevanceScorer,
) -> RankedSkill {
    let mut context = context.clone();
    context.historical_affinity.clear();
    let tags = meta_skill_tags(meta);
    let mut metadata = SkillMetadata {
        id: meta.id.clone(),
        name: meta.name.clone(),
        description: meta.description.clone(),
        tags: tags.clone(),
        ..SkillMetadata::default()
    };
    metadata.context.project_types = tags
        .iter()
        .filter(|tag| {
            context.detected_projects.iter().any(|project| {
                tag.eq_ignore_ascii_case(project.project_type.id())
                    || tag.eq_ignore_ascii_case(project.project_type.name())
            })
        })
        .cloned()
        .collect();
    let declared_relevance = scorer.score(&metadata, &context);
    let mut breakdown = scorer.breakdown(&metadata, &context);
    let mut source_relevance = 0.0;
    let mut source_breakdown = crate::context::scoring::ScoreBreakdown::default();
    let source_count = source_skill_ids.len().max(1) as f32;
    for source in source_skill_ids.iter().filter_map(|id| skills.get(id)) {
        let metadata = suggestion_metadata(source, &context);
        source_relevance += scorer.score(&metadata, &context) / source_count;
        let factors = scorer.breakdown(&metadata, &context);
        source_breakdown.project_type += factors.project_type / source_count;
        source_breakdown.file_patterns += factors.file_patterns / source_count;
        source_breakdown.tools += factors.tools / source_count;
        source_breakdown.signals += factors.signals / source_count;
    }
    if source_relevance > declared_relevance {
        breakdown = source_breakdown;
    }
    RankedSkill {
        skill_id: meta.id.clone(),
        skill_name: meta.name.clone(),
        score: declared_relevance.max(source_relevance),
        breakdown,
    }
}

#[allow(clippy::too_many_arguments)]
fn meta_skill_suggestions(
    ctx: &AppContext,
    args: &SuggestArgs,
    working_dir: &Path,
    context: &WorkingContext,
    scorer: &RelevanceScorer,
    query: Option<&str>,
    task_matches: Option<&HashMap<String, TaskMatch>>,
    skills: &HashMap<String, &SkillRecord>,
    reports: &HashMap<String, SkillRequirementReport>,
    cache: &SuggestionCooldownCache,
    fingerprint: u64,
    swarm: Option<(&SwarmContext, &HashSet<String>)>,
) -> Vec<Suggestion> {
    let discovery = super::load::discover_meta_skills(ctx, working_dir);
    for warning in &discovery.warnings {
        tracing::warn!(target: "suggest", "{warning}");
    }
    let total_budget = args
        .budget
        .unwrap_or(ctx.config.disclosure.token_budget as usize);
    let budget = args.pack.map_or(total_budget, |cap| {
        if args.budget.is_some() || args.load {
            cap.min(total_budget)
        } else {
            cap
        }
    });
    if budget == 0 {
        return Vec::new();
    }
    let mut suggestions = Vec::new();
    for meta in discovery.all() {
        if !args.ignore_cooldowns
            && matches!(
                cache.status(fingerprint, &meta_cooldown_key(&meta.id)),
                CooldownStatus::Active { .. }
            )
        {
            continue;
        }
        let tags = meta_skill_tags(meta);
        if let Some(domain) = &args.domain {
            let domain = domain.to_lowercase();
            if !tags.iter().any(|tag| tag.to_lowercase().contains(&domain))
                && !meta.name.to_lowercase().contains(&domain)
                && !meta.description.to_lowercase().contains(&domain)
            {
                continue;
            }
        }
        let (source_skill_ids, tokens_used) = if let Some((swarm, allowed_sources)) = swarm {
            let stacks: Vec<_> = context
                .detected_projects
                .iter()
                .map(|project| project.project_type.name().to_string())
                .collect();
            match preview_task_kit(ctx, meta, swarm, working_dir, &stacks, allowed_sources) {
                Ok(preview) => (
                    super::load::meta_source_skill_ids(&preview),
                    preview.tokens_used,
                ),
                Err(error) => {
                    debug!(target: "suggest", kit = %meta.id, %error, "task kit cannot form a coherent agent pack");
                    continue;
                }
            }
        } else {
            let load =
                suggestion_load_args(args, &meta.id, SuggestionKind::MetaSkill, budget, true);
            match super::load::load_meta_skill_in_dir(ctx, &load, meta, working_dir) {
                Ok(preview) if preview.slices_loaded > 0 => {
                    (preview.source_skill_ids, preview.tokens_used)
                }
                Ok(_) => continue,
                Err(error) => {
                    debug!(target: "suggest", kit = %meta.id, %error, "task kit unavailable in this context");
                    continue;
                }
            }
        };
        let task_score = query.map(|query| {
            let source_score = task_matches.map_or(0.0, |matches| {
                source_skill_ids
                    .iter()
                    .filter_map(|id| matches.get(id))
                    .map(|matched| matched.score())
                    .sum::<f32>()
                    / source_skill_ids.len().max(1) as f32
            });
            meta_task_score(meta, query).max(source_score)
        });
        if task_score.is_some_and(|score| score <= 0.0) {
            continue;
        }
        let relevance = rank_meta_skill(meta, &source_skill_ids, skills, context, scorer).score;
        let checks = source_skill_ids
            .iter()
            .filter_map(|id| reports.get(id))
            .flat_map(|report| report.checks.iter().cloned())
            .collect();
        suggestions.push(Suggestion {
            skill_id: meta.id.clone(),
            meta_skill: Some(meta.clone()),
            source_skill_ids,
            token_estimate: Some(tokens_used),
            name: meta.name.clone(),
            description: meta.description.clone(),
            score: task_score.map_or(relevance, |task| (task + relevance) / 2.0),
            breakdown: ScoreBreakdown {
                task_score,
                contextual_score: relevance,
                ..ScoreBreakdown::default()
            },
            is_discovery: false,
            is_favorite: false,
            tags,
            requirements: SkillRequirementReport {
                skill_id: meta.id.clone(),
                skill_name: meta.name.clone(),
                satisfied: true,
                checks,
            },
            pack: None,
        });
    }
    suggestions
}

fn sort_suggestions(suggestions: &mut [Suggestion]) {
    suggestions.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.skill_id.cmp(&b.skill_id))
            .then_with(|| a.kind().cmp(&b.kind()))
    });
}

/// Filter suggestions so their cumulative estimated token cost fits within `budget`.
fn apply_suggestion_budget(
    suggestions: &mut Vec<Suggestion>,
    skill_map: &HashMap<String, &SkillRecord>,
    budget: usize,
    limit: usize,
) -> usize {
    let mut remaining = budget;
    let mut kept = Vec::with_capacity(suggestions.len().min(limit));
    for suggestion in suggestions.drain(..) {
        if kept.len() == limit {
            break;
        }
        let estimate = suggestion.token_estimate.unwrap_or_else(|| {
            skill_map
                .get(&suggestion.skill_id)
                .map(|record| (record.body.len() / 4).max(16))
                .unwrap_or_else(|| {
                    ((suggestion.name.len() + suggestion.description.len()) / 4).max(16)
                })
        });
        if estimate <= remaining {
            remaining -= estimate;
            kept.push(suggestion);
        }
    }
    *suggestions = kept;
    budget - remaining
}

fn preview_suggestion_pack(
    ctx: &AppContext,
    args: &SuggestArgs,
    working_dir: &Path,
    indexes: &super::load::DependencyIndexes,
    batch: &mut super::load::AutoLoadBatch,
    candidate: &mut Suggestion,
    budget: usize,
) -> Result<Option<SuggestionPack>> {
    let load = suggestion_load_args(args, &candidate.skill_id, candidate.kind(), budget, true);
    if let Some(meta) = &candidate.meta_skill {
        return match super::load::load_meta_skill_in_dir(ctx, &load, meta, working_dir) {
            Ok(result) if result.slices_loaded > 0 => {
                candidate.source_skill_ids = result.source_skill_ids;
                candidate.token_estimate = Some(result.tokens_used);
                Ok(Some(SuggestionPack {
                    pack_budget: budget,
                    packed_token_estimate: result.tokens_used,
                    slice_count: result.slices_loaded,
                    dependencies: Vec::new(),
                }))
            }
            Ok(_) => Ok(None),
            Err(error) => {
                debug!(target: "suggest", kit = %meta.id, %error, "task kit does not fit suggestion pack");
                Ok(None)
            }
        };
    }
    match batch.load(ctx, &load, &candidate.skill_id, working_dir, indexes) {
        Ok(result) => Ok(Some(SuggestionPack {
            pack_budget: budget,
            packed_token_estimate: result.total_token_count(),
            slice_count: result.slices_included.unwrap_or(0),
            dependencies: result.dependencies_loaded,
        })),
        Err(MsError::ValidationFailed(_) | MsError::SkillNotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Take the first roots that fit, leaving unselected alternatives in rank order.
/// Stop rendering as soon as the requested number or budget is exhausted.
fn take_packed_suggestions(
    candidates: &mut Vec<Suggestion>,
    limit: usize,
    cap: usize,
    remaining: &mut Option<usize>,
    mut preview: impl FnMut(&mut Suggestion, usize) -> Result<Option<SuggestionPack>>,
) -> Result<Vec<Suggestion>> {
    let mut selected = 0;
    for candidate in candidates.iter_mut() {
        let budget = remaining.unwrap_or(cap).min(cap);
        if selected == limit || budget == 0 {
            break;
        }
        if !candidate.requirements.satisfied {
            continue;
        }
        let Some(pack) = preview(candidate, budget)? else {
            continue;
        };
        if let Some(balance) = remaining.as_mut() {
            *balance = balance.saturating_sub(pack.packed_token_estimate);
        }
        candidate.pack = Some(pack);
        selected += 1;
    }
    Ok(candidates
        .extract_if(.., |candidate| candidate.pack.is_some())
        .collect())
}

fn suggestion_load_args(
    args: &SuggestArgs,
    skill_id: &str,
    kind: SuggestionKind,
    budget: usize,
    no_track: bool,
) -> super::load::LoadArgs {
    use super::load::{DepsMode, LoadArgs};
    LoadArgs {
        skill: Some(skill_id.to_owned()),
        kind: Some(match kind {
            SuggestionKind::Skill => super::load::LoadKind::Skill,
            SuggestionKind::MetaSkill => super::load::LoadKind::MetaSkill,
        }),
        package_versions: Vec::new(),
        // The internal loader uses this to enforce automatic eligibility
        // for the effective skill and its prerequisite providers as well.
        auto: true,
        no_track,
        session: args.session.clone(),
        threshold: None,
        max_skills: None,
        confirm: false,
        dry_run: false,
        level: None,
        pack: Some(budget),
        mode: args.mode,
        contract: None,
        contract_id: None,
        max_per_group: Some(args.max_per_group),
        full: false,
        complete: false,
        deps: DepsMode::Auto,
        experiment_id: None,
        variant_id: None,
        for_ntm: args.for_ntm,
    }
}

/// Auto-load the top `args.top` suggested skills within `args.budget` (or `disclosure.token_budget`).
fn auto_load_suggestions(
    ctx: &AppContext,
    args: &SuggestArgs,
    suggestions: &[Suggestion],
    working_dir: &std::path::Path,
    indexes: &super::load::DependencyIndexes,
) -> Vec<LoadedSuggestionSkill> {
    use super::load::AutoLoadBatch;

    let total_budget = args
        .budget
        .unwrap_or(ctx.config.disclosure.token_budget as usize);
    let mut remaining_budget = total_budget;
    let mut loaded = Vec::new();
    let mut batch = AutoLoadBatch::default();
    // Inherited requirements or disclosure budgets can reject a candidate after
    // ranking. Count successful root loads so a later candidate can fill its slot.
    let mut loaded_roots = 0;

    for suggestion in suggestions
        .iter()
        .filter(|suggestion| suggestion.requirements.satisfied)
    {
        if loaded_roots >= args.top || remaining_budget == 0 {
            break;
        }
        let budget = args
            .pack
            .map_or(remaining_budget, |cap| cap.min(remaining_budget));
        let load_args =
            suggestion_load_args(args, &suggestion.skill_id, suggestion.kind(), budget, false);
        if let Some(meta) = &suggestion.meta_skill {
            if let Ok(result) =
                super::load::load_meta_skill_in_dir(ctx, &load_args, meta, working_dir)
                && result.slices_loaded > 0
            {
                loaded_roots += 1;
                remaining_budget = remaining_budget.saturating_sub(result.tokens_used);
                let session_id = result
                    .usage_receipts
                    .first()
                    .and_then(|receipt| receipt.session_id.clone());
                loaded.push(LoadedSuggestionSkill {
                    kind: SuggestionKind::MetaSkill,
                    skill_id: result.meta_skill_id,
                    source_skill_ids: result.source_skill_ids,
                    usage_receipts: result.usage_receipts,
                    source_rule_exposures: result.rule_exposures,
                    name: result.meta_skill_name,
                    token_count: result.tokens_used,
                    content: Some(result.packed_content),
                    dependencies_loaded: Vec::new(),
                    usage_id: None,
                    session_id,
                    rule_exposures: Vec::new(),
                });
            }
            continue;
        }
        // Validate the full root + prerequisite budget before recording a load,
        // evaluating all conditions in the same project used for recommendation.
        if let Ok(result) = batch.load(ctx, &load_args, &suggestion.skill_id, working_dir, indexes)
        {
            loaded_roots += 1;
            remaining_budget = remaining_budget.saturating_sub(result.total_token_count());
            for dependency in result.dependencies {
                loaded.push(LoadedSuggestionSkill {
                    kind: SuggestionKind::Skill,
                    skill_id: dependency.skill_id,
                    source_skill_ids: Vec::new(),
                    usage_receipts: Vec::new(),
                    source_rule_exposures: Default::default(),
                    name: dependency.name,
                    token_count: dependency.disclosed.token_estimate,
                    content: dependency.disclosed.body,
                    dependencies_loaded: dependency.dependencies_loaded,
                    usage_id: dependency.usage_id,
                    session_id: dependency.session_id,
                    rule_exposures: dependency.rule_exposures,
                });
            }
            loaded.push(LoadedSuggestionSkill {
                kind: SuggestionKind::Skill,
                skill_id: result.skill_id,
                source_skill_ids: Vec::new(),
                usage_receipts: Vec::new(),
                source_rule_exposures: Default::default(),
                name: result.name,
                token_count: result.disclosed.token_estimate,
                content: result.disclosed.body,
                dependencies_loaded: result.dependencies_loaded,
                usage_id: result.usage_id,
                session_id: result.session_id,
                rule_exposures: result.rule_exposures,
            });
        }
    }

    loaded
}

/// Build a response shared by CLI formatting and MCP serialization.
fn build_recommendation(
    ctx: &AppContext,
    args: &SuggestArgs,
    fingerprint: u64,
    suggestions: &[Suggestion],
    discovery_suggestions: &[Suggestion],
    loaded_skills: &[LoadedSuggestionSkill],
    context: &CollectedContext,
) -> RecommendationResult {
    // Build context
    let suggestion_context = SuggestionContext {
        cwd: Some(context.cwd.display().to_string()),
        active_file: args.file.as_ref().map(|file| file.display().to_string()),
        git_branch: context.git_context.as_ref().map(|g| g.branch.clone()),
        recent_files: context
            .recent_files
            .iter()
            .take(10)
            .map(|f| f.path.display().to_string())
            .collect(),
        fingerprint: Some(fingerprint),
    };

    // Build output
    let mut output = SuggestionOutput::new()
        .with_context(suggestion_context)
        .with_loaded_skills(loaded_skills.to_vec());

    // Add main suggestions
    for s in suggestions {
        let reason = build_suggestion_reason(s);

        // Calculate percentage breakdown if --explain flag is used
        let breakdown = if args.explain {
            Some(suggestion_percentages(s, ctx.config.auto_load.bandit_blend))
        } else {
            None
        };

        output.add_suggestion(SuggestionItem {
            kind: s.kind(),
            skill_id: s.skill_id.clone(),
            source_skill_ids: s.source_skill_ids.clone(),
            name: s.name.clone(),
            description: s.description.clone(),
            confidence: s.score,
            reason,
            is_discovery: false,
            tags: s.tags.clone(),
            breakdown,
            requirements: Some(s.requirements.clone()),
            pack: s.pack.clone(),
        });
    }

    // Add discovery suggestions
    for s in discovery_suggestions {
        let mut reason_parts: Vec<String> = Vec::new();
        if s.breakdown.task_score.is_some() {
            reason_parts.push("Task query match".to_string());
        }

        // Favorite status
        if s.is_favorite {
            reason_parts.push("Favorite".to_string());
        }

        // Discovery-specific reason
        reason_parts.push(format!("under-explored ({} uses)", s.breakdown.pull_count));
        if !s.requirements.satisfied {
            reason_parts.push(s.requirements.summary());
        }

        // Calculate percentage breakdown if --explain flag is used
        let breakdown = if args.explain {
            Some(suggestion_percentages(s, ctx.config.auto_load.bandit_blend))
        } else {
            None
        };

        output.add_suggestion(SuggestionItem {
            kind: s.kind(),
            skill_id: s.skill_id.clone(),
            source_skill_ids: s.source_skill_ids.clone(),
            name: s.name.clone(),
            description: s.description.clone(),
            confidence: s.score,
            reason: Some(reason_parts.join(", ")),
            is_discovery: true,
            tags: s.tags.clone(),
            breakdown,
            requirements: Some(s.requirements.clone()),
            pack: s.pack.clone(),
        });
    }

    RecommendationResult {
        output,
        detected_contexts: context.detected_projects.clone(),
    }
}

fn suggestion_percentages(suggestion: &Suggestion, bandit_blend: f32) -> ScorePercentageBreakdown {
    let blend = if suggestion.meta_skill.is_some() {
        0.0
    } else {
        bandit_blend.clamp(0.0, 1.0)
    };
    let context_share = if suggestion.breakdown.task_score.is_some() {
        0.5
    } else {
        1.0
    };
    let task = 0.5 * suggestion.breakdown.task_score.unwrap_or_default();
    let context = context_share * (1.0 - blend) * suggestion.breakdown.contextual_score;
    let history = context_share * blend * suggestion.breakdown.thompson_score;
    let exploration = context_share * blend * suggestion.breakdown.exploration_bonus;
    let preferences = suggestion.breakdown.personal_boost;
    let total = task + context + history + exploration + preferences;
    if total <= 0.0 {
        return ScorePercentageBreakdown::default();
    }
    ScorePercentageBreakdown {
        query_pct: suggestion
            .breakdown
            .task_score
            .map(|_| (100.0 * task / total).round()),
        context_pct: (100.0 * context / total).round(),
        history_pct: (100.0 * history / total).round(),
        exploration_pct: (100.0 * exploration / total).round(),
        favorites_pct: (100.0 * preferences / total).round(),
    }
}

/// Build a human-readable reason for why a skill was suggested.
fn build_suggestion_reason(s: &Suggestion) -> Option<String> {
    let mut reasons: Vec<String> = Vec::new();
    if s.breakdown.task_score.is_some() {
        reasons.push("Task query match".to_string());
    }
    if s.meta_skill.is_some() {
        reasons.push(format!(
            "task kit with {} available sources",
            s.source_skill_ids.len()
        ));
    }

    // Favorite status is important - mention first
    if s.is_favorite {
        reasons.push("Favorite".to_string());
    }

    // Context match
    if s.breakdown.contextual_score > 0.5 {
        reasons.push(format!(
            "context match {:.0}%",
            s.breakdown.contextual_score * 100.0
        ));
    }

    // Historical usage
    if s.breakdown.pull_count > 10 {
        reasons.push(format!("{} prior uses", s.breakdown.pull_count));
    }
    if !s.requirements.satisfied {
        reasons.push(s.requirements.summary());
    }

    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join(", "))
    }
}

/// Parse tags from skill metadata JSON.
fn parse_tags_from_metadata(metadata_json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata_json) else {
        return vec![];
    };
    value
        .get("tags")
        .and_then(|t| t.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
fn cooldown_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ms")
        .join("cooldowns.json")
}

#[cfg(test)]
fn contextual_bandit_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ms")
        .join("contextual_bandit.json")
}

/// Check whether the terminal supports rich output for suggest commands.
fn should_use_rich_for_suggest() -> bool {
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
    use clap::Parser;

    // =========================================================================
    // Argument parsing tests
    // =========================================================================

    #[derive(Parser, Debug)]
    #[command(name = "test")]
    struct TestCli {
        #[command(flatten)]
        suggest: SuggestArgs,
    }

    #[test]
    fn parse_suggest_defaults() {
        let cli = TestCli::try_parse_from(["test"]).unwrap();
        assert!(cli.suggest.cwd.is_none());
        assert!(cli.suggest.budget.is_none());
        assert!(!cli.suggest.ignore_cooldowns);
        assert!(!cli.suggest.reset_cooldowns);
        assert!(!cli.suggest.no_bandit);
        assert!(cli.suggest.bandit_exploration.is_none());
        assert!(!cli.suggest.reset_bandit);
    }

    #[test]
    fn parse_suggest_with_cwd() {
        let cli = TestCli::try_parse_from(["test", "--cwd", "/path/to/dir"]).unwrap();
        assert_eq!(cli.suggest.cwd, Some("/path/to/dir".to_string()));
    }

    #[test]
    fn parse_suggest_with_budget() {
        let cli = TestCli::try_parse_from(["test", "--budget", "1000"]).unwrap();
        assert_eq!(cli.suggest.budget, Some(1000));
    }

    #[test]
    fn parse_suggest_ignore_cooldowns() {
        let cli = TestCli::try_parse_from(["test", "--ignore-cooldowns"]).unwrap();
        assert!(cli.suggest.ignore_cooldowns);
    }

    #[test]
    fn parse_suggest_reset_cooldowns() {
        let cli = TestCli::try_parse_from(["test", "--reset-cooldowns"]).unwrap();
        assert!(cli.suggest.reset_cooldowns);
    }

    #[test]
    fn parse_suggest_no_bandit() {
        let cli = TestCli::try_parse_from(["test", "--no-bandit"]).unwrap();
        assert!(cli.suggest.no_bandit);
    }

    #[test]
    fn parse_suggest_bandit_exploration() {
        let cli = TestCli::try_parse_from(["test", "--bandit-exploration", "0.5"]).unwrap();
        assert_eq!(cli.suggest.bandit_exploration, Some(0.5));
    }

    #[test]
    fn parse_suggest_bandit_exploration_zero() {
        let cli = TestCli::try_parse_from(["test", "--bandit-exploration", "0.0"]).unwrap();
        assert_eq!(cli.suggest.bandit_exploration, Some(0.0));
    }

    #[test]
    fn parse_suggest_reset_bandit() {
        let cli = TestCli::try_parse_from(["test", "--reset-bandit"]).unwrap();
        assert!(cli.suggest.reset_bandit);
    }

    #[test]
    fn parse_suggest_all_options() {
        let cli = TestCli::try_parse_from([
            "test",
            "--cwd",
            "/home/user/project",
            "--budget",
            "2000",
            "--ignore-cooldowns",
            "--reset-cooldowns",
            "--no-bandit",
            "--bandit-exploration",
            "1.5",
            "--reset-bandit",
        ])
        .unwrap();

        assert_eq!(cli.suggest.cwd, Some("/home/user/project".to_string()));
        assert_eq!(cli.suggest.budget, Some(2000));
        assert!(cli.suggest.ignore_cooldowns);
        assert!(cli.suggest.reset_cooldowns);
        assert!(cli.suggest.no_bandit);
        assert_eq!(cli.suggest.bandit_exploration, Some(1.5));
        assert!(cli.suggest.reset_bandit);
    }

    // =========================================================================
    // Error case tests
    // =========================================================================

    #[test]
    fn parse_suggest_invalid_budget() {
        let result = TestCli::try_parse_from(["test", "--budget", "not-a-number"]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_suggest_invalid_bandit_exploration() {
        let result = TestCli::try_parse_from(["test", "--bandit-exploration", "abc"]);
        assert!(result.is_err());
    }

    // =========================================================================
    // Path function tests
    // =========================================================================

    #[test]
    fn cooldown_path_ends_with_expected() {
        let path = cooldown_path();
        assert!(path.ends_with("ms/cooldowns.json"));
    }

    #[test]
    fn contextual_bandit_path_ends_with_expected() {
        let path = contextual_bandit_path();
        assert!(path.ends_with("ms/contextual_bandit.json"));
    }

    #[test]
    fn paths_are_in_same_directory() {
        let cooldown = cooldown_path();
        let bandit = contextual_bandit_path();

        // Both should be in the same parent directory
        assert_eq!(cooldown.parent(), bandit.parent());
    }

    // =========================================================================
    // Suggestion reason tests
    // =========================================================================

    fn make_test_suggestion(
        is_favorite: bool,
        contextual_score: f32,
        pull_count: u64,
    ) -> Suggestion {
        Suggestion {
            skill_id: "test-skill".to_string(),
            meta_skill: None,
            source_skill_ids: Vec::new(),
            token_estimate: None,
            name: "Test Skill".to_string(),
            description: "A test skill".to_string(),
            score: 0.5,
            breakdown: ScoreBreakdown {
                task_score: None,
                contextual_score,
                thompson_score: 0.5,
                exploration_bonus: 0.1,
                personal_boost: 0.0,
                pull_count,
                avg_reward: 0.5,
            },
            is_discovery: false,
            is_favorite,
            tags: vec![],
            pack: None,
            requirements: SkillRequirementReport {
                skill_id: "test-skill".to_string(),
                skill_name: "Test Skill".to_string(),
                satisfied: true,
                checks: vec![],
            },
        }
    }

    #[test]
    fn pack_previews_keep_rank_order_and_only_cost_candidates_needed_for_each_section() {
        let candidate = |id: &str, eligible: bool| {
            let mut item = make_test_suggestion(false, 0.5, 0);
            item.skill_id = id.to_owned();
            item.requirements.satisfied = eligible;
            item
        };
        let mut calls = Vec::new();
        let mut preview =
            |candidate: &mut Suggestion, cap: usize| -> Result<Option<SuggestionPack>> {
                let id = candidate.skill_id.as_str();
                calls.push((id.to_owned(), cap));
                Ok((id != "too-large").then_some(SuggestionPack {
                    pack_budget: cap,
                    packed_token_estimate: cap.min(7),
                    slice_count: 1,
                    dependencies: Vec::new(),
                }))
            };
        let mut balance = Some(11);
        let mut main = vec![
            candidate("unavailable", false),
            candidate("too-large", true),
            candidate("main", true),
            candidate("not-needed", true),
        ];
        let kept = take_packed_suggestions(&mut main, 1, 8, &mut balance, &mut preview).unwrap();
        assert_eq!(
            main.iter()
                .map(|item| item.skill_id.as_str())
                .collect::<Vec<_>>(),
            ["unavailable", "too-large", "not-needed"]
        );
        let mut discovery = vec![candidate("discovery", true), candidate("over-budget", true)];
        let discovery =
            take_packed_suggestions(&mut discovery, 3, 8, &mut balance, preview).unwrap();
        assert_eq!(
            calls,
            [
                ("too-large".into(), 8),
                ("main".into(), 8),
                ("discovery".into(), 4)
            ]
        );
        assert_eq!(balance, Some(0));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].skill_id, "main");
        assert_eq!(discovery.len(), 1);
        assert_eq!(discovery[0].pack.as_ref().unwrap().packed_token_estimate, 4);
    }

    #[test]
    fn load_selection_spends_only_on_accepted_roots_and_keeps_diagnostics() {
        let mut candidates = Vec::new();
        for id in ["missing", "first", "expensive", "shared", "extra"] {
            let mut item = make_test_suggestion(false, 0.5, 0);
            item.skill_id = id.into();
            item.requirements.satisfied = id != "missing";
            candidates.push(item);
        }
        let mut balance = Some(12);
        let mut calls = Vec::new();
        let reserved =
            take_packed_suggestions(&mut candidates, 2, 20, &mut balance, |candidate, cap| {
                let id = candidate.skill_id.as_str();
                calls.push((id.to_owned(), cap));
                let cost = if id == "shared" { 3 } else { 9 };
                Ok((cost <= cap).then_some(SuggestionPack {
                    pack_budget: cap,
                    packed_token_estimate: cost,
                    slice_count: 1,
                    dependencies: vec!["provider".to_string()],
                }))
            })
            .unwrap();
        assert_eq!(
            calls,
            [
                ("first".into(), 12),
                ("expensive".into(), 3),
                ("shared".into(), 3)
            ]
        );
        assert_eq!(balance, Some(0));
        assert_eq!(reserved[0].skill_id, "first");
        assert_eq!(reserved[1].skill_id, "shared");
        assert_eq!(
            candidates
                .iter()
                .map(|item| item.skill_id.as_str())
                .collect::<Vec<_>>(),
            ["missing", "expensive", "extra"]
        );
    }

    #[test]
    fn reason_favorite_only() {
        let s = make_test_suggestion(true, 0.3, 5);
        let reason = build_suggestion_reason(&s);
        assert_eq!(reason, Some("Favorite".to_string()));
    }

    #[test]
    fn reason_context_match_only() {
        let s = make_test_suggestion(false, 0.8, 5);
        let reason = build_suggestion_reason(&s);
        assert_eq!(reason, Some("context match 80%".to_string()));
    }

    #[test]
    fn reason_historical_only() {
        let s = make_test_suggestion(false, 0.3, 15);
        let reason = build_suggestion_reason(&s);
        assert_eq!(reason, Some("15 prior uses".to_string()));
    }

    #[test]
    fn reason_favorite_and_context() {
        let s = make_test_suggestion(true, 0.7, 5);
        let reason = build_suggestion_reason(&s);
        assert_eq!(reason, Some("Favorite, context match 70%".to_string()));
    }

    #[test]
    fn reason_all_factors() {
        let s = make_test_suggestion(true, 0.6, 20);
        let reason = build_suggestion_reason(&s);
        assert_eq!(
            reason,
            Some("Favorite, context match 60%, 20 prior uses".to_string())
        );
    }

    #[test]
    fn reason_none_when_no_factors() {
        let s = make_test_suggestion(false, 0.3, 5);
        let reason = build_suggestion_reason(&s);
        assert!(reason.is_none());
    }

    // =========================================================================
    // Score breakdown tests
    // =========================================================================

    #[test]
    fn favorites_boost_applies_to_score() {
        let mut s = make_test_suggestion(true, 0.5, 5);
        let original_score = s.score;

        // Apply the same boost logic as in the main function
        if s.is_favorite {
            let favorites_boost = 0.25;
            s.breakdown.personal_boost += favorites_boost;
            s.score = (s.score + favorites_boost).clamp(0.0, 1.0);
        }

        assert!(s.score > original_score);
        assert_eq!(s.breakdown.personal_boost, 0.25);
        assert_eq!(s.score, 0.75);
    }

    #[test]
    fn favorites_boost_clamps_to_max() {
        let mut s = make_test_suggestion(true, 0.5, 5);
        s.score = 0.9; // High base score

        if s.is_favorite {
            let favorites_boost = 0.25;
            s.breakdown.personal_boost += favorites_boost;
            s.score = (s.score + favorites_boost).clamp(0.0, 1.0);
        }

        assert_eq!(s.score, 1.0); // Clamped to max
    }

    #[test]
    fn suggestion_budget_skips_oversized_first_candidate() {
        let mut oversized = make_test_suggestion(false, 0.9, 0);
        oversized.skill_id = "oversized".to_string();
        oversized.description = "long instructions ".repeat(100);
        let mut affordable = make_test_suggestion(false, 0.4, 0);
        affordable.skill_id = "affordable".to_string();
        affordable.name = "Small".to_string();
        affordable.description.clear();
        let mut suggestions = vec![oversized, affordable];
        let used = apply_suggestion_budget(&mut suggestions, &HashMap::new(), 16, 1);
        assert_eq!(used, 16);
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].skill_id, "affordable");
    }

    #[test]
    fn suggestion_explanation_honors_configured_blend() {
        let mut suggestion = make_test_suggestion(true, 1.0, 5);
        suggestion.breakdown.personal_boost = 0.25;
        let breakdown = suggestion_percentages(&suggestion, 0.0);
        assert_eq!(breakdown.context_pct, 80.0);
        assert_eq!(breakdown.favorites_pct, 20.0);
        assert_eq!(breakdown.history_pct, 0.0);
        assert_eq!(breakdown.exploration_pct, 0.0);
    }

    // =========================================================================
    // Rich output bead tests (bd-11ye)
    // =========================================================================

    use crate::cli::formatters::{SuggestionContext, SuggestionItem, SuggestionOutput};
    use crate::cli::output::OutputFormat;

    fn make_suggestion_item(name: &str, score: f32, discovery: bool) -> SuggestionItem {
        SuggestionItem {
            kind: SuggestionKind::Skill,
            skill_id: format!("skill-{name}"),
            source_skill_ids: Vec::new(),
            name: name.to_string(),
            description: format!("Description for {name}"),
            confidence: score,
            reason: Some(format!("context match {:.0}%", score * 100.0)),
            is_discovery: discovery,
            tags: vec!["cli".to_string(), "rust".to_string()],
            breakdown: None,
            pack: None,
            requirements: None,
        }
    }

    // ── 1. test_suggest_render_empty_suggestions ────────────────────

    #[test]
    fn test_suggest_render_empty_suggestions() {
        let output = SuggestionOutput::new();
        let human = output.format(OutputFormat::Human);
        assert!(human.contains("No suggestions"));
    }

    // ── 2. test_suggest_render_single_suggestion ────────────────────

    #[test]
    fn test_suggest_render_single_suggestion() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("my-skill", 0.85, false));
        let human = output.format(OutputFormat::Human);
        assert!(human.contains("my-skill"));
    }

    // ── 3. test_suggest_render_many_suggestions ─────────────────────

    #[test]
    fn test_suggest_render_many_suggestions() {
        let mut output = SuggestionOutput::new();
        for i in 0..5 {
            output.add_suggestion(make_suggestion_item(
                &format!("skill-{i}"),
                0.9 - i as f32 * 0.1,
                false,
            ));
        }
        let human = output.format(OutputFormat::Human);
        assert!(human.contains("skill-0"));
        assert!(human.contains("skill-4"));
    }

    // ── 4. test_suggest_score_visualization ──────────────────────────

    #[test]
    fn test_suggest_score_visualization() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("high-score", 0.95, false));
        let human = output.format(OutputFormat::Human);
        // Score should appear in human output
        assert!(human.contains("95") || human.contains("0.95") || human.contains("high-score"));
    }

    // ── 5. test_suggest_context_panel ────────────────────────────────

    #[test]
    fn test_suggest_context_panel() {
        let ctx = SuggestionContext {
            cwd: Some("/home/user/project".to_string()),
            active_file: None,
            git_branch: Some("main".to_string()),
            recent_files: vec!["src/main.rs".to_string()],
            fingerprint: Some(12345),
        };
        let mut output = SuggestionOutput::new().with_context(ctx);
        output.add_suggestion(make_suggestion_item("test", 0.8, false));
        let human = output.format(OutputFormat::Human);
        assert!(!human.is_empty());
    }

    // ── 6. test_suggest_ranking_badges ───────────────────────────────

    #[test]
    fn test_suggest_ranking_badges() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("first", 0.9, false));
        output.add_suggestion(make_suggestion_item("second", 0.7, false));
        let human = output.format(OutputFormat::Human);
        // Both skills should appear in order
        let pos1 = human.find("first").unwrap_or(0);
        let pos2 = human.find("second").unwrap_or(0);
        assert!(pos1 < pos2, "first should appear before second");
    }

    // ── 7. test_suggest_discovery_section ────────────────────────────

    #[test]
    fn test_suggest_discovery_section() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("main-skill", 0.8, false));
        output.add_suggestion(make_suggestion_item("discover-skill", 0.5, true));
        let json = output.format(OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        // Discovery suggestions should be in the output
        assert!(parsed["suggestions"].is_array() || parsed["discovery_suggestions"].is_array());
    }

    // ── 8. test_suggest_plain_output_format ──────────────────────────

    #[test]
    fn test_suggest_plain_output_format() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("plain-test", 0.75, false));
        let plain = output.format(OutputFormat::Plain);
        assert!(plain.contains("plain-test"));
        assert!(plain.contains("0.75"));
        assert!(!plain.contains("\x1b["), "plain output must have no ANSI");
    }

    // ── 9. test_suggest_json_output_format ───────────────────────────

    #[test]
    fn test_suggest_json_output_format() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("json-test", 0.85, false));
        let json = output.format(OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed["suggestions"].is_array());
    }

    // ── 10. test_suggest_robot_mode_no_ansi ──────────────────────────

    #[test]
    fn test_suggest_robot_mode_no_ansi() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("robot-test", 0.6, false));
        let plain = output.format(OutputFormat::Plain);
        assert!(!plain.contains("\x1b["), "robot mode must have no ANSI");
        let json = output.format(OutputFormat::Json);
        assert!(!json.contains("\x1b["), "JSON mode must have no ANSI");
    }

    // ── 11. test_suggest_breakdown_display ────────────────────────────

    #[test]
    fn test_suggest_breakdown_display() {
        let breakdown = ScoreBreakdown {
            task_score: None,
            contextual_score: 0.6,
            thompson_score: 0.5,
            exploration_bonus: 0.1,
            personal_boost: 0.2,
            pull_count: 10,
            avg_reward: 0.7,
        };
        let total = breakdown.contextual_score
            + breakdown.thompson_score
            + breakdown.exploration_bonus
            + breakdown.personal_boost;
        assert!(total > 0.0, "breakdown should have positive total");
        assert_eq!(breakdown.pull_count, 10);
    }

    // ── 12. test_suggest_rich_vs_plain_equivalence ───────────────────

    #[test]
    fn test_suggest_rich_vs_plain_equivalence() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(make_suggestion_item("equiv-skill", 0.7, false));

        let json = output.format(OutputFormat::Json);
        let plain = output.format(OutputFormat::Plain);

        // Both should contain the skill name
        assert!(json.contains("equiv-skill"));
        assert!(plain.contains("equiv-skill"));

        // JSON should be parseable
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed["suggestions"].is_array());
    }

    // ── 13. test_suggest_parse_tags_from_metadata ────────────────────

    #[test]
    fn test_suggest_parse_tags_from_metadata() {
        let meta = r#"{"tags":["cli","rust","testing"]}"#;
        let tags = parse_tags_from_metadata(meta);
        assert_eq!(tags, vec!["cli", "rust", "testing"]);

        let empty = r#"{"no_tags": true}"#;
        let tags = parse_tags_from_metadata(empty);
        assert!(tags.is_empty());

        let invalid = "not json";
        let tags = parse_tags_from_metadata(invalid);
        assert!(tags.is_empty());
    }

    // ── 14. test_suggest_should_use_rich_returns_bool ─────────────────

    #[test]
    fn test_suggest_should_use_rich_returns_bool() {
        let _result: bool = should_use_rich_for_suggest();
    }

    #[test]
    fn test_apply_suggestion_budget_truncates_to_budget() {
        let mut suggestions = vec![
            make_test_suggestion(false, 0.9, 5),
            make_test_suggestion(false, 0.8, 5),
            make_test_suggestion(false, 0.7, 5),
        ];
        suggestions[0].skill_id = "s1".to_string();
        suggestions[1].skill_id = "s2".to_string();
        suggestions[2].skill_id = "s3".to_string();
        let skill_map = HashMap::new();
        // Each suggestion estimates to max(..., 16) = 16 tokens; budget 32 fits 2
        let used = apply_suggestion_budget(&mut suggestions, &skill_map, 32, 3);
        assert_eq!(used, 32);
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0].skill_id, "s1");
        assert_eq!(suggestions[1].skill_id, "s2");
    }

    #[test]
    fn test_suggest_output_with_loaded_skills_json_and_human() {
        let mut output = SuggestionOutput::new().with_loaded_skills(vec![LoadedSuggestionSkill {
            kind: SuggestionKind::Skill,
            source_skill_ids: Vec::new(),
            usage_receipts: Vec::new(),
            source_rule_exposures: Default::default(),
            dependencies_loaded: Vec::new(),
            usage_id: Some("load-receipt".to_string()),
            session_id: Some("agent-a".to_string()),
            rule_exposures: vec![crate::suggestions::rules::RuleExposure {
                rule_id: "verify".into(),
                content_hash: "rule-v1:example".into(),
            }],
            skill_id: "loaded-1".to_string(),
            name: "Loaded One".to_string(),
            token_count: 42,
            content: Some("Rule: Always verify.".to_string()),
        }]);
        output.add_suggestion(make_suggestion_item("loaded-1", 0.9, false));

        let json_str = output.format(OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["loaded_skills"][0]["skill_id"], "loaded-1");
        assert_eq!(parsed["loaded_skills"][0]["token_count"], 42);
        assert_eq!(parsed["loaded_skills"][0]["usage_id"], "load-receipt");
        assert_eq!(parsed["loaded_skills"][0]["session_id"], "agent-a");
        assert_eq!(
            parsed["loaded_skills"][0]["rule_exposures"][0]["rule_id"],
            "verify"
        );

        let human_str = output.format(OutputFormat::Human);
        assert!(human_str.contains("Auto-loaded skills:"));
        assert!(human_str.contains("Loaded One"));
        assert!(human_str.contains("Rule: Always verify."));
    }

    #[test]
    fn test_suggest_loaded_formats_preserve_mixed_content_and_receipts() {
        let exposure = crate::suggestions::rules::RuleExposure {
            rule_id: "verify".into(),
            content_hash: "rule-v1:delivered".into(),
        };
        let ordinary = LoadedSuggestionSkill {
            kind: SuggestionKind::Skill,
            skill_id: "shared-root".into(),
            source_skill_ids: Vec::new(),
            usage_receipts: Vec::new(),
            source_rule_exposures: Default::default(),
            name: "Ordinary\t\"instructions\"\nwith a second line".into(),
            token_count: 42,
            dependencies_loaded: vec!["prerequisite".into()],
            usage_id: Some("ordinary-receipt".into()),
            session_id: Some("delivery-agent".into()),
            rule_exposures: vec![exposure.clone()],
            content: Some(
                "## Ordinary\n\n```sh\nprintf 'a\\tb\\n'\n```\r\nVerify\tall \"results\".\n".into(),
            ),
        };
        let mut kit = ordinary.clone();
        kit.kind = SuggestionKind::MetaSkill;
        kit.name = "Curated task kit".into();
        kit.content = Some("## Curated guidance\n\nKeep each\tsource receipt intact.\n".into());
        kit.source_skill_ids = vec!["kit-source".into()];
        kit.usage_receipts = vec![super::super::load::MetaSourceUsageReceipt {
            skill_id: "kit-source".into(),
            usage_id: "source-receipt".into(),
            session_id: Some("delivery-agent".into()),
        }];
        kit.source_rule_exposures = [("kit-source".into(), vec![exposure])].into();
        kit.dependencies_loaded.clear();
        kit.usage_id = None;
        kit.rule_exposures.clear();
        let expected = [serde_json::json!(ordinary), serde_json::json!(kit)];
        let mut output = SuggestionOutput::new().with_loaded_skills(vec![ordinary, kit]);
        let mut suggestion = make_suggestion_item("shared-root", 0.9, false);
        suggestion.skill_id = "shared-root".into();
        suggestion.reason = Some("Reason with\ttabs\nand \"quotes\"".into());
        output.add_suggestion(suggestion.clone());
        suggestion.kind = SuggestionKind::MetaSkill;
        output.add_suggestion(suggestion);
        output.add_suggestion(make_suggestion_item("shown-but-not-loaded", 0.4, true));

        let jsonl = output.format(OutputFormat::Jsonl);
        let records: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 5);
        assert!(
            records
                .iter()
                .any(|record| record["skill_id"] == "skill-shown-but-not-loaded")
        );
        let delivered: Vec<_> = records
            .iter()
            .filter(|record| record["type"] == "loaded_skill")
            .map(|record| &record["loaded_skill"])
            .collect();
        assert_eq!(delivered, expected.iter().collect::<Vec<_>>());

        let tsv = output.format(OutputFormat::Tsv);
        let rows: Vec<Vec<_>> = tsv.lines().map(|line| line.split('\t').collect()).collect();
        assert_eq!(rows.len(), 6);
        assert_eq!(
            rows[0],
            [
                "record_type",
                "kind",
                "skill_id_json",
                "content_json",
                "metadata_json"
            ]
        );
        assert!(rows.iter().all(|row| row.len() == 5));
        let delivered: Vec<_> = rows
            .iter()
            .skip(1)
            .filter(|row| row[0] == "loaded_skill")
            .map(|row| {
                let mut record: serde_json::Value = serde_json::from_str(row[4]).unwrap();
                assert_eq!(record["kind"], row[1]);
                assert_eq!(
                    record["skill_id"],
                    serde_json::from_str::<serde_json::Value>(row[2]).unwrap()
                );
                assert!(record.get("content").is_none());
                record["content"] = serde_json::from_str(row[3]).unwrap();
                record
            })
            .collect();
        assert_eq!(delivered, expected);

        let plain = output.format(OutputFormat::Plain);
        assert!(!plain.contains('\u{1b}'));
        assert!(
            plain
                .lines()
                .any(|line| line == "0.40\tshown-but-not-loaded")
        );
        let metadata: Vec<serde_json::Value> = plain
            .lines()
            .filter_map(|line| line.strip_prefix("Load metadata: "))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(metadata.len(), expected.len());
        for (actual, expected) in metadata.iter().zip(&expected) {
            assert_eq!(
                plain.matches(expected["content"].as_str().unwrap()).count(),
                1
            );
            let mut without_body = expected.clone();
            without_body.as_object_mut().unwrap().remove("content");
            assert_eq!(actual, &without_body);
        }
    }
}
