//! ms cross-project - Cross-project learning and coverage analysis
//!
//! Provides lightweight summaries across projects using CASS session metadata.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use colored::Colorize;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::app::AppContext;
use crate::cass::CassClient;
use crate::cass::client::SourceScan;
use crate::cass::mining::{
    ExtractedPattern, PatternType, extract_from_session, semantic_pattern_key,
};
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_json};
use crate::error::{MsError, Result};
use crate::utils::format::truncate_string;

#[derive(Args, Debug)]
pub struct CrossProjectArgs {
    #[command(subcommand)]
    pub command: CrossProjectCommand,
}

#[derive(Subcommand, Debug)]
pub enum CrossProjectCommand {
    /// Summarize sessions by project
    Summary(CrossProjectSummaryArgs),
    /// Extract patterns across projects
    Patterns(CrossProjectPatternsArgs),
    /// Show cross-project coverage gaps (patterns with weak/no skill match)
    Gaps(CrossProjectGapsArgs),
}

#[derive(Args, Debug)]
pub struct CrossProjectSummaryArgs {
    /// CASS query (default: *)
    #[arg(long, default_value = "*")]
    pub query: String,

    /// Maximum number of sessions to scan
    #[arg(long, default_value = "1000")]
    pub limit: usize,

    /// Minimum sessions per project to include
    #[arg(long, default_value = "1")]
    pub min_sessions: usize,

    /// Maximum projects to display (0 = all)
    #[arg(long, default_value = "20")]
    pub top: usize,

    /// Include sessions without a project label
    #[arg(long)]
    pub include_unknown: bool,

    /// Override path to cass binary
    #[arg(long)]
    pub cass_path: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct CrossProjectPatternsArgs {
    /// CASS query (default: *)
    #[arg(long, default_value = "*")]
    pub query: String,

    /// Maximum number of sessions to scan
    #[arg(long, default_value = "200")]
    pub limit: usize,

    /// Minimum pattern occurrences to include
    #[arg(long, default_value = "2")]
    pub min_occurrences: usize,

    /// Minimum distinct projects per pattern
    #[arg(long, default_value = "2")]
    pub min_projects: usize,

    /// Maximum patterns to display (0 = all)
    #[arg(long, default_value = "20")]
    pub top: usize,

    /// Include sessions without a project label
    #[arg(long)]
    pub include_unknown: bool,

    /// Override path to cass binary
    #[arg(long)]
    pub cass_path: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct CrossProjectGapsArgs {
    /// CASS query (default: *)
    #[arg(long, default_value = "*")]
    pub query: String,

    /// Maximum number of sessions to scan
    #[arg(long, default_value = "200")]
    pub limit: usize,

    /// Minimum pattern occurrences to include
    #[arg(long, default_value = "2")]
    pub min_occurrences: usize,

    /// Minimum distinct projects per pattern
    #[arg(long, default_value = "2")]
    pub min_projects: usize,

    /// Maximum gaps to display (0 = all)
    #[arg(long, default_value = "20")]
    pub top: usize,

    /// Include sessions without a project label
    #[arg(long)]
    pub include_unknown: bool,

    /// Maximum search results per pattern
    #[arg(long, default_value = "3")]
    pub search_limit: usize,

    /// Minimum BM25 score to consider covered
    #[arg(long, default_value = "0.0")]
    pub min_score: f32,

    /// Override path to cass binary
    #[arg(long)]
    pub cass_path: Option<PathBuf>,
}

pub fn run(ctx: &AppContext, args: &CrossProjectArgs) -> Result<()> {
    let report = analyze(ctx, &args.command)?;
    if ctx.output_format != OutputFormat::Human {
        return emit_json(&report);
    }
    match report {
        Analysis::Summary(summary) if summary.total_sessions == 0 => {
            println!("{}", "No sessions matched the query.".dimmed());
        }
        Analysis::Summary(summary) => print_summary(&summary),
        Analysis::Patterns(patterns) => print_patterns(&patterns),
        Analysis::Gaps(gaps) => print_gaps(&gaps),
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(untagged)]
enum Analysis {
    Summary(CrossProjectReport),
    Patterns(CrossProjectPatternsReport),
    Gaps(CrossProjectGapsReport),
}

fn analyze(ctx: &AppContext, command: &CrossProjectCommand) -> Result<Analysis> {
    match command {
        CrossProjectCommand::Summary(args) => summary_report(ctx, args).map(Analysis::Summary),
        CrossProjectCommand::Patterns(args) => patterns_report(ctx, args).map(Analysis::Patterns),
        CrossProjectCommand::Gaps(args) => gaps_report(ctx, args).map(Analysis::Gaps),
    }
}

/// Return actionable selections without sending examples from transcripts or
/// server-local shell arguments to an agent.
pub(super) fn analysis_json(
    ctx: &AppContext,
    command: &CrossProjectCommand,
) -> Result<serde_json::Value> {
    let mut report = analyze(ctx, command)?;
    let prepare = |pattern: &mut PatternSummary| {
        pattern.example = None;
        pattern.build_argv.clear();
    };
    match &mut report {
        Analysis::Summary(_) => {}
        Analysis::Patterns(report) => report.patterns.iter_mut().for_each(prepare),
        Analysis::Gaps(report) => report
            .gaps
            .iter_mut()
            .for_each(|gap| prepare(&mut gap.pattern)),
    }
    Ok(serde_json::to_value(report)?)
}

fn summary_report(ctx: &AppContext, args: &CrossProjectSummaryArgs) -> Result<CrossProjectReport> {
    if args.limit == 0 {
        return Err(MsError::ValidationFailed(
            "limit must be greater than 0".to_string(),
        ));
    }

    let cass = cass_client(ctx, &args.cass_path);

    if !cass.is_available() {
        return Err(MsError::CassUnavailable(
            "cass binary not found or not executable".to_string(),
        ));
    }

    let marks = load_session_marks(&ctx.ms_root)?;
    let sources = collect_sources(&cass, &args.query, args.limit, &marks)?;
    let mut aggregates: HashMap<String, ProjectAggregate> = HashMap::new();
    for source in sources {
        if source.is_ignored(&marks) {
            continue;
        }
        let project = source.project().to_string();
        if project == "unknown" && !args.include_unknown {
            continue;
        }

        let entry = aggregates.entry(project).or_default();
        entry.session_count += 1;
        for ts in &source.timestamps {
            update_timestamp(entry, ts);
        }
    }

    let mut projects: Vec<ProjectSummary> = aggregates
        .into_iter()
        .filter(|(_, agg)| agg.session_count >= args.min_sessions)
        .map(|(project, agg)| ProjectSummary {
            project,
            sessions: agg.session_count,
            share: 0.0,
            first_seen: agg.first_seen.map(|dt| dt.to_rfc3339()),
            last_seen: agg.last_seen.map(|dt| dt.to_rfc3339()),
        })
        .collect();

    projects.sort_by(|a, b| {
        b.sessions
            .cmp(&a.sessions)
            .then_with(|| a.project.cmp(&b.project))
    });

    let total_sessions: usize = projects.iter().map(|p| p.sessions).sum();
    for project in &mut projects {
        project.share = if total_sessions > 0 {
            project.sessions as f64 / total_sessions as f64
        } else {
            0.0
        };
    }

    if args.top > 0 && projects.len() > args.top {
        projects.truncate(args.top);
    }

    Ok(CrossProjectReport {
        query: args.query.clone(),
        total_sessions,
        total_projects: projects.len(),
        projects,
    })
}

fn patterns_report(
    ctx: &AppContext,
    args: &CrossProjectPatternsArgs,
) -> Result<CrossProjectPatternsReport> {
    if args.limit == 0 {
        return Err(MsError::ValidationFailed(
            "limit must be greater than 0".to_string(),
        ));
    }
    if args.min_projects == 0 {
        return Err(MsError::ValidationFailed(
            "min-projects must be greater than 0".to_string(),
        ));
    }

    let (mut patterns, scanned) = pattern_summaries(
        ctx,
        args.cass_path.as_deref(),
        &args.query,
        args.limit,
        args.include_unknown,
        args.min_occurrences,
        args.min_projects,
    )?;

    if args.top > 0 && patterns.len() > args.top {
        patterns.truncate(args.top);
    }

    Ok(CrossProjectPatternsReport {
        query: args.query.clone(),
        scanned_sessions: scanned,
        patterns,
    })
}

fn gaps_report(ctx: &AppContext, args: &CrossProjectGapsArgs) -> Result<CrossProjectGapsReport> {
    if args.limit == 0 {
        return Err(MsError::ValidationFailed(
            "limit must be greater than 0".to_string(),
        ));
    }
    if args.min_projects == 0 {
        return Err(MsError::ValidationFailed(
            "min-projects must be greater than 0".to_string(),
        ));
    }
    if args.search_limit == 0 {
        return Err(MsError::ValidationFailed(
            "search-limit must be greater than 0".to_string(),
        ));
    }

    let (summaries, scanned) = pattern_summaries(
        ctx,
        args.cass_path.as_deref(),
        &args.query,
        args.limit,
        args.include_unknown,
        args.min_occurrences,
        args.min_projects,
    )?;

    let mut gaps = Vec::new();
    for summary in summaries {
        let best = best_active_match(ctx, &summary, args.search_limit)?;

        let covered = best
            .as_ref()
            .is_some_and(|match_| match_.score >= args.min_score);

        if !covered {
            gaps.push(GapSummary {
                pattern: summary,
                best_match: best,
            });
            if args.top > 0 && gaps.len() >= args.top {
                break;
            }
        }
    }

    Ok(CrossProjectGapsReport {
        query: args.query.clone(),
        scanned_sessions: scanned,
        gaps,
    })
}

fn print_summary(report: &CrossProjectReport) {
    let mut layout = HumanLayout::new();
    layout
        .title("Cross-Project Summary")
        .kv("Query", &report.query)
        .kv("Sessions", &report.total_sessions.to_string())
        .kv("Projects", &report.total_projects.to_string())
        .blank()
        .section("Projects")
        .push_line(format!(
            "{:32} {:>8} {:>7} {:>12} {:>12}",
            "Project".bold(),
            "Sessions".bold(),
            "Share".bold(),
            "First".bold(),
            "Last".bold()
        ))
        .push_line("-".repeat(80));

    for project in &report.projects {
        let share = format!("{:.0}%", project.share * 100.0);
        let first_seen = format_date(project.first_seen.as_deref());
        let last_seen = format_date(project.last_seen.as_deref());
        layout.push_line(format!(
            "{:32} {:>8} {:>7} {:>12} {:>12}",
            project.project, project.sessions, share, first_seen, last_seen
        ));
    }

    println!("{}", layout.build());
}

fn update_timestamp(agg: &mut ProjectAggregate, raw: &str) {
    let parsed = parse_timestamp(raw);
    let Some(ts) = parsed else {
        return;
    };

    match agg.first_seen {
        Some(current) if ts < current => agg.first_seen = Some(ts),
        None => agg.first_seen = Some(ts),
        _ => {}
    }

    match agg.last_seen {
        Some(current) if ts > current => agg.last_seen = Some(ts),
        None => agg.last_seen = Some(ts),
        _ => {}
    }
}

fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    crate::cass::client::parse_session_timestamp(raw)
}

fn format_date(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "-".to_string();
    };
    let parsed = parse_timestamp(raw);
    parsed.map_or_else(|| raw.to_string(), |dt| dt.format("%Y-%m-%d").to_string())
}

fn explicit_cass_path(ctx: &AppContext, override_path: &Option<PathBuf>) -> Option<PathBuf> {
    if let Some(cass_path) = override_path {
        return Some(cass_path.clone());
    }
    if let Some(cass_path) = ctx
        .config
        .cass
        .cass_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(cass_path));
    }
    std::env::var("MS_CASS_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn cass_client(ctx: &AppContext, override_path: &Option<PathBuf>) -> CassClient {
    if let Some(cass_path) = override_path {
        CassClient::with_binary(cass_path)
            .with_session_pattern(ctx.config.cass.session_pattern.clone())
    } else {
        CassClient::from_config(&ctx.config.cass)
    }
}

