//! A durable queue of focused builds using the ordinary autonomous pipeline.
//!
//! The parent freezes every child identity and input configuration before any
//! mining starts. Child checkpoints own intermediate work; parent results own
//! completed work. That handoff is ordered so a crash cannot publish twice.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{AutoBuildCheckpoint, BuildArgs, BuildPhase, BuildSession};
use crate::app::AppContext;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::recovery::Checkpoint;
use crate::error::{MsError, Result};

const MAX_TOPICS: usize = 64;
const SCHEMA_VERSION: u32 = 1;
const ALGORITHM_VERSION: &str = "cass-topic-queue-v1";
const SNAPSHOT_KEY: &str = "batch_build_snapshot";
const CHECKSUM_KEY: &str = "batch_build_sha256";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BatchJob {
    pub topic: String,
    pub child_id: String,
    pub output_dir: PathBuf,
    /// Once true, losing the child checkpoint must never restart its mining.
    pub started: bool,
    /// Only terminal outcomes belong here. A timeout keeps the job pending.
    pub result: Option<Value>,
    initial: AutoBuildCheckpoint,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BatchCheckpoint {
    schema_version: u32,
    algorithm_version: String,
    pub batch_id: String,
    pub output_dir: PathBuf,
    pub elapsed_ms: u64,
    pub options: BuildArgs,
    pub jobs: Vec<BatchJob>,
    pub pause_reason: Option<String>,
    phase: String,
}

fn invalid(message: impl Into<String>) -> MsError {
    MsError::ValidationFailed(format!("Cannot run topic queue: {}", message.into()))
}

fn normalized_topics(topics: &[String]) -> Result<Vec<String>> {
    if topics.is_empty() || topics.len() > MAX_TOPICS {
        return Err(invalid(format!(
            "provide between 1 and {MAX_TOPICS} distinct --topics"
        )));
    }
    let mut seen = HashSet::new();
    topics
        .iter()
        .map(|topic| {
            let topic = topic.trim();
            if topic.is_empty()
                || topic == "*"
                || topic.len() > 512
                || topic.chars().any(char::is_control)
            {
                return Err(invalid(
                    "topics must be nonempty, focused queries of at most 512 bytes without control characters; use a single --from-cass build for '*'",
                ));
            }
            if !seen.insert(topic.to_lowercase()) {
                return Err(invalid(format!("duplicate topic: {topic}")));
            }
            Ok(topic.to_string())
        })
        .collect()
}

fn validate_options(options: &BuildArgs) -> Result<Vec<String>> {
    if !options.auto
        || options.command.is_some()
        || options.from_cass.is_some()
        || !options.source_paths.is_empty()
        || options.pattern_id.is_some()
        || options.name.is_some()
        || options.output_spec.is_some()
        || options.with_cm
        || options.bead_id.is_some()
        || options.guided
        || options.tui
        || options.redaction_report
        || options.resolve_uncertainties
        || options.resume.is_some()
    {
        return Err(invalid(
            "--topics requires --auto and cannot combine single-topic, named-output, CM, bead, guided, or report-only options",
        ));
    }
    options
        .duration
        .as_deref()
        .map(super::parse_duration)
        .transpose()?;
    options
        .checkpoint_interval
        .as_deref()
        .map(super::parse_duration)
        .transpose()?;
    normalized_topics(&options.topics)
}

fn topic_directory(index: usize, topic: &str) -> String {
    let slug = crate::import::formatting::slugify(topic);
    let slug: String = slug.chars().take(48).collect();
    format!(
        "{:03}-{}",
        index + 1,
        if slug.is_empty() { "topic" } else { &slug }
    )
}

fn child_options(parent: &BuildArgs, topic: &str, output: &Path) -> BuildArgs {
    let mut options = parent.clone();
    options.topics.clear();
    options.from_cass = Some(topic.to_string());
    options.output = Some(output.to_path_buf());
    if !options
        .tags
        .iter()
        .any(|tag| tag.eq_ignore_ascii_case(topic))
    {
        options.tags.push(topic.to_string());
    }
    options
}

/// Duration and checkpoint cadence are the only mutable settings on resume.
fn same_build_options(left: &BuildArgs, right: &BuildArgs) -> Result<bool> {
    let mut left = left.clone();
    let mut right = right.clone();
    left.duration = None;
    right.duration = None;
    left.checkpoint_interval = None;
    right.checkpoint_interval = None;
    Ok(serde_json::to_value(left)? == serde_json::to_value(right)?)
}

impl BatchCheckpoint {
    /// Freeze settings and stable child identities without starting CASS.
    pub(super) fn new(ctx: &AppContext, args: &BuildArgs) -> Result<Self> {
        let topics = validate_options(args)?;
        let batch_id = format!(
            "build-batch-{}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            uuid::Uuid::new_v4().simple(),
        );
        let output_parent = args
            .output
            .clone()
            .unwrap_or_else(|| ctx.ms_root.join("builds"));
        let output_dir = super::checkpoint::absolute_path(&output_parent.join(&batch_id))?;
        let mut options = args.clone();
        options.topics = topics;
        options.output = Some(output_dir.clone());
        options.cass_path = options
            .cass_path
            .as_deref()
            .map(super::resolve_cass_executable)
            .transpose()?;
        let cass_config = super::auto_cass_config(ctx)?;
        let mut jobs = Vec::new();
        for (index, topic) in options.topics.iter().enumerate() {
            let child_id = format!("{batch_id}-{:03}", index + 1);
            let child_output = output_dir.join(topic_directory(index, topic));
            let mut initial = AutoBuildCheckpoint::new(
                child_id.clone(),
                child_options(&options, topic, &child_output),
                child_output.clone(),
                cass_config.clone(),
                None,
            )?;
            initial.batch_parent = Some(batch_id.clone());
            // Every child keeps the same mark decisions, even if a later
            // invocation runs after the user changes live session marks.
            if let Some(first) = jobs.first() {
                let first: &BatchJob = first;
                initial.source_marks = first.initial.source_marks.clone();
                initial.excluded_positive_sources = first.initial.excluded_positive_sources.clone();
                initial.since_cutoff = first.initial.since_cutoff;
            } else {
                super::freeze_auto_source_marks(ctx, &mut initial)?;
            }
            jobs.push(BatchJob {
                topic: topic.clone(),
                child_id,
                output_dir: child_output,
                started: false,
                result: None,
                initial,
            });
        }
        let saved = Self {
            schema_version: SCHEMA_VERSION,
            algorithm_version: ALGORITHM_VERSION.to_string(),
            batch_id,
            output_dir,
            elapsed_ms: 0,
            options,
            jobs,
            pause_reason: None,
            phase: "queued".into(),
        };
        saved.validate()?;
        Ok(saved)
    }

    pub(super) fn is_complete(&self) -> bool {
        self.jobs.iter().all(|job| job.result.is_some())
    }

    pub(super) fn summary_counts(&self) -> BTreeMap<&'static str, usize> {
        let completed = self
            .jobs
            .iter()
            .filter(|job| {
                job.result
                    .as_ref()
                    .and_then(|result| result["status"].as_str())
                    == Some("complete")
            })
            .count();
        let finished = self.jobs.iter().filter(|job| job.result.is_some()).count();
        BTreeMap::from([
            ("topics", self.jobs.len()),
            ("completed", completed),
            ("failed", finished - completed),
            ("pending", self.jobs.len() - finished),
        ])
    }

    fn progress(&self) -> f64 {
        self.jobs.iter().filter(|job| job.result.is_some()).count() as f64 / self.jobs.len() as f64
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION || self.algorithm_version != ALGORITHM_VERSION {
            return Err(invalid("unsupported queue schema or orchestration version"));
        }
        Checkpoint::sanitize_operation_id(&self.batch_id)?;
        if self.batch_id.len() > 128
            || !self
                .batch_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(invalid("invalid queue identity"));
        }
        let topics = validate_options(&self.options)?;
        if topics != self.options.topics
            || self.jobs.len() != topics.len()
            || !self.output_dir.is_absolute()
            || self.options.output.as_ref() != Some(&self.output_dir)
            || !matches!(
                self.phase.as_str(),
                "queued" | "running" | "paused" | "timeout" | "complete"
            )
            || (self.phase == "complete") != self.is_complete()
        {
            return Err(invalid(
                "queue progress or output paths do not match its saved topics",
            ));
        }
        let mut pending_seen = false;
        for (index, job) in self.jobs.iter().enumerate() {
            job.initial.validate()?;
            if job.topic != topics[index]
                || job.child_id != format!("{}-{:03}", self.batch_id, index + 1)
                || job.output_dir != self.output_dir.join(topic_directory(index, &job.topic))
                || job.initial.session_id != job.child_id
                || job.initial.output_dir != job.output_dir
                || job.initial.batch_parent.as_deref() != Some(self.batch_id.as_str())
                || job.initial.phase != BuildPhase::SearchSessions
                || !job.initial.candidates.is_empty()
                || !job.initial.sources.is_empty()
                || !job.initial.counterexamples.is_empty()
                || job.initial.prepared.is_some()
                || !same_build_options(
                    &job.initial.options,
                    &child_options(&self.options, &job.topic, &job.output_dir),
                )?
            {
                return Err(invalid(
                    "a child does not match its frozen topic, identity, or inputs",
                ));
            }
            if let Some(result) = &job.result {
                if pending_seen || !job.started {
                    return Err(invalid(
                        "completed topics must form the started prefix of the queue",
                    ));
                }
                validate_result(job, result)?;
            } else {
                if pending_seen && job.started {
                    return Err(invalid("only the next pending topic may have started"));
                }
                pending_seen = true;
            }
        }
        Ok(())
    }

    fn save(&mut self, root: &Path, envelope: &mut Checkpoint) -> Result<()> {
        if self.is_complete() {
            self.phase = "complete".into();
            self.pause_reason = None;
        }
        self.validate()?;
        let snapshot = serde_json::to_string(self)?;
        envelope.set_state(
            CHECKSUM_KEY,
            hex::encode(Sha256::digest(snapshot.as_bytes())),
        );
        envelope.set_state(SNAPSHOT_KEY, snapshot);
        envelope.update_progress(&self.phase, self.progress());
        envelope.save(root)
    }

    pub(super) fn restore(envelope: &Checkpoint) -> Result<Self> {
        envelope.validate()?;
        if envelope.operation_type != "build_batch" {
            return Err(invalid("checkpoint is not a topic queue"));
        }
        let snapshot = envelope
            .get_state(SNAPSHOT_KEY)
            .ok_or_else(|| invalid("queue snapshot is missing"))?;
        let checksum = envelope
            .get_state(CHECKSUM_KEY)
            .ok_or_else(|| invalid("queue snapshot checksum is missing"))?;
        if checksum != hex::encode(Sha256::digest(snapshot.as_bytes())) {
            return Err(invalid("queue snapshot checksum does not match"));
        }
        let saved: Self = serde_json::from_str(snapshot)
            .map_err(|error| invalid(format!("invalid queue snapshot: {error}")))?;
        if saved.batch_id != envelope.operation_id || saved.phase != envelope.phase {
            return Err(invalid(
                "queue identity or phase does not match its envelope",
            ));
        }
        saved.validate()?;
        Ok(saved)
    }

    fn report(&self) -> Value {
        let counts = self.summary_counts();
        let status = if self.is_complete() {
            if counts["failed"] == 0 {
                "complete"
            } else {
                "partial"
            }
        } else {
            self.phase.as_str()
        };
        json!({
            "status": status,
            "session_id": self.batch_id,
            "batch_id": self.batch_id,
            "output_dir": self.output_dir,
            "elapsed_ms": self.elapsed_ms,
            "completed": counts["completed"],
            "failed": counts["failed"],
            "pending": counts["pending"],
            "checkpoint_saved": true,
            "resume_command": (!self.is_complete()).then(|| format!("ms build --resume {}", self.batch_id)),
            "error": self.pause_reason,
            "jobs": self.jobs.iter().map(|job| json!({
                "topic": job.topic,
                "session_id": job.child_id,
                "output_dir": job.output_dir,
                "state": match &job.result {
                    Some(result) if result["status"] == "complete" => "complete",
                    Some(_) => "failed",
                    None => "pending",
                },
                "result": job.result,
            })).collect::<Vec<_>>(),
        })
    }
}

