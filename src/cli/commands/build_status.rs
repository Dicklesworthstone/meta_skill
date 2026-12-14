//! Read-only discovery of durable builds. Inspection uses the same snapshot
//! validators as resume without opening stores, invoking CASS, or exposing
//! cached transcripts, credentials, extracted rules, or publication payloads.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use super::{AutoBuildCheckpoint, BuildPhase, GuidedBuildSettings};
use crate::cass::WizardState;
use crate::cass::brenner::PersistedWizard;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::recovery::Checkpoint;
use crate::error::{MsError, Result};

const MAX_CHECKPOINT_BYTES: u64 = 128 * 1024 * 1024;
const SNAPSHOT_NOTE: &str = "Saved checkpoints only; process activity is not tracked. Resume revalidates the snapshot and current publication conditions. Completed single-topic builds normally remove their checkpoint; batch summaries retain their topic outcomes.";

#[derive(Subcommand, Debug, Clone, Serialize, Deserialize)]
pub enum BuildCommand {
    /// List saved autonomous, multi-topic and guided builds, including damaged checkpoints
    List(BuildListArgs),
    /// Inspect saved inputs, progress and resumability without running the build
    Status(BuildStatusArgs),
}

#[derive(Args, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildListArgs {
    /// Maximum saved builds to display, newest checkpoint first
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub limit: u32,
    /// Number of saved builds to skip
    #[arg(long, default_value_t = 0)]
    pub offset: u32,
}

#[derive(Args, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildStatusArgs {
    /// Exact session ID reported by build list or the original build
    pub session_id: String,
}

#[derive(Debug, Serialize)]
pub(in crate::cli::commands) struct BuildReport {
    status: &'static str,
    ms_root: String,
    note: &'static str,
    total: usize,
    offset: u32,
    next_offset: Option<usize>,
    builds: Vec<BuildSummary>,
}

#[derive(Debug, Serialize)]
struct BuildSummary {
    session_id: String,
    mode: Option<&'static str>,
    state: &'static str,
    phase: Option<String>,
    progress: Option<f64>,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
    topic: Option<String>,
    name: Option<String>,
    output_dir: Option<String>,
    elapsed_ms: Option<u64>,
    counts: BTreeMap<&'static str, usize>,
    resume_supported: bool,
    resume: Option<ResumeAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_build_arguments: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_parent: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    topics: Vec<BatchTopicSummary>,
    diagnostic: Option<String>,
}

/// Inspection deliberately exposes progress and publication identity without
/// replaying a child or serializing its cached inputs and provider responses.
#[derive(Debug, Serialize)]
struct BatchTopicSummary {
    topic: String,
    session_id: String,
    state: &'static str,
    output_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    skill_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<String>,
}

/// Separate arguments and environment can be passed to a process API, even
/// when a workspace path contains shell syntax. No shell command is generated.
#[derive(Debug, Serialize)]
struct ResumeAction {
    program: &'static str,
    args: Vec<String>,
    env: BTreeMap<&'static str, String>,
}

impl BuildSummary {
    fn unavailable(id: &str, error: &MsError) -> Self {
        Self {
            session_id: public_text(id),
            mode: None,
            state: "invalid",
            phase: None,
            progress: None,
            created_at: None,
            updated_at: None,
            topic: None,
            name: None,
            output_dir: None,
            elapsed_ms: None,
            counts: BTreeMap::new(),
            resume_supported: false,
            resume: None,
            mcp_build_arguments: None,
            batch_parent: None,
            topics: Vec::new(),
            diagnostic: Some(public_text(&error.to_string())),
        }
    }
}

fn invalid(message: impl Into<String>) -> MsError {
    MsError::ValidationFailed(message.into())
}

fn public_text(value: &str) -> String {
    crate::security::secret_scanner::redact_secrets(value)
        .chars()
        .filter(|c| !c.is_control())
        .take(1024)
        .collect()
}