/// Discovery has already selected the evidence. Pass paths as separate
/// arguments so the build cannot broaden the query or split paths on spaces.
fn exact_build_argv(
    ctx: &AppContext,
    topic: &str,
    id: &str,
    source_paths: &[String],
    cass_override: Option<&Path>,
) -> Result<Vec<String>> {
    let output = std::path::absolute(ctx.ms_root.join("builds").join(id))?;
    let output = output.to_str().ok_or_else(|| {
        MsError::ValidationFailed("cannot represent a non-UTF-8 output path in build_argv".into())
    })?;
    let mut argv = vec![
        "ms".to_string(),
        "build".to_string(),
        "--auto".to_string(),
        format!("--from-cass={topic}"),
        format!("--name={id}"),
        format!("--tag={topic}"),
        format!("--output={output}"),
        format!("--sessions={}", source_paths.len()),
    ];
    if let Some(path) = cass_override {
        let path = path.to_str().ok_or_else(|| {
            MsError::ValidationFailed(
                "cannot represent a non-UTF-8 CASS executable in build_argv".into(),
            )
        })?;
        argv.push(format!("--cass-path={path}"));
    }
    argv.extend(source_paths.iter().map(|path| format!("--source={path}")));
    Ok(argv)
}

/// A transcript is the unit of evidence, even when CASS returns many matching
/// messages or names that transcript with more than one session ID.
#[derive(Debug)]
pub(super) struct MatchedSource {
    pub(super) matched: crate::cass::SessionMatch,
    mark_indices: HashSet<usize>,
    timestamps: Vec<String>,
}

impl MatchedSource {
    fn project(&self) -> &str {
        self.matched
            .project
            .as_deref()
            .map(str::trim)
            .filter(|project| !project.is_empty())
            .unwrap_or("unknown")
    }

    fn is_ignored(&self, marks: &[SessionMarkRecord]) -> bool {
        self.mark_indices
            .iter()
            .any(|&index| marks[index].mark_type == "ignore")
    }