fn validate_result(job: &BatchJob, result: &Value) -> Result<()> {
    if result["session_id"].as_str() != Some(job.child_id.as_str())
        || !matches!(
            result["status"].as_str(),
            Some(
                "complete"
                    | "failed"
                    | "no_sessions"
                    | "no_quality_sessions"
                    | "no_patterns"
                    | "quality_gate_failed"
            )
        )
    {
        return Err(invalid(
            "a topic result is not a terminal outcome for its child",
        ));
    }
    if result["status"] == "complete" && result["skill_id"].as_str() != Some(job.child_id.as_str())
    {
        return Err(invalid("a published topic has the wrong skill identity"));
    }
    Ok(())
}

/// Hold only this queue, never the registry writer lock, during slow mining.
fn lock_batch(root: &Path, id: &str) -> Result<File> {
    Checkpoint::sanitize_operation_id(id)?;
    let directory = root.join("checkpoints");
    fs::create_dir_all(&directory)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(format!("{id}.lock")))?;
    fs2::FileExt::try_lock_exclusive(&lock).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock
            || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
        {
            invalid(format!("queue {id} is already running"))
        } else {
            error.into()
        }
    })?;
    Ok(lock)
}

fn invocation_deadline(started: Instant, options: &BuildArgs) -> Result<Option<Instant>> {
    options
        .duration
        .as_deref()
        .map(super::parse_duration)
        .transpose()?
        .map(|duration| {
            started
                .checked_add(duration)
                .ok_or_else(|| invalid("duration exceeds the supported clock range"))
        })
        .transpose()
}

