//! Session and suggestion tracking for implicit feedback collection.
//!
//! This module provides trackers that collect implicit signals about skill
//! usefulness by monitoring skill loading/unloading patterns and suggestion
//! selection behavior.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::suggestions::bandit::features::ContextFeatures;
use crate::suggestions::bandit::rewards::SkillFeedback;
use crate::suggestions::bandit::{
    ContextualBandit, Reward, SignalBandit, SignalType, SuggestionContext,
};

/// Resolve a request's session once. MCP callers pass their own selector; CLI
/// callers can use MS_SESSION_ID without changing another request's scope.
pub(crate) fn resolve_session_id(explicit: Option<&str>) -> crate::error::Result<Option<String>> {
    if let Some(explicit) = explicit {
        let session = explicit.trim();
        if session.is_empty() {
            return Err(crate::error::MsError::ValidationFailed(
                "session id cannot be empty".to_string(),
            ));
        }
        return Ok(Some(session.to_owned()));
    }
    Ok(std::env::var("MS_SESSION_ID")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty()))
}

fn session_directory(ms_root: &std::path::Path, session_id: Option<&str>) -> std::path::PathBuf {
    session_id.map_or_else(
        || ms_root.to_path_buf(),
        |session| {
            ms_root
                .join("learning_sessions")
                .join(format!("{:x}", Sha256::digest(session.as_bytes())))
        },
    )
}

#[must_use]
pub(crate) fn cooldown_path(
    ms_root: &std::path::Path,
    session_id: Option<&str>,
) -> std::path::PathBuf {
    session_directory(ms_root, session_id).join("cooldowns.json")
}

/// The context in which a recommendation was shown or a skill was loaded.
/// Feedback can arrive from another directory or much later, so learning must
/// use this snapshot rather than recapturing the environment at feedback time.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeedbackContext {
    pub features: ContextFeatures,
    pub signals: SuggestionContext,
}

/// The signals that actually contributed to one displayed recommendation.
/// This is separate from the load context: a skill may be selected or receive
/// feedback in another project after its original suggestion was replaced.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalAttribution {
    pub contributions: HashMap<SignalType, f64>,
    pub context: SuggestionContext,
}

impl SignalAttribution {
    /// Capture positive weighted factors from the scorer used for this skill.
    #[must_use]
    pub fn from_relevance(
        breakdown: &crate::context::scoring::ScoreBreakdown,
        weights: &crate::context::scoring::ScoringWeights,
        context: SuggestionContext,
    ) -> Option<Self> {
        let contributions: HashMap<_, _> = [
            (
                SignalType::ProjectMatch,
                breakdown.project_type,
                weights.project_type,
            ),
            (
                SignalType::FileTypeMatch,
                breakdown.file_patterns,
                weights.file_patterns,
            ),
            (SignalType::CommandPattern, breakdown.tools, weights.tools),
            (SignalType::Trigger, breakdown.signals, weights.signals),
            (
                SignalType::UserHistory,
                breakdown.historical,
                weights.historical,
            ),
        ]
        .into_iter()
        .filter_map(|(signal, score, weight)| {
            (score.is_finite() && score > 0.0 && weight.is_finite() && weight > 0.0)
                .then_some((signal, f64::from(score) * f64::from(weight)))
        })
        .collect();
        (!contributions.is_empty()).then_some(Self {
            contributions,
            context,
        })
    }

    /// Divide one observation among its recorded contributors. Legacy or
    /// malformed snapshots never imply exposure to an unrecorded signal.
    pub(crate) fn update_bandit(&self, bandit: &mut SignalBandit, reward: Reward) {
        let maximum = self
            .contributions
            .values()
            .copied()
            .filter(|value| value.is_finite() && *value > 0.0)
            .fold(0.0_f64, f64::max);
        if maximum == 0.0 {
            return;
        }
        // Scale before summing so even a corrupt but finite, oversized value
        // cannot overflow the normalization or poison a model's probabilities.
        let total: f64 = self
            .contributions
            .values()
            .filter(|value| value.is_finite() && **value > 0.0)
            .map(|value| value / maximum)
            .sum();
        for (signal, contribution) in &self.contributions {
            if contribution.is_finite() && *contribution > 0.0 {
                bandit.update_weighted(
                    *signal,
                    reward,
                    &self.context,
                    (contribution / maximum) / total,
                );
            }
        }
    }
}

/// Tracks skill loading sessions for implicit feedback.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionTracker {
    /// Unique session identifier.
    pub session_id: String,

    /// When the session started.
    pub started_at: Option<DateTime<Utc>>,

    /// Currently loaded skills with their session data.
    loaded_skills: HashMap<String, SkillSession>,

    /// Interaction events during this session.
    interactions: Vec<SessionInteraction>,
}

/// Session data for a single loaded skill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSession {
    /// Skill ID.
    pub skill_id: String,

    /// Durable receipt for this particular disclosure, absent on legacy loads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_id: Option<String>,

    /// When the skill was loaded.
    pub loaded_at: DateTime<Utc>,

    /// When the skill was unloaded (if applicable).
    pub unloaded_at: Option<DateTime<Utc>>,

    /// Interactions with this skill during the session.
    pub interactions: Vec<SkillInteraction>,

    /// Missing for loads recorded before context attribution was available.
    #[serde(default)]
    pub context: Option<FeedbackContext>,

    /// Inherited when selecting a suggestion or redisclosing that active load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_attribution: Option<SignalAttribution>,
}

/// An interaction with a skill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInteraction {
    /// Type of interaction.
    pub interaction_type: InteractionType,

    /// When the interaction occurred.
    pub timestamp: DateTime<Utc>,
}

/// Types of interactions with a skill.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum InteractionType {
    /// Skill content was viewed/displayed.
    ContentViewed,
    /// A rule from the skill was followed.
    RuleFollowed,
    /// An example from the skill was used.
    ExampleUsed,
    /// Checklist item was completed.
    ChecklistProgressed,
    /// Skill was searched for.
    Searched,
    /// Skill was loaded at a specific disclosure level.
    LoadedAtLevel { level: String },
}

