//! ms build - Build skills from CASS sessions
//!
//! This command orchestrates the skill mining pipeline:
//! - Fetch sessions from CASS
//! - Apply redaction and injection filters
//! - Extract patterns and generalize
//! - Synthesize `SkillSpec` and compile SKILL.md
//!
//! When `--guided` is passed, uses the Brenner Method wizard for
//! structured reasoning and high-quality skill extraction.

use std::fs;
use std::io::{self, Write as IoWrite};
use std::path::PathBuf;

use clap::Args;
use serde_json::json;
use tracing::debug;

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::app::AppContext;
use crate::beads::{BeadsClient, IssueStatus, UpdateIssueRequest};
use crate::cass::{
    CassClient, QualityScorer,
    brenner::{BrennerConfig, BrennerWizard, WizardOutput, run_interactive},
};
use crate::cli::output::OutputFormat;
use crate::cm::CmClient;
use crate::core::recovery::{Checkpoint, atomic_write};

#[path = "build_checkpoint.rs"]
mod checkpoint;
use crate::error::{MsError, Result};
use crate::tui::build_tui::run_build_tui_with_wizard;
use checkpoint::{AutoBuildCheckpoint, BuildCandidate, PreparedBuild, QualifiedSource};

// =============================================================================
// BuildSession State Machine
// =============================================================================

/// Phases of the autonomous build process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildPhase {
    /// Searching CASS for matching sessions.
    SearchSessions,
    /// Filtering sessions by quality score.
    QualityFilter,
    /// Extracting patterns from qualified sessions.
    ExtractPatterns,
    /// Filtering patterns by confidence and taint.
    FilterPatterns,
    /// Synthesizing final skill specification.
    Synthesize,
    /// Build completed successfully.
    Complete,
    /// Build failed with an error.
    Failed,
}

impl BuildPhase {
    /// Get the next phase in the pipeline.
    #[must_use]
    pub const fn next(&self) -> Option<Self> {
        match self {
            Self::SearchSessions => Some(Self::QualityFilter),
            Self::QualityFilter => Some(Self::ExtractPatterns),
            Self::ExtractPatterns => Some(Self::FilterPatterns),
            Self::FilterPatterns => Some(Self::Synthesize),
            Self::Synthesize => Some(Self::Complete),
            Self::Complete | Self::Failed => None,
        }
    }

    /// Get phase weight for overall progress calculation.
    const fn weight(&self) -> f64 {
        match self {
            Self::SearchSessions => 0.15,
            Self::QualityFilter => 0.15,
            Self::ExtractPatterns => 0.30,
            Self::FilterPatterns => 0.15,
            Self::Synthesize => 0.25,
            Self::Complete | Self::Failed => 0.0,
        }
    }

    /// Get cumulative weight of all phases before this one.
    const fn cumulative_weight(&self) -> f64 {
        match self {
            Self::SearchSessions => 0.0,
            Self::QualityFilter => 0.15,
            Self::ExtractPatterns => 0.30,
            Self::FilterPatterns => 0.60,
            Self::Synthesize => 0.75,
            Self::Complete => 1.0,
            Self::Failed => 0.0,
        }
    }
}

impl std::fmt::Display for BuildPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::SearchSessions => "search_sessions",
            Self::QualityFilter => "quality_filter",
            Self::ExtractPatterns => "extract_patterns",
            Self::FilterPatterns => "filter_patterns",
            Self::Synthesize => "synthesize",
            Self::Complete => "complete",
            Self::Failed => "failed",
        };
        write!(f, "{name}")
    }
}

/// Quality gates for build validation.
#[derive(Debug, Clone)]
pub struct QualityGates {
    /// Minimum quality score for sessions (0.0-1.0).
    pub min_session_quality: f32,
    /// Minimum confidence for patterns (0.0-1.0).
    pub min_pattern_confidence: f32,
    /// Minimum number of sessions required.
    pub min_sessions: usize,
    /// Minimum number of patterns required.
    pub min_patterns: usize,
}

impl Default for QualityGates {
    fn default() -> Self {
        Self {
            min_session_quality: 0.6,
            min_pattern_confidence: 0.8,
            min_sessions: 3,
            min_patterns: 5,
        }
    }
}

/// Persistent state for resumable builds.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BuildState {
    /// Session IDs that passed quality filter.
    pub qualified_session_ids: Vec<String>,
    /// Number of patterns extracted so far.
    pub patterns_extracted: usize,
    /// Number of patterns after filtering.
    pub patterns_filtered: usize,
}

/// State machine for autonomous build execution.
pub struct BuildSession {
    /// Unique session identifier.
    pub session_id: String,
    /// The CASS query for this build (stored for resume).
    pub query: String,
    /// Current build phase.
    pub phase: BuildPhase,
    /// Progress within current phase (0.0-1.0).
    pub phase_progress: f64,
    /// Quality gates for validation.
    pub gates: QualityGates,
    /// Persistent state for resumption.
    pub state: BuildState,
    /// When this execution attempt started.
    pub started_at: Instant,
    /// Elapsed work from earlier attempts; downtime is excluded.
    elapsed_before: Duration,
    /// Maximum duration for the build (if set).
    pub max_duration: Option<Duration>,
    /// Checkpoint interval for persistence.
    pub checkpoint_interval: Option<Duration>,
    /// Last checkpoint time.
    pub last_checkpoint: Instant,
    /// Checkpoint for persistence.
    checkpoint: Checkpoint,
}

impl BuildSession {
    /// Create a new build session.
    #[must_use]
    pub fn new(query: &str, gates: QualityGates) -> Self {
        let session_id = format!(
            "build-{}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            uuid::Uuid::new_v4().simple(),
        );
        let now = Instant::now();
        let checkpoint = Checkpoint::new(&session_id, "build");

        Self {
            session_id,
            query: query.to_string(),
            phase: BuildPhase::SearchSessions,
            phase_progress: 0.0,
            gates,
            state: BuildState::default(),
            started_at: now,
            elapsed_before: Duration::ZERO,
            max_duration: None,
            checkpoint_interval: None,
            last_checkpoint: now,
            checkpoint,
        }
    }

    /// Set maximum duration for the build.
    #[must_use]
    pub const fn with_max_duration(mut self, duration: Duration) -> Self {
        self.max_duration = Some(duration);
        self
    }

    /// Set checkpoint interval.
    #[must_use]
    pub const fn with_checkpoint_interval(mut self, interval: Duration) -> Self {
        self.checkpoint_interval = Some(interval);
        self
    }

    /// Total execution time across all attempts, excluding time while stopped.
    fn elapsed(&self) -> Duration {
        self.elapsed_before
            .saturating_add(self.started_at.elapsed())
    }

    /// Save inputs and cursor together, then atomically replace the checkpoint envelope.
    fn save_auto_checkpoint(
        &mut self,
        ms_root: &std::path::Path,
        saved: &mut AutoBuildCheckpoint,
    ) -> Result<()> {
        saved.phase = self.phase;
        saved.phase_progress = self.phase_progress;
        saved.elapsed_ms = self.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        self.state.qualified_session_ids = saved
            .sources
            .iter()
            .map(|source| source.candidate_id.clone())
            .collect();
        self.state.patterns_extracted = saved
            .sources
            .iter()
            .take(saved.extraction_cursor)
            .map(|source| source.patterns.len())
            .sum();
        self.state.patterns_filtered = saved.filtered_patterns.len();
        saved.store(&mut self.checkpoint)?;
        self.save_checkpoint(ms_root)
    }

    /// Calculate overall progress (0.0-1.0).
    #[must_use]
    pub fn overall_progress(&self) -> f64 {
        let base = self.phase.cumulative_weight();
        let phase_contribution = self.phase.weight() * self.phase_progress;
        (base + phase_contribution).min(1.0)
    }

    /// Advance to the next phase.
    pub const fn advance_phase(&mut self) {
        if let Some(next) = self.phase.next() {
            self.phase = next;
            self.phase_progress = 0.0;
        }
    }

    /// Mark the build as failed.
    pub const fn fail(&mut self) {
        self.phase = BuildPhase::Failed;
    }

    /// Check if the build has timed out.
    #[must_use]
    pub fn is_timed_out(&self) -> bool {
        if let Some(max_duration) = self.max_duration {
            self.started_at.elapsed() >= max_duration
        } else {
            false
        }
    }

    /// Check if a checkpoint should be saved.
    #[must_use]
    pub fn should_checkpoint(&self) -> bool {
        if let Some(interval) = self.checkpoint_interval {
            self.last_checkpoint.elapsed() >= interval
        } else {
            false
        }
    }

    /// Update the checkpoint with current state.
    fn update_checkpoint(&mut self) {
        let phase_str = self.phase.to_string();
        let progress = self.overall_progress();
        self.checkpoint.update_progress(phase_str, progress);

        // Store state - including query for resume
        self.checkpoint.set_state("query", self.query.clone());
        self.checkpoint.set_state(
            "qualified_sessions",
            self.state.qualified_session_ids.join(","),
        );
        self.checkpoint.set_state(
            "patterns_extracted",
            self.state.patterns_extracted.to_string(),
        );
        self.checkpoint.set_state(
            "patterns_filtered",
            self.state.patterns_filtered.to_string(),
        );
    }

    /// Save checkpoint to disk.
    pub fn save_checkpoint(&mut self, ms_root: &std::path::Path) -> Result<()> {
        self.update_checkpoint();
        self.checkpoint.save(ms_root)?;
        self.last_checkpoint = Instant::now();
        Ok(())
    }

    /// Check if quality gates pass.
    pub fn check_quality_gates(&self) -> std::result::Result<(), String> {
        if self.state.qualified_session_ids.len() < self.gates.min_sessions {
            return Err(format!(
                "Insufficient sessions: {} < {} required",
                self.state.qualified_session_ids.len(),
                self.gates.min_sessions
            ));
        }
        if self.state.patterns_filtered < self.gates.min_patterns {
            return Err(format!(
                "Insufficient patterns: {} < {} required",
                self.state.patterns_filtered, self.gates.min_patterns
            ));
        }
        Ok(())
    }

    /// Get remaining time if duration is set.
    #[must_use]
    pub fn remaining_time(&self) -> Option<Duration> {
        self.max_duration.map(|max| {
            let elapsed = self.started_at.elapsed();
            if elapsed >= max {
                Duration::ZERO
            } else {
                max.checked_sub(elapsed).unwrap()
            }
        })
    }
}

/// Parse a duration string like "4h", "30m", "2h30m", "1h15m30s".
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return Err(MsError::Config("Empty duration string".into()));
    }

    let mut total_secs: u64 = 0;
    let mut current_num = String::new();

    for c in s.chars() {
        if c.is_ascii_digit() {
            current_num.push(c);
        } else {
            if current_num.is_empty() {
                return Err(MsError::Config(format!(
                    "Missing number before '{c}' in duration"
                )));
            }
            let num: u64 = current_num.parse().map_err(|_| {
                MsError::Config(format!("Invalid number in duration: {current_num}"))
            })?;
            current_num.clear();

            match c {
                'h' => total_secs += num * 3600,
                'm' => total_secs += num * 60,
                's' => total_secs += num,
                _ => {
                    return Err(MsError::Config(format!(
                        "Invalid duration unit '{c}'. Use h, m, or s."
                    )));
                }
            }
        }
    }

    // Handle trailing number (e.g., "30" defaults to minutes)
    if !current_num.is_empty() {
        let num: u64 = current_num
            .parse()
            .map_err(|_| MsError::Config(format!("Invalid number in duration: {current_num}")))?;
        // If no unit specified, assume minutes for backwards compatibility
        total_secs += num * 60;
    }

    if total_secs == 0 {
        return Err(MsError::Config("Duration must be greater than zero".into()));
    }

    Ok(Duration::from_secs(total_secs))
}

#[derive(Args, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildArgs {
    /// Build from CASS sessions matching this query
    #[arg(long)]
    pub from_cass: Option<String>,

    /// Filter CASS sessions since a relative time or date (e.g., "7 days")
    #[arg(long)]
    pub since: Option<String>,

    /// Track build progress against a beads issue
    #[arg(long)]
    pub bead_id: Option<String>,

    /// Close bead automatically on successful build (default: true)
    #[arg(long, default_value = "true")]
    pub close_bead_on_success: bool,

    /// Interactive guided build using Brenner Method
    #[arg(long)]
    pub guided: bool,

    /// Use rich TUI interface for guided mode
    #[arg(long)]
    pub tui: bool,

    /// Skill name (required for non-interactive builds)
    #[arg(long)]
    pub name: Option<String>,

    /// Number of sessions to use
    #[arg(long, default_value = "5")]
    pub sessions: usize,

    /// Autonomous build duration (e.g., "4h")
    #[arg(long)]
    pub duration: Option<String>,

    /// Checkpoint interval for long builds
    #[arg(long)]
    pub checkpoint_interval: Option<String>,

    /// Resume saved inputs/options; only duration and checkpoint interval may change
    #[arg(long, conflicts_with_all = [
        "from_cass", "since", "bead_id", "close_bead_on_success", "name", "sessions",
        "with_cm", "min_session_quality", "redaction_report", "no_redact",
        "no_antipatterns", "no_injection_filter", "generalize", "llm_critique",
        "output", "output_spec", "min_confidence", "min_sessions", "min_patterns",
        "resolve_uncertainties",
    ])]
    pub resume: Option<String>,

    /// Seed build with CM (cass-memory) context and rules
    #[arg(long)]
    pub with_cm: bool,

    /// Minimum session quality score (0.0-1.0)
    #[arg(long, default_value = "0.6")]
    pub min_session_quality: f32,

    /// Emit redaction report without building
    #[arg(long)]
    pub redaction_report: bool,

    /// Skip redaction (explicit risk acceptance)
    #[arg(long)]
    pub no_redact: bool,

    /// Skip antipattern/counterexample extraction
    #[arg(long)]
    pub no_antipatterns: bool,

    /// Skip injection filter (explicit risk acceptance)
    #[arg(long)]
    pub no_injection_filter: bool,

    /// Generalization method: "heuristic" or "llm"
    #[arg(long, default_value = "heuristic")]
    pub generalize: String,

    /// Use LLM critique for overgeneralization detection
    #[arg(long)]
    pub llm_critique: bool,

    /// Output directory for generated skill
    #[arg(long, short)]
    pub output: Option<PathBuf>,

    /// Output spec JSON file path
    #[arg(long)]
    pub output_spec: Option<PathBuf>,

    /// Minimum confidence for automatic acceptance
    #[arg(long, default_value = "0.8")]
    pub min_confidence: f32,

    /// Minimum number of sessions required (quality gate)
    #[arg(long)]
    pub min_sessions: Option<usize>,

    /// Minimum number of patterns required (quality gate)
    #[arg(long)]
    pub min_patterns: Option<usize>,

    /// Fully automatic build (no prompts)
    #[arg(long)]
    pub auto: bool,

    /// Resolve pending uncertainties
    #[arg(long)]
    pub resolve_uncertainties: bool,
}

/// CM integration context for build process.
pub struct CmBuildContext {
    /// Rules to seed pattern extraction
    pub seed_rules: Vec<crate::cm::PlaybookRule>,
    /// Anti-patterns for pitfalls section
    pub anti_patterns: Vec<crate::cm::AntiPattern>,
    /// Suggested CASS queries from CM
    pub suggested_queries: Vec<String>,
}