fn session_from_child(saved: &AutoBuildCheckpoint, envelope: Checkpoint) -> Result<BuildSession> {
    let query = saved
        .options
        .from_cass
        .as_deref()
        .ok_or_else(|| invalid("child query is missing"))?;
    let mut session = BuildSession::new(query, super::gates_from_args(&saved.options));
    session.session_id.clone_from(&saved.session_id);
    session.phase = saved.phase;
    session.phase_progress = saved.phase_progress;
    session.elapsed_before = Duration::from_millis(saved.elapsed_ms);
    session.checkpoint = envelope;
    super::configure_auto_attempt(&mut session, &saved.options)?;
    Ok(session)
}

fn load_child(
    root: &Path,
    batch_id: &str,
    job: &BatchJob,
) -> Result<(Checkpoint, AutoBuildCheckpoint)> {
    let (envelope, saved) = if let Some(envelope) = Checkpoint::load(root, &job.child_id)? {
        let saved = AutoBuildCheckpoint::restore(&envelope)?;
        (envelope, saved)
    } else if job.started {
        return Err(invalid(format!(
            "started child {} has lost its checkpoint; refusing to re-mine or republish it",
            job.child_id
        )));
    } else {
        // The parent already owns this exact ID, including when the previous
        // process stopped before the first child checkpoint was created.
        let saved = job.initial.clone();
        let mut envelope = Checkpoint::new(&job.child_id, "build");
        saved.store(&mut envelope)?;
        envelope.update_progress(saved.phase.to_string(), 0.0);
        envelope.set_state("query", &job.topic);
        envelope.save(root)?;
        (envelope, saved)
    };
    if saved.batch_parent.as_deref() != Some(batch_id)
        || saved.session_id != job.child_id
        || saved.output_dir != job.output_dir
        || !same_build_options(&saved.options, &job.initial.options)?
        || serde_json::to_value(&saved.cass_config)?
            != serde_json::to_value(&job.initial.cass_config)?
        || saved.cass_data_dir != job.initial.cass_data_dir
        || saved.since_cutoff != job.initial.since_cutoff
        || serde_json::to_value(&saved.source_marks)?
            != serde_json::to_value(&job.initial.source_marks)?
        || saved.source_path_ids != job.initial.source_path_ids
    {
        return Err(invalid(format!(
            "child {} no longer matches its saved queue inputs",
            job.child_id
        )));
    }
    Ok((envelope, saved))
}

