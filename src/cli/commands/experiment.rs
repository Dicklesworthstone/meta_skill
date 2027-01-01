//! ms experiment - Manage skill A/B experiments.

mod promotion;
pub use promotion::ExperimentPromoteArgs;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use rand::RngExt;
use rand::distr::Distribution;
use rand_distr::Beta;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::AppContext;
use crate::cli::commands::load::{
    CliPackContract, CliPackMode, DepsMode, LoadArgs, LoadResult, build_robot_payload,
    load_allocated_trial, output_human as output_load_human,
};
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_json};
use crate::core::disclosure::{DisclosureLevel, DisclosurePlan};
use crate::core::resolution::{DbSkillRepository, SkillRepository, resolve_full};
use crate::core::skill::{PackContract, SkillAssets, SkillBlock, SkillSpec};
use crate::error::{MsError, Result};
use crate::storage::sqlite::{ExperimentEventRecord, ExperimentRecord};
use crate::suggestions::learning::LearningGuard;

#[derive(Args, Debug)]
pub struct ExperimentArgs {
    #[command(subcommand)]
    pub command: ExperimentCommand,
}

#[derive(Subcommand, Debug)]
pub enum ExperimentCommand {
    /// Create a new experiment
    Create(ExperimentCreateArgs),
    /// List experiments
    List(ExperimentListArgs),
    /// Status for the experiment
    Status(ExperimentStatusArgs),
    /// Assign a variant for the experiment
    Assign(ExperimentAssignArgs),
    /// Assign + load a skill with experiment attribution
    Load(ExperimentLoadArgs),
    /// Record outcome metrics for a variant
    Record(ExperimentRecordArgs),
    /// Conclude an experiment
    Conclude(ExperimentConcludeArgs),
    /// Publish the recorded winner as an independently usable skill
    Promote(ExperimentPromoteArgs),
}

#[derive(Args, Debug)]
pub struct ExperimentCreateArgs {
    /// Skill ID or name
    pub skill: String,

    /// Experiment scope: skill or slice
    #[arg(long, default_value = "skill")]
    pub scope: String,

    /// Canonical block ID present in base and variant skills (required for slice scope)
    #[arg(long)]
    pub scope_id: Option<String>,

    /// Variant id or id:name (repeatable)
    #[arg(long, required = true)]
    pub variant: Vec<String>,

    /// Bind a variant to an indexed skill (variant=skill). Slice trials use its --scope-id block.
    #[arg(long)]
    pub variant_skill: Vec<String>,

    /// Allocation strategy: uniform, weighted, or bandit
    #[arg(long, default_value = "uniform")]
    pub strategy: String,

    /// Variant weight (id=weight). Required for weighted strategy.
    #[arg(long)]
    pub weight: Vec<String>,

    /// Status for the experiment
    #[arg(long, default_value = "running")]
    pub status: String,
}

#[derive(Args, Debug)]
pub struct ExperimentListArgs {
    /// Filter by skill ID or name
    #[arg(long)]
    pub skill: Option<String>,

    /// Limit results
    #[arg(long, default_value = "20")]
    pub limit: usize,

    /// Offset results
    #[arg(long, default_value = "0")]
    pub offset: usize,
}

#[derive(Args, Debug)]
pub struct ExperimentStatusArgs {
    /// Experiment ID
    pub experiment_id: String,

    /// Metric key to analyze (default: `task_success`)
    #[arg(long)]
    pub metric: Option<String>,
}

#[derive(Args, Debug)]
pub struct ExperimentAssignArgs {
    /// Experiment ID
    pub experiment_id: String,

    /// Metric key to use for bandit selection (default: `task_success`)
    #[arg(long)]
    pub metric: Option<String>,

    /// JSON context file for assignment
    #[arg(long)]
    pub context: Option<PathBuf>,

    /// Optional session ID
    #[arg(long)]
    pub session: Option<String>,
}

#[derive(Args, Debug)]
pub struct ExperimentLoadArgs {
    /// Experiment ID
    pub experiment_id: String,

    /// Exact installed version for conditional guidance, repeat once per package
    #[arg(long = "package-version", value_name = "NAME=VERSION")]
    pub package_versions: Vec<crate::core::skill::PackageVersion>,

    /// Load a specific variant instead of choosing one through traffic allocation
    #[arg(long)]
    pub variant: Option<String>,

    /// Metric key to use for bandit selection (default: `task_success`)
    #[arg(long)]
    pub metric: Option<String>,

    /// JSON context file for assignment
    #[arg(long)]
    pub context: Option<PathBuf>,

    /// Optional session ID
    #[arg(long)]
    pub session: Option<String>,

    /// Trial disclosure level (standard, full, complete, auto). Slices require full or complete.
    #[arg(long, short = 'l')]
    pub level: Option<String>,

    /// Token budget for packing (overrides --level)
    #[arg(long)]
    pub pack: Option<usize>,

    /// Pack mode when using --pack
    #[arg(long, value_enum, default_value = "balanced")]
    pub mode: CliPackMode,

    /// Pack contract preset (requires --pack)
    #[arg(long, value_enum)]
    pub contract: Option<CliPackContract>,

    /// Custom pack contract id (requires --pack)
    #[arg(long)]
    pub contract_id: Option<String>,

    /// Max slices per coverage group. Without it, a pack takes up to 2 per
    /// group first and then fills the rest of the budget from any group
    #[arg(long)]
    pub max_per_group: Option<usize>,

    /// Alias for --level full
    #[arg(long)]
    pub full: bool,

    /// Alias for --level complete (includes scripts + references)
    #[arg(long)]
    pub complete: bool,

    /// Dependency loading strategy
    #[arg(long, value_enum, default_value = "auto")]
    pub deps: DepsMode,
}

#[derive(Args, Debug)]
pub struct ExperimentRecordArgs {
    /// Experiment ID
    pub experiment_id: String,

    /// Variant ID
    pub variant_id: String,

    /// Usage receipt from the actual experiment load
    #[arg(long)]
    pub usage: String,

    /// Complete metrics for this trial (key=value). Repeatable; retries must match.
    #[arg(long, required = true)]
    pub metric: Vec<String>,

    /// Optional session ID
    #[arg(long)]
    pub session: Option<String>,
}

#[derive(Args, Debug)]
pub struct ExperimentConcludeArgs {
    /// Experiment ID
    pub experiment_id: String,

    /// Winner variant ID
    #[arg(long)]
    pub winner: String,
}

#[derive(Serialize)]
struct ExperimentRecordOutput {
    id: String,
    skill_id: String,
    scope: String,
    scope_id: Option<String>,
    status: String,
    started_at: String,
    variants: serde_json::Value,
}

pub fn run(ctx: &AppContext, args: &ExperimentArgs) -> Result<()> {
    match &args.command {
        ExperimentCommand::Create(create) => run_create(ctx, create),
        ExperimentCommand::List(list) => run_list(ctx, list),
        ExperimentCommand::Status(status) => run_status(ctx, status),
        ExperimentCommand::Assign(assign) => run_assign(ctx, assign),
        ExperimentCommand::Load(load) => run_load(ctx, load),
        ExperimentCommand::Record(record) => run_record(ctx, record),
        ExperimentCommand::Conclude(conclude) => run_conclude(ctx, conclude),
        ExperimentCommand::Promote(promote) => promotion::run(ctx, promote),
    }
}

fn run_create(ctx: &AppContext, args: &ExperimentCreateArgs) -> Result<()> {
    if args.scope != "skill" && args.scope != "slice" {
        return Err(MsError::ValidationFailed(
            "scope must be one of: skill, slice".to_string(),
        ));
    }
    if args.scope == "slice" && args.scope_id.is_none() {
        return Err(MsError::ValidationFailed(
            "--scope-id is required when scope is slice".to_string(),
        ));
    }
    if args.scope == "skill" && args.scope_id.is_some() {
        return Err(MsError::ValidationFailed(
            "--scope-id is only valid when scope is slice".to_string(),
        ));
    }
    if args
        .scope_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(MsError::ValidationFailed(
            "--scope-id must identify a nonempty canonical block ID".to_string(),
        ));
    }

    let strategy = args.strategy.to_lowercase();
    if !matches!(strategy.as_str(), "uniform" | "weighted" | "bandit") {
        return Err(MsError::ValidationFailed(
            "strategy must be one of: uniform, weighted, bandit".to_string(),
        ));
    }

    let skill_id = resolve_skill_id(ctx, &args.skill)?;

    let (variants_json, allocation_json) =
        build_variants_payload(&args.variant, &strategy, &args.weight)?;
    let mut variants = parse_variants_json(&variants_json)?;
    pin_variant_skills(
        ctx,
        &skill_id,
        args.scope_id.as_deref(),
        &mut variants,
        &args.variant_skill,
    )?;
    let variants_json = serde_json::to_string(&variants)?;

    let record = ctx.db.create_skill_experiment(
        &skill_id,
        &args.scope,
        args.scope_id.as_deref(),
        &variants_json,
        &allocation_json,
        &args.status,
    )?;

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "experiment": record,
        });
        return emit_json(&payload);
    }

    let mut layout = HumanLayout::new();
    layout
        .title("Experiment Created")
        .kv("ID", &record.id)
        .kv("Skill", &record.skill_id)
        .kv("Scope", &record.scope)
        .kv("Scope ID", record.scope_id.as_deref().unwrap_or("-"))
        .kv("Status", &record.status)
        .kv("Started", &record.started_at)
        .kv("Variants", &record.variants_json);
    crate::cli::output::emit_human(layout);
    Ok(())
}

fn run_list(ctx: &AppContext, args: &ExperimentListArgs) -> Result<()> {
    let skill_id = match &args.skill {
        Some(skill) => Some(resolve_skill_id(ctx, skill)?),
        None => None,
    };

    let records = ctx
        .db
        .list_skill_experiments(skill_id.as_deref(), args.limit, args.offset)?;

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "count": records.len(),
            "experiments": records,
        });
        return emit_json(&payload);
    }

    if records.is_empty() {
        println!("No experiments found.");
        return Ok(());
    }

    let mut layout = HumanLayout::new();
    layout.title("Experiments");
    for record in records {
        let variants = serde_json::from_str::<serde_json::Value>(&record.variants_json)
            .unwrap_or_else(|_| serde_json::Value::String(record.variants_json.clone()));
        let output = ExperimentRecordOutput {
            id: record.id.clone(),
            skill_id: record.skill_id.clone(),
            scope: record.scope.clone(),
            scope_id: record.scope_id.clone(),
            status: record.status.clone(),
            started_at: record.started_at.clone(),
            variants,
        };
        layout
            .section(&output.id)
            .kv("Skill", &output.skill_id)
            .kv("Scope", &output.scope)
            .kv("Scope ID", output.scope_id.as_deref().unwrap_or("-"))
            .kv("Status", &output.status)
            .kv("Started", &output.started_at)
            .kv("Variants", &format!("{:?}", output.variants))
            .blank();
    }
    crate::cli::output::emit_human(layout);
    Ok(())
}

