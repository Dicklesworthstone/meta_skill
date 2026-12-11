//! Recoverable publication of feedback and its learned recommendation state.

use serde::{Deserialize, Serialize};

use crate::app::AppContext;
use crate::core::recovery::atomic_write;
use crate::error::{MsError, Result};
use crate::storage::{
    GlobalLock,
    sqlite::{SkillFeedbackRecord, SkillLoadRecord, SkillUsageReceipt},
};

use super::bandit::{ContextualBandit, Reward, SignalBandit, SkillFeedback};
use super::cooldown::SuggestionCooldownCache;
use super::tracking::{
    FeedbackCollector, FeedbackContext, InteractionType, SignalAttribution, cooldown_path,
    resolve_session_id,
};

const JOURNAL: &str = "pending-feedback.json";

/// Request selectors are resolved once; a receipt identifies an exact load even
/// when the same skill has since been used again or another agent is active.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FeedbackTarget<'a> {
    pub session_id: Option<&'a str>,
    pub usage_id: Option<&'a str>,
}

pub(crate) struct LoadObservation<'a> {
    pub skill_id: &'a str,
    pub project_path: Option<&'a str>,
    pub disclosure_level: u8,
    pub experiment_id: Option<&'a str>,
    pub variant_id: Option<&'a str>,
    pub context: Option<FeedbackContext>,
    pub session_id: Option<&'a str>,
    pub learn_from_selection: bool,
    pub rule_exposures: &'a [super::rules::RuleExposure],
    pub disclosure_key: Option<&'a str>,
    pub assignment: Option<&'a crate::storage::sqlite::TrialAssignment>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct UsageReceipt {
    pub usage_id: String,
    pub session_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct FeedbackResult {
    pub record: SkillFeedbackRecord,
    pub usage_id: Option<String>,
    pub session_id: Option<String>,
    pub replayed: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct OutcomeResult {
    pub skill_id: String,
    pub usage_id: Option<String>,
    pub session_id: Option<String>,
    pub replayed: bool,
}

#[derive(Default)]
struct ResolvedTarget {
    session_id: Option<String>,
    receipt: Option<SkillUsageReceipt>,
}

impl ResolvedTarget {
    fn resolve(ctx: &AppContext, skill_id: &str, target: FeedbackTarget<'_>) -> Result<Self> {
        let mut session_id = resolve_session_id(target.session_id)?;
        let receipt = if let Some(id) = target.usage_id {
            let receipt = ctx.db.get_usage_receipt(id)?.ok_or_else(|| {
                MsError::ValidationFailed(format!("usage receipt not found: {id}"))
            })?;
            if receipt.skill_id != skill_id {
                return Err(MsError::ValidationFailed(format!(
                    "usage receipt '{id}' belongs to skill '{}' instead of '{skill_id}'",
                    receipt.skill_id
                )));
            }
            if session_id.is_some() && receipt.session_id != session_id {
                return Err(MsError::ValidationFailed(format!(
                    "usage receipt '{id}' does not belong to the requested session"
                )));
            }
            // A portable receipt can select its own session when no session
            // selector (explicit or environmental) was supplied.
            session_id = receipt.session_id.clone();
            Some(receipt)
        } else {
            ctx.db
                .latest_usage_receipt(skill_id, session_id.as_deref())?
        };
        Ok(Self {
            session_id,
            receipt,
        })
    }

    fn receipt_id(&self) -> Option<&str> {
        self.receipt.as_ref().map(|receipt| receipt.id.as_str())
    }
}

/// Writers recover a pending observation before reading or replacing model files.
pub(crate) struct LearningGuard {
    _lock: GlobalLock,
}

impl LearningGuard {
    pub(crate) fn acquire(ctx: &AppContext) -> Result<Self> {
        let guard = Self {
            _lock: GlobalLock::acquire(&ctx.ms_root)?,
        };
        let path = ctx.ms_root.join(JOURNAL);
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(guard),
            Err(err) => return Err(err.into()),
        };
        if let Some(pending) = serde_json::from_slice::<Option<LearningUpdate>>(&raw)? {
            pending.publish(ctx)?;
        }
        Ok(guard)
    }

    /// Publish a suggestion round while holding the learning lock. The models,
    /// settled prior observations, newly shown suggestions and cooldowns form
    /// one recoverable update: no reward may be persisted without its tracking
    /// state. Missing snapshots preserve corrupt files or disabled learning.
    pub(crate) fn publish_recommendations(
        self,
        ctx: &AppContext,
        contextual: Option<ContextualBandit>,
        signals: Option<SignalBandit>,
        tracking: Option<FeedbackCollector>,
        cooldowns: Option<SuggestionCooldownCache>,
        session_id: Option<&str>,
    ) -> Result<()> {
        if contextual.is_none() && signals.is_none() && tracking.is_none() && cooldowns.is_none() {
            return Ok(());
        }
        let result = LearningUpdate {
            observation: Observation::Recommendations,
            contextual,
            signals,
            tracking,
            cooldowns,
            tracking_session: session_id.map(str::to_owned),
            receipt_id: None,
        }
        .commit(ctx);
        drop(self);
        result
    }
}

#[derive(Serialize, Deserialize)]
enum Observation {
    Load(SkillLoadRecord),
    Feedback(SkillFeedbackRecord),
    Outcome {
        id: String,
        skill_id: String,
        usage_id: Option<i64>,
        success: bool,
        created_at: String,
    },
    Recommendations,
}

#[derive(Serialize, Deserialize)]
struct LearningUpdate {
    observation: Observation,
    // Option also accepts the non-null objects written by older journals.
    contextual: Option<ContextualBandit>,
    signals: Option<SignalBandit>,
    tracking: Option<FeedbackCollector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cooldowns: Option<SuggestionCooldownCache>,
    /// None is the historical unnamed path, not the recovering process's
    /// current MS_SESSION_ID. Old journals therefore retain their destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tracking_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt_id: Option<String>,
}