fn update_elapsed(saved: &mut BatchCheckpoint, previous: u64, started: Instant) {
    let elapsed = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    saved.elapsed_ms = previous.saturating_add(elapsed);
}

fn pause(
    ctx: &AppContext,
    saved: &mut BatchCheckpoint,
    envelope: &mut Checkpoint,
    previous: u64,
    started: Instant,
    timed_out: bool,
    reason: &str,
) -> Result<()> {
    saved.phase = if timed_out { "timeout" } else { "paused" }.into();
    saved.pause_reason = Some(crate::security::secret_scanner::redact_secrets(reason));
    update_elapsed(saved, previous, started);
    saved.save(&ctx.ms_root, envelope)
}

fn execute(
    ctx: &AppContext,
    saved: &mut BatchCheckpoint,
    envelope: &mut Checkpoint,
    started: Instant,
) -> Result<()> {
    let previous_elapsed = saved.elapsed_ms;
    let deadline = invocation_deadline(started, &saved.options)?;
    let mut child_ctx = ctx.clone();
    child_ctx.output_format = OutputFormat::Json;
    child_ctx.robot_mode = true;
    saved.phase = if saved.is_complete() {
        "complete"
    } else {
        "running"
    }
    .into();
    saved.pause_reason = None;
    saved.save(&ctx.ms_root, envelope)?;

    while let Some(index) = saved.jobs.iter().position(|job| job.result.is_none()) {
        let child = load_child(&ctx.ms_root, &saved.batch_id, &saved.jobs[index]);
        let (child_envelope, mut child) = match child {
            Ok(child) => child,
            Err(error) => {
                pause(
                    ctx,
                    saved,
                    envelope,
                    previous_elapsed,
                    started,
                    false,
                    &error.to_string(),
                )?;
                break;
            }
        };
        if !saved.jobs[index].started {
            saved.jobs[index].started = true;
            update_elapsed(saved, previous_elapsed, started);
            saved.save(&ctx.ms_root, envelope)?;
        }
        child.options.duration.clone_from(&saved.options.duration);
        child
            .options
            .checkpoint_interval
            .clone_from(&saved.options.checkpoint_interval);
        let mut session = session_from_child(&child, child_envelope)?;
        let result = match child.phase {
            // Publication already finished. Reporting the saved exact result
            // must not revisit CASS or republish into a subsequently edited skill.
            BuildPhase::Complete => super::output_auto_complete(&child_ctx, &session, &child),
            BuildPhase::Failed => Ok(json!({
                "status": "failed",
                "session_id": child.session_id,
                "query": saved.jobs[index].topic,
                "error": child.failure_reason,
            })),
            _ => {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    pause(
                        ctx,
                        saved,
                        envelope,
                        previous_elapsed,
                        started,
                        true,
                        "The invocation time budget was exhausted; resume the saved queue to continue",
                    )?;
                    break;
                }
                // An exact remaining duration gives every child the same
                // absolute invocation deadline, including subprocess I/O.
                session.max_duration =
                    deadline.map(|deadline| deadline.saturating_duration_since(session.started_at));
                session.save_auto_checkpoint(&ctx.ms_root, &mut child)?;
                eprintln!(
                    "Topic {}/{}: {} ({})",
                    index + 1,
                    saved.jobs.len(),
                    saved.jobs[index].topic,
                    saved.jobs[index].child_id
                );
                super::run_auto_session(&child_ctx, &mut session, &mut child, None)
            }
        };
        let result = match result {
            Ok(result) if result["status"] == "timeout" => {
                pause(
                    ctx,
                    saved,
                    envelope,
                    previous_elapsed,
                    started,
                    true,
                    "The invocation time budget was exhausted; resume the saved queue to continue",
                )?;
                break;
            }
            Ok(result) => result,
            Err(error) => {
                pause(
                    ctx,
                    saved,
                    envelope,
                    previous_elapsed,
                    started,
                    false,
                    &error.to_string(),
                )?;
                break;
            }
        };
        validate_result(&saved.jobs[index], &result)?;
        saved.jobs[index].result = Some(result);
        update_elapsed(saved, previous_elapsed, started);
        // Parent publication precedes cleanup. If either write is interrupted,
        // resume can recover from one of the two durable completion records.
        saved.save(&ctx.ms_root, envelope)?;
        if let Err(error) = Checkpoint::remove(&ctx.ms_root, &saved.jobs[index].child_id) {
            eprintln!("warning: completed child checkpoint retained: {error}");
        }
    }
    update_elapsed(saved, previous_elapsed, started);
    saved.save(&ctx.ms_root, envelope)?;
    emit_report(ctx, saved)
}