#[derive(Serialize)]
pub(super) struct TrialStatus {
    status: &'static str,
    experiment: ExperimentRecord,
    metric: String,
    variants: Vec<VariantStats>,
    analysis: Option<ExperimentAnalysis>,
    winner: Option<String>,
    promotions: Vec<ExperimentEventRecord>,
    unattributed_outcomes: usize,
}

pub(super) fn trial_status(ctx: &AppContext, args: &ExperimentStatusArgs) -> Result<TrialStatus> {
    // Inspection reports committed observations only. Publishing a pending
    // learning journal is a writer's responsibility, even on a live MCP server.
    let record = get_experiment(ctx, &args.experiment_id)?;
    let variants = variants_for_experiment(&record)?;
    let observations = ctx.db.skill_experiment_observations(&record.id)?;
    let events = observations.events;
    let metric = resolve_metric_key(args.metric.as_deref(), &events)
        .unwrap_or_else(|| "task_success".to_string());
    let stats = compute_variant_stats(&variants, &events, &metric);
    let analysis = compute_experiment_analysis(&stats);
    let winner = recorded_winner(&events)?;
    let promotions = events
        .into_iter()
        .filter(|event| event.event_type == "promote")
        .collect();

    Ok(TrialStatus {
        status: "ok",
        experiment: record,
        metric,
        variants: stats,
        analysis,
        winner,
        promotions,
        unattributed_outcomes: observations.unattributed_outcomes,
    })
}

fn run_status(ctx: &AppContext, args: &ExperimentStatusArgs) -> Result<()> {
    let status = trial_status(ctx, args)?;
    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::to_value(status)?);
    }
    let TrialStatus {
        experiment: record,
        metric,
        variants: stats,
        analysis,
        winner,
        promotions,
        unattributed_outcomes,
        ..
    } = status;

    let mut layout = HumanLayout::new();
    layout
        .title("Experiment Status")
        .kv("ID", &record.id)
        .kv("Skill", &record.skill_id)
        .kv("Scope", &record.scope)
        .kv("Scope ID", record.scope_id.as_deref().unwrap_or("-"))
        .kv("Status", &record.status)
        .kv("Metric", &metric)
        .kv("Winner", winner.as_deref().unwrap_or("-"))
        .kv("Promoted skills", &promotions.len().to_string())
        .kv(
            "Unattributed reports (excluded)",
            &unattributed_outcomes.to_string(),
        )
        .kv("Started", &record.started_at)
        .blank();

    for stat in &stats {
        let rate = if stat.outcomes > 0 {
            format!("{:.2}%", stat.success_rate * 100.0)
        } else {
            "-".to_string()
        };
        layout
            .section(&stat.id)
            .kv("Name", stat.name.as_deref().unwrap_or("-"))
            .kv(
                "Skill",
                stat.skill_id.as_deref().unwrap_or(&record.skill_id),
            )
            .kv(
                "Pinned content",
                stat.content_hash.as_deref().unwrap_or("un-pinned"),
            )
            .kv("Assignments", &stat.assignments.to_string())
            .kv("Outcomes", &stat.outcomes.to_string())
            .kv("Successes", &stat.successes.to_string())
            .kv("Success rate", &rate)
            .blank();
    }

    if let Some(analysis) = analysis {
        layout
            .section("Analysis")
            .kv(
                "Significance",
                &analysis
                    .significance
                    .map_or_else(|| "-".to_string(), |s| format!("{s:.2}")),
            )
            .kv(
                "p-value",
                &analysis
                    .p_value
                    .map_or_else(|| "-".to_string(), |p| format!("{p:.4}")),
            )
            .kv("Recommendation", &analysis.recommendation);
    }

    crate::cli::output::emit_human(layout);
    Ok(())
}

fn run_assign(ctx: &AppContext, args: &ExperimentAssignArgs) -> Result<()> {
    let context_json = match &args.context {
        Some(path) => Some(read_json_file(path)?),
        None => None,
    };
    // Recover feedback before sampling and serialize the running-state check
    // and assignment write with conclusion of the experiment.
    let guard = LearningGuard::acquire(ctx)?;
    let record = get_experiment(ctx, &args.experiment_id)?;
    let events = ctx.db.skill_experiment_observations(&record.id)?.events;
    let selection = select_variant_for_experiment(&record, args.metric.as_deref(), &events, None)?;
    validate_selected_variant(ctx, &record, &selection.variant, None)?;
    let event = record_assignment_event(
        ctx,
        &record.id,
        &selection.variant.id,
        context_json.as_deref(),
        args.session.as_deref(),
    )?;
    drop(guard);

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "experiment_id": record.id,
            "skill_id": loaded_variant_skill(&record, &selection.variant),
            "scope": record.scope,
            "scope_id": record.scope_id,
            "metric": selection.metric,
            "allocation_stats": selection.stats,
            "variant": selection.variant,
            "event": event,
        });
        return emit_json(&payload);
    }

    let mut layout = HumanLayout::new();
    layout
        .title("Variant Assigned")
        .kv("Experiment", &record.id)
        .kv("Metric", &selection.metric)
        .kv("Variant", &selection.variant.id)
        .kv("Skill", loaded_variant_skill(&record, &selection.variant))
        .kv("Scope", &record.scope)
        .kv("Scope ID", record.scope_id.as_deref().unwrap_or("-"))
        .kv("Name", selection.variant.name.as_deref().unwrap_or("-"))
        .kv("Strategy", &selection.allocation.strategy);
    crate::cli::output::emit_human(layout);
    Ok(())
}

pub(super) struct TrialLoad {
    record: ExperimentRecord,
    selection: AssignmentSelection,
    event: ExperimentEventRecord,
    result: LoadResult,
    args: LoadArgs,
}

impl TrialLoad {
    pub(super) fn payload(&self) -> serde_json::Value {
        let mut payload = build_robot_payload(&self.result, &self.args);
        payload["experiment"] = serde_json::json!({
            "id": self.record.id,
            "scope": self.record.scope,
            "scope_id": self.record.scope_id,
            "metric": self.selection.metric,
            "allocation_stats": self.selection.stats,
            "variant": self.selection.variant,
            "event": self.event,
        });
        payload
    }
}

pub(super) fn load_trial(
    ctx: &AppContext,
    experiment_id: &str,
    metric: Option<&str>,
    variant: Option<&str>,
    context_json: Option<String>,
    working_dir: &Path,
    mut args: LoadArgs,
) -> Result<TrialLoad> {
    crate::core::skill::check_package_versions(&args.package_versions)?;
    // An interrupted outcome must inform this allocation, not the next one.
    // Release before rendering: record_load takes the lock again and checks
    // that the experiment is still running before journaling the assignment.
    let guard = LearningGuard::acquire(ctx)?;
    let record = get_experiment(ctx, experiment_id)?;
    let events = ctx.db.skill_experiment_observations(&record.id)?.events;
    let selection = select_variant_for_experiment(&record, metric, &events, variant)?;
    drop(guard);
    let skill_id = loaded_variant_skill(&record, &selection.variant);
    args.skill = Some(skill_id.to_owned());
    args.experiment_id = Some(record.id.clone());
    args.variant_id = Some(selection.variant.id.clone());
    let result = load_allocated_trial(
        ctx,
        &args,
        skill_id,
        working_dir,
        crate::storage::sqlite::TrialAssignment { context_json },
    )?;
    let receipt = result.usage_id.as_deref().ok_or_else(|| {
        MsError::TransactionFailed("experiment load returned no usage receipt".into())
    })?;
    let event = ctx.db.trial_assignment(receipt)?;
    Ok(TrialLoad {
        record,
        selection,
        event,
        result,
        args,
    })
}

fn run_load(ctx: &AppContext, args: &ExperimentLoadArgs) -> Result<()> {
    let context_json = args.context.as_ref().map(read_json_file).transpose()?;
    let load_args = LoadArgs {
        skill: None,
        kind: Some(super::load::LoadKind::Skill),
        package_versions: args.package_versions.clone(),
        auto: false,
        no_track: false,
        session: args.session.clone(),
        threshold: None,
        max_skills: None,
        confirm: false,
        dry_run: false,
        level: args.level.clone(),
        pack: args.pack,
        mode: args.mode,
        contract: args.contract,
        contract_id: args.contract_id.clone(),
        max_per_group: args.max_per_group,
        full: args.full,
        complete: args.complete,
        deps: args.deps,
        experiment_id: None,
        variant_id: None,
        for_ntm: false,
    };

    let trial = load_trial(
        ctx,
        &args.experiment_id,
        args.metric.as_deref(),
        args.variant.as_deref(),
        context_json,
        &std::env::current_dir()?,
        load_args,
    )?;

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&trial.payload());
    }
    let TrialLoad {
        record,
        selection,
        result: load_result,
        args: load_args,
        ..
    } = trial;

    let mut layout = HumanLayout::new();
    layout
        .title("Assigned + Loading")
        .kv("Experiment", &record.id)
        .kv("Metric", &selection.metric)
        .kv("Variant", &selection.variant.id)
        .kv("Skill", &load_result.skill_id)
        .kv("Name", selection.variant.name.as_deref().unwrap_or("-"))
        .kv("Strategy", &selection.allocation.strategy);
    crate::cli::output::emit_human(layout);

    output_load_human(ctx, &load_result, &load_args)
}