/// High-level interaction during a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInteraction {
    /// Skill ID (if skill-specific).
    pub skill_id: Option<String>,

    /// What happened.
    pub event: SessionEvent,

    /// When it happened.
    pub timestamp: DateTime<Utc>,
}

/// Session-level events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SessionEvent {
    /// Session started.
    Started,
    /// Skill was loaded.
    SkillLoaded { skill_id: String },
    /// Skill was unloaded.
    SkillUnloaded { skill_id: String },
    /// Suggestion was shown.
    SuggestionShown { skill_ids: Vec<String> },
    /// Suggestion was selected.
    SuggestionSelected { skill_id: String },
    /// Session ended.
    Ended,
}

impl SessionTracker {
    /// Create a new session tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            session_id: uuid::Uuid::new_v4().to_string(),
            started_at: Some(Utc::now()),
            loaded_skills: HashMap::new(),
            interactions: vec![SessionInteraction {
                skill_id: None,
                event: SessionEvent::Started,
                timestamp: Utc::now(),
            }],
        }
    }

    /// Create a tracker with a specific session ID.
    #[must_use]
    pub fn with_id(session_id: String) -> Self {
        Self {
            session_id,
            started_at: Some(Utc::now()),
            loaded_skills: HashMap::new(),
            interactions: vec![SessionInteraction {
                skill_id: None,
                event: SessionEvent::Started,
                timestamp: Utc::now(),
            }],
        }
    }

    /// Record that a skill was loaded.
    pub fn on_skill_load(&mut self, skill_id: &str, context: Option<FeedbackContext>) {
        let now = Utc::now();
        self.loaded_skills.insert(
            skill_id.to_string(),
            SkillSession {
                skill_id: skill_id.to_string(),
                usage_id: None,
                loaded_at: now,
                unloaded_at: None,
                interactions: vec![],
                context,
                signal_attribution: None,
            },
        );
        self.interactions.push(SessionInteraction {
            skill_id: Some(skill_id.to_string()),
            event: SessionEvent::SkillLoaded {
                skill_id: skill_id.to_string(),
            },
            timestamp: now,
        });
    }

    /// Record that a skill was unloaded.
    pub fn on_skill_unload(&mut self, skill_id: &str) -> Option<SkillFeedback> {
        let session = self.loaded_skills.get_mut(skill_id)?;
        if session.unloaded_at.is_some() {
            return None;
        }
        let now = Utc::now();
        session.unloaded_at = Some(now);
        let feedback = Self::compute_implicit_feedback_static(session);
        self.interactions.push(SessionInteraction {
            skill_id: Some(skill_id.to_string()),
            event: SessionEvent::SkillUnloaded {
                skill_id: skill_id.to_string(),
            },
            timestamp: now,
        });

        Some(feedback)
    }

    /// Record an interaction with a skill.
    pub fn record_interaction(&mut self, skill_id: &str, interaction_type: InteractionType) {
        if let Some(session) = self.loaded_skills.get_mut(skill_id) {
            session.interactions.push(SkillInteraction {
                interaction_type,
                timestamp: Utc::now(),
            });
        }
    }

    /// Check if a skill is currently loaded.
    #[must_use]
    pub fn is_skill_loaded(&self, skill_id: &str) -> bool {
        self.loaded_skills
            .get(skill_id)
            .map_or(false, |s| s.unloaded_at.is_none())
    }

    /// Get the duration a skill has been loaded (in minutes).
    #[must_use]
    pub fn skill_load_duration_minutes(&self, skill_id: &str) -> Option<u32> {
        self.loaded_skills.get(skill_id).map(|session| {
            let end = session.unloaded_at.unwrap_or_else(Utc::now);
            let duration = end.signed_duration_since(session.loaded_at);
            duration.num_minutes().max(0) as u32
        })
    }

    /// End the session and return feedback for all loaded skills.
    pub fn end_session(&mut self) -> Vec<(String, SkillFeedback)> {
        let now = Utc::now();
        self.interactions.push(SessionInteraction {
            skill_id: None,
            event: SessionEvent::Ended,
            timestamp: now,
        });

        let mut feedbacks = Vec::new();
        for (skill_id, session) in &mut self.loaded_skills {
            if session.unloaded_at.is_some() {
                continue;
            }
            session.unloaded_at = Some(now);
            let feedback = Self::compute_implicit_feedback_static(session);
            feedbacks.push((skill_id.clone(), feedback));
        }
        feedbacks
    }

    /// Compute implicit feedback based on a skill session.
    fn compute_implicit_feedback_static(session: &SkillSession) -> SkillFeedback {
        let end = session.unloaded_at.unwrap_or_else(Utc::now);
        let duration = end.signed_duration_since(session.loaded_at);
        let base_minutes = duration.num_minutes().max(0) as u32;
        let bonus_minutes: u32 = session
            .interactions
            .iter()
            .map(|i| match &i.interaction_type {
                InteractionType::RuleFollowed
                | InteractionType::ExampleUsed
                | InteractionType::ChecklistProgressed => 2,
                InteractionType::ContentViewed
                | InteractionType::Searched
                | InteractionType::LoadedAtLevel { .. } => 0,
            })
            .sum();
        let minutes = base_minutes.saturating_add(bonus_minutes);

        if minutes < 1 && session.interactions.is_empty() {
            SkillFeedback::UnloadedQuickly
        } else if bonus_minutes == 0 {
            SkillFeedback::LoadedOnly
        } else {
            SkillFeedback::UsedDuration {
                minutes: minutes.max(1),
            }
        }
    }

    /// Get session statistics.
    #[must_use]
    pub fn stats(&self) -> SessionStats {
        let total_loaded = self.loaded_skills.len();
        let currently_loaded = self
            .loaded_skills
            .values()
            .filter(|s| s.unloaded_at.is_none())
            .count();
        let total_interactions: usize = self
            .loaded_skills
            .values()
            .map(|s| s.interactions.len())
            .sum();

        SessionStats {
            session_id: self.session_id.clone(),
            started_at: self.started_at,
            total_skills_loaded: total_loaded,
            currently_loaded,
            total_interactions,
        }
    }
}