fn emit_report(ctx: &AppContext, saved: &BatchCheckpoint) -> Result<()> {
    let report = saved.report();
    if ctx.output_format == OutputFormat::Human {
        let counts = saved.summary_counts();
        println!(
            "Topic queue {}: {}",
            saved.batch_id,
            report["status"].as_str().unwrap_or("paused")
        );
        println!(
            "  Published: {}; failed quality/evidence: {}; pending: {}",
            counts["completed"], counts["failed"], counts["pending"]
        );
        for job in &saved.jobs {
            match &job.result {
                Some(result) if result["status"] == "complete" => {
                    println!("  {}: ms load {}", job.topic, job.child_id)
                }
                Some(result) => println!(
                    "  {}: {}",
                    job.topic,
                    result["error"]
                        .as_str()
                        .or_else(|| result["message"].as_str())
                        .unwrap_or("No publishable guidance")
                ),
                None => println!("  {}: pending", job.topic),
            }
        }
        if let Some(reason) = &saved.pause_reason {
            println!("  {reason}");
        }
        if !saved.is_complete() {
            println!("  Resume: ms build --resume {}", saved.batch_id);
        }
    } else {
        emit_json_for_format(&report, ctx.output_format)?;
    }
    if saved.phase == "paused" {
        return Err(MsError::ReportedValidationFailed(
            saved
                .pause_reason
                .clone()
                .unwrap_or_else(|| "Topic queue paused".into()),
        ));
    }
    Ok(())
}