impl CmBuildContext {
    /// Fetch CM context for a topic.
    pub fn fetch(client: &CmClient, topic: &str) -> Result<Option<Self>> {
        if !client.is_available() {
            return Ok(None);
        }

        let context = client.context(topic)?;
        Ok(Some(Self {
            seed_rules: context.relevant_bullets,
            anti_patterns: context.anti_patterns,
            suggested_queries: context.suggested_cass_queries,
        }))
    }
}

// =============================================================================
// Beads Build Integration
// =============================================================================

/// Build completion data for beads updates.
#[derive(Debug, Clone, Serialize)]
pub struct BuildCompletion {
    pub duration_secs: f64,
    pub success: bool,
    pub tests_passed: Option<u32>,
    pub tests_failed: Option<u32>,
    pub tests_skipped: Option<u32>,
    pub coverage_percent: Option<f64>,
    pub error_summary: Option<String>,
}

impl BuildCompletion {
    #[must_use]
    pub const fn success(duration_secs: f64) -> Self {
        Self {
            duration_secs,
            success: true,
            tests_passed: None,
            tests_failed: None,
            tests_skipped: None,
            coverage_percent: None,
            error_summary: None,
        }
    }

    pub fn failure(duration_secs: f64, error: impl Into<String>) -> Self {
        Self {
            duration_secs,
            success: false,
            tests_passed: None,
            tests_failed: None,
            tests_skipped: None,
            coverage_percent: None,
            error_summary: Some(error.into()),
        }
    }

    /// Format as markdown for bead notes.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let mut md = String::new();

        if self.success {
            md.push_str("## Build Succeeded\n\n");
        } else {
            md.push_str("## Build Failed\n\n");
        }

        let human_dur = crate::utils::format::format_duration(self.duration_secs as u64);
        md.push_str(&format!(
            "**Duration:** {:.1}s ({human_dur})\n",
            self.duration_secs
        ));

        if let (Some(p), Some(f), Some(s)) =
            (self.tests_passed, self.tests_failed, self.tests_skipped)
        {
            md.push_str(&format!("**Tests:** {p} passed, {f} failed, {s} skipped\n"));
        }

        if let Some(cov) = self.coverage_percent {
            md.push_str(&format!("**Coverage:** {cov:.1}%\n"));
        }

        if let Some(err) = &self.error_summary {
            md.push_str("\n### Error Summary\n```\n");
            md.push_str(err);
            if !err.ends_with('\n') {
                md.push('\n');
            }
            md.push_str("```\n");
        }

        md
    }
}

/// Tracks build progress in a beads issue.
///
/// When a `bead_id` is provided, this tracker:
/// - Sets the issue to `in_progress` at build start
/// - Closes the issue on successful build
/// - Adds failure notes on build failure (keeps `in_progress`)
pub struct BeadsTracker {
    client: BeadsClient,
    bead_id: String,
    started_at: Instant,
    close_on_success: bool,
}

impl BeadsTracker {
    /// Create a new tracker for the given bead ID.
    ///
    /// Returns None if beads is not available.
    #[must_use]
    pub fn new(bead_id: String, close_on_success: bool) -> Option<Self> {
        let client = BeadsClient::new();
        if !client.is_available() {
            eprintln!(
                "{} beads (br/bd) not available, skipping bead tracking",
                "Warning:"
            );
            return None;
        }
        Some(Self {
            client,
            bead_id,
            started_at: Instant::now(),
            close_on_success,
        })
    }

    /// Mark the bead as `in_progress` at build start.
    pub fn on_start(&self) -> Result<()> {
        if let Ok(agent_name) = std::env::var("MS_AGENT_NAME") {
            if !agent_name.trim().is_empty() {
                let assign_req = UpdateIssueRequest::new()
                    .with_status(IssueStatus::InProgress)
                    .with_assignee(agent_name.trim());
                let _ = self.client.update(&self.bead_id, &assign_req);
            }
        }
        if let Ok(parent_id) = std::env::var("MS_BEAD_PARENT") {
            if !parent_id.trim().is_empty() && self.client.show(&self.bead_id).is_err() {
                let create_req = crate::beads::CreateIssueRequest::new(&self.bead_id)
                    .with_parent(parent_id.trim());
                let _ = self.client.create(&create_req);
            }
        }
        match self
            .client
            .update_status(&self.bead_id, IssueStatus::InProgress)
        {
            Ok(_) => {
                eprintln!("{} {} set to in_progress", "Bead:", self.bead_id);
                Ok(())
            }
            Err(e) => {
                // Non-blocking: log warning but don't fail the build
                eprintln!(
                    "{} failed to update bead {}: {}",
                    "Warning:", self.bead_id, e
                );
                Ok(())
            }
        }
    }

    /// Close the bead on successful build.
    pub fn on_success(&self, skill_name: &str) -> Result<()> {
        let completion = BuildCompletion::success(self.duration_secs());
        if let Err(e) = self.append_completion_note(&completion) {
            eprintln!(
                "{} failed to append completion note for {}: {}",
                "Warning:", self.bead_id, e
            );
        }

        if self.close_on_success {
            let reason = format!("Build successful: {skill_name}");
            let ids: Vec<&str> = self
                .bead_id
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let close_res = if ids.len() > 1 {
                if let [first, second, ..] = ids.as_slice() {
                    let _ = self.client.remove_dependency(first, second);
                }
                self.client.close_batch(&ids).map(|_| ())
            } else {
                self.client.close(&self.bead_id, Some(&reason)).map(|_| ())
            };
            match close_res {
                Ok(()) => {
                    eprintln!(
                        "{} {} closed (build successful: {})",
                        "Bead:", self.bead_id, skill_name
                    );
                    Ok(())
                }
                Err(e) => {
                    eprintln!(
                        "{} failed to close bead {}: {}",
                        "Warning:", self.bead_id, e
                    );
                    Ok(())
                }
            }
        } else {
            eprintln!(
                "{} {} build completed (close disabled: {})",
                "Bead:", self.bead_id, skill_name
            );
            Ok(())
        }
    }

    /// Add failure note on build failure (keeps `in_progress`).
    pub fn on_failure(&self, error: &str) -> Result<()> {
        let completion = BuildCompletion::failure(self.duration_secs(), error);
        match self.append_completion_note(&completion) {
            Ok(()) => {
                eprintln!("{} {} updated with failure note", "Bead:", self.bead_id);
                Ok(())
            }
            Err(e) => {
                eprintln!(
                    "{} failed to update bead {}: {}",
                    "Warning:", self.bead_id, e
                );
                Ok(())
            }
        }
    }

    fn duration_secs(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    fn append_completion_note(&self, completion: &BuildCompletion) -> Result<()> {
        let note = completion.to_markdown();
        let combined = match self.client.show(&self.bead_id) {
            Ok(issue) => {
                if issue.is_ready() {
                    let _ = self
                        .client
                        .update_status(&self.bead_id, IssueStatus::InProgress);
                }
                if let Some(existing) = issue.notes {
                    if existing.trim().is_empty() {
                        note
                    } else {
                        format!("{existing}\n\n{note}")
                    }
                } else {
                    note
                }
            }
            Err(_) => note,
        };

        let req = UpdateIssueRequest::new().with_notes(combined);
        self.client.update(&self.bead_id, &req)?;
        Ok(())
    }
}

/// Parse a `--since` filter string into a UTC cutoff timestamp.
///
/// Accepts RFC3339 timestamps, `YYYY-MM-DD` dates, or relative durations such as
/// `"7 days"`, `"7d"`, `"2 weeks"`, `"24h"`, `"30m"`.
pub fn parse_since_cutoff(since_str: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    let trimmed = since_str.trim();
    if trimmed.is_empty() {
        return Err(MsError::Config("Empty --since value".into()));
    }
    if let Some(ts) = crate::cass::client::parse_session_timestamp(trimmed) {
        return Ok(ts);
    }

    let lower = trimmed.to_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    let (num_str, unit_str) = if tokens.len() == 2 {
        (tokens[0], tokens[1])
    } else if tokens.len() == 1 {
        let s = tokens[0];
        let split_idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        (&s[..split_idx], &s[split_idx..])
    } else {
        return Err(MsError::Config(format!(
            "Invalid --since value '{since_str}'. Expected date or relative duration (e.g., '7 days', '24h')."
        )));
    };

    let amount: i64 = num_str
        .parse()
        .map_err(|_| MsError::Config(format!("Invalid number in --since value '{since_str}'")))?;
    if amount <= 0 {
        return Err(MsError::Config(
            "--since duration must be greater than zero".into(),
        ));
    }

    let delta = match unit_str {
        "d" | "day" | "days" => chrono::Duration::days(amount),
        "w" | "wk" | "wks" | "week" | "weeks" => chrono::Duration::weeks(amount),
        "h" | "hr" | "hrs" | "hour" | "hours" => chrono::Duration::hours(amount),
        "m" | "min" | "mins" | "minute" | "minutes" => chrono::Duration::minutes(amount),
        "s" | "sec" | "secs" | "second" | "seconds" => chrono::Duration::seconds(amount),
        _ => {
            return Err(MsError::Config(format!(
                "Unsupported --since unit '{unit_str}' in '{since_str}'"
            )));
        }
    };

    Ok(chrono::Utc::now() - delta)
}

fn build_cass_client(ctx: &AppContext, args: &BuildArgs) -> Result<CassClient> {
    let since_cutoff = match args.since.as_deref() {
        Some(s) => Some(parse_since_cutoff(s)?),
        None => None,
    };
    Ok(CassClient::from_config(&ctx.config.cass).with_since(since_cutoff))
}

fn build_transformer(
    cass_client: CassClient,
    args: &BuildArgs,
) -> Result<crate::cass::SpecificToGeneralTransformer> {
    let method = args.generalize.trim().to_lowercase();
    if method != "heuristic" && method != "llm" {
        return Err(MsError::Config(format!(
            "Invalid --generalize method '{}': expected 'heuristic' or 'llm'",
            args.generalize
        )));
    }
    let mut transformer = crate::cass::SpecificToGeneralTransformer::new(cass_client);
    if args.llm_critique || method == "llm" {
        transformer = transformer.with_refiner(Box::new(
            crate::cass::transformation::StructuralCritiqueRefiner::new(method == "llm"),
        ));
    }
    Ok(transformer)
}

pub fn run(ctx: &AppContext, args: &BuildArgs) -> Result<()> {
    debug!(target: "build", mode = ?ctx.output_format, "output mode selected");

    // Validate incompatible options
    if args.guided && args.auto {
        return Err(MsError::Config(
            "--guided and --auto are mutually exclusive".into(),
        ));
    }

    // Resume before consulting current CM/settings or creating a new tracking session.
    if let Some(ref session_id) = args.resume {
        return run_resume(ctx, args, session_id);
    }

    // Validate generalization method upfront
    let gen_method = args.generalize.trim().to_lowercase();
    if gen_method != "heuristic" && gen_method != "llm" {
        return Err(MsError::Config(format!(
            "Invalid --generalize method '{}': expected 'heuristic' or 'llm'",
            args.generalize
        )));
    }

    // Validate --since upfront if provided
    if let Some(ref since_str) = args.since {
        let _ = parse_since_cutoff(since_str)?;
    }

    // Handle --redaction-report (emit secret redaction report without building)
    if args.redaction_report {
        return run_redaction_report(ctx, args);
    }

    // Warn about risky flags
    if (args.no_redact || args.no_injection_filter)
        && !args.auto
        && !args.guided
        && ctx.output_format == OutputFormat::Human
    {
        eprintln!(
            "{} Using --no-redact or --no-injection-filter bypasses safety filters.",
            "Warning:"
        );
        eprint!("Continue? [y/N] ");
        io::stdout().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            return Err(MsError::Config("Build cancelled".into()));
        }
    }

    // Initialize CM client if --with-cm flag is set
    let cm_context = if args.with_cm {
        let cm_client = CmClient::from_config(&ctx.config.cm);

        let topic = args
            .from_cass
            .as_deref()
            .or(args.name.as_deref())
            .unwrap_or("general");

        match CmBuildContext::fetch(&cm_client, topic) {
            Ok(Some(cm_ctx)) => {
                if ctx.output_format == OutputFormat::Human {
                    if !cm_ctx.seed_rules.is_empty() {
                        eprintln!(
                            "{} Loaded {} CM rules as seeds",
                            "Info:",
                            cm_ctx.seed_rules.len()
                        );
                    }
                    if !cm_ctx.anti_patterns.is_empty() {
                        eprintln!(
                            "{} Loaded {} anti-patterns for pitfalls",
                            "Info:",
                            cm_ctx.anti_patterns.len()
                        );
                    }
                }
                Some(cm_ctx)
            }
            Ok(None) => {
                if ctx.output_format == OutputFormat::Human {
                    eprintln!(
                        "{} CM not available, proceeding without CM context",
                        "Warning:"
                    );
                }
                None
            }
            Err(e) => {
                if ctx.output_format == OutputFormat::Human {
                    eprintln!("{} Failed to fetch CM context: {e}", "Warning:");
                }
                None
            }
        }
    } else {
        None
    };

    // Initialize beads tracker if bead_id is provided
    let bead_tracker = args
        .bead_id
        .as_ref()
        .and_then(|id| BeadsTracker::new(id.clone(), args.close_bead_on_success));

    // Mark bead as in_progress at build start
    if let Some(ref tracker) = bead_tracker {
        tracker.on_start()?;
    }

    // Handle resolve uncertainties
    if args.resolve_uncertainties {
        return run_resolve_uncertainties(ctx, args);
    }

    // Guided mode uses Brenner wizard
    if args.guided {
        return run_guided(ctx, args, cm_context.as_ref(), bead_tracker);
    }

    // Auto mode
    if args.auto {
        return run_auto(ctx, args, cm_context.as_ref(), bead_tracker);
    }

    // Default: interactive but not guided
    run_interactive_build(ctx, args, cm_context.as_ref(), bead_tracker)
}