pub(super) fn record_metrics(
    ctx: &AppContext,
    experiment_id: &str,
    variant_id: &str,
    usage: &str,
    metrics_json: &str,
    session: Option<&str>,
) -> Result<(ExperimentEventRecord, bool)> {
    let _guard = LearningGuard::acquire(ctx)?;
    let record = get_experiment(ctx, experiment_id)?;
    let variants = variants_for_experiment(&record)?;
    let variant = variants
        .iter()
        .find(|variant| variant.id == variant_id)
        .ok_or_else(|| MsError::ValidationFailed(format!("unknown variant id: {variant_id}")))?;
    let receipt = ctx
        .db
        .get_usage_receipt(usage)?
        .ok_or_else(|| MsError::ValidationFailed(format!("usage receipt not found: {usage}")))?;
    // The receipt proves historical disclosure. Rechecking today's source
    // pins or running state would reject legitimate delayed observations.
    if receipt.skill_id != loaded_variant_skill(&record, variant) {
        return Err(MsError::ValidationFailed(
            "usage receipt does not belong to this variant's loaded skill".into(),
        ));
    }

    let session_id = crate::suggestions::tracking::resolve_session_id(session)?;
    ctx.db.record_experiment_trial_metrics(
        &record.id,
        variant_id,
        usage,
        metrics_json,
        session_id.as_deref(),
    )
}

fn run_record(ctx: &AppContext, args: &ExperimentRecordArgs) -> Result<()> {
    let metrics_json = parse_metric_pairs(&args.metric)?;
    let (event, replayed) = record_metrics(
        ctx,
        &args.experiment_id,
        &args.variant_id,
        &args.usage,
        &metrics_json,
        args.session.as_deref(),
    )?;

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "event": event,
            "usage_id": args.usage,
            "replayed": replayed,
        });
        return emit_json(&payload);
    }

    let mut layout = HumanLayout::new();
    layout
        .title("Outcome Recorded")
        .kv("Experiment", &args.experiment_id)
        .kv("Variant", &args.variant_id)
        .kv("Usage receipt", &args.usage)
        .kv("Replayed", &replayed.to_string())
        .kv("Metrics", &metrics_json);
    crate::cli::output::emit_human(layout);
    Ok(())
}

fn run_conclude(ctx: &AppContext, args: &ExperimentConcludeArgs) -> Result<()> {
    // Finish any interrupted trial publication before closing assignments.
    let guard = LearningGuard::acquire(ctx)?;
    let record = get_experiment(ctx, &args.experiment_id)?;
    let variants = variants_for_experiment(&record)?;
    if !variants.iter().any(|variant| variant.id == args.winner) {
        return Err(MsError::ValidationFailed(format!(
            "unknown winner variant id: {}",
            args.winner
        )));
    }
    let events = ctx.db.list_skill_experiment_events(&record.id)?;
    if let Some(winner) = recorded_winner(&events)? {
        if winner != args.winner {
            return Err(MsError::ValidationFailed(format!(
                "experiment {} already concluded with winner '{}'",
                record.id, winner
            )));
        }
    }
    // Publish both facts atomically. A retry can also finish an older,
    // interrupted conclusion without writing a second winner.
    let event = ctx.db.with_transaction(|db| {
        let event = if let Some(event) = events.iter().find(|event| event.event_type == "conclude")
        {
            event.clone()
        } else {
            let metrics_json = serde_json::json!({"winner": args.winner}).to_string();
            db.record_skill_experiment_event(
                &record.id,
                &args.winner,
                "conclude",
                Some(&metrics_json),
                None,
                None,
            )?
        };
        db.update_skill_experiment_status(&record.id, "concluded")?;
        Ok(event)
    })?;
    drop(guard);

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "experiment_id": record.id,
            "winner": args.winner,
            "event": event,
        });
        return emit_json(&payload);
    }

    let mut layout = HumanLayout::new();
    layout
        .title("Experiment Concluded")
        .kv("Experiment", &record.id)
        .kv("Winner", &args.winner);
    crate::cli::output::emit_human(layout);
    Ok(())
}

/// Conclusions are immutable inputs to promotion. Historical duplicate events
/// with the same winner are harmless; conflicting or malformed winners are not.
fn recorded_winner(events: &[ExperimentEventRecord]) -> Result<Option<String>> {
    let mut winner: Option<String> = None;
    for event in events.iter().filter(|event| event.event_type == "conclude") {
        let metrics: serde_json::Value =
            serde_json::from_str(event.metrics_json.as_deref().unwrap_or("{}"))?;
        let selected = metrics["winner"].as_str().ok_or_else(|| {
            MsError::ValidationFailed("experiment conclusion has no winner".to_string())
        })?;
        if selected.is_empty()
            || selected != event.variant_id
            || winner
                .as_deref()
                .is_some_and(|previous| previous != selected)
        {
            return Err(MsError::ValidationFailed(
                "experiment has conflicting recorded winners".to_string(),
            ));
        }
        winner = Some(selected.to_string());
    }
    Ok(winner)
}

fn build_variants_payload(
    variants: &[String],
    strategy: &str,
    weights: &[String],
) -> Result<(String, String)> {
    if variants.is_empty() {
        return Err(MsError::ValidationFailed(
            "at least one --variant is required".to_string(),
        ));
    }

    let weight_map = parse_weight_specs(weights)?;
    if strategy == "weighted" && weight_map.is_empty() {
        return Err(MsError::ValidationFailed(
            "--weight is required when strategy is weighted".to_string(),
        ));
    }
    if strategy == "uniform" && !weight_map.is_empty() {
        return Err(MsError::ValidationFailed(
            "--weight is only supported with weighted/bandit strategies".to_string(),
        ));
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut variants_out = Vec::new();
    let mut weights_out: HashMap<String, f64> = HashMap::new();

    for variant in variants {
        let (id, name) = match variant.split_once(':') {
            Some((id, name)) => (id.trim(), name.trim()),
            None => (variant.as_str(), variant.as_str()),
        };
        if id.is_empty() {
            return Err(MsError::ValidationFailed(
                "variant id cannot be empty".to_string(),
            ));
        }
        if !seen.insert(id.to_string()) {
            return Err(MsError::ValidationFailed(format!(
                "duplicate variant id: {id}"
            )));
        }
        let weight = weight_map.get(id).copied();
        variants_out.push(ExperimentVariant {
            id: id.to_string(),
            name: Some(name.to_string()),
            weight,
            skill_id: None,
            content_hash: None,
        });
        if let Some(value) = weight {
            weights_out.insert(id.to_string(), value);
        }
    }

    if !weight_map.is_empty() {
        for id in weight_map.keys() {
            if !seen.contains(id) {
                return Err(MsError::ValidationFailed(format!(
                    "weight provided for unknown variant id: {id}"
                )));
            }
        }
    }

    apply_weights(strategy, &mut variants_out, &mut weights_out)?;

    let variants_json = serde_json::to_string(&variants_out)
        .map_err(|err| MsError::Serialization(format!("variants serialize: {err}")))?;
    let allocation_json = serde_json::json!({
        "strategy": strategy,
        "weights": weights_out,
    })
    .to_string();

    Ok((variants_json, allocation_json))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExperimentVariant {
    id: String,
    name: Option<String>,
    weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skill_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct AllocationConfig {
    strategy: String,
    #[serde(default)]
    weights: HashMap<String, f64>,
}

#[derive(Debug, Serialize)]
struct VariantStats {
    id: String,
    name: Option<String>,
    skill_id: Option<String>,
    content_hash: Option<String>,
    assignments: u64,
    outcomes: u64,
    successes: u64,
    success_rate: f64,
}

#[derive(Debug, Serialize)]
struct ExperimentAnalysis {
    p_value: Option<f64>,
    msprt_p_value: Option<f64>,
    msprt_lambda: Option<f64>,
    significance: Option<f64>,
    confidence_interval: Option<[f64; 2]>,
    recommendation: String,
}

struct AssignmentSelection {
    metric: String,
    variant: ExperimentVariant,
    allocation: AllocationConfig,
    stats: Vec<VariantStats>,
}

fn variants_for_experiment(record: &ExperimentRecord) -> Result<Vec<ExperimentVariant>> {
    experiment_slice_id(record)?;
    let mut variants = parse_variants_json(&record.variants_json)?;
    let mut ids = HashSet::new();
    for variant in &mut variants {
        if variant.id.trim().is_empty() || !ids.insert(variant.id.clone()) {
            return Err(MsError::ValidationFailed(format!(
                "experiment {} has empty or duplicate variant ids",
                record.id
            )));
        }
        let skill_id = variant
            .skill_id
            .get_or_insert_with(|| record.skill_id.clone());
        if skill_id.trim().is_empty() {
            return Err(MsError::ValidationFailed(format!(
                "experiment {} variant {} has an empty skill id",
                record.id, variant.id
            )));
        }
    }
    if variants.is_empty() {
        return Err(MsError::ValidationFailed(
            "experiment has no variants".to_string(),
        ));
    }
    Ok(variants)
}

fn ensure_running(record: &ExperimentRecord) -> Result<()> {
    if record.status != "running" {
        return Err(MsError::ValidationFailed(format!(
            "experiment {} is {}; only running experiments can assign or load variants",
            record.id, record.status
        )));
    }
    Ok(())
}

fn experiment_slice_id(record: &ExperimentRecord) -> Result<Option<&str>> {
    match (record.scope.as_str(), record.scope_id.as_deref()) {
        ("skill", None) => Ok(None),
        ("slice", Some(id)) if !id.trim().is_empty() => Ok(Some(id)),
        _ => Err(MsError::ValidationFailed(format!(
            "experiment {} has an invalid scope; slice experiments require a canonical block ID",
            record.id
        ))),
    }
}

fn loaded_variant_skill<'a>(
    record: &'a ExperimentRecord,
    variant: &'a ExperimentVariant,
) -> &'a str {
    if record.scope == "slice" {
        &record.skill_id
    } else {
        variant.skill_id.as_deref().unwrap_or(&record.skill_id)
    }
}

fn scoped_block<'a>(spec: &'a SkillSpec, slice_id: &str) -> Result<&'a SkillBlock> {
    let mut matches = spec
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .filter(|block| block.id == slice_id);
    let block = matches.next().ok_or_else(|| {
        MsError::ValidationFailed(format!(
            "experiment scope '{slice_id}' is not a canonical block in skill '{}'",
            spec.metadata.id
        ))
    })?;
    if matches.next().is_some() {
        return Err(MsError::ValidationFailed(format!(
            "experiment scope '{slice_id}' is ambiguous in skill '{}'",
            spec.metadata.id
        )));
    }
    Ok(block)
}

/// Replace one canonical block without importing the donor's metadata, other
/// sections, dependencies, or companions.
pub(crate) fn substitute_slice(spec: &mut SkillSpec, replacement: &SkillBlock) -> Result<()> {
    scoped_block(spec, &replacement.id)?;
    for block in spec
        .sections
        .iter_mut()
        .flat_map(|section| &mut section.blocks)
    {
        if block.id == replacement.id {
            *block = replacement.clone();
            break;
        }
    }
    Ok(())
}