pub(super) fn run(ctx: &AppContext, args: &BuildArgs) -> Result<()> {
    let started = Instant::now();
    let mut saved = BatchCheckpoint::new(ctx, args)?;
    let _lock = lock_batch(&ctx.ms_root, &saved.batch_id)?;
    let mut envelope = Checkpoint::new(&saved.batch_id, "build_batch");
    // The entire queue exists durably before the first child can start.
    saved.save(&ctx.ms_root, &mut envelope)?;
    execute(ctx, &mut saved, &mut envelope, started)
}

pub(super) fn resume(ctx: &AppContext, args: &BuildArgs, envelope: Checkpoint) -> Result<()> {
    let started = Instant::now();
    let _lock = lock_batch(&ctx.ms_root, &envelope.operation_id)?;
    // Re-read after acquiring the lock; an earlier owner may have advanced the
    // parent between the CLI's initial read and this attempt's lock acquisition.
    let mut envelope = Checkpoint::load(&ctx.ms_root, &envelope.operation_id)?
        .ok_or_else(|| invalid("queue checkpoint disappeared before resume"))?;
    let mut saved = BatchCheckpoint::restore(&envelope)?;
    if let Some(duration) = &args.duration {
        super::parse_duration(duration)?;
        saved.options.duration = Some(duration.clone());
    }
    if let Some(interval) = &args.checkpoint_interval {
        super::parse_duration(interval)?;
        saved.options.checkpoint_interval = Some(interval.clone());
    }
    execute(ctx, &mut saved, &mut envelope, started)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(root: &Path, topics: &[&str]) -> BatchCheckpoint {
        let batch_id = "build-batch-state-test".to_string();
        let output_dir = root.join("output").join(&batch_id);
        let options = BuildArgs {
            command: None,
            from_cass: None,
            topics: topics.iter().map(|topic| (*topic).to_string()).collect(),
            cass_path: None,
            source_paths: Vec::new(),
            pattern_id: None,
            tags: Vec::new(),
            since: None,
            bead_id: None,
            close_bead_on_success: false,
            guided: false,
            tui: false,
            name: None,
            sessions: 3,
            duration: Some("1m".into()),
            checkpoint_interval: None,
            resume: None,
            with_cm: false,
            min_session_quality: 0.6,
            redaction_report: false,
            no_redact: false,
            no_antipatterns: true,
            no_injection_filter: false,
            generalize: "heuristic".into(),
            llm_critique: false,
            llm_extract: false,
            output: Some(output_dir.clone()),
            output_spec: None,
            min_confidence: 0.8,
            min_sessions: Some(1),
            min_patterns: Some(1),
            auto: true,
            resolve_uncertainties: false,
        };
        let jobs = topics
            .iter()
            .enumerate()
            .map(|(index, topic)| {
                let child_id = format!("{batch_id}-{:03}", index + 1);
                let output = output_dir.join(topic_directory(index, topic));
                let mut initial = AutoBuildCheckpoint::new(
                    child_id.clone(),
                    child_options(&options, topic, &output),
                    output.clone(),
                    crate::config::CassConfig::default(),
                    None,
                )
                .unwrap();
                initial.batch_parent = Some(batch_id.clone());
                initial.source_marks = Some(Vec::new());
                BatchJob {
                    topic: (*topic).into(),
                    child_id,
                    output_dir: output,
                    started: false,
                    result: None,
                    initial,
                }
            })
            .collect();
        let saved = BatchCheckpoint {
            schema_version: SCHEMA_VERSION,
            algorithm_version: ALGORITHM_VERSION.into(),
            batch_id,
            output_dir,
            elapsed_ms: 0,
            options,
            jobs,
            pause_reason: None,
            phase: "queued".into(),
        };
        saved.validate().unwrap();
        saved
    }

    #[test]
    fn topics_are_bounded_distinct_and_focused() {
        assert_eq!(
            normalized_topics(&["  Rust errors  ".into()]).unwrap(),
            ["Rust errors"]
        );
        for topics in [
            Vec::new(),
            vec![String::new()],
            vec!["*".into()],
            vec!["rust\nerrors".into()],
            vec!["Rust".into(), " rust ".into()],
            vec!["x".repeat(513)],
            (0..=MAX_TOPICS).map(|i| format!("topic {i}")).collect(),
        ] {
            assert!(normalized_topics(&topics).is_err(), "accepted {topics:?}");
        }
    }

    #[test]
    fn saved_queue_recovers_assigned_child_before_its_first_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let mut saved = queue(root.path(), &["error-handling", "error handling"]);
        let ids: Vec<_> = saved.jobs.iter().map(|job| job.child_id.clone()).collect();
        assert_ne!(saved.jobs[0].output_dir, saved.jobs[1].output_dir);
        let mut envelope = Checkpoint::new(&saved.batch_id, "build_batch");
        saved.save(root.path(), &mut envelope).unwrap();
        assert!(Checkpoint::load(root.path(), &ids[0]).unwrap().is_none());

        let envelope = Checkpoint::load(root.path(), &saved.batch_id)
            .unwrap()
            .unwrap();
        let recovered = BatchCheckpoint::restore(&envelope).unwrap();
        let (_, child) = load_child(root.path(), &recovered.batch_id, &recovered.jobs[0]).unwrap();
        assert_eq!(child.session_id, ids[0]);
        assert_eq!(child.options.from_cass.as_deref(), Some("error-handling"));
        assert_eq!(
            child.batch_parent.as_deref(),
            Some(recovered.batch_id.as_str())
        );
        let (_, replay) = load_child(root.path(), &recovered.batch_id, &recovered.jobs[0]).unwrap();
        assert_eq!(replay.session_id, child.session_id);
        assert_eq!(recovered.jobs[1].child_id, ids[1]);
        assert_eq!(recovered.summary_counts()["pending"], 2);
    }

    #[test]
    fn started_child_cannot_be_recreated_or_change_its_frozen_inputs() {
        let root = tempfile::tempdir().unwrap();
        let mut saved = queue(root.path(), &["errors"]);
        saved.jobs[0].started = true;
        let error = load_child(root.path(), &saved.batch_id, &saved.jobs[0]).unwrap_err();
        assert!(error.to_string().contains("refusing to re-mine"));
        assert!(
            Checkpoint::load(root.path(), &saved.jobs[0].child_id)
                .unwrap()
                .is_none()
        );

        saved.jobs[0].started = false;
        let (mut envelope, mut child) =
            load_child(root.path(), &saved.batch_id, &saved.jobs[0]).unwrap();
        child.options.from_cass = Some("different topic".into());
        child.store(&mut envelope).unwrap();
        envelope.save(root.path()).unwrap();
        assert!(
            load_child(root.path(), &saved.batch_id, &saved.jobs[0])
                .unwrap_err()
                .to_string()
                .contains("no longer matches")
        );
    }

    #[test]
    fn terminal_failure_survives_parent_interruption_without_restarting_child() {
        let root = tempfile::tempdir().unwrap();
        let mut saved = queue(root.path(), &["empty topic", "later topic"]);
        let (mut child_envelope, mut child) =
            load_child(root.path(), &saved.batch_id, &saved.jobs[0]).unwrap();
        saved.jobs[0].started = true;
        child.phase = BuildPhase::Failed;
        child.failure_reason = Some("No matching sessions found".into());
        child.store(&mut child_envelope).unwrap();
        child_envelope.update_progress("failed", 0.0);
        child_envelope.save(root.path()).unwrap();
        let (_, recovered) = load_child(root.path(), &saved.batch_id, &saved.jobs[0]).unwrap();
        assert_eq!(recovered.phase, BuildPhase::Failed);
        assert_eq!(
            recovered.failure_reason.as_deref(),
            Some("No matching sessions found")
        );

        saved.jobs[0].result = Some(json!({
            "status": "failed", "session_id": child.session_id, "error": child.failure_reason,
        }));
        let mut parent = Checkpoint::new(&saved.batch_id, "build_batch");
        saved.save(root.path(), &mut parent).unwrap();
        let recovered = BatchCheckpoint::restore(&parent).unwrap();
        assert_eq!(
            recovered.jobs.iter().position(|job| job.result.is_none()),
            Some(1)
        );
        assert_eq!(recovered.summary_counts()["failed"], 1);
        assert_eq!(recovered.summary_counts()["pending"], 1);
        // Parent acknowledgment is durable before this child is cleaned up.
        assert!(
            Checkpoint::load(root.path(), &child.session_id)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn timeout_is_pending_and_results_are_bound_to_the_assigned_child() {
        let root = tempfile::tempdir().unwrap();
        let mut saved = queue(root.path(), &["errors"]);
        let job = &saved.jobs[0];
        assert!(
            validate_result(
                job,
                &json!({"status": "timeout", "session_id": job.child_id})
            )
            .is_err()
        );
        assert!(
            validate_result(
                job,
                &json!({"status": "complete", "session_id": job.child_id, "skill_id": "another"})
            )
            .is_err()
        );
        saved.phase = "timeout".into();
        saved.pause_reason = Some("budget exhausted".into());
        let mut envelope = Checkpoint::new(&saved.batch_id, "build_batch");
        saved.save(root.path(), &mut envelope).unwrap();
        let recovered = BatchCheckpoint::restore(&envelope).unwrap();
        assert_eq!(recovered.summary_counts()["pending"], 1);
        assert_eq!(recovered.summary_counts()["failed"], 0);
        assert!(!recovered.is_complete());

        envelope.set_state(SNAPSHOT_KEY, "{}");
        assert!(
            BatchCheckpoint::restore(&envelope)
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
    }

    #[test]
    fn queue_lock_releases_without_blocking_other_queues() {
        let root = tempfile::tempdir().unwrap();
        let first = lock_batch(root.path(), "build-batch-first").unwrap();
        assert!(lock_batch(root.path(), "build-batch-first").is_err());
        let other = lock_batch(root.path(), "build-batch-other").unwrap();
        drop(first);
        assert!(lock_batch(root.path(), "build-batch-first").is_ok());
        drop(other);
    }
}
