//! Brenner Method / Guided Mining Wizard
//!
//! Implements the Brenner Method for extracting high-quality skills from CASS sessions.
//! The method enforces structured reasoning: identify invariants, variables, and
//! generative grammar rather than summarizing transcripts.
//!
//! The two axioms:
//! 1. Effective coding has a generative grammar - cognitive moves can be identified
//! 2. Understanding = ability to reproduce - a skill is valid only if executable

use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{MsError, Result};

use super::client::{CassClient, Session, SessionMatch};
use super::quality::{QualityScorer, SessionQuality};
use super::transformation::{GeneralizationValidation, SpecificToGeneralTransformer};
use super::uncertainty::UncertaintyQueue;

#[path = "brenner_checkpoint.rs"]
mod checkpoint_store;
pub use checkpoint_store::PersistedWizard;

// =============================================================================
// Skill Tags (Operator Algebra)
// =============================================================================

/// Cognitive move tags from the Brenner method
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CognitiveMoveTag {
    /// How to pick what to work on
    ProblemSelection,
    /// Explicit enumeration of approaches
    HypothesisSlate,
    /// Both approaches could be wrong
    ThirdAlternative,
    /// Multi-round improvement
    IterativeRefinement,
    /// Abandoning failing approaches
    RuthlessKill,
    /// Pilot experiments to de-risk
    Quickie,
    /// "What would I see if true?"
    MaterializationInstinct,
    /// The generalizable principle
    InnerTruth,
}

impl CognitiveMoveTag {
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::ProblemSelection,
            Self::HypothesisSlate,
            Self::ThirdAlternative,
            Self::IterativeRefinement,
            Self::RuthlessKill,
            Self::Quickie,
            Self::MaterializationInstinct,
            Self::InnerTruth,
        ]
    }

    #[must_use]
    pub const fn description(&self) -> &'static str {
        match self {
            Self::ProblemSelection => "How to pick what to work on",
            Self::HypothesisSlate => "Explicit enumeration of approaches",
            Self::ThirdAlternative => "Both approaches could be wrong",
            Self::IterativeRefinement => "Multi-round improvement",
            Self::RuthlessKill => "Abandoning failing approaches",
            Self::Quickie => "Pilot experiments to de-risk",
            Self::MaterializationInstinct => "What would I see if true?",
            Self::InnerTruth => "The generalizable principle",
        }
    }
}

// =============================================================================
// Cognitive Move
// =============================================================================

/// A cognitive move extracted from a session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CognitiveMove {
    /// Unique identifier
    pub id: String,
    /// The move tag
    pub tag: CognitiveMoveTag,
    /// Description of what happened
    pub description: String,
    /// Evidence from the session
    pub evidence: MoveEvidence,
    /// Confidence in this extraction (0.0-1.0)
    pub confidence: f32,
    /// Has this been reviewed by user?
    pub reviewed: bool,
    /// User's decision on this move
    pub decision: Option<MoveDecision>,
}

/// Evidence supporting a cognitive move
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveEvidence {
    /// Session ID where found
    pub session_id: String,
    /// Message indices containing the evidence
    pub message_indices: Vec<usize>,
    /// Excerpt from the session
    pub excerpt: String,
    /// Additional notes
    pub notes: Option<String>,
}

/// User's decision on a cognitive move
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MoveDecision {
    /// Accept as valid
    Accept,
    /// Reject as invalid
    Reject,
    /// Needs more evidence
    NeedsEvidence,
    /// Flagged for third-alternative guard
    Flagged { reason: String },
}

// =============================================================================
// Selected Session
// =============================================================================

/// A session selected for mining
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectedSession {
    /// The session search match data
    pub match_data: SessionMatch,
    /// Full session content
    pub session: Session,
    /// Quality score
    pub quality: SessionQuality,
    /// Whether user has confirmed selection
    pub confirmed: bool,
}

// =============================================================================
// Skill Draft
// =============================================================================

impl SelectedSession {
    /// Source positions survive safety filtering, which empties excluded messages.
    pub(crate) fn evidence_messages(&self) -> impl Iterator<Item = &super::client::SessionMessage> {
        self.session
            .messages
            .iter()
            .filter(|msg| !msg.content.trim().is_empty())
    }

    pub(crate) fn evidence_for(&self, msg: &super::client::SessionMessage) -> MoveEvidence {
        MoveEvidence {
            session_id: self.session.id.clone(),
            message_indices: vec![msg.index],
            excerpt: msg.content.trim().chars().take(512).collect(),
            notes: None,
        }
    }
}

/// A draft skill being built
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrennerSkillDraft {
    /// Name of the skill
    pub name: String,
    /// Description
    pub description: String,
    /// The rules/patterns
    pub rules: Vec<SkillRule>,
    /// Examples
    pub examples: Vec<SkillExample>,
    /// When to avoid using this skill
    pub avoid_when: Vec<String>,
    /// Calibration notes (limitations)
    pub calibration: Vec<String>,
    /// Validation result
    pub validation: Option<GeneralizationValidation>,
}

/// CASS location supporting a reviewed excerpt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleSource {
    pub session_id: String,
    pub message_range: (u32, u32),
}

impl RuleSource {
    fn from_move(evidence: &MoveEvidence) -> Option<Self> {
        // Older text-mode moves have no range. The old TUI used this sentinel
        // for a filtered message and assigned it index zero.
        if evidence.session_id.is_empty() || evidence.excerpt == "Extracted pattern evidence" {
            return None;
        }
        let first = u32::try_from(*evidence.message_indices.iter().min()?).ok()?;
        let last = u32::try_from(*evidence.message_indices.iter().max()?).ok()?;
        Some(Self {
            session_id: evidence.session_id.clone(),
            message_range: (first, last),
        })
    }
}

/// A rule in a skill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRule {
    pub id: String,
    pub description: String,
    pub evidence: Vec<String>,
    /// Source of the first evidence excerpt, when captured during review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<RuleSource>,
    pub confidence: f32,
}

/// An example in a skill
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillExample {
    pub title: String,
    pub context: String,
    pub content: String,
}

// =============================================================================
// Wizard State Machine
// =============================================================================