fn checkpoint_directory(root: &Path) -> Result<bool> {
    match fs::symlink_metadata(root.join("checkpoints")) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(invalid("The checkpoint directory must be a real directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn read_checkpoint(root: &Path, id: &str) -> Result<Checkpoint> {
    Checkpoint::sanitize_operation_id(id)?;
    if !id
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        return Err(invalid(
            "Build session IDs may contain only letters, digits, '-', '_' and '.'",
        ));
    }
    if !checkpoint_directory(root)? {
        return Err(invalid(format!("No checkpoint found for build {id}")));
    }
    let path = root.join("checkpoints").join(format!("{id}.json"));
    let metadata = fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            invalid(format!("No checkpoint found for build {id}"))
        } else {
            error.into()
        }
    })?;
    if !metadata.is_file() {
        return Err(invalid(
            "A build checkpoint must be a regular file, not a link or directory",
        ));
    }
    if metadata.len() > MAX_CHECKPOINT_BYTES {
        return Err(invalid("Checkpoint exceeds the 128 MiB inspection limit"));
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)?
        .take(MAX_CHECKPOINT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err(invalid("Checkpoint exceeds the 128 MiB inspection limit"));
    }
    let checkpoint: Checkpoint = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("Cannot parse build checkpoint: {error}")))?;
    checkpoint.validate()?;
    if checkpoint.operation_id != id {
        return Err(invalid("Checkpoint identity does not match its filename"));
    }
    Ok(checkpoint)
}

