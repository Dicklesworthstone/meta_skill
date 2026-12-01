//! Recoverable publication of feedback and its learned recommendation state.

use serde::{Deserialize, Serialize};

use crate::app::AppContext;
use crate::core::recovery::atomic_write;
use crate::error::{MsError, Result};
use crate::storage::{GlobalLock, sqlite::SkillFeedbackRecord};

use super::bandit::{ContextualBandit, Reward, SignalBandit, SkillFeedback};
use super::cooldown::SuggestionCooldownCache;
use super::tracking::FeedbackCollector;

const JOURNAL: &str = "pending-feedback.json";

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
        }
        .commit(ctx);
        drop(self);
        result
    }
}

#[derive(Serialize, Deserialize)]
enum Observation {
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
}

impl LearningUpdate {
    fn prepare(ctx: &AppContext, observation: Observation) -> Result<Self> {
        let mut tracking =
            FeedbackCollector::load_checked(&FeedbackCollector::default_path(&ctx.ms_root))?;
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
            Observation::Recommendations => {
                return Err(MsError::ValidationFailed(
                    "suggestion rounds require prepared learning snapshots".into(),
                ));
            }
        };
        let context = tracking
            .context_for_skill(skill_id)
            .cloned()
            .unwrap_or_default();
        contextual.register_skill(skill_id);
        contextual.update(skill_id, &context.features, &feedback);
        if let Some(reward) = reward
            && let Some(attribution) = tracking.signal_attribution_for_skill(skill_id)
        {
            attribution.update_bandit(&mut signals, reward);
        }
        tracking.on_explicit_feedback(skill_id);
        Ok(Self {
            observation,
            contextual: Some(contextual),
            signals: Some(signals),
            tracking: Some(tracking),
            cooldowns: None,
        })
    }

    fn publish(&self, ctx: &AppContext) -> Result<()> {
        // Explicit observations must still have every post-update snapshot.
        // Do not acknowledge a malformed legacy journal as a partial success.
        if !matches!(self.observation, Observation::Recommendations)
            && (self.contextual.is_none() || self.signals.is_none() || self.tracking.is_none())
        {
            return Err(MsError::ValidationFailed(
                "feedback recovery journal is missing learned state".into(),
            ));
        }
        match &self.observation {
            Observation::Feedback(record) => ctx.db.store_skill_feedback(record)?,
            Observation::Outcome {
                id,
                skill_id,
                usage_id,
                success,
                created_at,
            } => ctx
                .db
                .store_skill_outcome(id, skill_id, *usage_id, *success, created_at)?,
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
            tracking.save(&FeedbackCollector::default_path(&ctx.ms_root))?;
        }
        if let Some(cooldowns) = &self.cooldowns {
            atomic_write(
                &ctx.ms_root.join("cooldowns.json"),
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

pub(crate) fn record_feedback(
    ctx: &AppContext,
    skill: &str,
    feedback_type: &str,
    rating: Option<i64>,
    comment: Option<&str>,
) -> Result<SkillFeedbackRecord> {
    if rating.is_some_and(|rating| !(1..=5).contains(&rating)) {
        return Err(MsError::ValidationFailed(
            "rating must be between 1 and 5".into(),
        ));
    }
    let _guard = LearningGuard::acquire(ctx)?;
    let skill_id = resolve_skill_id(ctx, skill)?;
    let record = SkillFeedbackRecord {
        id: uuid::Uuid::new_v4().to_string(),
        skill_id,
        feedback_type: feedback_type.to_owned(),
        rating,
        comment: comment.map(str::to_owned),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    LearningUpdate::prepare(ctx, Observation::Feedback(record.clone()))?.commit(ctx)?;
    Ok(record)
}

pub(crate) fn record_outcome(ctx: &AppContext, skill: &str, success: bool) -> Result<String> {
    let _guard = LearningGuard::acquire(ctx)?;
    let skill_id = resolve_skill_id(ctx, skill)?;
    let observation = Observation::Outcome {
        id: uuid::Uuid::new_v4().to_string(),
        usage_id: ctx.db.latest_skill_usage_id(&skill_id)?,
        skill_id: skill_id.clone(),
        success,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    LearningUpdate::prepare(ctx, observation)?.commit(ctx)?;
    Ok(skill_id)
}

fn resolve_skill_id(ctx: &AppContext, input: &str) -> Result<String> {
    if let Some(skill) = ctx.db.get_skill(input)? {
        return Ok(skill.id);
    }
    if let Some(alias) = ctx.db.resolve_alias(input)?
        && let Some(skill) = ctx.db.get_skill(&alias.canonical_id)?
    {
        return Ok(skill.id);
    }
    Err(MsError::SkillNotFound(input.to_owned()))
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
        let pending = LearningUpdate::prepare(&ctx, positive()).unwrap();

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

        record_feedback(&ctx, "subject", "positive", None, None).unwrap();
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
        record_feedback(&ctx, "subject", "positive", None, None).unwrap();
        record_outcome(&ctx, "subject", false).unwrap();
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
        record_outcome(&ctx, "subject", false).unwrap();
        let before = SignalBandit::load(&ctx.ms_root.join("bandit.json")).unwrap();
        assert_eq!(before.arms[&SignalType::FileTypeMatch].failures, 1.0);
        assert_eq!(before.arms[&SignalType::ProjectMatch].observations(), 0.0);

        record_feedback(&ctx, "subject", "rating", Some(3), None).unwrap();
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
            .publish_recommendations(&ctx, None, None, None, Some(cooldowns))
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
        let pending = LearningUpdate::prepare(&ctx, positive()).unwrap();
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
        let pending = LearningUpdate::prepare(&ctx, positive()).unwrap();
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

            assert!(record_feedback(&ctx, "subject", "positive", None, None).is_err());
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
                    record_feedback(&ctx, "subject", "positive", None, None).unwrap();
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
            Observation::Feedback(_) | Observation::Recommendations => {
                panic!("expected pending outcome")
            }
        }
        std::fs::rename(&blocked, ctx.ms_root.join("blocked-model-directory")).unwrap();
        drop(LearningGuard::acquire(&ctx).unwrap());
        assert_eq!(contextual_pulls(&ctx), 1);
        assert_eq!(std::fs::read(journal).unwrap(), b"null\n");
    }
}
