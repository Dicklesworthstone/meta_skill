//! Uncertainty Queue and Active Learning
//!
//! When generalization confidence is too low, queue candidates for targeted
//! evidence gathering. Generates 3-7 targeted CASS queries per uncertainty
//! (positive, negative, boundary cases) to close the feedback loop between
//! pattern mining and evidence collection.

use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::Result;

use super::mining::ExtractedPattern;
use super::transformation::{
    GeneralizationValidation, InstanceCluster, RefinementCritique, SpecificInstance,
    UncertaintyQueueSink,
};

// =============================================================================
// UNCERTAINTY TYPES
// =============================================================================

/// Unique identifier for an uncertainty item
pub type UncertaintyId = String;

/// Session identifier type
pub type SessionId = String;

/// An item in the uncertainty queue awaiting resolution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UncertaintyItem {
    /// Unique identifier for this uncertainty
    pub id: UncertaintyId,

    /// The pattern candidate that triggered uncertainty
    pub pattern_candidate: ExtractedPattern,

    /// Why confidence is too low
    pub reason: UncertaintyReason,

    /// Current confidence score (0.0-1.0)
    pub confidence: f32,

    /// Minimum confidence threshold for acceptance
    pub threshold: f32,

    /// Generated queries to gather evidence
    pub suggested_queries: Vec<SuggestedQuery>,

    /// Current resolution status
    pub status: UncertaintyStatus,

    /// When this item was created
    pub created_at: DateTime<Utc>,

    /// When this was last updated
    pub updated_at: DateTime<Utc>,

    /// Resolution attempts history
    pub attempts: Vec<ResolutionAttempt>,

    /// Optional refinement critique from LLM
    #[serde(skip_serializing_if = "Option::is_none")]
    pub critique: Option<RefinementCritique>,

    /// Source instance that triggered this uncertainty
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_instance: Option<SourceInstanceInfo>,

    /// Cluster info if available
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_info: Option<ClusterSummary>,

    /// Verified observations gathered after this candidate was queued. The
    /// original candidate stays intact, including its original confidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assessment: Option<EvidenceAssessment>,

    /// Exact package authorized for publication, retained for audit and retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<UncertaintyPublication>,
}

/// A matching pattern found in a particular exported source snapshot. Search
/// hits alone are not observations: the session must be exported and mined.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceObservation {
    pub query_type: QueryType,
    pub session_id: String,
    pub source_path: String,
    pub source_hash: String,
    pub evidence: Vec<super::mining::EvidenceRef>,
}

/// Keep the prior fixed so repeated searches cannot manufacture confidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceAssessment {
    pub prior_confidence: f32,
    pub prior_alpha: f32,
    pub prior_beta: f32,
    pub observations: Vec<EvidenceObservation>,
}

/// Publication is a recoverable transition on the same queue record. These
/// bytes, including companion files, are frozen before any package is written.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UncertaintyPublication {
    pub format_version: u32,
    pub output_dir: PathBuf,
    pub spec_json: String,
    pub markdown: String,
    pub evidence_json: String,
    pub assets: crate::core::assets::AssetSnapshot,
    pub approved_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Minimal info about source instance (to avoid storing full instance)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceInstanceInfo {
    pub session_id: String,
    pub description: String,
    pub tool_signatures: Vec<String>,
}

/// Summary of the cluster that produced this uncertainty
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterSummary {
    pub cluster_id: String,
    pub instance_count: usize,
    pub common_tools: Vec<String>,
    pub common_file_types: Vec<String>,
}

/// Why confidence is insufficient - reasons for uncertainty
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UncertaintyReason {
    /// Not enough examples to generalize
    InsufficientInstances { have: u32, need: u32, variance: f32 },

    /// Examples show high variation
    HighVariance {
        variance_score: f32,
        conflicting_aspects: Vec<String>,
    },

    /// Found examples that contradict the pattern
    CounterExampleFound {
        counter_example: SessionId,
        contradiction: String,
    },

    /// Scope/applicability unclear
    AmbiguousScope {
        possible_scopes: Vec<ScopeCandidate>,
    },

    /// Preconditions unclear
    UnclearPreconditions { candidates: Vec<String> },

    /// Effect boundaries unknown
    UnknownBoundaries {
        dimension: String,
        observed_range: (f32, f32),
    },

    /// LLM critique flagged overgeneralization
    OvergeneralizationFlagged { critique_summary: String },

    /// Multiple conflicting patterns detected
    ConflictingPatterns {
        pattern_ids: Vec<String>,
        conflict_description: String,
    },
}

/// A possible scope for a pattern
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopeCandidate {
    pub scope: String,
    pub confidence: f32,
    pub evidence_count: usize,
}

/// Status of uncertainty resolution
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UncertaintyStatus {
    /// Waiting in queue
    Pending,

    /// Currently gathering evidence
    InProgress {
        started_at: DateTime<Utc>,
        queries_completed: u32,
    },

    /// Resolved - pattern accepted
    Resolved {
        new_confidence: f32,
        resolution: Resolution,
        resolved_at: DateTime<Utc>,
    },

    /// Resolved - pattern rejected
    Rejected {
        reason: String,
        rejected_at: DateTime<Utc>,
    },

    /// Stalled - needs human input
    NeedsHuman {
        reason: String,
        escalated_at: DateTime<Utc>,
    },

    /// Expired - aged out
    Expired { expired_at: DateTime<Utc> },
}

/// How an uncertainty was resolved
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Resolution {
    /// Gathered enough evidence to accept
    EvidenceGathered { new_sessions: Vec<SessionId> },

    /// Refined pattern to be more specific
    PatternRefined { new_pattern_id: String },

    /// Split into multiple patterns
    PatternSplit { pattern_ids: Vec<String> },

    /// Human provided clarification
    HumanClarified { annotation: String },
}

/// Record of a resolution attempt
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolutionAttempt {
    pub attempted_at: DateTime<Utc>,
    pub queries_executed: Vec<String>,
    pub new_sessions_found: usize,
    pub new_confidence: f32,
    pub outcome: AttemptOutcome,
}

/// Outcome of a resolution attempt
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Improved,
    NoChange,
    Degraded,
    Resolved,
    Escalated,
}

// =============================================================================
// SUGGESTED QUERIES
// =============================================================================

/// A suggested query to gather evidence
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestedQuery {
    /// Unique query ID
    pub id: String,

    /// Query type
    pub query_type: QueryType,

    /// Natural language query
    pub query: String,

    /// CASS-formatted query if applicable
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cass_query: Option<String>,

    /// What evidence this would provide
    pub expected_evidence: String,

    /// Priority (higher = more valuable)
    pub priority: u32,

    /// Whether this query has been executed
    pub executed: bool,

    /// Results if executed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub results: Option<QueryResults>,

    /// Preserve obsolete generated queries and their results when a supported
    /// replacement is appended. Arbitrary user queries are never rewritten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// Type of query for evidence gathering
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryType {
    /// Looking for positive examples
    Positive,

    /// Looking for negative examples / counter-examples
    Negative,

    /// Looking for boundary cases
    Boundary,

    /// Looking for scope clarification
    ScopeClarification,

    /// Looking for precondition evidence
    PreconditionEvidence,
}

impl QueryType {
    /// Get a human-readable description
    #[must_use]
    pub const fn description(&self) -> &'static str {
        match self {
            Self::Positive => "Find positive examples supporting the pattern",
            Self::Negative => "Find counter-examples or failures",
            Self::Boundary => "Find edge cases at pattern boundaries",
            Self::ScopeClarification => "Clarify where the pattern applies",
            Self::PreconditionEvidence => "Find evidence for preconditions",
        }
    }
}

/// Results from executing a query
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResults {
    pub executed_at: DateTime<Utc>,
    pub sessions_found: usize,
    pub session_ids: Vec<SessionId>,
    pub relevance_scores: Vec<f32>,
    pub execution_time_ms: u64,
}

// =============================================================================
// QUERY GENERATION
// =============================================================================

/// Trait for generating targeted queries for uncertainty resolution
pub trait QueryGenerator: Send + Sync {
    /// Generate targeted queries for an uncertainty
    fn generate_queries(
        &self,
        uncertainty: &UncertaintyItem,
        max_queries: usize,
    ) -> Vec<SuggestedQuery>;

    /// Generate positive example queries
    fn generate_positive_queries(
        &self,
        pattern: &ExtractedPattern,
        count: usize,
    ) -> Vec<SuggestedQuery>;

    /// Generate negative/counter-example queries
    fn generate_negative_queries(
        &self,
        pattern: &ExtractedPattern,
        count: usize,
    ) -> Vec<SuggestedQuery>;