fn summarize(root: &Path, id: &str) -> Result<BuildSummary> {
    let envelope = read_checkpoint(root, id)?;
    let mut summary = BuildSummary {
        session_id: id.to_string(),
        mode: None,
        state: "resumable",
        phase: Some(envelope.phase.clone()),
        progress: None,
        created_at: Some(envelope.created_at),
        updated_at: Some(envelope.updated_at),
        topic: None,
        name: None,
        output_dir: None,
        elapsed_ms: None,
        counts: BTreeMap::new(),
        resume_supported: true,
        resume: None,
        mcp_build_arguments: None,
        batch_parent: None,
        topics: Vec::new(),
        diagnostic: None,
    };
    match envelope.operation_type.as_str() {
        "build" => {
            let saved = AutoBuildCheckpoint::restore(&envelope)?;
            if saved.mcp && saved.phase != BuildPhase::Failed {
                summary.mcp_build_arguments = Some(serde_json::json!({"resume": id}));
            }
            summary.mode = Some("auto");
            summary.topic = saved.options.from_cass.as_deref().map(public_text);
            summary.name = saved.options.name.as_deref().map(public_text);
            summary.output_dir = Some(public_text(&saved.output_dir.to_string_lossy()));
            summary.elapsed_ms = Some(saved.elapsed_ms);
            summary.progress = Some(
                (saved.phase.cumulative_weight() + saved.phase.weight() * saved.phase_progress)
                    .min(1.0),
            );
            summary.counts = BTreeMap::from([
                ("candidates", saved.candidates.len()),
                ("candidates_processed", saved.quality_cursor),
                ("sources_cached", saved.sources.len()),
                ("counterexamples_cached", saved.counterexamples.len()),
                ("sources_extracted", saved.extraction_cursor),
                ("patterns_extracted", saved.patterns.len()),
                ("patterns_accepted", saved.filtered_patterns.len()),
            ]);
            if saved.options.llm_extract {
                summary.counts.extend([
                    ("model_extraction_completed", saved.model_extraction.len()),
                    (
                        "model_extraction_patterns",
                        saved.model_patterns()?.values().map(Vec::len).sum(),
                    ),
                ]);
                match saved.extraction_batches() {
                    Ok(batches) => {
                        summary
                            .counts
                            .insert("model_extraction_batches", batches.len());
                    }
                    Err(error) => {
                        // Preserve access to a valid frozen snapshot even when
                        // its transcript cannot fit the provider input limits.
                        summary.diagnostic = Some(public_text(&error.to_string()));
                    }
                }
            }
            if let Some(review) = &saved.model_review {
                let (total, decisions, accepted, deferred) = review.counts()?;
                summary.counts.extend([
                    ("model_guidance_total", total),
                    ("model_decisions", decisions),
                    ("model_accepted", accepted),
                    ("model_deferred", deferred),
                ]);
            }
            if saved.phase == BuildPhase::Failed {
                summary.state = "failed";
                summary.resume_supported = false;
                summary.diagnostic = Some(public_text(
                    saved.failure_reason.as_deref().unwrap_or(
                        "Terminal build failure; start a new build to change its inputs or quality gates.",
                    ),
                ));
            } else if saved.phase == BuildPhase::Complete {
                summary.state = "finalization_pending";
            } else if saved.prepared.is_some() {
                summary.state = "publication_pending";
            }
            if let Some(parent) = &saved.batch_parent {
                // The parent owns advancement to the next topic and records
                // the result before retiring its child's checkpoint.
                summary.batch_parent = Some(public_text(parent));
                summary.resume_supported = true;
                summary.mcp_build_arguments = None;
            }
        }
        "build_batch" => {
            let saved = super::batch::BatchCheckpoint::restore(&envelope)?;
            summary.mode = Some("batch");
            summary.output_dir = Some(public_text(&saved.output_dir.to_string_lossy()));
            summary.elapsed_ms = Some(saved.elapsed_ms);
            summary.counts = saved.summary_counts();
            let settled = saved.jobs.iter().filter(|job| job.result.is_some()).count();
            summary.progress = Some(settled as f64 / saved.jobs.len().max(1) as f64);
            summary.resume_supported = !saved.is_complete();
            summary.state = if saved.is_complete() {
                if saved.jobs.iter().all(|job| {
                    job.result
                        .as_ref()
                        .and_then(|result| result["status"].as_str())
                        == Some("complete")
                }) {
                    "complete"
                } else {
                    "complete_with_failures"
                }
            } else {
                "resumable"
            };
            summary.diagnostic = saved.pause_reason.as_deref().map(public_text);
            summary.topics = saved
                .jobs
                .iter()
                .map(|job| {
                    let result = job.result.as_ref();
                    let state = match result {
                        None => "pending",
                        Some(value) if value["status"] == "complete" => "complete",
                        Some(_) => "failed",
                    };
                    BatchTopicSummary {
                        topic: public_text(&job.topic),
                        session_id: public_text(&job.child_id),
                        state,
                        output_dir: public_text(&job.output_dir.to_string_lossy()),
                        skill_id: result
                            .and_then(|value| value["skill_id"].as_str())
                            .map(public_text),
                        diagnostic: result
                            .and_then(|value| {
                                value["error"]
                                    .as_str()
                                    .or_else(|| value["message"].as_str())
                            })
                            .map(public_text),
                    }
                })
                .collect();
        }
        "wizard" => {
            let saved = PersistedWizard::load(&envelope)?;
            let settings = GuidedBuildSettings::from_saved(&saved)?;
            summary.mode = Some("guided");
            summary.topic = Some(public_text(&saved.checkpoint.query));
            summary.name = saved.initial_name.as_deref().map(public_text);
            summary.output_dir = Some(public_text(&saved.config.output_dir.to_string_lossy()));
            summary
                .counts
                .insert("uncertainties", saved.uncertainties.len());
            match &saved.checkpoint.state {
                WizardState::SessionSelection {
                    results, selected, ..
                } => {
                    summary.counts.insert("candidates", results.len());
                    summary.counts.insert("sessions_selected", selected.len());
                }
                WizardState::MoveExtraction {
                    sessions,
                    moves,
                    current_session_idx,
                } => {
                    summary.counts.insert("sessions_selected", sessions.len());
                    summary
                        .counts
                        .insert("session_cursor", *current_session_idx);
                    summary.counts.insert("moves_extracted", moves.len());
                }
                WizardState::ThirdAlternativeGuard {
                    moves,
                    flagged_indices,
                    current_idx,
                } => {
                    summary.counts.insert("moves_extracted", moves.len());
                    summary
                        .counts
                        .insert("reviews_required", flagged_indices.len());
                    summary.counts.insert("review_cursor", *current_idx);
                }
                WizardState::SkillFormalization { draft, .. }
                | WizardState::MaterializationTest { draft, .. } => {
                    summary.counts.insert("rules", draft.rules.len());
                }
                WizardState::Complete { draft, .. } => {
                    summary.counts.insert("rules", draft.rules.len());
                    summary.state = "publication_pending";
                }
                WizardState::Cancelled { .. } => {
                    return Err(invalid("Cancelled wizard has no resumable state"));
                }
            }
            if settings.prepared.is_some() {
                summary.state = "publication_pending";
            }
            if matches!(saved.checkpoint.state, WizardState::Complete { .. })
                && super::model_refinement_requested(&settings.options)
            {
                // Resume constructs an in-memory wizard without saving it or
                // connecting to CASS or a model provider. A completed draft
                // must retain the exact reviews required by publication.
                crate::cass::brenner::BrennerWizard::resume_saved(saved, root.to_path_buf())?
                    .validate_completed_model_reviews()?;
            }
        }
        _ => {
            return Err(invalid(
                "This checkpoint is not an autonomous, multi-topic or guided build",
            ));
        }
    }
    if summary.resume_supported {
        summary.resume = Some(ResumeAction {
            program: "ms",
            args: vec![
                "build".into(),
                "--resume".into(),
                summary.batch_parent.as_deref().unwrap_or(id).into(),
            ],
            env: BTreeMap::from([(
                "MS_ROOT",
                super::checkpoint::absolute_path(root)?
                    .to_string_lossy()
                    .into_owned(),
            )]),
        });
    }
    Ok(summary)
}