fn slice_variant_content(
    ctx: &AppContext,
    base_skill: &str,
    source_skill: &str,
    slice_id: &str,
    loaded_spec: Option<&SkillSpec>,
) -> Result<(String, SkillBlock)> {
    let base = match loaded_spec {
        Some(spec) => spec.clone(),
        None => resolved_variant_spec(ctx, base_skill)?,
    };
    let source = if source_skill == base_skill {
        base.clone()
    } else {
        resolved_variant_spec(ctx, source_skill)?
    };
    let replacement = scoped_block(&source, slice_id)?.clone();
    let mut patched = base.clone();
    substitute_slice(&mut patched, &replacement)?;
    crate::core::validation::validate_conditional_blocks(&patched)?;
    // Conditions depend on the load's project; prerequisite IDs must already
    // form a complete, acyclic closure in the base skill at creation time.
    let visible = crate::core::slicing::project_sections(&patched.sections, |_| true);
    if !visible
        .iter()
        .flat_map(|section| &section.blocks)
        .any(|block| block.id == slice_id)
    {
        return Err(MsError::ValidationFailed(format!(
            "experiment scope '{slice_id}' has empty content or unsatisfied slice prerequisites in base skill '{base_skill}'"
        )));
    }
    let assets = variant_assets(ctx, base_skill)?;
    let content = serde_json::to_vec(&serde_json::json!({
        "base": base,
        "assets": assets,
        "source_skill": source_skill,
        "slice": replacement,
    }))?;
    Ok((
        format!(
            "experiment-slice-v1:{}",
            hex::encode(Sha256::digest(content))
        ),
        replacement,
    ))
}

/// An assignment must expose the tested block. Preserve an explicit pack
/// contract and add its stable ID as a mandatory slice, including prerequisites.
pub(crate) fn constrain_slice_disclosure(
    spec: &SkillSpec,
    replacement: &SkillBlock,
    plan: &mut DisclosurePlan,
    working_dir: &Path,
    versions: &[crate::core::skill::PackageVersion],
) -> Result<()> {
    let actual = scoped_block(spec, &replacement.id)?;
    if actual.block_type != replacement.block_type || actual.content != replacement.content {
        return Err(MsError::ValidationFailed(format!(
            "runtime overlays changed experiment scope '{}'; the pinned variant cannot be attributed",
            replacement.id
        )));
    }
    let visible = crate::core::slicing::project_sections(&spec.sections, |predicate| {
        predicate.evaluate_for(working_dir, versions)
    });
    if !visible
        .iter()
        .flat_map(|section| &section.blocks)
        .any(|block| block.id == replacement.id)
    {
        return Err(MsError::ValidationFailed(format!(
            "experiment scope '{}' is unavailable in this project because its condition or prerequisites are not satisfied",
            replacement.id
        )));
    }
    match plan {
        DisclosurePlan::Pack(budget) => {
            let contract = budget.contract.get_or_insert_with(|| PackContract {
                id: "experiment-slice".to_string(),
                description: "Expose the selected experiment slice".to_string(),
                required_groups: vec![],
                mandatory_slices: vec![],
                max_per_group: None,
                group_weights: None,
                tag_weights: None,
            });
            if !contract.mandatory_slices.contains(&replacement.id) {
                contract.mandatory_slices.push(replacement.id.clone());
            }
        }
        DisclosurePlan::Level(DisclosureLevel::Full | DisclosureLevel::Complete) => {}
        DisclosurePlan::Level(_) => {
            return Err(MsError::ValidationFailed(
                "slice experiments require --full, --complete, or --pack to expose the tested block".to_string(),
            ));
        }
    }
    Ok(())
}

fn pin_variant_skills(
    ctx: &AppContext,
    base_skill: &str,
    slice_id: Option<&str>,
    variants: &mut [ExperimentVariant],
    mappings: &[String],
) -> Result<()> {
    let mut seen = HashSet::new();
    for mapping in mappings {
        let (id, skill) = mapping.split_once('=').ok_or_else(|| {
            MsError::ValidationFailed(format!(
                "invalid variant skill mapping '{mapping}'; use variant=skill"
            ))
        })?;
        let (id, skill) = (id.trim(), skill.trim());
        if id.is_empty() || skill.is_empty() {
            return Err(MsError::ValidationFailed(
                "variant skill mappings require a nonempty variant and skill id".to_string(),
            ));
        }
        if !seen.insert(id.to_string()) {
            return Err(MsError::ValidationFailed(format!(
                "duplicate skill mapping for variant {id}"
            )));
        }
        let variant = variants
            .iter_mut()
            .find(|variant| variant.id == id)
            .ok_or_else(|| {
                MsError::ValidationFailed(format!(
                    "skill mapping provided for unknown variant: {id}"
                ))
            })?;
        variant.skill_id = Some(resolve_skill_id(ctx, skill)?);
    }

    for variant in variants {
        let skill_id = variant
            .skill_id
            .get_or_insert_with(|| base_skill.to_string());
        variant.content_hash = Some(if let Some(slice_id) = slice_id {
            slice_variant_content(ctx, base_skill, skill_id, slice_id, None)?.0
        } else {
            variant_content_hash(ctx, skill_id)?
        });
    }
    Ok(())
}

/// Pin the content resolved by the regular loader, including inherited/included
/// sections and companion bytes. Database timestamps and usage metrics are not
/// part of a variant's identity, so collecting outcomes cannot invalidate it.
fn variant_content_hash(ctx: &AppContext, skill_id: &str) -> Result<String> {
    let spec = resolved_variant_spec(ctx, skill_id)?;
    let assets = variant_assets(ctx, skill_id)?;
    let content = serde_json::to_vec(&serde_json::json!({
        "spec": spec,
        "assets": assets,
    }))?;
    Ok(format!(
        "experiment-content-v1:{}",
        hex::encode(Sha256::digest(content))
    ))
}

fn resolved_variant_spec(ctx: &AppContext, skill_id: &str) -> Result<SkillSpec> {
    let repository = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let spec = repository.get(skill_id)?.ok_or_else(|| {
        MsError::SkillNotFound(format!("experiment variant skill not found: {skill_id}"))
    })?;
    Ok(resolve_full(&spec, &repository)?.spec)
}

fn variant_assets(ctx: &AppContext, skill_id: &str) -> Result<SkillAssets> {
    let repository = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let spec = repository.get(skill_id)?.ok_or_else(|| {
        MsError::SkillNotFound(format!("experiment variant skill not found: {skill_id}"))
    })?;
    super::load::complete_skill_assets(ctx, &spec)
}

fn validate_selected_variant(
    ctx: &AppContext,
    record: &ExperimentRecord,
    variant: &ExperimentVariant,
    loaded_spec: Option<&SkillSpec>,
) -> Result<Option<SkillBlock>> {
    ensure_running(record)?;
    validate_variant_content(ctx, record, variant, loaded_spec)
}

/// Check the pinned material independently of whether an experiment is still
/// assigning traffic, so concluded winners can be materialized safely.
fn validate_variant_content(
    ctx: &AppContext,
    record: &ExperimentRecord,
    variant: &ExperimentVariant,
    loaded_spec: Option<&SkillSpec>,
) -> Result<Option<SkillBlock>> {
    let skill_id = variant.skill_id.as_deref().unwrap_or(&record.skill_id);
    // Historical label-only experiments have no fingerprint. New experiments
    // always pin every variant, including variants that use the base skill.
    let (current_hash, replacement) = if let Some(slice_id) = experiment_slice_id(record)? {
        let (hash, block) =
            slice_variant_content(ctx, &record.skill_id, skill_id, slice_id, loaded_spec)?;
        // Historical slice trials only pinned the base skill. Their labels still
        // refer to its unchanged block, with the usual scope and exposure checks.
        let legacy_pin = skill_id == record.skill_id
            && variant
                .content_hash
                .as_ref()
                .is_some_and(|hash| hash.starts_with("experiment-content-v1:"));
        let hash = if legacy_pin {
            variant_content_hash(ctx, skill_id)?
        } else {
            hash
        };
        (hash, Some(block))
    } else {
        (variant_content_hash(ctx, skill_id)?, None)
    };
    if let Some(expected) = &variant.content_hash {
        if expected != &current_hash {
            return Err(MsError::ValidationFailed(format!(
                "experiment {} variant '{}' source '{}' changed since creation; create a new experiment to compare the updated content",
                record.id, variant.id, skill_id
            )));
        }
    }
    Ok(replacement)
}

/// Shared by experiment load and explicit load --experiment-id attribution.
/// Reject mislabeled or stale content before the load changes usage telemetry.
pub(crate) fn validate_variant_usage(
    ctx: &AppContext,
    record: &ExperimentRecord,
    variant_id: &str,
    loaded_skill_id: &str,
    loaded_spec: Option<&SkillSpec>,
) -> Result<Option<SkillBlock>> {
    let variants = variants_for_experiment(record)?;
    let variant = variants
        .iter()
        .find(|variant| variant.id == variant_id)
        .ok_or_else(|| {
            MsError::ValidationFailed(format!(
                "unknown variant '{}' for experiment {}",
                variant_id, record.id
            ))
        })?;
    let expected_skill_id = loaded_variant_skill(record, variant);
    if loaded_skill_id != expected_skill_id {
        return Err(MsError::ValidationFailed(format!(
            "experiment {} variant '{}' uses skill '{}', not '{}'",
            record.id, variant_id, expected_skill_id, loaded_skill_id
        )));
    }
    validate_selected_variant(ctx, record, variant, loaded_spec)
}

fn select_variant_for_experiment(
    record: &ExperimentRecord,
    metric: Option<&str>,
    events: &[ExperimentEventRecord],
    requested_variant: Option<&str>,
) -> Result<AssignmentSelection> {
    ensure_running(record)?;
    let variants = variants_for_experiment(record)?;
    let allocation = parse_allocation_json(&record.allocation_json)?;
    let metric = resolve_metric_key(metric, events).unwrap_or_else(|| "task_success".to_string());
    let stats = compute_variant_stats(&variants, events, &metric);
    let selected = if let Some(id) = requested_variant {
        variants
            .iter()
            .find(|variant| variant.id == id)
            .cloned()
            .ok_or_else(|| {
                MsError::ValidationFailed(format!(
                    "unknown variant id for experiment {}: {id}",
                    record.id
                ))
            })?
    } else {
        select_variant(&variants, &allocation, &stats)?
    };

    Ok(AssignmentSelection {
        metric,
        variant: selected,
        allocation,
        stats,
    })
}