    /// Generate boundary case queries
    fn generate_boundary_queries(
        &self,
        pattern: &ExtractedPattern,
        count: usize,
    ) -> Vec<SuggestedQuery>;
}

/// Default query generator using pattern analysis
pub struct DefaultQueryGenerator {
    queries_per_type: usize,
}

impl DefaultQueryGenerator {
    #[must_use]
    pub const fn new(queries_per_type: usize) -> Self {
        Self { queries_per_type }
    }
}

impl Default for DefaultQueryGenerator {
    fn default() -> Self {
        Self::new(2)
    }
}

fn literal_query_phrase(text: &str) -> Option<String> {
    let redacted = crate::security::secret_scanner::redact_secrets(text);
    super::query::literal_phrase(&redacted)
}

fn pattern_query_anchor(pattern: &ExtractedPattern) -> Option<String> {
    use super::mining::PatternType;
    let source_text: Vec<&str> = match &pattern.pattern_type {
        PatternType::ConstraintPattern { rule, scope, .. } => std::iter::once(rule.as_str())
            .chain(scope.iter().map(String::as_str))
            .collect(),
        PatternType::CommandPattern { commands, .. } => {
            commands.iter().map(String::as_str).collect()
        }
        PatternType::CodePattern { code, .. } => vec![code],
        PatternType::WorkflowPattern { steps, .. } => {
            steps.iter().map(|step| step.action.as_str()).collect()
        }
        PatternType::DecisionPattern { condition, .. } => vec![condition],
        PatternType::ErrorPattern {
            error_type,
            symptoms,
            ..
        } => std::iter::once(error_type.as_str())
            .chain(symptoms.iter().map(String::as_str))
            .collect(),
        PatternType::RefactorPattern {
            before_pattern,
            after_pattern,
            ..
        } => vec![before_pattern, after_pattern],
        PatternType::ConfigPattern {
            config_type,
            settings,
            ..
        } => {
            if settings.is_empty() {
                vec![config_type]
            } else {
                settings
                    .iter()
                    .map(|setting| setting.key.as_str())
                    .collect()
            }
        }
        PatternType::ToolPattern { tool_name, .. } => vec![tool_name],
    };
    let mut phrases: Vec<_> = source_text
        .into_iter()
        .filter_map(literal_query_phrase)
        .take(3)
        .collect();
    if phrases.is_empty() {
        phrases.extend(
            pattern
                .description
                .as_deref()
                .and_then(literal_query_phrase),
        );
    }
    if phrases.is_empty() {
        phrases.extend(
            pattern
                .tags
                .iter()
                .filter_map(|tag| literal_query_phrase(tag))
                .take(3),
        );
    }
    let mut seen = std::collections::HashSet::new();
    phrases.retain(|phrase| seen.insert(phrase.clone()));
    match phrases.as_slice() {
        [] => None,
        [phrase] => Some(phrase.clone()),
        _ => Some(format!("({})", phrases.join(" OR "))),
    }
}

impl QueryGenerator for DefaultQueryGenerator {
    fn generate_queries(
        &self,
        uncertainty: &UncertaintyItem,
        max_queries: usize,
    ) -> Vec<SuggestedQuery> {
        let mut queries = Vec::new();
        let pattern = &uncertainty.pattern_candidate;

        // Distribute queries based on uncertainty reason, scaled by queries_per_type
        let (base_pos, base_neg, base_bound) = match &uncertainty.reason {
            UncertaintyReason::InsufficientInstances { .. } => (3usize, 1usize, 1usize),
            UncertaintyReason::HighVariance { .. } => (1, 2, 2),
            UncertaintyReason::CounterExampleFound { .. } => (2, 2, 1),
            UncertaintyReason::AmbiguousScope { possible_scopes } => {
                let default_scope = ScopeCandidate {
                    scope: "project".to_string(),
                    confidence: uncertainty.confidence,
                    evidence_count: 1,
                };
                let _top_scope = possible_scopes.first().unwrap_or(&default_scope);
                (1, 1, 3)
            }
            UncertaintyReason::UnclearPreconditions { .. } => (2, 1, 2),
            UncertaintyReason::UnknownBoundaries { .. } => (1, 1, 3),
            UncertaintyReason::OvergeneralizationFlagged { .. } => (1, 3, 1),
            UncertaintyReason::ConflictingPatterns { .. } => (2, 2, 1),
        };
        let scale = self.queries_per_type.max(1);
        let positive = (base_pos * scale).div_ceil(2);
        let negative = (base_neg * scale).div_ceil(2);
        let boundary = (base_bound * scale).div_ceil(2);

        queries.extend(self.generate_positive_queries(pattern, positive.min(max_queries)));
        queries.extend(
            self.generate_negative_queries(pattern, negative.min(max_queries - queries.len())),
        );
        queries.extend(
            self.generate_boundary_queries(pattern, boundary.min(max_queries - queries.len())),
        );

        // Limit to max and assign priorities
        queries.truncate(max_queries);
        for (i, query) in queries.iter_mut().enumerate() {
            query.priority = (max_queries - i) as u32;
        }

        queries
    }

    fn generate_positive_queries(
        &self,
        pattern: &ExtractedPattern,
        count: usize,
    ) -> Vec<SuggestedQuery> {
        let description = pattern.description.as_deref().unwrap_or("pattern");

        let Some(anchor) = pattern_query_anchor(pattern) else {
            return Vec::new();
        };
        let mut queries = Vec::new();

        // Query 1: Direct pattern search
        queries.push(SuggestedQuery {
            id: Uuid::new_v4().to_string(),
            query_type: QueryType::Positive,
            query: format!("Find further occurrences of {description}"),
            cass_query: Some(anchor.clone()),
            expected_evidence: "Independent mined occurrences of the pattern".into(),
            priority: 3,
            executed: false,
            results: None,
            superseded_by: None,
        });

        // Query 2: Context-based search
        if queries.len() < count {
            queries.push(SuggestedQuery {
                id: Uuid::new_v4().to_string(),
                query_type: QueryType::Positive,
                query: format!(
                    "Find sessions with similar context where {description} was helpful"
                ),
                cass_query: Some(format!(
                    "{anchor} AND (\"success\" OR \"passed\" OR \"verified\")"
                )),
                expected_evidence: "Context-similar positive examples".into(),
                priority: 2,
                executed: false,
                results: None,
                superseded_by: None,
            });
        }

        queries.truncate(count);
        queries
    }

    fn generate_negative_queries(
        &self,
        pattern: &ExtractedPattern,
        count: usize,
    ) -> Vec<SuggestedQuery> {
        let description = pattern.description.as_deref().unwrap_or("pattern");

        let Some(anchor) = pattern_query_anchor(pattern) else {
            return Vec::new();
        };
        let mut queries = Vec::new();

        // Query 1: Failure cases
        queries.push(SuggestedQuery {
            id: Uuid::new_v4().to_string(),
            query_type: QueryType::Negative,
            query: format!("Show sessions where {description} failed or I had to retry"),
            cass_query: Some(format!(
                "{anchor} AND (\"error\" OR \"failed\" OR \"failure\" OR \"retry\")"
            )),
            expected_evidence: "Counter-examples or boundary failures".into(),
            priority: 3,
            executed: false,
            results: None,
            superseded_by: None,
        });

        // Query 2: Abandoned attempts
        if queries.len() < count {
            queries.push(SuggestedQuery {
                id: Uuid::new_v4().to_string(),
                query_type: QueryType::Negative,
                query: format!("Find sessions where {description} approach was abandoned"),
                cass_query: Some(format!(
                    "{anchor} AND (\"abandoned\" OR \"reverted\" OR \"rollback\")"
                )),
                expected_evidence: "Cases where pattern didn't work".into(),
                priority: 2,
                executed: false,
                results: None,
                superseded_by: None,
            });
        }

        queries.truncate(count);
        queries
    }

    fn generate_boundary_queries(
        &self,
        pattern: &ExtractedPattern,
        count: usize,
    ) -> Vec<SuggestedQuery> {
        let description = pattern.description.as_deref().unwrap_or("pattern");

        let Some(anchor) = pattern_query_anchor(pattern) else {
            return Vec::new();
        };
        let mut queries = Vec::new();

        // Query 1: Edge cases
        queries.push(SuggestedQuery {
            id: Uuid::new_v4().to_string(),
            query_type: QueryType::Boundary,
            query: format!("Show sessions with unusual or edge case {description} scenarios"),
            cass_query: Some(format!(
                "{anchor} AND (\"edge case\" OR \"boundary\" OR \"unusual\" OR \"limit\")"
            )),
            expected_evidence: "Evidence for where pattern boundaries lie".into(),
            priority: 2,
            executed: false,
            results: None,
            superseded_by: None,
        });

        // Query 2: Mixed outcomes
        if queries.len() < count {
            queries.push(SuggestedQuery {
                id: Uuid::new_v4().to_string(),
                query_type: QueryType::Boundary,
                query: format!("Find sessions where {description} had partial success"),
                cass_query: Some(format!(
                    "{anchor} AND (\"partial\" OR \"sometimes\" OR \"except\" OR \"unless\")"
                )),
                expected_evidence: "Cases at the boundary of applicability".into(),
                priority: 1,
                executed: false,
                results: None,
                superseded_by: None,
            });
        }

        queries.truncate(count);
        queries
    }
}

