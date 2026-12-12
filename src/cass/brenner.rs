//! Brenner Method / Guided Mining Wizard
//!
//! Implements the Brenner Method for extracting high-quality skills from CASS sessions.
//! The method enforces structured reasoning: identify invariants, variables, and
//! generative grammar rather than summarizing transcripts.
//!
//! The two axioms:
//! 1. Effective coding has a generative grammar - cognitive moves can be identified
//! 2. Understanding = ability to reproduce - a skill is valid only if executable

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{MsError, Result};

use super::client::{CassClient, Session, SessionMatch, SessionMessage};
use super::model_refinement::{CandidateReview, ModelRefiner, RefinementCritique, ReviewExample};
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
    /// Captured at selection time, while the filtered source is still available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<String>,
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
    /// Present when the wizard view differs from the default verification
    /// policy. A missing entry means the canonical filter excluded this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_hashes: Option<BTreeMap<usize, String>>,
}

// =============================================================================
// Skill Draft
// =============================================================================

/// Only values that have passed session filtering and redaction can be cited.
/// A tool label or inline description alone is not evidence of an invocation.
fn guided_source_fields(message: &SessionMessage) -> impl Iterator<Item = (&'static str, &str)> {
    let commands = message
        .tool_calls
        .iter()
        .filter_map(|call| call.shell_command().map(|command| ("Command: ", command)));
    let results = message.tool_results.iter().map(|result| {
        let label = if result.is_error {
            "Tool error: "
        } else {
            "Tool result: "
        };
        (label, result.content.as_str())
    });
    std::iter::once(("", message.content.as_str()))
        .chain(commands)
        .chain(results)
        .filter_map(|(label, text)| {
            let text = text.trim();
            (!text.is_empty()).then_some((label, text))
        })
}

fn guided_message_excerpt(message: &SessionMessage) -> String {
    // Join fields without copying full command output before applying the cap.
    guided_source_fields(message)
        .flat_map(|(label, text)| {
            std::iter::once('\n')
                .chain(label.chars())
                .chain(text.chars())
        })
        .skip(1)
        .take(512)
        .collect()
}

impl SelectedSession {
    /// Source positions survive safety filtering, which empties excluded messages.
    pub(crate) fn evidence_messages(&self) -> impl Iterator<Item = &SessionMessage> {
        self.session
            .messages
            .iter()
            .filter(|msg| guided_source_fields(msg).next().is_some())
    }