fn record_assignment_event(
    ctx: &AppContext,
    experiment_id: &str,
    variant_id: &str,
    context_json: Option<&str>,
    session_id: Option<&str>,
) -> Result<ExperimentEventRecord> {
    ctx.db.record_skill_experiment_event(
        experiment_id,
        variant_id,
        "assign",
        None,
        context_json,
        session_id,
    )
}

fn parse_weight_specs(weights: &[String]) -> Result<HashMap<String, f64>> {
    let mut map = HashMap::new();
    for spec in weights {
        let (id, value) = spec
            .split_once('=')
            .ok_or_else(|| MsError::ValidationFailed(format!("invalid weight: {spec}")))?;
        let id = id.trim();
        let value: f64 = value.trim().parse().map_err(|_| {
            MsError::ValidationFailed(format!("invalid weight value for {id}: {value}"))
        })?;
        if id.is_empty() {
            return Err(MsError::ValidationFailed(
                "weight variant id cannot be empty".to_string(),
            ));
        }
        if value < 0.0 {
            return Err(MsError::ValidationFailed(format!(
                "weight must be >= 0 for {id}"
            )));
        }
        if map.insert(id.to_string(), value).is_some() {
            return Err(MsError::ValidationFailed(format!(
                "duplicate weight for {id}"
            )));
        }
    }
    Ok(map)
}

fn apply_weights(
    strategy: &str,
    variants: &mut [ExperimentVariant],
    weights_out: &mut HashMap<String, f64>,
) -> Result<()> {
    let count = variants.len();
    if count == 0 {
        return Ok(());
    }

    if weights_out.is_empty() {
        let uniform = 1.0 / (count as f64);
        for variant in variants.iter_mut() {
            variant.weight = Some(uniform);
            weights_out.insert(variant.id.clone(), uniform);
        }
        return Ok(());
    }

    let sum: f64 = weights_out.values().sum();
    if sum <= 0.0 {
        return Err(MsError::ValidationFailed(
            "weights must sum to a positive value".to_string(),
        ));
    }

    for variant in variants.iter_mut() {
        if let Some(weight) = weights_out.get(&variant.id).copied() {
            variant.weight = Some(weight / sum);
        } else if strategy == "weighted" {
            return Err(MsError::ValidationFailed(format!(
                "missing weight for variant {}",
                variant.id
            )));
        } else {
            variant.weight = Some(0.0);
        }
    }

    for value in weights_out.values_mut() {
        *value /= sum;
    }

    Ok(())
}

fn parse_variants_json(json: &str) -> Result<Vec<ExperimentVariant>> {
    serde_json::from_str::<Vec<ExperimentVariant>>(json)
        .map_err(|err| MsError::Serialization(format!("variants parse: {err}")))
}

fn parse_allocation_json(json: &str) -> Result<AllocationConfig> {
    serde_json::from_str::<AllocationConfig>(json)
        .map_err(|err| MsError::Serialization(format!("allocation parse: {err}")))
}

fn read_json_file(path: &PathBuf) -> Result<String> {
    let contents = std::fs::read_to_string(path)?;
    let value: serde_json::Value = serde_json::from_str(&contents)?;
    Ok(value.to_string())
}

fn parse_metric_pairs(pairs: &[String]) -> Result<String> {
    let mut map = serde_json::Map::new();
    for pair in pairs {
        let (key, raw) = pair
            .split_once('=')
            .ok_or_else(|| MsError::ValidationFailed(format!("invalid metric: {pair}")))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(MsError::ValidationFailed(
                "metric key cannot be empty".to_string(),
            ));
        }
        let value = parse_metric_value(raw.trim());
        if map.insert(key.to_string(), value).is_some() {
            return Err(MsError::ValidationFailed(format!(
                "duplicate metric key: {key}"
            )));
        }
    }
    Ok(serde_json::Value::Object(map).to_string())
}

fn parse_metric_value(raw: &str) -> serde_json::Value {
    match raw {
        "true" => serde_json::Value::Bool(true),
        "false" => serde_json::Value::Bool(false),
        _ => {
            if let Ok(number) = raw.parse::<i64>() {
                serde_json::Value::Number(number.into())
            } else if let Ok(number) = raw.parse::<f64>() {
                serde_json::Number::from_f64(number).map_or_else(
                    || serde_json::Value::String(raw.to_string()),
                    serde_json::Value::Number,
                )
            } else {
                serde_json::Value::String(raw.to_string())
            }
        }
    }
}

fn resolve_metric_key(explicit: Option<&str>, events: &[ExperimentEventRecord]) -> Option<String> {
    if let Some(metric) = explicit {
        return Some(metric.to_string());
    }

    let preferred = ["task_success", "explicit_feedback", "success"];
    for key in preferred {
        if events.iter().any(|event| metric_present(event, key)) {
            return Some(key.to_string());
        }
    }

    for event in events.iter().filter(|event| event.event_type == "outcome") {
        if let Some(metrics_json) = event.metrics_json.as_deref() {
            if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(metrics_json) {
                if let Some(key) = map.keys().next() {
                    return Some(key.clone());
                }
            }
        }
    }

    None
}

fn metric_present(event: &ExperimentEventRecord, key: &str) -> bool {
    if event.event_type != "outcome" {
        return false;
    }
    let Some(metrics_json) = event.metrics_json.as_deref() else {
        return false;
    };
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(metrics_json) {
        return map.contains_key(key);
    }
    false
}

fn compute_variant_stats(
    variants: &[ExperimentVariant],
    events: &[ExperimentEventRecord],
    metric: &str,
) -> Vec<VariantStats> {
    let mut stats = Vec::new();
    for variant in variants {
        let assignments = events
            .iter()
            .filter(|event| event.variant_id == variant.id && event.event_type == "assign")
            .count() as u64;
        let mut outcomes = 0u64;
        let mut successes = 0u64;
        for event in events
            .iter()
            .filter(|event| event.variant_id == variant.id && event.event_type == "outcome")
        {
            let Some(metrics_json) = event.metrics_json.as_deref() else {
                continue;
            };
            if let Ok(metrics) = serde_json::from_str::<serde_json::Value>(metrics_json) {
                if let Some(success) = metric_success(&metrics, metric) {
                    outcomes += 1;
                    if success {
                        successes += 1;
                    }
                }
            }
        }
        let success_rate = if outcomes > 0 {
            successes as f64 / outcomes as f64
        } else {
            0.0
        };
        stats.push(VariantStats {
            id: variant.id.clone(),
            name: variant.name.clone(),
            skill_id: variant.skill_id.clone(),
            content_hash: variant.content_hash.clone(),
            assignments,
            outcomes,
            successes,
            success_rate,
        });
    }
    stats
}

fn metric_success(metrics: &serde_json::Value, key: &str) -> Option<bool> {
    metrics
        .get(key)
        .and_then(crate::storage::sqlite::experiment_metric_success)
}

fn compute_experiment_analysis(stats: &[VariantStats]) -> Option<ExperimentAnalysis> {
    let mut candidates: Vec<&VariantStats> = stats.iter().filter(|s| s.outcomes > 0).collect();
    if candidates.len() < 2 {
        return Some(ExperimentAnalysis {
            p_value: None,
            msprt_p_value: None,
            msprt_lambda: None,
            significance: None,
            confidence_interval: None,
            recommendation: "Not enough outcome data yet.".to_string(),
        });
    }

    candidates.sort_by(|a, b| {
        b.success_rate
            .partial_cmp(&a.success_rate)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.outcomes.cmp(&a.outcomes))
    });

    let best = candidates[0];
    let runner_up = candidates[1];
    let (p_value, ci) = two_proportion_test(
        best.successes,
        best.outcomes,
        runner_up.successes,
        runner_up.outcomes,
    );
    let (msprt_lambda, msprt_p_value) = msprt_sequential_test(
        best.successes,
        best.outcomes,
        runner_up.successes,
        runner_up.outcomes,
    );

    let (p_value, confidence_interval) = match (p_value, ci) {
        (Some(p), Some(ci)) => (Some(p), Some(ci)),
        _ => (None, None),
    };

    let significance = p_value.map(|p| (1.0 - p).clamp(0.0, 1.0));
    let recommendation = if let Some(p) = p_value {
        if p <= 0.05 {
            format!("{} appears better than {}.", best.id, runner_up.id)
        } else {
            "No significant difference yet. Keep running the experiment.".to_string()
        }
    } else {
        "Not enough outcome data yet.".to_string()
    };

    Some(ExperimentAnalysis {
        p_value,
        msprt_p_value,
        msprt_lambda,
        significance,
        confidence_interval,
        recommendation,
    })
}

/// Anytime-valid Gaussian mixture Sequential Probability Ratio Test (mSPRT).
fn msprt_sequential_test(
    succ_a: u64,
    total_a: u64,
    succ_b: u64,
    total_b: u64,
) -> (Option<f64>, Option<f64>) {
    if total_a == 0 || total_b == 0 {
        return (None, None);
    }
    let n1 = total_a as f64;
    let n2 = total_b as f64;
    // Jeffreys-smoothed proportions so variance V > 0 even at 0% or 100%
    let p1 = (succ_a as f64 + 0.5) / (n1 + 1.0);
    let p2 = (succ_b as f64 + 0.5) / (n2 + 1.0);
    let diff = (succ_a as f64 / n1) - (succ_b as f64 / n2);
    let v = (p1 * (1.0 - p1) / n1) + (p2 * (1.0 - p2) / n2);
    if v <= 0.0 {
        return (None, None);
    }
    let tau_sq = 0.05 * 0.05;
    let lambda =
        (v / (v + tau_sq)).sqrt() * ((diff * diff * tau_sq) / (2.0 * v * (v + tau_sq))).exp();
    let p_anytime = (1.0 / lambda).clamp(0.0, 1.0);
    (Some(lambda), Some(p_anytime))
}

