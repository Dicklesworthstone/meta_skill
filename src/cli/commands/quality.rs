//! ms quality - Compute skill quality scores

use std::collections::HashSet;
use std::path::PathBuf;

use clap::Args;
use serde::Serialize;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_json};
use crate::core::SkillSpec;
use crate::core::resolution::{DbSkillRepository, SkillRepository, resolve_skill_reference};
use crate::core::spec_lens::parse_markdown;
use crate::core::validation::read_skill_package;
use crate::error::{MsError, Result};
use crate::quality::{EffectivenessBreakdown, QualityContext, QualityScorer};

#[derive(Args, Debug)]
pub struct QualityArgs {
    /// Skill to score
    pub skill: Option<String>,

    /// Score all registered skills, including archive-only packages
    #[arg(long)]
    pub all: bool,

    /// Update stored `quality_score` in `SQLite`
    #[arg(long)]
    pub update: bool,
}

#[derive(Serialize)]
struct QualityOutput {
    skill_id: String,
    quality_score: f32,
    breakdown: QualityBreakdownOutput,
    issues: Vec<String>,
    suggestions: Vec<String>,
}

#[derive(Serialize)]
struct QualityBreakdownOutput {
    structure: f32,
    content: f32,
    evidence: f32,
    usage: f32,
    effectiveness: Option<EffectivenessBreakdown>,
    toolchain: f32,
    freshness: f32,
}

pub fn run(ctx: &AppContext, args: &QualityArgs) -> Result<()> {
    if !args.all && args.skill.is_none() {
        return Err(MsError::Config("missing skill (or use --all)".to_string()));
    }

    // Recover the last recorded observation before scoring, and keep updates
    // consistent with concurrent loads, feedback, outcomes and indexing.
    let _guard = crate::suggestions::learning::LearningGuard::acquire(ctx)?;
    let scorer = QualityScorer::with_defaults();
    let mut outputs = Vec::new();
    let detected_project_tags: Vec<String> = std::env::current_dir()
        .ok()
        .map(|cwd| {
            use crate::context::{DefaultDetector, ProjectDetector};
            DefaultDetector::new()
                .detect(&cwd)
                .into_iter()
                .map(|d| d.project_type.name().to_lowercase())
                .collect()
        })
        .unwrap_or_default();

    let mut seen = HashSet::new();
    for target in quality_targets(ctx, args)? {
        let (spec, mut context) = quality_input(ctx, &target, args.update)?;
        let skill_id = spec.metadata.id.clone();
        // Deprecated references can resolve to the same active replacement.
        // Score and update that canonical identity only once.
        if !seen.insert(skill_id.clone()) {
            continue;
        }
        context.toolchain_match = compute_toolchain_match(&spec, &detected_project_tags);

        let score = scorer.score_spec(&spec, &context);

        if args.update {
            ctx.db
                .update_skill_quality(&skill_id, f64::from(score.overall))?;
        }

        let output = QualityOutput {
            skill_id: skill_id.clone(),
            quality_score: score.overall,
            breakdown: QualityBreakdownOutput {
                structure: score.breakdown.structure,
                content: score.breakdown.content,
                evidence: score.breakdown.evidence,
                usage: score.breakdown.usage,
                effectiveness: score.breakdown.effectiveness,
                toolchain: score.breakdown.toolchain,
                freshness: score.breakdown.freshness,
            },
            issues: score
                .issues
                .iter()
                .map(|issue| format!("{issue:?}"))
                .collect(),
            suggestions: score.suggestions.clone(),
        };
        outputs.push(output);
    }

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "count": outputs.len(),
            "results": outputs,
        });
        emit_json(&payload)
    } else {
        let mut layout = HumanLayout::new();
        layout.title("Skill Quality");
        for output in outputs {
            layout
                .section(&output.skill_id)
                .kv("Quality", &format!("{:.2}", output.quality_score))
                .kv("Structure", &format!("{:.2}", output.breakdown.structure))
                .kv("Content", &format!("{:.2}", output.breakdown.content))
                .kv("Evidence", &format!("{:.2}", output.breakdown.evidence))
                .kv("Usage", &format!("{:.2}", output.breakdown.usage))
                .kv("Toolchain", &format!("{:.2}", output.breakdown.toolchain))
                .kv("Freshness", &format!("{:.2}", output.breakdown.freshness))
                .blank();
            if let Some(observed) = output.breakdown.effectiveness {
                layout
                    .kv("Observed effectiveness", &format!("{:.2}", observed.score))
                    .kv("Uses with outcomes", &observed.observed_uses.to_string())
                    .kv("Explicit feedback", &observed.feedback_count.to_string())
                    .blank();
            }
            if !output.issues.is_empty() {
                layout.bullet("Issues:");
                for issue in &output.issues {
                    layout.push_line(format!("  - {issue}"));
                }
                layout.blank();
            }
            if !output.suggestions.is_empty() {
                layout.bullet("Suggestions:");
                for suggestion in &output.suggestions {
                    layout.push_line(format!("  - {suggestion}"));
                }
                layout.blank();
            }
        }
        crate::cli::output::emit_human(layout);
        Ok(())
    }
}