impl LearningUpdate {
    fn prepare(
        ctx: &AppContext,
        observation: Observation,
        target: &ResolvedTarget,
    ) -> Result<Self> {
        let mut tracking =
            FeedbackCollector::load_for_session(&ctx.ms_root, target.session_id.as_deref())?;
        let mut contextual = ContextualBandit::load(&ctx.ms_root.join("contextual_bandit.json"))?;
        let mut signals = SignalBandit::load(&ctx.ms_root.join("bandit.json"))?;
        let (skill_id, feedback, reward) = match &observation {
            Observation::Feedback(record) => {
                let (feedback, reward) = match record.feedback_type.as_str() {
                    "positive" => (SkillFeedback::helpful(), Some(Reward::Success)),
                    "negative" => (
                        SkillFeedback::not_helpful(record.comment.clone()),
                        Some(Reward::Failure),
                    ),
                    "rating" => {
                        let stars = u8::try_from(record.rating.unwrap_or(3)).map_err(|_| {
                            MsError::ValidationFailed("rating must be between 1 and 5".into())
                        })?;
                        let reward = match stars {
                            1..=2 => Some(Reward::Failure),
                            4..=5 => Some(Reward::Success),
                            _ => None,
                        };
                        (SkillFeedback::rating(stars), reward)
                    }
                    _ => {
                        return Err(MsError::ValidationFailed(
                            "unsupported feedback type".into(),
                        ));
                    }
                };
                (record.skill_id.as_str(), feedback, reward)
            }
            Observation::Outcome {
                skill_id, success, ..
            } => {
                if *success {
                    (
                        skill_id.as_str(),
                        SkillFeedback::helpful(),
                        Some(Reward::Success),
                    )
                } else {
                    (
                        skill_id.as_str(),
                        SkillFeedback::not_helpful(None),
                        Some(Reward::Failure),
                    )
                }
            }
            Observation::Load(_) | Observation::Recommendations => {
                return Err(MsError::ValidationFailed(
                    "loads and suggestion rounds require prepared learning snapshots".into(),
                ));
            }
        };
        let (context, attribution) = if let Some(receipt) = &target.receipt {
            let context = receipt
                .context_json
                .as_deref()
                .map(serde_json::from_str::<FeedbackContext>)
                .transpose()?
                .unwrap_or_default();
            let attribution = receipt
                .signal_attribution_json
                .as_deref()
                .map(serde_json::from_str::<SignalAttribution>)
                .transpose()?;
            (context, attribution)
        } else {
            (
                tracking
                    .context_for_skill(skill_id)
                    .cloned()
                    .unwrap_or_default(),
                tracking.signal_attribution_for_skill(skill_id).cloned(),
            )
        };
        contextual.register_skill(skill_id);
        contextual.update(skill_id, &context.features, &feedback);
        if let Some(reward) = reward
            && let Some(attribution) = attribution
        {
            attribution.update_bandit(&mut signals, reward);
        }
        tracking.on_explicit_feedback_for_usage(skill_id, target.receipt_id());
        Ok(Self {
            observation,
            contextual: Some(contextual),
            signals: Some(signals),
            tracking: Some(tracking),
            cooldowns: None,
            tracking_session: target.session_id.clone(),
            receipt_id: target.receipt_id().map(str::to_owned),
        })
    }

    fn publish(&self, ctx: &AppContext) -> Result<()> {
        // Explicit observations must still have every post-update snapshot.
        // Do not acknowledge a malformed legacy journal as a partial success.
        if matches!(
            self.observation,
            Observation::Feedback(_) | Observation::Outcome { .. }
        ) && (self.contextual.is_none() || self.signals.is_none() || self.tracking.is_none())
        {
            return Err(MsError::ValidationFailed(
                "feedback recovery journal is missing learned state".into(),
            ));
        }
        if matches!(self.observation, Observation::Load(_)) && self.tracking.is_none() {
            return Err(MsError::ValidationFailed(
                "load recovery journal is missing tracking state".into(),
            ));
        }
        if let Some(session_id) = &self.tracking_session
            && let Some(tracking) = &self.tracking
            && tracking.session_id() != session_id
        {
            return Err(MsError::ValidationFailed(
                "learning recovery journal has inconsistent session state".into(),
            ));
        }
        if let Some(receipt_id) = &self.receipt_id {
            let receipt = ctx.db.get_usage_receipt(receipt_id)?.ok_or_else(|| {
                MsError::ValidationFailed(format!("usage receipt not found: {receipt_id}"))
            })?;
            if receipt.session_id != self.tracking_session {
                return Err(MsError::ValidationFailed(
                    "learning recovery journal targets a different receipt session".into(),
                ));
            }
        }
        match &self.observation {
            Observation::Load(record) => {
                if record.session_id != self.tracking_session {
                    return Err(MsError::ValidationFailed(
                        "load recovery journal has inconsistent session state".into(),
                    ));
                }
                ctx.db.store_skill_load(record)?;
            }
            Observation::Feedback(record) => {
                if let Some(receipt_id) = &self.receipt_id {
                    ctx.db.store_receipt_feedback(record, receipt_id)?;
                } else {
                    ctx.db.store_skill_feedback(record)?;
                }
            }
            Observation::Outcome {
                id,
                skill_id,
                usage_id,
                success,
                created_at,
            } => {
                ctx.db.store_skill_outcome(
                    id,
                    skill_id,
                    *usage_id,
                    *success,
                    created_at,
                    self.receipt_id.as_deref(),
                )?;
            }
            Observation::Recommendations => {}
        }
        // Replay publishes these exact post-update snapshots. It never applies
        // the reward twice, even if a previous process wrote only one model.
        if let Some(contextual) = &self.contextual {
            contextual.save(&ctx.ms_root.join("contextual_bandit.json"))?;
        }
        if let Some(signals) = &self.signals {
            signals.save(&ctx.ms_root.join("bandit.json"))?;
        }
        if let Some(tracking) = &self.tracking {
            tracking.save(&FeedbackCollector::path_for_session(
                &ctx.ms_root,
                self.tracking_session.as_deref(),
            ))?;
        }
        if let Some(cooldowns) = &self.cooldowns {
            atomic_write(
                &cooldown_path(&ctx.ms_root, self.tracking_session.as_deref()),
                &serde_json::to_vec_pretty(cooldowns)?,
            )?;
        }
        atomic_write(&ctx.ms_root.join(JOURNAL), b"null\n")
    }

    fn commit(self, ctx: &AppContext) -> Result<()> {
        atomic_write(&ctx.ms_root.join(JOURNAL), &serde_json::to_vec(&self)?)?;
        self.publish(ctx).map_err(|err| {
            MsError::TransactionFailed(format!(
                "learning update is saved for recovery, but publication failed: {err}; the next feedback, outcome, suggestion or load retries it"
            ))
        })
    }
}