fn two_proportion_test(
    succ_a: u64,
    total_a: u64,
    succ_b: u64,
    total_b: u64,
) -> (Option<f64>, Option<[f64; 2]>) {
    if total_a == 0 || total_b == 0 {
        return (None, None);
    }
    let a = succ_a as f64;
    let b = succ_b as f64;
    let n1 = total_a as f64;
    let n2 = total_b as f64;
    let p1 = a / n1;
    let p2 = b / n2;
    let pooled = (a + b) / (n1 + n2);
    let se = (pooled * (1.0 - pooled) * (1.0 / n1 + 1.0 / n2)).sqrt();
    if se == 0.0 {
        return (None, None);
    }
    let z = (p1 - p2) / se;
    let p_value = 2.0 * (1.0 - normal_cdf(z.abs()));

    let se_diff = (p1 * (1.0 - p1) / n1 + p2 * (1.0 - p2) / n2).sqrt();
    let diff = p1 - p2;
    let ci = [
        1.96f64.mul_add(-se_diff, diff),
        1.96f64.mul_add(se_diff, diff),
    ];
    (Some(p_value), Some(ci))
}

fn normal_cdf(z: f64) -> f64 {
    // Abramowitz-Stegun approximation for standard normal CDF.
    // Constants use standard mathematical notation with separators.
    let t = 1.0 / 0.231_641_9f64.mul_add(z, 1.0);
    let d = 0.398_942_3 * (-0.5 * z * z).exp();
    let prob = d
        * t
        * (0.319_381_5 + t * (-0.356_563_8 + t * (1.781_478 + t * (-1.821_256 + t * 1.330_274))));
    1.0 - prob
}

fn select_variant(
    variants: &[ExperimentVariant],
    allocation: &AllocationConfig,
    stats: &[VariantStats],
) -> Result<ExperimentVariant> {
    if variants.is_empty() {
        return Err(MsError::ValidationFailed(
            "experiment has no variants".to_string(),
        ));
    }

    match allocation.strategy.as_str() {
        "uniform" => select_uniform(variants),
        "weighted" => select_weighted(variants, &allocation.weights),
        "bandit" => select_bandit(variants, stats),
        other => Err(MsError::ValidationFailed(format!(
            "unknown allocation strategy: {other}"
        ))),
    }
}

fn select_uniform(variants: &[ExperimentVariant]) -> Result<ExperimentVariant> {
    let mut rng = rand::rng();
    let idx = rng.random_range(0..variants.len());
    Ok(variants[idx].clone())
}

fn select_weighted(
    variants: &[ExperimentVariant],
    weights: &HashMap<String, f64>,
) -> Result<ExperimentVariant> {
    let mut total = 0.0f64;
    let mut entries = Vec::new();
    for variant in variants {
        let weight = weights.get(&variant.id).copied().unwrap_or(0.0);
        if weight > 0.0 {
            total += weight;
        }
        entries.push((variant, weight.max(0.0)));
    }

    if total <= 0.0 {
        return select_uniform(variants);
    }

    let mut rng = rand::rng();
    let mut target = rng.random_range(0.0..total);
    for (variant, weight) in entries {
        if weight <= 0.0 {
            continue;
        }
        if target <= weight {
            return Ok(variant.clone());
        }
        target -= weight;
    }

    Ok(variants.last().cloned().unwrap())
}

fn select_bandit(
    variants: &[ExperimentVariant],
    stats: &[VariantStats],
) -> Result<ExperimentVariant> {
    let mut rng = rand::rng();
    let mut best: Option<(f64, &ExperimentVariant)> = None;
    for variant in variants {
        let stat = stats.iter().find(|s| s.id == variant.id);
        let successes = stat.map_or(0, |s| s.successes) as f64;
        let outcomes = stat.map_or(0, |s| s.outcomes) as f64;
        let failures = (outcomes - successes).max(0.0);
        let alpha = 1.0 + successes;
        let beta = 1.0 + failures;
        let dist = Beta::new(alpha, beta).map_err(|_| {
            MsError::ValidationFailed("invalid bandit beta distribution".to_string())
        })?;
        let sample = dist.sample(&mut rng);
        if best.as_ref().is_none_or(|(v, _)| sample > *v) {
            best = Some((sample, variant));
        }
    }

    Ok(best.map_or_else(|| variants[0].clone(), |(_, variant)| variant.clone()))
}

fn get_experiment(ctx: &AppContext, id: &str) -> Result<crate::storage::sqlite::ExperimentRecord> {
    ctx.db
        .get_skill_experiment(id)?
        .ok_or_else(|| MsError::NotFound(format!("experiment not found: {id}")))
}