    pub(crate) fn evidence_for(&self, msg: &SessionMessage) -> MoveEvidence {
        MoveEvidence {
            source_hash: match &self.evidence_hashes {
                Some(hashes) => hashes.get(&msg.index).cloned(),
                None => super::provenance::message_hash(std::slice::from_ref(msg)),
            },
            session_id: self.session.id.clone(),
            message_indices: vec![msg.index],
            excerpt: guided_message_excerpt(msg),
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

impl BrennerSkillDraft {
    /// Canonical source for preview, materialization checks, and publication.
    /// Reviewed rule IDs are retained so evidence remains attached to its rule.
    #[must_use]
    pub fn to_spec(&self) -> crate::core::SkillSpec {
        use crate::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

        let id = self
            .name
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                    character.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        let mut spec = SkillSpec::new(if id.is_empty() { "guided-skill" } else { &id }, &self.name);
        spec.metadata.version = "0.1.0".into();
        spec.metadata.description = self.description.clone();
        spec.metadata.tags = vec!["brenner-mined".into()];
        let mut rules = SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: Vec::new(),
        };
        for rule in &self.rules {
            let mut content = format!(
                "{}\n\nConfidence: {:.0}%",
                rule.description,
                rule.confidence * 100.0
            );
            if !rule.evidence.is_empty() {
                content.push_str("\n\nEvidence:\n");
                for excerpt in &rule.evidence {
                    content.push_str(&format!("- {excerpt}\n"));
                }
            }
            rules.blocks.push(SkillBlock {
                id: rule.id.clone(),
                block_type: BlockType::Rule,
                content,
            });
        }
        if !rules.blocks.is_empty() {
            spec.sections.push(rules);
        }
        if !self.examples.is_empty() {
            spec.sections.push(SkillSection {
                id: "examples".into(),
                title: "Examples".into(),
                blocks: self
                    .examples
                    .iter()
                    .enumerate()
                    .map(|(index, example)| SkillBlock {
                        id: format!("guided-example-{index}"),
                        block_type: BlockType::Code,
                        content: format!(
                            "{}\n\nContext: {}\n\n{}",
                            example.title, example.context, example.content
                        ),
                    })
                    .collect(),
            });
        }
        for (id, title, items, block_type) in [
            ("avoid", "Avoid When", &self.avoid_when, BlockType::Pitfall),
            (
                "calibration",
                "Calibration",
                &self.calibration,
                BlockType::Text,
            ),
        ] {
            if !items.is_empty() {
                spec.sections.push(SkillSection {
                    id: id.into(),
                    title: title.into(),
                    blocks: items
                        .iter()
                        .enumerate()
                        .map(|(index, text)| SkillBlock {
                            id: format!("guided-{id}-{index}"),
                            block_type: block_type.clone(),
                            content: text.clone(),
                        })
                        .collect(),
                });
            }
        }
        spec
    }
}

/// CASS location supporting a reviewed excerpt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<String>,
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
            source_hash: evidence.source_hash.clone(),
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

/// Model advice about one exact proposed rule and its supplied evidence.
/// This is review metadata, never an additional observation from a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuidedRuleReview {
    pub input_sha256: String,
    pub critique: RefinementCritique,
    pub source_instances: usize,
    pub reviewed_at: DateTime<Utc>,
}

trait GuidedRuleReviewer: Send + Sync {
    fn review_rule(&self, candidate: &CandidateReview) -> Result<RefinementCritique>;
}

impl GuidedRuleReviewer for ModelRefiner {
    fn review_rule(&self, candidate: &CandidateReview) -> Result<RefinementCritique> {
        self.review(candidate)
            .map_err(super::transformation::model_refinement_error)
    }
}

fn guided_source_excerpt(rule: &SkillRule) -> Option<(&RuleSource, &str)> {
    let source = rule.source.as_ref().filter(|source| {
        !source.session_id.trim().is_empty() && source.message_range.0 <= source.message_range.1
    })?;
    let excerpt = rule.evidence.first()?.trim();
    (!excerpt.is_empty()).then_some((source, excerpt))
}

fn guided_review_input(
    rule: &SkillRule,
    draft: &BrennerSkillDraft,
) -> Result<(CandidateReview, String)> {
    let examples = guided_source_excerpt(rule)
        .map(|(_, excerpt)| ReviewExample {
            content: excerpt.to_string(),
            file_type: None,
            is_counter_example: false,
        })
        .into_iter()
        .collect::<Vec<_>>();
    let candidate = CandidateReview {
        description: rule.description.clone(),
        invariants: Vec::new(),
        context_conditions: draft
            .avoid_when
            .iter()
            .map(|condition| format!("Avoid when: {condition}"))
            .collect(),
        total_instances: examples.len(),
        examples,
        // A guided decision has no measured clustering coherence. An authored
        // example without a captured CASS location is not a source instance.
        coherence: None,
    };
    let snapshot = serde_json::to_vec(&("brenner-model-review-v1", rule, &candidate))?;
    Ok((candidate, hex::encode(Sha256::digest(snapshot))))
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

impl TestResults {
    /// A common, scope-limited report for both interactive frontends.
    #[must_use]
    pub fn report(&self) -> String {
        let retrieval = if self.retrieval_tests_total == 0 {
            "not run".to_string()
        } else {
            format!(
                "{}/{} passed",
                self.retrieval_tests_passed, self.retrieval_tests_total
            )
        };
        let mut report = format!(
            "Canonical skill validation: {}\nIsolated BM25 retrieval: {retrieval}\n\
             These checks do not execute the skill or measure ranking against your catalog.",
            if self.validation_passed {
                "PASSED"
            } else {
                "FAILED"
            }
        );
        for issue in &self.issues {
            report.push_str(&format!("\n- {issue}"));
        }
        report
    }
}

/// Exercise the same canonical package the build command publishes, without
/// changing the user's catalog or executing any instructions from the draft.
fn materialization_test(draft: &BrennerSkillDraft, topic: &str) -> TestResults {
    let mut results = TestResults {
        retrieval_tests_passed: 0,
        retrieval_tests_total: 0,
        validation_passed: true,
        issues: Vec::new(),
    };
    let spec = draft.to_spec();
    let markdown = crate::core::spec_lens::compile_markdown(&spec);

    if draft.name.trim().is_empty() || draft.rules.is_empty() {
        results.validation_passed = false;
        results
            .issues
            .push("The draft needs a name and at least one accepted rule.".into());
    }
    for rule in &draft.rules {
        if rule.id.trim().is_empty() || rule.description.trim().is_empty() {
            results.validation_passed = false;
            results
                .issues
                .push(format!("Rule '{}' needs an ID and a description.", rule.id));
        }
        if !rule.confidence.is_finite() || !(0.0..=1.0).contains(&rule.confidence) {
            results.validation_passed = false;
            results
                .issues
                .push(format!("Rule '{}' has invalid confidence.", rule.id));
        }
    }
    match crate::core::validation::validate(&spec) {
        Ok(warnings) => results.issues.extend(
            warnings
                .into_iter()
                .map(|warning| format!("{}: {}", warning.field, warning.message)),
        ),
        Err(error) => {
            results.validation_passed = false;
            results.issues.push(format!("Canonical spec: {error}"));
        }
    }
    match crate::core::spec_lens::parse_markdown(&markdown)
        .and_then(|parsed| crate::core::validation::validate(&parsed))
    {
        Ok(_) => {}
        Err(error) => {
            results.validation_passed = false;
            results.issues.push(format!("Compiled markdown: {error}"));
        }
    }

    let mut lint = crate::lint::ValidationEngine::with_defaults();
    for rule in crate::lint::all_rules() {
        lint.register(rule);
    }
    let diagnostics = lint.validate(&spec);
    results.validation_passed &= diagnostics.passed;
    results
        .issues
        .extend(diagnostics.diagnostics.iter().map(ToString::to_string));

    if !results.validation_passed {
        results
            .issues
            .push("Retrieval was skipped because validation failed.".into());
        return results;
    }

    if let Err(error) = materialization_retrieval(&spec, &markdown, draft, topic, &mut results) {
        results.validation_passed = false;
        results
            .issues
            .push(format!("Search indexing failed: {error}"));
    }
    results
}

fn materialization_retrieval(
    spec: &crate::core::SkillSpec,
    markdown: &str,
    draft: &BrennerSkillDraft,
    topic: &str,
    results: &mut TestResults,
) -> Result<()> {
    let mut queries = Vec::new();
    for text in std::iter::once(topic).chain(
        draft
            .examples
            .iter()
            .map(|example| example.context.as_str()),
    ) {
        // Quote natural-language terms so punctuation and words such as AND
        // cannot accidentally turn a topic into query syntax.
        let query = text
            .split(|character: char| !character.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .take(32)
            .map(|word| format!("\"{word}\""))
            .collect::<Vec<_>>()
            .join(" ");
        if !query.is_empty() && !queries.contains(&query) {
            queries.push(query);
        }
        if queries.len() == 8 {
            break;
        }
    }
    if queries.is_empty() {
        results
            .issues
            .push("No searchable topic or example context was available for retrieval.".into());
        return Ok(());
    }

    let record = crate::storage::sqlite::SkillRecord {
        id: spec.metadata.id.clone(),
        name: spec.metadata.name.clone(),
        description: spec.metadata.description.clone(),
        version: Some(spec.metadata.version.clone()),
        author: spec.metadata.author.clone(),
        source_path: String::new(),
        source_layer: "project".into(),
        git_remote: None,
        git_commit: None,
        content_hash: String::new(),
        body: markdown.to_string(),
        metadata_json: serde_json::to_string(&spec.metadata)?,
        assets_json: "{}".into(),
        token_count: i64::try_from(markdown.len() / 4).unwrap_or(i64::MAX),
        quality_score: 0.0,
        indexed_at: String::new(),
        modified_at: String::new(),
        is_deprecated: false,
        deprecation_reason: None,
    };
    let index = crate::search::Bm25Index::open_in_memory()?;
    index.index_skill(&record)?;
    index.commit()?;
    for query in queries {
        results.retrieval_tests_total += 1;
        match index.search(&query, 1) {
            Ok(matches) if matches.iter().any(|hit| hit.skill_id == spec.metadata.id) => {
                results.retrieval_tests_passed += 1;
            }
            Ok(_) => results
                .issues
                .push(format!("Retrieval did not find the draft for {query}.")),
            Err(error) => results
                .issues
                .push(format!("Retrieval failed for {query}: {error}")),
        }
    }
    Ok(())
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
    crate::core::spec_lens::compile_markdown(&draft.to_spec())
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
    model_refiner: Option<Box<dyn GuidedRuleReviewer>>,
    model_reviews: BTreeMap<String, GuidedRuleReview>,
    checkpoint_store: Option<checkpoint_store::CheckpointStore>,
    redact: bool,
    filter_injections: bool,
    initial_name: Option<String>,
    initial_moves: Vec<CognitiveMove>,
    initial_pitfalls: Vec<String>,
    source_marks: GuidedSourceMarks,
    /// Empty results are complete for this attempt, but may be retried on resume.
    session_search_complete: bool,
}

/// Freeze the source identities relevant to guided extraction; mark notes can
/// contain private text and are not needed to make selection decisions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct GuidedSourceMarks {
    pub exemplary: BTreeSet<String>,
    pub excluded: BTreeSet<String>,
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
            model_refiner: None,
            model_reviews: BTreeMap::new(),
            checkpoint_store: None,
            redact: true,
            filter_injections: true,
            initial_name: None,
            initial_moves: Vec::new(),
            initial_pitfalls: Vec::new(),
            source_marks: GuidedSourceMarks::default(),
            session_search_complete: false,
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
            model_refiner: None,
            model_reviews: BTreeMap::new(),
            checkpoint_store: None,
            redact: true,
            filter_injections: true,
            initial_name: None,
            initial_moves: Vec::new(),
            initial_pitfalls: Vec::new(),
            source_marks: GuidedSourceMarks::default(),
            session_search_complete: false,
        }
    }