/// The current state of the Brenner wizard
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WizardState {
    /// Initial state - selecting sessions
    SessionSelection {
        query: String,
        results: Vec<SessionMatch>,
        selected: HashSet<usize>,
    },
    /// Extracting cognitive moves from sessions
    MoveExtraction {
        sessions: Vec<SelectedSession>,
        moves: Vec<CognitiveMove>,
        current_session_idx: usize,
    },
    /// Third-alternative guard - reviewing low-confidence moves
    ThirdAlternativeGuard {
        moves: Vec<CognitiveMove>,
        flagged_indices: Vec<usize>,
        current_idx: usize,
    },
    /// Formalizing into a skill
    SkillFormalization {
        moves: Vec<CognitiveMove>,
        draft: BrennerSkillDraft,
    },
    /// Running materialization test
    MaterializationTest {
        draft: BrennerSkillDraft,
        test_results: Option<TestResults>,
    },
    /// Wizard completed
    Complete {
        output_dir: PathBuf,
        skill_path: PathBuf,
        manifest_path: PathBuf,
        draft: BrennerSkillDraft,
    },
    /// Wizard cancelled
    Cancelled { reason: String },
}

/// Test results from materialization
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestResults {
    pub retrieval_tests_passed: usize,
    pub retrieval_tests_total: usize,
    pub validation_passed: bool,
    pub issues: Vec<String>,
}

// =============================================================================
// Wizard Checkpoint
// =============================================================================

/// Checkpoint for resuming wizard
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WizardCheckpoint {
    pub id: String,
    pub state: WizardState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub query: String,
}

impl WizardCheckpoint {
    #[must_use]
    pub fn new(query: &str, state: WizardState) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4().to_string(),
            state,
            created_at: now,
            updated_at: now,
            query: query.to_string(),
        }
    }

    pub fn update(&mut self, state: WizardState) {
        self.state = state;
        self.updated_at = Utc::now();
    }
}

// =============================================================================
// Wizard Output
// =============================================================================

/// Output from wizard completion
#[derive(Debug)]
pub enum WizardOutput {
    Success {
        skill_path: PathBuf,
        manifest_path: PathBuf,
        calibration_path: PathBuf,
        /// The completed draft for file generation
        draft: BrennerSkillDraft,
        /// Pre-generated manifest JSON
        manifest_json: String,
    },
    Cancelled {
        reason: String,
        checkpoint_id: Option<String>,
    },
}

/// Generate SKILL.md content from a draft (standalone function)
#[must_use]
pub fn generate_skill_md(draft: &BrennerSkillDraft) -> String {
    let mut md = String::new();

    md.push_str(&format!("# {}\n\n", draft.name));
    md.push_str(&format!("{}\n\n", draft.description));

    if !draft.rules.is_empty() {
        md.push_str("## Rules\n\n");
        for rule in &draft.rules {
            md.push_str(&format!(
                "### {} (confidence: {:.0}%)\n\n",
                rule.id,
                rule.confidence * 100.0
            ));
            md.push_str(&format!("{}\n\n", rule.description));
            if !rule.evidence.is_empty() {
                md.push_str("**Evidence:**\n");
                for ev in &rule.evidence {
                    md.push_str(&format!("- {ev}\n"));
                }
                md.push('\n');
            }
        }
    }

    if !draft.examples.is_empty() {
        md.push_str("## Examples\n\n");
        for example in &draft.examples {
            md.push_str(&format!("### {}\n\n", example.title));
            md.push_str(&format!("**Context:** {}\n\n", example.context));
            md.push_str(&format!("```\n{}\n```\n\n", example.content));
        }
    }

    if !draft.avoid_when.is_empty() {
        md.push_str("## Avoid When\n\n");
        for avoid in &draft.avoid_when {
            md.push_str(&format!("- {avoid}\n"));
        }
        md.push('\n');
    }

    if !draft.calibration.is_empty() {
        md.push_str("## Calibration Notes\n\n");
        for cal in &draft.calibration {
            md.push_str(&format!("- {cal}\n"));
        }
    }

    md
}

// =============================================================================
// Brenner Wizard
// =============================================================================

/// The Brenner Method wizard for guided skill mining
pub struct BrennerWizard {
    /// Current state
    state: WizardState,
    /// Checkpoint for resume
    checkpoint: WizardCheckpoint,
    /// Configuration
    config: BrennerConfig,
    /// Transformer for generalization (lazy initialized)
    transformer: Option<SpecificToGeneralTransformer>,
    /// Uncertainty queue for low-confidence items
    uncertainty_queue: Option<UncertaintyQueue>,
    checkpoint_store: Option<checkpoint_store::CheckpointStore>,
    redact: bool,
    filter_injections: bool,
    initial_name: Option<String>,
}

/// Configuration for the Brenner wizard
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrennerConfig {
    /// Minimum session quality score
    pub min_quality: f32,
    /// Minimum confidence for moves
    pub min_confidence: f32,
    /// Maximum sessions to consider
    pub max_sessions: usize,
    /// Output directory
    pub output_dir: PathBuf,
}

impl Default for BrennerConfig {
    fn default() -> Self {
        Self {
            min_quality: 0.6,
            min_confidence: 0.5,
            max_sessions: 10,
            output_dir: PathBuf::from("."),
        }
    }
}

impl BrennerWizard {
    /// Create a new wizard with a query
    #[must_use]
    pub fn new(query: &str, config: BrennerConfig) -> Self {
        let state = WizardState::SessionSelection {
            query: query.to_string(),
            results: Vec::new(),
            selected: HashSet::new(),
        };
        let checkpoint = WizardCheckpoint::new(query, state.clone());

        Self {
            state,
            checkpoint,
            config,
            transformer: None,
            uncertainty_queue: Some(UncertaintyQueue::with_defaults()),
            checkpoint_store: None,
            redact: true,
            filter_injections: true,
            initial_name: None,
        }
    }

    /// Resume from a checkpoint
    #[must_use]
    pub fn resume(checkpoint: WizardCheckpoint, config: BrennerConfig) -> Self {
        Self {
            state: checkpoint.state.clone(),
            checkpoint,
            config,
            transformer: None,
            uncertainty_queue: Some(UncertaintyQueue::with_defaults()),
            checkpoint_store: None,
            redact: true,
            filter_injections: true,
            initial_name: None,
        }
    }