/// Upgrade only the exact six templates emitted by the earlier generator.
/// Their IDs, text, execution flags and results stay available for audit; new
/// supported queries are appended with a stable link from each old template.
pub(crate) fn upgrade_legacy_queries(item: &mut UncertaintyItem) -> Result<()> {
    use sha2::{Digest, Sha256};
    let pattern = &item.pattern_candidate;
    let description = pattern.description.as_deref().unwrap_or("pattern");
    let tags = pattern.tags.join(" ");
    let old = [
        (
            QueryType::Positive,
            format!("Show sessions where I successfully applied {description} techniques"),
            format!("topic:{tags} AND outcome:success"),
            0,
        ),
        (
            QueryType::Positive,
            format!("Find sessions with similar context where {description} was helpful"),
            format!("context:{tags} AND helpful:true"),
            1,
        ),
        (
            QueryType::Negative,
            format!("Show sessions where {description} failed or I had to retry"),
            format!("topic:{tags} AND (outcome:failure OR action:retry)"),
            0,
        ),
        (
            QueryType::Negative,
            format!("Find sessions where {description} approach was abandoned"),
            format!("topic:{tags} AND abandoned:true"),
            1,
        ),
        (
            QueryType::Boundary,
            format!("Show sessions with unusual or edge case {description} scenarios"),
            format!("topic:{tags} AND (edge_case:true OR unusual:true)"),
            0,
        ),
        (
            QueryType::Boundary,
            format!("Find sessions where {description} had partial success"),
            format!("topic:{tags} AND outcome:partial"),
            1,
        ),
    ];
    let generator = DefaultQueryGenerator::default();
    let existing_count = item.suggested_queries.len();
    for index in 0..existing_count {
        let query = &item.suggested_queries[index];
        if query.superseded_by.is_some() {
            continue;
        }
        let Some((kind, _, _, ordinal)) = old.iter().find(|(kind, human, cass, _)| {
            query.query_type == *kind
                && query.query == *human
                && query.cass_query.as_ref() == Some(cass)
        }) else {
            continue;
        };
        let replacements = match kind {
            QueryType::Positive => generator.generate_positive_queries(pattern, 2),
            QueryType::Negative => generator.generate_negative_queries(pattern, 2),
            QueryType::Boundary => generator.generate_boundary_queries(pattern, 2),
            _ => unreachable!("only known generated templates are migrated"),
        };
        let Some(mut replacement) = replacements.into_iter().nth(*ordinal) else {
            return Err(crate::error::MsError::ValidationFailed(format!(
                "Legacy query '{}' has no searchable pattern text; use resolve --mine --query with an explicit query",
                query.id
            )));
        };
        let identity = format!(
            "{}\0{}",
            query.id,
            replacement.cass_query.as_deref().unwrap_or_default()
        );
        replacement.id = format!(
            "query-v2-{}",
            hex::encode(Sha256::digest(identity.as_bytes()))
        );
        replacement.priority = query.priority;
        item.suggested_queries[index].superseded_by = Some(replacement.id.clone());
        item.suggested_queries.push(replacement);
    }
    Ok(())
}

// =============================================================================
// RESOLUTION
// =============================================================================

/// Result of attempting to resolve an uncertainty
#[derive(Debug, Clone)]
pub enum ResolutionResult {
    /// Resolved successfully
    Resolved(Resolution),

    /// Need more evidence
    NeedsMoreEvidence {
        remaining_queries: Vec<SuggestedQuery>,
    },

    /// Pattern should be rejected
    Reject { reason: String },

    /// Needs human intervention
    Escalate { reason: String },
}

/// Trait for resolving uncertainties with new evidence
pub trait UncertaintyResolver: Send + Sync {
    /// Attempt to resolve an uncertainty with new evidence
    fn attempt_resolution(
        &self,
        uncertainty: &mut UncertaintyItem,
        new_sessions: &[SessionId],
    ) -> ResolutionResult;

    /// Check if uncertainty can be auto-resolved
    fn can_auto_resolve(&self, uncertainty: &UncertaintyItem) -> bool;

    /// Escalate to human if needed
    fn escalate_to_human(&self, uncertainty: &mut UncertaintyItem, reason: &str);
}

/// Default resolver implementation
pub struct DefaultResolver {
    confidence_threshold: f32,
    max_attempts: usize,
}

impl DefaultResolver {
    #[must_use]
    pub const fn new(confidence_threshold: f32, max_attempts: usize) -> Self {
        Self {
            confidence_threshold,
            max_attempts,
        }
    }
}

impl Default for DefaultResolver {
    fn default() -> Self {
        Self::new(0.7, 5)
    }
}

impl UncertaintyResolver for DefaultResolver {
    fn attempt_resolution(
        &self,
        uncertainty: &mut UncertaintyItem,
        new_sessions: &[SessionId],
    ) -> ResolutionResult {
        let threshold = self.confidence_threshold.max(uncertainty.threshold);
        // Record the attempt
        let new_confidence = self.estimate_new_confidence(uncertainty, new_sessions.len());

        let attempt = ResolutionAttempt {
            attempted_at: Utc::now(),
            queries_executed: uncertainty
                .suggested_queries
                .iter()
                .filter(|q| q.executed && q.superseded_by.is_none())
                .map(|q| q.id.clone())
                .collect(),
            new_sessions_found: new_sessions.len(),
            new_confidence,
            outcome: if !new_sessions.is_empty() && new_confidence >= threshold {
                AttemptOutcome::Resolved
            } else if new_confidence > uncertainty.confidence {
                AttemptOutcome::Improved
            } else if new_confidence < uncertainty.confidence {
                AttemptOutcome::Degraded
            } else {
                AttemptOutcome::NoChange
            },
        };
        uncertainty.attempts.push(attempt);
        uncertainty.updated_at = Utc::now();

        // Check if threshold met
        if !new_sessions.is_empty() && new_confidence >= threshold {
            uncertainty.confidence = new_confidence;
            return ResolutionResult::Resolved(Resolution::EvidenceGathered {
                new_sessions: new_sessions.to_vec(),
            });
        }

        // Check if max attempts reached
        if uncertainty.attempts.len() >= self.max_attempts {
            if let Some(last) = uncertainty.attempts.last_mut() {
                last.outcome = AttemptOutcome::Escalated;
            }
            return ResolutionResult::Escalate {
                reason: format!(
                    "Max attempts ({}) reached without achieving threshold",
                    self.max_attempts
                ),
            };
        }

        // Get remaining queries
        let remaining: Vec<_> = uncertainty
            .suggested_queries
            .iter()
            .filter(|q| !q.executed && q.superseded_by.is_none())
            .cloned()
            .collect();

        if remaining.is_empty() {
            ResolutionResult::Escalate {
                reason: "All queries exhausted, still below threshold".into(),
            }
        } else {
            ResolutionResult::NeedsMoreEvidence {
                remaining_queries: remaining,
            }
        }
    }

    fn can_auto_resolve(&self, uncertainty: &UncertaintyItem) -> bool {
        // Can auto-resolve if we have unexecuted queries and haven't hit max attempts
        let has_queries = uncertainty
            .suggested_queries
            .iter()
            .any(|q| !q.executed && q.superseded_by.is_none());
        let under_max = uncertainty.attempts.len() < self.max_attempts;

        has_queries && under_max
    }

    fn escalate_to_human(&self, uncertainty: &mut UncertaintyItem, reason: &str) {
        uncertainty.status = UncertaintyStatus::NeedsHuman {
            reason: reason.to_string(),
            escalated_at: Utc::now(),
        };
        uncertainty.updated_at = Utc::now();
    }
}

/// Binary Shannon entropy $H(p) = -p \log_2(p) - (1-p) \log_2(1-p)$ in bits.
fn binary_entropy(p: f32) -> f32 {
    let p_clamped = p.clamp(0.0, 1.0);
    if p_clamped <= 1e-6 || p_clamped >= 1.0 - 1e-6 {
        return 0.0;
    }
    let q = 1.0 - p_clamped;
    -(p_clamped * p_clamped.log2() + q * q.log2())
}