enum QualityTarget {
    Registered(String),
    Source(PathBuf),
}

fn quality_targets(ctx: &AppContext, args: &QualityArgs) -> Result<Vec<QualityTarget>> {
    if args.all {
        let mut targets = Vec::new();
        loop {
            let records = ctx.db.list_skills(200, targets.len())?;
            if records.is_empty() {
                return Ok(targets);
            }
            targets.extend(
                records
                    .into_iter()
                    .map(|record| QualityTarget::Registered(record.id)),
            );
        }
    }
    let input = args
        .skill
        .as_deref()
        .ok_or_else(|| MsError::Config("missing skill (or use --all)".to_string()))?;
    if let Some(resolved) = resolve_skill_reference(&ctx.db, input)? {
        return Ok(vec![QualityTarget::Registered(resolved.skill.id)]);
    }
    let mut named = ctx.db.get_skills_by_name(input)?;
    if named.len() > 1 {
        return Err(MsError::ValidationFailed(format!(
            "multiple skills are named '{input}'; use an exact skill ID"
        )));
    }
    if let Some(record) = named.pop() {
        return Ok(vec![QualityTarget::Registered(record.id)]);
    }
    Ok(vec![QualityTarget::Source(
        crate::cli::commands::resolve_skill_markdown(ctx, input)?,
    )])
}

fn registered_quality_input(ctx: &AppContext, id: &str) -> Result<(SkillSpec, QualityContext)> {
    let spec = DbSkillRepository::with_archive(&ctx.db, &ctx.git)
        .get(id)?
        .ok_or_else(|| MsError::SkillNotFound(id.to_string()))?;
    let mut context = QualityContext::from_database(&ctx.db, &spec.metadata.id)?;
    context.modified_at = ctx
        .db
        .get_skill(&spec.metadata.id)?
        .and_then(|record| parse_modified_at(&record.modified_at));
    Ok((spec, context))
}

fn quality_input(
    ctx: &AppContext,
    target: &QualityTarget,
    update: bool,
) -> Result<(SkillSpec, QualityContext)> {
    let path = match target {
        QualityTarget::Registered(id) => return registered_quality_input(ctx, id),
        QualityTarget::Source(path) => path,
    };
    let raw = std::fs::read_to_string(path)?;
    let (spec, evidence) = if path.file_name().is_some_and(|name| name == "SKILL.md") {
        read_skill_package(path, &raw)?
    } else {
        (parse_markdown(&raw)?, None)
    };
    if update {
        let (registered, context) =
            registered_quality_input(ctx, &spec.metadata.id).map_err(|err| {
                MsError::ValidationFailed(format!(
                    "cannot update quality for {}: {err}; index this package first",
                    path.display()
                ))
            })?;
        if crate::storage::tx::compute_content_hash(&spec)?
            != crate::storage::tx::compute_content_hash(&registered)?
        {
            return Err(MsError::ValidationFailed(format!(
                "{} differs from its registered canonical package; index it before updating quality",
                path.display()
            )));
        }
        return Ok((registered, context));
    }

    // An explicit source path is a preview. Do not borrow outcomes from a
    // different registered package that happens to use the same skill ID.
    let context = QualityContext {
        evidence_count: evidence.map(|index| {
            index
                .rules
                .values()
                .filter(|references| !references.is_empty())
                .count() as u64
        }),
        ..QualityContext::default()
    };
    Ok((spec, context))
}

fn compute_toolchain_match(spec: &crate::core::SkillSpec, detected_tags: &[String]) -> bool {
    if detected_tags.is_empty() {
        return true;
    }
    const KNOWN_TECH_TAGS: &[&str] = &[
        "rust",
        "python",
        "javascript",
        "typescript",
        "go",
        "java",
        "csharp",
        "cpp",
        "ruby",
        "php",
        "swift",
        "kotlin",
        "scala",
        "elixir",
        "haskell",
        "clojure",
        "lua",
        "zig",
        "nix",
    ];
    let skill_tech_tags: Vec<String> = spec
        .metadata
        .tags
        .iter()
        .chain(spec.metadata.requires.iter())
        .map(|t| t.to_lowercase())
        .filter(|t| KNOWN_TECH_TAGS.contains(&t.as_str()))
        .collect();
    if skill_tech_tags.is_empty() {
        return true;
    }
    skill_tech_tags.iter().any(|t| detected_tags.contains(t))
}

fn parse_modified_at(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S") {
        return Some(chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
            dt,
            chrono::Utc,
        ));
    }
    None
}