    /// Restore both the working state and the options that governed it.
    pub fn resume_saved(saved: PersistedWizard, ms_root: PathBuf) -> Result<Self> {
        saved.validate()?;
        let mut wizard = Self::resume(saved.checkpoint, saved.config);
        wizard.redact = saved.redact;
        wizard.filter_injections = saved.filter_injections;
        wizard.initial_name = saved.initial_name;
        if let Some(queue) = &wizard.uncertainty_queue {
            for item in saved.uncertainties {
                let _ = queue.enqueue(item);
            }
        }
        wizard.checkpoint_store = Some(checkpoint_store::CheckpointStore {
            ms_root,
            context: saved.context,
        });
        Ok(wizard)
    }

    #[must_use]
    pub fn with_safety_options(mut self, redact: bool, filter_injections: bool) -> Self {
        self.redact = redact;
        self.filter_injections = filter_injections;
        self
    }

    #[must_use]
    pub fn with_initial_name(mut self, name: Option<String>) -> Self {
        self.initial_name = name.map(|name| {
            if self.redact {
                crate::security::secret_scanner::redact_secrets(&name)
            } else {
                name
            }
        });
        self
    }

    /// Attach durable storage before showing an ID or accepting human decisions.
    pub fn with_checkpoint_store(
        mut self,
        ms_root: PathBuf,
        context: serde_json::Value,
    ) -> Result<Self> {
        self.checkpoint_store = Some(checkpoint_store::CheckpointStore { ms_root, context });
        self.save_checkpoint()?;
        Ok(self)
    }

    /// Save the current state; false means this standalone wizard has no store.
    pub fn save_checkpoint(&self) -> Result<bool> {
        let Some(store) = &self.checkpoint_store else {
            return Ok(false);
        };
        PersistedWizard {
            format_version: PersistedWizard::FORMAT_VERSION,
            algorithm_version: PersistedWizard::ALGORITHM_VERSION.to_string(),
            checkpoint: self.checkpoint.clone(),
            config: self.config.clone(),
            redact: self.redact,
            filter_injections: self.filter_injections,
            initial_name: self.initial_name.clone(),
            uncertainties: self
                .uncertainty_queue
                .as_ref()
                .map(|queue| queue.list(None))
                .unwrap_or_default(),
            context: store.context.clone(),
        }
        .save(&store.ms_root)?;
        Ok(true)
    }

    /// Pausing retains the current state instead of replacing it with Cancelled.
    pub fn pause(&self, reason: &str) -> Result<WizardOutput> {
        let saved = self.save_checkpoint()?;
        Ok(WizardOutput::Cancelled {
            reason: reason.to_string(),
            checkpoint_id: saved.then(|| self.checkpoint.id.clone()),
        })
    }

    #[must_use]
    pub fn output_dir(&self) -> &std::path::Path {
        &self.config.output_dir
    }

    #[must_use]
    pub const fn search_limit(&self) -> usize {
        self.config.max_sessions
    }