impl UncertaintyItem {
    /// Apply verified observations once per independent source. Non-positive
    /// searches supply review material, never successes or inferred failures.
    pub fn incorporate_evidence(
        &mut self,
        observations: Vec<EvidenceObservation>,
        queries_executed: Vec<String>,
        minimum_confidence: f32,
    ) {
        if self.assessment.is_none() {
            // A legacy resolved item has a posterior but no captured support.
            // Rebuild its assessment from the original candidate, not that
            // unverified posterior, when the user asks to mine it again.
            let prior_confidence = if matches!(self.status, UncertaintyStatus::Resolved { .. }) {
                self.pattern_candidate.confidence
            } else {
                self.confidence
            };
            let source_count = self
                .pattern_candidate
                .evidence
                .iter()
                .map(|reference| reference.session_id.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len();
            let strength = source_count as f32 + 2.0;
            self.assessment = Some(EvidenceAssessment {
                prior_confidence,
                prior_alpha: (prior_confidence.clamp(0.05, 0.95) * strength).max(0.5),
                prior_beta: ((1.0 - prior_confidence.clamp(0.05, 0.95)) * strength).max(0.5),
                observations: Vec::new(),
            });
        }
        let before = self.supporting_sessions();
        let assessment = self.assessment.as_mut().expect("initialized assessment");
        for observation in observations {
            if !assessment.observations.iter().any(|existing| {
                existing.query_type == observation.query_type
                    && existing.source_path == observation.source_path
                    && existing.source_hash == observation.source_hash
            }) {
                assessment.observations.push(observation);
            }
        }
        let supporting = self.supporting_sessions();
        let assessment = self.assessment.as_ref().expect("initialized assessment");
        let count = supporting.len() as f32;
        let posterior = (assessment.prior_alpha + count)
            / (assessment.prior_alpha + assessment.prior_beta + count);
        self.confidence = if supporting.is_empty() {
            assessment.prior_confidence
        } else {
            posterior.max(assessment.prior_confidence).min(1.0)
        };
        let review_reason = if self.pattern_candidate.taint_label.is_some() {
            Some("The candidate was flagged by the source safety filter")
        } else if assessment
            .observations
            .iter()
            .any(|observation| observation.query_type != QueryType::Positive)
        {
            Some(
                "Matching counterexample or boundary evidence requires review; a search match does not establish an outcome",
            )
        } else if !matches!(self.reason, UncertaintyReason::InsufficientInstances { .. }) {
            Some(
                "Additional occurrences do not resolve this candidate's scope, contradiction or generalization question",
            )
        } else {
            None
        };
        let threshold = self.threshold.max(minimum_confidence);
        let now = Utc::now();
        let outcome = if let Some(reason) = review_reason {
            self.status = UncertaintyStatus::NeedsHuman {
                reason: reason.to_string(),
                escalated_at: now,
            };
            AttemptOutcome::Escalated
        } else if !supporting.is_empty() && self.confidence >= threshold {
            self.status = UncertaintyStatus::Resolved {
                new_confidence: self.confidence,
                resolution: Resolution::EvidenceGathered {
                    new_sessions: supporting.iter().cloned().collect(),
                },
                resolved_at: now,
            };
            AttemptOutcome::Resolved
        } else if self.attempts.len() >= 4 {
            self.status = UncertaintyStatus::NeedsHuman {
                reason: "Five mining attempts did not reach the required confidence; add a more targeted query or adjudicate with a reason".into(),
                escalated_at: now,
            };
            AttemptOutcome::Escalated
        } else {
            self.status = UncertaintyStatus::Pending;
            if supporting.len() > before.len() {
                AttemptOutcome::Improved
            } else {
                AttemptOutcome::NoChange
            }
        };
        self.updated_at = now;
        self.attempts.push(ResolutionAttempt {
            attempted_at: now,
            queries_executed,
            new_sessions_found: supporting.difference(&before).count(),
            new_confidence: self.confidence,
            outcome,
        });
    }

    /// Source IDs, not query hits or message counts, are independent trials.
    /// A source found in a non-positive query needs review and cannot also
    /// increase automatic acceptance confidence.
    #[must_use]
    pub fn supporting_sessions(&self) -> std::collections::BTreeSet<String> {
        let Some(assessment) = &self.assessment else {
            return std::collections::BTreeSet::new();
        };
        let original: std::collections::HashSet<_> = self
            .pattern_candidate
            .evidence
            .iter()
            .map(|reference| reference.session_id.as_str())
            .chain(
                self.source_instance
                    .iter()
                    .map(|source| source.session_id.as_str()),
            )
            .collect();
        let challenged: std::collections::HashSet<_> = assessment
            .observations
            .iter()
            .filter(|observation| observation.query_type != QueryType::Positive)
            .map(|observation| observation.session_id.as_str())
            .collect();
        let unavailable_hashes: std::collections::HashSet<_> = assessment
            .observations
            .iter()
            .filter(|observation| {
                observation.query_type != QueryType::Positive
                    || original.contains(observation.session_id.as_str())
                    || original.contains(observation.source_path.as_str())
            })
            .map(|observation| observation.source_hash.as_str())
            .collect();
        let mut seen_paths = std::collections::HashSet::new();
        let mut seen_hashes = std::collections::HashSet::new();
        assessment
            .observations
            .iter()
            .filter(|observation| {
                observation.query_type == QueryType::Positive
                    && !original.contains(observation.session_id.as_str())
                    && !original.contains(observation.source_path.as_str())
                    && !challenged.contains(observation.session_id.as_str())
                    && !unavailable_hashes.contains(observation.source_hash.as_str())
                    && seen_paths.insert(observation.source_path.as_str())
                    && seen_hashes.insert(observation.source_hash.as_str())
            })
            .map(|observation| observation.session_id.clone())
            .collect()
    }

    /// Compute the effective $\text{Beta}(\alpha, \beta)$ prior parameters from the current
    /// confidence and accumulated evidence count.
    #[must_use]
    pub fn prior_beta_params(&self) -> (f32, f32) {
        let p = self.confidence.clamp(0.05, 0.95);
        let prior_strength = (self.pattern_candidate.evidence.len() as f32 + 2.0).max(2.0);
        let alpha = (p * prior_strength).max(0.5);
        let beta = ((1.0 - p) * prior_strength).max(0.5);
        (alpha, beta)
    }

    /// Compute the Expected Information Gain (EIG, in bits) of running one additional
    /// targeted query for this uncertainty item, weighted by proximity to the decision threshold.
    #[must_use]
    pub fn expected_information_gain(&self) -> f32 {
        let (alpha, beta) = self.prior_beta_params();
        let total = alpha + beta;
        let p = alpha / total;
        let h_prior = binary_entropy(p);

        // Posterior mean if next observation is positive vs negative
        let p_pos = (alpha + 1.0) / (total + 1.0);
        let p_neg = alpha / (total + 1.0);

        let expected_h_post = p.mul_add(binary_entropy(p_pos), (1.0 - p) * binary_entropy(p_neg));
        let raw_eig = (h_prior - expected_h_post).max(0.0);

        // Weight by decision boundary proximity so items near `self.threshold` are prioritized
        let dist_sq = (p - self.threshold).powi(2);
        let boundary_weight = 1.0 / (1.0 + 4.0 * dist_sq);
        raw_eig * boundary_weight
    }
}

impl DefaultResolver {
    fn estimate_new_confidence(&self, uncertainty: &UncertaintyItem, new_sessions: usize) -> f32 {
        if new_sessions == 0 {
            return uncertainty.confidence;
        }
        // Bayesian Beta-Bernoulli posterior mean update with diminishing returns
        let (alpha, beta) = uncertainty.prior_beta_params();
        let k = new_sessions as f32;
        let posterior_mean = (alpha + k) / (alpha + beta + k);

        posterior_mean.max(uncertainty.confidence).min(1.0)
    }
}

// =============================================================================
// UNCERTAINTY QUEUE
// =============================================================================

/// Configuration for uncertainty queue behavior
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UncertaintyConfig {
    /// Minimum confidence to skip queue
    pub min_confidence: f32,

    /// Maximum items to hold before forcing resolution
    pub max_queue_size: usize,

    /// Number of queries to generate per uncertainty (min, max)
    pub queries_per_uncertainty: (u32, u32),

    /// How long before expiry (seconds)
    pub expiry_seconds: u64,

    /// Auto-resolve if possible
    pub auto_resolve: bool,
}

impl Default for UncertaintyConfig {
    fn default() -> Self {
        Self {
            min_confidence: 0.7,
            max_queue_size: 100,
            queries_per_uncertainty: (3, 7),
            expiry_seconds: 30 * 24 * 60 * 60, // 30 days
            auto_resolve: true,
        }
    }
}

impl UncertaintyConfig {
    #[must_use]
    pub const fn queries_range(&self) -> RangeInclusive<u32> {
        self.queries_per_uncertainty.0..=self.queries_per_uncertainty.1
    }