/// Record a disclosure and its immutable learning attribution as one recoverable
/// operation. Callers invoke this only after content is selected for delivery.
pub(crate) fn record_load(
    ctx: &AppContext,
    observation: LoadObservation<'_>,
) -> Result<UsageReceipt> {
    super::rules::validate_exposures(observation.rule_exposures)?;
    let session_id = resolve_session_id(observation.session_id)?;
    let _guard = LearningGuard::acquire(ctx)?;
    // The experiment could have concluded while the skill was being
    // rendered. Check again under the same lock used by conclude, before
    // writing a recoverable load intent.
    if let Some(id) = observation.experiment_id
        && ctx
            .db
            .get_skill_experiment(id)?
            .is_none_or(|trial| trial.status != "running")
    {
        return Err(MsError::ValidationFailed(format!(
            "experiment {id} is not running"
        )));
    }
    let mut tracking = FeedbackCollector::load_for_session(&ctx.ms_root, session_id.as_deref())?;
    let was_pending = tracking
        .suggestions
        .pending_suggestions()
        .iter()
        .any(|record| record.skill_id == observation.skill_id);
    let usage_id = uuid::Uuid::new_v4().to_string();
    tracking.on_skill_load_with_receipt(observation.skill_id, observation.context, &usage_id);
    tracking.session.record_interaction(
        observation.skill_id,
        InteractionType::LoadedAtLevel {
            level: observation.disclosure_level.to_string(),
        },
    );
    tracking
        .session
        .record_interaction(observation.skill_id, InteractionType::ContentViewed);
    if was_pending {
        tracking
            .session
            .record_interaction(observation.skill_id, InteractionType::Searched);
    }
    let mut contextual = None;
    if was_pending && observation.learn_from_selection {
        let mut bandit = ContextualBandit::load(&ctx.ms_root.join("contextual_bandit.json"))?;
        bandit.register_skill(observation.skill_id);
        tracking.update_bandit_for_skill(
            &mut bandit,
            observation.skill_id,
            &SkillFeedback::LoadedOnly,
            &Default::default(),
        );
        contextual = Some(bandit);
    }
    let record = SkillLoadRecord {
        id: usage_id.clone(),
        skill_id: observation.skill_id.to_owned(),
        session_id: session_id.clone(),
        project_path: observation.project_path.map(str::to_owned),
        used_at: chrono::Utc::now().to_rfc3339(),
        disclosure_level: observation.disclosure_level,
        experiment_id: observation.experiment_id.map(str::to_owned),
        variant_id: observation.variant_id.map(str::to_owned),
        context_json: tracking
            .context_for_skill(observation.skill_id)
            .map(serde_json::to_string)
            .transpose()?,
        signal_attribution_json: tracking
            .signal_attribution_for_skill(observation.skill_id)
            .map(serde_json::to_string)
            .transpose()?,
        rule_exposures_json: Some(serde_json::to_string(observation.rule_exposures)?),
        disclosure_key: observation.disclosure_key.map(str::to_owned),
        assignment: observation.assignment.cloned(),
    };
    LearningUpdate {
        observation: Observation::Load(record),
        contextual,
        signals: None,
        tracking: Some(tracking),
        cooldowns: None,
        tracking_session: session_id.clone(),
        receipt_id: None,
    }
    .commit(ctx)?;
    Ok(UsageReceipt {
        usage_id,
        session_id,
    })
}