    pub(super) fn excludes_positive_evidence(&self, marks: &[SessionMarkRecord]) -> bool {
        self.mark_indices
            .iter()
            .any(|&index| marks[index].excludes_positive_evidence())
    }
}

pub(super) fn collect_sources(
    cass: &CassClient,
    query: &str,
    limit: usize,
    marks: &[SessionMarkRecord],
) -> Result<Vec<MatchedSource>> {
    // The common source scanner follows CASS cursors until it has distinct
    // paths, and detects truncated or cyclic pagination. This is metadata-only:
    // ignored sources must never be exported just to count them.
    let batch = cass.source_matches(query, limit, &HashSet::new(), SourceScan::Topic)?;
    let sources = group_sources(batch.matches, limit, marks)?;
    if sources.len() < limit && batch.may_have_more {
        return Err(MsError::CassUnavailable(
            "CASS search was truncated before the requested distinct sessions could be scanned"
                .into(),
        ));
    }
    Ok(sources)
}

fn group_sources(
    matches: Vec<crate::cass::SessionMatch>,
    limit: usize,
    marks: &[SessionMarkRecord],
) -> Result<Vec<MatchedSource>> {
    let mut sources: Vec<MatchedSource> = Vec::new();
    let mut by_path = HashMap::new();
    for matched in matches {
        if matched.path.trim().is_empty() {
            return Err(MsError::CassUnavailable(
                "CASS search returned a session without a source path".into(),
            ));
        }
        let mark_indices: HashSet<_> = marks
            .iter()
            .enumerate()
            .filter(|(_, mark)| matched.source_keys().contains(&mark.session_id.as_str()))
            .map(|(index, _)| index)
            .collect();
        let timestamp = matched.timestamp.clone();
        let source = if let Some(&index) = by_path.get(&matched.path) {
            let source: &mut MatchedSource = &mut sources[index];
            if source.project() == "unknown" {
                source.matched.project = matched.project;
            }
            source.mark_indices.extend(mark_indices);
            source
        } else {
            by_path.insert(matched.path.clone(), sources.len());
            sources.push(MatchedSource {
                matched,
                mark_indices,
                timestamps: Vec::new(),
            });
            sources.last_mut().expect("just inserted source")
        };
        if let Some(timestamp) = timestamp {
            source.timestamps.push(timestamp);
        }
    }
    // Finish grouping the entire final page before choosing sources, so a
    // marked alias later in that page cannot bypass the exclusion policy.
    sources.truncate(limit);
    Ok(sources)
}

fn pattern_summaries(
    ctx: &AppContext,
    cass_path: Option<&Path>,
    query: &str,
    limit: usize,
    include_unknown: bool,
    min_occurrences: usize,
    min_projects: usize,
) -> Result<(Vec<PatternSummary>, usize)> {
    let cass_override = cass_path
        .map(super::build::resolve_cass_executable)
        .transpose()?;
    let cass = cass_client(ctx, &cass_override);
    if !cass.is_available() {
        return Err(MsError::CassUnavailable(
            "cass binary not found or not executable".to_string(),
        ));
    }
    let (aggregates, scanned) =
        collect_pattern_aggregates(ctx, &cass, query, limit, include_unknown)?;
    let mut summaries = Vec::new();
    for (key, aggregate) in aggregates {
        if aggregate.source_paths.len() < min_occurrences || aggregate.projects.len() < min_projects
        {
            continue;
        }
        summaries.push(aggregate.into_summary(ctx, &key, cass_override.as_deref())?);
    }
    summaries.sort_by(|a, b| {
        b.occurrences
            .cmp(&a.occurrences)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.pattern_id.cmp(&b.pattern_id))
    });
    Ok((summaries, scanned))
}

fn collect_pattern_aggregates(
    ctx: &AppContext,
    cass: &CassClient,
    query: &str,
    limit: usize,
    include_unknown: bool,
) -> Result<(HashMap<String, PatternAggregate>, usize)> {
    let marks = load_session_marks(&ctx.ms_root)?;
    let sources = collect_sources(cass, query, limit, &marks)?;
    if sources.is_empty() {
        return Ok((HashMap::new(), 0));
    }

    let mut aggregates: HashMap<String, PatternAggregate> = HashMap::new();
    let mut recipes = crate::cass::mining::SharedRecipeCollector::default();
    let mut projects_by_path = HashMap::new();
    let mut scanned = 0usize;

    for source in sources {
        if source.excludes_positive_evidence(&marks) {
            continue;
        }
        let project = source.project().to_string();
        if project == "unknown" && !include_unknown {
            continue;
        }

        let session = cass.get_session(&source.matched.path)?;
        if marks.iter().any(|mark| {
            mark.excludes_positive_evidence()
                && (mark.session_id == session.id || mark.session_id == session.path)
        }) {
            continue;
        }

        scanned += 1;
        let patterns = extract_from_session(&session)
            .map_err(|err| MsError::MiningFailed(format!("extract patterns: {err}")))?;
        projects_by_path.insert(source.matched.path.clone(), project.clone());
        recipes.observe(&source.matched.path, &session, &patterns);
        for pattern in patterns.into_iter().filter(|p| p.taint_label.is_none()) {
            let key = pattern_id(&pattern)?;
            let entry = aggregates.entry(key).or_insert_with(|| {
                PatternAggregate::new(pattern_label(&pattern), pattern.tags.clone())
            });
            entry.record(&source.matched.path, &project, &pattern);
        }
    }
    // Only retain compact command histories between exports. A recipe has one
    // citation per step, but one vote per distinct transcript. Keep confirmed
    // sequences separate from operation groups that lack terminal results.
    for pattern in recipes.finish()? {
        let key = pattern_id(&pattern)?;
        let entry = aggregates.entry(key).or_insert_with(|| {
            PatternAggregate::new(pattern_label(&pattern), pattern.tags.clone())
        });
        for reference in &pattern.evidence {
            if let Some(project) = projects_by_path.get(&reference.session_id) {
                entry.record(&reference.session_id, project, &pattern);
            }
        }
    }

    Ok((aggregates, scanned))
}

pub(super) fn pattern_id(pattern: &ExtractedPattern) -> Result<String> {
    // Recipes require an exact sequence. Ordinary command patterns may vary
    // in their targets (e.g. kubectl rollout status deploy/api vs deploy/web).
    // Never use truncated UI labels as keys.
    let key = match &pattern.pattern_type {
        kind if pattern.tags.iter().any(|tag| tag == "shared-recipe") => {
            format!("recipe:{}", semantic_pattern_key(kind)?)
        }
        PatternType::CommandPattern { commands, .. } => {
            serde_json::to_string(&command_names(commands, usize::MAX))?
        }
        other => semantic_pattern_key(other)?,
    };
    Ok(format!(
        "pattern_{}",
        hex::encode(Sha256::digest(key.as_bytes()))
    ))
}