/// Emit a secret redaction report across matching CASS sessions without building a skill.
fn run_redaction_report(ctx: &AppContext, args: &BuildArgs) -> Result<()> {
    let query = args.from_cass.as_deref().unwrap_or("*");
    let client = build_cass_client(ctx, args)?;
    let mut sessions_scanned = 0usize;
    let mut sessions_with_secrets = 0usize;
    let mut total_secrets_detected = 0usize;
    let mut by_type: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut masked_samples: Vec<String> = Vec::new();

    if client.is_available() {
        if let Ok(matches) = client.search(query, args.sessions.max(1) * 3) {
            for m in matches.into_iter().take(args.sessions.max(1)) {
                if let Ok(sess) = client.get_session(&m.path) {
                    sessions_scanned += 1;
                    let combined = sess
                        .messages
                        .iter()
                        .map(|msg| msg.content.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let summary = crate::security::secret_scanner::scan_secrets_summary(&combined);
                    if summary.total_count > 0 {
                        sessions_with_secrets += 1;
                        total_secrets_detected += summary.total_count;
                        for (k, v) in summary.by_type {
                            *by_type.entry(k.to_string()).or_insert(0) += v;
                        }
                        if masked_samples.len() < 10 {
                            for sm in crate::security::secret_scanner::scan_secrets(&combined) {
                                if masked_samples.len() < 10 {
                                    masked_samples.push(sm.masked_preview());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let report = json!({
        "status": "redaction_report",
        "query": query,
        "since": args.since,
        "sessions_scanned": sessions_scanned,
        "sessions_with_secrets": sessions_with_secrets,
        "total_secrets_detected": total_secrets_detected,
        "by_type": by_type,
        "masked_samples": masked_samples,
        "redaction_enabled": !args.no_redact,
    });

    if ctx.output_format != OutputFormat::Human {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Redaction Report");
        println!("  Query: {query}");
        if let Some(ref since) = args.since {
            println!("  Since: {since}");
        }
        println!("  Sessions scanned: {sessions_scanned}");
        println!("  Sessions with secrets: {sessions_with_secrets}");
        println!("  Total secrets detected: {total_secrets_detected}");
        println!("  Redaction enabled: {}", !args.no_redact);
    }
    Ok(())
}

/// Run guided build using Brenner Method wizard
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuidedBuildSettings {
    options: BuildArgs,
    cass_config: crate::config::CassConfig,
    cass_data_dir: Option<PathBuf>,
    since_cutoff: Option<chrono::DateTime<chrono::Utc>>,
}

impl GuidedBuildSettings {
    fn client(&self, ctx: &AppContext) -> Result<CassClient> {
        let binary = self
            .cass_config
            .cass_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty());
        if binary.is_none() && !self.cass_config.auto_detect {
            return Err(MsError::CassUnavailable(
                "CASS is disabled in this guided build's saved settings".into(),
            ));
        }
        let mut client = CassClient::with_binary(binary.unwrap_or("cass"))
            .with_session_pattern(&self.cass_config.session_pattern)
            .with_since(self.since_cutoff);
        if let Some(path) = &self.cass_data_dir {
            client = client.with_data_dir(path);
        }
        let gate = crate::security::SafetyGate::from_context(ctx);
        if ctx.config.safety.dcg_bin != std::path::Path::new("dcg")
            || gate.status().dcg_version.is_some()
        {
            client = client.with_safety(gate);
        }
        Ok(client)
    }

    fn from_saved(saved: &crate::cass::brenner::PersistedWizard) -> Result<Self> {
        let settings: Self = serde_json::from_value(saved.context.clone())?;
        let args = &settings.options;
        if !args.guided
            || args.auto
            || args.resume.is_some()
            || args.redaction_report
            || args.resolve_uncertainties
            || args.output.as_ref() != Some(&saved.config.output_dir)
            || args
                .output_spec
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
            || args.sessions != saved.config.max_sessions
            || args.min_session_quality != saved.config.min_quality
            || args.min_confidence != saved.config.min_confidence
            || args.no_redact == saved.redact
            || args.no_injection_filter == saved.filter_injections
            || args.from_cass.as_deref() != Some(saved.checkpoint.query.as_str())
        {
            return Err(MsError::ValidationFailed(
                "Guided checkpoint settings do not match its saved state".into(),
            ));
        }
        Ok(settings)
    }
}

fn run_guided(
    ctx: &AppContext,
    args: &BuildArgs,
    cm_context: Option<&CmBuildContext>,
    tracker: Option<BeadsTracker>,
) -> Result<()> {
    let query = args
        .from_cass
        .clone()
        .unwrap_or_else(|| "skill patterns".to_string());
    let output_dir = checkpoint::absolute_path(&args.output.clone().unwrap_or_else(|| {
        ctx.ms_root.join("builds").join(
            query
                .chars()
                .filter(|character| {
                    character.is_alphanumeric() || *character == '-' || *character == '_'
                })
                .collect::<String>(),
        )
    }))?;
    fs::create_dir_all(&output_dir)?;
    let mut options = args.clone();
    options.from_cass = Some(query.clone());
    options.output = Some(output_dir.clone());
    options.output_spec = args
        .output_spec
        .as_deref()
        .map(checkpoint::absolute_path)
        .transpose()?;
    options.guided = true;
    options.auto = false;
    options.resume = None;
    let mut cass_config = ctx.config.cass.clone();
    if let Some(path) = cass_config.cass_path.as_deref() {
        if std::path::Path::new(path).is_relative() && (path.contains('/') || path.contains('\\')) {
            cass_config.cass_path = Some(
                checkpoint::absolute_path(std::path::Path::new(path))?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    let settings = GuidedBuildSettings {
        options,
        cass_config,
        cass_data_dir: std::env::var_os("CASS_DATA_DIR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .map(|path| checkpoint::absolute_path(&path))
            .transpose()?,
        since_cutoff: args.since.as_deref().map(parse_since_cutoff).transpose()?,
    };
    let config = BrennerConfig {
        min_quality: args.min_session_quality,
        min_confidence: args.min_confidence,
        max_sessions: args.sessions,
        output_dir,
    };
    let wizard = BrennerWizard::new(&query, config)
        .with_safety_options(!args.no_redact, !args.no_injection_filter)
        .with_initial_name(args.name.clone())
        .with_checkpoint_store(ctx.ms_root.clone(), serde_json::to_value(&settings)?)?;
    if ctx.output_format == OutputFormat::Human {
        if let Some(context) = cm_context {
            if !context.suggested_queries.is_empty() {
                eprintln!(
                    "CM suggested queries: {}",
                    context.suggested_queries.join(", ")
                );
            }
        }
    }
    run_guided_wizard(ctx, settings, wizard, tracker, false)
}

fn run_guided_resume(ctx: &AppContext, args: &BuildArgs, envelope: Checkpoint) -> Result<()> {
    if args.auto {
        return Err(MsError::Config(
            "This is a guided checkpoint; resume without --auto".into(),
        ));
    }
    if args.duration.is_some() || args.checkpoint_interval.is_some() {
        return Err(MsError::Config(
            "Guided builds save each decision; duration and interval overrides apply to autonomous builds".into(),
        ));
    }
    let saved = crate::cass::brenner::PersistedWizard::load(&envelope)?;
    let mut settings = GuidedBuildSettings::from_saved(&saved)?;
    settings.options.tui |= args.tui;
    let mut saved = saved;
    saved.context = serde_json::to_value(&settings)?;
    let wizard = BrennerWizard::resume_saved(saved, ctx.ms_root.clone())?;
    let tracker = settings
        .options
        .bead_id
        .as_ref()
        .and_then(|id| BeadsTracker::new(id.clone(), settings.options.close_bead_on_success));
    if !wizard.is_complete() {
        if let Some(tracker) = &tracker {
            tracker.on_start()?;
        }
    }
    run_guided_wizard(ctx, settings, wizard, tracker, true)
}

fn run_guided_wizard(
    ctx: &AppContext,
    settings: GuidedBuildSettings,
    mut wizard: BrennerWizard,
    tracker: Option<BeadsTracker>,
    resumed: bool,
) -> Result<()> {
    use crate::cass::WizardState;

    let id = wizard.checkpoint().id.clone();
    wizard.save_checkpoint()?;
    if ctx.output_format != OutputFormat::Human && !wizard.is_complete() {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "status": if resumed { "wizard_ready" } else { "wizard_started" },
                "checkpoint_id": id,
                "query": wizard.checkpoint().query,
                "phase": wizard.phase_name(),
                "output_dir": wizard.output_dir(),
                "checkpoint_saved": true,
                "resume_command": format!("ms build --resume {id}"),
            }))?
        );
        return Ok(());
    }
    let result = if let WizardState::Complete {
        skill_path,
        manifest_path,
        draft,
        ..
    } = wizard.state()
    {
        WizardOutput::Success {
            skill_path: skill_path.clone(),
            manifest_path: manifest_path.clone(),
            calibration_path: wizard.output_dir().join("calibration.md"),
            draft: draft.clone(),
            manifest_json: wizard.generate_manifest()?,
        }
    } else {
        let client = settings.client(ctx)?;
        let transformer = build_transformer(settings.client(ctx)?, &settings.options)?;
        wizard = wizard.with_transformer(transformer);
        let scorer = QualityScorer::with_defaults();
        if settings.options.tui {
            run_build_tui_with_wizard(wizard, &client, &scorer)?
        } else {
            run_interactive(&mut wizard, &client, &scorer)?
        }
    };
    match result {
        WizardOutput::Success {
            skill_path,
            manifest_path,
            calibration_path,
            draft,
            manifest_json,
        } => {
            let spec = guided_build_spec(&draft);
            crate::core::validation::validate(&spec)?;
            let spec_json = serde_json::to_string_pretty(&spec)?;
            let output_dir = settings
                .options
                .output
                .as_ref()
                .expect("saved wizard output");
            fs::create_dir_all(output_dir)?;
            archive_prior_manifest(&manifest_path, &manifest_json)?;
            let spec_path = output_dir.join("skill.spec.json");
            atomic_write(&spec_path, spec_json.as_bytes())?;
            if let Some(path) = &settings.options.output_spec {
                atomic_write(path, spec_json.as_bytes())?;
            }
            atomic_write(
                &skill_path,
                crate::core::spec_lens::compile_markdown(&spec).as_bytes(),
            )?;
            let calibration = if draft.calibration.is_empty() {
                "# Calibration Notes\n\nNo calibration notes recorded.\n".to_string()
            } else {
                format!(
                    "# Calibration Notes\n\n{}\n",
                    draft
                        .calibration
                        .iter()
                        .map(|note| format!("- {note}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            };
            atomic_write(&calibration_path, calibration.as_bytes())?;
            let evidence_path = output_dir.join("evidence.json");
            let evidence = guided_evidence_index(&draft);
            atomic_write(&evidence_path, &serde_json::to_vec_pretty(&evidence)?)?;
            atomic_write(&manifest_path, manifest_json.as_bytes())?;
            if let Some(tracker) = tracker {
                tracker.on_success(&draft.name)?;
            }
            Checkpoint::remove(&ctx.ms_root, &id)?;
            if ctx.output_format != OutputFormat::Human {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "status":"complete", "checkpoint_id":id, "skill_path":skill_path,
                        "spec_path":spec_path, "manifest_path":manifest_path,
                        "calibration_path":calibration_path, "evidence_path":evidence_path,
                    }))?
                );
            } else {
                println!("\nSuccess: Build complete!");
                println!("  Skill: {}", skill_path.display());
                println!("  Spec: {}", spec_path.display());
                println!("  Manifest: {}", manifest_path.display());
                println!("  Calibration: {}", calibration_path.display());
            }
        }
        WizardOutput::Cancelled {
            reason,
            checkpoint_id,
        } => {
            println!("\nBuild paused: {reason}");
            if let Some(id) = checkpoint_id {
                println!("  Resume with: ms build --resume {id}");
            }
        }
    }
    Ok(())
}

/// Include only source-backed excerpts. Legacy reviewed drafts can still be
/// published, with their missing source references reflected in coverage.
fn guided_evidence_index(
    draft: &crate::cass::BrennerSkillDraft,
) -> crate::core::SkillEvidenceIndex {
    use sha2::{Digest, Sha256};

    let mut index = crate::core::SkillEvidenceIndex::default();
    index.coverage.total_rules = draft.rules.len();
    let mut confidence = 0.0;
    for rule in &draft.rules {
        let refs = index.rules.entry(rule.id.clone()).or_default();
        if let (Some(source), Some(excerpt)) = (&rule.source, rule.evidence.first()) {
            refs.push(crate::core::EvidenceRef {
                session_id: source.session_id.clone(),
                message_range: source.message_range,
                snippet_hash: hex::encode(Sha256::digest(excerpt.as_bytes())),
                excerpt: Some(excerpt.clone()),
                level: crate::core::EvidenceLevel::Excerpt,
                confidence: rule.confidence,
            });
            index.coverage.rules_with_evidence += 1;
            confidence += rule.confidence;
        }
    }
    if index.coverage.rules_with_evidence > 0 {
        index.coverage.avg_confidence = confidence / index.coverage.rules_with_evidence as f32;
    }
    index
}

/// Preserve reviewed rule IDs when publishing a guided draft.
fn guided_build_spec(draft: &crate::cass::BrennerSkillDraft) -> crate::core::SkillSpec {
    use crate::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    let id = draft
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
    let mut spec = SkillSpec::new(
        if id.is_empty() { "guided-skill" } else { &id },
        &draft.name,
    );
    spec.metadata.version = "0.1.0".into();
    spec.metadata.description = draft.description.clone();
    spec.metadata.tags = vec!["brenner-mined".into()];
    let mut rules = SkillSection {
        id: "rules".into(),
        title: "Rules".into(),
        blocks: Vec::new(),
    };
    for rule in &draft.rules {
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
    if !draft.examples.is_empty() {
        spec.sections.push(SkillSection {
            id: "examples".into(),
            title: "Examples".into(),
            blocks: draft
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
        ("avoid", "Avoid When", &draft.avoid_when, BlockType::Pitfall),
        (
            "calibration",
            "Calibration",
            &draft.calibration,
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

/// Preserve pattern identities and typed blocks in the canonical build output.
fn synthesize_build_spec(
    skill_id: &str,
    name: &str,
    description: &str,
    tags: &[String],
    patterns: &[crate::cass::mining::ExtractedPattern],
    refinement_note: Option<&str>,
) -> crate::core::SkillSpec {
    use crate::cass::mining::PatternType;
    use crate::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    let mut spec = SkillSpec::new(skill_id, name);
    spec.metadata.version = "0.1.0".to_string();
    spec.metadata.description = description.to_string();
    spec.metadata.tags = tags.to_vec();
    spec.metadata.tags.sort();
    spec.metadata.tags.dedup();
    let mut sections = std::collections::BTreeMap::<usize, SkillSection>::new();
    let mut ordered: Vec<_> = patterns.iter().collect();
    ordered.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    for pattern in ordered {
        let (rank, section_id, title, block_type) = match &pattern.pattern_type {
            PatternType::CommandPattern { .. } => (0, "commands", "Commands", BlockType::Command),
            PatternType::CodePattern { .. } => (1, "examples", "Examples", BlockType::Code),
            PatternType::WorkflowPattern { .. } => {
                (2, "checklist", "Checklist", BlockType::Checklist)
            }
            PatternType::DecisionPattern { .. } => (3, "decisions", "Decisions", BlockType::Text),
            PatternType::ErrorPattern { .. } => (4, "pitfalls", "Pitfalls", BlockType::Pitfall),
            PatternType::RefactorPattern { .. } => {
                (5, "refactoring", "Refactoring", BlockType::Text)
            }
            PatternType::ConfigPattern { .. } => {
                (6, "configuration", "Configuration", BlockType::Rule)
            }
            PatternType::ToolPattern { .. } => (7, "tools", "Tools", BlockType::Command),
        };
        let content = match &pattern.pattern_type {
            PatternType::CodePattern { language, code, .. } => {
                format!("```{language}\n{code}\n```")
            }
            _ => crate::cass::Pattern::from_extracted(pattern).content,
        };
        sections
            .entry(rank)
            .or_insert_with(|| SkillSection {
                id: section_id.to_string(),
                title: title.to_string(),
                blocks: Vec::new(),
            })
            .blocks
            .push(SkillBlock {
                id: pattern.id.clone(),
                block_type,
                content,
            });
    }
    spec.sections = sections.into_values().collect();
    if let Some(note) = refinement_note.filter(|note| !note.trim().is_empty()) {
        spec.sections.push(SkillSection {
            id: "refinement".to_string(),
            title: "Refinement Notes".to_string(),
            blocks: vec![SkillBlock {
                id: "refinement-note".to_string(),
                block_type: BlockType::Text,
                content: note.to_string(),
            }],
        });
    }
    spec
}

fn redact_build_spec(spec: &mut crate::core::SkillSpec) {
    use crate::security::secret_scanner::redact_secrets;
    spec.metadata.id = redact_secrets(&spec.metadata.id);
    spec.metadata.name = redact_secrets(&spec.metadata.name);
    spec.metadata.description = redact_secrets(&spec.metadata.description);
    for tag in &mut spec.metadata.tags {
        *tag = redact_secrets(tag);
    }
    for section in &mut spec.sections {
        section.title = redact_secrets(&section.title);
        for block in &mut section.blocks {
            block.content = redact_secrets(&block.content);
        }
    }
}

/// Run automatic build (no user interaction).
fn run_auto(
    ctx: &AppContext,
    args: &BuildArgs,
    cm_context: Option<&CmBuildContext>,
    tracker: Option<BeadsTracker>,
) -> Result<()> {
    let query = args
        .from_cass
        .as_deref()
        .filter(|query| !query.is_empty())
        .ok_or_else(|| MsError::Config("--from-cass is required for --auto builds".into()))?;
    let output_dir = args.output.clone().unwrap_or_else(|| {
        ctx.ms_root.join("builds").join(
            query
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                .collect::<String>(),
        )
    });
    let output_dir = checkpoint::absolute_path(&output_dir)?;
    fs::create_dir_all(&output_dir)?;

    let mut options = args.clone();
    options.output = Some(output_dir.clone());
    options.output_spec = args
        .output_spec
        .as_deref()
        .map(checkpoint::absolute_path)
        .transpose()?;
    options.auto = true;
    options.resume = None;
    let mut cass_config = ctx.config.cass.clone();
    if let Some(path) = cass_config.cass_path.as_deref() {
        if std::path::Path::new(path).is_relative() && (path.contains('/') || path.contains('\\')) {
            cass_config.cass_path = Some(
                checkpoint::absolute_path(std::path::Path::new(path))?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    let mut session = BuildSession::new(query, gates_from_args(&options));
    configure_auto_attempt(&mut session, &options)?;
    let mut saved = AutoBuildCheckpoint::new(
        session.session_id.clone(),
        options,
        output_dir,
        cass_config,
        cm_context.is_some(),
    )?;
    session.save_auto_checkpoint(&ctx.ms_root, &mut saved)?;

    if ctx.output_format != OutputFormat::Human {
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "status": "auto_build_started",
                "session_id": session.session_id,
                "query": query,
                "sessions": args.sessions,
                "min_confidence": args.min_confidence,
                "output_dir": saved.output_dir,
                "checkpoint_saved": true,
            }))?
        );
    } else {
        println!("Starting automatic build...");
        println!("  Session: {}", session.session_id);
        println!("  Query: {query}");
        println!("  Output: {}", saved.output_dir.display());
    }
    run_auto_session(ctx, &mut session, &mut saved, tracker)
}

fn gates_from_args(args: &BuildArgs) -> QualityGates {
    QualityGates {
        min_session_quality: args.min_session_quality,
        min_pattern_confidence: args.min_confidence,
        min_sessions: args.min_sessions.unwrap_or(3),
        min_patterns: args.min_patterns.unwrap_or(5),
    }
}

fn configure_auto_attempt(session: &mut BuildSession, args: &BuildArgs) -> Result<()> {
    session.max_duration = args.duration.as_deref().map(parse_duration).transpose()?;
    // Phase boundaries are always durable; this limits lost work within a long phase.
    session.checkpoint_interval = Some(
        args.checkpoint_interval
            .as_deref()
            .map(parse_duration)
            .transpose()?
            .unwrap_or(Duration::from_secs(60)),
    );
    Ok(())
}

fn save_auto_failure(
    ctx: &AppContext,
    session: &mut BuildSession,
    saved: &mut AutoBuildCheckpoint,
    reason: &str,
) -> Result<()> {
    session.fail();
    saved.failure_reason = Some(reason.to_string());
    session.save_auto_checkpoint(&ctx.ms_root, saved)
}

fn output_auto_timeout(
    ctx: &AppContext,
    session: &mut BuildSession,
    saved: &mut AutoBuildCheckpoint,
) -> Result<()> {
    session.save_auto_checkpoint(&ctx.ms_root, saved)?;
    output_timeout(ctx, session, &saved.output_dir)
}

fn source_phase_summary(source: &crate::cass::Session) -> serde_json::Value {
    use crate::cass::mining::SessionPhase;
    let segmented = crate::cass::mining::segment_session(source);
    json!({
        "session_id": source.id,
        "dominant_phase": segmented.dominant_phase().map(|phase| format!("{phase:?}")),
        "segments": segmented.segments.len(),
        "phase_counts": {
            "reconnaissance": segmented.segments_for_phase(SessionPhase::Reconnaissance).len(),
            "change": segmented.segments_for_phase(SessionPhase::Change).len(),
            "validation": segmented.segments_for_phase(SessionPhase::Validation).len(),
            "wrap_up": segmented.segments_for_phase(SessionPhase::WrapUp).len(),
        },
    })
}

/// Continue only unfinished work. Sources and patterns always come from the saved snapshot
/// once their cursor has advanced, even if CASS files or configuration have since changed.
fn run_auto_session(
    ctx: &AppContext,
    session: &mut BuildSession,
    saved: &mut AutoBuildCheckpoint,
    tracker: Option<BeadsTracker>,
) -> Result<()> {
    use crate::cass::mining::{extract_from_session, extract_from_session_unredacted};

    saved.validate()?;
    let args = saved.options.clone();
    let query = args
        .from_cass
        .as_deref()
        .expect("validated checkpoint query");
    let mut cass_client = if matches!(
        session.phase,
        BuildPhase::SearchSessions | BuildPhase::QualityFilter | BuildPhase::ExtractPatterns
    ) {
        let mut client = saved.cass_client()?;
        // Replay keeps the saved CASS inputs, while still enforcing the current
        // machine's configured command guard exactly as CassClient::from_context does.
        let gate = crate::security::SafetyGate::from_context(ctx);
        let custom_dcg = ctx.config.safety.dcg_bin != std::path::Path::new("dcg");
        if custom_dcg || gate.status().dcg_version.is_some() {
            client = client.with_safety(gate);
        }
        if let Ok(cache) =
            crate::cass::FingerprintCache::open(ctx.ms_root.join("cass_fingerprints.db"))
        {
            client = client.with_fingerprint_cache(cache);
        }
        Some(client)
    } else {
        None
    };

    if session.phase == BuildPhase::SearchSessions {
        if session.is_timed_out() {
            return output_auto_timeout(ctx, session, saved);
        }
        debug!(target: "build", stage = "search_sessions", "stage start");
        if ctx.output_format == OutputFormat::Human {
            println!("\nPhase 1: Searching CASS...");
        }
        let client = cass_client.as_ref().expect("search client");
        let search_limit = args
            .sessions
            .checked_mul(3)
            .ok_or_else(|| MsError::Config("--sessions is too large".into()))?;
        let matches = if query == "*" {
            client
                .incremental_sessions(search_limit)
                .ok()
                .filter(|items| !items.is_empty())
                .map_or_else(|| client.search(query, search_limit), Ok)?
        } else {
            client.search(query, search_limit)?
        };
        let marks = super::cross_project::load_session_marks(&ctx.ms_root)?;
        let mut seen = std::collections::HashSet::new();
        for mut matched in matches {
            if !seen.insert(matched.session_id.clone()) {
                continue;
            }
            let mark = marks
                .iter()
                .find(|mark| {
                    [matched.session_id.as_str(), matched.path.as_str()]
                        .contains(&mark.session_id.as_str())
                })
                .map(|mark| mark.mark_type.clone());
            // Search snippets are not needed to replay a fetch, and may contain raw secrets.
            matched.snippet = None;
            saved.candidates.push(BuildCandidate { matched, mark });
        }
        if saved.candidates.is_empty() {
            save_auto_failure(ctx, session, saved, "No matching sessions found")?;
            if let Some(tracker) = &tracker {
                tracker.on_failure("No matching sessions found")?;
            }
            return output_no_sessions(ctx, session, query);
        }
        session.advance_phase();
        session.save_auto_checkpoint(&ctx.ms_root, saved)?;
    }

    if session.phase == BuildPhase::QualityFilter {
        debug!(target: "build", stage = "quality_filter", "stage start");
        let quality_config = crate::cass::QualityConfig {
            min_score: args.min_session_quality,
            ..Default::default()
        };
        let scorer = QualityScorer::new(quality_config.clone());
        if ctx.output_format == OutputFormat::Human {
            println!("\nPhase 2: Filtering and caching source sessions...");
        }
        while saved.quality_cursor < saved.candidates.len() && saved.sources.len() < args.sessions {
            if session.is_timed_out() {
                return output_auto_timeout(ctx, session, saved);
            }
            let candidate = saved.candidates[saved.quality_cursor].clone();
            if candidate.mark.as_deref() == Some("anti_pattern") {
                saved
                    .skipped_sessions
                    .push((candidate.matched.session_id, 0.0));
            } else {
                let client = cass_client.as_ref().expect("quality client");
                let mut source = match client.get_session(&candidate.matched.path) {
                    Ok(source) => source,
                    Err(error) => {
                        // Leave the failing candidate pending; never silently lose a source
                        // merely because CASS went away partway through a long build.
                        session.save_auto_checkpoint(&ctx.ms_root, saved)?;
                        return Err(error);
                    }
                };
                if source.metadata.message_count == 0 {
                    source.metadata.message_count = source.messages.len();
                }
                let already_saved = saved
                    .sources
                    .iter()
                    .any(|prior| prior.session.id == source.id);
                if !already_saved {
                    let mut quality = match ctx.db.get_session_quality(&source.id) {
                        Ok(Some(cached)) if cached.content_hash == source.content_hash => {
                            crate::cass::SessionQuality {
                                score: cached.score,
                                signals: cached.signals,
                                missing: Vec::new(),
                                computed_at: chrono::Utc::now(),
                            }
                        }
                        _ => {
                            let quality = scorer.score(&source);
                            let _ = ctx.db.upsert_session_quality(
                                &crate::storage::sqlite::SessionQualityRecord {
                                    session_id: source.id.clone(),
                                    content_hash: source.content_hash.clone(),
                                    score: quality.score,
                                    signals: quality.signals.clone(),
                                    missing: quality
                                        .missing
                                        .iter()
                                        .map(|signal| signal.description().to_string())
                                        .collect(),
                                    computed_at: quality.computed_at.to_rfc3339(),
                                },
                            );
                            quality
                        }
                    };
                    let exemplary = candidate.mark.as_deref() == Some("exemplary");
                    if exemplary {
                        quality.score = (quality.score + 0.25).min(1.0);
                    }
                    if exemplary || quality.passes_threshold(&quality_config) {
                        // Extract from the original input so redaction cannot erase taint.
                        let extracted = if args.no_redact {
                            extract_from_session_unredacted(&source)
                        } else {
                            extract_from_session(&source)
                        };
                        let patterns = match extracted {
                            Ok(patterns) => patterns,
                            Err(error) => {
                                session.save_auto_checkpoint(&ctx.ms_root, saved)?;
                                return Err(error);
                            }
                        };
                        let phase_summary = source_phase_summary(&source);
                        let clean = crate::cass::mining::without_tainted_messages(
                            &source,
                            args.no_injection_filter,
                        );
                        let cached = if args.no_redact {
                            clean
                        } else {
                            crate::cass::mining::with_secrets_redacted(&clean)
                        };
                        saved.sources.push(QualifiedSource {
                            candidate_id: candidate.matched.session_id,
                            session: cached,
                            quality,
                            patterns,
                            phase_summary,
                        });
                    } else {
                        saved
                            .skipped_sessions
                            .push((candidate.matched.session_id, quality.score));
                    }
                }
            }
            saved.quality_cursor += 1;
            session.phase_progress = saved.quality_cursor as f64 / saved.candidates.len() as f64;
            if session.should_checkpoint() {
                session.save_auto_checkpoint(&ctx.ms_root, saved)?;
            }
        }
        if saved.sources.is_empty() {
            save_auto_failure(ctx, session, saved, "No sessions passed quality threshold")?;
            if let Some(tracker) = &tracker {
                tracker.on_failure("No sessions passed quality threshold")?;
            }
            return output_no_quality(
                ctx,
                session,
                query,
                &saved.skipped_sessions,
                args.min_session_quality,
            );
        }
        session.advance_phase();
        session.save_auto_checkpoint(&ctx.ms_root, saved)?;
    }

    if session.phase == BuildPhase::ExtractPatterns {
        debug!(target: "build", stage = "extract_patterns", "stage start");
        if ctx.output_format == OutputFormat::Human {
            println!("\nPhase 3: Combining saved source patterns...");
        }
        while saved.extraction_cursor < saved.sources.len() {
            if session.is_timed_out() {
                return output_auto_timeout(ctx, session, saved);
            }
            let source = &saved.sources[saved.extraction_cursor];
            saved.patterns.extend(source.patterns.iter().cloned());
            saved.extraction_cursor += 1;
            session.phase_progress = saved.extraction_cursor as f64 / saved.sources.len() as f64;
            if session.should_checkpoint() {
                session.save_auto_checkpoint(&ctx.ms_root, saved)?;
            }
        }
        saved.patterns =
            crate::cass::mining::aggregate_patterns(std::mem::take(&mut saved.patterns))?;
        if saved.patterns.is_empty() {
            save_auto_failure(ctx, session, saved, "No patterns extracted from sessions")?;
            if let Some(tracker) = &tracker {
                tracker.on_failure("No patterns extracted from sessions")?;
            }
            return output_no_patterns(ctx, session, query, saved.sources.len());
        }
        // Generalization is the final CASS-dependent operation. Its result (including
        // an unavailable/insufficient result) is frozen before marking extraction done.
        let simple: Vec<_> = saved
            .patterns
            .iter()
            .filter(|pattern| {
                pattern.confidence >= args.min_confidence
                    && (args.no_injection_filter || pattern.taint_label.is_none())
            })
            .map(crate::cass::Pattern::from_extracted)
            .collect();
        if let Some(top) = simple.first() {
            let draft = crate::cass::synthesis::synthesize_skill(&simple)?;
            let transformer =
                build_transformer(cass_client.take().expect("extraction client"), &args)?;
            let instance = crate::cass::SpecificInstance {
                id: top.id.clone(),
                content: top.content.clone(),
                context: crate::cass::transformation::InstanceContext {
                    file_type: None,
                    project_type: None,
                    tags: draft.tags,
                    description: Some(query.to_string()),
                },
                source: crate::cass::transformation::InstanceSource {
                    session_id: saved.sources[0].session.id.clone(),
                    message_indices: vec![0],
                    observed_at: None,
                },
                is_counter_example: false,
            };
            saved.refinement_note = transformer
                .transform(&instance)
                .ok()
                .map(|generalized| generalized.principle);
        }
        saved.refinement_done = true;
        session.advance_phase();
        session.save_auto_checkpoint(&ctx.ms_root, saved)?;
    }

    if session.phase == BuildPhase::FilterPatterns {
        if session.is_timed_out() {
            return output_auto_timeout(ctx, session, saved);
        }
        debug!(target: "build", stage = "filter_patterns", "stage start");
        saved.filtered_patterns = saved
            .patterns
            .iter()
            .filter(|pattern| {
                pattern.confidence >= args.min_confidence
                    && (args.no_injection_filter || pattern.taint_label.is_none())
            })
            .cloned()
            .collect();
        persist_auto_uncertainties(ctx, session, saved)?;
        session.state.patterns_filtered = saved.filtered_patterns.len();
        if let Err(reason) = session.check_quality_gates() {
            save_auto_failure(ctx, session, saved, &reason)?;
            if let Some(tracker) = &tracker {
                tracker.on_failure(&format!("Quality gate failed: {reason}"))?;
            }
            return output_gate_fail(ctx, session, &reason);
        }
        session.advance_phase();
        session.save_auto_checkpoint(&ctx.ms_root, saved)?;
    }

    if session.phase == BuildPhase::Synthesize {
        if session.is_timed_out() {
            return output_auto_timeout(ctx, session, saved);
        }
        debug!(target: "build", stage = "synthesize", "stage start");
        if saved.prepared.is_none() {
            saved.prepared = Some(prepare_auto_build(session, saved)?);
            // No publication writes occur before these exact bytes are recoverable.
            session.save_auto_checkpoint(&ctx.ms_root, saved)?;
        }
    }

    if !matches!(session.phase, BuildPhase::Synthesize | BuildPhase::Complete) {
        return Err(MsError::ValidationFailed(format!(
            "Build {} cannot resume phase {}: {}",
            session.session_id,
            session.phase,
            saved
                .failure_reason
                .as_deref()
                .unwrap_or("unsupported checkpoint state"),
        )));
    }
    publish_auto_build(saved)?;
    if let Ok(cache) = crate::cass::FingerprintCache::open(ctx.ms_root.join("cass_fingerprints.db"))
    {
        for source in &saved.sources {
            cache.update(&source.session.id, &source.session.content_hash)?;
        }
    }
    session.phase = BuildPhase::Complete;
    session.phase_progress = 1.0;
    session.save_auto_checkpoint(&ctx.ms_root, saved)?;
    if let Some(tracker) = tracker {
        tracker.on_success(&format!("Auto build: {query}"))?;
    }
    Checkpoint::remove(&ctx.ms_root, &session.session_id)?;
    output_auto_complete(ctx, session, saved)
}

/// Stable item identities make a replay after a queue write idempotent.
fn persist_auto_uncertainties(
    ctx: &AppContext,
    session: &BuildSession,
    saved: &AutoBuildCheckpoint,
) -> Result<()> {
    let uncertain: Vec<_> = saved
        .patterns
        .iter()
        .filter(|pattern| {
            pattern.confidence < saved.options.min_confidence
                && pattern.confidence >= 0.3
                && (saved.options.no_injection_filter || pattern.taint_label.is_none())
        })
        .collect();
    if uncertain.is_empty() {
        return Ok(());
    }
    let path = ctx.ms_root.join(".ms").join("uncertainties.json");
    let (queue, mut items) = load_uncertainties(&path)?;
    for pattern in uncertain {
        let id = format!("{}:{}", session.session_id, pattern.id);
        if items.iter().any(|item| item.id == id) {
            continue;
        }
        let item = crate::cass::UncertaintyItem {
            id,
            confidence: pattern.confidence,
            threshold: saved.options.min_confidence,
            reason: crate::cass::UncertaintyReason::InsufficientInstances {
                have: pattern.frequency.max(1) as u32,
                need: 5,
                variance: (1.0 - pattern.confidence).clamp(0.0, 1.0),
            },
            pattern_candidate: pattern.clone(),
            suggested_queries: Vec::new(),
            status: crate::cass::UncertaintyStatus::Pending,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            attempts: Vec::new(),
            critique: None,
            source_instance: None,
            cluster_info: None,
        };
        let id = queue.enqueue(item);
        if let Some(item) = queue.get(&id) {
            items.push(item);
        }
    }
    save_uncertainties(&path, &items)
}

fn prepare_auto_build(
    session: &BuildSession,
    saved: &AutoBuildCheckpoint,
) -> Result<PreparedBuild> {
    use sha2::{Digest, Sha256};

    let args = &saved.options;
    let query = args
        .from_cass
        .as_deref()
        .expect("validated checkpoint query");
    let patterns = &saved.filtered_patterns;
    let patterns_json = serde_json::to_string_pretty(patterns)?;
    let patterns_json = if args.no_redact {
        patterns_json
    } else {
        crate::security::secret_scanner::redact_secrets(&patterns_json)
    };
    let simple_patterns: Vec<_> = patterns
        .iter()
        .map(crate::cass::Pattern::from_extracted)
        .collect();
    let mut draft = crate::cass::synthesis::synthesize_skill(&simple_patterns)?;
    if let Some(name) = &args.name {
        let _ = crate::cass::refinement::refine_skill(&mut draft, &format!("name:{name}"));
    }
    let _ = crate::cass::refinement::refine_skill(&mut draft, "+tag:cass-mined");
    let skill_id = args
        .name
        .as_deref()
        .unwrap_or(query)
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
    let skill_id = if skill_id.is_empty() {
        "auto-synthesized-skill".to_string()
    } else {
        skill_id
    };
    let skill_name = args.name.clone().unwrap_or_else(|| {
        if draft.name.is_empty() {
            query.to_string()
        } else {
            draft.name.clone()
        }
    });
    let skill_desc = if draft.description.is_empty() {
        format!("Auto-synthesized skill for {query}")
    } else {
        draft.description.clone()
    };
    let mut spec = synthesize_build_spec(
        &skill_id,
        &skill_name,
        &skill_desc,
        &draft.tags,
        patterns,
        saved.refinement_note.as_deref(),
    );

    let mut antipattern_error = None;
    if !args.no_antipatterns {
        // These cached sessions were taint-filtered before checkpoint redaction.
        let sources: Vec<_> = saved
            .sources
            .iter()
            .map(|source| source.session.clone())
            .collect();
        match crate::antipatterns::mine_anti_patterns(
            &sources,
            &crate::antipatterns::DefaultDetector::default(),
        ) {
            Ok(mut antipatterns) => {
                for antipattern in &mut antipatterns {
                    crate::antipatterns::link_to_pattern(
                        antipattern,
                        crate::antipatterns::PatternId::new(&skill_id),
                    );
                }
                let section = crate::antipatterns::format_anti_patterns(&antipatterns);
                if !section.is_empty() {
                    let supplemental =
                        crate::core::spec_lens::parse_markdown(&section.to_markdown())?;
                    spec.sections.extend(supplemental.sections);
                }
            }
            Err(error) => {
                tracing::warn!(error = %error, "anti-pattern mining failed during ms build");
                antipattern_error = Some(error.to_string());
            }
        }
    }
    if !args.no_redact {
        redact_build_spec(&mut spec);
    }
    crate::core::validation::validate(&spec)?;
    let spec_json = serde_json::to_string_pretty(&spec)?;
    let markdown = crate::core::spec_lens::compile_markdown(&spec);

    let mut rules = std::collections::BTreeMap::new();
    let mut total_confidence = 0.0_f32;
    let mut ref_count = 0_usize;
    for pattern in patterns {
        let mut references = Vec::new();
        for evidence in &pattern.evidence {
            let first = evidence.message_indices.iter().copied().min().unwrap_or(0) as u32;
            let last = evidence
                .message_indices
                .iter()
                .copied()
                .max()
                .unwrap_or(first as usize) as u32;
            let excerpt = evidence.snippet.as_ref().map(|text| {
                if args.no_redact {
                    text.clone()
                } else {
                    crate::security::secret_scanner::redact_secrets(text)
                }
            });
            let hash = hex::encode(Sha256::digest(
                excerpt.as_deref().unwrap_or(&pattern.id).as_bytes(),
            ));
            let confidence = (pattern.confidence * evidence.relevance.max(0.5)).clamp(0.0, 1.0);
            total_confidence += confidence;
            ref_count += 1;
            references.push(crate::core::EvidenceRef {
                session_id: evidence.session_id.clone(),
                message_range: (first, last),
                snippet_hash: hash,
                level: if excerpt.is_some() {
                    crate::core::EvidenceLevel::Excerpt
                } else {
                    crate::core::EvidenceLevel::Pointer
                },
                excerpt,
                confidence,
            });
        }
        rules.insert(pattern.id.clone(), references);
    }
    let rules_with_evidence = rules
        .values()
        .filter(|references| !references.is_empty())
        .count();
    let evidence = crate::core::SkillEvidenceIndex {
        rules,
        coverage: crate::core::EvidenceCoverage {
            total_rules: patterns.len(),
            rules_with_evidence,
            avg_confidence: if ref_count == 0 {
                0.0
            } else {
                total_confidence / ref_count as f32
            },
        },
    };
    let manifest = json!({
        "version": "1.0.0",
        "session_id": session.session_id,
        "query": query,
        "since": args.since,
        "since_cutoff": saved.since_cutoff,
        "build_type": "auto",
        "generalize": args.generalize,
        "llm_critique": args.llm_critique,
        "sessions_used": saved.sources.iter().map(|source| json!({
            "id": source.session.id,
            "content_hash": source.session.content_hash,
            "quality_score": source.quality.score,
        })).collect::<Vec<_>>(),
        "session_phases": saved.sources.iter().map(|source| &source.phase_summary).collect::<Vec<_>>(),
        "patterns_extracted": patterns.len(),
        "pattern_ir_count": patterns.len(),
        "skill_path": saved.output_dir.join("SKILL.md"),
        "spec_path": saved.output_dir.join("skill.spec.json"),
        "quality_gates": {
            "min_confidence": args.min_confidence,
            "min_session_quality": args.min_session_quality,
            "min_sessions": session.gates.min_sessions,
            "min_patterns": session.gates.min_patterns,
        },
        "cm_context_used": saved.cm_context_used,
        "filters": {
            "redaction_enabled": !args.no_redact,
            "injection_filter_enabled": !args.no_injection_filter,
        },
        "antipattern_error": antipattern_error,
        "created_at": session.checkpoint.created_at.to_rfc3339(),
        "algorithm_version": saved.algorithm_version,
    });
    Ok(PreparedBuild {
        patterns_json,
        spec_json,
        markdown,
        evidence_json: serde_json::to_string_pretty(&evidence)?,
        manifest_json: serde_json::to_string_pretty(&manifest)?,
        antipattern_error,
    })
}

/// Retain the previous completion record without leaving it over a partial replacement.
fn archive_prior_manifest(path: &std::path::Path, expected: &str) -> Result<()> {
    if let Some(previous) = crate::utils::fs::read_optional(path)? {
        if previous != expected {
            let parent = path
                .parent()
                .ok_or_else(|| MsError::Config("Manifest has no parent directory".into()))?;
            let stem = path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("manifest");
            let archived = parent.join(format!(
                "{stem}-before-{}.json",
                uuid::Uuid::new_v4().simple()
            ));
            fs::rename(path, archived)?;
            #[cfg(unix)]
            fs::File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}

fn publish_auto_build(saved: &AutoBuildCheckpoint) -> Result<()> {
    let prepared = saved.prepared.as_ref().ok_or_else(|| {
        MsError::ValidationFailed("Checkpoint has no prepared build artifacts".into())
    })?;
    let spec: crate::core::SkillSpec = serde_json::from_str(&prepared.spec_json)?;
    crate::core::validation::validate(&spec)?;
    if crate::core::spec_lens::compile_markdown(&spec) != prepared.markdown {
        return Err(MsError::ValidationFailed(
            "Checkpoint spec and compiled markdown disagree".into(),
        ));
    }
    fs::create_dir_all(&saved.output_dir)?;
    let manifest_path = saved.output_dir.join("build-manifest.json");
    archive_prior_manifest(&manifest_path, &prepared.manifest_json)?;
    atomic_write(
        &saved.output_dir.join("patterns.json"),
        prepared.patterns_json.as_bytes(),
    )?;
    atomic_write(
        &saved.output_dir.join("skill.spec.json"),
        prepared.spec_json.as_bytes(),
    )?;
    if let Some(path) = &saved.options.output_spec {
        atomic_write(path, prepared.spec_json.as_bytes())?;
    }
    atomic_write(
        &saved.output_dir.join("SKILL.md"),
        prepared.markdown.as_bytes(),
    )?;
    atomic_write(
        &saved.output_dir.join("evidence.json"),
        prepared.evidence_json.as_bytes(),
    )?;
    // The manifest is the completion marker and is deliberately published last.
    atomic_write(
        &saved.output_dir.join("build-manifest.json"),
        prepared.manifest_json.as_bytes(),
    )
}

fn output_auto_complete(
    ctx: &AppContext,
    session: &BuildSession,
    saved: &AutoBuildCheckpoint,
) -> Result<()> {
    let prepared = saved.prepared.as_ref().expect("published build");
    if ctx.output_format != OutputFormat::Human {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "status": "complete",
                "session_id": session.session_id,
                "query": session.query,
                "sessions_used": saved.sources.len(),
                "patterns_extracted": saved.filtered_patterns.len(),
                "progress": session.overall_progress(),
                "elapsed_ms": session.elapsed().as_millis(),
                "remaining_ms": session.remaining_time().map(|duration| duration.as_millis()),
                "output_dir": saved.output_dir,
                "skill_path": saved.output_dir.join("SKILL.md"),
                "spec_path": saved.output_dir.join("skill.spec.json"),
                "patterns_path": saved.output_dir.join("patterns.json"),
                "manifest_path": saved.output_dir.join("build-manifest.json"),
                "antipattern_error": prepared.antipattern_error,
            }))?
        );
    } else {
        if should_use_rich_for_build() {
            println!("\n{}", "─".repeat(terminal_width().clamp(40, 100)));
        }
        println!("\nSuccess: Auto build complete!");
        println!("  Session: {}", session.session_id);
        println!("  Sessions processed: {}", saved.sources.len());
        println!("  Patterns extracted: {}", saved.filtered_patterns.len());
        println!("  Skill: {}", saved.output_dir.join("SKILL.md").display());
    }
    Ok(())
}

/// Output helper for timeout condition.
fn output_timeout(
    ctx: &AppContext,
    session: &mut BuildSession,
    _output_dir: &std::path::Path,
) -> Result<()> {
    // Save final checkpoint before exiting
    session.save_checkpoint(&ctx.ms_root)?;

    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "status": "timeout",
            "session_id": session.session_id,
            "phase": session.phase.to_string(),
            "progress": session.overall_progress(),
            "elapsed_ms": session.elapsed().as_millis(),
            "remaining_ms": session.remaining_time().map(|d| d.as_millis()),
            "checkpoint_saved": true,
            "resume_command": format!("ms build --resume {}", session.session_id),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "\n{} Build timed out at phase: {}",
            "Timeout:", session.phase
        );
        println!("  Progress: {:.0}%", session.overall_progress() * 100.0);
        println!("  Checkpoint saved. Resume with:");
        println!("    ms build --resume {}", session.session_id);
    }
    Ok(())
}

/// Output helper for no sessions found.
fn output_no_sessions(ctx: &AppContext, session: &BuildSession, query: &str) -> Result<()> {
    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "status": "no_sessions",
            "session_id": session.session_id,
            "query": query,
            "message": "No sessions found matching query"
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{} No sessions found matching query: {}", "Error:", query);
    }
    Ok(())
}

/// Output helper for no quality sessions.
fn output_no_quality(
    ctx: &AppContext,
    session: &BuildSession,
    query: &str,
    skipped: &[(String, f32)],
    min_quality: f32,
) -> Result<()> {
    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "status": "no_quality_sessions",
            "session_id": session.session_id,
            "query": query,
            "skipped": skipped.len(),
            "min_quality": min_quality,
            "message": "No sessions passed quality threshold"
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "{} No sessions passed quality threshold (min: {:.0}%)",
            "Error:",
            min_quality * 100.0
        );
        if !skipped.is_empty() {
            println!("  {} sessions were below threshold:", skipped.len());
            for (id, score) in skipped.iter().take(5) {
                println!("    - {} ({:.0}%)", id, score * 100.0);
            }
        }
    }
    Ok(())
}

/// Output helper for no patterns extracted.
fn output_no_patterns(
    ctx: &AppContext,
    session: &BuildSession,
    query: &str,
    sessions_processed: usize,
) -> Result<()> {
    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "status": "no_patterns",
            "session_id": session.session_id,
            "query": query,
            "sessions_processed": sessions_processed,
            "message": "No patterns extracted from sessions"
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{} No patterns extracted from sessions", "Error:");
    }
    Ok(())
}

/// Output helper for quality gate failure.
fn output_gate_fail(ctx: &AppContext, session: &BuildSession, error: &str) -> Result<()> {
    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "status": "quality_gate_failed",
            "session_id": session.session_id,
            "error": error,
            "gates": {
                "min_sessions": session.gates.min_sessions,
                "min_patterns": session.gates.min_patterns,
                "actual_sessions": session.state.qualified_session_ids.len(),
                "actual_patterns": session.state.patterns_filtered,
            },
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{} Quality gate failed: {}", "Error:", error);
        println!(
            "  Required: {} sessions, {} patterns",
            session.gates.min_sessions, session.gates.min_patterns
        );
        println!(
            "  Actual: {} sessions, {} patterns",
            session.state.qualified_session_ids.len(),
            session.state.patterns_filtered
        );
    }
    Ok(())
}

/// Run interactive build (not guided)
fn run_interactive_build(
    ctx: &AppContext,
    args: &BuildArgs,
    cm_context: Option<&CmBuildContext>,
    tracker: Option<BeadsTracker>,
) -> Result<()> {
    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "error": true,
            "code": "interactive_required",
            "message": "Interactive build requires terminal. Use --auto or --guided with robot mode.",
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    println!("{}", "Interactive Build");
    println!();

    if args.from_cass.is_none() {
        println!("Usage: ms build --from-cass <query> [options]");
        println!();
        println!("Options:");
        println!("  --guided              Use Brenner Method wizard");
        println!("  --auto                Fully automatic (no prompts)");
        println!("  --sessions N          Number of sessions to use");
        println!("  --min-confidence N    Minimum confidence threshold");
        println!("  --with-cm             Seed with CM context");
        println!();

        if let Some(cm_ctx) = cm_context {
            if !cm_ctx.suggested_queries.is_empty() {
                println!("{} CM suggested queries:", "Tip:");
                for q in &cm_ctx.suggested_queries {
                    println!("   ms build --guided --from-cass \"{q}\"");
                }
                println!();
            }
        }

        println!("For guided skill mining, use: ms build --guided --from-cass <query>");
        return Ok(());
    }

    // Default to guided for interactive use
    run_guided(ctx, args, cm_context, tracker)
}

/// Resume the exact saved autonomous build, never reconstructing it from CLI defaults.
fn run_resume(ctx: &AppContext, args: &BuildArgs, session_id: &str) -> Result<()> {
    let checkpoint = Checkpoint::load(&ctx.ms_root, session_id)?.ok_or_else(|| {
        MsError::ValidationFailed(format!("No checkpoint found for build {session_id}"))
    })?;
    if checkpoint.operation_type == "wizard" {
        return run_guided_resume(ctx, args, checkpoint);
    }
    if checkpoint.operation_type != "build" {
        return Err(MsError::ValidationFailed(format!(
            "Cannot resume {} checkpoint {session_id} with the autonomous builder",
            checkpoint.operation_type,
        )));
    }
    if args.guided || args.tui {
        return Err(MsError::Config(
            "This checkpoint is autonomous; resume without --guided or --tui".into(),
        ));
    }
    let mut saved = AutoBuildCheckpoint::restore(&checkpoint)?;
    if saved.phase == BuildPhase::Failed {
        return Err(MsError::ValidationFailed(format!(
            "Build {session_id} stopped: {}. Start a new build to change its inputs or quality gates.",
            saved
                .failure_reason
                .as_deref()
                .unwrap_or("terminal build failure"),
        )));
    }
    // Duration is the budget for this attempt, not a reason to immediately time out
    // again because a previous attempt exhausted its budget.
    if let Some(duration) = &args.duration {
        saved.options.duration = Some(duration.clone());
    }
    if let Some(interval) = &args.checkpoint_interval {
        saved.options.checkpoint_interval = Some(interval.clone());
    }
    let query = saved
        .options
        .from_cass
        .as_deref()
        .expect("validated checkpoint query");
    let mut session = BuildSession::new(query, gates_from_args(&saved.options));
    session.session_id = saved.session_id.clone();
    session.phase = saved.phase;
    session.phase_progress = saved.phase_progress;
    session.elapsed_before = Duration::from_millis(saved.elapsed_ms);
    session.checkpoint = checkpoint;
    configure_auto_attempt(&mut session, &saved.options)?;
    session.save_auto_checkpoint(&ctx.ms_root, &mut saved)?;
    let tracker = saved
        .options
        .bead_id
        .as_ref()
        .and_then(|id| BeadsTracker::new(id.clone(), saved.options.close_bead_on_success));
    if session.phase != BuildPhase::Complete {
        if let Some(tracker) = &tracker {
            tracker.on_start()?;
        }
    }

    if ctx.output_format != OutputFormat::Human {
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "status": "resuming",
                "session_id": session.session_id,
                "phase": session.phase.to_string(),
                "progress": session.overall_progress(),
                "output_dir": saved.output_dir,
                "sources_cached": saved.sources.len(),
                "extraction_cursor": saved.extraction_cursor,
            }))?
        );
    } else {
        println!(
            "Resuming build {} at phase {}...",
            session.session_id, session.phase
        );
        println!("  Saved sources: {}", saved.sources.len());
        println!("  Output: {}", saved.output_dir.display());
    }
    run_auto_session(ctx, &mut session, &mut saved, tracker)
}

