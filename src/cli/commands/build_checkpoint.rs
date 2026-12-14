//! Durable inputs and intermediate results for autonomous CASS builds.
//!
//! The envelope is checksummed before deserialization. Schema and algorithm versions are
//! explicit because replaying an older partial build with new extraction rules is unsafe.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::publication::PublicationState;
use super::review::AutoModelReview;
use super::{BuildArgs, BuildPhase, CmBuildContext};
use crate::cass::mining::ExtractedPattern;
use crate::cass::{CassClient, Session, SessionMatch, SessionQuality};
use crate::core::recovery::Checkpoint;
use crate::error::{MsError, Result};

const SCHEMA_VERSION: u32 = 3;
const ALGORITHM_VERSION: &str = "cass-auto-v4";
const SNAPSHOT_KEY: &str = "auto_build_snapshot";
const CHECKSUM_KEY: &str = "auto_build_sha256";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BuildCandidate {
    pub matched: SessionMatch,
    pub mark: Option<String>,
    pub mark_reason: Option<String>,
    pub mark_topics: Vec<String>,
}

/// Patterns are extracted before the cached session is redacted. This retains the original
/// message taint classification without writing raw secrets to the default checkpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QualifiedSource {
    pub candidate_id: String,
    /// Legacy checkpoints may populate an empty cache, but cannot roll a
    /// processed path back to an older export.
    #[serde(default)]
    pub prior_fingerprint: Option<String>,
    pub session: Session,
    pub quality: SessionQuality,
    pub patterns: Vec<ExtractedPattern>,
    pub phase_summary: serde_json::Value,
}

/// Explicitly marked failures are evidence for pitfalls, never positive training inputs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CounterexampleSource {
    pub candidate_id: String,
    #[serde(default)]
    pub prior_fingerprint: Option<String>,
    pub session: Session,
}