fn pattern_label(pattern: &ExtractedPattern) -> String {
    match &pattern.pattern_type {
        PatternType::ConstraintPattern { rule, .. } => {
            format!("Invariant: {}", truncate_string(&one_line(rule), 50))
        }
        PatternType::CommandPattern { commands, .. } => {
            if pattern.tags.iter().any(|tag| tag == "shared-recipe") {
                let steps = commands
                    .iter()
                    .flat_map(|command| command_names(std::slice::from_ref(command), 1))
                    .collect::<Vec<_>>();
                return format!("Recipe: {}", steps.join(" → "));
            }
            let names = command_names(commands, 3);
            if names.is_empty() {
                "Command pattern".to_string()
            } else {
                format!("Commands: {}", names.join(", "))
            }
        }
        PatternType::CodePattern {
            language, purpose, ..
        } => {
            let purpose = truncate_string(&one_line(purpose), 40);
            format!("Code ({language}): {purpose}")
        }
        PatternType::WorkflowPattern { steps, .. } => {
            let first = steps
                .first()
                .map(|s| truncate_string(&one_line(&s.action), 40));
            match first {
                Some(step) => format!("Workflow: {step}"),
                None => "Workflow pattern".to_string(),
            }
        }
        PatternType::DecisionPattern { condition, .. } => {
            format!("Decision: {}", truncate_string(&one_line(condition), 50))
        }
        PatternType::ErrorPattern { error_type, .. } => {
            format!("Error: {}", truncate_string(&one_line(error_type), 50))
        }
        PatternType::RefactorPattern {
            before_pattern,
            after_pattern,
            ..
        } => format!(
            "Refactor: {} -> {}",
            truncate_string(&one_line(before_pattern), 30),
            truncate_string(&one_line(after_pattern), 30)
        ),
        PatternType::ConfigPattern { config_type, .. } => {
            format!("Config: {}", truncate_string(&one_line(config_type), 50))
        }
        PatternType::ToolPattern { tool_name, .. } => {
            format!("Tool: {}", truncate_string(&one_line(tool_name), 50))
        }
    }
}

fn pattern_example(pattern: &ExtractedPattern) -> Option<String> {
    if let Some(desc) = &pattern.description {
        let desc = truncate_string(&one_line(desc), 80);
        if !desc.is_empty() {
            return Some(desc);
        }
    }

    match &pattern.pattern_type {
        PatternType::ConstraintPattern { rule, .. } => Some(truncate_string(&one_line(rule), 80)),
        PatternType::CommandPattern { commands, .. } => commands
            .first()
            .map(|cmd| truncate_string(&one_line(cmd), 80)),
        PatternType::CodePattern { code, .. } => Some(truncate_string(&one_line(code), 80)),
        PatternType::WorkflowPattern { steps, .. } => steps
            .first()
            .map(|step| truncate_string(&one_line(&step.description), 80)),
        PatternType::DecisionPattern { condition, .. } => {
            Some(truncate_string(&one_line(condition), 80))
        }
        PatternType::ErrorPattern { error_type, .. } => {
            Some(truncate_string(&one_line(error_type), 80))
        }
        PatternType::RefactorPattern { before_pattern, .. } => {
            Some(truncate_string(&one_line(before_pattern), 80))
        }
        PatternType::ConfigPattern { context, .. } => Some(truncate_string(&one_line(context), 80)),
        PatternType::ToolPattern { use_cases, .. } => use_cases
            .first()
            .map(|case| truncate_string(&one_line(case), 80)),
    }
}

fn command_names(commands: &[String], limit: usize) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for cmd in commands {
        let mut parts = cmd.split_whitespace();
        if let Some(name) = parts.next() {
            let executable = Path::new(name)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(name);
            let mut label = executable.to_string();
            // For CLIs with subcommands, keep the operation without copying
            // arbitrary arguments (paths, search terms, credentials) into tags.
            if matches!(
                executable,
                "cargo"
                    | "git"
                    | "kubectl"
                    | "helm"
                    | "docker"
                    | "podman"
                    | "npm"
                    | "pnpm"
                    | "yarn"
                    | "go"
                    | "rustup"
                    | "gh"
                    | "pip"
                    | "uv"
                    | "terraform"
            ) {
                for part in parts.take(2) {
                    if !part.starts_with(|ch: char| ch.is_ascii_alphabetic())
                        || !part
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
                    {
                        break;
                    }
                    label.push(' ');
                    label.push_str(part);
                    if !matches!(
                        label.as_str(),
                        "kubectl rollout"
                            | "docker compose"
                            | "git remote"
                            | "git stash"
                            | "gh pr"
                            | "gh issue"
                            | "uv pip"
                    ) {
                        break;
                    }
                }
            }
            if seen.insert(label.clone()) {
                names.push(label);
            }
        }
        if names.len() >= limit {
            break;
        }
    }
    names
}

fn one_line(input: &str) -> String {
    input.replace(['\n', '\r'], " ")
}

fn sanitize_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push(' ');
        } else {
            out.push(' ');
        }
    }
    out
}

fn best_active_match(
    ctx: &AppContext,
    summary: &PatternSummary,
    search_limit: usize,
) -> Result<Option<SkillMatch>> {
    // Generic tags such as "commands" and "auto-extracted" would otherwise
    // suppress every gap after indexing a single unrelated generated skill.
    let subject = summary.label.split_once(": ").map_or("", |(_, body)| body);
    let query = sanitize_query(subject)
        .split_whitespace()
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>()
        .join(" AND ");
    if query.is_empty() {
        return Ok(None);
    }
    let docs = usize::try_from(ctx.search.num_docs()).unwrap_or(usize::MAX);
    let mut limit = search_limit.min(docs);
    let mut inspected = 0;
    while limit > 0 {
        let hits = ctx.search.search(&query, limit)?;
        for hit in hits.iter().skip(inspected) {
            if let Some(skill) = ctx.db.get_skill_candidate(&hit.skill_id)?
                && !skill.is_deprecated
            {
                return Ok(Some(SkillMatch {
                    skill_id: hit.skill_id.clone(),
                    name: hit.name.clone(),
                    score: hit.score,
                    layer: hit.layer.clone(),
                }));
            }
        }
        if hits.len() < limit || limit == docs {
            break;
        }
        // Stale or retired entries must not consume the active result limit.
        inspected = hits.len();
        limit = limit.saturating_mul(2).min(docs);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cass::mining::{EvidenceRef, ExtractedPattern, PatternType};

    fn make_pattern(pattern_type: PatternType) -> ExtractedPattern {
        ExtractedPattern {
            id: "test-pattern".to_string(),
            pattern_type,
            evidence: vec![EvidenceRef {
                session_id: "sess".to_string(),
                message_indices: vec![1],
                relevance: 0.5,
                snippet: None,
            }],
            confidence: 0.6,
            frequency: 1,
            tags: vec!["test".to_string()],
            description: Some("example description".to_string()),
            taint_label: None,
        }
    }

    #[test]
    fn one_line_strips_newlines() {
        let input = "hello\nworld\r\nok";
        assert_eq!(one_line(input), "hello world  ok");
    }

    #[test]
    fn command_names_dedup_and_limit() {
        let commands = vec![
            "rg foo".to_string(),
            "rg bar".to_string(),
            "cargo check".to_string(),
            "rg baz".to_string(),
        ];
        let names = command_names(&commands, 2);
        assert_eq!(names, vec!["rg".to_string(), "cargo check".to_string()]);
    }

    #[test]
    fn pattern_label_command_includes_command_names() {
        let pattern = make_pattern(PatternType::CommandPattern {
            commands: vec!["rg foo".to_string(), "cargo test".to_string()],
            frequency: 2,
            contexts: vec![],
        });
        let label = pattern_label(&pattern);
        assert!(label.contains("rg"));
        assert!(label.contains("cargo"));
    }

    #[test]
    fn sanitize_query_strips_colons_and_quotes() {
        let query = "Error: \"panic\"";
        let sanitized = sanitize_query(query);
        assert!(!sanitized.contains(':'));
        assert!(!sanitized.contains('"'));
    }

    #[test]
    fn test_session_marks_roundtrip() {
        let dir = tempfile::TempDir::new().unwrap();
        let record = SessionMarkRecord {
            session_id: "sess-42".to_string(),
            mark_type: "exemplary".to_string(),
            topics: vec!["debugging".to_string(), "rust".to_string()],
            reason: Some("Great bisect workflow".to_string()),
            marked_at: "2026-10-14T00:00:00Z".to_string(),
        };
        save_session_marks(dir.path(), std::slice::from_ref(&record)).unwrap();
        let loaded = load_session_marks(dir.path()).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].session_id, "sess-42");
        assert_eq!(loaded[0].topics, vec!["debugging", "rust"]);
    }

    #[test]
    fn test_session_marks_corrupt_store_returns_err() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session_marks.json");
        std::fs::write(&path, b"[{\"session_id\": \"s1\", truncated").unwrap();
        let err = load_session_marks(dir.path()).expect_err("corrupt store must error");
        assert!(
            err.to_string().contains("session marks"),
            "unexpected error: {err}"
        );
    }
}

