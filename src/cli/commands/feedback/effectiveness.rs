//! Measure observed outcomes for tracked loads independently from explicit feedback.

use std::collections::BTreeMap;

use clap::Args;
use fsqlite::compat::RowExt;
use serde::Serialize;

use crate::app::AppContext;
use crate::cli::output::{HumanLayout, OutputFormat, emit_human, emit_json_for_format};
use crate::error::Result;
use crate::ms_params as params;
use crate::storage::{ConnectionExt, Database};
use crate::suggestions::learning::LearningGuard;

use super::resolve_skill_id;

#[derive(Args, Debug)]
pub struct EffectivenessArgs {
    /// Skill ID or alias
    skill: String,
    /// Number of recent loads to show (0 for totals only)
    #[arg(long, default_value_t = 10)]
    limit: u32,
    /// Skip this many loads in the recent history, newest first
    #[arg(long, default_value_t = 0)]
    offset: u32,
}

#[derive(Default, Serialize)]
struct Outcomes {
    tracked_uses: i64,
    successful: i64,
    failed: i64,
    unknown: i64,
    success_rate: Option<f64>,
    outcome_coverage: Option<f64>,
}

impl Outcomes {
    fn observe(&mut self, signal: Option<i64>, count: i64) {
        self.tracked_uses += count;
        match signal {
            Some(1) => self.successful += count,
            Some(0) => self.failed += count,
            _ => self.unknown += count,
        }
        let known = self.successful + self.failed;
        self.success_rate = (known > 0).then(|| self.successful as f64 / known as f64);
        self.outcome_coverage = Some(known as f64 / self.tracked_uses as f64);
    }
}

#[derive(Serialize)]
struct ProjectOutcomes {
    project_path: Option<String>,
    #[serde(flatten)]
    outcomes: Outcomes,
}

#[derive(Default, Serialize)]
struct Feedback {
    records: i64,
    positive: i64,
    negative: i64,
    rated: i64,
    average_rating: Option<f64>,
}

#[derive(Serialize)]
struct TrackedUse {
    usage_id: Option<String>,
    session_id: Option<String>,
    used_at: String,
    project_path: Option<String>,
    disclosure_level: i64,
    outcome: &'static str,
}

#[derive(Serialize)]
struct Report {
    skill_id: String,
    outcomes: Outcomes,
    feedback: Feedback,
    projects: Vec<ProjectOutcomes>,
    recent_uses: Vec<TrackedUse>,
}

fn report(db: &Database, skill_id: String, limit: u32, offset: u32) -> Result<Report> {
    let observations: Vec<(Option<String>, Option<i64>, i64)> = db.conn().query_map_collect(
        "SELECT project_path, success_signal, COUNT(*) FROM skill_usage
         WHERE skill_id = ? GROUP BY project_path, success_signal",
        params![skill_id],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
    )?;
    let mut outcomes = Outcomes::default();
    let mut projects = BTreeMap::<Option<String>, Outcomes>::new();
    for (project, signal, count) in observations {
        outcomes.observe(signal, count);
        projects.entry(project).or_default().observe(signal, count);
    }

    let ratings: Vec<(String, Option<i64>, i64)> = db.conn().query_map_collect(
        "SELECT feedback_type, rating, COUNT(*) FROM skill_feedback
         WHERE skill_id = ? GROUP BY feedback_type, rating",
        params![skill_id],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
    )?;
    let mut feedback = Feedback::default();
    let mut stars = 0.0;
    for (kind, rating, count) in ratings {
        feedback.records += count;
        match kind.as_str() {
            "positive" => feedback.positive += count,
            "negative" => feedback.negative += count,
            _ => {}
        }
        if let Some(rating @ 1..=5) = rating {
            feedback.rated += count;
            stars += rating as f64 * count as f64;
        }
    }
    feedback.average_rating = (feedback.rated > 0).then(|| stars / feedback.rated as f64);

    let recent_uses = db.conn().query_map_collect(
        "SELECT r.id, r.session_id, u.used_at, u.project_path, u.disclosure_level, u.success_signal
         FROM skill_usage u LEFT JOIN skill_usage_receipts r ON r.usage_id = u.id
         WHERE u.skill_id = ? ORDER BY u.used_at DESC, u.id DESC LIMIT ? OFFSET ?",
        params![skill_id, i64::from(limit), i64::from(offset)],
        |row| {
            Ok(TrackedUse {
                usage_id: row.get_typed(0)?,
                session_id: row.get_typed(1)?,
                used_at: row.get_typed(2)?,
                project_path: row.get_typed(3)?,
                disclosure_level: row.get_typed(4)?,
                outcome: match row.get_typed(5)? {
                    Some(1_i64) => "success",
                    Some(0) => "failure",
                    _ => "unknown",
                },
            })
        },
    )?;
    Ok(Report {
        skill_id,
        outcomes,
        feedback,
        projects: projects
            .into_iter()
            .map(|(project_path, outcomes)| ProjectOutcomes {
                project_path,
                outcomes,
            })
            .collect(),
        recent_uses,
    })
}