    #[must_use]
    pub const fn expiry_duration(&self) -> Duration {
        Duration::from_secs(self.expiry_seconds)
    }
}

/// Statistics about the uncertainty queue
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueStats {
    pub total_queued: u64,
    pub total_resolved: u64,
    pub total_rejected: u64,
    pub total_expired: u64,
    pub average_resolution_time_secs: f64,
    pub average_queries_needed: f32,
}

/// Cloned handles share pending items, statistics and the query generator.
#[derive(Clone)]
pub struct UncertaintyQueue {
    /// All items in the queue
    items: Arc<RwLock<VecDeque<UncertaintyItem>>>,

    /// Configuration
    config: UncertaintyConfig,

    /// Statistics
    stats: Arc<RwLock<QueueStats>>,

    /// Query generator
    query_generator: Arc<dyn QueryGenerator>,
}

impl UncertaintyQueue {
    /// Create a new uncertainty queue with the given configuration
    #[must_use]
    pub fn new(config: UncertaintyConfig) -> Self {
        Self {
            items: Arc::new(RwLock::new(VecDeque::new())),
            config,
            stats: Arc::new(RwLock::new(QueueStats::default())),
            query_generator: Arc::new(DefaultQueryGenerator::default()),
        }
    }

    /// Create with default configuration
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(UncertaintyConfig::default())
    }

    /// Set a custom query generator
    #[must_use]
    pub fn with_query_generator(mut self, generator: Box<dyn QueryGenerator>) -> Self {
        self.query_generator = generator.into();
        self
    }

    /// Get the current configuration
    #[must_use]
    pub const fn config(&self) -> &UncertaintyConfig {
        &self.config
    }

    /// Get the current queue length
    #[must_use]
    pub fn len(&self) -> usize {
        self.items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Check if queue is empty
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Add new uncertainty to queue
    #[must_use]
    pub fn enqueue(&self, mut item: UncertaintyItem) -> UncertaintyId {
        let id = item.id.clone();

        // Generate queries if not already present
        if item.suggested_queries.is_empty() {
            let max_queries = *self.config.queries_range().end() as usize;
            item.suggested_queries = self.query_generator.generate_queries(&item, max_queries);
        }

        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.push_back(item);

        // Update stats
        let mut stats = self
            .stats
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        stats.total_queued += 1;

        // Check if we need to force resolution
        if items.len() > self.config.max_queue_size {
            // Mark oldest items as needing human intervention
            if let Some(oldest) = items.front_mut() {
                if matches!(oldest.status, UncertaintyStatus::Pending) {
                    oldest.status = UncertaintyStatus::NeedsHuman {
                        reason: "Queue size limit reached".into(),
                        escalated_at: Utc::now(),
                    };
                }
            }
        }

        id
    }

    /// Get next item to process (FIFO)
    #[must_use]
    pub fn next(&self) -> Option<UncertaintyItem> {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items
            .iter()
            .find(|item| matches!(item.status, UncertaintyStatus::Pending))
            .cloned()
    }

    /// Return pending uncertainty items prioritized by Expected Information Gain (EIG) descending.
    #[must_use]
    pub fn prioritized_by_eig(&self) -> Vec<UncertaintyItem> {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut pending: Vec<UncertaintyItem> = items
            .iter()
            .filter(|item| matches!(item.status, UncertaintyStatus::Pending))
            .cloned()
            .collect();
        pending.sort_by(|a, b| {
            b.expected_information_gain()
                .partial_cmp(&a.expected_information_gain())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        pending
    }

    /// Get item by ID
    #[must_use]
    pub fn get(&self, id: &str) -> Option<UncertaintyItem> {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.iter().find(|item| item.id == id).cloned()
    }

    /// Update an item in the queue
    #[must_use]
    pub fn update(&self, updated: UncertaintyItem) -> bool {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = items.iter_mut().find(|item| item.id == updated.id) {
            *item = updated;
            return true;
        }
        false
    }

    /// Mark item as resolved
    pub fn mark_resolved(&self, id: &str, resolution: Resolution, new_confidence: f32) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = items.iter_mut().find(|item| item.id == id) {
            item.status = UncertaintyStatus::Resolved {
                new_confidence,
                resolution,
                resolved_at: Utc::now(),
            };
            item.updated_at = Utc::now();
            item.confidence = new_confidence;

            // Update stats
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stats.total_resolved += 1;
            let resolution_time = (item.updated_at - item.created_at).num_seconds() as f64;
            let total_resolved = stats.total_resolved as f64;
            stats.average_resolution_time_secs =
                stats.average_resolution_time_secs * (total_resolved - 1.0) / total_resolved
                    + resolution_time / total_resolved;
        }
    }

    /// Mark item as rejected
    pub fn mark_rejected(&self, id: &str, reason: &str) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = items.iter_mut().find(|item| item.id == id) {
            item.status = UncertaintyStatus::Rejected {
                reason: reason.to_string(),
                rejected_at: Utc::now(),
            };
            item.updated_at = Utc::now();

            // Update stats
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stats.total_rejected += 1;
        }
    }

    /// Prune expired items
    #[must_use]
    pub fn prune_expired(&self) -> Vec<UncertaintyItem> {
        let expiry = self.config.expiry_duration();
        let now = Utc::now();
        let mut expired = Vec::new();

        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Find and mark expired items
        for item in items.iter_mut() {
            if matches!(
                item.status,
                UncertaintyStatus::Pending | UncertaintyStatus::InProgress { .. }
            ) {
                let age = now.signed_duration_since(item.created_at);
                if age.to_std().unwrap_or(Duration::ZERO) > expiry {
                    item.status = UncertaintyStatus::Expired { expired_at: now };
                    item.updated_at = now;
                    expired.push(item.clone());
                }
            }
        }

        // Update stats
        if !expired.is_empty() {
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stats.total_expired += expired.len() as u64;
        }

        expired
    }

    /// Get queue statistics
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        self.stats
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// List all items with optional status filter
    #[must_use]
    pub fn list(&self, status_filter: Option<&str>) -> Vec<UncertaintyItem> {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        items
            .iter()
            .filter(|item| {
                if let Some(filter) = status_filter {
                    match (&item.status, filter) {
                        (UncertaintyStatus::Pending, "pending") => true,
                        (UncertaintyStatus::InProgress { .. }, "in_progress") => true,
                        (UncertaintyStatus::Resolved { .. }, "resolved") => true,
                        (UncertaintyStatus::Rejected { .. }, "rejected") => true,
                        (UncertaintyStatus::NeedsHuman { .. }, "needs_human") => true,
                        (UncertaintyStatus::Expired { .. }, "expired") => true,
                        _ => false,
                    }
                } else {
                    true
                }
            })
            .cloned()
            .collect()
    }

    /// Get counts by status
    #[must_use]
    pub fn counts(&self) -> UncertaintyCounts {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut counts = UncertaintyCounts::default();

        for item in items.iter() {
            match &item.status {
                UncertaintyStatus::Pending => counts.pending += 1,
                UncertaintyStatus::InProgress { .. } => counts.in_progress += 1,
                UncertaintyStatus::Resolved { .. } => counts.resolved += 1,
                UncertaintyStatus::Rejected { .. } => counts.rejected += 1,
                UncertaintyStatus::NeedsHuman { .. } => counts.needs_human += 1,
                UncertaintyStatus::Expired { .. } => counts.expired += 1,
            }
        }

        counts
    }
}

/// Counts of uncertainties by status
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UncertaintyCounts {
    pub pending: usize,
    pub in_progress: usize,
    pub resolved: usize,
    pub rejected: usize,
    pub needs_human: usize,
    pub expired: usize,
}

impl UncertaintyCounts {
    #[must_use]
    pub const fn total(&self) -> usize {
        self.pending
            + self.in_progress
            + self.resolved
            + self.rejected
            + self.needs_human
            + self.expired
    }