#[derive(Debug, Default)]
struct ProjectAggregate {
    session_count: usize,
    first_seen: Option<DateTime<Utc>>,
    last_seen: Option<DateTime<Utc>>,
}

#[derive(Debug)]
struct PatternAggregate {
    label: String,
    source_paths: BTreeSet<String>,
    confidence_sum: f64,
    projects: HashMap<String, usize>,
    example: Option<String>,
    tags: Vec<String>,
}

impl PatternAggregate {
    fn record(&mut self, path: &str, project: &str, pattern: &ExtractedPattern) {
        if self.source_paths.insert(path.to_owned()) {
            self.confidence_sum += f64::from(pattern.confidence);
            *self.projects.entry(project.to_owned()).or_default() += 1;
            if self.example.is_none() {
                self.example = pattern_example(pattern);
            }
        }
    }

    fn new(label: String, tags: Vec<String>) -> Self {
        Self {
            label,
            source_paths: BTreeSet::new(),
            confidence_sum: 0.0,
            projects: HashMap::new(),
            example: None,
            tags,
        }
    }

    fn into_summary(
        self,
        ctx: &AppContext,
        pattern_id: &str,
        cass_override: Option<&Path>,
    ) -> Result<PatternSummary> {
        let mut projects: Vec<ProjectCount> = self
            .projects
            .into_iter()
            .map(|(project, count)| ProjectCount { project, count })
            .collect();
        projects.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.project.cmp(&b.project))
        });

        let source_paths: Vec<_> = self.source_paths.into_iter().collect();
        let occurrences = source_paths.len();
        let digest = pattern_id.trim_start_matches("pattern_");
        let id = format!("cross-project-{}", &digest[..16]);
        // A recommendation deliberately selects one operation. Make this
        // explicit to both callers, leaving general build defaults unchanged.
        let mut build_argv = exact_build_argv(ctx, &self.label, &id, &source_paths, cass_override)?;
        build_argv.push(format!("--pattern-id={pattern_id}"));
        build_argv.push("--min-patterns=1".into());
        let mut build_arguments = build_arguments(&self.label, &id, &source_paths, cass_override);
        if let Some(args) = &mut build_arguments {
            args["pattern_id"] = pattern_id.into();
            args["min_patterns"] = 1.into();
        }
        let defaults = super::build::QualityGates::default();
        Ok(PatternSummary {
            pattern_id: pattern_id.to_owned(),
            label: self.label,
            occurrences,
            projects,
            avg_confidence: self.confidence_sum / occurrences as f64,
            example: self.example,
            tags: self.tags,
            source_paths,
            build_argv,
            build_arguments,
            build_requirements: BuildRequirements {
                min_sessions: defaults.min_sessions,
                min_patterns: 1,
                additional_sessions_needed: defaults.min_sessions.saturating_sub(occurrences),
            },
        })
    }
}

#[derive(Debug, Serialize)]
struct CrossProjectReport {
    query: String,
    total_sessions: usize,
    total_projects: usize,
    projects: Vec<ProjectSummary>,
}

#[derive(Debug, Serialize)]
struct ProjectSummary {
    project: String,
    sessions: usize,
    share: f64,
    first_seen: Option<String>,
    last_seen: Option<String>,
}

#[derive(Debug, Serialize)]
struct CrossProjectPatternsReport {
    query: String,
    scanned_sessions: usize,
    patterns: Vec<PatternSummary>,
}

#[derive(Debug, Serialize)]
struct PatternSummary {
    pattern_id: String,
    label: String,
    occurrences: usize,
    projects: Vec<ProjectCount>,
    avg_confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    example: Option<String>,
    tags: Vec<String>,
    source_paths: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    build_argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_arguments: Option<serde_json::Value>,
    build_requirements: BuildRequirements,
}

#[derive(Debug, Serialize)]
struct BuildRequirements {
    min_sessions: usize,
    min_patterns: usize,
    /// Lower bound, before session quality and confidence filtering.
    additional_sessions_needed: usize,
}

#[derive(Debug, Serialize)]
struct ProjectCount {
    project: String,
    count: usize,
}

#[derive(Debug, Serialize)]
struct CrossProjectGapsReport {
    query: String,
    scanned_sessions: usize,
    gaps: Vec<GapSummary>,
}

#[derive(Debug, Serialize)]
struct GapSummary {
    #[serde(flatten)]
    pattern: PatternSummary,
    best_match: Option<SkillMatch>,
}

#[derive(Debug, Serialize)]
struct SkillMatch {
    skill_id: String,
    name: String,
    score: f32,
    layer: String,
}

fn print_build_requirements(layout: &mut HumanLayout, pattern: &PatternSummary) {
    let gates = &pattern.build_requirements;
    if gates.additional_sessions_needed > 0 {
        layout.push_line(format!(
            "  The selected pattern needs at least {} more qualifying session(s).",
            gates.additional_sessions_needed
        ));
    }
}