/// Resolve pending uncertainties
fn run_resolve_uncertainties(ctx: &AppContext, args: &BuildArgs) -> Result<()> {
    use crate::cass::{DefaultResolver, UncertaintyResolver, UncertaintyStatus};

    // Load uncertainty queue from file or create new
    let uncertainties_path = ctx.ms_root.join(".ms").join("uncertainties.json");
    let (queue, items) = load_uncertainties(&uncertainties_path)?;

    // Get counts
    let counts = count_uncertainties(&items);

    // If no pending items, we're done
    if counts.pending == 0 && counts.in_progress == 0 {
        if ctx.output_format != OutputFormat::Human {
            let output = json!({
                "status": "no_pending",
                "message": "No pending uncertainties to resolve",
                "counts": {
                    "pending": counts.pending,
                    "in_progress": counts.in_progress,
                    "resolved": counts.resolved,
                    "rejected": counts.rejected,
                    "needs_human": counts.needs_human,
                    "expired": counts.expired,
                    "total": counts.total(),
                    "active": counts.active(),
                },
                "path": uncertainties_path.display().to_string(),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!("{}", "Uncertainty Queue Status");
            println!();
            println!("  Pending:     0");
            println!("  In Progress: 0");
            println!("  Resolved:    {}", counts.resolved);
            println!("  Rejected:    {}", counts.rejected);
            println!("  Total:       {}", counts.total());
            println!();
            println!("{} No pending uncertainties to resolve", "Info:");
        }
        return Ok(());
    }

    // Display status (only when there are pending items)
    // In robot mode with --auto, we skip the initial status output since
    // we'll output a comprehensive result after resolution completes.
    if ctx.output_format != OutputFormat::Human && !args.auto {
        let output = json!({
            "status": "uncertainty_queue",
            "counts": {
                "pending": counts.pending,
                "in_progress": counts.in_progress,
                "resolved": counts.resolved,
                "rejected": counts.rejected,
                "needs_human": counts.needs_human,
                "expired": counts.expired,
                "total": counts.total(),
                "active": counts.active(),
            },
            "path": uncertainties_path.display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if ctx.output_format == OutputFormat::Human {
        println!("{}", "Uncertainty Queue Status");
        println!();
        println!(
            "  Pending:     {}{}",
            counts.pending,
            if counts.pending > 0 { " ⏳" } else { "" }
        );
        println!("  In Progress: {}", counts.in_progress);
        println!(
            "  Needs Human: {}{}",
            counts.needs_human,
            if counts.needs_human > 0 { " 👤" } else { "" }
        );
        println!("  Resolved:    {} {}", counts.resolved, "[ok]");
        println!("  Rejected:    {}", counts.rejected);
        println!("  Expired:     {}", counts.expired);
        println!("  ──────────────────");
        println!("  Total:       {}", counts.total());
        println!();
    }

    // Get pending items prioritized by Expected Information Gain (EIG) descending
    let pending_items = queue.prioritized_by_eig();

    if ctx.output_format == OutputFormat::Human && !pending_items.is_empty() {
        println!("{}", "Pending Uncertainties (prioritized by EIG):");
        for (i, item) in pending_items.iter().take(10).enumerate() {
            let reason_str = format_uncertainty_reason(&item.reason);
            let description = item
                .pattern_candidate
                .description
                .as_deref()
                .unwrap_or("(no description)");
            println!(
                "  {}. {} ({:.0}% confidence, EIG: {:.3})",
                i + 1,
                description.chars().take(50).collect::<String>(),
                item.confidence * 100.0,
                item.expected_information_gain()
            );
            println!("     Reason: {reason_str}");
            println!("     Queries: {}", item.suggested_queries.len());
            println!("     ID: {}", item.id);
            println!();
        }
        if pending_items.len() > 10 {
            println!("  ... and {} more", pending_items.len() - 10);
        }
    }

    // Auto-resolution flow
    if args.auto && !pending_items.is_empty() {
        if ctx.output_format == OutputFormat::Human {
            println!("\n{} Running auto-resolution...", "Step:");
        }

        let resolver = DefaultResolver::new(args.min_confidence, 5);
        let cass_client = build_cass_client(ctx, args)?;

        let mut resolved_count = 0;
        let mut escalated_count = 0;
        let mut rejected_count = 0;

        for mut item in pending_items {
            // Execute unexecuted queries
            let mut new_sessions = Vec::new();
            for query in &mut item.suggested_queries {
                if query.executed {
                    continue;
                }

                // Execute the CASS query
                let cass_query = query.cass_query.as_ref().unwrap_or(&query.query);
                match cass_client.search(cass_query, 5) {
                    Ok(matches) => {
                        let session_ids: Vec<_> =
                            matches.iter().map(|m| m.session_id.clone()).collect();
                        let relevance_scores: Vec<_> = matches.iter().map(|m| m.score).collect();

                        query.executed = true;
                        query.results = Some(crate::cass::QueryResults {
                            executed_at: chrono::Utc::now(),
                            sessions_found: session_ids.len(),
                            session_ids: session_ids.clone(),
                            relevance_scores,
                            execution_time_ms: 0,
                        });

                        new_sessions.extend(session_ids);

                        if ctx.output_format == OutputFormat::Human {
                            println!(
                                "    Query '{}': {} sessions found",
                                query.query.chars().take(40).collect::<String>(),
                                query.results.as_ref().map_or(0, |r| r.sessions_found)
                            );
                        }
                    }
                    Err(e) => {
                        if ctx.output_format == OutputFormat::Human {
                            eprintln!("    Query failed: {e}");
                        }
                    }
                }
            }

            // Attempt resolution with gathered evidence
            let result = resolver.attempt_resolution(&mut item, &new_sessions);
            let _ = queue.update(item.clone());

            match result {
                crate::cass::ResolutionResult::Resolved(resolution) => {
                    queue.mark_resolved(&item.id, resolution, item.confidence);
                    resolved_count += 1;
                    if ctx.output_format == OutputFormat::Human {
                        println!(
                            "  {} Resolved: {}",
                            "[ok]",
                            item.pattern_candidate
                                .description
                                .as_deref()
                                .unwrap_or(&item.id)
                        );
                    }
                }
                crate::cass::ResolutionResult::NeedsMoreEvidence { .. } => {
                    // Keep in pending state for next round
                    if ctx.output_format == OutputFormat::Human {
                        println!(
                            "  {} Needs more evidence: {}",
                            "[pending]",
                            item.pattern_candidate
                                .description
                                .as_deref()
                                .unwrap_or(&item.id)
                        );
                    }
                }
                crate::cass::ResolutionResult::Escalate { reason } => {
                    item.status = UncertaintyStatus::NeedsHuman {
                        reason: reason.clone(),
                        escalated_at: chrono::Utc::now(),
                    };
                    let _ = queue.update(item.clone());
                    escalated_count += 1;
                    if ctx.output_format == OutputFormat::Human {
                        println!(
                            "  {} Escalated: {} - {}",
                            "[human]",
                            item.pattern_candidate
                                .description
                                .as_deref()
                                .unwrap_or(&item.id),
                            reason
                        );
                    }
                }
                crate::cass::ResolutionResult::Reject { reason } => {
                    queue.mark_rejected(&item.id, &reason);
                    rejected_count += 1;
                    if ctx.output_format == OutputFormat::Human {
                        println!(
                            "  {} Rejected: {} - {}",
                            "[fail]",
                            item.pattern_candidate
                                .description
                                .as_deref()
                                .unwrap_or(&item.id),
                            reason
                        );
                    }
                }
            }
        }

        let updated_items = queue.list(None);
        // Save updated uncertainties
        save_uncertainties(&uncertainties_path, &updated_items)?;

        // Summary
        if ctx.output_format != OutputFormat::Human {
            // Recount after updates
            let final_counts = count_uncertainties(&updated_items);
            let output = json!({
                "status": "resolution_complete",
                "resolved": resolved_count,
                "escalated": escalated_count,
                "rejected": rejected_count,
                "counts_before": {
                    "pending": counts.pending,
                    "in_progress": counts.in_progress,
                    "resolved": counts.resolved,
                    "rejected": counts.rejected,
                    "needs_human": counts.needs_human,
                    "expired": counts.expired,
                    "total": counts.total(),
                },
                "counts_after": {
                    "pending": final_counts.pending,
                    "in_progress": final_counts.in_progress,
                    "resolved": final_counts.resolved,
                    "rejected": final_counts.rejected,
                    "needs_human": final_counts.needs_human,
                    "expired": final_counts.expired,
                    "total": final_counts.total(),
                },
                "path": uncertainties_path.display().to_string(),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!();
            println!("{} Resolution complete", "Done:");
            println!("  Resolved:  {resolved_count}");
            println!("  Escalated: {escalated_count}");
            println!("  Rejected:  {rejected_count}");
        }
    } else if args.auto && pending_items.is_empty() {
        // Auto-resolution requested but no pending items (e.g., only in_progress)
        if ctx.output_format != OutputFormat::Human {
            let output = json!({
                "status": "no_pending_for_auto",
                "message": "Auto-resolution requested but no pending items to process",
                "counts": {
                    "pending": counts.pending,
                    "in_progress": counts.in_progress,
                    "resolved": counts.resolved,
                    "rejected": counts.rejected,
                    "needs_human": counts.needs_human,
                    "expired": counts.expired,
                    "total": counts.total(),
                },
                "path": uncertainties_path.display().to_string(),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!("{} No pending items to auto-resolve", "Info:");
            println!("  {} items are in-progress", counts.in_progress);
        }
    } else if ctx.output_format == OutputFormat::Human {
        // Interactive mode hint (non-auto, non-robot)
        println!("{}", "Options:");
        println!("  Run with --auto to attempt automatic resolution");
        println!("  Use: ms uncertainties resolve <id> for manual resolution");
    }

    Ok(())
}

/// Load uncertainties from JSON file
fn load_uncertainties(
    path: &std::path::Path,
) -> Result<(
    crate::cass::UncertaintyQueue,
    Vec<crate::cass::UncertaintyItem>,
)> {
    use crate::cass::{UncertaintyConfig, UncertaintyItem, UncertaintyQueue};

    let queue = UncertaintyQueue::new(UncertaintyConfig::default())
        .with_query_generator(Box::new(crate::cass::DefaultQueryGenerator::default()));

    if path.exists() {
        let content = fs::read_to_string(path)?;
        let items: Vec<UncertaintyItem> = serde_json::from_str(&content)
            .map_err(|e| MsError::Config(format!("Failed to parse uncertainties file: {e}")))?;
        for item in items {
            let _ = queue.enqueue(item);
        }
        let _ = queue.prune_expired();
        let active_items = queue.list(None);
        Ok((queue, active_items))
    } else {
        Ok((queue, Vec::new()))
    }
}

/// Save uncertainties to JSON file
fn save_uncertainties(
    path: &std::path::Path,
    items: &[crate::cass::UncertaintyItem],
) -> Result<()> {
    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let content = serde_json::to_string_pretty(items)?;
    fs::write(path, content)?;
    Ok(())
}

/// Count uncertainties by status
fn count_uncertainties(items: &[crate::cass::UncertaintyItem]) -> crate::cass::UncertaintyCounts {
    use crate::cass::{UncertaintyCounts, UncertaintyStatus};

    let mut counts = UncertaintyCounts::default();

    for item in items {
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

/// Format uncertainty reason for display
fn format_uncertainty_reason(reason: &crate::cass::UncertaintyReason) -> String {
    use crate::cass::UncertaintyReason;

    match reason {
        UncertaintyReason::InsufficientInstances { have, need, .. } => {
            format!("Insufficient instances ({have}/{need})")
        }
        UncertaintyReason::HighVariance { variance_score, .. } => {
            format!("High variance ({:.0}%)", variance_score * 100.0)
        }
        UncertaintyReason::CounterExampleFound { contradiction, .. } => {
            format!(
                "Counter-example: {}",
                contradiction.chars().take(30).collect::<String>()
            )
        }
        UncertaintyReason::AmbiguousScope { possible_scopes } => {
            format!("Ambiguous scope ({} candidates)", possible_scopes.len())
        }
        UncertaintyReason::UnclearPreconditions { candidates } => {
            format!("Unclear preconditions ({} candidates)", candidates.len())
        }
        UncertaintyReason::UnknownBoundaries { dimension, .. } => {
            format!("Unknown boundaries: {dimension}")
        }
        UncertaintyReason::OvergeneralizationFlagged { critique_summary } => {
            format!(
                "Overgeneralization: {}",
                critique_summary.chars().take(30).collect::<String>()
            )
        }
        UncertaintyReason::ConflictingPatterns { pattern_ids, .. } => {
            format!("Conflicting patterns ({})", pattern_ids.len())
        }
    }
}

/// Check whether the terminal supports rich output for the build command.
fn should_use_rich_for_build() -> bool {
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

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================================
    // BuildPhase Tests
    // =========================================================================

    #[test]
    fn test_build_phase_transitions() {
        // Test the phase transition chain
        assert_eq!(
            BuildPhase::SearchSessions.next(),
            Some(BuildPhase::QualityFilter)
        );
        assert_eq!(
            BuildPhase::QualityFilter.next(),
            Some(BuildPhase::ExtractPatterns)
        );
        assert_eq!(
            BuildPhase::ExtractPatterns.next(),
            Some(BuildPhase::FilterPatterns)
        );
        assert_eq!(
            BuildPhase::FilterPatterns.next(),
            Some(BuildPhase::Synthesize)
        );
        assert_eq!(BuildPhase::Synthesize.next(), Some(BuildPhase::Complete));

        // Terminal states have no next phase
        assert_eq!(BuildPhase::Complete.next(), None);
        assert_eq!(BuildPhase::Failed.next(), None);
    }

    #[test]
    fn test_build_phase_weights_sum_to_one() {
        let phases = [
            BuildPhase::SearchSessions,
            BuildPhase::QualityFilter,
            BuildPhase::ExtractPatterns,
            BuildPhase::FilterPatterns,
            BuildPhase::Synthesize,
        ];

        let total_weight: f64 = phases.iter().map(|p| p.weight()).sum();
        assert!(
            (total_weight - 1.0).abs() < 0.001,
            "Phase weights should sum to 1.0"
        );
    }

    #[test]
    fn test_build_phase_cumulative_weights() {
        // Verify cumulative weights are correct
        assert_eq!(BuildPhase::SearchSessions.cumulative_weight(), 0.0);
        assert!((BuildPhase::QualityFilter.cumulative_weight() - 0.15).abs() < 0.001);
        assert!((BuildPhase::ExtractPatterns.cumulative_weight() - 0.30).abs() < 0.001);
        assert!((BuildPhase::FilterPatterns.cumulative_weight() - 0.60).abs() < 0.001);
        assert!((BuildPhase::Synthesize.cumulative_weight() - 0.75).abs() < 0.001);
        assert!((BuildPhase::Complete.cumulative_weight() - 1.0).abs() < 0.001);
    }

    #[test]
    fn test_build_phase_display() {
        assert_eq!(format!("{}", BuildPhase::SearchSessions), "search_sessions");
        assert_eq!(format!("{}", BuildPhase::QualityFilter), "quality_filter");
        assert_eq!(
            format!("{}", BuildPhase::ExtractPatterns),
            "extract_patterns"
        );
        assert_eq!(format!("{}", BuildPhase::FilterPatterns), "filter_patterns");
        assert_eq!(format!("{}", BuildPhase::Synthesize), "synthesize");
        assert_eq!(format!("{}", BuildPhase::Complete), "complete");
        assert_eq!(format!("{}", BuildPhase::Failed), "failed");
    }

    // =========================================================================
    // QualityGates Tests
    // =========================================================================

    #[test]
    fn test_quality_gates_defaults() {
        let gates = QualityGates::default();
        assert!((gates.min_session_quality - 0.6).abs() < 0.001);
        assert!((gates.min_pattern_confidence - 0.8).abs() < 0.001);
        assert_eq!(gates.min_sessions, 3);
        assert_eq!(gates.min_patterns, 5);
    }

    // =========================================================================
    // BuildSession Tests
    // =========================================================================

    #[test]
    fn test_build_session_new() {
        let session = BuildSession::new("test query", QualityGates::default());

        assert!(session.session_id.starts_with("build-"));
        assert_eq!(session.phase, BuildPhase::SearchSessions);
        assert_eq!(session.phase_progress, 0.0);
        assert!(session.state.qualified_session_ids.is_empty());
        assert_eq!(session.state.patterns_extracted, 0);
        assert_eq!(session.state.patterns_filtered, 0);
    }

    #[test]
    fn test_build_session_overall_progress() {
        let mut session = BuildSession::new("test", QualityGates::default());

        // Initial progress is 0
        assert_eq!(session.overall_progress(), 0.0);

        // At 50% of first phase (SearchSessions, weight 0.15)
        session.phase_progress = 0.5;
        let expected = 0.0 + (0.15 * 0.5); // 0.075
        assert!((session.overall_progress() - expected).abs() < 0.001);

        // Advance to next phase
        session.advance_phase();
        assert_eq!(session.phase, BuildPhase::QualityFilter);
        assert_eq!(session.phase_progress, 0.0);

        // At start of QualityFilter, cumulative is 0.15
        assert!((session.overall_progress() - 0.15).abs() < 0.001);
    }

    #[test]
    fn test_build_session_advance_phase() {
        let mut session = BuildSession::new("test", QualityGates::default());
        session.phase_progress = 0.8; // Some progress in current phase

        session.advance_phase();

        assert_eq!(session.phase, BuildPhase::QualityFilter);
        assert_eq!(session.phase_progress, 0.0); // Reset on advance
    }

    #[test]
    fn test_build_session_fail() {
        let mut session = BuildSession::new("test", QualityGates::default());
        session.phase = BuildPhase::ExtractPatterns;

        session.fail();

        assert_eq!(session.phase, BuildPhase::Failed);
    }

    #[test]
    fn test_build_session_timeout() {
        let session = BuildSession::new("test", QualityGates::default());

        // No duration set, never times out
        assert!(!session.is_timed_out());

        // With duration set
        let session_with_timeout = session.with_max_duration(Duration::from_millis(1));
        // Sleep briefly to ensure timeout
        std::thread::sleep(Duration::from_millis(5));
        assert!(session_with_timeout.is_timed_out());
    }

    #[test]
    fn test_build_session_quality_gates() {
        let mut session = BuildSession::new("test", QualityGates::default());

        // Initially fails quality gates (not enough sessions or patterns)
        assert!(session.check_quality_gates().is_err());

        // Add enough sessions
        session.state.qualified_session_ids =
            vec!["s1".to_string(), "s2".to_string(), "s3".to_string()];
        // Still fails (not enough patterns)
        assert!(session.check_quality_gates().is_err());

        // Add enough patterns
        session.state.patterns_filtered = 5;
        assert!(session.check_quality_gates().is_ok());
    }

    #[test]
    fn test_build_session_remaining_time() {
        let session = BuildSession::new("test", QualityGates::default());

        // No duration set
        assert!(session.remaining_time().is_none());

        // With duration
        let session_with_duration = session.with_max_duration(Duration::from_secs(60));
        let remaining = session_with_duration.remaining_time().unwrap();
        assert!(remaining <= Duration::from_secs(60));
    }

    // =========================================================================
    // parse_duration Tests
    // =========================================================================

    #[test]
    fn test_parse_duration_hours() {
        let dur = parse_duration("4h").unwrap();
        assert_eq!(dur, Duration::from_secs(4 * 3600));
    }

    #[test]
    fn test_parse_duration_minutes() {
        let dur = parse_duration("30m").unwrap();
        assert_eq!(dur, Duration::from_secs(30 * 60));
    }

    #[test]
    fn test_parse_duration_seconds() {
        let dur = parse_duration("45s").unwrap();
        assert_eq!(dur, Duration::from_secs(45));
    }

    #[test]
    fn test_parse_duration_combined() {
        let dur = parse_duration("2h30m").unwrap();
        assert_eq!(dur, Duration::from_secs(2 * 3600 + 30 * 60));

        let dur = parse_duration("1h15m30s").unwrap();
        assert_eq!(dur, Duration::from_secs(3600 + 15 * 60 + 30));
    }

    #[test]
    fn test_parse_duration_bare_number_defaults_to_minutes() {
        let dur = parse_duration("30").unwrap();
        assert_eq!(dur, Duration::from_secs(30 * 60));
    }

    #[test]
    fn test_parse_duration_empty_fails() {
        assert!(parse_duration("").is_err());
    }

    #[test]
    fn test_parse_duration_zero_fails() {
        assert!(parse_duration("0h").is_err());
        assert!(parse_duration("0m").is_err());
    }

    #[test]
    fn test_parse_duration_invalid_unit_fails() {
        assert!(parse_duration("5d").is_err()); // Days not supported
        assert!(parse_duration("5x").is_err());
    }

    #[test]
    fn test_parse_duration_missing_number_fails() {
        // Unit without a preceding number
        let result = parse_duration("h");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Missing number"));

        let result = parse_duration("m");
        assert!(result.is_err());

        // Unit at start of combined duration
        let result = parse_duration("h30m");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_duration_case_insensitive() {
        let dur_lower = parse_duration("2h30m").unwrap();
        let dur_upper = parse_duration("2H30M").unwrap();
        assert_eq!(dur_lower, dur_upper);
    }

    // =========================================================================
    // Checkpoint Integration Tests (Crash + Resume Simulation)
    // =========================================================================

    #[test]
    fn test_build_session_checkpoint_save_and_load() {
        use crate::core::recovery::Checkpoint;

        let temp_dir = tempfile::tempdir().unwrap();
        let ms_root = temp_dir.path();

        // Create a build session and advance through phases
        let mut session = BuildSession::new("test-checkpoint", QualityGates::default());
        session.state.qualified_session_ids = vec!["sess-1".to_string(), "sess-2".to_string()];
        session.state.patterns_extracted = 42;
        session.state.patterns_filtered = 35;
        session.advance_phase(); // -> QualityFilter
        session.phase_progress = 0.75;

        // Save checkpoint
        session.save_checkpoint(ms_root).unwrap();

        // Verify checkpoint exists
        let checkpoint_path = ms_root
            .join("checkpoints")
            .join(format!("{}.json", session.session_id));
        assert!(
            checkpoint_path.exists(),
            "Checkpoint file should be created"
        );

        // Load checkpoint
        let loaded = Checkpoint::load(ms_root, &session.session_id)
            .unwrap()
            .expect("Checkpoint should exist");

        // Verify loaded checkpoint content
        assert_eq!(loaded.operation_type, "build");
        assert_eq!(loaded.phase, "quality_filter");
        assert!(loaded.progress > 0.0);

        // Verify state data including query (critical for resume)
        assert_eq!(loaded.get_state("query"), Some("test-checkpoint"));
        assert_eq!(
            loaded.get_state("qualified_sessions"),
            Some("sess-1,sess-2")
        );
        assert_eq!(loaded.get_state("patterns_extracted"), Some("42"));
        assert_eq!(loaded.get_state("patterns_filtered"), Some("35"));
    }

    #[test]
    fn test_build_session_simulate_crash_and_resume() {
        use crate::core::recovery::Checkpoint;

        let temp_dir = tempfile::tempdir().unwrap();
        let ms_root = temp_dir.path();

        // Simulate a build session that crashes mid-way
        let session_id = {
            let mut session = BuildSession::new("crash-test", QualityGates::default());
            session.state.qualified_session_ids = vec![
                "session-a".to_string(),
                "session-b".to_string(),
                "session-c".to_string(),
            ];
            session.state.patterns_extracted = 100;
            session.advance_phase(); // SearchSessions -> QualityFilter
            session.advance_phase(); // QualityFilter -> ExtractPatterns
            session.phase_progress = 0.5;

            // Save checkpoint before "crash"
            session.save_checkpoint(ms_root).unwrap();

            session.session_id.clone()
        };
        // Session is dropped here (simulating crash)

        // Resume: Load checkpoint and verify state can be recovered
        let loaded = Checkpoint::load(ms_root, &session_id)
            .unwrap()
            .expect("Checkpoint should exist after crash");

        // Verify we can recover the essential state
        assert_eq!(loaded.phase, "extract_patterns");
        assert!(loaded.progress >= 0.30, "Should be past first two phases");

        // Critical: query must be recoverable for resume
        assert_eq!(loaded.get_state("query"), Some("crash-test"));

        let qualified_sessions = loaded.get_state("qualified_sessions").unwrap();
        let session_ids: Vec<&str> = qualified_sessions.split(',').collect();
        assert_eq!(session_ids.len(), 3);
        assert!(session_ids.contains(&"session-a"));
        assert!(session_ids.contains(&"session-b"));
        assert!(session_ids.contains(&"session-c"));

        assert_eq!(loaded.get_state("patterns_extracted"), Some("100"));
    }

    #[test]
    fn test_build_session_checkpoint_interval_tracking() {
        let temp_dir = tempfile::tempdir().unwrap();
        let ms_root = temp_dir.path();

        let mut session = BuildSession::new("interval-test", QualityGates::default())
            .with_checkpoint_interval(Duration::from_millis(10));

        // Initially should not need checkpoint
        assert!(!session.should_checkpoint());

        // Wait for interval to elapse
        std::thread::sleep(Duration::from_millis(15));
        assert!(session.should_checkpoint());

        // Save checkpoint
        session.save_checkpoint(ms_root).unwrap();

        // After saving, should not need checkpoint again immediately
        assert!(!session.should_checkpoint());

        // Wait again
        std::thread::sleep(Duration::from_millis(15));
        assert!(session.should_checkpoint());
    }

    #[test]
    fn test_build_state_serialization() {
        let state = BuildState {
            qualified_session_ids: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            patterns_extracted: 150,
            patterns_filtered: 120,
        };

        let json = serde_json::to_string(&state).unwrap();
        let restored: BuildState = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.qualified_session_ids, state.qualified_session_ids);
        assert_eq!(restored.patterns_extracted, state.patterns_extracted);
        assert_eq!(restored.patterns_filtered, state.patterns_filtered);
    }

    #[test]
    fn test_build_completion_markdown_success() {
        let completion = BuildCompletion {
            duration_secs: 12.3,
            success: true,
            tests_passed: Some(10),
            tests_failed: Some(1),
            tests_skipped: Some(2),
            coverage_percent: Some(87.5),
            error_summary: None,
        };

        let md = completion.to_markdown();
        assert!(md.contains("Build Succeeded"));
        assert!(md.contains("Duration"));
        assert!(md.contains("10 passed, 1 failed, 2 skipped"));
        assert!(md.contains("87.5%"));
        assert!(!md.contains("Error Summary"));
    }

    #[test]
    fn test_build_completion_markdown_failure_includes_error() {
        let completion = BuildCompletion::failure(4.2, "boom");
        let md = completion.to_markdown();
        assert!(md.contains("Build Failed"));
        assert!(md.contains("Duration"));
        assert!(md.contains("Error Summary"));
        assert!(md.contains("boom"));
    }

    #[test]
    fn test_build_completion_markdown_partial_data_no_coverage() {
        // Test that partial data (success with no test counts or coverage) works correctly
        let completion = BuildCompletion::success(5.5);
        let md = completion.to_markdown();
        assert!(md.contains("Build Succeeded"));
        assert!(md.contains("**Duration:** 5.5s"));
        // Should NOT contain test or coverage info when not provided
        assert!(!md.contains("Tests:"));
        assert!(!md.contains("Coverage:"));
        assert!(!md.contains("Error Summary"));
    }

    #[test]
    fn test_build_completion_markdown_partial_tests_no_coverage() {
        // Test with test counts but no coverage
        let completion = BuildCompletion {
            duration_secs: 8.0,
            success: true,
            tests_passed: Some(5),
            tests_failed: Some(0),
            tests_skipped: Some(1),
            coverage_percent: None, // No coverage available
            error_summary: None,
        };
        let md = completion.to_markdown();
        assert!(md.contains("Build Succeeded"));
        assert!(md.contains("5 passed, 0 failed, 1 skipped"));
        assert!(!md.contains("Coverage:"));
    }

    #[test]
    fn test_build_phase_serialization() {
        // Test all phases serialize and deserialize correctly
        let phases = [
            BuildPhase::SearchSessions,
            BuildPhase::QualityFilter,
            BuildPhase::ExtractPatterns,
            BuildPhase::FilterPatterns,
            BuildPhase::Synthesize,
            BuildPhase::Complete,
            BuildPhase::Failed,
        ];

        for phase in phases {
            let json = serde_json::to_string(&phase).unwrap();
            let restored: BuildPhase = serde_json::from_str(&json).unwrap();
            assert_eq!(restored, phase, "Phase {:?} should roundtrip", phase);
        }
    }

    #[test]
    fn test_build_session_progress_at_each_phase() {
        let mut session = BuildSession::new("progress-test", QualityGates::default());

        // Test progress calculation through full pipeline
        let expected_cumulative: &[(BuildPhase, f64)] = &[
            (BuildPhase::SearchSessions, 0.0),
            (BuildPhase::QualityFilter, 0.15),
            (BuildPhase::ExtractPatterns, 0.30),
            (BuildPhase::FilterPatterns, 0.60),
            (BuildPhase::Synthesize, 0.75),
            (BuildPhase::Complete, 1.0),
        ];

        for (expected_phase, expected_progress) in expected_cumulative {
            assert_eq!(session.phase, *expected_phase);
            session.phase_progress = 0.0;
            let progress = session.overall_progress();
            assert!(
                (progress - expected_progress).abs() < 0.01,
                "At {:?}, expected progress {}, got {}",
                expected_phase,
                expected_progress,
                progress
            );

            if session.phase != BuildPhase::Complete {
                session.advance_phase();
            }
        }
    }

    #[test]
    fn test_build_session_does_not_advance_past_complete() {
        let mut session = BuildSession::new("test", QualityGates::default());

        // Advance to complete
        while session.phase != BuildPhase::Complete {
            session.advance_phase();
        }

        // Try to advance past complete
        session.advance_phase();
        assert_eq!(session.phase, BuildPhase::Complete);
        session.advance_phase();
        assert_eq!(session.phase, BuildPhase::Complete);
    }

    #[test]
    fn test_build_session_does_not_advance_past_failed() {
        let mut session = BuildSession::new("test", QualityGates::default());
        session.fail();

        // Try to advance past failed
        session.advance_phase();
        assert_eq!(session.phase, BuildPhase::Failed);
    }

    // =========================================================================
    // Rich Output Tests (bd-27pe)
    // =========================================================================

    // ── 1. test_build_render_progress_stages ─────────────────────────

    #[test]
    fn test_build_render_progress_stages() {
        let mut session = BuildSession::new("progress-render", QualityGates::default());

        // Each stage should produce correct display names
        let stages = [
            (BuildPhase::SearchSessions, "search_sessions"),
            (BuildPhase::QualityFilter, "quality_filter"),
            (BuildPhase::ExtractPatterns, "extract_patterns"),
            (BuildPhase::FilterPatterns, "filter_patterns"),
            (BuildPhase::Synthesize, "synthesize"),
            (BuildPhase::Complete, "complete"),
            (BuildPhase::Failed, "failed"),
        ];

        for (phase, expected_name) in stages {
            session.phase = phase;
            assert_eq!(format!("{}", session.phase), expected_name);
        }
    }

    // ── 2. test_build_render_file_processing ─────────────────────────

    #[test]
    fn test_build_render_file_processing() {
        let mut session = BuildSession::new("file-proc", QualityGates::default());

        // Simulate file processing progress within a phase
        session.phase = BuildPhase::ExtractPatterns;
        session.phase_progress = 0.0;
        let start_progress = session.overall_progress();

        session.phase_progress = 0.5;
        let mid_progress = session.overall_progress();

        session.phase_progress = 1.0;
        let end_progress = session.overall_progress();

        assert!(mid_progress > start_progress, "progress should increase");
        assert!(end_progress > mid_progress, "progress should increase");
    }

    // ── 3. test_build_render_warnings ────────────────────────────────

    #[test]
    fn test_build_render_warnings() {
        // Build warnings should be plain text without ANSI codes
        let warning_msg = format!("{} Using --no-redact bypasses safety.", "Warning:");
        assert!(!warning_msg.contains("\x1b["), "no ANSI in plain output");
        assert!(warning_msg.starts_with("Warning:"));
    }

    // ── 4. test_build_render_errors ──────────────────────────────────

    #[test]
    fn test_build_render_errors() {
        // Error messages should be plain text without ANSI codes
        let error_msg = format!("{} No sessions found matching query: test", "Error:");
        assert!(!error_msg.contains("\x1b["), "no ANSI in plain output");
        assert!(error_msg.starts_with("Error:"));
    }

    // ── 5. test_build_render_summary_success ─────────────────────────

    #[test]
    fn test_build_render_summary_success() {
        let completion = BuildCompletion::success(7.5);
        let md = completion.to_markdown();
        assert!(md.contains("Build Succeeded"));
        assert!(md.contains("7.5s"));
        assert!(!md.contains("Error Summary"));
    }

    // ── 6. test_build_render_summary_failure ─────────────────────────

    #[test]
    fn test_build_render_summary_failure() {
        let completion = BuildCompletion::failure(3.2, "connection refused");
        let md = completion.to_markdown();
        assert!(md.contains("Build Failed"));
        assert!(md.contains("3.2s"));
        assert!(md.contains("connection refused"));
    }

    // ── 7. test_build_render_cache_status ────────────────────────────

    #[test]
    fn test_build_render_cache_status() {
        // Checkpoint save/load represents the caching mechanism
        let session = BuildSession::new("cache-test", QualityGates::default());
        let checkpoint_msg = format!("  {} Checkpoint saved", "[checkpoint]");
        assert!(checkpoint_msg.contains("[checkpoint]"));
        assert!(!checkpoint_msg.contains("\x1b["), "no ANSI in plain output");
        assert!(!session.session_id.is_empty());
    }

    // ── 8. test_build_plain_output_format ────────────────────────────

    #[test]
    fn test_build_plain_output_format() {
        // Plain output for auto build should have no ANSI
        let lines = vec![
            format!("{}", "Starting automatic build..."),
            format!("  Session: build-test"),
            format!("  Query: test query"),
            format!("  Sessions: 5"),
            format!("  Min confidence: 80%"),
        ];
        for line in &lines {
            assert!(!line.contains("\x1b["), "line should have no ANSI: {line}");
        }
    }

    // ── 9. test_build_json_output_format ─────────────────────────────

    #[test]
    fn test_build_json_output_format() {
        // Validate JSON structure for auto build start
        let output = json!({
            "status": "auto_build_start",
            "session_id": "build-20250601-120000",
            "query": "test patterns",
            "sessions": 5,
            "min_confidence": 0.8,
        });
        let json_str = serde_json::to_string_pretty(&output).unwrap();
        assert!(json_str.contains("\"status\": \"auto_build_start\""));
        assert!(json_str.contains("\"session_id\""));
        assert!(json_str.contains("\"query\""));
    }

    // ── 10. test_build_jsonl_progress ────────────────────────────────

    #[test]
    fn test_build_jsonl_progress() {
        // JSONL progress events should be valid single-line JSON
        let events = [
            json!({"phase": "search_sessions", "progress": 0.15}),
            json!({"phase": "quality_filter", "progress": 0.30}),
            json!({"phase": "extract_patterns", "progress": 0.60}),
            json!({"phase": "complete", "progress": 1.0}),
        ];
        for event in &events {
            let line = serde_json::to_string(event).unwrap();
            assert!(!line.contains('\n'), "JSONL must be single-line");
            let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(parsed.get("phase").is_some());
            assert!(parsed.get("progress").is_some());
        }
    }

    // ── 11. test_build_robot_mode_no_ansi ────────────────────────────

    #[test]
    fn test_build_robot_mode_no_ansi() {
        // Robot mode JSON output should contain no ANSI escape sequences
        let output = json!({
            "status": "complete",
            "session_id": "build-test",
            "query": "test",
            "sessions_used": 3,
            "patterns_extracted": 10,
            "progress": 1.0,
            "elapsed_ms": 5000_u64,
        });
        let json_str = serde_json::to_string_pretty(&output).unwrap();
        assert!(
            !json_str.contains("\x1b["),
            "JSON output must not contain ANSI"
        );
    }

    // ── 12. test_build_rich_vs_plain_equivalence ─────────────────────

    #[test]
    fn test_build_rich_vs_plain_equivalence() {
        // Both modes should expose the same data fields
        let session = BuildSession::new("equiv-test", QualityGates::default());

        // Plain mode fields
        let plain_output = format!(
            "Session: {}\nQuery: {}\nPhase: {}\nProgress: {:.0}%",
            session.session_id,
            session.query,
            session.phase,
            session.overall_progress() * 100.0,
        );

        // JSON mode fields
        let json_output = json!({
            "session_id": session.session_id,
            "query": session.query,
            "phase": session.phase.to_string(),
            "progress": session.overall_progress(),
        });

        // Both should contain the same session_id
        assert!(plain_output.contains(&session.session_id));
        assert_eq!(
            json_output["session_id"].as_str().unwrap(),
            session.session_id
        );

        // Both should contain the same query
        assert!(plain_output.contains(&session.query));
        assert_eq!(json_output["query"].as_str().unwrap(), session.query);
    }

    // ── 13. test_build_format_uncertainty_reason ─────────────────────

    #[test]
    fn test_build_format_uncertainty_reason() {
        use crate::cass::UncertaintyReason;

        let reason = UncertaintyReason::InsufficientInstances {
            have: 2,
            need: 5,
            variance: 0.3,
        };
        let formatted = format_uncertainty_reason(&reason);
        assert!(formatted.contains("2/5"));
        assert!(formatted.contains("Insufficient instances"));
    }

    // ── 14. test_build_parse_duration_for_display ────────────────────

    #[test]
    fn test_build_parse_duration_for_display() {
        // Duration parsing feeds into progress display
        let dur = parse_duration("2h30m").unwrap();
        assert_eq!(dur.as_secs(), 2 * 3600 + 30 * 60);

        // Verify it can be displayed
        let display_secs = dur.as_secs_f64();
        let display = format!("{:.1}s", display_secs);
        assert!(display.contains("9000.0s"));
    }

    #[test]
    fn test_parse_since_cutoff_formats() {
        let seven_days = parse_since_cutoff("7 days").unwrap();
        let diff = chrono::Utc::now() - seven_days;
        assert!((diff.num_hours() - 168).abs() <= 1);

        let short_form = parse_since_cutoff("24h").unwrap();
        let diff_h = chrono::Utc::now() - short_form;
        assert!((diff_h.num_hours() - 24).abs() <= 1);

        let iso_date = parse_since_cutoff("2026-10-01").unwrap();
        assert_eq!(iso_date.format("%Y-%m-%d").to_string(), "2026-10-01");

        assert!(parse_since_cutoff("").is_err());
        assert!(parse_since_cutoff("invalid").is_err());
    }

    #[test]
    fn test_build_transformer_validates_generalize_method() {
        let mut args = BuildArgs {
            from_cass: Some("error handling".to_string()),
            since: Some("7 days".to_string()),
            bead_id: None,
            close_bead_on_success: true,
            guided: false,
            tui: false,
            name: None,
            sessions: 5,
            duration: None,
            checkpoint_interval: None,
            resume: None,
            with_cm: false,
            min_session_quality: 0.6,
            redaction_report: false,
            no_redact: false,
            no_antipatterns: false,
            no_injection_filter: false,
            generalize: "llm".to_string(),
            llm_critique: true,
            output: None,
            output_spec: None,
            min_confidence: 0.8,
            min_sessions: None,
            min_patterns: None,
            auto: true,
            resolve_uncertainties: false,
        };
        assert!(build_transformer(CassClient::new(), &args).is_ok());

        args.generalize = "unsupported".to_string();
        assert!(build_transformer(CassClient::new(), &args).is_err());
    }
}