pub(super) fn run(ctx: &AppContext, args: &EffectivenessArgs) -> Result<()> {
    let _guard = LearningGuard::acquire(ctx)?;
    let skill = resolve_skill_id(ctx, &args.skill)?;
    let report = report(&ctx.db, skill, args.limit, args.offset)?;
    if ctx.output_format != OutputFormat::Human {
        return emit_json_for_format(
            &serde_json::json!({"status": "ok", "report": report}),
            ctx.output_format,
        );
    }

    let outcomes = &report.outcomes;
    let feedback = &report.feedback;
    let mut layout = HumanLayout::new();
    layout
        .title("Skill effectiveness")
        .kv("Skill", &report.skill_id)
        .kv("Tracked loads", &outcomes.tracked_uses.to_string())
        .kv(
            "Outcomes",
            &format!(
                "{} successful, {} failed, {} unknown",
                outcomes.successful, outcomes.failed, outcomes.unknown
            ),
        )
        .kv(
            "Success rate",
            &outcomes.success_rate.map_or_else(
                || "No known outcomes".into(),
                |rate| format!("{:.1}% of known outcomes", rate * 100.0),
            ),
        )
        .kv(
            "Outcome coverage",
            &outcomes.outcome_coverage.map_or_else(
                || "No tracked loads".into(),
                |rate| format!("{:.1}% of loads", rate * 100.0),
            ),
        )
        .kv(
            "Feedback",
            &format!(
                "{} records, {} positive, {} negative",
                feedback.records, feedback.positive, feedback.negative
            ),
        )
        .kv(
            "Average rating",
            &feedback.average_rating.map_or_else(
                || "No ratings".into(),
                |rating| format!("{rating:.2}/5 ({} ratings)", feedback.rated),
            ),
        );
    if !report.projects.is_empty() {
        layout.section("Outcomes by project");
        for project in &report.projects {
            let counts = &project.outcomes;
            layout.kv(
                project
                    .project_path
                    .as_deref()
                    .unwrap_or("(unknown project)"),
                &format!(
                    "{} successful, {} failed, {} unknown",
                    counts.successful, counts.failed, counts.unknown
                ),
            );
        }
    }
    if !report.recent_uses.is_empty() {
        layout.section("Recent loads");
        for usage in &report.recent_uses {
            layout.kv(
                usage.usage_id.as_deref().unwrap_or("(no receipt)"),
                &format!(
                    "{} · {} · level {} · {} · {}",
                    usage.used_at,
                    usage.project_path.as_deref().unwrap_or("(unknown project)"),
                    usage.disclosure_level,
                    usage.outcome,
                    usage.session_id.as_deref().unwrap_or("(no session)")
                ),
            );
        }
    }
    emit_human(layout);
    Ok(())
}