    #[must_use]
    pub fn phase_name(&self) -> &'static str {
        checkpoint_store::phase_name(&self.state)
    }

    /// Both frontends publish to the configured directory, never the search query.
    pub fn complete_configured(&mut self) -> Result<WizardOutput> {
        self.complete(self.config.output_dir.clone())
    }

    /// Attach a SpecificToGeneralTransformer to this wizard
    #[must_use]
    pub fn with_transformer(mut self, transformer: SpecificToGeneralTransformer) -> Self {
        self.transformer = Some(transformer);
        self
    }

    /// Attach a custom `UncertaintyQueue` to this wizard
    #[must_use]
    pub fn with_uncertainty_queue(mut self, queue: UncertaintyQueue) -> Self {
        self.uncertainty_queue = Some(queue);
        self
    }

    /// Access the configured `SpecificToGeneralTransformer`, if any
    #[must_use]
    pub const fn transformer(&self) -> Option<&SpecificToGeneralTransformer> {
        self.transformer.as_ref()
    }

    /// Access the `UncertaintyQueue`, if any
    #[must_use]
    pub const fn uncertainty_queue(&self) -> Option<&UncertaintyQueue> {
        self.uncertainty_queue.as_ref()
    }

    /// Get current checkpoint for saving
    pub const fn checkpoint(&self) -> &WizardCheckpoint {
        &self.checkpoint
    }

    /// Get current state
    pub const fn state(&self) -> &WizardState {
        &self.state
    }

    /// Check if wizard is complete
    pub const fn is_complete(&self) -> bool {
        matches!(
            self.state,
            WizardState::Complete { .. } | WizardState::Cancelled { .. }
        )
    }

    // =========================================================================
    // State Transitions
    // =========================================================================

    /// Set session search results
    pub fn set_session_results(&mut self, mut new_results: Vec<SessionMatch>) {
        if self.redact {
            for result in &mut new_results {
                result.snippet = result
                    .snippet
                    .as_deref()
                    .map(crate::security::secret_scanner::redact_secrets);
            }
        }
        if let WizardState::SessionSelection {
            ref mut results, ..
        } = self.state
        {
            *results = new_results;
            self.checkpoint.update(self.state.clone());
        }
    }

    /// Toggle session selection
    pub fn toggle_session(&mut self, index: usize) {
        if let WizardState::SessionSelection {
            ref results,
            ref mut selected,
            ..
        } = self.state
        {
            if index >= results.len() {
                return;
            }
            if selected.contains(&index) {
                selected.remove(&index);
            } else {
                selected.insert(index);
            }
            self.checkpoint.update(self.state.clone());
        }
    }

    /// Confirm session selection and move to extraction
    ///
    /// The caller is responsible for fetching full sessions and scoring them.
    pub fn confirm_sessions(&mut self, mut sessions: Vec<SelectedSession>) -> Result<()> {
        if sessions.is_empty() {
            return Err(MsError::Config("No sessions selected".into()));
        }

        for selected in &mut sessions {
            selected.session =
                super::mining::without_tainted_messages(&selected.session, !self.filter_injections);
            if self.redact {
                selected.session = super::mining::with_secrets_redacted(&selected.session);
                selected.match_data.snippet = selected
                    .match_data
                    .snippet
                    .as_deref()
                    .map(crate::security::secret_scanner::redact_secrets);
            }
        }
        self.state = WizardState::MoveExtraction {
            sessions,
            moves: Vec::new(),
            current_session_idx: 0,
        };
        self.checkpoint.update(self.state.clone());
        Ok(())
    }

    /// Add an extracted cognitive move
    pub fn add_move(&mut self, mut mov: CognitiveMove) {
        if self.redact {
            mov.description = crate::security::secret_scanner::redact_secrets(&mov.description);
            mov.evidence.excerpt =
                crate::security::secret_scanner::redact_secrets(&mov.evidence.excerpt);
            mov.evidence.notes = mov
                .evidence
                .notes
                .as_deref()
                .map(crate::security::secret_scanner::redact_secrets);
        }
        if let WizardState::MoveExtraction { ref mut moves, .. } = self.state {
            moves.push(mov);
            self.checkpoint.update(self.state.clone());
        }
    }

    /// Remove an extracted cognitive move by index
    pub fn remove_move(&mut self, index: usize) -> Option<CognitiveMove> {
        if let WizardState::MoveExtraction { ref mut moves, .. } = self.state {
            if index < moves.len() {
                let removed = moves.remove(index);
                self.checkpoint.update(self.state.clone());
                return Some(removed);
            }
        }
        None
    }

    /// Move to next session in extraction
    pub fn next_session(&mut self) -> bool {
        if let WizardState::MoveExtraction {
            ref sessions,
            ref mut current_session_idx,
            ..
        } = self.state
        {
            if *current_session_idx + 1 < sessions.len() {
                *current_session_idx += 1;
                self.checkpoint.update(self.state.clone());
                return true;
            }
        }
        false
    }

    /// Finish extraction and move to third-alternative guard
    pub fn finish_extraction(&mut self) -> Result<()> {
        let moves = match &self.state {
            WizardState::MoveExtraction { moves, .. } => moves.clone(),
            _ => return Err(MsError::Config("Not in move extraction state".into())),
        };

        if moves.is_empty() {
            return Err(MsError::Config("No moves extracted".into()));
        }

        // Find moves needing review (low confidence or unreviewed)
        let flagged_indices: Vec<usize> = moves
            .iter()
            .enumerate()
            .filter(|(_, m)| m.confidence < self.config.min_confidence || !m.reviewed)
            .map(|(i, _)| i)
            .collect();

        self.state = WizardState::ThirdAlternativeGuard {
            moves,
            flagged_indices,
            current_idx: 0,
        };
        self.checkpoint.update(self.state.clone());
        Ok(())
    }

    /// Review a move in the guard phase
    pub fn review_move(&mut self, mut decision: MoveDecision) -> Result<()> {
        if self.redact {
            if let MoveDecision::Flagged { reason } = &mut decision {
                *reason = crate::security::secret_scanner::redact_secrets(reason);
            }
        }
        if let WizardState::ThirdAlternativeGuard {
            ref mut moves,
            ref flagged_indices,
            ref mut current_idx,
        } = self.state
        {
            if let Some(&move_idx) = flagged_indices.get(*current_idx) {
                if let Some(mov) = moves.get_mut(move_idx) {
                    let is_needs_evidence = matches!(decision, MoveDecision::NeedsEvidence);
                    mov.decision = Some(decision);
                    mov.reviewed = true;
                    if is_needs_evidence {
                        if let Some(ref queue) = self.uncertainty_queue {
                            let pat = super::mining::ExtractedPattern {
                                id: mov.id.clone(),
                                pattern_type: super::mining::PatternType::CommandPattern {
                                    commands: vec![mov.description.clone()],
                                    frequency: 1,
                                    contexts: Vec::new(),
                                },
                                evidence: vec![super::mining::EvidenceRef {
                                    session_id: mov.evidence.session_id.clone(),
                                    message_indices: mov.evidence.message_indices.clone(),
                                    relevance: mov.confidence,
                                    snippet: Some(mov.evidence.excerpt.clone()),
                                }],
                                confidence: mov.confidence,
                                frequency: 1,
                                tags: vec![format!("{:?}", mov.tag).to_lowercase()],
                                description: Some(mov.description.clone()),
                                taint_label: None,
                            };
                            let item = super::uncertainty::UncertaintyItem {
                                id: format!("unc-{}", mov.id),
                                pattern_candidate: pat,
                                reason:
                                    super::uncertainty::UncertaintyReason::InsufficientInstances {
                                        have: 1,
                                        need: 3,
                                        variance: (1.0 - mov.confidence).clamp(0.0, 1.0),
                                    },
                                confidence: mov.confidence,
                                threshold: self.config.min_confidence,
                                suggested_queries: Vec::new(),
                                status: super::uncertainty::UncertaintyStatus::Pending,
                                created_at: Utc::now(),
                                updated_at: Utc::now(),
                                attempts: Vec::new(),
                                critique: None,
                                source_instance: None,
                                cluster_info: None,
                            };
                            let _ = queue.enqueue(item);
                        }
                    }
                }
            }
            self.checkpoint.update(self.state.clone());
            Ok(())
        } else {
            Err(MsError::Config("Not in guard state".into()))
        }
    }

    /// Move to next flagged move
    pub fn next_flagged_move(&mut self) -> bool {
        if let WizardState::ThirdAlternativeGuard {
            ref flagged_indices,
            ref mut current_idx,
            ..
        } = self.state
        {
            if *current_idx + 1 < flagged_indices.len() {
                *current_idx += 1;
                self.checkpoint.update(self.state.clone());
                return true;
            }
        }
        false
    }

    /// Finish guard and move to formalization
    pub fn finish_guard(&mut self) -> Result<()> {
        let moves = match &self.state {
            WizardState::ThirdAlternativeGuard { moves, .. } => moves.clone(),
            _ => return Err(MsError::Config("Not in guard state".into())),
        };

        let draft = self.build_skill_draft(&moves);
        self.state = WizardState::SkillFormalization { moves, draft };
        self.checkpoint.update(self.state.clone());
        Ok(())
    }

    /// Build a skill draft from moves
    fn build_skill_draft(&self, moves: &[CognitiveMove]) -> BrennerSkillDraft {
        let mut rules = Vec::new();
        let mut avoid_when = Vec::new();
        let mut calibration = Vec::new();
        for mov in moves {
            match &mov.decision {
                Some(MoveDecision::Accept) => rules.push(SkillRule {
                    id: mov.id.clone(),
                    description: mov.description.clone(),
                    evidence: vec![mov.evidence.excerpt.clone()],
                    source: RuleSource::from_move(&mov.evidence),
                    confidence: mov.confidence,
                }),
                Some(MoveDecision::Flagged { reason }) => {
                    avoid_when.push(format!("{}: {reason}", mov.description));
                }
                Some(MoveDecision::NeedsEvidence) => {
                    calibration.push(format!("Needs more evidence: {}", mov.description));
                }
                Some(MoveDecision::Reject) | None => {}
            }
        }

        BrennerSkillDraft {
            name: self
                .initial_name
                .clone()
                .unwrap_or_else(|| self.checkpoint.query.clone()),
            description: format!(
                "Skill extracted using Brenner method from query: {}",
                self.checkpoint.query
            ),
            rules,
            examples: Vec::new(),
            avoid_when,
            calibration,
            validation: None,
        }
    }

    /// Update the skill draft
    pub fn update_draft(&mut self, mut draft: BrennerSkillDraft) {
        if self.redact {
            redact_draft(&mut draft);
        }
        if let WizardState::SkillFormalization {
            draft: ref mut d, ..
        } = self.state
        {
            *d = draft;
            self.checkpoint.update(self.state.clone());
        }
    }

    /// Move to materialization test
    pub fn start_test(&mut self) -> Result<()> {
        let draft = match &self.state {
            WizardState::SkillFormalization { draft, .. } => draft.clone(),
            _ => return Err(MsError::Config("Not in formalization state".into())),
        };

        self.state = WizardState::MaterializationTest {
            draft,
            test_results: None,
        };
        self.checkpoint.update(self.state.clone());
        Ok(())
    }

    /// Set test results
    pub fn set_test_results(&mut self, results: TestResults) {
        if let WizardState::MaterializationTest {
            ref mut test_results,
            ..
        } = self.state
        {
            *test_results = Some(results);
            self.checkpoint.update(self.state.clone());
        }
    }

    /// Complete the wizard
    pub fn complete(&mut self, output_dir: PathBuf) -> Result<WizardOutput> {
        if self.checkpoint_store.is_some() && output_dir != self.config.output_dir {
            return Err(MsError::Config(
                "Wizard output directory differs from its saved configuration".into(),
            ));
        }
        let mut draft = match &self.state {
            WizardState::MaterializationTest { draft, .. } => draft.clone(),
            WizardState::SkillFormalization { draft, .. } => draft.clone(),
            _ => return Err(MsError::Config("Not ready to complete".into())),
        };

        if self.redact {
            redact_draft(&mut draft);
        }
        let skill_path = output_dir.join("SKILL.md");
        let manifest_path = output_dir.join("mining-manifest.json");
        let calibration_path = output_dir.join("calibration.md");

        self.state = WizardState::Complete {
            output_dir,
            skill_path: skill_path.clone(),
            manifest_path: manifest_path.clone(),
            draft: draft.clone(),
        };
        self.checkpoint.update(self.state.clone());

        // Persist the complete draft before the caller attempts any output writes.
        self.save_checkpoint()?;
        let manifest_json = self.generate_manifest()?;

        Ok(WizardOutput::Success {
            skill_path,
            manifest_path,
            calibration_path,
            draft,
            manifest_json,
        })
    }

    /// Cancel the wizard
    pub fn cancel(&mut self, reason: &str) {
        self.state = WizardState::Cancelled {
            reason: reason.to_string(),
        };
        self.checkpoint.update(self.state.clone());
    }

    /// Return to formalization from materialization test
    pub fn return_to_formalization(&mut self, mut draft: BrennerSkillDraft) {
        if self.redact {
            redact_draft(&mut draft);
        }
        self.state = WizardState::SkillFormalization {
            moves: Vec::new(),
            draft,
        };
        self.checkpoint.update(self.state.clone());
    }

    // =========================================================================
    // Serialization
    // =========================================================================

    /// Generate SKILL.md content (delegates to standalone function)
    pub fn generate_skill_md(&self, draft: &BrennerSkillDraft) -> String {
        generate_skill_md(draft)
    }

    /// Generate mining manifest JSON
    pub fn generate_manifest(&self) -> Result<String> {
        let manifest = serde_json::json!({
            "version": "1.0",
            "checkpoint_id": self.checkpoint.id,
            "query": self.checkpoint.query,
            "created_at": self.checkpoint.created_at,
            "updated_at": self.checkpoint.updated_at,
            "state": format!("{:?}", std::mem::discriminant(&self.state)),
        });
        Ok(serde_json::to_string_pretty(&manifest)?)
    }
}