/// Session statistics summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStats {
    /// Session ID.
    pub session_id: String,
    /// When the session started.
    pub started_at: Option<DateTime<Utc>>,
    /// Total skills loaded during session.
    pub total_skills_loaded: usize,
    /// Skills still loaded.
    pub currently_loaded: usize,
    /// Total interactions with skills.
    pub total_interactions: usize,
}

/// Tracks suggestions shown to users for feedback collection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SuggestionTracker {
    /// Suggestions that have been shown.
    shown_suggestions: HashMap<String, SuggestionRecord>,

    /// Timestamp of the last suggestion display.
    last_suggestion_time: Option<DateTime<Utc>>,
}

/// Record of a suggestion that was shown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestionRecord {
    /// Skill ID that was suggested.
    pub skill_id: String,

    /// When the suggestion was shown.
    pub shown_at: DateTime<Utc>,

    /// Context fingerprint hash when shown (u64 hash of the full ContextFingerprint).
    pub context_fingerprint_hash: Option<u64>,

    /// Position in the suggestion list (0 = top).
    pub position: usize,

    /// What happened with this suggestion.
    pub outcome: SuggestionOutcome,

    /// Missing for suggestions recorded before context attribution was available.
    #[serde(default)]
    pub context: Option<FeedbackContext>,

    /// Absent for historical suggestions and rankings without signal weighting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_attribution: Option<SignalAttribution>,
}

/// Outcome of a suggestion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SuggestionOutcome {
    /// Suggestion is pending (not yet acted upon).
    Pending,
    /// User selected/loaded this skill.
    Selected,
    /// Suggestion was ignored (session ended without selection).
    Ignored,
    /// User explicitly hid this skill.
    Hidden,
    /// Explicit feedback supersedes implicit selection/ignore signals.
    FeedbackProvided,
}

impl SuggestionTracker {
    /// Create a new suggestion tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that suggestions were shown to the user.
    pub fn record_suggestions(
        &mut self,
        skill_ids: &[String],
        context_fingerprint_hash: Option<u64>,
        context: Option<FeedbackContext>,
    ) {
        self.record_suggestions_with_attributions(
            skill_ids,
            context_fingerprint_hash,
            context,
            &HashMap::new(),
        );
    }

    /// Record each skill's own scoring evidence alongside the shared context.
    pub fn record_suggestions_with_attributions(
        &mut self,
        skill_ids: &[String],
        context_fingerprint_hash: Option<u64>,
        context: Option<FeedbackContext>,
        attributions: &HashMap<String, SignalAttribution>,
    ) {
        let now = Utc::now();
        self.last_suggestion_time = Some(now);

        for (position, skill_id) in skill_ids.iter().enumerate() {
            // Only record if not already pending
            if !self
                .shown_suggestions
                .get(skill_id)
                .map_or(false, |r| r.outcome == SuggestionOutcome::Pending)
            {
                self.shown_suggestions.insert(
                    skill_id.clone(),
                    SuggestionRecord {
                        skill_id: skill_id.clone(),
                        shown_at: now,
                        context_fingerprint_hash,
                        position,
                        outcome: SuggestionOutcome::Pending,
                        context: context.clone(),
                        signal_attribution: attributions.get(skill_id).cloned(),
                    },
                );
            }
        }
    }

    /// Record that a user selected a suggestion.
    pub fn on_suggestion_selected(&mut self, skill_id: &str) {
        if let Some(record) = self.shown_suggestions.get_mut(skill_id) {
            record.outcome = SuggestionOutcome::Selected;
        }
    }

    /// Record that a user hid a suggestion.
    pub fn on_suggestion_hidden(&mut self, skill_id: &str) {
        if let Some(record) = self.shown_suggestions.get_mut(skill_id) {
            record.outcome = SuggestionOutcome::Hidden;
        }
    }

    /// The snapshot associated with the suggestion, independent of later loads.
    #[must_use]
    pub fn context_for_skill(&self, skill_id: &str) -> Option<&FeedbackContext> {
        self.shown_suggestions
            .get(skill_id)
            .and_then(|record| record.context.as_ref())
    }

    /// End tracking and return feedback for ignored suggestions.
    pub fn end_tracking(&mut self) -> Vec<(String, SkillFeedback)> {
        let mut feedbacks = Vec::new();

        for (skill_id, record) in &mut self.shown_suggestions {
            if record.outcome == SuggestionOutcome::Pending {
                record.outcome = SuggestionOutcome::Ignored;
                feedbacks.push((skill_id.clone(), SkillFeedback::Ignored));
            }
        }

        feedbacks
    }

    /// Get pending suggestions that haven't been acted upon.
    #[must_use]
    pub fn pending_suggestions(&self) -> Vec<&SuggestionRecord> {
        self.shown_suggestions
            .values()
            .filter(|r| r.outcome == SuggestionOutcome::Pending)
            .collect()
    }

    /// Get all suggestion records.
    #[must_use]
    pub fn all_suggestions(&self) -> Vec<&SuggestionRecord> {
        self.shown_suggestions.values().collect()
    }

    /// Clear all tracked suggestions.
    pub fn clear(&mut self) {
        self.shown_suggestions.clear();
        self.last_suggestion_time = None;
    }
}

/// Combines session and suggestion tracking.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeedbackCollector {
    /// Session tracker for skill load/unload signals.
    pub session: SessionTracker,

    /// Suggestion tracker for suggestion selection signals.
    pub suggestions: SuggestionTracker,
}