/// Exact publication bytes make retrying an interrupted write independent of CASS and time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PreparedBuild {
    pub patterns_json: String,
    pub spec_json: String,
    pub markdown: String,
    pub evidence_json: String,
    pub manifest_json: String,
    pub antipattern_error: Option<String>,
    // Earlier prepared builds contain exact output bytes but never registered
    // them. Upgrade them to a frozen fresh publication before the first write.
    #[serde(default)]
    pub publication: Option<PublicationState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AutoBuildCheckpoint {
    pub schema_version: u32,
    /// Only builds started through the constrained MCP interface are eligible
    /// for remote replay. Older and CLI-authored checkpoints are CLI-only.
    #[serde(default)]
    pub mcp: bool,
    /// A topic queue owns this child's checkpoint until its result is durable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_parent: Option<String>,
    pub algorithm_version: String,
    /// New builds use exact source paths throughout extraction and evidence.
    /// Missing on older snapshots: replay must keep their recorded identities.
    #[serde(default)]
    pub source_path_ids: bool,
    pub session_id: String,
    pub phase: BuildPhase,
    pub phase_progress: f64,
    pub elapsed_ms: u64,
    pub options: BuildArgs,
    pub output_dir: PathBuf,
    pub cass_config: crate::config::CassConfig,
    pub cass_data_dir: Option<PathBuf>,
    pub since_cutoff: Option<chrono::DateTime<chrono::Utc>>,
    pub cm_context: Option<CmBuildContext>,
    pub cm_queries_used: Vec<String>,
    pub excluded_positive_sources: Vec<String>,
    /// Missing in older checkpoints. Once captured, subsequent discovery
    /// windows keep the same mark decisions and sanitized annotations.
    #[serde(default)]
    pub source_marks: Option<Vec<super::super::cross_project::SessionMarkRecord>>,
    /// Incremental candidates already found unchanged or excluded in this build.
    #[serde(default)]
    pub inactive_paths: std::collections::BTreeSet<String>,
    /// Earlier topic builds froze only their initial candidate list. Preserve
    /// that list when resuming a pre-pagination quality-filter checkpoint.
    #[serde(default)]
    pub topic_search_can_refill: bool,
    pub candidates: Vec<BuildCandidate>,
    pub quality_cursor: usize,
    pub sources: Vec<QualifiedSource>,
    pub counterexamples: Vec<CounterexampleSource>,
    pub skipped_sessions: Vec<(String, f32)>,
    pub extraction_cursor: usize,
    /// One validated receipt for every completed model request, including empty
    /// extractions. Its digest binds the response to a frozen source batch.
    #[serde(default)]
    pub model_extraction: Vec<crate::cass::model_extraction::ExtractionResult>,
    pub patterns: Vec<ExtractedPattern>,
    pub refinement_done: bool,
    pub refinement_note: Option<String>,
    /// Version two records decisions for every proposed publication block.
    /// Earlier versions must not claim complete model-review coverage.
    #[serde(default)]
    pub model_refinement_version: u32,
    #[serde(default)]
    pub refinement_critique: Option<crate::cass::RefinementCritique>,
    #[serde(default)]
    pub refinement_evidence: Vec<crate::cass::mining::EvidenceRef>,
    #[serde(default)]
    pub model_review: Option<AutoModelReview>,
    pub filtered_patterns: Vec<ExtractedPattern>,
    pub prepared: Option<PreparedBuild>,
    pub failure_reason: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Consumption {
    Advance(Vec<(String, String)>),
    AlreadyProcessed,
    Superseded,
}

impl AutoBuildCheckpoint {
    /// Compare every export with its pre-export cache entry under the
    /// publication lock. Never split frozen guidance or mutate its evidence.
    pub(super) fn plan_consumption(
        &self,
        started: bool,
        current: impl Fn(&str) -> Result<Option<String>>,
    ) -> Result<Consumption> {
        let incremental = self.options.scans_changed_sessions() && !started;
        let mut updates = Vec::new();
        let mut processed = false;
        let positive = self
            .sources
            .iter()
            .map(|s| (&s.session, &s.prior_fingerprint));
        let negative = self
            .counterexamples
            .iter()
            .map(|s| (&s.session, &s.prior_fingerprint));
        for (source, baseline) in positive.chain(negative) {
            let cached = current(&source.path)?;
            if cached.as_deref() == Some(source.content_hash.as_str()) {
                processed = true;
            } else if &cached == baseline {
                updates.push((source.path.clone(), source.content_hash.clone()));
            } else if incremental {
                return Ok(Consumption::Superseded);
            }
            // Explicit builds and interrupted publication must finish the
            // requested package, while leaving a concurrent revision intact.
        }
        if incremental && processed {
            return Ok(if updates.is_empty() {
                Consumption::AlreadyProcessed
            } else {
                Consumption::Superseded
            });
        }
        Ok(Consumption::Advance(updates))
    }

    pub fn new(
        session_id: String,
        mut options: BuildArgs,
        output_dir: PathBuf,
        cass_config: crate::config::CassConfig,
        cm_context: Option<CmBuildContext>,
    ) -> Result<Self> {
        options.cass_path = options
            .cass_path
            .as_deref()
            .map(super::resolve_cass_executable)
            .transpose()?;
        let since_cutoff = options
            .since
            .as_deref()
            .map(super::parse_since_cutoff)
            .transpose()?;
        let cass_data_dir = std::env::var_os("CASS_DATA_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .map(|path| absolute_path(&path))
            .transpose()?;
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            mcp: false,
            batch_parent: None,
            algorithm_version: ALGORITHM_VERSION.to_string(),
            source_path_ids: true,
            session_id,
            phase: BuildPhase::SearchSessions,
            phase_progress: 0.0,
            elapsed_ms: 0,
            options,
            output_dir,
            cass_config,
            cass_data_dir,
            since_cutoff,
            cm_context,
            cm_queries_used: Vec::new(),
            excluded_positive_sources: Vec::new(),
            source_marks: None,
            inactive_paths: Default::default(),
            topic_search_can_refill: false,
            candidates: Vec::new(),
            quality_cursor: 0,
            sources: Vec::new(),
            counterexamples: Vec::new(),
            skipped_sessions: Vec::new(),
            extraction_cursor: 0,
            model_extraction: Vec::new(),
            patterns: Vec::new(),
            refinement_done: false,
            refinement_note: None,
            model_refinement_version: 2,
            refinement_critique: None,
            refinement_evidence: Vec::new(),
            model_review: None,
            filtered_patterns: Vec::new(),
            prepared: None,
            failure_reason: None,
        })
    }

    pub fn store(&self, checkpoint: &mut Checkpoint) -> Result<()> {
        self.validate()?;
        let json = serde_json::to_string(self)?;
        checkpoint.set_state(CHECKSUM_KEY, hex::encode(Sha256::digest(json.as_bytes())));
        checkpoint.set_state(SNAPSHOT_KEY, json);
        Ok(())
    }

    pub fn restore(checkpoint: &Checkpoint) -> Result<Self> {
        if checkpoint.operation_type != "build" {
            return Err(invalid("checkpoint is not an autonomous build"));
        }
        let json = checkpoint.get_state(SNAPSHOT_KEY).ok_or_else(|| {
            invalid(
                "legacy checkpoint has only counters and cannot resume; start a new --auto build",
            )
        })?;
        let checksum = checkpoint
            .get_state(CHECKSUM_KEY)
            .ok_or_else(|| invalid("checkpoint is missing its snapshot checksum"))?;
        if checksum != hex::encode(Sha256::digest(json.as_bytes())) {
            return Err(invalid(
                "checkpoint snapshot checksum does not match; no work was resumed",
            ));
        }
        let saved: Self = serde_json::from_str(json)
            .map_err(|error| invalid(&format!("invalid checkpoint snapshot: {error}")))?;
        if saved.session_id != checkpoint.operation_id
            || saved.phase.to_string() != checkpoint.phase
        {
            return Err(invalid(
                "checkpoint identity or phase does not match its snapshot",
            ));
        }
        saved.validate()?;
        Ok(saved)
    }

    /// Pattern selections count the union of corroborating sources, never
    /// unrelated sessions that happened to pass the quality filter.
    pub(super) fn supporting_sources<'a>(
        &'a self,
        patterns: &'a [ExtractedPattern],
    ) -> impl Iterator<Item = &'a QualifiedSource> {
        let cited = self.options.pattern_id.as_ref().map(|_| {
            patterns
                .iter()
                .flat_map(|pattern| &pattern.evidence)
                .map(|evidence| evidence.session_id.as_str())
                .collect::<HashSet<_>>()
        });
        self.sources.iter().filter(move |source| {
            cited
                .as_ref()
                .is_none_or(|ids| ids.contains(source.session.id.as_str()))
        })
    }

    fn validate_pattern_scope(&self, id: &str) -> Result<()> {
        super::parse_pattern_id(id).map_err(invalid)?;
        if self.options.source_paths.is_empty()
            || self.options.with_cm
            || self.cm_context.is_some()
            || !self.counterexamples.is_empty()
            || self.refinement_note.is_some()
            || self.refinement_critique.is_some()
            || !self.refinement_evidence.is_empty()
        {
            return Err(invalid(
                "a pattern selection requires exact sources and cannot include unrelated guidance",
            ));
        }
        let sources: HashSet<_> = self.sources.iter().map(|s| s.session.id.as_str()).collect();
        for pattern in self.patterns.iter().chain(&self.filtered_patterns) {
            if pattern.taint_label.is_some()
                || super::super::cross_project::pattern_id(pattern)? != id
                || pattern.evidence.is_empty()
                || pattern
                    .evidence
                    .iter()
                    .any(|e| !sources.contains(e.session_id.as_str()))
            {
                return Err(invalid(
                    "checkpoint contains evidence outside the selected pattern",
                ));
            }
        }
        if matches!(self.phase, BuildPhase::Synthesize | BuildPhase::Complete) {
            let gates = super::gates_from_args(&self.options);
            if self.filtered_patterns.len() < gates.min_patterns.max(1)
                || self
                    .filtered_patterns
                    .iter()
                    .any(|p| p.confidence < gates.min_pattern_confidence)
                || self.supporting_sources(&self.filtered_patterns).count()
                    < gates.min_sessions.max(1)
            {
                return Err(invalid(
                    "selected pattern no longer meets the publication gates",
                ));
            }
        }
        for draft in self
            .prepared
            .iter()
            .chain(self.model_review.iter().map(|review| &review.draft))
        {
            let manifest: serde_json::Value = serde_json::from_str(&draft.manifest_json)?;
            let patterns: Vec<ExtractedPattern> = serde_json::from_str(&draft.patterns_json)?;
            if manifest["pattern_id"] != id || patterns.is_empty() {
                return Err(invalid("publication does not match the selected pattern"));
            }
            for pattern in &patterns {
                if super::super::cross_project::pattern_id(pattern)? != id {
                    return Err(invalid("publication contains an unrelated pattern"));
                }
            }
        }
        Ok(())
    }

    pub(super) fn extraction_batches(
        &self,
    ) -> Result<Vec<crate::cass::model_extraction::ExtractionBatch>> {
        if !self.options.llm_extract {
            return Ok(Vec::new());
        }
        crate::cass::model_extraction::extraction_batches(
            &self
                .sources
                .iter()
                .map(|source| &source.session)
                .collect::<Vec<_>>(),
        )
    }

    /// Recreate observations from immutable extraction receipts. Never feed a
    /// previously corroborated aggregate through the confidence calculation.
    pub(super) fn model_patterns(
        &self,
    ) -> Result<std::collections::BTreeMap<String, Vec<ExtractedPattern>>> {
        if self.model_extraction.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let batches = self.extraction_batches()?;
        if self.model_extraction.len() > batches.len() {
            return Err(invalid(
                "model extraction receipts exceed the frozen source batches",
            ));
        }
        let mut patterns = std::collections::BTreeMap::<String, Vec<ExtractedPattern>>::new();
        for (batch, receipt) in batches.iter().zip(&self.model_extraction) {
            patterns
                .entry(batch.session_id().to_owned())
                .or_default()
                .extend(batch.validate_result(receipt)?);
        }
        Ok(patterns)
    }

    fn validate_model_extraction(&self) -> Result<()> {
        if !self.options.llm_extract {
            if !self.model_extraction.is_empty() {
                return Err(invalid(
                    "model extraction requires explicit build authorization",
                ));
            }
            return Ok(());
        }
        if self.mcp {
            return Err(invalid("MCP builds cannot request model extraction"));
        }
        if matches!(
            self.phase,
            BuildPhase::SearchSessions | BuildPhase::QualityFilter
        ) && !self.model_extraction.is_empty()
        {
            return Err(invalid(
                "model extraction began before source filtering completed",
            ));
        }
        // Freeze the selected sources before constructing requests. An input
        // that exceeds the model's limits must not prevent the quality phase
        // from saving its completed exports for inspection and replay.
        let observations_started = self.extraction_cursor > 0
            || self.model_review.is_some()
            || self.refinement_done
            || matches!(
                self.phase,
                BuildPhase::FilterPatterns | BuildPhase::Synthesize | BuildPhase::Complete
            );
        if self.model_extraction.is_empty() && !observations_started {
            return Ok(());
        }
        let batches = self.extraction_batches()?;
        if self.model_extraction.len() > batches.len() {
            return Err(invalid(
                "model extraction receipts exceed the frozen source batches",
            ));
        }
        for (batch, receipt) in batches.iter().zip(&self.model_extraction) {
            batch.validate_result(receipt)?;
        }
        if observations_started && self.model_extraction.len() != batches.len() {
            return Err(invalid("checkpoint skipped unfinished model extraction"));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION || self.algorithm_version != ALGORITHM_VERSION {
            return Err(invalid(
                "unsupported checkpoint schema or extraction algorithm version",
            ));
        }
        if self.session_id.is_empty() || self.options.from_cass.as_deref().is_none_or(str::is_empty)
        {
            return Err(invalid("checkpoint is missing the build identity or query"));
        }
        if let Some(id) = &self.options.pattern_id {
            if self.options.llm_extract {
                return Err(invalid(
                    "model extraction cannot alter an exact pattern selection",
                ));
            }
            self.validate_pattern_scope(id)?;
        }
        if !self.options.auto
            || self.options.command.is_some()
            || !self.options.topics.is_empty()
            || self.options.guided
            || self.options.tui
            || self.options.resume.is_some()
            || self.options.redaction_report
            || self.options.resolve_uncertainties
        {
            return Err(invalid(
                "checkpoint contains incompatible autonomous build options",
            ));
        }
        if let Some(parent) = &self.batch_parent {
            Checkpoint::sanitize_operation_id(parent)?;
            if self.mcp || parent == &self.session_id || self.options.name.is_some() {
                return Err(invalid("checkpoint has incompatible topic queue ownership"));
            }
        }
        if self
            .options
            .cass_path
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(invalid("explicit CASS executable must be an absolute path"));
        }
        if !self.options.source_paths.is_empty() {
            let paths: std::collections::HashSet<_> = self
                .options
                .source_paths
                .iter()
                .map(String::as_str)
                .collect();
            if paths.iter().any(|path| path.trim().is_empty())
                || self
                    .candidates
                    .iter()
                    .any(|c| !paths.contains(c.matched.path.as_str()))
                || !self.cm_queries_used.is_empty()
                || self.topic_search_can_refill
            {
                return Err(invalid(
                    "checkpoint contains inputs outside its selected CASS sources",
                ));
            }
        }
        if self.options.tags.iter().any(|tag| tag.trim().is_empty()) {
            return Err(invalid("build tags must not be empty"));
        }
        if self.options.sessions == 0
            || self.options.sessions.checked_mul(3).is_none()
            || !self.options.min_confidence.is_finite()
            || !(0.0..=1.0).contains(&self.options.min_confidence)
            || !self.options.min_session_quality.is_finite()
            || !(0.0..=1.0).contains(&self.options.min_session_quality)
            || !self.phase_progress.is_finite()
            || !(0.0..=1.0).contains(&self.phase_progress)
        {
            return Err(invalid("checkpoint contains invalid limits or progress"));
        }
        if let Some(context) = &self.cm_context {
            context.validate_options(&self.options)?;
        }
        self.validate_model_extraction()?;
        if self.cm_queries_used.iter().any(|query| {
            self.cm_context
                .as_ref()
                .is_none_or(|context| !context.suggested_queries.contains(query))
        }) {
            return Err(invalid("checkpoint contains an unsaved CM query"));
        }
        let method = self.options.generalize.trim().to_lowercase();
        let requires_model = super::model_refinement_requested(&self.options);
        if requires_model && self.model_refinement_version != 2 {
            return Err(invalid(
                "this checkpoint predates complete per-rule model review; start a new build to review every publication candidate",
            ));
        }
        if method != "heuristic" && method != "llm" {
            return Err(invalid(
                "checkpoint contains an unsupported generalization method",
            ));
        }
        if !self.output_dir.is_absolute()
            || self.options.output.as_ref() != Some(&self.output_dir)
            || self
                .options
                .output_spec
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
        {
            return Err(invalid(
                "checkpoint output paths are missing or are not absolute",
            ));
        }
        if self.quality_cursor > self.candidates.len()
            || self.sources.len() + self.counterexamples.len() > self.quality_cursor
            || self.sources.len() > self.options.sessions
            || self.extraction_cursor > self.sources.len()
            || (self.options.no_antipatterns && !self.counterexamples.is_empty())
        {
            return Err(invalid("checkpoint cursors do not match the saved inputs"));
        }
        let mut candidate_ids = HashSet::new();
        for candidate in &self.candidates {
            if candidate.matched.session_id.is_empty()
                || !candidate_ids.insert(candidate.matched.session_id.as_str())
                || (self.source_path_ids
                    && (candidate.matched.path.trim().is_empty()
                        || candidate.matched.session_id != candidate.matched.path))
            {
                return Err(invalid(
                    "checkpoint has empty, duplicate, or inconsistent session candidates",
                ));
            }
        }
        let mut source_ids = HashSet::new();
        for source in &self.sources {
            if source.session.id.is_empty()
                || source.session.content_hash.is_empty()
                || !source_ids.insert(source.session.id.as_str())
                || !self.candidates[..self.quality_cursor]
                    .iter()
                    .any(|candidate| {
                        candidate.matched.session_id == source.candidate_id
                            && ((!self.source_path_ids && self.options.source_paths.is_empty())
                                || (candidate.matched.path == source.session.path
                                    && (candidate.matched.session_id != candidate.matched.path
                                        || source.session.id == source.session.path)))
                            && !matches!(candidate.mark.as_deref(), Some("ignore" | "anti_pattern"))
                    })
            {
                return Err(invalid(
                    "checkpoint source identities do not match processed candidates",
                ));
            }
        }
        for source in &self.counterexamples {
            if source.session.id.is_empty()
                || source.session.content_hash.is_empty()
                || !source_ids.insert(source.session.id.as_str())
                || !self.candidates[..self.quality_cursor]
                    .iter()
                    .any(|candidate| {
                        candidate.matched.session_id == source.candidate_id
                            && ((!self.source_path_ids && self.options.source_paths.is_empty())
                                || (candidate.matched.path == source.session.path
                                    && (candidate.matched.session_id != candidate.matched.path
                                        || source.session.id == source.session.path)))
                            && candidate.mark.as_deref() == Some("anti_pattern")
                    })
            {
                return Err(invalid(
                    "checkpoint counterexamples do not match processed marked candidates",
                ));
            }
        }
        if self.phase == BuildPhase::SearchSessions
            && (!self.candidates.is_empty()
                || self.quality_cursor != 0
                || !self.sources.is_empty()
                || !self.counterexamples.is_empty())
        {
            return Err(invalid(
                "search checkpoint already contains processed inputs",
            ));
        }
        if matches!(
            self.phase,
            BuildPhase::ExtractPatterns
                | BuildPhase::FilterPatterns
                | BuildPhase::Synthesize
                | BuildPhase::Complete
        ) && (self.sources.is_empty() || self.quality_cursor != self.candidates.len())
        {
            return Err(invalid(
                "checkpoint skipped unfinished session quality filtering",
            ));
        }
        if matches!(
            self.phase,
            BuildPhase::FilterPatterns | BuildPhase::Synthesize | BuildPhase::Complete
        ) && (self.extraction_cursor != self.sources.len() || !self.refinement_done)
        {
            return Err(invalid("checkpoint skipped unfinished pattern extraction"));
        }
        if requires_model {
            if self.refinement_note.is_some()
                || self.refinement_critique.is_some()
                || !self.refinement_evidence.is_empty()
            {
                return Err(invalid(
                    "per-rule model review cannot reuse a singular refinement note or verdict",
                ));
            }
            if let Some(review) = &self.model_review {
                if matches!(
                    self.phase,
                    BuildPhase::SearchSessions | BuildPhase::QualityFilter
                ) || self.extraction_cursor != self.sources.len()
                {
                    return Err(invalid(
                        "model review began before the source observations were complete",
                    ));
                }
                review.validate(self.refinement_done)?;
                if serde_json::to_value(&self.filtered_patterns)?
                    != serde_json::to_value(review.accepted_patterns()?)?
                {
                    return Err(invalid(
                        "filtered patterns differ from the recorded model acceptances",
                    ));
                }
                if let Some(prepared) = &self.prepared {
                    review.validate_prepared(prepared)?;
                }
            } else if self.refinement_done
                || self.prepared.is_some()
                || !self.filtered_patterns.is_empty()
            {
                return Err(invalid(
                    "checkpoint claims model refinement without a frozen publication draft and rule verdicts",
                ));
            }
        } else if self.model_review.is_some() {
            return Err(invalid(
                "a heuristic build cannot claim saved model-review decisions",
            ));
        }
        if self.phase == BuildPhase::Complete && self.prepared.is_none() {
            return Err(invalid("completed checkpoint has no publication artifacts"));
        }
        if self.prepared.is_some()
            && !matches!(self.phase, BuildPhase::Synthesize | BuildPhase::Complete)
        {
            return Err(invalid(
                "checkpoint publication artifacts belong to a different phase",
            ));
        }
        if let Some(state) = self
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.publication.as_ref())
        {
            state.assets.validate()?;
        }
        Ok(())
    }

    /// No environment-dependent data directory lookup is performed on replay.
    pub fn cass_client(&self) -> Result<CassClient> {
        let binary = self.options.cass_path.as_deref().or_else(|| {
            self.cass_config
                .cass_path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(Path::new)
        });
        if binary.is_none() && !self.cass_config.auto_detect {
            return Err(MsError::CassUnavailable(
                "CASS was disabled in the saved build configuration".into(),
            ));
        }
        let mut client = CassClient::with_binary(binary.unwrap_or_else(|| Path::new("cass")))
            .with_session_pattern(&self.cass_config.session_pattern)
            .with_since(self.since_cutoff)
            .with_source_path_ids(self.source_path_ids);
        if let Some(path) = &self.cass_data_dir {
            client = client.with_data_dir(path);
        }
        Ok(client)
    }
}