    #[must_use]
    pub const fn active(&self) -> usize {
        self.pending + self.in_progress
    }
}

// =============================================================================
// INTEGRATION WITH TRANSFORMATION
// =============================================================================

impl UncertaintyQueueSink for UncertaintyQueue {
    fn queue_uncertain(
        &self,
        instance: &SpecificInstance,
        validation: &GeneralizationValidation,
        cluster: &InstanceCluster,
        critique: Option<&RefinementCritique>,
    ) -> Result<String> {
        // Determine reason for uncertainty
        let reason = self.determine_uncertainty_reason(validation, critique);

        // Preserve the proposed guidance, rather than turning context labels
        // into instructions or inventing an executable command.
        let mut pattern = self.create_pattern_from_cluster(instance, cluster);
        pattern.confidence = validation.confidence;

        // Create source instance info
        let source_info = SourceInstanceInfo {
            session_id: instance.source.session_id.clone(),
            description: crate::security::secret_scanner::redact_secrets(
                instance.context.description.as_deref().unwrap_or_default(),
            ),
            // Context tags do not establish which tools were actually used.
            tool_signatures: Vec::new(),
        };

        // Derive common file types from cluster instances
        let common_file_types: Vec<String> = cluster
            .instances
            .iter()
            .filter_map(|ci| ci.instance.context.file_type.clone())
            .take(5)
            .collect();

        // Create cluster summary
        let cluster_summary = ClusterSummary {
            cluster_id: cluster.id.clone(),
            instance_count: cluster.instances.len(),
            common_tools: Vec::new(),
            common_file_types,
        };

        // Build the uncertainty item
        let item_id = Uuid::new_v4().to_string();
        let item = UncertaintyItem {
            id: item_id.clone(),
            pattern_candidate: pattern,
            reason,
            confidence: validation.confidence,
            threshold: self.config.min_confidence,
            suggested_queries: Vec::new(), // Will be generated on enqueue
            status: UncertaintyStatus::Pending,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            attempts: Vec::new(),
            critique: critique.cloned(),
            source_instance: Some(source_info),
            cluster_info: Some(cluster_summary),
            assessment: None,
            publication: None,
        };

        let _ = self.enqueue(item);
        Ok(item_id)
    }
}

impl UncertaintyQueue {
    fn determine_uncertainty_reason(
        &self,
        validation: &GeneralizationValidation,
        critique: Option<&RefinementCritique>,
    ) -> UncertaintyReason {
        // Check for LLM critique first
        if let Some(c) = critique {
            if c.flags_overgeneralization {
                return UncertaintyReason::OvergeneralizationFlagged {
                    critique_summary: c.summary.clone(),
                };
            }
        }

        // Check validation metrics
        if validation.coverage < 0.3 {
            return UncertaintyReason::InsufficientInstances {
                have: (validation.coverage * 10.0) as u32,
                need: 5,
                variance: 1.0 - validation.coherence,
            };
        }

        if validation.coherence < 0.4 {
            return UncertaintyReason::HighVariance {
                variance_score: 1.0 - validation.coherence,
                conflicting_aspects: vec![],
            };
        }

        if !validation.counterexamples.is_empty() {
            let ce = &validation.counterexamples[0];
            return UncertaintyReason::CounterExampleFound {
                counter_example: ce.instance_id.clone(),
                contradiction: ce
                    .suggests_refinement
                    .clone()
                    .unwrap_or_else(|| "Pattern contradiction found".into()),
            };
        }

        if validation.specificity < 0.3 {
            return UncertaintyReason::AmbiguousScope {
                possible_scopes: vec![],
            };
        }

        // Default to insufficient instances
        UncertaintyReason::InsufficientInstances {
            have: 2,
            need: 5,
            variance: 0.5,
        }
    }

    fn create_pattern_from_cluster(
        &self,
        instance: &SpecificInstance,
        cluster: &InstanceCluster,
    ) -> ExtractedPattern {
        use super::mining::{EvidenceRef, PatternType, WorkflowStep};
        use crate::security::secret_scanner::redact_secrets;
        use sha2::{Digest, Sha256};

        let content = redact_secrets(&instance.content);
        let steps = vec![WorkflowStep {
            order: 1,
            action: content.clone(),
            description: "Proposed guidance awaiting review".into(),
            optional: false,
            conditions: Vec::new(),
        }];

        // Retain real source positions, including the original instance when it
        // is not a member of the corroborating cluster. Counterexamples are not
        // supporting evidence and remain in the validation/critique diagnostics.
        let mut seen = std::collections::HashSet::new();
        let evidence: Vec<EvidenceRef> = std::iter::once((instance, 1.0))
            .chain(cluster.instances.iter().map(|inst| {
                let similarity =
                    if inst.distance_to_centroid.is_finite() && inst.distance_to_centroid >= 0.0 {
                        1.0 / (1.0 + inst.distance_to_centroid)
                    } else {
                        0.0
                    };
                (&inst.instance, similarity)
            }))
            .filter(|(instance, _)| !instance.is_counter_example)
            .filter(|(instance, _)| {
                seen.insert((
                    instance.source.session_id.clone(),
                    instance.source.message_indices.clone(),
                ))
            })
            .map(|(instance, similarity)| {
                let snippet = redact_secrets(&instance.content)
                    .chars()
                    .take(500)
                    .collect::<String>();
                EvidenceRef {
                    session_id: instance.source.session_id.clone(),
                    message_indices: instance.source.message_indices.clone(),
                    relevance: similarity,
                    snippet: Some(snippet),
                }
            })
            .collect();

        // Derive file types from instances
        let file_types: Vec<String> = cluster
            .instances
            .iter()
            .filter_map(|i| i.instance.context.file_type.clone())
            .collect();

        let description = Some(content.chars().take(200).collect());
        let identity = format!(
            "{}\0{}\0{:?}",
            content, instance.source.session_id, instance.source.message_indices
        );
        let frequency = evidence
            .iter()
            .map(|reference| &reference.session_id)
            .collect::<std::collections::HashSet<_>>()
            .len();

        ExtractedPattern {
            id: format!(
                "uncertain-{}",
                hex::encode(Sha256::digest(identity.as_bytes()))
            ),
            pattern_type: PatternType::WorkflowPattern {
                steps,
                triggers: cluster
                    .context_conditions
                    .iter()
                    .map(|condition| redact_secrets(condition))
                    .collect(),
                outcomes: vec![], // Derived outcomes not available
            },
            evidence,
            confidence: 0.0, // Will be set from validation
            frequency,
            tags: file_types,
            description,
            taint_label: if crate::security::contains_injection_patterns(&instance.content) {
                Some(super::mining::TaintLabel::RequiresReview)
            } else if content != instance.content {
                Some(super::mining::TaintLabel::Redacted)
            } else {
                None
            },
        }
    }
}

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_pattern() -> ExtractedPattern {
        use super::super::mining::PatternType;

        ExtractedPattern {
            id: "test-pattern".to_string(),
            pattern_type: PatternType::CommandPattern {
                commands: vec!["git commit".to_string()],
                frequency: 5,
                contexts: vec!["version control".to_string()],
            },
            evidence: vec![],
            confidence: 0.5,
            frequency: 5,
            tags: vec!["git".to_string(), "workflow".to_string()],
            description: Some("Git commit pattern".to_string()),
            taint_label: None,
        }
    }

    fn make_test_item() -> UncertaintyItem {
        UncertaintyItem {
            id: Uuid::new_v4().to_string(),
            pattern_candidate: make_test_pattern(),
            reason: UncertaintyReason::InsufficientInstances {
                have: 2,
                need: 5,
                variance: 0.3,
            },
            confidence: 0.4,
            threshold: 0.7,
            suggested_queries: vec![],
            status: UncertaintyStatus::Pending,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            attempts: vec![],
            critique: None,
            source_instance: None,
            cluster_info: None,
            assessment: None,
            publication: None,
        }
    }

    fn observation(id: &str, kind: QueryType) -> EvidenceObservation {
        use sha2::{Digest, Sha256};
        EvidenceObservation {
            query_type: kind,
            session_id: id.to_string(),
            source_path: format!("/sessions/{id}.jsonl"),
            source_hash: hex::encode(Sha256::digest(id.as_bytes())),
            evidence: vec![super::super::mining::EvidenceRef {
                session_id: id.to_string(),
                message_indices: vec![3, 4],
                relevance: 0.8,
                snippet: Some("git commit".into()),
            }],
        }
    }