impl FeedbackCollector {
    /// Create a new feedback collector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            session: SessionTracker::new(),
            suggestions: SuggestionTracker::new(),
        }
    }

    /// Create with a specific session ID.
    #[must_use]
    pub fn with_session_id(session_id: String) -> Self {
        Self {
            session: SessionTracker::with_id(session_id),
            suggestions: SuggestionTracker::new(),
        }
    }

    /// Default persistence path under `ms_root`.
    #[must_use]
    pub fn default_path(ms_root: &std::path::Path) -> std::path::PathBuf {
        ms_root.join("suggestion_tracking.json")
    }

    /// Named sessions use a stable, path-safe directory. The unnamed scope
    /// retains its historical location without assigning old records a session.
    #[must_use]
    pub fn path_for_session(
        ms_root: &std::path::Path,
        session_id: Option<&str>,
    ) -> std::path::PathBuf {
        session_directory(ms_root, session_id).join("suggestion_tracking.json")
    }

    /// Read the requested session without consulting process environment. This
    /// also makes recovery safe when a different agent replays a journal.
    pub fn load_for_session(
        ms_root: &std::path::Path,
        session_id: Option<&str>,
    ) -> crate::error::Result<Self> {
        let path = Self::path_for_session(ms_root, session_id);
        if !path.exists() {
            return Ok(session_id.map_or_else(Self::new, |id| Self::with_session_id(id.to_owned())));
        }
        let collector = Self::load_checked(&path)?;
        if let Some(expected) = session_id
            && collector.session_id() != expected
        {
            return Err(crate::error::MsError::ValidationFailed(format!(
                "suggestion tracking session does not match '{expected}'"
            )));
        }
        Ok(collector)
    }

    /// Load a `FeedbackCollector` from disk, returning an error if an existing file
    /// cannot be read or parsed so callers do not silently overwrite corrupt state.
    pub fn load_checked(path: &std::path::Path) -> crate::error::Result<Self> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).map_err(|err| {
            crate::error::MsError::Serialization(format!(
                "suggestion tracking parse ({}): {err}",
                path.display()
            ))
        })
    }

    /// Load a `FeedbackCollector` from disk, falling back to a new instance.
    #[must_use]
    pub fn load(path: &std::path::Path) -> Self {
        Self::load_checked(path).unwrap_or_else(|_| Self::new())
    }

    /// Save the `FeedbackCollector` to disk.
    pub fn save(&self, path: &std::path::Path) -> crate::error::Result<()> {
        crate::core::recovery::atomic_write(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Record skill load event.
    pub fn on_skill_load(&mut self, skill_id: &str, context: Option<FeedbackContext>) {
        let pending = self
            .suggestions
            .shown_suggestions
            .get(skill_id)
            .filter(|record| record.outcome == SuggestionOutcome::Pending);
        let attribution = if let Some(record) = pending {
            record.signal_attribution.clone()
        } else {
            // A brief-to-full redisclosure is still the same observed load.
            // Once it was settled, a fresh manual load has no signal exposure.
            self.session
                .loaded_skills
                .get(skill_id)
                .filter(|session| session.unloaded_at.is_none())
                .and_then(|session| session.signal_attribution.clone())
        };
        self.session.on_skill_load(skill_id, context);
        if let Some(session) = self.session.loaded_skills.get_mut(skill_id) {
            session.signal_attribution = attribution;
        }
        // If this skill was suggested, mark it as selected
        self.suggestions.on_suggestion_selected(skill_id);
    }

    /// Attach a receipt after capturing the pending suggestion's attribution.
    pub fn on_skill_load_with_receipt(
        &mut self,
        skill_id: &str,
        context: Option<FeedbackContext>,
        usage_id: &str,
    ) {
        self.on_skill_load(skill_id, context);
        if let Some(session) = self.session.loaded_skills.get_mut(skill_id) {
            session.usage_id = Some(usage_id.to_owned());
        }
    }

    /// Record skill unload event.
    pub fn on_skill_unload(&mut self, skill_id: &str) -> Option<SkillFeedback> {
        self.session.on_skill_unload(skill_id)
    }

    /// Record suggestions shown.
    pub fn on_suggestions_shown(
        &mut self,
        skill_ids: &[String],
        context_fingerprint_hash: Option<u64>,
        context: Option<FeedbackContext>,
    ) {
        self.suggestions
            .record_suggestions(skill_ids, context_fingerprint_hash, context);
    }

    pub fn on_suggestions_shown_with_attributions(
        &mut self,
        skill_ids: &[String],
        context_fingerprint_hash: Option<u64>,
        context: Option<FeedbackContext>,
        attributions: &HashMap<String, SignalAttribution>,
    ) {
        self.suggestions.record_suggestions_with_attributions(
            skill_ids,
            context_fingerprint_hash,
            context,
            attributions,
        );
    }

    /// Use the actual load context while a skill is active. A recommendation
    /// shown after that load ended becomes the next feedback target. Missing
    /// legacy snapshots stay unattributed rather than using today's directory.
    #[must_use]
    pub fn context_for_skill(&self, skill_id: &str) -> Option<&FeedbackContext> {
        if let Some(session) = self.session.loaded_skills.get(skill_id) {
            if let Some(suggestion) = self.suggestions.shown_suggestions.get(skill_id) {
                if session
                    .unloaded_at
                    .is_some_and(|ended_at| suggestion.shown_at > ended_at)
                {
                    return suggestion.context.as_ref();
                }
            }
            session.context.as_ref()
        } else {
            self.suggestions.context_for_skill(skill_id)
        }
    }

    /// Match the same feedback target as `context_for_skill`, retaining the
    /// recommendation's original signal context even if its load moved projects.
    #[must_use]
    pub fn signal_attribution_for_skill(&self, skill_id: &str) -> Option<&SignalAttribution> {
        let suggestion = self.suggestions.shown_suggestions.get(skill_id);
        if let Some(session) = self.session.loaded_skills.get(skill_id) {
            if let Some(suggestion) = suggestion
                && session
                    .unloaded_at
                    .is_some_and(|ended_at| suggestion.shown_at > ended_at)
            {
                return suggestion.signal_attribution.as_ref();
            }
            session.signal_attribution.as_ref()
        } else {
            suggestion.and_then(|record| record.signal_attribution.as_ref())
        }
    }

    /// Settle only this skill. Explicit feedback is the observation; do not also
    /// emit unload rewards or mark unrelated recommendations as ignored.
    pub fn on_explicit_feedback(&mut self, skill_id: &str) {
        let _ = self.session.on_skill_unload(skill_id);
        if let Some(record) = self.suggestions.shown_suggestions.get_mut(skill_id) {
            record.outcome = SuggestionOutcome::FeedbackProvided;
        }
    }

    /// A delayed observation must not settle a later load or a suggestion shown
    /// after the targeted load. Receiptless legacy observations retain their
    /// historical behavior in the unnamed/session-selected tracker only.
    pub fn on_explicit_feedback_for_usage(&mut self, skill_id: &str, usage_id: Option<&str>) {
        let Some(usage_id) = usage_id else {
            self.on_explicit_feedback(skill_id);
            return;
        };
        let Some(session) = self.session.loaded_skills.get(skill_id) else {
            return;
        };
        if session.usage_id.as_deref() != Some(usage_id) {
            return;
        }
        let loaded_at = session.loaded_at;
        let _ = self.session.on_skill_unload(skill_id);
        if let Some(record) = self.suggestions.shown_suggestions.get_mut(skill_id)
            && record.shown_at <= loaded_at
        {
            record.outcome = SuggestionOutcome::FeedbackProvided;
        }
    }

    /// End the session and collect all feedback.
    pub fn end_session(&mut self) -> Vec<(String, SkillFeedback)> {
        let mut all_feedback = Vec::new();

        // Get session feedback for loaded skills
        all_feedback.extend(self.session.end_session());

        // Get feedback for ignored suggestions
        all_feedback.extend(self.suggestions.end_tracking());

        all_feedback
    }

    /// Get session ID.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session.session_id
    }

    /// Update a contextual bandit with feedback from a single skill interaction.
    ///
    /// Call this after skill unload events to provide incremental feedback.
    pub fn update_bandit_for_skill(
        &self,
        bandit: &mut ContextualBandit,
        skill_id: &str,
        feedback: &SkillFeedback,
        features: &ContextFeatures,
    ) {
        let features = self
            .context_for_skill(skill_id)
            .map_or(features, |context| &context.features);
        bandit.update(skill_id, features, feedback);
    }

    /// End session and flush all collected feedback to the bandit.
    ///
    /// This collects all implicit feedback (from loaded skills and ignored suggestions)
    /// and updates the bandit for each skill.
    pub fn end_session_and_update_bandit(
        &mut self,
        bandit: &mut ContextualBandit,
        features: &ContextFeatures,
    ) -> Vec<(String, SkillFeedback)> {
        let mut all_feedback = self.session.end_session();
        for (skill_id, feedback) in &all_feedback {
            self.update_bandit_for_skill(bandit, skill_id, feedback, features);
        }
        let ignored = self.suggestions.end_tracking();
        for (skill_id, feedback) in &ignored {
            let features = self
                .suggestions
                .context_for_skill(skill_id)
                .map_or(features, |context| &context.features);
            bandit.update(skill_id, features, feedback);
        }
        all_feedback.extend(ignored);
        all_feedback
    }

    /// Record skill unload and immediately update the bandit.
    ///
    /// Convenience method that combines unload tracking with bandit update.
    pub fn on_skill_unload_and_update_bandit(
        &mut self,
        skill_id: &str,
        bandit: &mut ContextualBandit,
        features: &ContextFeatures,
    ) -> Option<SkillFeedback> {
        if let Some(feedback) = self.on_skill_unload(skill_id) {
            self.update_bandit_for_skill(bandit, skill_id, &feedback, features);
            Some(feedback)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_tracker_new() {
        let tracker = SessionTracker::new();
        assert!(!tracker.session_id.is_empty());
        assert!(tracker.started_at.is_some());
    }

    #[test]
    fn test_skill_load_unload() {
        let mut tracker = SessionTracker::new();

        tracker.on_skill_load("rust-errors", None);
        assert!(tracker.is_skill_loaded("rust-errors"));

        let feedback = tracker.on_skill_unload("rust-errors");
        assert!(feedback.is_some());
        // Quick unload since no time elapsed
        assert!(matches!(feedback.unwrap(), SkillFeedback::UnloadedQuickly));
    }

    #[test]
    fn test_skill_with_interactions() {
        let mut tracker = SessionTracker::new();

        tracker.on_skill_load("rust-errors", None);
        tracker.record_interaction("rust-errors", InteractionType::ContentViewed);
        tracker.record_interaction("rust-errors", InteractionType::RuleFollowed);

        // End session should produce feedback
        let feedbacks = tracker.end_session();
        assert_eq!(feedbacks.len(), 1);

        // Should be LoadedOnly or UsedDuration depending on timing
        let (skill_id, _feedback) = &feedbacks[0];
        assert_eq!(skill_id, "rust-errors");
    }

    #[test]
    fn test_session_stats() {
        let mut tracker = SessionTracker::new();

        tracker.on_skill_load("skill-a", None);
        tracker.on_skill_load("skill-b", None);
        tracker.record_interaction("skill-a", InteractionType::ExampleUsed);
        let _ = tracker.on_skill_unload("skill-b");

        let stats = tracker.stats();
        assert_eq!(stats.total_skills_loaded, 2);
        assert_eq!(stats.currently_loaded, 1);
        assert_eq!(stats.total_interactions, 1);
    }

    #[test]
    fn test_suggestion_tracker() {
        let mut tracker = SuggestionTracker::new();

        tracker.record_suggestions(&["skill-a".to_string(), "skill-b".to_string()], None, None);

        assert_eq!(tracker.pending_suggestions().len(), 2);

        tracker.on_suggestion_selected("skill-a");

        let pending = tracker.pending_suggestions();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].skill_id, "skill-b");
    }

    #[test]
    fn test_suggestion_end_tracking() {
        let mut tracker = SuggestionTracker::new();

        tracker.record_suggestions(
            &[
                "skill-a".to_string(),
                "skill-b".to_string(),
                "skill-c".to_string(),
            ],
            None,
            None,
        );

        tracker.on_suggestion_selected("skill-a");
        tracker.on_suggestion_hidden("skill-b");

        let feedbacks = tracker.end_tracking();

        // Only skill-c was ignored
        assert_eq!(feedbacks.len(), 1);
        assert_eq!(feedbacks[0].0, "skill-c");
        assert!(matches!(feedbacks[0].1, SkillFeedback::Ignored));
    }

    #[test]
    fn test_feedback_collector_integration() {
        let mut collector = FeedbackCollector::new();

        // Show suggestions
        collector.on_suggestions_shown(&["skill-a".to_string(), "skill-b".to_string()], None, None);

        // Load skill-a (marks as selected)
        collector.on_skill_load("skill-a", None);

        // Unload skill-a quickly
        let feedback = collector.on_skill_unload("skill-a");
        assert!(feedback.is_some());

        // End session
        let all_feedback = collector.end_session();

        // The unloaded skill was already observed; only skill-b is still pending.
        assert_eq!(all_feedback.len(), 1);
        assert_eq!(all_feedback[0].0, "skill-b");
        assert!(collector.end_session().is_empty());
    }

    #[test]
    fn test_feedback_collector_session_id() {
        let collector = FeedbackCollector::with_session_id("test-session-123".to_string());
        assert_eq!(collector.session_id(), "test-session-123");
    }

    #[test]
    fn named_sessions_have_isolated_safe_paths_and_preserve_legacy_state() {
        let temp = tempfile::tempdir().unwrap();
        let mut legacy = FeedbackCollector::with_session_id("old-file-identity".into());
        legacy.on_suggestions_shown(&["legacy".into()], None, None);
        let legacy_path = FeedbackCollector::default_path(temp.path());
        legacy.save(&legacy_path).unwrap();
        let legacy_bytes = std::fs::read(&legacy_path).unwrap();

        for id in ["agent-a", "agent-b", "../../escape/agent", "agent:λ"] {
            let path = FeedbackCollector::path_for_session(temp.path(), Some(id));
            assert!(path.starts_with(temp.path().join("learning_sessions")));
            assert_eq!(path.parent().unwrap().file_name().unwrap().len(), 64);
            assert_eq!(
                path,
                FeedbackCollector::path_for_session(temp.path(), Some(id))
            );
            let collector = FeedbackCollector::load_for_session(temp.path(), Some(id)).unwrap();
            assert_eq!(collector.session_id(), id);
            assert!(collector.suggestions.pending_suggestions().is_empty());
            collector.save(&path).unwrap();
        }
        assert_ne!(
            FeedbackCollector::path_for_session(temp.path(), Some("agent-a")),
            FeedbackCollector::path_for_session(temp.path(), Some("agent-b"))
        );
        assert_eq!(std::fs::read(legacy_path).unwrap(), legacy_bytes);
        assert!(resolve_session_id(Some("  ")).is_err());
        assert_eq!(
            resolve_session_id(Some(" agent-a ")).unwrap().as_deref(),
            Some("agent-a")
        );
    }

    #[test]
    fn receipt_feedback_keeps_newer_recommendations_pending() {
        let mut collector = FeedbackCollector::with_session_id("agent-a".into());
        collector.on_suggestions_shown(&["subject".into()], None, None);
        collector.on_skill_load_with_receipt("subject", None, "original-load");
        collector.on_suggestions_shown(&["subject".into()], None, None);
        let loaded_at = collector.session.loaded_skills["subject"].loaded_at;
        collector
            .suggestions
            .shown_suggestions
            .get_mut("subject")
            .unwrap()
            .shown_at = loaded_at + chrono::Duration::seconds(1);
        collector.on_explicit_feedback_for_usage("subject", Some("original-load"));
        assert!(!collector.session.is_skill_loaded("subject"));
        assert_eq!(collector.suggestions.pending_suggestions().len(), 1);

        collector.on_skill_load_with_receipt("subject", None, "newer-load");
        collector.on_explicit_feedback_for_usage("subject", Some("original-load"));
        assert!(collector.session.is_skill_loaded("subject"));
        assert_eq!(
            collector.session.loaded_skills["subject"]
                .usage_id
                .as_deref(),
            Some("newer-load")
        );
    }

    #[test]
    fn test_loaded_duration_calculation() {
        let mut tracker = SessionTracker::new();
        tracker.on_skill_load("skill-a", None);

        // Duration should be 0 or close to 0 immediately
        let duration = tracker.skill_load_duration_minutes("skill-a");
        assert!(duration.is_some());
        assert!(duration.unwrap() < 1);
    }

    #[test]
    fn test_feedback_collector_persistence_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let path = FeedbackCollector::default_path(temp.path());
        let mut collector = FeedbackCollector::new();
        collector.on_suggestions_shown(&["s1".to_string(), "s2".to_string()], Some(42), None);
        collector.on_skill_load("s1", None);
        collector.save(&path).unwrap();

        let mut loaded = FeedbackCollector::load(&path);
        assert_eq!(loaded.suggestions.pending_suggestions().len(), 1);
        assert_eq!(loaded.suggestions.pending_suggestions()[0].skill_id, "s2");
        let ignored = loaded.suggestions.end_tracking();
        assert_eq!(ignored.len(), 1);
        assert_eq!(ignored[0].0, "s2");
    }

    fn project_context(index: usize) -> FeedbackContext {
        let mut context = FeedbackContext::default();
        context.features.project_type[index] = 1.0;
        context.signals.tech_stack = Some(format!("project-{index}"));
        context
    }

    fn attribution(signal: SignalType, project: &str) -> SignalAttribution {
        SignalAttribution {
            contributions: HashMap::from([(signal, 1.0)]),
            context: SuggestionContext {
                tech_stack: Some(project.to_string()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn attributed_feedback_learns_distinct_weights_from_actual_scorer_factors() {
        use crate::context::scoring::{ScoreBreakdown, ScoringWeights};

        let context = project_context(0).signals;
        let attribution = SignalAttribution::from_relevance(
            &ScoreBreakdown {
                project_type: 1.0,
                file_patterns: 0.5,
                ..Default::default()
            },
            &ScoringWeights::new(0.3, 0.2, 0.2, 0.2, 0.1),
            context.clone(),
        )
        .unwrap();
        let mut bandit = SignalBandit::new();
        attribution.update_bandit(&mut bandit, Reward::Success);
        assert!((bandit.arms[&SignalType::ProjectMatch].successes - 0.75).abs() < 1e-6);
        assert!((bandit.arms[&SignalType::FileTypeMatch].successes - 0.25).abs() < 1e-6);
        for signal in [
            SignalType::Bm25,
            SignalType::Embedding,
            SignalType::Freshness,
            SignalType::CommandPattern,
            SignalType::Trigger,
            SignalType::UserHistory,
        ] {
            assert_eq!(bandit.arms[&signal].observations(), 0.0);
        }
        let weights = bandit.estimated_weights(&context);
        assert!(weights.get(SignalType::ProjectMatch) > weights.get(SignalType::FileTypeMatch));
        assert!(weights.get(SignalType::FileTypeMatch) > weights.get(SignalType::Embedding));

        let file_failure = SignalAttribution {
            contributions: HashMap::from([(SignalType::FileTypeMatch, 1.0)]),
            context: context.clone(),
        };
        for _ in 0..5 {
            file_failure.update_bandit(&mut bandit, Reward::Failure);
        }
        let weights = bandit.estimated_weights(&context);
        assert!(weights.get(SignalType::ProjectMatch) > weights.get(SignalType::Embedding));
        assert!(weights.get(SignalType::FileTypeMatch) < weights.get(SignalType::Embedding));
        assert_eq!(bandit.arms[&SignalType::ProjectMatch].failures, 0.0);
    }

    #[test]
    fn attribution_ignores_unmatched_disabled_and_invalid_factors() {
        use crate::context::scoring::{ScoreBreakdown, ScoringWeights};

        assert!(
            SignalAttribution::from_relevance(
                &ScoreBreakdown {
                    project_type: 1.0,
                    file_patterns: 0.0,
                    tools: f32::NAN,
                    signals: f32::INFINITY,
                    historical: -1.0,
                },
                &ScoringWeights::new(0.0, 1.0, 1.0, 1.0, -1.0),
                SuggestionContext::default(),
            )
            .is_none()
        );

        let malformed = SignalAttribution {
            contributions: HashMap::from([
                (SignalType::ProjectMatch, f64::MAX),
                (SignalType::FileTypeMatch, f64::MAX),
                (SignalType::Embedding, f64::NAN),
                (SignalType::Bm25, f64::INFINITY),
                (SignalType::Trigger, -1.0),
                (SignalType::Freshness, 0.0),
            ]),
            context: SuggestionContext::default(),
        };
        let mut bandit = SignalBandit::new();
        malformed.update_bandit(&mut bandit, Reward::Success);
        assert_eq!(bandit.arms[&SignalType::ProjectMatch].successes, 0.5);
        assert_eq!(bandit.arms[&SignalType::FileTypeMatch].successes, 0.5);
        assert_eq!(
            bandit
                .arms
                .values()
                .map(|arm| arm.observations())
                .sum::<f64>(),
            1.0
        );
        assert!(
            bandit
                .arms
                .values()
                .all(|arm| arm.estimated_prob.is_finite())
        );
    }

    #[test]
    fn selected_attribution_survives_recommendation_replacement_and_project_change() {
        let temp = tempfile::tempdir().unwrap();
        let path = FeedbackCollector::default_path(temp.path());
        let mut collector = FeedbackCollector::new();
        collector.on_suggestions_shown_with_attributions(
            &["skill".to_string(), "other".to_string()],
            Some(1),
            Some(project_context(0)),
            &HashMap::from([
                (
                    "skill".to_string(),
                    attribution(SignalType::ProjectMatch, "rust"),
                ),
                ("other".to_string(), attribution(SignalType::Trigger, "go")),
            ]),
        );
        collector.on_skill_load("skill", Some(project_context(2)));
        collector.on_suggestions_shown_with_attributions(
            &["skill".to_string()],
            Some(2),
            Some(project_context(2)),
            &HashMap::from([(
                "skill".to_string(),
                attribution(SignalType::FileTypeMatch, "python"),
            )]),
        );
        collector.save(&path).unwrap();
        let mut restored = FeedbackCollector::load_checked(&path).unwrap();
        let selected = restored.signal_attribution_for_skill("skill").unwrap();
        assert_eq!(selected.context.tech_stack.as_deref(), Some("rust"));
        assert_eq!(
            selected.contributions,
            HashMap::from([(SignalType::ProjectMatch, 1.0)])
        );
        assert_eq!(
            restored
                .context_for_skill("skill")
                .unwrap()
                .features
                .project_type[2],
            1.0
        );
        assert_eq!(
            restored
                .signal_attribution_for_skill("other")
                .unwrap()
                .context
                .tech_stack
                .as_deref(),
            Some("go")
        );

        restored.on_explicit_feedback("skill");
        restored.on_suggestions_shown_with_attributions(
            &["skill".to_string()],
            Some(3),
            Some(project_context(2)),
            &HashMap::from([(
                "skill".to_string(),
                attribution(SignalType::FileTypeMatch, "python"),
            )]),
        );
        let ended_at = restored.session.loaded_skills["skill"].unloaded_at.unwrap();
        restored
            .suggestions
            .shown_suggestions
            .get_mut("skill")
            .unwrap()
            .shown_at = ended_at + chrono::Duration::seconds(1);
        let latest = restored.signal_attribution_for_skill("skill").unwrap();
        assert_eq!(latest.context.tech_stack.as_deref(), Some("python"));
        restored.on_skill_load("skill", None);
        assert_eq!(
            restored
                .signal_attribution_for_skill("skill")
                .unwrap()
                .contributions,
            HashMap::from([(SignalType::FileTypeMatch, 1.0)])
        );
    }

    #[test]
    fn direct_or_historical_load_never_borrows_prior_signal_exposure() {
        let mut collector = FeedbackCollector::new();
        collector.on_suggestions_shown_with_attributions(
            &["skill".to_string()],
            None,
            Some(project_context(0)),
            &HashMap::from([(
                "skill".to_string(),
                attribution(SignalType::ProjectMatch, "rust"),
            )]),
        );
        collector.on_skill_load("skill", None);
        assert!(collector.signal_attribution_for_skill("skill").is_some());
        collector.on_skill_load("another", Some(project_context(0)));
        assert!(collector.signal_attribution_for_skill("another").is_none());

        let mut historical = serde_json::to_value(&collector).unwrap();
        historical["session"]["loaded_skills"]["skill"]
            .as_object_mut()
            .unwrap()
            .remove("signal_attribution");
        let historical: FeedbackCollector = serde_json::from_value(historical).unwrap();
        assert!(historical.signal_attribution_for_skill("skill").is_none());

        // Redisclosure preserves the active selection's exposure, but never
        // resurrects it for a new manual load after that observation settled.
        collector.on_skill_load("skill", Some(project_context(2)));
        assert!(collector.signal_attribution_for_skill("skill").is_some());
        collector.on_explicit_feedback("skill");
        collector.on_skill_load("skill", Some(project_context(2)));
        assert!(collector.signal_attribution_for_skill("skill").is_none());
        collector.on_suggestions_shown(&["skill".to_string()], None, Some(project_context(2)));
        collector.on_skill_load("skill", None);
        assert!(collector.signal_attribution_for_skill("skill").is_none());
    }

    #[test]
    fn test_unload_and_session_end_emit_each_load_once() {
        let mut tracker = SessionTracker::new();
        tracker.on_skill_load("first", None);
        tracker.on_skill_load("second", None);
        assert!(tracker.on_skill_unload("first").is_some());
        assert!(tracker.on_skill_unload("first").is_none());

        let remaining = tracker.end_session();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0, "second");
        assert!(tracker.end_session().is_empty());
        assert!(tracker.on_skill_unload("second").is_none());

        tracker.on_skill_load("first", None);
        assert!(tracker.on_skill_unload("first").is_some());
    }

    #[test]
    fn test_displaying_full_content_is_not_evidence_of_use() {
        let mut tracker = SessionTracker::new();
        tracker.on_skill_load("displayed", None);
        tracker.record_interaction(
            "displayed",
            InteractionType::LoadedAtLevel {
                level: "full".to_string(),
            },
        );
        tracker.record_interaction("displayed", InteractionType::ContentViewed);
        tracker.record_interaction("displayed", InteractionType::Searched);
        assert!(matches!(
            tracker.on_skill_unload("displayed"),
            Some(SkillFeedback::LoadedOnly)
        ));

        tracker.on_skill_load("used", None);
        tracker.record_interaction("used", InteractionType::RuleFollowed);
        assert!(matches!(
            tracker.on_skill_unload("used"),
            Some(SkillFeedback::UsedDuration { .. })
        ));
    }

    #[test]
    fn test_explicit_feedback_leaves_other_loads_and_suggestions_active() {
        let mut collector = FeedbackCollector::new();
        collector.on_suggestions_shown(
            &["first".to_string(), "pending".to_string()],
            None,
            Some(project_context(0)),
        );
        collector.on_skill_load("first", Some(project_context(0)));
        collector.on_skill_load("second", Some(project_context(2)));
        collector.on_explicit_feedback("first");

        assert!(!collector.session.is_skill_loaded("first"));
        assert!(collector.session.is_skill_loaded("second"));
        assert_eq!(collector.suggestions.pending_suggestions().len(), 1);
        assert_eq!(
            collector.suggestions.pending_suggestions()[0].skill_id,
            "pending"
        );
        let remaining = collector.end_session();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|(id, _)| id != "first"));
    }

    #[test]
    fn test_feedback_context_survives_persistence_and_new_recommendations() {
        let temp = tempfile::tempdir().unwrap();
        let path = FeedbackCollector::default_path(temp.path());
        let mut collector = FeedbackCollector::new();
        collector.on_suggestions_shown(&["skill".to_string()], Some(1), Some(project_context(2)));
        collector.on_skill_load("skill", Some(project_context(0)));
        collector.save(&path).unwrap();

        let mut loaded = FeedbackCollector::load_checked(&path).unwrap();
        assert_eq!(
            loaded
                .context_for_skill("skill")
                .unwrap()
                .features
                .project_type[0],
            1.0
        );
        loaded.on_explicit_feedback("skill");
        loaded.on_suggestions_shown(&["skill".to_string()], Some(2), Some(project_context(2)));
        // Give the newly shown recommendation a strictly later timestamp
        // without depending on wall-clock precision or sleeping.
        let ended_at = loaded.session.loaded_skills["skill"].unloaded_at.unwrap();
        loaded
            .suggestions
            .shown_suggestions
            .get_mut("skill")
            .unwrap()
            .shown_at = ended_at + chrono::Duration::seconds(1);
        let context = loaded.context_for_skill("skill").unwrap();
        assert_eq!(context.features.project_type[0], 0.0);
        assert_eq!(context.features.project_type[2], 1.0);
    }

    #[test]
    fn test_legacy_load_without_context_does_not_borrow_a_prior_suggestion() {
        let mut collector = FeedbackCollector::new();
        collector.on_suggestions_shown(&["skill".to_string()], None, Some(project_context(0)));
        collector.on_skill_load("skill", None);
        let mut json = serde_json::to_value(&collector).unwrap();
        json["session"]["loaded_skills"]["skill"]
            .as_object_mut()
            .unwrap()
            .remove("context");
        let loaded: FeedbackCollector = serde_json::from_value(json).unwrap();
        assert!(loaded.context_for_skill("skill").is_none());
    }

    #[test]
    fn test_feedback_collector_load_checked_rejects_corrupt_json() {
        let temp = tempfile::tempdir().unwrap();
        let path = FeedbackCollector::default_path(temp.path());

        // Missing file succeeds with a fresh collector.
        let missing = FeedbackCollector::load_checked(&path).unwrap();
        assert!(missing.suggestions.all_suggestions().is_empty());

        // Corrupt existing file must error instead of silently returning default.
        let corrupt = b"{\"session\": broken_json";
        std::fs::write(&path, corrupt).unwrap();
        let err = FeedbackCollector::load_checked(&path)
            .expect_err("corrupt suggestion_tracking.json must error");
        assert!(
            err.to_string().contains("suggestion tracking parse"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);
    }
}