fn resolve_skill_id(ctx: &AppContext, input: &str) -> Result<String> {
    if let Some(skill) = ctx.db.get_skill(input)? {
        return Ok(skill.id);
    }
    if let Ok(Some(alias)) = ctx.db.resolve_alias(input) {
        if let Some(skill) = ctx.db.get_skill(&alias.canonical_id)? {
            return Ok(skill.id);
        }
    }
    Err(MsError::SkillNotFound(format!("skill not found: {input}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Parser, Subcommand};
    use std::sync::Arc;
    use tempfile::TempDir;

    pub(super) fn test_context() -> (TempDir, AppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let ctx = AppContext {
            ms_root: root.clone(),
            config_path: root.join("config.toml"),
            config: crate::config::Config::default(),
            db: Arc::new(crate::storage::Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(crate::search::SearchIndex::open(root.join("index")).unwrap()),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: true,
            output_format: OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: false,
        };
        (dir, ctx)
    }

    pub(super) fn test_skill(ctx: &AppContext, id: &str, content: &str) -> crate::core::SkillSpec {
        let spec = crate::core::spec_lens::parse_markdown(&format!(
            "---\nid: {id}\nname: {id}\ndescription: Test variant\n---\n\n# {id}\n\n## Rules\n\n{content}\n"
        )).unwrap();
        let tx =
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap();
        tx.write_skill(&spec).unwrap();
        spec
    }

    pub(super) fn test_experiment(ctx: &AppContext) -> ExperimentRecord {
        let (payload, allocation) = build_variants_payload(
            &["control".to_string(), "treatment".to_string()],
            "uniform",
            &[],
        )
        .unwrap();
        let mut variants = parse_variants_json(&payload).unwrap();
        pin_variant_skills(
            ctx,
            "control-skill",
            None,
            &mut variants,
            &["treatment=treatment-skill".to_string()],
        )
        .unwrap();
        ctx.db
            .create_skill_experiment(
                "control-skill",
                "skill",
                None,
                &serde_json::to_string(&variants).unwrap(),
                &allocation,
                "running",
            )
            .unwrap()
    }

    pub(super) fn test_slice_experiment(ctx: &AppContext) -> ExperimentRecord {
        let (payload, allocation) = build_variants_payload(
            &["control".to_string(), "treatment".to_string()],
            "uniform",
            &[],
        )
        .unwrap();
        let mut variants = parse_variants_json(&payload).unwrap();
        pin_variant_skills(
            ctx,
            "control-skill",
            Some("rules-block-1"),
            &mut variants,
            &["treatment=treatment-skill".to_string()],
        )
        .unwrap();
        ctx.db
            .create_skill_experiment(
                "control-skill",
                "slice",
                Some("rules-block-1"),
                &serde_json::to_string(&variants).unwrap(),
                &allocation,
                "running",
            )
            .unwrap()
    }

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: TestCommand,
    }

    #[derive(Subcommand)]
    enum TestCommand {
        Experiment(ExperimentArgs),
    }

    #[test]
    fn parse_experiment_create_defaults() {
        let parsed = TestCli::parse_from([
            "test",
            "experiment",
            "create",
            "skill-1",
            "--variant",
            "v1",
            "--variant",
            "v2",
        ]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::Create(create) => {
                assert_eq!(create.skill, "skill-1");
                assert_eq!(create.scope, "skill");
                assert!(create.scope_id.is_none());
                assert_eq!(create.strategy, "uniform");
                assert!(create.weight.is_empty());
                assert_eq!(create.status, "running");
                assert_eq!(create.variant, vec!["v1".to_string(), "v2".to_string()]);
            }
            _ => panic!("expected create"),
        }
    }

    #[test]
    fn parse_experiment_list_defaults() {
        let parsed = TestCli::parse_from(["test", "experiment", "list"]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::List(list) => {
                assert!(list.skill.is_none());
                assert_eq!(list.limit, 20);
                assert_eq!(list.offset, 0);
            }
            _ => panic!("expected list"),
        }
    }

    #[test]
    fn parse_experiment_status() {
        let parsed = TestCli::parse_from([
            "test",
            "experiment",
            "status",
            "exp-1",
            "--metric",
            "task_success",
        ]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::Status(status) => {
                assert_eq!(status.experiment_id, "exp-1");
                assert_eq!(status.metric.as_deref(), Some("task_success"));
            }
            _ => panic!("expected status"),
        }
    }

    #[test]
    fn parse_experiment_assign() {
        let parsed = TestCli::parse_from(["test", "experiment", "assign", "exp-1"]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::Assign(assign) => {
                assert_eq!(assign.experiment_id, "exp-1");
                assert!(assign.metric.is_none());
                assert!(assign.context.is_none());
            }
            _ => panic!("expected assign"),
        }
    }

    #[test]
    fn parse_experiment_record() {
        let parsed = TestCli::parse_from([
            "test",
            "experiment",
            "record",
            "exp-1",
            "variant-a",
            "--usage",
            "trial-1",
            "--metric",
            "task_success=true",
        ]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::Record(record) => {
                assert_eq!(record.experiment_id, "exp-1");
                assert_eq!(record.variant_id, "variant-a");
                assert_eq!(record.usage, "trial-1");
                assert_eq!(record.metric, vec!["task_success=true".to_string()]);
            }
            _ => panic!("expected record"),
        }
    }

    #[test]
    fn parse_experiment_conclude() {
        let parsed = TestCli::parse_from([
            "test",
            "experiment",
            "conclude",
            "exp-1",
            "--winner",
            "control",
        ]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::Conclude(conclude) => {
                assert_eq!(conclude.experiment_id, "exp-1");
                assert_eq!(conclude.winner, "control");
            }
            _ => panic!("expected conclude"),
        }
    }

    #[test]
    fn parse_experiment_promote() {
        let parsed = TestCli::parse_from([
            "test",
            "experiment",
            "promote",
            "exp-1",
            "--as",
            "winning-skill",
            "--dry-run",
        ]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::Promote(promote) => {
                assert_eq!(promote.experiment_id, "exp-1");
                assert_eq!(promote.skill_id, "winning-skill");
                assert!(promote.dry_run);
            }
            _ => panic!("expected promote"),
        }
        assert!(TestCli::try_parse_from(["test", "experiment", "promote", "exp-1"]).is_err());
    }

    #[test]
    fn parse_experiment_load_defaults() {
        let parsed = TestCli::parse_from(["test", "experiment", "load", "exp-1"]);
        let TestCommand::Experiment(args) = parsed.cmd;
        match args.command {
            ExperimentCommand::Load(load) => {
                assert_eq!(load.experiment_id, "exp-1");
                assert!(load.variant.is_none());
                assert!(load.metric.is_none());
                assert!(load.context.is_none());
                assert!(load.pack.is_none());
                assert!(matches!(load.mode, CliPackMode::Balanced));
                assert!(load.contract.is_none());
                assert!(load.contract_id.is_none());
                assert_eq!(load.max_per_group, None);
                assert!(!load.full);
                assert!(!load.complete);
                assert!(matches!(load.deps, DepsMode::Auto));
            }
            _ => panic!("expected load"),
        }
    }

    fn trial_args(experiment_id: &str) -> LoadArgs {
        let cli = crate::cli::Cli::parse_from([
            "ms",
            "load",
            "control-skill",
            "--session",
            "trial-agent",
            "--experiment-id",
            experiment_id,
            "--variant-id",
            "control",
        ]);
        let crate::cli::Commands::Load(args) = cli.command else {
            panic!("expected a load");
        };
        args
    }

    #[test]
    fn attributed_loads_must_expose_instructions_before_counting_a_trial() -> Result<()> {
        use crate::cli::commands::load::load_skill_in_dir;

        let (dir, mut ctx) = test_context();
        test_skill(&ctx, "control-skill", "VERIFY_BEFORE_WRITING");
        test_skill(
            &ctx,
            "treatment-skill",
            "::: if file:enable.flag :::\nTRY_THE_ALTERNATIVE\n::: endif :::",
        );
        let experiment = test_experiment(&ctx);
        let mut args = trial_args(&experiment.id);
        for level in ["minimal", "overview"] {
            args.level = Some(level.into());
            let err = load_skill_in_dir(&ctx, &args, "control-skill", dir.path()).unwrap_err();
            assert!(err.to_string().contains("disclose instructions"));
        }
        assert_eq!(ctx.db.count_skill_usage("control-skill")?, 0);
        ctx.config.disclosure.default_level = "overview".into();
        args.level = None;
        let loaded = load_skill_in_dir(&ctx, &args, "control-skill", dir.path())?;
        assert_eq!(loaded.disclosed.level, DisclosureLevel::Standard);
        assert!(
            loaded
                .disclosed
                .body
                .unwrap()
                .contains("VERIFY_BEFORE_WRITING")
        );

        // A short pack exposes real instructions even though its size maps to
        // the same nominal level as a metadata-only view.
        args.pack = Some(200);
        let packed = load_skill_in_dir(&ctx, &args, "control-skill", dir.path())?;
        assert_eq!(packed.disclosed.level, DisclosureLevel::Minimal);
        assert!(
            packed
                .disclosed
                .body
                .unwrap()
                .contains("VERIFY_BEFORE_WRITING")
        );
        assert_eq!(ctx.db.count_skill_usage("control-skill")?, 2);

        args.variant_id = Some("treatment".into());
        args.level = Some("full".into());
        for budget in [None, Some(200)] {
            args.pack = budget;
            assert!(load_skill_in_dir(&ctx, &args, "treatment-skill", dir.path()).is_err());
        }
        assert_eq!(ctx.db.count_skill_usage("treatment-skill")?, 0);
        std::fs::write(dir.path().join("enable.flag"), "")?;
        let enabled = load_skill_in_dir(&ctx, &args, "treatment-skill", dir.path())?;
        assert!(
            enabled
                .disclosed
                .body
                .unwrap()
                .contains("TRY_THE_ALTERNATIVE")
        );
        Ok(())
    }

    #[test]
    fn allocation_recovers_pending_trial_outcomes_but_status_is_read_only() -> Result<()> {
        use crate::suggestions::bandit::{ContextualBandit, SignalBandit, SkillFeedback};
        use crate::suggestions::tracking::FeedbackCollector;

        let (dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        test_skill(&ctx, "treatment-skill", "TREATMENT_GUIDANCE");
        let experiment = test_experiment(&ctx);
        let load = |variant| {
            load_trial(
                &ctx,
                &experiment.id,
                None,
                variant,
                None,
                dir.path(),
                trial_args(&experiment.id),
            )
        };
        let first = load(Some("control"))?;
        let receipt = ctx.db.get_usage_receipt(&first.event.id)?.unwrap();
        let mut tracking = FeedbackCollector::load_for_session(&ctx.ms_root, Some("trial-agent"))?;
        let context = tracking
            .context_for_skill(&receipt.skill_id)
            .cloned()
            .unwrap_or_default();
        let mut contextual = ContextualBandit::default();
        contextual.update(
            &receipt.skill_id,
            &context.features,
            &SkillFeedback::helpful(),
        );
        tracking.on_explicit_feedback_for_usage(&receipt.skill_id, Some(&receipt.id));
        let pending = serde_json::to_vec(&serde_json::json!({
            "observation": {"Outcome": {
                "id": "interrupted-success", "skill_id": receipt.skill_id,
                "usage_id": receipt.usage_id, "success": true,
                "created_at": "2026-01-01T00:00:00Z"
            }},
            "tracking_session": receipt.session_id, "receipt_id": receipt.id,
            "tracking": tracking, "contextual": contextual, "signals": SignalBandit::new(),
        }))?;
        let journal = ctx.ms_root.join("pending-feedback.json");
        std::fs::write(&journal, &pending)?;
        let status = trial_status(
            &ctx,
            &ExperimentStatusArgs {
                experiment_id: experiment.id.clone(),
                metric: None,
            },
        )?;
        assert_eq!(status.variants[0].outcomes, 0);
        assert_eq!(std::fs::read(&journal)?, pending);

        let next = load(None)?;
        let control = next
            .selection
            .stats
            .iter()
            .find(|stat| stat.id == "control")
            .unwrap();
        assert_eq!(
            (control.assignments, control.outcomes, control.successes),
            (1, 1, 1)
        );
        assert_eq!(std::fs::read(&journal)?, b"null\n");
        Ok(())
    }

    #[test]
    fn build_variants_payload_validation() {
        let empty: Vec<String> = Vec::new();
        assert!(build_variants_payload(&empty, "uniform", &[]).is_err());

        let variants = vec!["a".to_string(), "b:Beta".to_string()];
        let (variants_json, allocation_json) =
            build_variants_payload(&variants, "uniform", &[]).unwrap();
        assert!(variants_json.contains("\"id\":\"a\""));
        assert!(variants_json.contains("\"name\":\"Beta\""));
        assert!(allocation_json.contains("\"a\""));

        let weights = vec!["a=0.7".to_string(), "b=0.3".to_string()];
        let (_, allocation_json) = build_variants_payload(&variants, "weighted", &weights).unwrap();
        assert!(allocation_json.contains("\"strategy\":\"weighted\""));
    }

    #[test]
    fn pinned_variants_select_distinct_skills_and_reject_misattribution() {
        let (_dir, ctx) = test_context();
        test_skill(
            &ctx,
            "control-skill",
            "Control content uses a short rules-first checklist.",
        );
        test_skill(
            &ctx,
            "treatment-skill",
            "Treatment content explains a worked example first.",
        );
        let experiment = test_experiment(&ctx);
        let control =
            select_variant_for_experiment(&experiment, None, &[], Some("control")).unwrap();
        let treatment =
            select_variant_for_experiment(&experiment, None, &[], Some("treatment")).unwrap();
        assert_eq!(control.variant.skill_id.as_deref(), Some("control-skill"));
        assert_eq!(
            treatment.variant.skill_id.as_deref(),
            Some("treatment-skill")
        );
        assert_ne!(control.variant.content_hash, treatment.variant.content_hash);
        validate_variant_usage(&ctx, &experiment, "control", "control-skill", None).unwrap();
        validate_variant_usage(&ctx, &experiment, "treatment", "treatment-skill", None).unwrap();
        assert!(
            validate_variant_usage(&ctx, &experiment, "treatment", "control-skill", None).is_err()
        );
        assert!(select_variant_for_experiment(&experiment, None, &[], Some("missing")).is_err());

        test_skill(
            &ctx,
            "treatment-skill",
            "Changed treatment content must start a new experiment.",
        );
        let error = validate_variant_usage(&ctx, &experiment, "treatment", "treatment-skill", None)
            .unwrap_err();
        assert!(error.to_string().contains("changed since creation"));
        validate_variant_usage(&ctx, &experiment, "control", "control-skill", None).unwrap();
    }

    #[test]
    fn slice_variants_use_base_identity_and_pin_only_the_donor_block() {
        let (_dir, ctx) = test_context();
        let mut base = test_skill(
            &ctx,
            "control-skill",
            "CONTROL_GUIDANCE\n\n## Shared\n\nBASE_SHARED_CONTENT",
        );
        test_skill(
            &ctx,
            "treatment-skill",
            "TREATMENT_GUIDANCE\n\n## Shared\n\nDONOR_PRIVATE_CONTENT",
        );
        let experiment = test_slice_experiment(&ctx);
        let replacement =
            validate_variant_usage(&ctx, &experiment, "treatment", "control-skill", Some(&base))
                .unwrap()
                .unwrap();
        substitute_slice(&mut base, &replacement).unwrap();
        assert_eq!(base.metadata.id, "control-skill");
        let body = crate::core::spec_lens::compile_markdown(&base);
        assert!(body.contains("TREATMENT_GUIDANCE"));
        assert!(body.contains("BASE_SHARED_CONTENT"));
        assert!(!body.contains("CONTROL_GUIDANCE"));
        assert!(!body.contains("DONOR_PRIVATE_CONTENT"));
        assert!(
            validate_variant_usage(&ctx, &experiment, "treatment", "treatment-skill", None,)
                .is_err()
        );
        assert_eq!(
            scoped_block(
                &resolved_variant_spec(&ctx, "control-skill").unwrap(),
                "rules-block-1",
            )
            .unwrap()
            .content
            .trim(),
            "CONTROL_GUIDANCE"
        );

        // Content that is never loaded from the donor is not part of the trial.
        test_skill(
            &ctx,
            "treatment-skill",
            "TREATMENT_GUIDANCE\n\n## Shared\n\nUNRELATED_DONOR_REVISION",
        );
        validate_variant_usage(&ctx, &experiment, "treatment", "control-skill", None).unwrap();
        test_skill(&ctx, "treatment-skill", "REVISED_TREATMENT_GUIDANCE");
        let error = validate_variant_usage(&ctx, &experiment, "treatment", "control-skill", None)
            .unwrap_err();
        assert!(error.to_string().contains("changed since creation"));
        validate_variant_usage(&ctx, &experiment, "control", "control-skill", None).unwrap();

        test_skill(&ctx, "treatment-skill", "TREATMENT_GUIDANCE");
        test_skill(
            &ctx,
            "control-skill",
            "CONTROL_GUIDANCE\n\n## Shared\n\nREVISED_BASE_CONTENT",
        );
        let error = validate_variant_usage(&ctx, &experiment, "treatment", "control-skill", None)
            .unwrap_err();
        assert!(error.to_string().contains("changed since creation"));
    }

    #[test]
    fn slice_scope_requires_unique_ids_and_satisfiable_base_prerequisites() {
        let (_dir, ctx) = test_context();
        let mut base = test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        test_skill(&ctx, "treatment-skill", "TREATMENT_GUIDANCE");
        assert!(
            slice_variant_content(
                &ctx,
                "control-skill",
                "treatment-skill",
                "missing-block",
                None,
            )
            .is_err()
        );
        let duplicate = scoped_block(&base, "rules-block-1").unwrap().clone();
        base.sections[0].blocks.push(duplicate);
        assert!(
            scoped_block(&base, "rules-block-1")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );

        test_skill(
            &ctx,
            "treatment-skill",
            "::: requires missing-block :::\nTREATMENT_GUIDANCE",
        );
        assert!(
            slice_variant_content(
                &ctx,
                "control-skill",
                "treatment-skill",
                "rules-block-1",
                None,
            )
            .unwrap_err()
            .to_string()
            .contains("unsatisfied slice prerequisites")
        );
        test_skill(
            &ctx,
            "treatment-skill",
            "::: requires rules-block-1 :::\nTREATMENT_GUIDANCE",
        );
        assert!(
            slice_variant_content(
                &ctx,
                "control-skill",
                "treatment-skill",
                "rules-block-1",
                None,
            )
            .unwrap_err()
            .to_string()
            .contains("unsatisfied slice prerequisites")
        );
    }

    #[test]
    fn slice_disclosure_requires_actual_exposure_and_preserves_pack_contracts() {
        use crate::core::disclosure::{TokenBudget, disclose_in_dir};

        let dir = tempfile::tempdir().unwrap();
        let mut spec = crate::core::spec_lens::parse_markdown(
            "---\nid: base\nname: Base\n---\n\n## Rules\n\n\
             ::: requires setup-block-1 :::\nTREATMENT_GUIDANCE\n\n\
             ## Setup\n\nSHARED_PREREQUISITE\n",
        )
        .unwrap();
        let selected = scoped_block(&spec, "rules-block-1").unwrap().clone();
        let mut plan = DisclosurePlan::Pack(TokenBudget::new(500));
        constrain_slice_disclosure(&spec, &selected, &mut plan, dir.path(), &[]).unwrap();
        let packed =
            disclose_in_dir(&spec, &SkillAssets::default(), &plan, dir.path(), None).unwrap();
        let body = packed.body.unwrap();
        assert!(body.contains("TREATMENT_GUIDANCE"));
        assert!(body.contains("SHARED_PREREQUISITE"));
        if let DisclosurePlan::Pack(budget) = &mut plan {
            let contract = budget.contract.as_mut().unwrap();
            contract.mandatory_slices.push("setup-block-1".to_string());
            contract.description = "User contract".to_string();
            budget.tokens = 1;
        }
        constrain_slice_disclosure(&spec, &selected, &mut plan, dir.path(), &[]).unwrap();
        assert!(disclose_in_dir(&spec, &SkillAssets::default(), &plan, dir.path(), None).is_err());
        if let DisclosurePlan::Pack(budget) = &plan {
            let contract = budget.contract.as_ref().unwrap();
            assert_eq!(contract.description, "User contract");
            assert_eq!(
                contract.mandatory_slices,
                ["rules-block-1", "setup-block-1"]
            );
        }
        let mut plan = DisclosurePlan::Level(DisclosureLevel::Minimal);
        assert!(constrain_slice_disclosure(&spec, &selected, &mut plan, dir.path(), &[]).is_err());
        let mut hidden = selected.clone();
        hidden.content = "::: if file:absent.flag :::\nHIDDEN_VARIANT\n::: endif :::".to_string();
        substitute_slice(&mut spec, &hidden).unwrap();
        let mut plan = DisclosurePlan::Level(DisclosureLevel::Full);
        assert!(
            constrain_slice_disclosure(&spec, &hidden, &mut plan, dir.path(), &[])
                .unwrap_err()
                .to_string()
                .contains("unavailable in this project")
        );
        assert!(
            constrain_slice_disclosure(&spec, &selected, &mut plan, dir.path(), &[])
                .unwrap_err()
                .to_string()
                .contains("runtime overlays changed")
        );
    }

    #[test]
    fn variant_fingerprints_detect_inherited_content_and_companion_changes() {
        let (dir, ctx) = test_context();
        test_skill(&ctx, "parent", "Parent rule before revision.");
        let mut child = test_skill(&ctx, "child", "Child rule.");
        child.extends = Some("parent".to_string());
        let tx =
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap();
        tx.write_skill(&child).unwrap();
        let before = variant_content_hash(&ctx, "child").unwrap();
        assert_eq!(before, variant_content_hash(&ctx, "child").unwrap());
        test_skill(
            &ctx,
            "parent",
            "New parent rule changes the material delivered to agents.",
        );
        assert_ne!(before, variant_content_hash(&ctx, "child").unwrap());

        let source = dir.path().join("source");
        std::fs::create_dir_all(source.join("references")).unwrap();
        std::fs::write(source.join("SKILL.md"), "# Child\n").unwrap();
        std::fs::write(
            source.join("references/example.md"),
            "Companion version one",
        )
        .unwrap();
        let assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        tx.write_skill_packages(&[(
            &child,
            crate::core::SkillLayer::Project,
            None,
            Some(&assets),
        )])
        .unwrap();
        let first = variant_content_hash(&ctx, "child").unwrap();
        std::fs::write(
            source.join("references/example.md"),
            "Companion version two",
        )
        .unwrap();
        let assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        tx.write_skill_packages(&[(
            &child,
            crate::core::SkillLayer::Project,
            None,
            Some(&assets),
        )])
        .unwrap();
        assert_ne!(first, variant_content_hash(&ctx, "child").unwrap());
    }

    #[test]
    fn variant_fingerprints_include_composed_assets_but_not_slice_donor_companions() {
        let (dir, ctx) = test_context();
        let parent = test_skill(&ctx, "parent", "Parent rule.");
        let mut child = test_skill(&ctx, "child", "Child rule.");
        child.extends = Some("parent".into());
        let donor = test_skill(&ctx, "donor", "Alternative child rule.");
        let tx =
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap();
        tx.write_skill(&child).unwrap();
        let source = dir.path().join("parent-source");
        std::fs::create_dir_all(source.join("scripts")).unwrap();
        std::fs::write(source.join("SKILL.md"), "# Parent\n").unwrap();
        let whole_before = variant_content_hash(&ctx, "child").unwrap();
        let slice_before = slice_variant_content(&ctx, "child", "donor", "rules-block-1", None)
            .unwrap()
            .0;
        for revision in ["echo first\n", "echo revised\n"] {
            let whole_previous = variant_content_hash(&ctx, "child").unwrap();
            let slice_previous =
                slice_variant_content(&ctx, "child", "donor", "rules-block-1", None)
                    .unwrap()
                    .0;
            std::fs::write(source.join("scripts/check.sh"), revision).unwrap();
            let assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
            tx.write_skill_packages(&[(
                &parent,
                crate::core::SkillLayer::Project,
                None,
                Some(&assets),
            )])
            .unwrap();
            assert_ne!(whole_previous, variant_content_hash(&ctx, "child").unwrap());
            assert_ne!(
                slice_previous,
                slice_variant_content(&ctx, "child", "donor", "rules-block-1", None)
                    .unwrap()
                    .0
            );
        }
        let whole_pinned = variant_content_hash(&ctx, "child").unwrap();
        let slice_pinned = slice_variant_content(&ctx, "child", "donor", "rules-block-1", None)
            .unwrap()
            .0;
        assert_ne!(whole_before, whole_pinned);
        assert_ne!(slice_before, slice_pinned);
        // A slice experiment substitutes only a block; the donor's package is
        // not exposed, so donor-only companion edits must not invalidate it.
        std::fs::write(source.join("scripts/check.sh"), "echo donor-only\n").unwrap();
        let donor_assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        tx.write_skill_packages(&[(
            &donor,
            crate::core::SkillLayer::Project,
            None,
            Some(&donor_assets),
        )])
        .unwrap();
        assert_eq!(whole_pinned, variant_content_hash(&ctx, "child").unwrap());
        assert_eq!(
            slice_pinned,
            slice_variant_content(&ctx, "child", "donor", "rules-block-1", None)
                .unwrap()
                .0
        );
    }

    #[test]
    fn invalid_mappings_and_inactive_experiments_fail_before_assignment() {
        let (_dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "Control content.");
        test_skill(&ctx, "treatment-skill", "Treatment content.");
        let experiment = test_experiment(&ctx);
        for mappings in [
            vec!["treatment=missing"],
            vec!["unknown=treatment-skill"],
            vec!["treatment=treatment-skill", "treatment=control-skill"],
            vec!["=treatment-skill"],
            vec!["treatment="],
            vec!["treatment"],
        ] {
            let mut variants = variants_for_experiment(&experiment).unwrap();
            let mappings = mappings.into_iter().map(str::to_string).collect::<Vec<_>>();
            assert!(
                pin_variant_skills(&ctx, "control-skill", None, &mut variants, &mappings).is_err()
            );
        }
        for status in ["paused", "concluded", "unknown"] {
            let mut inactive = experiment.clone();
            inactive.status = status.to_string();
            assert!(select_variant_for_experiment(&inactive, None, &[], Some("control")).is_err());
            assert!(
                validate_variant_usage(&ctx, &inactive, "control", "control-skill", None).is_err()
            );
        }
        assert!(
            ctx.db
                .list_skill_experiment_events(&experiment.id)
                .unwrap()
                .is_empty()
        );
    }
}