fn print_patterns(report: &CrossProjectPatternsReport) {
    let mut layout = HumanLayout::new();
    layout
        .title("Cross-Project Patterns")
        .kv("Query", &report.query)
        .kv("Scanned sessions", &report.scanned_sessions.to_string())
        .kv("Patterns", &report.patterns.len().to_string())
        .blank()
        .section("Top Patterns")
        .push_line(format!(
            "{:42} {:>6} {:>6} {:>8} {:>18}",
            "Pattern".bold(),
            "Count".bold(),
            "Proj".bold(),
            "Conf".bold(),
            "Top projects".bold()
        ))
        .push_line("-".repeat(90));

    for pattern in &report.patterns {
        let top_projects = pattern
            .projects
            .iter()
            .take(3)
            .map(|p| format!("{}({})", p.project, p.count))
            .collect::<Vec<_>>()
            .join(", ");

        let label = truncate_string(&pattern.label, 40);
        layout.push_line(format!(
            "{:42} {:>6} {:>6} {:>8.2} {:>18}",
            label,
            pattern.occurrences,
            pattern.projects.len(),
            pattern.avg_confidence,
            truncate_string(&top_projects, 18)
        ));

        if let Some(example) = &pattern.example {
            layout.push_line(format!("  {}", truncate_string(example, 80).dimmed()));
        }
        print_build_requirements(&mut layout, pattern);
    }

    println!("{}", layout.build());
}

fn print_gaps(report: &CrossProjectGapsReport) {
    let mut layout = HumanLayout::new();
    layout
        .title("Cross-Project Gaps")
        .kv("Query", &report.query)
        .kv("Scanned sessions", &report.scanned_sessions.to_string())
        .kv("Gaps", &report.gaps.len().to_string())
        .blank()
        .section("Top Gaps")
        .push_line(format!(
            "{:38} {:>6} {:>6} {:>8} {:>18}",
            "Pattern".bold(),
            "Count".bold(),
            "Proj".bold(),
            "Conf".bold(),
            "Best match".bold()
        ))
        .push_line("-".repeat(90));

    for GapSummary {
        pattern: gap,
        best_match,
    } in &report.gaps
    {
        let best = best_match.as_ref().map_or_else(
            || "-".to_string(),
            |m| format!("{} ({:.2})", m.skill_id, m.score),
        );
        let label = truncate_string(&gap.label, 36);
        layout.push_line(format!(
            "{:38} {:>6} {:>6} {:>8.2} {:>18}",
            label,
            gap.occurrences,
            gap.projects.len(),
            gap.avg_confidence,
            truncate_string(&best, 18)
        ));
        if let Some(example) = &gap.example {
            layout.push_line(format!("  {}", truncate_string(example, 80).dimmed()));
        }
        print_build_requirements(&mut layout, gap);
    }

    println!("{}", layout.build());
}

// =============================================================================
// ms coverage & ms mark
// =============================================================================

/// Arguments for `ms coverage`
#[derive(Args, Debug, Clone)]
pub struct CoverageArgs {
    /// Show all topics, uncovered topics, or a source-backed skill build recommendation
    #[arg(value_enum, default_value = "summary")]
    pub view: CoverageView,

    /// Minimum sessions required for a topic to be listed
    #[arg(long, default_value = "5")]
    pub min_sessions: usize,

    /// Optional CASS search query filter
    #[arg(long, default_value = "*")]
    pub query: String,

    /// Maximum sessions to scan
    #[arg(long, default_value = "500")]
    pub limit: usize,

    /// Maximum topics to display (0 = all; default 20, or 1 for suggest)
    #[arg(long)]
    pub top: Option<usize>,

    /// Override path to cass binary
    #[arg(long)]
    pub cass_path: Option<PathBuf>,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoverageView {
    Summary,
    Gaps,
    Suggest,
}

/// Arguments for `ms mark`
#[derive(Args, Debug, Clone)]
pub struct MarkArgs {
    /// Session ID or path to mark
    pub session: String,

    /// Mark session as an exemplary reference for skill extraction
    #[arg(long, conflicts_with_all = ["anti_pattern", "ignore"])]
    pub exemplary: bool,

    /// Mark session as an anti-pattern to avoid
    #[arg(long = "anti-pattern", conflicts_with_all = ["exemplary", "ignore"])]
    pub anti_pattern: bool,

    /// Exclude this session from both positive evidence and counterexample mining
    #[arg(long, conflicts_with_all = ["exemplary", "anti_pattern"])]
    pub ignore: bool,

    /// Comma-separated topics associated with this session
    #[arg(long)]
    pub topics: Option<String>,

    /// Reason or note explaining why the session was marked
    #[arg(long)]
    pub reason: Option<String>,
}

/// Persisted session mark record in `<ms_root>/session_marks.json`
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct SessionMarkRecord {
    pub session_id: String,
    pub mark_type: String,
    pub topics: Vec<String>,
    pub reason: Option<String>,
    pub marked_at: String,
}

impl SessionMarkRecord {
    pub(crate) fn excludes_positive_evidence(&self) -> bool {
        matches!(self.mark_type.as_str(), "ignore" | "anti_pattern")
    }
}

#[derive(Debug, Serialize)]
struct TopicCoverageItem {
    topic: String,
    sessions: usize,
    exemplary_marks: usize,
    anti_pattern_marks: usize,
    indexed_skills: usize,
}

#[derive(Debug, Serialize)]
struct CoverageReport {
    status: String,
    cass_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cass_error: Option<String>,
    min_sessions: usize,
    total_topics: usize,
    topics: Vec<TopicCoverageItem>,
}

#[derive(Debug, Clone, Eq, Hash, PartialEq)]
enum CoverageSource {
    Path(String),
    UnresolvedMark(String),
}

#[derive(Default)]
struct TopicEvidence {
    sessions: HashSet<CoverageSource>,
    exemplary: HashSet<CoverageSource>,
    anti_pattern: HashSet<CoverageSource>,
}

fn add_marked_topics(
    topics: &mut HashMap<String, TopicEvidence>,
    source: CoverageSource,
    source_marks: &[&SessionMarkRecord],
) {
    // Multiple aliases can carry conflicting marks. Ignore wins everywhere;
    // counterexamples must not also become exemplary positive evidence.
    if source_marks.iter().any(|mark| mark.mark_type == "ignore") {
        return;
    }
    let anti_pattern = source_marks
        .iter()
        .any(|mark| mark.mark_type == "anti_pattern");
    for mark in source_marks {
        for topic in &mark.topics {
            let topic = topic.trim().to_lowercase();
            if topic.is_empty() {
                continue;
            }
            let evidence = topics.entry(topic).or_default();
            evidence.sessions.insert(source.clone());
            if anti_pattern {
                evidence.anti_pattern.insert(source.clone());
            } else if mark.mark_type == "exemplary" {
                evidence.exemplary.insert(source.clone());
            }
        }
    }
}

fn collect_topic_evidence(
    sources: &[MatchedSource],
    marks: &[SessionMarkRecord],
) -> HashMap<String, TopicEvidence> {
    let mut topics: HashMap<String, TopicEvidence> = HashMap::new();
    let mut resolved_marks = HashSet::new();
    for source in sources {
        resolved_marks.extend(source.mark_indices.iter().copied());
        if source.is_ignored(marks) {
            continue;
        }
        let identity = CoverageSource::Path(source.matched.path.clone());
        if source.project() != "unknown" {
            let topic = source
                .project()
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .to_lowercase();
            if !topic.is_empty() {
                let entry = topics.entry(topic).or_default();
                entry.sessions.insert(identity.clone());
                if source.excludes_positive_evidence(marks) {
                    entry.anti_pattern.insert(identity.clone());
                } else if source
                    .mark_indices
                    .iter()
                    .any(|&i| marks[i].mark_type == "exemplary")
                {
                    entry.exemplary.insert(identity.clone());
                }
            }
        }
        let source_marks: Vec<_> = source
            .mark_indices
            .iter()
            .map(|&index| &marks[index])
            .collect();
        add_marked_topics(&mut topics, identity, &source_marks);
    }

    // Offline marks still contribute, including marks outside the selected CASS
    // window. Within that window aliases and project topics share the path key,
    // so one marked transcript cannot count twice as independent evidence.
    let mut unresolved: HashMap<&str, Vec<&SessionMarkRecord>> = HashMap::new();
    for (index, mark) in marks.iter().enumerate() {
        if !resolved_marks.contains(&index) {
            unresolved.entry(&mark.session_id).or_default().push(mark);
        }
    }
    for (reference, source_marks) in unresolved {
        add_marked_topics(
            &mut topics,
            CoverageSource::UnresolvedMark(reference.to_string()),
            &source_marks,
        );
    }
    topics
}

pub fn load_session_marks(ms_root: &std::path::Path) -> Result<Vec<SessionMarkRecord>> {
    let path = ms_root.join("session_marks.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| {
        MsError::Config(format!(
            "failed to read session marks store {}: {e}",
            path.display()
        ))
    })?;
    serde_json::from_str(&raw).map_err(|e| {
        MsError::Config(format!(
            "failed to parse session marks store {}: {e}",
            path.display()
        ))
    })
}