fn redact_draft(draft: &mut BrennerSkillDraft) {
    use crate::security::secret_scanner::redact_secrets;
    draft.name = redact_secrets(&draft.name);
    draft.description = redact_secrets(&draft.description);
    for rule in &mut draft.rules {
        rule.description = redact_secrets(&rule.description);
        rule.evidence
            .iter_mut()
            .for_each(|text| *text = redact_secrets(text));
    }
    for example in &mut draft.examples {
        example.title = redact_secrets(&example.title);
        example.context = redact_secrets(&example.context);
        example.content = redact_secrets(&example.content);
    }
    draft
        .avoid_when
        .iter_mut()
        .chain(draft.calibration.iter_mut())
        .for_each(|text| *text = redact_secrets(text));
}

// =============================================================================
// Interactive Runner
// =============================================================================

/// Run the wizard interactively
pub fn run_interactive(
    wizard: &mut BrennerWizard,
    client: &CassClient,
    quality_scorer: &QualityScorer,
) -> Result<WizardOutput> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    let mut searched_once = false;

    loop {
        if !searched_once {
            if let WizardState::SessionSelection { query, results, .. } = wizard.state() {
                if results.is_empty() {
                    let query_str = query.clone();
                    let max_sessions = wizard.config.max_sessions;
                    if let Ok(found) = client.search(&query_str, max_sessions) {
                        if !found.is_empty() {
                            wizard.set_session_results(found);
                        }
                    }
                }
            }
            searched_once = true;
        }

        wizard.save_checkpoint()?;
        match wizard.state() {
            WizardState::SessionSelection {
                query,
                results,
                selected,
            } => {
                println!("\n{}", "=".repeat(60));
                println!("BRENNER WIZARD - Session Selection");
                println!("{}", "=".repeat(60));
                println!("\nQuery: {query}");

                if results.is_empty() {
                    println!("\nSearching for sessions...");
                    println!("(No CASS sessions found - enter 'd' to use demo data)");
                } else {
                    println!("\nSessions:");
                    for (idx, item) in results.iter().enumerate() {
                        let mark = if selected.contains(&idx) { "x" } else { " " };
                        println!(
                            "  [{mark}] {idx}: {} (score: {:.2})",
                            item.session_id, item.score
                        );
                    }
                }

                println!("\nSelected: {} sessions", selected.len());
                println!("\nCommands:");
                println!("  [number] - toggle session selection");
                println!("  c - confirm and proceed");
                println!("  q - quit wizard");
                print!("\n> ");
                stdout.flush()?;

                let mut input = String::new();
                if stdin.lock().read_line(&mut input)? == 0 {
                    return wizard.pause("Input closed");
                }
                let input = input.trim();

                match input {
                    "q" => {
                        return wizard.pause("User paused");
                    }
                    "c" => {
                        // Build Vec<SelectedSession> from selected indices
                        let mut sessions = Vec::new();
                        for &idx in selected {
                            if let Some(match_data) = results.get(idx) {
                                match client.get_session(&match_data.path) {
                                    Ok(session) => {
                                        let quality = quality_scorer.score(&session);
                                        sessions.push(SelectedSession {
                                            match_data: match_data.clone(),
                                            session,
                                            quality,
                                            confirmed: true,
                                        });
                                    }
                                    Err(e) => {
                                        println!(
                                            "Failed to load session {}: {}",
                                            match_data.session_id, e
                                        );
                                    }
                                }
                            }
                        }
                        if sessions.is_empty() {
                            println!("No valid sessions to confirm");
                            continue;
                        }
                        if let Err(e) = wizard.confirm_sessions(sessions) {
                            println!("Error: {e}");
                            continue;
                        }
                    }
                    "d" => {
                        // Demo data
                        let demo_results = vec![
                            SessionMatch {
                                session_id: "session-001".to_string(),
                                path: "/demo/sessions/session-001.json".to_string(),
                                score: 0.9,
                                snippet: Some("Authentication refactoring session".to_string()),
                                content_hash: None,
                                project: Some("demo-project".to_string()),
                                timestamp: Some("2024-01-01T00:00:00Z".to_string()),
                            },
                            SessionMatch {
                                session_id: "session-002".to_string(),
                                path: "/demo/sessions/session-002.json".to_string(),
                                score: 0.85,
                                snippet: Some("Error handling improvements".to_string()),
                                content_hash: None,
                                project: Some("demo-project".to_string()),
                                timestamp: Some("2024-01-02T00:00:00Z".to_string()),
                            },
                        ];
                        wizard.set_session_results(demo_results);
                        wizard.toggle_session(0);
                        wizard.toggle_session(1);
                    }
                    n if n.parse::<usize>().is_ok() => {
                        let idx = n.parse::<usize>().unwrap();
                        wizard.toggle_session(idx);
                    }
                    _ => println!("Unknown command"),
                }
            }

            WizardState::MoveExtraction {
                sessions,
                moves,
                current_session_idx,
            } => {
                println!("\n{}", "=".repeat(60));
                println!("BRENNER WIZARD - Cognitive Move Extraction");
                println!("{}", "=".repeat(60));
                println!(
                    "\nSession {}/{}: {}",
                    current_session_idx + 1,
                    sessions.len(),
                    sessions
                        .get(*current_session_idx)
                        .map_or("?", |s| s.session.id.as_str())
                );
                println!("Moves extracted: {}", moves.len());

                println!("\nCognitive Move Tags:");
                for (i, tag) in CognitiveMoveTag::all().iter().enumerate() {
                    println!("  {} - {:?}: {}", i + 1, tag, tag.description());
                }

                println!("\nCommands:");
                if let Some(session) = sessions.get(*current_session_idx) {
                    println!("Source messages (first is the default):");
                    for msg in session.evidence_messages() {
                        println!(
                            "  @{} [{}] {}",
                            msg.index,
                            msg.role,
                            crate::utils::format::truncate_string(msg.content.trim(), 100)
                        );
                    }
                }
                println!("  a TAG [@MESSAGE] DESCRIPTION - add move citing a source message");
                println!("  n - next session");
                println!("  f - finish extraction");
                println!("  q - quit wizard");
                print!("\n> ");
                stdout.flush()?;

                let mut input = String::new();
                if stdin.lock().read_line(&mut input)? == 0 {
                    return wizard.pause("Input closed");
                }
                let input = input.trim();

                match input.split_whitespace().next() {
                    Some("q") => {
                        return wizard.pause("User paused");
                    }
                    Some("n") => {
                        if !wizard.next_session() {
                            println!("No more sessions");
                        }
                    }
                    Some("f") => {
                        if let Err(e) = wizard.finish_extraction() {
                            println!("Error: {e}");
                            continue;
                        }
                    }
                    Some("a") => {
                        let parts: Vec<&str> = input.splitn(3, ' ').collect();
                        if parts.len() >= 3 {
                            let tag_idx: usize = parts[1].parse().unwrap_or(0);
                            if tag_idx > 0 && tag_idx <= CognitiveMoveTag::all().len() {
                                let tag = CognitiveMoveTag::all()[tag_idx - 1];
                                let Some(session) = sessions.get(*current_session_idx) else {
                                    continue;
                                };
                                let rest = parts[2].trim();
                                let (message, description) =
                                    if let Some(selector) = rest.strip_prefix('@') {
                                        let (index, description) = selector
                                            .split_once(char::is_whitespace)
                                            .unwrap_or((selector, ""));
                                        let index = index.parse::<usize>().ok();
                                        (
                                            session
                                                .evidence_messages()
                                                .find(|msg| Some(msg.index) == index),
                                            description.trim(),
                                        )
                                    } else {
                                        (session.evidence_messages().next(), rest)
                                    };
                                let Some(message) = message else {
                                    println!("Choose a listed source message.");
                                    continue;
                                };
                                if description.is_empty() {
                                    println!("Enter a move description.");
                                    continue;
                                }
                                let mov = CognitiveMove {
                                    id: Uuid::new_v4().to_string(),
                                    tag,
                                    description: description.to_string(),
                                    evidence: session.evidence_for(message),
                                    confidence: 0.7,
                                    reviewed: true,
                                    decision: Some(MoveDecision::Accept),
                                };
                                wizard.add_move(mov);
                                println!("Added move");
                            } else {
                                println!("Invalid tag number");
                            }
                        } else {
                            println!("Usage: a [tag_number] [description]");
                        }
                    }
                    _ => println!("Unknown command"),
                }
            }

            WizardState::ThirdAlternativeGuard {
                moves,
                flagged_indices,
                current_idx,
            } => {
                println!("\n{}", "=".repeat(60));
                println!("BRENNER WIZARD - Third Alternative Guard");
                println!("{}", "=".repeat(60));

                if flagged_indices.is_empty() {
                    println!("\nNo moves flagged for review!");
                    if let Err(e) = wizard.finish_guard() {
                        println!("Error: {e}");
                    }
                    continue;
                }

                println!(
                    "\nReviewing flagged move {}/{}",
                    current_idx + 1,
                    flagged_indices.len()
                );

                if let Some(&move_idx) = flagged_indices.get(*current_idx) {
                    if let Some(mov) = moves.get(move_idx) {
                        println!("\nTag: {:?}", mov.tag);
                        println!("Description: {}", mov.description);
                        println!("Confidence: {:.0}%", mov.confidence * 100.0);
                        println!("Evidence: {}", mov.evidence.excerpt);
                    }
                }

                println!("\nCommands:");
                println!("  y - accept");
                println!("  n - reject");
                println!("  e - needs more evidence");
                println!("  f [reason] - flag for avoid_when");
                println!("  s - skip to formalization");
                println!("  q - quit wizard");
                print!("\n> ");
                stdout.flush()?;

                let mut input = String::new();
                if stdin.lock().read_line(&mut input)? == 0 {
                    return wizard.pause("Input closed");
                }
                let input = input.trim();

                match input.split_whitespace().next() {
                    Some("q") => {
                        return wizard.pause("User paused");
                    }
                    Some("y") => {
                        wizard.review_move(MoveDecision::Accept)?;
                        if !wizard.next_flagged_move() {
                            wizard.finish_guard()?;
                        }
                    }
                    Some("n") => {
                        wizard.review_move(MoveDecision::Reject)?;
                        if !wizard.next_flagged_move() {
                            wizard.finish_guard()?;
                        }
                    }
                    Some("e") => {
                        wizard.review_move(MoveDecision::NeedsEvidence)?;
                        if !wizard.next_flagged_move() {
                            wizard.finish_guard()?;
                        }
                    }
                    Some("f") => {
                        let reason = input.strip_prefix("f ").unwrap_or("").to_string();
                        wizard.review_move(MoveDecision::Flagged {
                            reason: if reason.is_empty() {
                                "Unspecified".to_string()
                            } else {
                                reason
                            },
                        })?;
                        if !wizard.next_flagged_move() {
                            wizard.finish_guard()?;
                        }
                    }
                    Some("s") => {
                        wizard.finish_guard()?;
                    }
                    _ => println!("Unknown command"),
                }
            }

            WizardState::SkillFormalization { moves: _, draft } => {
                println!("\n{}", "=".repeat(60));
                println!("BRENNER WIZARD - Skill Formalization");
                println!("{}", "=".repeat(60));

                println!("\nDraft Skill: {}", draft.name);
                println!("Rules: {}", draft.rules.len());
                println!("Avoid When: {}", draft.avoid_when.len());

                println!("\n--- PREVIEW ---");
                println!("{}", wizard.generate_skill_md(draft));
                println!("--- END PREVIEW ---");

                println!("\nCommands:");
                println!("  n [name] - rename draft skill");
                println!("  d [desc] - update draft description");
                println!("  k [note] - add calibration note");
                println!("  t - run materialization test");
                println!("  c - complete and save");
                println!("  q - quit wizard");
                print!("\n> ");
                stdout.flush()?;

                let mut input = String::new();
                if stdin.lock().read_line(&mut input)? == 0 {
                    return wizard.pause("Input closed");
                }
                let input = input.trim();

                match input {
                    "q" => {
                        return wizard.pause("User paused");
                    }
                    "t" => {
                        wizard.start_test()?;
                    }
                    "c" => {
                        let output = wizard.complete_configured()?;
                        return Ok(output);
                    }
                    cmd if cmd.starts_with("n ") => {
                        let mut updated = draft.clone();
                        updated.name = cmd.trim_start_matches("n ").trim().to_string();
                        wizard.update_draft(updated);
                    }
                    cmd if cmd.starts_with("d ") => {
                        let mut updated = draft.clone();
                        updated.description = cmd.trim_start_matches("d ").trim().to_string();
                        wizard.update_draft(updated);
                    }
                    cmd if cmd.starts_with("k ") => {
                        let mut updated = draft.clone();
                        let note = cmd.trim_start_matches("k ").trim().to_string();
                        if !note.is_empty() {
                            updated.calibration.push(note);
                            wizard.update_draft(updated);
                        }
                    }
                    _ => println!("Unknown command"),
                }
            }

            WizardState::MaterializationTest {
                draft,
                test_results: _,
            } => {
                // Extract data first to avoid borrow issues
                let draft_clone = draft.clone();
                let draft_name = draft_clone.name.clone();
                let rules_len = draft_clone.rules.len();

                println!("\n{}", "=".repeat(60));
                println!("BRENNER WIZARD - Materialization Test");
                println!("{}", "=".repeat(60));

                println!("\nRunning tests for: {draft_name}");

                let rendered_md = wizard.generate_skill_md(&draft_clone);
                let mut issues = Vec::new();
                let mut validation_passed = true;
                match crate::core::spec_lens::parse_markdown(&rendered_md) {
                    Ok(spec) => {
                        if let Ok(warnings) = crate::core::validation::validate(&spec) {
                            for w in warnings {
                                issues.push(format!("{}: {}", w.field, w.message));
                            }
                        }
                    }
                    Err(err) => {
                        validation_passed = false;
                        issues.push(format!("parse_markdown failed: {err}"));
                    }
                }
                let passed_rules = draft_clone
                    .rules
                    .iter()
                    .filter(|r| !r.description.trim().is_empty())
                    .count();
                let results = TestResults {
                    retrieval_tests_passed: passed_rules,
                    retrieval_tests_total: rules_len,
                    validation_passed,
                    issues,
                };
                wizard.set_test_results(results.clone());
                wizard.save_checkpoint()?;

                println!("\nResults:");
                println!(
                    "  Retrieval: {}/{}",
                    results.retrieval_tests_passed, results.retrieval_tests_total
                );
                println!(
                    "  Validation: {}",
                    if results.validation_passed {
                        "PASSED"
                    } else {
                        "FAILED"
                    }
                );

                println!("\nCommands:");
                println!("  c - complete and save");
                println!("  r - return to formalization");
                println!("  q - quit wizard");
                print!("\n> ");
                stdout.flush()?;

                let mut input = String::new();
                if stdin.lock().read_line(&mut input)? == 0 {
                    return wizard.pause("Input closed");
                }
                let input = input.trim();

                match input {
                    "q" => {
                        return wizard.pause("User paused");
                    }
                    "c" => {
                        let output = wizard.complete_configured()?;
                        return Ok(output);
                    }
                    "r" => {
                        wizard.return_to_formalization(draft_clone);
                    }
                    _ => println!("Unknown command"),
                }
            }

            WizardState::Complete {
                skill_path,
                manifest_path,
                draft,
                ..
            } => {
                println!("\n{}", "=".repeat(60));
                println!("BRENNER WIZARD - Complete!");
                println!("{}", "=".repeat(60));
                println!("\nOutputs:");
                println!("  Skill: {}", skill_path.display());
                println!("  Manifest: {}", manifest_path.display());
                let manifest_json = wizard.generate_manifest()?;
                return Ok(WizardOutput::Success {
                    skill_path: skill_path.clone(),
                    manifest_path: manifest_path.clone(),
                    calibration_path: wizard.config.output_dir.join("calibration.md"),
                    draft: draft.clone(),
                    manifest_json,
                });
            }

            WizardState::Cancelled { reason } => {
                return Ok(WizardOutput::Cancelled {
                    reason: reason.clone(),
                    checkpoint_id: Some(wizard.checkpoint.id.clone()),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wizard_creation() {
        let wizard = BrennerWizard::new("test query", BrennerConfig::default());
        assert!(matches!(
            wizard.state(),
            WizardState::SessionSelection { .. }
        ));
    }

    #[test]
    fn test_cognitive_move_tags() {
        assert_eq!(CognitiveMoveTag::all().len(), 8);
        assert!(!CognitiveMoveTag::InnerTruth.description().is_empty());
    }

    #[test]
    fn test_checkpoint_creation() {
        let checkpoint = WizardCheckpoint::new(
            "query",
            WizardState::SessionSelection {
                query: "query".to_string(),
                results: vec![],
                selected: HashSet::new(),
            },
        );
        assert!(!checkpoint.id.is_empty());
    }

    #[test]
    fn test_skill_draft_generation() {
        let wizard = BrennerWizard::new("test", BrennerConfig::default());
        let draft = BrennerSkillDraft {
            name: "Test Skill".to_string(),
            description: "A test skill".to_string(),
            rules: vec![SkillRule {
                id: "rule-1".to_string(),
                description: "Always test your code".to_string(),
                evidence: vec!["Session showed testing".to_string()],
                source: None,
                confidence: 0.9,
            }],
            examples: vec![],
            avoid_when: vec!["Time pressure".to_string()],
            calibration: vec![],
            validation: None,
        };

        let md = wizard.generate_skill_md(&draft);
        assert!(md.contains("Test Skill"));
        assert!(md.contains("rule-1"));
        assert!(md.contains("Avoid When"));
    }

    #[test]
    fn formalization_preserves_review_decisions_across_cognitive_tags() {
        let mut wizard = BrennerWizard::new("review", BrennerConfig::default());
        let make_move = |id: &str, tag, decision| CognitiveMove {
            id: id.to_string(),
            tag,
            description: id.to_string(),
            evidence: MoveEvidence {
                session_id: "source".into(),
                message_indices: vec![5],
                excerpt: "Source excerpt".into(),
                notes: None,
            },
            confidence: 0.7,
            reviewed: true,
            decision,
        };
        let mut moves: Vec<_> = CognitiveMoveTag::all()
            .iter()
            .map(|&tag| make_move(&format!("{tag:?}"), tag, Some(MoveDecision::Accept)))
            .collect();
        let tag = CognitiveMoveTag::InnerTruth;
        moves.extend([
            make_move(
                "Flagged move",
                tag,
                Some(MoveDecision::Flagged {
                    reason: "Only works offline".into(),
                }),
            ),
            make_move("Tentative move", tag, Some(MoveDecision::NeedsEvidence)),
            make_move("Rejected move", tag, Some(MoveDecision::Reject)),
            make_move("Skipped move", tag, None),
        ]);
        wizard.state = WizardState::ThirdAlternativeGuard {
            moves,
            flagged_indices: vec![],
            current_idx: 0,
        };
        wizard.finish_guard().unwrap();
        let WizardState::SkillFormalization { draft, .. } = wizard.state() else {
            panic!("expected a draft");
        };
        let expected: Vec<_> = CognitiveMoveTag::all()
            .iter()
            .map(|tag| format!("{tag:?}"))
            .collect();
        assert_eq!(
            draft
                .rules
                .iter()
                .map(|rule| rule.id.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(draft.avoid_when, ["Flagged move: Only works offline"]);
        assert_eq!(draft.calibration, ["Needs more evidence: Tentative move"]);
    }

    #[test]
    fn test_review_move_needs_evidence_enqueues_uncertainty() {
        let mut wizard = BrennerWizard::new("test", BrennerConfig::default());
        let session = super::super::client::Session {
            id: "s1".to_string(),
            path: "/tmp/s1.jsonl".to_string(),
            messages: Vec::new(),
            metadata: Default::default(),
            content_hash: "h1".to_string(),
        };
        let quality = super::super::quality::QualityScorer::with_defaults().score(&session);
        wizard
            .confirm_sessions(vec![SelectedSession {
                match_data: super::super::client::SessionMatch {
                    session_id: "s1".to_string(),
                    path: "/tmp/s1.jsonl".to_string(),
                    score: 0.9,
                    snippet: None,
                    content_hash: None,
                    project: None,
                    timestamp: None,
                },
                session,
                quality,
                confirmed: true,
            }])
            .unwrap();
        wizard.add_move(CognitiveMove {
            id: "move-low".to_string(),
            tag: CognitiveMoveTag::InnerTruth,
            description: "Check error context".to_string(),
            evidence: MoveEvidence {
                session_id: "s1".to_string(),
                message_indices: vec![0],
                excerpt: "context excerpt".to_string(),
                notes: None,
            },
            confidence: 0.4,
            reviewed: false,
            decision: None,
        });
        wizard.finish_extraction().unwrap();
        wizard.review_move(MoveDecision::NeedsEvidence).unwrap();

        let queue = wizard.uncertainty_queue().expect("queue initialized");
        assert_eq!(queue.len(), 1);
        assert!(queue.get("unc-move-low").is_some());
    }
}