/// Sort newest first and deserialize only the requested page. Damaged entries
/// remain visible alongside valid checkpoints without retaining their payloads.
pub(in crate::cli::commands) fn inspect(
    root: &Path,
    session_id: Option<&str>,
    limit: u32,
    offset: u32,
) -> Result<BuildReport> {
    if !(1..=1000).contains(&limit) {
        return Err(invalid("Build status limit must be between 1 and 1000"));
    }
    if session_id.is_some() && offset != 0 {
        return Err(invalid("An exact build status cannot have an offset"));
    }
    let mut report = BuildReport {
        status: "ok",
        ms_root: super::checkpoint::absolute_path(root)?
            .to_string_lossy()
            .into_owned(),
        note: SNAPSHOT_NOTE,
        total: 0,
        offset,
        next_offset: None,
        builds: Vec::new(),
    };
    if let Some(id) = session_id {
        report
            .builds
            .push(summarize(root, id).map_err(|error| invalid(public_text(&error.to_string())))?);
        report.total = 1;
        return Ok(report);
    }
    if !checkpoint_directory(root)? {
        return Ok(report);
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(root.join("checkpoints"))? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if id.starts_with('.') {
            continue;
        }
        let modified = fs::symlink_metadata(&path)
            .and_then(|meta| meta.modified())
            .ok();
        entries.push((id.to_string(), modified));
    }
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    report.total = entries.len();
    for (id, _) in entries
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
    {
        report.builds.push(
            summarize(root, &id).unwrap_or_else(|error| BuildSummary::unavailable(&id, &error)),
        );
    }
    let next = offset as usize + report.builds.len();
    report.next_offset = (next < report.total).then_some(next);
    Ok(report)
}