fn save_session_marks(ms_root: &std::path::Path, marks: &[SessionMarkRecord]) -> Result<()> {
    let path = ms_root.join("session_marks.json");
    let json = serde_json::to_string_pretty(marks)?;
    crate::core::recovery::atomic_write(&path, json.as_bytes())
}

/// Execute `ms mark`
pub fn run_mark(ctx: &AppContext, args: &MarkArgs) -> Result<()> {
    if !args.exemplary && !args.anti_pattern && !args.ignore {
        return Err(MsError::ValidationFailed(
            "Specify --exemplary, --anti-pattern, or --ignore when marking a session".to_string(),
        ));
    }

    let mark_type = if args.ignore {
        "ignore".to_string()
    } else if args.anti_pattern {
        "anti_pattern".to_string()
    } else {
        "exemplary".to_string()
    };

    let topics: Vec<String> = args
        .topics
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect();

    let record = SessionMarkRecord {
        session_id: args.session.clone(),
        mark_type: mark_type.clone(),
        topics: topics.clone(),
        reason: args.reason.clone(),
        marked_at: Utc::now().to_rfc3339(),
    };

    let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root)?;
    let mut marks = load_session_marks(&ctx.ms_root)?;
    if let Some(existing) = marks.iter_mut().find(|m| m.session_id == args.session) {
        *existing = record.clone();
    } else {
        marks.push(record.clone());
    }
    save_session_marks(&ctx.ms_root, &marks)?;

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::json!({
            "status": "ok",
            "mark": record,
            "total_marks": marks.len(),
        }));
    }

    let mut layout = HumanLayout::new();
    layout
        .title("Session Marked")
        .kv("Session", &record.session_id)
        .kv("Type", &record.mark_type)
        .kv(
            "Topics",
            &if record.topics.is_empty() {
                "-".to_string()
            } else {
                record.topics.join(", ")
            },
        );
    if let Some(reason) = &record.reason {
        layout.kv("Reason", reason);
    }
    println!("{}", layout.build());
    Ok(())
}

#[derive(Serialize)]
#[serde(untagged)]
enum CoverageOutput {
    Summary(CoverageReport),
    Opportunities {
        status: &'static str,
        view: &'static str,
        coverage_basis: &'static str,
        cass_available: bool,
        cass_error: Option<String>,
        min_sessions: usize,
        total_gaps: usize,
        topics: Vec<BuildOpportunity>,
    },
}

pub(super) fn coverage_json(ctx: &AppContext, args: &CoverageArgs) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(coverage_report(ctx, args)?)?)
}

fn coverage_report(ctx: &AppContext, args: &CoverageArgs) -> Result<CoverageOutput> {
    if args.limit == 0 {
        return Err(MsError::ValidationFailed(
            "limit must be greater than 0".to_string(),
        ));
    }
    let mut topic_skills: HashMap<String, usize> = HashMap::new();

    let marks = load_session_marks(&ctx.ms_root)?;

    // Resolve CASS sources and marks together before counting topic coverage.
    let cass_override = args
        .cass_path
        .as_deref()
        .map(super::build::resolve_cass_executable)
        .transpose()?;
    let configured_cass_path = explicit_cass_path(ctx, &cass_override);
    let client = cass_client(ctx, &cass_override);
    let cass_available = client.is_available();
    let mut sources = Vec::new();
    let cass_error = if cass_available {
        sources = collect_sources(&client, &args.query, args.limit, &marks)?;
        None
    } else if let Some(configured_path) = configured_cass_path {
        return Err(MsError::CassUnavailable(format!(
            "configured cass binary '{}' not found or not executable",
            configured_path.display()
        )));
    } else {
        Some("cass binary not found or not executable".to_string())
    };
    let mut topic_evidence = collect_topic_evidence(&sources, &marks);

    // Fold in indexed skills and their tags from SQLite.
    const SKILL_PAGE_SIZE: usize = 1000;
    let mut offset = 0usize;
    loop {
        let skills = ctx.db.list_skills(SKILL_PAGE_SIZE, offset)?;
        let count = skills.len();
        for skill in skills {
            if skill.is_deprecated {
                continue;
            }
            if !skill.metadata_json.trim().is_empty() {
                let meta: serde_json::Value =
                    serde_json::from_str(&skill.metadata_json).map_err(|err| {
                        MsError::Serialization(format!(
                            "failed to parse metadata_json for skill '{}': {err}",
                            skill.id
                        ))
                    })?;
                if let Some(tags) = meta.get("tags").and_then(|v| v.as_array()) {
                    let mut seen_tags = HashSet::new();
                    for tag in tags.iter().filter_map(|v| v.as_str()) {
                        let t = tag.trim().to_lowercase();
                        if !t.is_empty() && seen_tags.insert(t.clone()) {
                            *topic_skills.entry(t.clone()).or_insert(0) += 1;
                            topic_evidence.entry(t).or_default();
                        }
                    }
                }
            }
        }
        if count < SKILL_PAGE_SIZE {
            break;
        }
        offset += count;
    }

    if args.view != CoverageView::Summary {
        return report_build_opportunities(
            ctx,
            args,
            topic_evidence,
            &topic_skills,
            cass_error,
            cass_override.as_deref(),
        );
    }
    let mut topics: Vec<TopicCoverageItem> = topic_evidence
        .into_iter()
        .filter(|(_, evidence)| evidence.sessions.len() >= args.min_sessions)
        .map(|(topic, evidence)| TopicCoverageItem {
            exemplary_marks: evidence.exemplary.len(),
            anti_pattern_marks: evidence.anti_pattern.len(),
            indexed_skills: topic_skills.get(&topic).copied().unwrap_or(0),
            topic,
            sessions: evidence.sessions.len(),
        })
        .collect();

    topics.sort_by(|a, b| {
        b.sessions
            .cmp(&a.sessions)
            .then_with(|| a.topic.cmp(&b.topic))
    });
    let total_topics = topics.len();
    let top = args.top.unwrap_or(20);
    if top > 0 {
        topics.truncate(top);
    }

    Ok(CoverageOutput::Summary(CoverageReport {
        status: if cass_error.is_none() {
            "ok".to_string()
        } else {
            "partial".to_string()
        },
        cass_available,
        cass_error,
        min_sessions: args.min_sessions,
        total_topics,
        topics,
    }))
}