    /// Restore both the working state and the options that governed it.
    pub fn resume_saved(saved: PersistedWizard, ms_root: PathBuf) -> Result<Self> {
        saved.validate()?;
        let mut wizard = Self::resume(saved.checkpoint, saved.config);
        wizard.redact = saved.redact;
        wizard.filter_injections = saved.filter_injections;
        wizard.initial_name = saved.initial_name;
        wizard.model_reviews = saved.model_reviews;
        wizard.source_marks = saved.source_marks.unwrap_or_default();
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

    /// Supply sanitized external candidates before session selection. The caller
    /// persists these inputs in its application context and restores them on resume;
    /// once extraction starts, move decisions are part of the wizard checkpoint.
    pub(crate) fn with_external_seeds(
        mut self,
        moves: Vec<CognitiveMove>,
        pitfalls: Vec<String>,
    ) -> Self {
        self.initial_moves = moves;
        self.initial_pitfalls = pitfalls;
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
            model_reviews: self.model_reviews.clone(),
            source_marks: Some(self.source_marks.clone()),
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
    pub fn search_limit(&self) -> usize {
        self.config
            .max_sessions
            .saturating_add(self.source_marks.excluded.len())
    }

    /// Discover one complete selection before changing its saved state. Primary
    /// and supplemental queries share the frozen source policy, including aliases
    /// discovered by a different query. Resuming a checked selection needs no CASS.
    pub(crate) fn discover_sessions(
        &mut self,
        client: &CassClient,
        supplemental_queries: &[String],
    ) -> Result<Vec<String>> {
        let WizardState::SessionSelection { query, results, .. } = &self.state else {
            return Ok(Vec::new());
        };
        if !results.is_empty() || self.session_search_complete {
            return Ok(Vec::new());
        }
        let normalized = |query: &str| {
            query
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        };
        let mut queries = vec![query.clone()];
        let mut seen_queries = HashSet::from([normalized(query)]);
        for suggested in supplemental_queries {
            if !suggested.trim().is_empty() && seen_queries.insert(normalized(suggested)) {
                queries.push(suggested.clone());
            }
        }
        let mut pending: Vec<_> = (0..queries.len()).collect();
        let mut seen_paths = HashSet::new();
        let mut excluded = HashSet::new();
        let mut matches = Vec::new();
        let mut eligible = 0;
        while !pending.is_empty() && eligible < self.config.max_sessions {
            // Keep aliases visible across queries in this round. On refill, skip
            // only paths assessed by all queries in preceding rounds.
            let assessed = seen_paths.clone();
            let wanted = self.config.max_sessions - eligible;
            let mut next = Vec::new();
            for index in pending {
                let batch =
                    client.topic_sources_excluding(&queries[index], wanted, &assessed, |hit| {
                        excluded.contains(&hit.path)
                            || hit
                                .source_keys()
                                .iter()
                                .any(|&key| self.source_marks.excluded.contains(key))
                    })?;
                if batch.matches.iter().any(|hit| hit.path.trim().is_empty()) {
                    return Err(MsError::CassUnavailable(
                        "CASS search returned a guided source without a path".into(),
                    ));
                }
                excluded.extend(super::client::marked_source_paths(&batch.matches, |key| {
                    self.source_marks.excluded.contains(key)
                }));
                seen_paths.extend(batch.matches.iter().map(|hit| hit.path.clone()));
                matches.extend(batch.matches);
                if batch.may_have_more {
                    next.push(index);
                }
            }
            eligible = seen_paths.difference(&excluded).count();
            if eligible < self.config.max_sessions
                && !next.is_empty()
                && seen_paths.len() == assessed.len()
            {
                return Err(MsError::CassUnavailable(
                    "CASS guided search could not advance to more distinct eligible sources".into(),
                ));
            }
            pending = next;
        }
        let mut source_ids = BTreeMap::new();
        for hit in matches.iter().filter(|hit| !excluded.contains(&hit.path)) {
            for id in [
                hit.session_id.clone(),
                super::client::session_id_from_path(&hit.path),
            ] {
                if let Some(prior) = source_ids.insert(id.clone(), &hit.path)
                    && prior != &hit.path
                {
                    return Err(MsError::ValidationFailed(format!(
                        "CASS session ID '{id}' identifies multiple source paths; narrow cass.session_pattern before building"
                    )));
                }
            }
        }
        self.set_session_results(matches);
        self.session_search_complete = true;
        Ok(queries.into_iter().skip(1).collect())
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
        self.transformer =
            Some(transformer.with_excluded_sessions(self.source_marks.excluded.iter().cloned()));
        self
    }

    pub(crate) fn with_source_marks(mut self, marks: GuidedSourceMarks) -> Self {
        self.source_marks = marks;
        if let WizardState::SessionSelection { results, .. } = &self.state
            && !results.is_empty()
        {
            // Migrate a cached pre-policy selection without moving its checked
            // boxes onto different sessions when priorities change.
            self.set_session_results(results.clone());
        }
        self
    }

    pub(crate) fn is_exemplary(&self, hit: &SessionMatch) -> bool {
        hit.source_keys()
            .iter()
            .any(|&key| self.source_marks.exemplary.contains(key))
    }

    /// Review accepted rules with the configured external model before completion.
    #[must_use]
    pub fn with_model_refiner(mut self, refiner: ModelRefiner) -> Self {
        self.model_refiner = Some(Box::new(refiner));
        self
    }

    /// A frozen publication can resume without credentials or another request,
    /// but an older completed draft must not be described as model-reviewed.
    pub fn validate_completed_model_reviews(&self) -> Result<()> {
        let WizardState::Complete { draft, .. } = &self.state else {
            return Err(MsError::Config("Guided draft is not complete".into()));
        };
        if draft.rules.is_empty() {
            return Err(MsError::ValidationFailed(
                "Completed guided draft has no accepted model-reviewed rules".into(),
            ));
        }
        for rule in &draft.rules {
            let (candidate, fingerprint) = guided_review_input(rule, draft)?;
            if self.model_reviews.get(&rule.id).is_none_or(|review| {
                review.input_sha256 != fingerprint
                    || review.source_instances != candidate.total_instances
                    || review.critique.flags_overgeneralization
            }) {
                return Err(MsError::ValidationFailed(format!(
                    "Completed guided rule '{}' has no matching real-model review; start a new guided build before publishing this draft",
                    rule.id
                )));
            }
        }
        Ok(())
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
        let excluded_paths = super::client::marked_source_paths(&new_results, |key| {
            self.source_marks.excluded.contains(key)
        });
        new_results.retain(|hit| !excluded_paths.contains(&hit.path));
        // Put an exemplary alias first so the representative for its path
        // retains its mark in the selection UI and checkpoint.
        new_results.sort_by_key(|hit| !self.is_exemplary(hit));
        let mut seen = HashSet::new();
        new_results.retain(|hit| seen.insert(hit.path.clone()));
        new_results.truncate(self.config.max_sessions);
        if self.redact {
            for result in &mut new_results {
                result.snippet = result
                    .snippet
                    .as_deref()
                    .map(crate::security::secret_scanner::redact_secrets);
            }
        }
        if let WizardState::SessionSelection {
            ref mut results,
            ref mut selected,
            ..
        } = self.state
        {
            // Selection indices belong to the old ordering.
            let selected_paths: HashSet<_> = selected
                .iter()
                .filter_map(|&idx| results.get(idx))
                .map(|hit| &hit.path)
                .collect();
            *selected = new_results
                .iter()
                .enumerate()
                .filter(|(_, hit)| selected_paths.contains(&hit.path))
                .map(|(idx, _)| idx)
                .collect();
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

    /// Load exactly the checked sources, in their displayed order. Keep the
    /// selection intact if any export fails so the user can retry or uncheck it.
    pub(crate) fn load_selected_sessions(
        &mut self,
        scorer: &QualityScorer,
        mut load: impl FnMut(&SessionMatch) -> Result<Session>,
    ) -> Result<()> {
        let WizardState::SessionSelection {
            results, selected, ..
        } = &self.state
        else {
            return Err(MsError::Config("Not selecting sessions".into()));
        };
        let mut sessions = Vec::with_capacity(selected.len());
        for (idx, hit) in results.iter().enumerate() {
            if selected.contains(&idx) {
                let session = load(hit).map_err(|error| {
                    MsError::CassUnavailable(format!(
                        "Failed to load session {}: {error}",
                        hit.session_id
                    ))
                })?;
                let quality = scorer.score(&session);
                sessions.push(SelectedSession {
                    match_data: hit.clone(),
                    session,
                    quality,
                    confirmed: true,
                    evidence_hashes: None,
                });
            }
        }
        self.confirm_sessions(sessions)
    }

    /// Confirm session selection and move to extraction
    ///
    /// The caller is responsible for fetching full sessions and scoring them.
    pub fn confirm_sessions(&mut self, mut sessions: Vec<SelectedSession>) -> Result<()> {
        if sessions.is_empty() {
            return Err(MsError::Config("No sessions selected".into()));
        }

        let mut below_minimum = Vec::new();
        for selected in &mut sessions {
            let hit = &selected.match_data;
            let mut aliases = hit
                .source_keys()
                .into_iter()
                .chain([selected.session.id.as_str(), selected.session.path.as_str()]);
            if aliases
                .clone()
                .any(|key| self.source_marks.excluded.contains(key))
            {
                return Err(MsError::ValidationFailed(format!(
                    "Session '{}' is excluded from guided rule evidence by a session mark",
                    hit.session_id
                )));
            }
            let exemplary = aliases.any(|key| self.source_marks.exemplary.contains(key));
            if !selected
                .quality
                .apply_build_policy(self.config.min_quality, exemplary)
            {
                below_minimum.push(format!(
                    "{} ({:.2})",
                    hit.session_id, selected.quality.score
                ));
            }
        }
        if !below_minimum.is_empty() {
            return Err(MsError::ValidationFailed(format!(
                "Below minimum session quality {:.2}: {}. Uncheck these sessions and confirm again.",
                self.config.min_quality,
                below_minimum.join(", ")
            )));
        }

        for selected in &mut sessions {
            // Compute these once before any optional transformation. An
            // opt-out changes the wizard preview, never the replay policy.
            selected.evidence_hashes = (!self.redact || !self.filter_injections).then(|| {
                super::provenance::evidence_view(&selected.session)
                    .messages
                    .iter()
                    .filter_map(|message| {
                        super::provenance::message_hash(std::slice::from_ref(message))
                            .map(|digest| (message.index, digest))
                    })
                    .collect()
            });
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
            moves: self.initial_moves.clone(),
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
                    // External seeds have no CASS location. Keep a request for
                    // more evidence in calibration instead of inventing a mined
                    // command and a session reference for the uncertainty queue.
                    if is_needs_evidence && !mov.evidence.session_id.is_empty() {
                        if let Some(ref queue) = self.uncertainty_queue {
                            let pat = super::mining::ExtractedPattern {
                                id: mov.id.clone(),
                                pattern_type: super::mining::PatternType::WorkflowPattern {
                                    steps: vec![super::mining::WorkflowStep {
                                        order: 1,
                                        action: mov.description.clone(),
                                        description: "Proposed guided move needing more evidence"
                                            .into(),
                                        optional: false,
                                        conditions: Vec::new(),
                                    }],
                                    triggers: Vec::new(),
                                    outcomes: Vec::new(),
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
                                id: format!("unc-guided-{}-{}", self.checkpoint.id, mov.id),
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
                                assessment: None,
                                publication: None,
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
        let mut avoid_when = self.initial_pitfalls.clone();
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

    /// Run and persist the shared checks for the current draft.
    pub fn run_materialization_test(&mut self) -> Result<TestResults> {
        let draft = match &self.state {
            WizardState::MaterializationTest { draft, .. } => draft,
            _ => return Err(MsError::Config("Not in materialization test state".into())),
        };
        let results = materialization_test(draft, &self.checkpoint.query);
        self.set_test_results(results.clone());
        self.save_checkpoint()?;
        Ok(results)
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
        if self.model_refiner.is_some() {
            self.review_accepted_rules(&mut draft)?;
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

    fn save_review_draft(&mut self, draft: &BrennerSkillDraft) -> Result<()> {
        if let WizardState::SkillFormalization { draft: current, .. } = &mut self.state {
            *current = draft.clone();
        } else {
            self.state = WizardState::SkillFormalization {
                moves: Vec::new(),
                draft: draft.clone(),
            };
        }
        self.checkpoint.update(self.state.clone());
        self.save_checkpoint()?;
        Ok(())
    }

    fn review_accepted_rules(&mut self, draft: &mut BrennerSkillDraft) -> Result<()> {
        let mut ids = HashSet::new();
        for rule in &draft.rules {
            if rule.id.trim().is_empty()
                || !ids.insert(rule.id.clone())
                || rule.description.trim().is_empty()
                || !rule.confidence.is_finite()
                || !(0.0..=1.0).contains(&rule.confidence)
            {
                return Err(MsError::ValidationFailed(
                    "Guided review requires distinct rule IDs, descriptions, and valid confidence values"
                        .into(),
                ));
            }
        }
        // Persist an editable draft before contacting the provider. Each result
        // is then checkpointed separately so retry never repeats prior reviews
        // whose exact rule, source, and supplied context are unchanged.
        self.save_review_draft(draft)?;
        for rule in draft.rules.clone() {
            let (candidate, fingerprint) = guided_review_input(&rule, draft)?;
            let review = match self.model_reviews.get(&rule.id) {
                Some(review)
                    if review.input_sha256 == fingerprint
                        && review.source_instances == candidate.total_instances =>
                {
                    review.clone()
                }
                _ => {
                    let mut critique = self
                        .model_refiner
                        .as_ref()
                        .ok_or_else(|| MsError::Config("Model reviewer is not configured".into()))?
                        .review_rule(&candidate)?;
                    if self.redact {
                        critique.summary =
                            crate::security::secret_scanner::redact_secrets(&critique.summary);
                        for refinement in &mut critique.suggested_refinements {
                            *refinement =
                                crate::security::secret_scanner::redact_secrets(refinement);
                        }
                    }
                    let review = GuidedRuleReview {
                        input_sha256: fingerprint,
                        critique,
                        source_instances: candidate.total_instances,
                        reviewed_at: Utc::now(),
                    };
                    self.model_reviews.insert(rule.id.clone(), review.clone());
                    review
                }
            };
            if review.critique.flags_overgeneralization {
                let uncertainty_id = self.defer_model_rule(&rule, &review)?;
                draft.rules.retain(|candidate| candidate.id != rule.id);
                let note = format!(
                    "Rule '{}' was deferred after model review; gather evidence or review uncertainty {} before publishing it.",
                    rule.id, uncertainty_id
                );
                if !draft.calibration.contains(&note) {
                    draft.calibration.push(note);
                }
            }
            self.save_review_draft(draft)?;
        }
        if draft.rules.is_empty() {
            return Err(MsError::ValidationFailed(format!(
                "No accepted rules remain after model review; deferred candidates are saved in checkpoint {} and the uncertainty queue",
                self.checkpoint.id
            )));
        }
        Ok(())
    }

    fn defer_model_rule(&self, rule: &SkillRule, review: &GuidedRuleReview) -> Result<String> {
        use super::mining::{EvidenceRef, ExtractedPattern, PatternType, WorkflowStep};
        use super::uncertainty::{UncertaintyItem, UncertaintyReason, UncertaintyStatus};

        let queue = self.uncertainty_queue.as_ref().ok_or_else(|| {
            MsError::Config("Model review requires a durable uncertainty queue".into())
        })?;
        let id = format!("unc-guided-{}-{}", self.checkpoint.id, review.input_sha256);
        if queue.get(&id).is_some() {
            return Ok(id);
        }
        let evidence = guided_source_excerpt(rule)
            .map(|(source, excerpt)| {
                let mut message_indices = vec![source.message_range.0 as usize];
                if source.message_range.1 != source.message_range.0 {
                    message_indices.push(source.message_range.1 as usize);
                }
                EvidenceRef {
                    session_id: source.session_id.clone(),
                    message_indices,
                    relevance: rule.confidence,
                    snippet: Some(excerpt.to_string()),
                }
            })
            .into_iter()
            .collect::<Vec<_>>();
        let pattern = ExtractedPattern {
            id: format!("guided-{}", review.input_sha256),
            pattern_type: PatternType::WorkflowPattern {
                steps: vec![WorkflowStep {
                    order: 1,
                    action: rule.description.clone(),
                    description: "Proposed guided rule; applicability requires further review"
                        .into(),
                    optional: false,
                    conditions: Vec::new(),
                }],
                triggers: Vec::new(),
                outcomes: Vec::new(),
            },
            frequency: evidence.len(),
            evidence,
            confidence: rule.confidence,
            tags: vec!["guided-model-review".into()],
            description: Some(rule.description.clone()),
            taint_label: None,
        };
        let now = Utc::now();
        let _ = queue.enqueue(UncertaintyItem {
            id: id.clone(),
            pattern_candidate: pattern,
            reason: UncertaintyReason::OvergeneralizationFlagged {
                critique_summary: review.critique.summary.clone(),
            },
            confidence: rule.confidence,
            threshold: self.config.min_confidence,
            suggested_queries: Vec::new(),
            status: UncertaintyStatus::Pending,
            created_at: now,
            updated_at: now,
            attempts: Vec::new(),
            critique: Some(review.critique.clone()),
            source_instance: None,
            cluster_info: None,
            assessment: None,
            publication: None,
        });
        Ok(id)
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
            "model_reviews": self.model_reviews,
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

    wizard.discover_sessions(client, &[])?;
    loop {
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
                            "  [{mark}] {idx}: {}{} (score: {:.2})",
                            item.session_id,
                            if wizard.is_exemplary(item) {
                                " [exemplary]"
                            } else {
                                ""
                            },
                            item.score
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
                        if let Err(e) = wizard.load_selected_sessions(quality_scorer, |hit| {
                            client.get_session(&hit.path)
                        }) {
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
                            crate::utils::format::truncate_string(
                                &guided_message_excerpt(msg),
                                100
                            )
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

                println!("\n{}", "=".repeat(60));
                println!("BRENNER WIZARD - Materialization Test");
                println!("{}", "=".repeat(60));
                println!("\nRunning checks for: {draft_name}");

                let results = wizard.run_materialization_test()?;
                println!("\n{}", results.report());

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
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct FakeRuleReviewer {
        calls: Arc<Mutex<Vec<CandidateReview>>>,
        outcomes: Mutex<VecDeque<Option<bool>>>,
    }

    impl GuidedRuleReviewer for FakeRuleReviewer {
        fn review_rule(&self, candidate: &CandidateReview) -> Result<RefinementCritique> {
            self.calls.lock().unwrap().push(candidate.clone());
            match self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected model call")
            {
                Some(flagged) => Ok(RefinementCritique {
                    summary: "MODEL_REVIEW_ADVICE_ONLY".into(),
                    flags_overgeneralization: flagged,
                    suggested_refinements: vec!["Clarify the applicable environment".into()],
                    critique_confidence: 0.8,
                }),
                None => Err(MsError::MiningFailed("provider unavailable".into())),
            }
        }
    }

    fn fake_reviewer(
        wizard: &mut BrennerWizard,
        outcomes: Vec<Option<bool>>,
    ) -> Arc<Mutex<Vec<CandidateReview>>> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        wizard.model_refiner = Some(Box::new(FakeRuleReviewer {
            calls: Arc::clone(&calls),
            outcomes: Mutex::new(outcomes.into()),
        }));
        calls
    }

    fn review_wizard(root: &std::path::Path, draft: BrennerSkillDraft) -> BrennerWizard {
        let checkpoint = WizardCheckpoint::new(
            "staging deployment",
            WizardState::SkillFormalization {
                moves: Vec::new(),
                draft,
            },
        );
        BrennerWizard::resume(
            checkpoint,
            BrennerConfig {
                output_dir: root.join("published"),
                ..BrennerConfig::default()
            },
        )
        .with_checkpoint_store(root.to_path_buf(), serde_json::json!({}))
        .unwrap()
    }

    fn saved_review_wizard(root: &std::path::Path, id: &str) -> PersistedWizard {
        let envelope = crate::core::recovery::Checkpoint::load(root, id)
            .unwrap()
            .unwrap();
        PersistedWizard::load(&envelope).unwrap()
    }

    fn materialization_draft() -> BrennerSkillDraft {
        BrennerSkillDraft {
            name: "Deployment checks".into(),
            description: "Validate staging deployment before releasing production changes.".into(),
            rules: vec![SkillRule {
                id: "reviewed-staging-rule".into(),
                description: "Run staging smoke checks before deploying.".into(),
                evidence: vec!["Staging checks caught the regression before deployment.".into()],
                source: Some(RuleSource {
                    source_hash: None,
                    session_id: "source-session".into(),
                    message_range: (4, 4),
                }),
                confidence: 0.9,
            }],
            examples: Vec::new(),
            avoid_when: Vec::new(),
            calibration: Vec::new(),
            validation: None,
        }
    }

    #[test]
    fn guided_model_reviews_survive_completion_without_becoming_session_evidence() {
        let root = tempfile::tempdir().unwrap();
        let mut wizard = review_wizard(root.path(), materialization_draft());
        let calls = fake_reviewer(&mut wizard, vec![Some(false)]);
        let output = wizard.complete_configured().unwrap();
        let WizardOutput::Success {
            draft,
            manifest_json,
            ..
        } = output
        else {
            panic!("expected reviewed completion");
        };
        assert_eq!(
            draft.rules[0].source.as_ref().unwrap().session_id,
            "source-session"
        );
        assert_eq!(draft.rules[0].evidence.len(), 1);
        assert!(!generate_skill_md(&draft).contains("MODEL_REVIEW_ADVICE_ONLY"));
        let manifest: serde_json::Value = serde_json::from_str(&manifest_json).unwrap();
        assert_eq!(
            manifest["model_reviews"]["reviewed-staging-rule"]["critique"]["summary"],
            "MODEL_REVIEW_ADVICE_ONLY"
        );
        let observed = calls.lock().unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].total_instances, 1);
        assert!(observed[0].coherence.is_none());
        assert_eq!(observed[0].examples.len(), 1);
        drop(observed);

        let saved = saved_review_wizard(root.path(), &wizard.checkpoint.id);
        let mut resumed = BrennerWizard::resume_saved(saved, root.path().to_path_buf()).unwrap();
        let resumed_calls = fake_reviewer(&mut resumed, vec![]);
        resumed.validate_completed_model_reviews().unwrap();
        assert!(resumed_calls.lock().unwrap().is_empty());
        if let WizardState::Complete { draft, .. } = &mut resumed.state {
            draft.rules[0].evidence[0].push_str(" Changed evidence");
        }
        assert!(resumed.validate_completed_model_reviews().is_err());
    }

    #[test]
    fn guided_provider_failure_keeps_editable_checkpoint_and_resumes_only_pending_reviews() {
        let root = tempfile::tempdir().unwrap();
        let mut draft = materialization_draft();
        let mut second = draft.rules[0].clone();
        second.id = "second-rule".into();
        second.description = "Verify the rollback command before deployment.".into();
        draft.rules.push(second);
        let mut wizard = review_wizard(root.path(), draft);
        let first_calls = fake_reviewer(&mut wizard, vec![Some(false), None]);
        assert!(wizard.complete_configured().is_err());
        assert_eq!(first_calls.lock().unwrap().len(), 2);
        assert!(matches!(
            wizard.state(),
            WizardState::SkillFormalization { .. }
        ));
        let saved = saved_review_wizard(root.path(), &wizard.checkpoint.id);
        assert_eq!(saved.model_reviews.len(), 1);
        let mut resumed = BrennerWizard::resume_saved(saved, root.path().to_path_buf()).unwrap();
        let retry_calls = fake_reviewer(&mut resumed, vec![Some(false)]);
        resumed.complete_configured().unwrap();
        assert_eq!(retry_calls.lock().unwrap().len(), 1);
        assert!(
            retry_calls.lock().unwrap()[0]
                .description
                .contains("rollback")
        );
        resumed.validate_completed_model_reviews().unwrap();
    }

    #[test]
    fn flagged_guided_rules_are_deferred_with_only_their_actual_source_evidence() {
        let root = tempfile::tempdir().unwrap();
        let mut draft = materialization_draft();
        let mut authored = draft.rules[0].clone();
        authored.id = "authored-rule".into();
        authored.description = "A user-provided hypothesis without a captured CASS source".into();
        authored.source = None;
        authored.evidence = vec!["Human-authored context is not a CASS observation".into()];
        draft.rules.push(authored);
        let mut wizard = review_wizard(root.path(), draft);
        let calls = fake_reviewer(&mut wizard, vec![Some(true), Some(true)]);
        let error = wizard.complete_configured().unwrap_err().to_string();
        assert!(error.contains("No accepted rules remain"));
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].total_instances, 1);
        assert_eq!(calls[1].total_instances, 0);
        assert!(calls[1].examples.is_empty());
        assert!(calls.iter().all(|candidate| candidate.coherence.is_none()));
        let saved = saved_review_wizard(root.path(), &wizard.checkpoint.id);
        assert_eq!(saved.model_reviews.len(), 2);
        assert_eq!(saved.uncertainties.len(), 2);
        let grounded = &saved.uncertainties[0];
        assert_eq!(grounded.pattern_candidate.frequency, 1);
        assert_eq!(
            grounded.pattern_candidate.evidence[0].session_id,
            "source-session"
        );
        assert_eq!(grounded.pattern_candidate.evidence[0].message_indices, [4]);
        assert!(
            !grounded.pattern_candidate.evidence[0]
                .snippet
                .as_ref()
                .unwrap()
                .contains("MODEL_REVIEW_ADVICE_ONLY")
        );
        assert!(matches!(
            grounded.pattern_candidate.pattern_type,
            super::super::mining::PatternType::WorkflowPattern { .. }
        ));
        let authored = &saved.uncertainties[1];
        assert_eq!(authored.pattern_candidate.frequency, 0);
        assert!(authored.pattern_candidate.evidence.is_empty());
        assert!(authored.source_instance.is_none());
        assert!(authored.cluster_info.is_none());
        let resumed = BrennerWizard::resume_saved(saved, root.path().to_path_buf()).unwrap();
        assert_eq!(resumed.uncertainty_queue().unwrap().len(), 2);
        assert!(
            matches!(resumed.state(), WizardState::SkillFormalization { draft, .. }
            if draft.rules.is_empty())
        );
    }

    #[test]
    fn guided_model_review_can_complete_other_rules_while_preserving_deferred_items() {
        let root = tempfile::tempdir().unwrap();
        let mut draft = materialization_draft();
        let mut second = draft.rules[0].clone();
        second.id = "accepted-rule".into();
        draft.rules.push(second);
        let mut wizard = review_wizard(root.path(), draft);
        fake_reviewer(&mut wizard, vec![Some(true), Some(false)]);
        let output = wizard.complete_configured().unwrap();
        let WizardOutput::Success { draft, .. } = output else {
            panic!("expected accepted subset");
        };
        assert_eq!(draft.rules.len(), 1);
        assert_eq!(draft.rules[0].id, "accepted-rule");
        wizard.validate_completed_model_reviews().unwrap();
        let saved = saved_review_wizard(root.path(), &wizard.checkpoint.id);
        assert_eq!(saved.uncertainties.len(), 1);
        assert!(
            saved.uncertainties[0]
                .critique
                .as_ref()
                .unwrap()
                .flags_overgeneralization
        );
    }

    #[test]
    fn legacy_completed_drafts_do_not_claim_real_model_review() {
        let root = tempfile::tempdir().unwrap();
        let mut wizard = review_wizard(root.path(), materialization_draft());
        wizard.complete_configured().unwrap();
        let saved = saved_review_wizard(root.path(), &wizard.checkpoint.id);
        let resumed = BrennerWizard::resume_saved(saved, root.path().to_path_buf()).unwrap();
        let error = resumed
            .validate_completed_model_reviews()
            .unwrap_err()
            .to_string();
        assert!(error.contains("no matching real-model review"));
    }

    #[test]
    fn materialization_retrieves_the_canonical_draft_and_reports_real_misses() {
        let draft = materialization_draft();
        let found = materialization_test(&draft, "staging:");
        assert!(found.validation_passed, "{:?}", found.issues);
        assert_eq!(found.retrieval_tests_total, 1);
        assert_eq!(found.retrieval_tests_passed, 1);

        let missed = materialization_test(&draft, "quasar");
        assert!(missed.validation_passed, "{:?}", missed.issues);
        assert_eq!(missed.retrieval_tests_total, 1);
        assert_eq!(missed.retrieval_tests_passed, 0);
        assert!(missed.issues.iter().any(|issue| issue.contains("quasar")));
    }

    #[test]
    fn materialization_fails_on_invalid_conditions_and_duplicate_rule_ids() {
        let mut draft = materialization_draft();
        draft.rules[0].description = "::: if file:release.flag :::\nIncomplete scope".into();
        let invalid_scope = materialization_test(&draft, "release");
        assert!(!invalid_scope.validation_passed);
        assert_eq!(invalid_scope.retrieval_tests_total, 0);
        assert!(
            invalid_scope
                .issues
                .iter()
                .any(|issue| issue.starts_with("Canonical spec:"))
        );

        let mut duplicate = materialization_draft();
        duplicate.rules.push(duplicate.rules[0].clone());
        let duplicate_ids = materialization_test(&duplicate, "staging");
        assert!(!duplicate_ids.validation_passed);
        assert!(
            duplicate_ids
                .issues
                .iter()
                .any(|issue| issue.contains("Duplicate block ID"))
        );
    }

    #[test]
    fn materialization_does_not_count_empty_rules_or_wildcards_as_retrieval() {
        let mut draft = materialization_draft();
        draft.rules[0].description = "   ".into();
        let empty_rule = materialization_test(&draft, "staging");
        assert!(!empty_rule.validation_passed);
        assert_eq!(empty_rule.retrieval_tests_total, 0);

        let no_query = materialization_test(&materialization_draft(), "*");
        assert!(no_query.validation_passed, "{:?}", no_query.issues);
        assert_eq!(no_query.retrieval_tests_total, 0);
        assert!(no_query.report().contains("retrieval: not run"));
    }

    #[test]
    fn materialization_results_survive_checkpoint_resume() {
        let root = tempfile::tempdir().unwrap();
        let checkpoint = WizardCheckpoint::new(
            "quasar",
            WizardState::MaterializationTest {
                draft: materialization_draft(),
                test_results: None,
            },
        );
        let id = checkpoint.id.clone();
        let mut wizard = BrennerWizard::resume(
            checkpoint,
            BrennerConfig {
                output_dir: root.path().join("published"),
                ..BrennerConfig::default()
            },
        )
        .with_checkpoint_store(root.path().to_path_buf(), serde_json::json!({}))
        .unwrap();
        wizard.run_materialization_test().unwrap();
        let envelope = crate::core::recovery::Checkpoint::load(root.path(), &id)
            .unwrap()
            .unwrap();
        let saved = PersistedWizard::load(&envelope).unwrap();
        let resumed = BrennerWizard::resume_saved(saved, root.path().to_path_buf()).unwrap();
        match resumed.state() {
            WizardState::MaterializationTest {
                test_results: Some(results),
                ..
            } => {
                assert_eq!(results.retrieval_tests_total, 1);
                assert_eq!(results.retrieval_tests_passed, 0);
                assert!(results.issues.iter().any(|issue| issue.contains("quasar")));
            }
            other => panic!("expected saved materialization results, got {other:?}"),
        }
    }

    #[test]
    fn guided_preview_uses_the_published_canonical_spec_and_preserves_evidence_ids() {
        let draft = materialization_draft();
        let spec = draft.to_spec();
        assert_eq!(spec.sections[0].blocks[0].id, "reviewed-staging-rule");
        assert_eq!(
            generate_skill_md(&draft),
            crate::core::spec_lens::compile_markdown(&spec)
        );
        let reparsed = crate::core::spec_lens::parse_markdown(&generate_skill_md(&draft)).unwrap();
        assert_eq!(reparsed.metadata.id, "deployment-checks");
        assert_eq!(reparsed.metadata.tags, ["brenner-mined"]);
    }

    #[test]
    fn guided_opt_outs_keep_the_verification_view_across_checkpoints() {
        use crate::cass::provenance::{evidence_view, range_hash};
        let session = crate::cass::client::session_from_export(
            "source.jsonl",
            br#"[
                {"role":"assistant","content":"password policy A"},
                {"role":"assistant","content":"Review AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE"}
            ]"#,
        )
        .unwrap();
        let canonical = evidence_view(&session);
        let expected = range_hash(&canonical, (1, 1)).unwrap();
        assert_ne!(Some(&expected), range_hash(&session, (1, 1)).as_ref());
        assert_eq!(range_hash(&canonical, (0, 0)), None);
        for (redact, filter) in [(true, true), (false, true), (true, false), (false, false)] {
            let mut wizard = BrennerWizard::new(
                "review",
                BrennerConfig {
                    min_quality: 0.0,
                    ..BrennerConfig::default()
                },
            )
            .with_safety_options(redact, filter);
            wizard.set_session_results(vec![
                serde_json::from_value(serde_json::json!({
                    "session_id":session.id, "path":session.path,
                }))
                .unwrap(),
            ]);
            wizard.toggle_session(0);
            wizard
                .load_selected_sessions(&QualityScorer::with_defaults(), |_| Ok(session.clone()))
                .unwrap();
            let encoded = serde_json::to_vec(wizard.state()).unwrap();
            let WizardState::MoveExtraction { sessions, .. } =
                serde_json::from_slice(&encoded).unwrap()
            else {
                panic!("expected move extraction")
            };
            let selected = &sessions[0];
            let sensitive = selected.evidence_for(&selected.session.messages[0]);
            assert_eq!(sensitive.excerpt.is_empty(), filter);
            assert_eq!(sensitive.source_hash, None);
            let visible = selected.evidence_for(&selected.session.messages[1]);
            assert_eq!(visible.excerpt.contains("[REDACTED]"), redact);
            assert_eq!(
                RuleSource::from_move(&visible)
                    .unwrap()
                    .source_hash
                    .as_ref(),
                Some(&expected)
            );
        }
    }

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
        assert_eq!(draft.to_spec().sections[0].blocks[0].id, "rule-1");
        assert!(md.contains("Always test your code"));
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
                source_hash: None,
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
        let mut wizard = BrennerWizard::new(
            "test",
            BrennerConfig {
                min_quality: 0.0,
                ..BrennerConfig::default()
            },
        );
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
                evidence_hashes: None,
            }])
            .unwrap();
        wizard.add_move(CognitiveMove {
            id: "move-low".to_string(),
            tag: CognitiveMoveTag::InnerTruth,
            description: "Check error context".to_string(),
            evidence: MoveEvidence {
                source_hash: None,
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
        let id = format!("unc-guided-{}-move-low", wizard.checkpoint.id);
        let item = queue.get(&id).expect("wizard-scoped deferred move");
        assert!(matches!(
            item.pattern_candidate.pattern_type,
            super::super::mining::PatternType::WorkflowPattern { .. }
        ));
    }
}