pub fn run_inspection(root: &Path, format: OutputFormat, command: &BuildCommand) -> Result<()> {
    let report = match command {
        BuildCommand::List(args) => inspect(root, None, args.limit, args.offset)?,
        BuildCommand::Status(args) => inspect(root, Some(&args.session_id), 1, 0)?,
    };
    if !matches!(format, OutputFormat::Human | OutputFormat::Plain) {
        return emit_json_for_format(&report, format);
    }
    println!(
        "Saved builds: {} (showing {})",
        report.total,
        report.builds.len()
    );
    println!("{SNAPSHOT_NOTE}");
    for build in report.builds {
        println!("\n{}  [{}]", public_text(&build.session_id), build.state);
        if let Some(topic) = build.topic {
            println!("  Topic: {topic}");
        }
        if let Some(parent) = build.batch_parent {
            println!("  Batch: {parent}");
        }
        if let Some(phase) = build.phase {
            println!("  Phase: {phase}");
        }
        if let Some(progress) = build.progress {
            println!("  Progress: {:.0}%", progress * 100.0);
        }
        if let Some(output) = build.output_dir {
            println!("  Output: {output}");
        }
        for (name, count) in build.counts {
            println!("  {name}: {count}");
        }
        for topic in build.topics {
            println!(
                "  Topic: {} [{}] ({})",
                topic.topic, topic.state, topic.session_id
            );
            if let Some(skill) = topic.skill_id {
                println!("    Indexed skill: {skill}");
            }
            if let Some(diagnostic) = topic.diagnostic {
                println!("    {diagnostic}");
            }
        }
        if let Some(diagnostic) = build.diagnostic {
            println!("  {diagnostic}");
        }
        if let Some(action) = build.resume {
            println!("  Resume: ms {}", action.args.join(" "));
        }
    }
    if let Some(offset) = report.next_offset {
        println!("\nMore saved builds: ms build list --offset {offset}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn saved_auto(root: &Path, id: &str) -> AutoBuildCheckpoint {
        let cli = crate::cli::Cli::parse_from([
            "ms",
            "build",
            "--auto",
            "--from-cass",
            "recovery practices",
        ]);
        let crate::cli::Commands::Build(mut options) = cli.command else {
            panic!("build command");
        };
        let output = root.join("output");
        options.output = Some(output.clone());
        AutoBuildCheckpoint::new(
            id.into(),
            options,
            output,
            crate::config::CassConfig::default(),
            None,
        )
        .unwrap()
    }

    fn save(root: &Path, saved: &AutoBuildCheckpoint) -> Checkpoint {
        let mut envelope = Checkpoint::new(&saved.session_id, "build");
        envelope.update_progress(saved.phase.to_string(), 0.0);
        saved.store(&mut envelope).unwrap();
        envelope.save(root).unwrap();
        envelope
    }

    #[test]
    fn status_uses_validated_snapshot_and_never_exposes_saved_payloads() {
        let root = tempfile::tempdir().unwrap();
        let mut saved = saved_auto(root.path(), "build-progress");
        saved.options.from_cass = Some("topic ghp_abcdefghijklmnopqrstuvwxyz0123456789".into());
        saved.phase = BuildPhase::QualityFilter;
        saved.phase_progress = 0.5;
        saved.elapsed_ms = 1234;
        let mut envelope = save(root.path(), &saved);
        envelope.set_state("private_provider_state", "SAVED_SECRET_SHOULD_NOT_APPEAR");
        envelope.set_state("patterns_extracted", "999");
        envelope.save(root.path()).unwrap();
        let path = root.path().join("checkpoints/build-progress.json");
        let original = fs::read(&path).unwrap();
        let report = inspect(root.path(), Some("build-progress"), 1, 0).unwrap();
        let build = &report.builds[0];
        assert!(build.resume_supported);
        assert_eq!(build.mode, Some("auto"));
        assert_eq!(build.elapsed_ms, Some(1234));
        assert!((build.progress.unwrap() - 0.225).abs() < 1e-9);
        assert_eq!(build.counts["patterns_extracted"], 0);
        assert_eq!(
            build.resume.as_ref().unwrap().args,
            ["build", "--resume", "build-progress"]
        );
        assert_eq!(
            build.resume.as_ref().unwrap().env["MS_ROOT"],
            root.path().to_string_lossy()
        );
        let encoded = serde_json::to_string(&report).unwrap();
        assert!(!encoded.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(!encoded.contains("SAVED_SECRET_SHOULD_NOT_APPEAR"));
        assert!(!encoded.contains("auto_build_snapshot"));
        assert_eq!(fs::read(path).unwrap(), original);
        assert!(!root.path().join("ms.db").exists());
    }

    #[test]
    fn failed_and_corrupt_builds_stay_visible_without_resume_actions() {
        let root = tempfile::tempdir().unwrap();
        let mut failed = saved_auto(root.path(), "failed-build");
        failed.phase = BuildPhase::Failed;
        failed.failure_reason = Some("Insufficient independent source sessions".into());
        save(root.path(), &failed);
        let good = saved_auto(root.path(), "good-build");
        let mut broken = save(root.path(), &saved_auto(root.path(), "broken-build"));
        broken.set_state("auto_build_sha256", "not-the-snapshot-checksum");
        broken.save(root.path()).unwrap();
        save(root.path(), &good);
        Checkpoint::new("legacy-build", "build")
            .save(root.path())
            .unwrap();
        fs::write(root.path().join("checkpoints/.partial.tmp"), b"unfinished").unwrap();
        let report = inspect(root.path(), None, 20, 0).unwrap();
        assert_eq!(report.total, 4);
        let failed = report
            .builds
            .iter()
            .find(|s| s.session_id == "failed-build")
            .unwrap();
        assert_eq!(failed.state, "failed");
        assert!(!failed.resume_supported);
        assert!(failed.resume.is_none());
        assert!(failed.diagnostic.as_ref().unwrap().contains("Insufficient"));
        for id in ["broken-build", "legacy-build"] {
            let damaged = report.builds.iter().find(|s| s.session_id == id).unwrap();
            assert_eq!(damaged.state, "invalid");
            assert!(!damaged.resume_supported);
            assert!(inspect(root.path(), Some(id), 1, 0).is_err());
        }
        assert!(
            report
                .builds
                .iter()
                .find(|s| s.session_id == "good-build")
                .unwrap()
                .resume_supported
        );
        assert!(inspect(root.path(), Some("../escape"), 1, 0).is_err());
        assert!(inspect(root.path(), None, 0, 0).is_err());
        assert!(inspect(root.path(), None, 1001, 0).is_err());
        assert!(inspect(root.path(), Some("good-build"), 20, 1).is_err());
        let page = inspect(root.path(), None, 1, 0).unwrap();
        assert_eq!(page.builds.len(), 1);
        assert_eq!(page.next_offset, Some(1));
        let rest = inspect(root.path(), None, 20, 1).unwrap();
        assert_eq!(rest.builds.len(), 3);
        assert!(
            rest.builds
                .iter()
                .all(|s| s.session_id != page.builds[0].session_id)
        );
        assert_eq!(rest.next_offset, None);
    }

    #[test]
    fn completed_guided_status_requires_saved_model_reviews_without_repeating_them() {
        use crate::cass::brenner::{
            BrennerConfig, BrennerSkillDraft, BrennerWizard, RuleSource, SkillRule,
            WizardCheckpoint,
        };
        use crate::cass::model_refinement::{ModelRefinementConfig, ModelRefiner};

        let root = tempfile::tempdir().unwrap();
        let server = httpmock::MockServer::start();
        let review = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions");
            let critique = serde_json::json!({
                "summary": "The rule is supported by its saved staging observation.",
                "flags_overgeneralization": false,
                "suggested_refinements": [],
                "critique_confidence": 0.9
            });
            then.status(200).json_body(serde_json::json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"content": critique.to_string()}
                }]
            }));
        });
        let model = ModelRefinementConfig {
            endpoint: Some(server.url("/v1/chat/completions")),
            model: Some("checkpoint-reviewer".into()),
            ..ModelRefinementConfig::default()
        };
        let cli = crate::cli::Cli::parse_from([
            "ms",
            "build",
            "--guided",
            "--from-cass",
            "staging deployment",
            "--generalize",
            "llm",
        ]);
        let crate::cli::Commands::Build(mut options) = cli.command else {
            panic!("build command");
        };
        let output = root.path().join("published");
        options.output = Some(output.clone());
        let config = BrennerConfig {
            min_quality: options.min_session_quality,
            min_confidence: options.min_confidence,
            max_sessions: options.sessions,
            output_dir: output.clone(),
        };
        let settings = GuidedBuildSettings {
            options,
            cass_config: crate::config::CassConfig {
                refinement: model.clone(),
                ..crate::config::CassConfig::default()
            },
            cass_data_dir: None,
            since_cutoff: None,
            cm_context: None,
            cm_queries_used: Vec::new(),
            prepared: None,
        };
        let draft = BrennerSkillDraft {
            name: "Staging checks".into(),
            description: "Check staging before deploying to production.".into(),
            rules: vec![SkillRule {
                id: "reviewed-rule".into(),
                description: "Run staging smoke checks before deployment.".into(),
                evidence: vec!["Staging checks caught a regression before deployment.".into()],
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
        };
        let checkpoint = WizardCheckpoint::new(
            "staging deployment",
            WizardState::SkillFormalization {
                moves: Vec::new(),
                draft,
            },
        );
        let id = checkpoint.id.clone();
        let mut wizard = BrennerWizard::resume(checkpoint, config)
            .with_checkpoint_store(
                root.path().to_path_buf(),
                serde_json::to_value(&settings).unwrap(),
            )
            .unwrap()
            .with_model_refiner(ModelRefiner::from_config(&model).unwrap());
        wizard.complete_configured().unwrap();
        review.assert_calls(1);
        let envelope = read_checkpoint(root.path(), &id).unwrap();
        let saved = PersistedWizard::load(&envelope).unwrap();
        assert_eq!(saved.model_reviews.len(), 1);
        let path = root.path().join("checkpoints").join(format!("{id}.json"));
        let original = fs::read(&path).unwrap();
        let report = inspect(root.path(), Some(&id), 1, 0).unwrap();
        assert_eq!(report.builds[0].state, "publication_pending");
        assert!(report.builds[0].resume_supported);
        assert_eq!(fs::read(&path).unwrap(), original);

        for (suffix, stale, critique_flag) in [("missing", false, false), ("stale", true, true)] {
            let mut damaged = saved.clone();
            damaged.checkpoint.id = format!("{id}-{suffix}");
            if stale {
                let WizardState::Complete { draft, .. } = &mut damaged.checkpoint.state else {
                    panic!("completed snapshot");
                };
                draft.rules[0].evidence[0].push_str(" The source observation changed.");
            } else {
                damaged.model_reviews.clear();
            }
            let mut changed_settings = settings.clone();
            if critique_flag {
                changed_settings.options.generalize = "heuristic".into();
                changed_settings.options.llm_critique = true;
            }
            damaged.context = serde_json::to_value(&changed_settings).unwrap();
            damaged.save(root.path()).unwrap();
            let damaged_path = root
                .path()
                .join("checkpoints")
                .join(format!("{}.json", damaged.checkpoint.id));
            let bytes = fs::read(&damaged_path).unwrap();
            assert!(
                inspect(root.path(), Some(&damaged.checkpoint.id), 1, 0)
                    .unwrap_err()
                    .to_string()
                    .contains("no matching real-model review")
            );
            assert_eq!(fs::read(&damaged_path).unwrap(), bytes);
        }
        let mut heuristic = saved;
        heuristic.checkpoint.id = format!("{id}-heuristic");
        heuristic.model_reviews.clear();
        let mut heuristic_settings = settings;
        heuristic_settings.options.generalize = "heuristic".into();
        heuristic.context = serde_json::to_value(&heuristic_settings).unwrap();
        heuristic.save(root.path()).unwrap();
        assert!(
            inspect(root.path(), Some(&heuristic.checkpoint.id), 1, 0)
                .unwrap()
                .builds[0]
                .resume_supported
        );
        let catalog = inspect(root.path(), None, 20, 0).unwrap();
        assert_eq!(catalog.total, 4);
        for build in catalog.builds.iter().filter(|build| {
            build.session_id.ends_with("-missing") || build.session_id.ends_with("-stale")
        }) {
            assert_eq!(build.state, "invalid");
            assert!(!build.resume_supported);
            assert!(build.resume.is_none());
        }
        review.assert_calls(1);
        assert_eq!(fs::read(path).unwrap(), original);
        assert!(!output.exists());
        assert!(!root.path().join("ms.db").exists());
    }

    #[test]
    fn inspection_subcommands_cannot_silently_ignore_build_options() {
        for args in [
            vec!["ms", "build", "--auto", "list"],
            vec!["ms", "build", "--from-cass", "topic", "status", "id"],
            vec!["ms", "build", "--resume", "id", "list"],
        ] {
            assert!(crate::cli::Cli::try_parse_from(args).is_err());
        }
        for args in [
            vec!["ms", "build", "list"],
            vec!["ms", "build", "status", "id", "--robot"],
            vec!["ms", "build", "--auto", "--from-cass", "topic"],
            vec!["ms", "build", "--resume", "id", "--duration", "1m"],
        ] {
            assert!(crate::cli::Cli::try_parse_from(args).is_ok());
        }
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("not-created");
        assert_eq!(inspect(&empty, None, 20, 0).unwrap().total, 0);
        assert!(!empty.exists());
    }

    #[cfg(unix)]
    #[test]
    fn inspection_refuses_links_and_oversized_checkpoints() {
        let root = tempfile::tempdir().unwrap();
        save(root.path(), &saved_auto(root.path(), "original"));
        std::os::unix::fs::symlink(
            root.path().join("checkpoints/original.json"),
            root.path().join("checkpoints/linked.json"),
        )
        .unwrap();
        assert!(inspect(root.path(), Some("linked"), 1, 0).is_err());
        let huge = fs::File::create(root.path().join("checkpoints/huge.json")).unwrap();
        huge.set_len(MAX_CHECKPOINT_BYTES + 1).unwrap();
        assert!(
            inspect(root.path(), Some("huge"), 1, 0)
                .unwrap_err()
                .to_string()
                .contains("128 MiB")
        );
        let catalog = inspect(root.path(), None, 20, 0).unwrap();
        assert_eq!(
            catalog
                .builds
                .iter()
                .filter(|s| s.state == "invalid")
                .count(),
            2
        );
    }
}