/// Execute `ms coverage`.
pub fn run_coverage(ctx: &AppContext, args: &CoverageArgs) -> Result<()> {
    let result = coverage_report(ctx, args)?;
    if ctx.output_format != OutputFormat::Human {
        return emit_json(&result);
    }
    let report = match result {
        CoverageOutput::Summary(report) => report,
        CoverageOutput::Opportunities {
            total_gaps,
            topics,
            cass_error,
            ..
        } => {
            return display_build_opportunities(total_gaps, topics, cass_error);
        }
    };

    if let Some(err) = &report.cass_error {
        eprintln!(
            "{}: CASS session data omitted from coverage report: {err}",
            "warning".yellow()
        );
    }

    let mut layout = HumanLayout::new();
    layout
        .title("Topic Session Coverage")
        .kv("Min sessions", &report.min_sessions.to_string())
        .kv("Matching topics", &report.total_topics.to_string())
        .blank()
        .section("Topics")
        .push_line(format!(
            "{:30} {:>10} {:>10} {:>10} {:>10}",
            "Topic".bold(),
            "Sessions".bold(),
            "Exemplary".bold(),
            "AntiPat".bold(),
            "Skills".bold()
        ))
        .push_line("-".repeat(76));

    for item in &report.topics {
        layout.push_line(format!(
            "{:30} {:>10} {:>10} {:>10} {:>10}",
            truncate_string(&item.topic, 30),
            item.sessions,
            item.exemplary_marks,
            item.anti_pattern_marks,
            item.indexed_skills
        ));
    }

    println!("{}", layout.build());
    Ok(())
}

#[derive(Debug, Serialize)]
struct BuildOpportunity {
    topic: String,
    eligible_sessions: usize,
    exemplary_sessions: usize,
    source_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_argv: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_arguments: Option<serde_json::Value>,
}

fn build_opportunities(
    evidence: HashMap<String, TopicEvidence>,
    skills: &HashMap<String, usize>,
    min_sessions: usize,
) -> Vec<BuildOpportunity> {
    let mut gaps = Vec::new();
    for (topic, evidence) in evidence {
        if skills.get(&topic).copied().unwrap_or(0) > 0 {
            continue;
        }
        // Unresolved marks can describe demand offline, but cannot authorize
        // a concrete source selection. Only return paths from the CASS scan.
        let mut sources: Vec<_> = evidence
            .sessions
            .iter()
            .filter_map(|source| match source {
                CoverageSource::Path(path) if !evidence.anti_pattern.contains(source) => {
                    Some((!evidence.exemplary.contains(source), path.clone()))
                }
                _ => None,
            })
            .collect();
        if sources.len() < min_sessions.max(1) {
            continue;
        }
        sources.sort();
        gaps.push(BuildOpportunity {
            topic,
            eligible_sessions: sources.len(),
            exemplary_sessions: sources.iter().filter(|(ordinary, _)| !ordinary).count(),
            source_paths: sources.into_iter().map(|(_, path)| path).collect(),
            build_argv: None,
            build_arguments: None,
        });
    }
    gaps.sort_by(|a, b| {
        b.eligible_sessions
            .cmp(&a.eligible_sessions)
            .then_with(|| b.exemplary_sessions.cmp(&a.exemplary_sessions))
            .then_with(|| a.topic.cmp(&b.topic))
    });
    gaps
}

/// Only a server-configured catalog can be replayed through MCP.
fn build_arguments(
    topic: &str,
    id: &str,
    sources: &[String],
    cass_override: Option<&Path>,
) -> Option<serde_json::Value> {
    let valid = |s: &str| !s.trim().is_empty() && !s.chars().any(char::is_control);
    (cass_override.is_none()
        && (1..=10_000).contains(&sources.len())
        && valid(topic)
        && sources.iter().all(|source| valid(source)))
    .then(|| {
        serde_json::json!({
            "query": topic, "name": id, "tags": [topic], "source_paths": sources,
        })
    })
}

fn report_build_opportunities(
    ctx: &AppContext,
    args: &CoverageArgs,
    topics: HashMap<String, TopicEvidence>,
    skills: &HashMap<String, usize>,
    cass_error: Option<String>,
    cass_override: Option<&Path>,
) -> Result<CoverageOutput> {
    use sha2::{Digest, Sha256};
    let mut items = build_opportunities(topics, skills, args.min_sessions);
    let total = items.len();
    let suggesting = args.view == CoverageView::Suggest;
    let top = args.top.unwrap_or(if suggesting { 1 } else { 20 });
    if top > 0 {
        items.truncate(top);
    }
    if suggesting {
        for item in &mut items {
            // Unicode- and punctuation-only topics also need a stable, distinct ID.
            let slug = crate::import::formatting::slugify(&item.topic);
            let digest = hex::encode(Sha256::digest(item.topic.as_bytes()));
            let id = format!(
                "coverage-{}-{}",
                slug.chars().take(36).collect::<String>(),
                &digest[..12]
            );
            item.build_argv = Some(exact_build_argv(
                ctx,
                &item.topic,
                &id,
                &item.source_paths,
                cass_override,
            )?);
            item.build_arguments =
                build_arguments(&item.topic, &id, &item.source_paths, cass_override);
        }
    }
    Ok(CoverageOutput::Opportunities {
        status: if cass_error.is_some() {
            "partial"
        } else {
            "ok"
        },
        view: if suggesting { "suggest" } else { "gaps" },
        coverage_basis: "active_indexed_skill_tag",
        cass_available: cass_error.is_none(),
        cass_error,
        min_sessions: args.min_sessions,
        total_gaps: total,
        topics: items,
    })
}

fn display_build_opportunities(
    total: usize,
    items: Vec<BuildOpportunity>,
    cass_error: Option<String>,
) -> Result<()> {
    if let Some(error) = cass_error {
        eprintln!("CASS coverage is incomplete: {error}");
    }
    println!("{total} topics with positive session evidence and no matching active skill tag.");
    for item in items {
        println!(
            "{}  ({} eligible sessions, {} exemplary)",
            item.topic, item.eligible_sessions, item.exemplary_sessions
        );
        if let Some(argv) = item.build_argv {
            // JSON preserves each argument verbatim, including quotes or spaces in paths.
            println!("  Build arguments: {}", serde_json::to_string(&argv)?);
        } else {
            for path in item.source_paths {
                println!("  {path}");
            }
        }
    }
    Ok(())
}