pub(crate) fn record_feedback(
    ctx: &AppContext,
    skill: &str,
    feedback_type: &str,
    rating: Option<i64>,
    comment: Option<&str>,
    target: FeedbackTarget<'_>,
) -> Result<FeedbackResult> {
    if rating.is_some_and(|rating| !(1..=5).contains(&rating)) {
        return Err(MsError::ValidationFailed(
            "rating must be between 1 and 5".into(),
        ));
    }
    let _guard = LearningGuard::acquire(ctx)?;
    let skill_id = resolve_skill_id(ctx, skill, target.usage_id)?;
    let target = ResolvedTarget::resolve(ctx, &skill_id, target)?;
    if let Some(id) = target
        .receipt
        .as_ref()
        .and_then(|receipt| receipt.feedback_id.as_deref())
    {
        let record = ctx.db.get_skill_feedback(id)?.ok_or_else(|| {
            MsError::ValidationFailed("usage receipt references missing feedback".to_string())
        })?;
        if record.feedback_type != feedback_type
            || record.rating != rating
            || record.comment.as_deref() != comment
        {
            return Err(MsError::ValidationFailed(
                "this usage already has different feedback; load the skill again to record a new observation".into(),
            ));
        }
        return Ok(FeedbackResult {
            record,
            usage_id: target.receipt_id().map(str::to_owned),
            session_id: target.session_id,
            replayed: true,
        });
    }
    let record = SkillFeedbackRecord {
        id: uuid::Uuid::new_v4().to_string(),
        skill_id,
        feedback_type: feedback_type.to_owned(),
        rating,
        comment: comment.map(str::to_owned),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    LearningUpdate::prepare(ctx, Observation::Feedback(record.clone()), &target)?.commit(ctx)?;
    Ok(FeedbackResult {
        record,
        usage_id: target.receipt_id().map(str::to_owned),
        session_id: target.session_id,
        replayed: false,
    })
}

pub(crate) fn record_outcome(
    ctx: &AppContext,
    skill: &str,
    success: bool,
    target: FeedbackTarget<'_>,
) -> Result<OutcomeResult> {
    let _guard = LearningGuard::acquire(ctx)?;
    let skill_id = resolve_skill_id(ctx, skill, target.usage_id)?;
    let target = ResolvedTarget::resolve(ctx, &skill_id, target)?;
    if let Some(receipt) = &target.receipt
        && receipt.outcome_id.is_some()
    {
        if receipt.success != Some(success) {
            return Err(MsError::ValidationFailed(
                "this usage already has a different outcome; load the skill again to record a new observation".into(),
            ));
        }
        return Ok(OutcomeResult {
            skill_id,
            usage_id: Some(receipt.id.clone()),
            session_id: target.session_id,
            replayed: true,
        });
    }
    if let Some(receipt) = &target.receipt {
        ctx.db
            .validate_experiment_trial_outcome(&receipt.id, success)?;
    }
    let usage_id = if let Some(receipt) = &target.receipt {
        Some(receipt.usage_id)
    } else if let Some(session) = &target.session_id {
        return Err(MsError::ValidationFailed(format!(
            "no tracked load of '{skill_id}' exists in session '{session}'; supply the original usage receipt or load the skill in this session"
        )));
    } else {
        ctx.db.latest_legacy_skill_usage_id(&skill_id)?
    };
    let observation = Observation::Outcome {
        id: uuid::Uuid::new_v4().to_string(),
        usage_id,
        skill_id: skill_id.clone(),
        success,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    LearningUpdate::prepare(ctx, observation, &target)?.commit(ctx)?;
    Ok(OutcomeResult {
        skill_id,
        usage_id: target.receipt_id().map(str::to_owned),
        session_id: target.session_id,
        replayed: false,
    })
}

pub(super) fn resolve_skill_id(
    ctx: &AppContext,
    input: &str,
    usage_id: Option<&str>,
) -> Result<String> {
    // A skill may have been retired after this exact load. Preserve historical
    // evidence when the supplied receipt proves ownership of the raw skill ID.
    if let Some(usage_id) = usage_id
        && let Some(receipt) = ctx.db.get_usage_receipt(usage_id)?
        && receipt.skill_id == input
        && ctx.db.get_skill(input)?.is_some()
    {
        return Ok(receipt.skill_id);
    }
    crate::core::resolution::resolve_skill_reference(&ctx.db, input)?
        .map(|resolved| resolved.skill.id)
        .ok_or_else(|| MsError::SkillNotFound(input.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Barrier, Mutex};

    use crate::cli::OutputFormat;
    use crate::storage::sqlite::SkillRecord;
    use crate::suggestions::bandit::{ContextKey, SignalType, SuggestionContext};
    use crate::suggestions::tracking::{FeedbackContext, SignalAttribution};

    fn context_at(root: &Path) -> AppContext {
        AppContext {
            ms_root: root.to_path_buf(),
            config_path: root.join("config.toml"),
            config: crate::config::Config::default(),
            db: Arc::new(crate::storage::Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(crate::search::SearchIndex::open_in_memory().unwrap()),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: true,
            output_format: OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: false,
        }
    }

    fn fixture() -> (tempfile::TempDir, AppContext) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context_at(dir.path());
        let now = chrono::Utc::now().to_rfc3339();
        ctx.db
            .upsert_skill(&SkillRecord {
                id: "subject".to_string(),
                name: "Subject".to_string(),
                description: "Learning recovery fixture".to_string(),
                version: Some("1.0.0".to_string()),
                author: None,
                source_path: "subject/SKILL.md".to_string(),
                source_layer: "project".to_string(),
                git_remote: None,
                git_commit: None,
                content_hash: "subject-hash".to_string(),
                body: "# Subject\n\nUse this skill.\n".to_string(),
                metadata_json: "{}".to_string(),
                assets_json: "{}".to_string(),
                token_count: 4,
                quality_score: 0.8,
                indexed_at: now.clone(),
                modified_at: now,
                is_deprecated: false,
                deprecation_reason: None,
            })
            .unwrap();
        (dir, ctx)
    }

    fn positive() -> Observation {
        Observation::Feedback(SkillFeedbackRecord {
            id: uuid::Uuid::new_v4().to_string(),
            skill_id: "subject".to_string(),
            feedback_type: "positive".to_string(),
            rating: None,
            comment: None,
            created_at: chrono::Utc::now().to_rfc3339(),
        })
    }

    fn feedback_count(ctx: &AppContext) -> usize {
        ctx.db
            .list_skill_feedback(Some("subject"), 100, 0)
            .unwrap()
            .len()
    }

    fn contextual_pulls(ctx: &AppContext) -> u64 {
        ContextualBandit::load(&ctx.ms_root.join("contextual_bandit.json"))
            .unwrap()
            .stats()
            .total_pulls
    }

    fn session_suggestion(ctx: &AppContext, session: &str, signal: SignalType, tech: &str) {
        let mut tracking =
            FeedbackCollector::load_for_session(&ctx.ms_root, Some(session)).unwrap();
        tracking.on_suggestions_shown_with_attributions(
            &["subject".to_string()],
            Some(123),
            None,
            &std::collections::HashMap::from([(
                "subject".to_string(),
                SignalAttribution {
                    contributions: std::collections::HashMap::from([(signal, 1.0)]),
                    context: SuggestionContext {
                        tech_stack: Some(tech.to_owned()),
                        ..Default::default()
                    },
                },
            )]),
        );
        let mut cooldowns = SuggestionCooldownCache::new();
        cooldowns.record(123, "subject".to_owned(), 3600);
        LearningGuard::acquire(ctx)
            .unwrap()
            .publish_recommendations(
                ctx,
                None,
                None,
                Some(tracking),
                Some(cooldowns),
                Some(session),
            )
            .unwrap();
    }

    fn session_load(ctx: &AppContext, session: &str, feature: usize) -> UsageReceipt {
        let mut context = FeedbackContext::default();
        context.features.project_type[feature] = 1.0;
        record_load(
            ctx,
            LoadObservation {
                skill_id: "subject",
                project_path: Some("/project"),
                disclosure_level: 3,
                experiment_id: None,
                variant_id: None,
                context: Some(context),
                session_id: Some(session),
                learn_from_selection: false,
                rule_exposures: &[],
                disclosure_key: None,
                assignment: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn interleaved_sessions_use_their_own_loads_and_attribution() {
        let (_dir, ctx) = fixture();
        session_suggestion(&ctx, "agent-a", SignalType::ProjectMatch, "rust");
        let b_cache = cooldown_path(&ctx.ms_root, Some("agent-b"));
        assert_eq!(
            SuggestionCooldownCache::load(&b_cache)
                .unwrap()
                .stats()
                .total_entries,
            0
        );
        session_suggestion(&ctx, "agent-b", SignalType::FileTypeMatch, "python");
        let a = session_load(&ctx, "agent-a", 0);
        // Loading A cannot consume B's still-pending recommendation.
        let pending_b = FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-b")).unwrap();
        assert_eq!(pending_b.suggestions.pending_suggestions().len(), 1);
        let b = session_load(&ctx, "agent-b", 1);
        let a_target = FeedbackTarget {
            session_id: Some("agent-a"),
            usage_id: None,
        };
        let outcome = record_outcome(&ctx, "subject", true, a_target).unwrap();
        assert_eq!(outcome.usage_id.as_deref(), Some(a.usage_id.as_str()));
        assert_eq!(
            ctx.db
                .get_usage_receipt(&a.usage_id)
                .unwrap()
                .unwrap()
                .success,
            Some(true)
        );
        assert_eq!(
            ctx.db
                .get_usage_receipt(&b.usage_id)
                .unwrap()
                .unwrap()
                .success,
            None
        );
        assert!(
            !FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-a"))
                .unwrap()
                .session
                .is_skill_loaded("subject")
        );
        assert!(
            FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-b"))
                .unwrap()
                .session
                .is_skill_loaded("subject")
        );
        let signals = SignalBandit::load(&ctx.ms_root.join("bandit.json")).unwrap();
        assert_eq!(signals.arms[&SignalType::ProjectMatch].successes, 1.0);
        assert_eq!(signals.arms[&SignalType::FileTypeMatch].observations(), 0.0);
        assert!(
            signals
                .context_modifiers
                .contains_key(&ContextKey::TechStack("rust".into()))
        );
        assert!(
            !signals
                .context_modifiers
                .contains_key(&ContextKey::TechStack("python".into()))
        );

        assert!(
            record_outcome(&ctx, "subject", true, a_target)
                .unwrap()
                .replayed
        );
        assert!(record_outcome(&ctx, "subject", false, a_target).is_err());
        assert_eq!(contextual_pulls(&ctx), 1);
        let b_target = FeedbackTarget {
            session_id: Some("agent-b"),
            usage_id: Some(&b.usage_id),
        };
        let feedback =
            record_feedback(&ctx, "subject", "negative", None, Some("failed"), b_target).unwrap();
        let replay =
            record_feedback(&ctx, "subject", "negative", None, Some("failed"), b_target).unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.record.id, feedback.record.id);
        assert!(record_feedback(&ctx, "subject", "positive", None, None, b_target).is_err());
        assert_eq!(feedback_count(&ctx), 1);
        assert_eq!(contextual_pulls(&ctx), 2);
        let signals = SignalBandit::load(&ctx.ms_root.join("bandit.json")).unwrap();
        assert_eq!(signals.arms[&SignalType::FileTypeMatch].failures, 1.0);
        assert_eq!(signals.arms[&SignalType::ProjectMatch].failures, 0.0);
        assert!(!FeedbackCollector::default_path(&ctx.ms_root).exists());
        assert!(!ctx.ms_root.join("cooldowns.json").exists());
    }

    #[test]
    fn delayed_receipt_uses_original_context_without_settling_a_newer_load() {
        let (_dir, ctx) = fixture();
        session_suggestion(&ctx, "agent-a", SignalType::ProjectMatch, "rust");
        let old = session_load(&ctx, "agent-a", 0);
        session_suggestion(&ctx, "agent-a", SignalType::FileTypeMatch, "python");
        let new = session_load(&ctx, "agent-a", 1);
        let before = serde_json::to_value(
            FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-a")).unwrap(),
        )
        .unwrap();
        record_outcome(
            &ctx,
            "subject",
            true,
            FeedbackTarget {
                session_id: Some("agent-a"),
                usage_id: Some(&old.usage_id),
            },
        )
        .unwrap();
        let after = serde_json::to_value(
            FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-a")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            before, after,
            "the newer load must remain active and unsettled"
        );
        assert_eq!(
            ctx.db
                .get_usage_receipt(&old.usage_id)
                .unwrap()
                .unwrap()
                .success,
            Some(true)
        );
        assert_eq!(
            ctx.db
                .get_usage_receipt(&new.usage_id)
                .unwrap()
                .unwrap()
                .success,
            None
        );
        let contextual = serde_json::to_value(
            ContextualBandit::load(&ctx.ms_root.join("contextual_bandit.json")).unwrap(),
        )
        .unwrap();
        assert!(
            contextual["arms"]["subject"]["feature_weights"][0]
                .as_f64()
                .unwrap()
                > 0.0
        );
        assert_eq!(contextual["arms"]["subject"]["feature_weights"][1], 0.0);
        let signals = SignalBandit::load(&ctx.ms_root.join("bandit.json")).unwrap();
        assert_eq!(signals.arms[&SignalType::ProjectMatch].successes, 1.0);
        assert_eq!(signals.arms[&SignalType::FileTypeMatch].observations(), 0.0);
    }

    #[test]
    fn invalid_or_missing_session_targets_never_borrow_another_usage() {
        let (_dir, ctx) = fixture();
        let mut other = ctx.db.get_skill("subject").unwrap().unwrap();
        other.id = "other".into();
        ctx.db.upsert_skill(&other).unwrap();
        // Unknown old rows remain usable only by the unnamed compatibility scope.
        ctx.db
            .record_skill_usage("subject", None, 3, None, None, None)
            .unwrap();
        let a = session_load(&ctx, "agent-a", 0);
        for (skill, session, usage) in [
            ("subject", "agent-b", None),
            ("subject", "agent-b", Some(a.usage_id.as_str())),
            ("other", "agent-a", Some(a.usage_id.as_str())),
            ("subject", "agent-a", Some("unknown-receipt")),
        ] {
            assert!(
                record_outcome(
                    &ctx,
                    skill,
                    true,
                    FeedbackTarget {
                        session_id: Some(session),
                        usage_id: usage,
                    }
                )
                .is_err()
            );
        }
        assert!(
            record_feedback(
                &ctx,
                "subject",
                "positive",
                None,
                None,
                FeedbackTarget {
                    session_id: Some("agent-b"),
                    usage_id: Some(&a.usage_id),
                }
            )
            .is_err()
        );
        assert_eq!(
            ctx.db
                .get_usage_receipt(&a.usage_id)
                .unwrap()
                .unwrap()
                .success,
            None
        );
        assert_eq!(contextual_pulls(&ctx), 0);
        assert_eq!(feedback_count(&ctx), 0);
        assert!(
            FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-a"))
                .unwrap()
                .session
                .is_skill_loaded("subject")
        );
    }

    #[test]
    fn another_session_recovers_feedback_into_the_original_tracker_once() {
        let (_dir, ctx) = fixture();
        session_suggestion(&ctx, "agent-a", SignalType::ProjectMatch, "rust");
        let a = session_load(&ctx, "agent-a", 0);
        let b = session_load(&ctx, "agent-b", 1);
        let b_path = FeedbackCollector::path_for_session(&ctx.ms_root, Some("agent-b"));
        let b_before = std::fs::read(&b_path).unwrap();
        let target = ResolvedTarget::resolve(
            &ctx,
            "subject",
            FeedbackTarget {
                session_id: Some("agent-a"),
                usage_id: Some(&a.usage_id),
            },
        )
        .unwrap();
        let pending = LearningUpdate::prepare(&ctx, positive(), &target).unwrap();
        let blocked = FeedbackCollector::path_for_session(&ctx.ms_root, Some("agent-a"));
        std::fs::rename(&blocked, blocked.with_extension("previous")).unwrap();
        std::fs::create_dir(&blocked).unwrap();
        assert!(pending.commit(&ctx).is_err());
        assert_eq!(feedback_count(&ctx), 1);
        assert_eq!(contextual_pulls(&ctx), 1);
        let stored = ctx.db.get_usage_receipt(&a.usage_id).unwrap().unwrap();
        let original_feedback = ctx
            .db
            .get_skill_feedback(stored.feedback_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        std::fs::rename(&blocked, blocked.with_extension("blocked")).unwrap();

        // B's next read/write recovers A before resolving B's own target.
        let b_result = record_outcome(
            &ctx,
            "subject",
            false,
            FeedbackTarget {
                session_id: Some("agent-b"),
                usage_id: Some(&b.usage_id),
            },
        )
        .unwrap();
        assert!(!b_result.replayed);
        assert_eq!(feedback_count(&ctx), 1);
        assert_eq!(contextual_pulls(&ctx), 2);
        assert!(
            !FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-a"))
                .unwrap()
                .session
                .is_skill_loaded("subject")
        );
        let repeat = record_feedback(
            &ctx,
            "subject",
            "positive",
            None,
            None,
            FeedbackTarget {
                session_id: Some("agent-a"),
                usage_id: Some(&a.usage_id),
            },
        )
        .unwrap();
        assert!(repeat.replayed);
        assert_eq!(repeat.record.id, original_feedback.id);
        assert_eq!(contextual_pulls(&ctx), 2);
        assert_ne!(
            std::fs::read(&b_path).unwrap(),
            b_before,
            "only B's own outcome settles B"
        );
        assert!(!FeedbackCollector::default_path(&ctx.ms_root).exists());
        assert_eq!(std::fs::read(ctx.ms_root.join(JOURNAL)).unwrap(), b"null\n");
    }

    #[test]
    fn retired_references_match_canonical_loads_but_exact_old_receipts_keep_their_skill() {
        let (_dir, ctx) = fixture();
        let original = session_load(&ctx, "agent-a", 0);
        let mut replacement = ctx.db.get_skill("subject").unwrap().unwrap();
        replacement.id = "replacement".into();
        ctx.db.upsert_skill(&replacement).unwrap();
        ctx.db
            .update_skill_deprecation("subject", true, Some("replaced"))
            .unwrap();
        ctx.db
            .upsert_alias("subject", "replacement", "deprecated", "2026-01-01")
            .unwrap();
        ctx.db
            .upsert_alias("shortcut", "subject", "alias", "2026-01-01")
            .unwrap();
        let current = record_load(
            &ctx,
            LoadObservation {
                skill_id: "replacement",
                project_path: None,
                disclosure_level: 3,
                experiment_id: None,
                variant_id: None,
                context: None,
                session_id: Some("agent-a"),
                learn_from_selection: false,
                rule_exposures: &[],
                disclosure_key: None,
                assignment: None,
            },
        )
        .unwrap();

        let feedback = record_feedback(
            &ctx,
            "shortcut",
            "positive",
            None,
            None,
            FeedbackTarget {
                session_id: Some("agent-a"),
                usage_id: Some(&current.usage_id),
            },
        )
        .unwrap();
        assert_eq!(feedback.record.skill_id, "replacement");
        let historical = record_outcome(
            &ctx,
            "subject",
            true,
            FeedbackTarget {
                session_id: Some("agent-a"),
                usage_id: Some(&original.usage_id),
            },
        )
        .unwrap();
        assert_eq!(historical.skill_id, "subject");
        assert_eq!(
            ctx.db
                .get_usage_receipt(&original.usage_id)
                .unwrap()
                .unwrap()
                .success,
            Some(true)
        );
        assert_eq!(
            ctx.db
                .get_usage_receipt(&current.usage_id)
                .unwrap()
                .unwrap()
                .success,
            None
        );
    }

    #[test]
    fn interrupted_load_replays_one_usage_and_its_original_session() {
        let (_dir, ctx) = fixture();
        let id = uuid::Uuid::new_v4().to_string();
        let captured_rules = serde_json::to_string(&vec![super::super::rules::RuleExposure {
            rule_id: "observed-rule".into(),
            content_hash: format!("rule-v1:{}", "a".repeat(64)),
        }])
        .unwrap();
        let mut tracking = FeedbackCollector::with_session_id("agent-a".into());
        tracking.on_skill_load_with_receipt("subject", None, &id);
        let record = SkillLoadRecord {
            id: id.clone(),
            skill_id: "subject".into(),
            session_id: Some("agent-a".into()),
            project_path: Some("/original-project".into()),
            used_at: chrono::Utc::now().to_rfc3339(),
            disclosure_level: 2,
            experiment_id: None,
            variant_id: None,
            context_json: None,
            signal_attribution_json: None,
            rule_exposures_json: Some(captured_rules.clone()),
            disclosure_key: Some("original-disclosure".into()),
            assignment: None,
        };
        let pending = LearningUpdate {
            observation: Observation::Load(record),
            contextual: None,
            signals: None,
            tracking: Some(tracking),
            cooldowns: None,
            tracking_session: Some("agent-a".into()),
            receipt_id: None,
        };
        let blocked = FeedbackCollector::path_for_session(&ctx.ms_root, Some("agent-a"));
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(pending.commit(&ctx).is_err());
        assert_eq!(ctx.db.count_skill_usage("subject").unwrap(), 1);
        assert!(ctx.db.get_usage_receipt(&id).unwrap().is_some());
        std::fs::rename(&blocked, blocked.with_extension("blocked")).unwrap();
        let b = session_load(&ctx, "agent-b", 1);
        drop(LearningGuard::acquire(&ctx).unwrap());
        assert_eq!(ctx.db.count_skill_usage("subject").unwrap(), 2);
        assert_ne!(b.usage_id, id);
        assert_eq!(
            ctx.db
                .get_usage_receipt(&id)
                .unwrap()
                .unwrap()
                .disclosure_key
                .as_deref(),
            Some("original-disclosure")
        );
        assert_eq!(
            ctx.db
                .get_usage_receipt(&id)
                .unwrap()
                .unwrap()
                .rule_exposures_json,
            Some(captured_rules),
        );
        assert!(
            FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-a"))
                .unwrap()
                .session
                .is_skill_loaded("subject")
        );
        assert!(
            FeedbackCollector::load_for_session(&ctx.ms_root, Some("agent-b"))
                .unwrap()
                .session
                .is_skill_loaded("subject")
        );
        assert_eq!(
            ctx.db
                .get_usage_receipt(&id)
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("agent-a")
        );
        assert!(!FeedbackCollector::default_path(&ctx.ms_root).exists());
    }

    #[test]
    fn pending_feedback_replays_post_update_snapshots_once_with_original_context() {
        let (_dir, ctx) = fixture();
        let mut tracking = FeedbackCollector::new();
        let suggested_context = SuggestionContext {
            tech_stack: Some("rust".to_string()),
            ..Default::default()
        };
        tracking.on_suggestions_shown_with_attributions(
            &["subject".to_string()],
            Some(123),
            None,
            &std::collections::HashMap::from([(
                "subject".to_string(),
                SignalAttribution {
                    contributions: std::collections::HashMap::from([
                        (SignalType::ProjectMatch, 0.75),
                        (SignalType::Trigger, 0.25),
                    ]),
                    context: suggested_context,
                },
            )]),
        );
        tracking.on_skill_load(
            "subject",
            Some(FeedbackContext {
                features: Default::default(),
                signals: SuggestionContext {
                    tech_stack: Some("python".to_string()),
                    ..Default::default()
                },
            }),
        );
        tracking
            .save(&FeedbackCollector::default_path(&ctx.ms_root))
            .unwrap();
        let pending =
            LearningUpdate::prepare(&ctx, positive(), &ResolvedTarget::default()).unwrap();

        // Fail after the database and contextual snapshot have been published.
        let blocked = ctx.ms_root.join("bandit.json");
        std::fs::create_dir(&blocked).unwrap();
        assert!(pending.commit(&ctx).is_err());
        assert_eq!(feedback_count(&ctx), 1);
        assert_eq!(contextual_pulls(&ctx), 1);
        let journal = ctx.ms_root.join(JOURNAL);
        assert!(
            serde_json::from_slice::<Option<LearningUpdate>>(&std::fs::read(&journal).unwrap())
                .unwrap()
                .is_some()
        );

        std::fs::rename(&blocked, ctx.ms_root.join("blocked-model-directory")).unwrap();
        drop(LearningGuard::acquire(&ctx).unwrap());
        drop(LearningGuard::acquire(&ctx).unwrap());

        assert_eq!(feedback_count(&ctx), 1);
        assert_eq!(contextual_pulls(&ctx), 1);
        let signals = SignalBandit::load(&blocked).unwrap();
        assert!(
            signals
                .context_modifiers
                .contains_key(&ContextKey::TechStack("rust".to_string()))
        );
        assert!(
            !signals
                .context_modifiers
                .contains_key(&ContextKey::TechStack("python".to_string()))
        );
        assert_eq!(signals.arms[&SignalType::ProjectMatch].successes, 0.75);
        assert_eq!(signals.arms[&SignalType::Trigger].successes, 0.25);
        assert_eq!(signals.arms[&SignalType::Embedding].observations(), 0.0);
        assert_eq!(
            signals.arms.values().map(|arm| arm.successes).sum::<f64>(),
            1.0
        );
        assert_eq!(std::fs::read(&journal).unwrap(), b"null\n");

        record_feedback(
            &ctx,
            "subject",
            "positive",
            None,
            None,
            FeedbackTarget::default(),
        )
        .unwrap();
        assert_eq!(feedback_count(&ctx), 2);
        assert_eq!(contextual_pulls(&ctx), 2);
    }

    #[test]
    fn unattributed_feedback_keeps_signal_weights_unchanged() {
        let (_dir, ctx) = fixture();
        let mut tracking = FeedbackCollector::new();
        // A historical suggestion can have a project snapshot without knowing
        // which scoring factors influenced the recommendation.
        tracking.on_suggestions_shown(
            &["subject".to_string()],
            Some(123),
            Some(FeedbackContext {
                features: Default::default(),
                signals: SuggestionContext {
                    tech_stack: Some("rust".to_string()),
                    ..Default::default()
                },
            }),
        );
        tracking
            .save(&FeedbackCollector::default_path(&ctx.ms_root))
            .unwrap();
        record_feedback(
            &ctx,
            "subject",
            "positive",
            None,
            None,
            FeedbackTarget::default(),
        )
        .unwrap();
        record_outcome(&ctx, "subject", false, FeedbackTarget::default()).unwrap();
        let signals = SignalBandit::load(&ctx.ms_root.join("bandit.json")).unwrap();
        assert!(signals.arms.values().all(|arm| arm.observations() == 0.0));
        assert!(signals.context_modifiers.is_empty());
        assert_eq!(contextual_pulls(&ctx), 2);
        assert_eq!(feedback_count(&ctx), 1);
    }

    #[test]
    fn outcome_uses_recorded_signal_attribution_and_neutral_rating_does_not_add_reward() {
        let (_dir, ctx) = fixture();
        let path = FeedbackCollector::default_path(&ctx.ms_root);
        let mut tracking = FeedbackCollector::new();
        tracking.on_suggestions_shown_with_attributions(
            &["subject".to_string()],
            None,
            None,
            &std::collections::HashMap::from([(
                "subject".to_string(),
                SignalAttribution {
                    contributions: std::collections::HashMap::from([(
                        SignalType::FileTypeMatch,
                        2.0,
                    )]),
                    context: SuggestionContext::default(),
                },
            )]),
        );
        tracking.on_skill_load("subject", None);
        tracking.save(&path).unwrap();
        record_outcome(&ctx, "subject", false, FeedbackTarget::default()).unwrap();
        let before = SignalBandit::load(&ctx.ms_root.join("bandit.json")).unwrap();
        assert_eq!(before.arms[&SignalType::FileTypeMatch].failures, 1.0);
        assert_eq!(before.arms[&SignalType::ProjectMatch].observations(), 0.0);

        record_feedback(
            &ctx,
            "subject",
            "rating",
            Some(3),
            None,
            FeedbackTarget::default(),
        )
        .unwrap();
        let after = SignalBandit::load(&ctx.ms_root.join("bandit.json")).unwrap();
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(after).unwrap()
        );
        assert_eq!(contextual_pulls(&ctx), 2);
    }

    #[test]
    fn interrupted_recommendation_round_replays_reward_tracking_and_cooldowns_once() {
        for blocked_file in ["suggestion_tracking.json", "cooldowns.json"] {
            let (_dir, ctx) = fixture();
            let mut original_context = FeedbackContext::default();
            original_context.features.project_type[0] = 1.0;
            let mut tracking = FeedbackCollector::new();
            tracking.on_suggestions_shown(
                &["subject".to_string()],
                Some(123),
                Some(original_context.clone()),
            );
            let mut contextual = ContextualBandit::default();
            contextual.register_skill("subject");
            for (id, feedback) in tracking.suggestions.end_tracking() {
                contextual.update(&id, &original_context.features, &feedback);
            }
            tracking.on_suggestions_shown(&["next".to_string()], Some(456), None);
            let mut cooldowns = SuggestionCooldownCache::new();
            cooldowns.record(456, "next".to_string(), 3600);
            let expected_model = serde_json::to_value(&contextual).unwrap();
            let expected_tracking = serde_json::to_value(&tracking).unwrap();
            let expected_cooldowns = serde_json::to_value(&cooldowns).unwrap();

            let guard = LearningGuard::acquire(&ctx).unwrap();
            let blocked_path = ctx.ms_root.join(blocked_file);
            std::fs::create_dir(&blocked_path).unwrap();
            let error = guard
                .publish_recommendations(
                    &ctx,
                    Some(contextual),
                    Some(SignalBandit::new()),
                    Some(tracking),
                    Some(cooldowns),
                    None,
                )
                .unwrap_err();
            assert!(error.to_string().contains("saved for recovery"));
            assert_eq!(contextual_pulls(&ctx), 1);
            assert_eq!(feedback_count(&ctx), 0);

            // Repeated failures must preserve the recovery intent and must
            // never reapply the prior suggestion's implicit negative reward.
            assert!(LearningGuard::acquire(&ctx).is_err());
            assert_eq!(contextual_pulls(&ctx), 1);
            let journal = ctx.ms_root.join(JOURNAL);
            assert!(
                serde_json::from_slice::<Option<LearningUpdate>>(&std::fs::read(&journal).unwrap())
                    .unwrap()
                    .is_some()
            );

            std::fs::rename(&blocked_path, ctx.ms_root.join("blocked-directory")).unwrap();
            drop(LearningGuard::acquire(&ctx).unwrap());
            drop(LearningGuard::acquire(&ctx).unwrap());
            let restored_model =
                ContextualBandit::load(&ctx.ms_root.join("contextual_bandit.json")).unwrap();
            assert_eq!(
                serde_json::to_value(&restored_model).unwrap(),
                expected_model
            );
            assert!(
                expected_model["arms"]["subject"]["feature_weights"][0]
                    .as_f64()
                    .unwrap()
                    < 0.0
            );
            assert_eq!(expected_model["arms"]["subject"]["feature_weights"][2], 0.0);

            let mut restored_tracking =
                FeedbackCollector::load_checked(&FeedbackCollector::default_path(&ctx.ms_root))
                    .unwrap();
            assert_eq!(
                serde_json::to_value(&restored_tracking).unwrap(),
                expected_tracking
            );
            let next_round = restored_tracking.suggestions.end_tracking();
            assert_eq!(next_round.len(), 1);
            assert_eq!(next_round[0].0, "next");
            let restored_cooldowns =
                SuggestionCooldownCache::load(&ctx.ms_root.join("cooldowns.json")).unwrap();
            assert_eq!(
                serde_json::to_value(restored_cooldowns).unwrap(),
                expected_cooldowns,
                "recovery must not reset the original cooldown timestamps"
            );
            assert_eq!(std::fs::read(journal).unwrap(), b"null\n");
        }
    }

    #[test]
    fn recommendation_publication_preserves_omitted_corrupt_snapshots() {
        let (_dir, ctx) = fixture();
        for name in [
            "contextual_bandit.json",
            "bandit.json",
            "suggestion_tracking.json",
        ] {
            std::fs::write(ctx.ms_root.join(name), b"unreadable prior state").unwrap();
        }
        let mut cooldowns = SuggestionCooldownCache::new();
        cooldowns.record(123, "subject".into(), 3600);
        LearningGuard::acquire(&ctx)
            .unwrap()
            .publish_recommendations(&ctx, None, None, None, Some(cooldowns), None)
            .unwrap();
        drop(LearningGuard::acquire(&ctx).unwrap());
        for name in [
            "contextual_bandit.json",
            "bandit.json",
            "suggestion_tracking.json",
        ] {
            assert_eq!(
                std::fs::read(ctx.ms_root.join(name)).unwrap(),
                b"unreadable prior state"
            );
        }
        assert!(matches!(
            SuggestionCooldownCache::load(&ctx.ms_root.join("cooldowns.json"))
                .unwrap()
                .status(123, "subject"),
            crate::suggestions::CooldownStatus::Active { .. }
        ));
    }

    #[test]
    fn explicit_journal_without_new_cooldown_field_still_recovers() {
        let (_dir, ctx) = fixture();
        let pending =
            LearningUpdate::prepare(&ctx, positive(), &ResolvedTarget::default()).unwrap();
        let raw = serde_json::to_value(pending).unwrap();
        assert!(raw.get("cooldowns").is_none());
        assert!(raw["contextual"].is_object());
        assert!(raw["signals"].is_object());
        assert!(raw["tracking"].is_object());
        std::fs::write(ctx.ms_root.join(JOURNAL), serde_json::to_vec(&raw).unwrap()).unwrap();
        drop(LearningGuard::acquire(&ctx).unwrap());
        assert_eq!(feedback_count(&ctx), 1);
        assert_eq!(contextual_pulls(&ctx), 1);
    }

    #[test]
    fn incomplete_explicit_journal_cannot_commit_only_the_database_observation() {
        let (_dir, ctx) = fixture();
        let pending =
            LearningUpdate::prepare(&ctx, positive(), &ResolvedTarget::default()).unwrap();
        let mut raw = serde_json::to_value(pending).unwrap();
        raw.as_object_mut().unwrap().remove("tracking");
        let bytes = serde_json::to_vec(&raw).unwrap();
        let journal = ctx.ms_root.join(JOURNAL);
        std::fs::write(&journal, &bytes).unwrap();
        assert!(LearningGuard::acquire(&ctx).is_err());
        assert_eq!(feedback_count(&ctx), 0);
        assert!(!ctx.ms_root.join("contextual_bandit.json").exists());
        assert_eq!(std::fs::read(journal).unwrap(), bytes);
    }

    #[test]
    fn corrupt_state_prevents_new_observations_and_preserves_the_bad_file() {
        for filename in [
            "bandit.json",
            "contextual_bandit.json",
            "suggestion_tracking.json",
        ] {
            let (_dir, ctx) = fixture();
            let path = ctx.ms_root.join(filename);
            let corrupt = b"{unreadable";
            std::fs::write(&path, corrupt).unwrap();

            assert!(
                record_feedback(
                    &ctx,
                    "subject",
                    "positive",
                    None,
                    None,
                    FeedbackTarget::default()
                )
                .is_err()
            );
            assert_eq!(feedback_count(&ctx), 0);
            assert!(!ctx.ms_root.join(JOURNAL).exists());
            assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        }
    }

    #[test]
    fn simultaneous_feedback_writers_preserve_every_reward() {
        let (dir, ctx) = fixture();
        drop(ctx);
        let barrier = Arc::new(Barrier::new(4));
        let setup = Arc::new(Mutex::new(()));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let root = dir.path().to_path_buf();
            let barrier = Arc::clone(&barrier);
            let setup = Arc::clone(&setup);
            workers.push(std::thread::spawn(move || {
                // Open independent connections before competing for the learning
                // lock. GitArchive stays on its owning thread.
                let ctx = {
                    let _setup = setup.lock().unwrap();
                    context_at(&root)
                };
                barrier.wait();
                for _ in 0..3 {
                    record_feedback(
                        &ctx,
                        "subject",
                        "positive",
                        None,
                        None,
                        FeedbackTarget::default(),
                    )
                    .unwrap();
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        let ctx = context_at(dir.path());
        assert_eq!(feedback_count(&ctx), 12);
        assert_eq!(contextual_pulls(&ctx), 12);
        assert_eq!(std::fs::read(ctx.ms_root.join(JOURNAL)).unwrap(), b"null\n");
    }

    #[test]
    fn pending_outcome_keeps_the_usage_selected_before_a_later_load() {
        let (_dir, ctx) = fixture();
        ctx.db
            .record_skill_usage("subject", None, 3, None, None, None)
            .unwrap();
        let original = ctx.db.latest_skill_usage_id("subject").unwrap();
        assert!(original.is_some());
        let pending = LearningUpdate::prepare(
            &ctx,
            Observation::Outcome {
                id: uuid::Uuid::new_v4().to_string(),
                skill_id: "subject".to_string(),
                usage_id: original,
                success: true,
                created_at: chrono::Utc::now().to_rfc3339(),
            },
            &ResolvedTarget::default(),
        )
        .unwrap();
        let blocked = ctx.ms_root.join("bandit.json");
        std::fs::create_dir(&blocked).unwrap();
        assert!(pending.commit(&ctx).is_err());
        ctx.db
            .record_skill_usage("subject", None, 3, None, None, None)
            .unwrap();
        assert_ne!(ctx.db.latest_skill_usage_id("subject").unwrap(), original);

        let journal = ctx.ms_root.join(JOURNAL);
        let pending: LearningUpdate =
            serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
        match pending.observation {
            Observation::Outcome { usage_id, .. } => assert_eq!(usage_id, original),
            Observation::Load(_) | Observation::Feedback(_) | Observation::Recommendations => {
                panic!("expected pending outcome")
            }
        }
        std::fs::rename(&blocked, ctx.ms_root.join("blocked-model-directory")).unwrap();
        drop(LearningGuard::acquire(&ctx).unwrap());
        assert_eq!(contextual_pulls(&ctx), 1);
        assert_eq!(std::fs::read(journal).unwrap(), b"null\n");
    }
}