pub(super) fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn invalid(message: &str) -> MsError {
    MsError::ValidationFailed(format!("Cannot resume autonomous build: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cass::SessionMetadata;
    use crate::cass::mining::{EvidenceRef, PatternType, TaintLabel};

    fn extracted_snapshot() -> AutoBuildCheckpoint {
        let output = std::env::temp_dir().join("ms-checkpoint-options-test");
        let options = BuildArgs {
            command: None,
            topics: Vec::new(),
            cass_path: None,
            source_paths: Vec::new(),
            pattern_id: None,
            tags: Vec::new(),
            from_cass: Some("deploy: staging".into()),
            since: Some("2026-10-01".into()),
            bead_id: None,
            close_bead_on_success: false,
            guided: false,
            tui: false,
            name: Some("Deploy: \"staging\"".into()),
            sessions: 1,
            duration: Some("7m".into()),
            checkpoint_interval: Some("2s".into()),
            resume: None,
            with_cm: true,
            min_session_quality: 0.42,
            redaction_report: false,
            no_redact: false,
            no_antipatterns: true,
            no_injection_filter: false,
            generalize: "heuristic".into(),
            llm_critique: false,
            llm_extract: false,
            output: Some(output.clone()),
            output_spec: Some(output.join("export.spec.json")),
            min_confidence: 0.33,
            min_sessions: Some(1),
            min_patterns: Some(1),
            auto: true,
            resolve_uncertainties: false,
        };
        let cm_context = CmBuildContext::prepare(
            serde_json::from_value(serde_json::json!({
                "success": true,
                "relevantBullets": [{
                    "id":"cm-idempotent",
                    "content":"Keep service writes idempotent.",
                    "confidence":0.91,
                    "helpfulCount":7,
                }],
                "suggestedCassQueries":["idempotent recovery"],
            }))
            .unwrap(),
            &options,
            |_| Ok(true),
        );
        let mut saved = AutoBuildCheckpoint::new(
            "build-stable-id".into(),
            options,
            output,
            crate::config::CassConfig::default(),
            Some(cm_context),
        )
        .unwrap();
        // Model an already persisted build, whose catalog alias and exported
        // identity differ. New builds opt into source paths at construction.
        saved.source_path_ids = false;
        saved.cm_queries_used = vec!["idempotent recovery".into()];
        let pattern = ExtractedPattern {
            id: "source-block-id".into(),
            pattern_type: PatternType::CommandPattern {
                commands: vec!["cargo test --workspace".into()],
                frequency: 1,
                contexts: Vec::new(),
            },
            evidence: vec![EvidenceRef {
                session_id: "actual-source-id".into(),
                message_indices: vec![2, 4],
                relevance: 1.0,
                snippet: Some("cargo test --workspace".into()),
            }],
            confidence: 0.8,
            frequency: 1,
            tags: vec!["testing".into()],
            description: None,
            taint_label: Some(TaintLabel::Redacted),
        };
        saved.candidates.push(BuildCandidate {
            matched: SessionMatch {
                session_id: "candidate-id".into(),
                path: "/sessions/example.jsonl".into(),
                score: 1.0,
                snippet: None,
                content_hash: None,
                project: None,
                timestamp: None,
            },
            mark: Some("exemplary".into()),
            mark_reason: Some("Verified deployment workflow".into()),
            mark_topics: vec!["deployment".into()],
        });
        saved.quality_cursor = 1;
        saved.sources.push(QualifiedSource {
            candidate_id: "candidate-id".into(),
            prior_fingerprint: None,
            session: Session {
                id: "actual-source-id".into(),
                path: "/sessions/example.jsonl".into(),
                messages: Vec::new(),
                metadata: SessionMetadata::default(),
                content_hash: "original-source-fingerprint".into(),
            },
            quality: SessionQuality {
                score: 0.9,
                signals: vec!["tests passed".into()],
                missing: Vec::new(),
                computed_at: chrono::Utc::now(),
            },
            patterns: vec![pattern.clone()],
            phase_summary: serde_json::json!({"session_id":"actual-source-id"}),
        });
        saved.extraction_cursor = 1;
        saved.patterns = vec![pattern];
        saved.refinement_done = true;
        saved.refinement_note = Some("Validate the workspace before deploying.".into());
        saved.cass_config.refinement.endpoint =
            Some("https://review.example.invalid/v1/chat/completions".into());
        saved.cass_config.refinement.model = Some("reviewer".into());
        saved.cass_config.refinement.api_key_env = Some("MS_REVIEW_API_KEY".into());
        saved.refinement_evidence = saved.patterns[0].evidence.clone();
        saved.phase = BuildPhase::FilterPatterns;
        saved.elapsed_ms = 12_345;
        saved
    }

    fn model_snapshot() -> AutoBuildCheckpoint {
        let mut saved = extracted_snapshot();
        saved.options.generalize = "llm".into();
        saved.options.llm_critique = true;
        saved.refinement_done = false;
        saved.refinement_note = None;
        saved.refinement_critique = None;
        saved.refinement_evidence.clear();
        saved.phase = BuildPhase::ExtractPatterns;
        let mut pattern = saved.patterns[0].clone();
        pattern.id = "reviewed-source-block".into();
        pattern.taint_label = None;
        saved.sources[0].patterns.push(pattern.clone());
        saved.patterns.push(pattern.clone());
        saved.filtered_patterns = vec![pattern];
        let mut session = super::super::BuildSession::new(
            saved.options.from_cass.as_deref().unwrap(),
            super::super::gates_from_args(&saved.options),
        );
        session.session_id = saved.session_id.clone();
        let draft =
            super::super::assemble_auto_build(&session, &saved, &saved.filtered_patterns).unwrap();
        let mut review = AutoModelReview::new(draft).unwrap();
        for candidate in review.candidates().unwrap() {
            let verdict = candidate.record(Some(crate::cass::RefinementCritique {
                summary: "The supplied observations support this explicitly scoped rule.".into(),
                flags_overgeneralization: false,
                suggested_refinements: Vec::new(),
                critique_confidence: 0.83,
            }));
            review.reviews.insert(candidate.id, verdict);
        }
        saved.filtered_patterns = review.accepted_patterns().unwrap();
        saved.model_review = Some(review);
        saved.refinement_done = true;
        saved.phase = BuildPhase::FilterPatterns;
        saved
    }

    #[test]
    fn model_extraction_receipts_bind_completed_batches_and_allow_empty_results() {
        let mut saved = extracted_snapshot();
        saved.options.llm_extract = true;
        saved.phase = BuildPhase::ExtractPatterns;
        saved.extraction_cursor = 0;
        saved.patterns.clear();
        saved.refinement_done = false;
        saved.refinement_note = None;
        saved.refinement_critique = None;
        saved.refinement_evidence.clear();
        saved.sources[0].patterns.clear();
        saved.sources[0].session.messages = vec![
            serde_json::from_value(serde_json::json!({
                "index":0, "role":"assistant",
                "content":"The component synchronizes DOM-derived state after mounting."
            }))
            .unwrap(),
        ];
        saved.validate().unwrap();
        assert!(saved.model_patterns().unwrap().is_empty());
        let batches = saved.extraction_batches().unwrap();
        assert_eq!(batches.len(), 1);
        saved.model_extraction.push(
            serde_json::from_value(serde_json::json!({
                "input_sha256":batches[0].fingerprint(), "patterns":[]
            }))
            .unwrap(),
        );
        saved.validate().unwrap();
        assert!(saved.model_patterns().unwrap().values().all(Vec::is_empty));
        let restored = AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
        assert_eq!(
            restored.model_extraction.len(),
            1,
            "empty responses are completed work"
        );
        let mut changed = restored.clone();
        changed.model_extraction[0].input_sha256 = "f".repeat(64);
        assert!(changed.validate().is_err());
        let mut changed = restored.clone();
        changed.sources[0].session.messages[0]
            .content
            .push_str(" Changed observation.");
        assert!(
            changed.validate().is_err(),
            "changed sources cannot reuse a receipt"
        );
        let mut changed = restored.clone();
        changed
            .model_extraction
            .push(changed.model_extraction[0].clone());
        assert!(
            changed.validate().is_err(),
            "completed batches cannot be duplicated"
        );
        let mut changed = restored.clone();
        changed.options.llm_extract = false;
        assert!(
            changed.validate().is_err(),
            "heuristic builds cannot claim model extractions"
        );
        let mut changed = restored.clone();
        changed.phase = BuildPhase::QualityFilter;
        assert!(
            changed.validate().is_err(),
            "quality filtering precedes model requests"
        );
        let mut changed = restored;
        changed.model_extraction.clear();
        changed.extraction_cursor = 1;
        assert!(
            changed.validate().is_err(),
            "aggregation cannot skip unfinished model batches"
        );
    }

    fn envelope(saved: &AutoBuildCheckpoint) -> Checkpoint {
        let mut checkpoint = Checkpoint::new(&saved.session_id, "build");
        checkpoint.update_progress(saved.phase.to_string(), 0.6);
        saved.store(&mut checkpoint).unwrap();
        checkpoint
    }

    #[test]
    fn pattern_selection_is_frozen_and_requires_support_after_filtering() {
        let mut saved = extracted_snapshot();
        saved.options.with_cm = false;
        saved.cm_context = None;
        saved.cm_queries_used.clear();
        saved.refinement_note = None;
        saved.refinement_evidence.clear();
        saved.options.source_paths = vec![saved.sources[0].session.path.clone()];
        saved.patterns[0].taint_label = None;
        saved.sources[0].patterns = saved.patterns.clone();
        let id = crate::cli::commands::cross_project::pattern_id(&saved.patterns[0]).unwrap();
        saved.options.pattern_id = Some(id.clone());
        // Recipe and command-operation IDs are deliberately distinct, even
        // when their command text happens to be the same.
        let mut unrelated = saved.patterns[0].clone();
        unrelated.tags.push("shared-recipe".into());
        let mut candidates = vec![unrelated.clone()];
        candidates.extend(saved.patterns.clone());
        saved.filtered_patterns = super::super::select_pattern(candidates.clone(), &id).unwrap();
        assert_eq!(saved.filtered_patterns.len(), 1);
        assert!(
            super::super::select_pattern(candidates, &format!("pattern_{}", "0".repeat(64)))
                .unwrap()
                .is_empty()
        );
        saved.phase = BuildPhase::Synthesize;
        let mut restored = AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
        assert_eq!(restored.options.pattern_id.as_ref(), Some(&id));
        restored.filtered_patterns.push(unrelated);
        assert!(restored.validate().is_err());
        restored = saved.clone();
        restored.refinement_note = Some("An unrelated generalization".into());
        assert!(restored.validate().is_err());
        restored = saved.clone();
        restored.options.min_patterns = Some(2);
        assert!(restored.validate().is_err());
        restored = saved;
        // Both sources passed quality. Only the first supports this pattern.
        let mut other = restored.sources[0].clone();
        other.candidate_id = "second".into();
        other.session.id = "second".into();
        other.session.path = "/sessions/second.jsonl".into();
        other.patterns.clear();
        let mut candidate = restored.candidates[0].clone();
        candidate.matched.session_id = other.candidate_id.clone();
        candidate.matched.path = other.session.path.clone();
        restored
            .options
            .source_paths
            .push(other.session.path.clone());
        restored.sources.push(other);
        restored.candidates.push(candidate);
        restored.options.sessions = 2;
        restored.quality_cursor = 2;
        restored.extraction_cursor = 2;
        restored.validate().unwrap();
        assert_eq!(
            restored
                .supporting_sources(&restored.filtered_patterns)
                .count(),
            1
        );
        restored.options.min_sessions = Some(2);
        assert!(restored.validate().is_err());
    }

    #[test]
    fn pattern_selection_cli_requires_exact_sources_and_canonical_digest() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            options: BuildArgs,
        }
        let id = format!("pattern_{}", "a3".repeat(32));
        let parse = |id: &str, extra: &[&str]| {
            Cli::try_parse_from(
                ["ms", "--auto", "--from-cass", "testing", "--pattern-id", id]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        let source = ["--source", "/sessions/source.jsonl"];
        let options = parse(&id, &source).unwrap().options;
        assert_eq!(options.pattern_id.as_ref(), Some(&id));
        assert!(!options.include_antipatterns());
        assert!(parse(&id, &[]).is_err());
        assert!(parse(&id, &["--source", "/sessions/source.jsonl", "--with-cm"]).is_err());
        assert!(parse(&id[..id.len() - 1], &source).is_err());
        assert!(parse(&id.replace('a', "A"), &source).is_err());
    }

    #[test]
    fn exact_source_checkpoints_preserve_positive_and_counterexample_path_identities() {
        let mut saved = extracted_snapshot();
        saved.options.with_cm = false;
        saved.options.no_antipatterns = false;
        saved.cm_context = None;
        saved.cm_queries_used.clear();
        saved.refinement_note = None;
        saved.refinement_evidence.clear();
        saved.options.source_paths = vec![saved.sources[0].session.path.clone()];
        // Previously saved explicit selections keep their original unambiguous
        // IDs; their source paths must still match the processed candidates.
        AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();

        let positive = "/first/shared.jsonl";
        let negative = "/second/shared.jsonl";
        saved.options.source_paths = vec![positive.into(), negative.into()];
        saved.options.sessions = 2;
        saved.candidates[0].matched.session_id = positive.into();
        saved.candidates[0].matched.path = positive.into();
        saved.sources[0].candidate_id = positive.into();
        saved.sources[0].session.id = positive.into();
        saved.sources[0].session.path = positive.into();
        saved.sources[0].patterns[0].evidence[0].session_id = positive.into();
        saved.sources[0].phase_summary = serde_json::json!({"session_id":positive});
        saved.patterns = saved.sources[0].patterns.clone();

        let mut candidate = saved.candidates[0].clone();
        candidate.matched.session_id = negative.into();
        candidate.matched.path = negative.into();
        candidate.mark = Some("anti_pattern".into());
        candidate.mark_reason = Some("Do not skip rollout verification".into());
        saved.candidates.push(candidate);
        let mut source = saved.sources[0].session.clone();
        source.id = negative.into();
        source.path = negative.into();
        saved.counterexamples.push(CounterexampleSource {
            candidate_id: negative.into(),
            prior_fingerprint: None,
            session: source,
        });
        saved.quality_cursor = 2;

        let restored = AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
        assert_eq!(restored.sources[0].session.id, positive);
        assert_eq!(restored.counterexamples[0].session.id, negative);
        assert_eq!(restored.candidates[1].mark.as_deref(), Some("anti_pattern"));

        // The same identities are valid for newly discovered topic and
        // incremental builds, which have no explicit --source selection.
        let mut discovered = restored.clone();
        discovered.source_path_ids = true;
        discovered.options.source_paths.clear();
        let discovered = AutoBuildCheckpoint::restore(&envelope(&discovered)).unwrap();
        assert_eq!(discovered.sources[0].session.id, positive);
        assert_eq!(discovered.counterexamples[0].session.id, negative);
        let mut wrong_candidate = discovered.clone();
        wrong_candidate.candidates[0].matched.session_id = "shared".into();
        assert!(wrong_candidate.validate().is_err());
        let mut wrong_source = discovered.clone();
        wrong_source.sources[0].session.path = "/unrelated/shared.jsonl".into();
        assert!(wrong_source.validate().is_err());
        let mut wrong_counterexample = discovered;
        wrong_counterexample.counterexamples[0].session.id = "shared".into();
        assert!(wrong_counterexample.validate().is_err());

        let mut changed = restored.clone();
        changed.sources[0].session.id = "shared".into();
        assert!(
            changed.validate().is_err(),
            "a path-identified positive source must not fall back to a basename"
        );
        changed = restored.clone();
        changed.counterexamples[0].session.id = "shared".into();
        assert!(
            changed.validate().is_err(),
            "a path-identified counterexample must not fall back to a basename"
        );
        changed = restored.clone();
        changed.sources[0].session.path = "/unselected/shared.jsonl".into();
        assert!(
            changed.validate().is_err(),
            "a saved positive source must still belong to its catalog candidate"
        );
        changed = restored;
        changed.counterexamples[0].session.path = "/unselected/shared.jsonl".into();
        assert!(
            changed.validate().is_err(),
            "a saved counterexample must still belong to its catalog candidate"
        );
    }

    #[test]
    fn older_checkpoints_keep_their_original_source_identities() {
        let original = extracted_snapshot();
        let mut json = serde_json::to_value(&original).unwrap();
        json.as_object_mut().unwrap().remove("source_path_ids");
        let legacy: AutoBuildCheckpoint = serde_json::from_value(json).unwrap();
        assert!(!legacy.source_path_ids);
        let restored = AutoBuildCheckpoint::restore(&envelope(&legacy)).unwrap();
        assert_eq!(restored.candidates[0].matched.session_id, "candidate-id");
        assert_eq!(restored.sources[0].session.id, "actual-source-id");
        assert_eq!(
            restored.sources[0].patterns[0].evidence[0].session_id,
            "actual-source-id"
        );
    }

    #[test]
    fn incremental_publication_rechecks_the_original_export_baseline() {
        let mut saved = extracted_snapshot();
        saved.options.from_cass = Some("*".into());
        saved.sources[0].prior_fingerprint = Some("before".into());
        let frozen = AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
        let session = &frozen.sources[0].session;
        let update = (session.path.clone(), session.content_hash.clone());
        assert_eq!(
            frozen
                .plan_consumption(false, |_| Ok(Some("before".into())))
                .unwrap(),
            Consumption::Advance(vec![update])
        );
        assert_eq!(
            frozen
                .plan_consumption(false, |_| Ok(Some(session.content_hash.clone())))
                .unwrap(),
            Consumption::AlreadyProcessed
        );
        assert_eq!(
            frozen
                .plan_consumption(false, |_| Ok(Some("newer".into())))
                .unwrap(),
            Consumption::Superseded
        );
        // Once publication began, a retry still has to complete all stores.
        assert_eq!(
            frozen
                .plan_consumption(true, |_| Ok(Some("newer".into())))
                .unwrap(),
            Consumption::Advance(vec![])
        );
        saved.options.from_cass = Some("deploy".into());
        assert_eq!(
            saved
                .plan_consumption(false, |_| Ok(Some("newer".into())))
                .unwrap(),
            Consumption::Advance(vec![])
        );
    }

    #[test]
    fn overlapping_incremental_batches_never_publish_split_evidence() {
        let mut saved = extracted_snapshot();
        saved.options.from_cass = Some("*".into());
        saved.options.no_antipatterns = false;
        let positive = &saved.sources[0].session;
        let mut negative = positive.clone();
        negative.path = "/sessions/counterexample.jsonl".into();
        negative.id = "counterexample".into();
        negative.content_hash = "negative".into();
        saved.counterexamples.push(CounterexampleSource {
            candidate_id: negative.id.clone(),
            prior_fingerprint: None,
            session: negative,
        });
        let overlap =
            |path: &str| Ok((path == positive.path).then(|| positive.content_hash.clone()));
        assert_eq!(
            saved.plan_consumption(false, overlap).unwrap(),
            Consumption::Superseded
        );
        assert_eq!(
            saved.plan_consumption(true, overlap).unwrap(),
            Consumption::Advance(vec![(
                "/sessions/counterexample.jsonl".into(),
                "negative".into()
            ),])
        );
        assert_eq!(
            saved
                .plan_consumption(false, |path| Ok(
                    (path != positive.path).then(|| "newer".into())
                ))
                .unwrap(),
            Consumption::Superseded
        );
        assert!(
            saved
                .plan_consumption(false, |_| Err(invalid("read failure")))
                .is_err()
        );
    }

    #[test]
    fn roundtrip_keeps_original_inputs_options_evidence_and_taint() {
        let saved = extracted_snapshot();
        let restored = AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
        assert_eq!(restored.session_id, "build-stable-id");
        assert_eq!(restored.phase, BuildPhase::FilterPatterns);
        assert_eq!(restored.options.name, saved.options.name);
        assert_eq!(restored.options.output_spec, saved.options.output_spec);
        assert_eq!(restored.options.min_session_quality, 0.42);
        assert_eq!(restored.options.min_confidence, 0.33);
        assert_eq!(restored.options.duration.as_deref(), Some("7m"));
        assert!(!restored.options.no_redact);
        assert!(!restored.options.no_injection_filter);
        assert!(restored.options.no_antipatterns);
        assert_eq!(restored.options.generalize, "heuristic");
        assert!(!restored.options.llm_critique);
        assert_eq!(restored.since_cutoff, saved.since_cutoff);
        assert_eq!(restored.elapsed_ms, 12_345);
        assert_eq!(
            restored.sources[0].session.content_hash,
            "original-source-fingerprint"
        );
        assert_eq!(restored.patterns[0].id, "source-block-id");
        assert_eq!(restored.patterns[0].evidence[0].message_indices, vec![2, 4]);
        assert_eq!(restored.patterns[0].taint_label, Some(TaintLabel::Redacted));
        assert_eq!(restored.refinement_note, saved.refinement_note);
        assert_eq!(restored.refinement_evidence[0].message_indices, vec![2, 4]);
        assert_eq!(restored.model_refinement_version, 2);
        assert_eq!(
            serde_json::to_value(&restored.refinement_critique).unwrap(),
            serde_json::to_value(&saved.refinement_critique).unwrap()
        );
        assert_eq!(
            restored.cass_config.refinement.api_key_env.as_deref(),
            Some("MS_REVIEW_API_KEY")
        );
        assert_eq!(
            restored.cass_config.refinement.endpoint,
            saved.cass_config.refinement.endpoint
        );
        assert_eq!(
            restored.candidates[0].mark_reason,
            saved.candidates[0].mark_reason
        );
        assert_eq!(
            restored.candidates[0].mark_topics,
            saved.candidates[0].mark_topics
        );
        assert_eq!(restored.cm_queries_used, ["idempotent recovery"]);
        let cm = restored.cm_context.as_ref().unwrap();
        assert_eq!(cm.seed_rules[0].rule.id, "cm-idempotent");
        assert_eq!(
            cm.seed_rules[0].rule.content,
            "Keep service writes idempotent."
        );
        assert_eq!(cm.seed_rules[0].rule.helpful_count, 7);
    }

    #[test]
    fn legacy_structural_llm_snapshots_cannot_be_replayed_as_model_review() {
        let saved = extracted_snapshot();
        let mut payload = serde_json::to_value(&saved).unwrap();
        payload["options"]["generalize"] = serde_json::json!("llm");
        payload["options"]["llm_critique"] = serde_json::json!(true);
        payload
            .as_object_mut()
            .unwrap()
            .remove("model_refinement_version");
        payload
            .as_object_mut()
            .unwrap()
            .remove("refinement_critique");
        let mut checkpoint = Checkpoint::new(&saved.session_id, "build");
        checkpoint.update_progress(saved.phase.to_string(), 0.6);
        let json = serde_json::to_string(&payload).unwrap();
        checkpoint.set_state(SNAPSHOT_KEY, &json);
        checkpoint.set_state(CHECKSUM_KEY, hex::encode(Sha256::digest(json.as_bytes())));
        let error = AutoBuildCheckpoint::restore(&checkpoint).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("predates complete per-rule model review")
        );

        // Ordinary heuristic checkpoints remain compatible; they never promised
        // a model review and must not acquire a new configuration requirement.
        payload["options"]["generalize"] = serde_json::json!("heuristic");
        payload["options"]["llm_critique"] = serde_json::json!(false);
        let json = serde_json::to_string(&payload).unwrap();
        checkpoint.set_state(SNAPSHOT_KEY, &json);
        checkpoint.set_state(CHECKSUM_KEY, hex::encode(Sha256::digest(json.as_bytes())));
        let restored = AutoBuildCheckpoint::restore(&checkpoint).unwrap();
        assert_eq!(restored.model_refinement_version, 0);
        assert!(restored.refinement_critique.is_none());
        assert_eq!(restored.refinement_evidence[0].message_indices, vec![2, 4]);
    }

    #[test]
    fn completed_model_refinement_requires_a_recorded_verdict() {
        let mut saved = model_snapshot();
        let restored = AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
        assert_eq!(restored.model_review.as_ref().unwrap().reviews.len(), 2);
        saved
            .model_review
            .as_mut()
            .unwrap()
            .reviews
            .remove("reviewed-source-block");
        assert!(
            saved
                .validate()
                .unwrap_err()
                .to_string()
                .contains("every publication guidance block")
        );

        // A provider failure may still leave a valid, unfinished extraction
        // checkpoint, allowing the same captured inputs to be retried.
        saved.phase = BuildPhase::ExtractPatterns;
        saved.refinement_done = false;
        saved.filtered_patterns = saved
            .model_review
            .as_ref()
            .unwrap()
            .accepted_patterns()
            .unwrap();
        AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
    }

    #[test]
    fn singular_model_checkpoints_cannot_claim_all_rule_coverage() {
        let mut saved = model_snapshot();
        saved.model_refinement_version = 1;
        assert!(
            saved
                .validate()
                .unwrap_err()
                .to_string()
                .contains("predates complete per-rule model review")
        );
        saved.model_refinement_version = 2;
        saved.model_review = None;
        assert!(
            saved
                .validate()
                .unwrap_err()
                .to_string()
                .contains("without a frozen publication draft")
        );
    }

    #[test]
    fn older_prepared_bytes_resume_without_claiming_an_existing_registry_id() {
        let mut saved = extracted_snapshot();
        saved.phase = BuildPhase::Synthesize;
        saved.prepared = Some(PreparedBuild {
            patterns_json: "[]".into(),
            spec_json: "saved canonical spec bytes".into(),
            markdown: "saved compiled markdown bytes".into(),
            evidence_json: "saved source evidence bytes".into(),
            manifest_json: "saved completion manifest bytes".into(),
            antipattern_error: None,
            publication: None,
        });
        let mut payload = serde_json::to_value(&saved).unwrap();
        payload["prepared"]
            .as_object_mut()
            .unwrap()
            .remove("publication");
        let json = serde_json::to_string(&payload).unwrap();
        let mut checkpoint = Checkpoint::new(&saved.session_id, "build");
        checkpoint.update_progress("synthesize", 0.9);
        checkpoint.set_state(SNAPSHOT_KEY, &json);
        checkpoint.set_state(CHECKSUM_KEY, hex::encode(Sha256::digest(json.as_bytes())));

        let restored = AutoBuildCheckpoint::restore(&checkpoint).unwrap();
        let prepared = restored.prepared.unwrap();
        assert!(prepared.publication.is_none());
        assert_eq!(prepared.spec_json, "saved canonical spec bytes");
        assert_eq!(prepared.markdown, "saved compiled markdown bytes");
        assert_eq!(prepared.evidence_json, "saved source evidence bytes");
        assert_eq!(prepared.manifest_json, "saved completion manifest bytes");
    }

    #[test]
    fn counterexample_checkpoints_preserve_marks_and_reject_positive_contamination() {
        let mut saved = extracted_snapshot();
        saved.options.no_antipatterns = false;
        let mut candidate = saved.candidates[0].clone();
        candidate.matched.session_id = "failure-candidate".into();
        candidate.matched.path = "/sessions/failed.jsonl".into();
        candidate.mark = Some("anti_pattern".into());
        candidate.mark_reason = Some("Skipping rollout verification".into());
        saved.candidates.push(candidate);
        // Reaching the positive session quota must not skip the remaining marked failure.
        assert!(saved.validate().is_err());
        saved.quality_cursor = 2;
        let mut source = saved.sources[0].session.clone();
        source.id = "failure-source".into();
        source.path = "/sessions/failed.jsonl".into();
        saved.counterexamples.push(CounterexampleSource {
            candidate_id: "failure-candidate".into(),
            prior_fingerprint: None,
            session: source,
        });
        saved.excluded_positive_sources = vec!["failure-candidate".into()];
        let restored = AutoBuildCheckpoint::restore(&envelope(&saved)).unwrap();
        assert_eq!(restored.sources.len(), 1);
        assert_eq!(restored.counterexamples.len(), 1);
        assert_eq!(
            restored.candidates[1].mark_reason.as_deref(),
            Some("Skipping rollout verification")
        );
        assert_eq!(
            restored.excluded_positive_sources,
            saved.excluded_positive_sources
        );
        saved.counterexamples[0].session.id = saved.sources[0].session.id.clone();
        assert!(
            saved.validate().is_err(),
            "one session cannot be both positive and negative"
        );
        saved.counterexamples[0].session.id = "failure-source".into();
        saved.candidates[1].mark = None;
        assert!(
            saved.validate().is_err(),
            "a counterexample must retain its explicit mark"
        );
    }

    #[test]
    fn cm_replay_requires_saved_inputs_and_original_options() {
        let mut saved = extracted_snapshot();
        saved.cm_context = None;
        assert!(
            saved
                .validate()
                .unwrap_err()
                .to_string()
                .contains("unsaved CM query")
        );
        let mut saved = extracted_snapshot();
        saved.options.with_cm = false;
        assert!(saved.validate().is_err());

        let mut legacy = extracted_snapshot();
        legacy.algorithm_version = "cass-auto-v2".into();
        let payload = serde_json::to_string(&legacy).unwrap();
        let mut old = Checkpoint::new(&legacy.session_id, "build");
        old.phase = legacy.phase.to_string();
        old.set_state(
            CHECKSUM_KEY,
            hex::encode(Sha256::digest(payload.as_bytes())),
        );
        old.set_state(SNAPSHOT_KEY, payload);
        assert!(
            AutoBuildCheckpoint::restore(&old)
                .unwrap_err()
                .to_string()
                .contains("unsupported checkpoint")
        );
    }

    #[test]
    fn damaged_pattern_payload_is_rejected_before_replay() {
        let mut checkpoint = envelope(&extracted_snapshot());
        let damaged = checkpoint
            .get_state(SNAPSHOT_KEY)
            .unwrap()
            .replace("cargo test --workspace", "cargo publish --workspace");
        checkpoint.set_state(SNAPSHOT_KEY, damaged);
        let error = AutoBuildCheckpoint::restore(&checkpoint).unwrap_err();
        assert!(error.to_string().contains("checksum"));
    }

    #[test]
    fn unsupported_version_and_envelope_identity_are_rejected() {
        let saved = extracted_snapshot();
        let mut checkpoint = envelope(&saved);
        checkpoint.operation_id = "different-build".into();
        assert!(AutoBuildCheckpoint::restore(&checkpoint).is_err());
        let mut checkpoint = envelope(&saved);
        checkpoint.phase = "synthesize".into();
        assert!(AutoBuildCheckpoint::restore(&checkpoint).is_err());

        let mut future = saved;
        future.schema_version += 1;
        let json = serde_json::to_string(&future).unwrap();
        let mut checkpoint = Checkpoint::new(&future.session_id, "build");
        checkpoint.phase = future.phase.to_string();
        checkpoint.set_state(CHECKSUM_KEY, hex::encode(Sha256::digest(json.as_bytes())));
        checkpoint.set_state(SNAPSHOT_KEY, json);
        assert!(
            AutoBuildCheckpoint::restore(&checkpoint)
                .unwrap_err()
                .to_string()
                .contains("unsupported checkpoint")
        );
    }

    #[test]
    fn legacy_extraction_cannot_replay_description_based_commands() {
        let mut old = extracted_snapshot();
        old.algorithm_version = "cass-auto-v1".to_string();
        if let PatternType::CommandPattern { commands, .. } = &mut old.patterns[0].pattern_type {
            *commands = vec!["Run the auth test suite and show output".to_string()];
        }
        let json = serde_json::to_string(&old).unwrap();
        let mut checkpoint = Checkpoint::new(&old.session_id, "build");
        checkpoint.phase = old.phase.to_string();
        checkpoint.set_state(CHECKSUM_KEY, hex::encode(Sha256::digest(json.as_bytes())));
        checkpoint.set_state(SNAPSHOT_KEY, json);
        let error = AutoBuildCheckpoint::restore(&checkpoint).unwrap_err();
        assert!(error.to_string().contains("unsupported checkpoint"));
    }

    #[test]
    fn incomplete_source_cursors_cannot_claim_finished_extraction() {
        let mut saved = extracted_snapshot();
        saved.extraction_cursor = 0;
        assert!(saved.validate().is_err());
        saved.extraction_cursor = 1;
        saved.quality_cursor = 0;
        assert!(saved.validate().is_err());
        saved.quality_cursor = 1;
        saved.refinement_done = false;
        assert!(saved.validate().is_err());
        saved.refinement_done = true;
        saved.sources[0].session.content_hash.clear();
        assert!(saved.validate().is_err());
    }

    #[test]
    fn resume_cli_accepts_defaults_and_runtime_limits_but_rejects_safety_changes() {
        use clap::Parser;

        #[derive(Parser)]
        struct ResumeCli {
            #[command(flatten)]
            options: BuildArgs,
        }
        let parsed = ResumeCli::try_parse_from([
            "ms",
            "--resume",
            "build-stable-id",
            "--duration",
            "30s",
            "--checkpoint-interval",
            "2s",
        ])
        .unwrap();
        assert_eq!(parsed.options.resume.as_deref(), Some("build-stable-id"));
        assert!(
            ResumeCli::try_parse_from(["ms", "--resume", "build-stable-id", "--no-redact",])
                .is_err()
        );
        assert!(
            ResumeCli::try_parse_from([
                "ms",
                "--resume",
                "build-stable-id",
                "--output",
                "/different-output",
            ])
            .is_err()
        );
    }

    #[test]
    fn legacy_counter_only_checkpoint_does_not_restart_a_build() {
        let mut old = Checkpoint::new("old-build", "build");
        old.phase = "pattern_filtering".into();
        old.set_state("query", "deploy");
        old.set_state("patterns_extracted", "100");
        let error = AutoBuildCheckpoint::restore(&old).unwrap_err();
        assert!(error.to_string().contains("only counters"));
    }
}