    #[test]
    fn verified_evidence_replay_does_not_inflate_confidence() {
        let mut item = make_test_item();
        let observations: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|id| observation(id, QueryType::Positive))
            .collect();
        item.incorporate_evidence(observations.clone(), vec!["first".into()], 0.7);
        assert!(matches!(item.status, UncertaintyStatus::Resolved { .. }));
        let confidence = item.confidence;
        item.incorporate_evidence(observations, vec!["repeat".into()], 0.7);
        assert_eq!(item.confidence, confidence);
        assert_eq!(item.supporting_sessions().len(), 3);
        assert_eq!(item.attempts.last().unwrap().new_sessions_found, 0);
        assert_eq!(item.assessment.as_ref().unwrap().observations.len(), 3);
        assert_eq!(
            item.pattern_candidate.confidence, 0.5,
            "original candidate is retained"
        );
    }

    #[test]
    fn boundary_and_negative_sources_never_count_as_positive_support() {
        let mut item = make_test_item();
        let prior = item.confidence;
        item.incorporate_evidence(
            vec![
                observation("a", QueryType::Positive),
                observation("a", QueryType::Negative),
                observation("b", QueryType::Positive),
                observation("b", QueryType::Boundary),
            ],
            vec!["mixed".into()],
            0.0,
        );
        assert!(matches!(item.status, UncertaintyStatus::NeedsHuman { .. }));
        assert!(item.supporting_sessions().is_empty());
        assert_eq!(item.confidence, prior);
        assert_eq!(item.assessment.as_ref().unwrap().observations.len(), 4);
        assert!(
            !matches!(item.status, UncertaintyStatus::Rejected { .. }),
            "a negative-query match is not proof of failure"
        );
    }

    #[test]
    fn copied_source_exports_are_one_observation() {
        let mut item = make_test_item();
        let first = observation("a", QueryType::Positive);
        let mut copy = observation("copied-a", QueryType::Positive);
        copy.source_hash.clone_from(&first.source_hash);
        item.incorporate_evidence(vec![first, copy], Vec::new(), 0.7);
        assert_eq!(item.supporting_sessions().len(), 1);
        assert!(matches!(item.status, UncertaintyStatus::Pending));
    }

    #[test]
    fn transformed_deferred_guidance_preserves_source_positions() {
        use super::super::transformation::{ClusteredInstance, InstanceContext, InstanceSource};
        let source = SpecificInstance {
            id: "source-instance".into(),
            content: "Validate package provenance before publishing.".into(),
            context: InstanceContext {
                file_type: Some("rust".into()),
                project_type: None,
                tags: Vec::new(),
                description: None,
            },
            source: InstanceSource {
                session_id: "origin".into(),
                message_indices: vec![7, 9],
                observed_at: None,
            },
            is_counter_example: false,
        };
        let mut corroborating = source.clone();
        corroborating.id = "corroborating".into();
        corroborating.source.session_id = "second".into();
        corroborating.source.message_indices = vec![12];
        let mut negative = source.clone();
        negative.source.session_id = "counterexample".into();
        negative.is_counter_example = true;
        let cluster = InstanceCluster {
            id: "cluster".into(),
            context_conditions: vec!["Rust workspace".into()],
            centroid: None,
            coherence: 0.4,
            instances: vec![
                ClusteredInstance {
                    instance: corroborating,
                    distance_to_centroid: 0.2,
                    embedding: Vec::new(),
                },
                ClusteredInstance {
                    instance: negative,
                    distance_to_centroid: 0.1,
                    embedding: Vec::new(),
                },
            ],
        };
        let queue = UncertaintyQueue::with_defaults();
        let pattern = queue.create_pattern_from_cluster(&source, &cluster);
        let super::super::mining::PatternType::WorkflowPattern {
            steps, triggers, ..
        } = &pattern.pattern_type
        else {
            panic!("deferred prose must remain workflow guidance");
        };
        assert_eq!(steps[0].action, source.content);
        assert_eq!(triggers, &["Rust workspace"]);
        assert_eq!(pattern.evidence[0].message_indices, vec![7, 9]);
        assert_eq!(pattern.evidence[1].message_indices, vec![12]);
        assert_eq!(pattern.evidence.len(), 2);
        assert_eq!(
            pattern.id,
            queue.create_pattern_from_cluster(&source, &cluster).id
        );
    }

    #[test]
    fn refinement_sink_and_reader_share_the_same_queue() {
        let reader = UncertaintyQueue::with_defaults();
        let sink = reader.clone();
        let id = sink.enqueue(make_test_item());
        assert!(reader.get(&id).is_some());
        assert_eq!(reader.list(None).len(), 1);
        assert_eq!(reader.stats().total_queued, 1);
    }

    #[test]
    fn test_queue_enqueue_and_get() {
        let queue = UncertaintyQueue::with_defaults();
        let item = make_test_item();
        let id = item.id.clone();

        let returned_id = queue.enqueue(item);
        assert_eq!(returned_id, id);
        assert_eq!(queue.len(), 1);

        let retrieved = queue.get(&id).unwrap();
        assert_eq!(retrieved.id, id);
    }

    #[test]
    fn test_queue_next_returns_pending() {
        let queue = UncertaintyQueue::with_defaults();

        let item1 = make_test_item();
        let item2 = make_test_item();

        let _ = queue.enqueue(item1.clone());
        let _ = queue.enqueue(item2.clone());

        let next = queue.next().unwrap();
        assert_eq!(next.id, item1.id);
    }

    #[test]
    fn test_queue_mark_resolved() {
        let queue = UncertaintyQueue::with_defaults();
        let item = make_test_item();
        let id = item.id.clone();

        let _ = queue.enqueue(item);
        queue.mark_resolved(
            &id,
            Resolution::EvidenceGathered {
                new_sessions: vec!["session1".to_string()],
            },
            0.85,
        );

        let retrieved = queue.get(&id).unwrap();
        assert!(matches!(
            retrieved.status,
            UncertaintyStatus::Resolved { .. }
        ));
        assert_eq!(retrieved.confidence, 0.85);
    }

    #[test]
    fn test_queue_mark_rejected() {
        let queue = UncertaintyQueue::with_defaults();
        let item = make_test_item();
        let id = item.id.clone();

        let _ = queue.enqueue(item);
        queue.mark_rejected(&id, "Pattern too vague");

        let retrieved = queue.get(&id).unwrap();
        assert!(matches!(
            retrieved.status,
            UncertaintyStatus::Rejected { .. }
        ));
    }

    #[test]
    fn test_queue_counts() {
        let queue = UncertaintyQueue::with_defaults();

        let _ = queue.enqueue(make_test_item());
        let _ = queue.enqueue(make_test_item());

        let counts = queue.counts();
        assert_eq!(counts.pending, 2);
        assert_eq!(counts.active(), 2);
    }

    #[test]
    fn test_queue_list_with_filter() {
        let queue = UncertaintyQueue::with_defaults();

        let item1 = make_test_item();
        let id1 = item1.id.clone();
        let _ = queue.enqueue(item1);

        let item2 = make_test_item();
        let _ = queue.enqueue(item2);

        queue.mark_rejected(&id1, "test");

        let pending = queue.list(Some("pending"));
        assert_eq!(pending.len(), 1);

        let rejected = queue.list(Some("rejected"));
        assert_eq!(rejected.len(), 1);
    }

    #[test]
    fn test_query_generator_generates_queries() {
        let generator = DefaultQueryGenerator::default();
        let item = make_test_item();

        let queries = generator.generate_queries(&item, 5);
        assert!(!queries.is_empty());
        assert!(queries.len() <= 5);

        // Check query types are diverse
        let types: std::collections::HashSet<_> = queries.iter().map(|q| q.query_type).collect();
        assert!(types.len() >= 2);
    }

    #[test]
    fn test_query_generator_positive_queries() {
        let generator = DefaultQueryGenerator::default();
        let pattern = make_test_pattern();

        let queries = generator.generate_positive_queries(&pattern, 2);
        assert!(!queries.is_empty());

        for q in &queries {
            assert_eq!(q.query_type, QueryType::Positive);
            assert!(!q.executed);
        }
    }

    #[test]
    fn generated_queries_search_real_pattern_text_with_distinct_intent() {
        let generator = DefaultQueryGenerator::default();
        let mut pattern = make_test_pattern();
        pattern.pattern_type = super::super::mining::PatternType::CommandPattern {
            commands: vec!["cargo test --all-features".into()],
            frequency: 1,
            contexts: vec!["unobserved-context-label".into()],
        };
        let positive = generator.generate_positive_queries(&pattern, 2);
        let negative = generator.generate_negative_queries(&pattern, 2);
        let boundary = generator.generate_boundary_queries(&pattern, 2);
        assert_eq!(
            positive[0].cass_query.as_deref(),
            Some("\"cargo test all features\"")
        );
        assert!(
            negative[0]
                .cass_query
                .as_deref()
                .unwrap()
                .contains("\"failed\"")
        );
        assert!(
            boundary[0]
                .cass_query
                .as_deref()
                .unwrap()
                .contains("\"edge case\"")
        );
        for query in positive.iter().chain(&negative).chain(&boundary) {
            let query = query.cass_query.as_deref().unwrap();
            assert!(query.contains("\"cargo test all features\""));
            assert!(!query.contains(':'));
            assert!(!query.contains("unobserved-context-label"));
        }
    }

    #[test]
    fn legacy_generated_query_upgrade_preserves_history_and_custom_queries() {
        let mut item = make_test_item();
        let mut old = DefaultQueryGenerator::default()
            .generate_positive_queries(&item.pattern_candidate, 1)
            .remove(0);
        old.id = "old-positive".into();
        old.query =
            "Show sessions where I successfully applied Git commit pattern techniques".into();
        old.cass_query = Some("topic:git workflow AND outcome:success".into());
        old.expected_evidence = "More positive examples supporting the pattern".into();
        old.executed = true;
        old.results = Some(QueryResults {
            executed_at: Utc::now(),
            sessions_found: 1,
            session_ids: vec!["historical-hit".into()],
            relevance_scores: vec![0.8],
            execution_time_ms: 3,
        });
        let results = serde_json::to_value(&old.results).unwrap();
        let mut custom = old.clone();
        custom.id = "authored-query".into();
        custom.query = "An explicitly authored query with similar field text".into();
        item.suggested_queries = vec![old, custom.clone()];
        upgrade_legacy_queries(&mut item).unwrap();
        assert_eq!(item.suggested_queries.len(), 3);
        assert_eq!(
            item.suggested_queries[0].cass_query.as_deref(),
            Some("topic:git workflow AND outcome:success")
        );
        assert_eq!(
            serde_json::to_value(&item.suggested_queries[0].results).unwrap(),
            results
        );
        assert!(item.suggested_queries[0].executed);
        assert_eq!(
            item.suggested_queries[0].superseded_by.as_ref(),
            Some(&item.suggested_queries[2].id)
        );
        assert_eq!(
            item.suggested_queries[2].cass_query.as_deref(),
            Some("\"git commit\"")
        );
        assert!(!item.suggested_queries[2].executed);
        assert_eq!(
            serde_json::to_value(&item.suggested_queries[1]).unwrap(),
            serde_json::to_value(custom).unwrap()
        );
        upgrade_legacy_queries(&mut item).unwrap();
        assert_eq!(item.suggested_queries.len(), 3, "migration is idempotent");
    }

    #[test]
    fn test_query_generator_negative_queries() {
        let generator = DefaultQueryGenerator::default();
        let pattern = make_test_pattern();

        let queries = generator.generate_negative_queries(&pattern, 2);
        assert!(!queries.is_empty());

        for q in &queries {
            assert_eq!(q.query_type, QueryType::Negative);
        }
    }

    #[test]
    fn test_query_generator_boundary_queries() {
        let generator = DefaultQueryGenerator::default();
        let pattern = make_test_pattern();

        let queries = generator.generate_boundary_queries(&pattern, 2);
        assert!(!queries.is_empty());

        for q in &queries {
            assert_eq!(q.query_type, QueryType::Boundary);
        }
    }

    #[test]
    fn test_resolver_can_auto_resolve() {
        let resolver = DefaultResolver::default();
        let mut item = make_test_item();

        // Add some queries
        item.suggested_queries = vec![SuggestedQuery {
            id: "q1".to_string(),
            query_type: QueryType::Positive,
            query: "test".to_string(),
            cass_query: None,
            expected_evidence: "test".to_string(),
            priority: 1,
            executed: false,
            results: None,
            superseded_by: None,
        }];
        assert!(resolver.can_auto_resolve(&item));

        // Mark query as executed
        item.suggested_queries[0].executed = true;
        assert!(!resolver.can_auto_resolve(&item));
    }

    #[test]
    fn test_resolver_attempt_resolution_success() {
        let resolver = DefaultResolver::new(0.7, 5);
        let mut item = make_test_item();
        item.confidence = 0.65;

        // Many new sessions should push it over threshold
        let new_sessions: Vec<SessionId> = (0..5).map(|i| format!("session-{}", i)).collect();

        let result = resolver.attempt_resolution(&mut item, &new_sessions);

        assert!(matches!(result, ResolutionResult::Resolved(_)));
        let attempt = item.attempts.last().unwrap();
        assert_eq!(item.confidence, attempt.new_confidence);
        assert!(item.confidence >= item.threshold);
    }

    #[test]
    fn resolver_honors_the_saved_threshold_and_requires_fresh_support() {
        let resolver = DefaultResolver::new(0.6, 5);
        let mut item = make_test_item();
        item.threshold = 0.9;
        assert!(matches!(
            resolver.attempt_resolution(&mut item, &["one".into(), "two".into()]),
            ResolutionResult::Escalate { .. }
        ));
        item.confidence = 0.95;
        assert!(matches!(
            resolver.attempt_resolution(&mut item, &[]),
            ResolutionResult::Escalate { .. }
        ));
    }

    #[test]
    fn test_resolver_escalate_on_max_attempts() {
        let resolver = DefaultResolver::new(0.9, 2);
        let mut item = make_test_item();
        item.confidence = 0.3;

        // First attempt
        let _ = resolver.attempt_resolution(&mut item, &[]);

        // Second attempt
        let _ = resolver.attempt_resolution(&mut item, &[]);

        // Third attempt should escalate
        let result = resolver.attempt_resolution(&mut item, &[]);

        assert!(matches!(result, ResolutionResult::Escalate { .. }));
    }

    #[test]
    fn test_uncertainty_reason_serialization() {
        let reason = UncertaintyReason::InsufficientInstances {
            have: 2,
            need: 5,
            variance: 0.3,
        };

        let json = serde_json::to_string(&reason).unwrap();
        let parsed: UncertaintyReason = serde_json::from_str(&json).unwrap();

        match parsed {
            UncertaintyReason::InsufficientInstances { have, need, .. } => {
                assert_eq!(have, 2);
                assert_eq!(need, 5);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_uncertainty_status_serialization() {
        let status = UncertaintyStatus::InProgress {
            started_at: Utc::now(),
            queries_completed: 3,
        };

        let json = serde_json::to_string(&status).unwrap();
        let parsed: UncertaintyStatus = serde_json::from_str(&json).unwrap();

        assert!(matches!(
            parsed,
            UncertaintyStatus::InProgress {
                queries_completed: 3,
                ..
            }
        ));
    }

    #[test]
    fn test_query_type_description() {
        assert_eq!(
            QueryType::Positive.description(),
            "Find positive examples supporting the pattern"
        );
        assert_eq!(
            QueryType::Negative.description(),
            "Find counter-examples or failures"
        );
        assert_eq!(
            QueryType::Boundary.description(),
            "Find edge cases at pattern boundaries"
        );
    }

    #[test]
    fn test_uncertainty_config_default() {
        let config = UncertaintyConfig::default();
        assert_eq!(config.min_confidence, 0.7);
        assert_eq!(config.max_queue_size, 100);
        assert_eq!(config.queries_per_uncertainty, (3, 7));
    }

    #[test]
    fn test_queue_stats() {
        let queue = UncertaintyQueue::with_defaults();

        let item = make_test_item();
        let id = item.id.clone();
        let _ = queue.enqueue(item);

        queue.mark_resolved(
            &id,
            Resolution::EvidenceGathered {
                new_sessions: vec![],
            },
            0.8,
        );

        let stats = queue.stats();
        assert_eq!(stats.total_queued, 1);
        assert_eq!(stats.total_resolved, 1);
    }

    #[test]
    fn test_resolution_serialization() {
        let resolution = Resolution::EvidenceGathered {
            new_sessions: vec!["s1".to_string(), "s2".to_string()],
        };

        let json = serde_json::to_string(&resolution).unwrap();
        let parsed: Resolution = serde_json::from_str(&json).unwrap();

        match parsed {
            Resolution::EvidenceGathered { new_sessions } => {
                assert_eq!(new_sessions.len(), 2);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_scope_candidate_serialization() {
        let candidate = ScopeCandidate {
            scope: "rust files".to_string(),
            confidence: 0.8,
            evidence_count: 5,
        };

        let json = serde_json::to_string(&candidate).unwrap();
        assert!(json.contains("rust files"));

        let parsed: ScopeCandidate = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.scope, "rust files");
    }

    #[test]
    fn test_bayesian_eig_and_queue_prioritization() {
        let queue = UncertaintyQueue::with_defaults();

        let mut near_threshold = make_test_item();
        near_threshold.id = "near-threshold".to_string();
        near_threshold.confidence = 0.5;
        near_threshold.threshold = 0.55;

        let mut high_certainty = make_test_item();
        high_certainty.id = "high-certainty".to_string();
        high_certainty.confidence = 0.92;
        high_certainty.threshold = 0.55;

        assert!(
            near_threshold.expected_information_gain() > high_certainty.expected_information_gain(),
            "Uncertain item near threshold should have higher EIG than near-certain item"
        );

        let _ = queue.enqueue(high_certainty);
        let _ = queue.enqueue(near_threshold);

        let prioritized = queue.prioritized_by_eig();
        assert_eq!(prioritized.len(), 2);
        assert_eq!(prioritized[0].id, "near-threshold");
        assert_eq!(prioritized[1].id, "high-certainty");
    }
}
