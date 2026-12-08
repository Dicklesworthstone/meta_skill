//! Calibrate the utility of current rules from explicit, receipt-bound outcomes.

use std::collections::{HashMap, HashSet};

use clap::Args;
use serde::Serialize;

use crate::app::AppContext;
use crate::cli::output::{HumanLayout, OutputFormat, emit_human, emit_json};
use crate::core::SkillSlicer;
use crate::core::overlay::{OverlayContext, apply_overlays_from_dir_with_warnings};
use crate::core::resolution::{
    DbSkillRepository, SkillRepository, resolve_full, resolve_skill_reference,
};
use crate::core::skill::SliceType;
use crate::error::{MsError, Result};
use crate::suggestions::learning::LearningGuard;
use crate::suggestions::rules::{self, RuleCalibration};

#[derive(Args, Debug)]
pub struct CalibrateArgs {
    /// Skill ID or alias whose current rules should be calibrated
    pub skill: String,

    /// Minimum explicit followed-rule outcomes for the exact current content
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..))]
    pub min_observations: u64,

    /// Show the proposed strengths without changing learned packing weights
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct CalibrationRule {
    rule_id: String,
    content_hash: String,
    successful: u64,
    failed: u64,
    not_followed: u64,
    observations: u64,
    previous_strength: Option<f64>,
    strength: Option<f64>,
    status: &'static str,
}

#[derive(Debug, Serialize)]
pub(crate) struct CalibrationReport {
    pub skill_id: String,
    pub dry_run: bool,
    pub applied: bool,
    pub min_observations: u64,
    pub updated_rules: Vec<String>,
    pub removed_calibrations: Vec<String>,
    pub stale_observations: u64,
    pub rules: Vec<CalibrationRule>,
    pub warnings: Vec<String>,
}

pub fn run(ctx: &AppContext, args: &CalibrateArgs) -> Result<()> {
    let report = evaluate(ctx, args)?;
    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::json!({"status": "ok", "calibration": report}));
    }
    let mut layout = HumanLayout::new();
    layout
        .title(if report.dry_run {
            "Rule Calibration Preview"
        } else {
            "Rule Calibration"
        })
        .kv("Skill", &report.skill_id)
        .kv("Minimum observations", &report.min_observations.to_string())
        .kv("Changed weights", &report.updated_rules.len().to_string())
        .kv(
            "Removed stale weights",
            &report.removed_calibrations.len().to_string(),
        )
        .kv(
            "Excluded historical observations",
            &report.stale_observations.to_string(),
        );
    for rule in &report.rules {
        let strength = rule.strength.map_or_else(
            || "insufficient observations".to_string(),
            |strength| format!("strength {strength:.3}"),
        );
        layout.kv(
            &rule.rule_id,
            &format!(
                "{strength}; {} successful, {} failed, {} not followed",
                rule.successful, rule.failed, rule.not_followed,
            ),
        );
    }
    for warning in &report.warnings {
        layout.kv("Warning", warning);
    }
    emit_human(layout);
    Ok(())
}

/// The CLI and MCP use the same preparation, content matching, and atomic write.
pub(crate) fn evaluate(ctx: &AppContext, args: &CalibrateArgs) -> Result<CalibrationReport> {
    if args.min_observations == 0 {
        return Err(MsError::ValidationFailed(
            "min_observations must be greater than zero".into(),
        ));
    }
    let _guard = if args.dry_run {
        None
    } else {
        Some(LearningGuard::acquire(ctx)?)
    };
    let reference = resolve_skill_reference(&ctx.db, &args.skill)?
        .ok_or_else(|| MsError::SkillNotFound(args.skill.clone()))?;
    if reference.skill.is_deprecated {
        return Err(MsError::ValidationFailed(
            "cannot calibrate a retired skill without an active replacement".into(),
        ));
    }
    let skill_id = reference.skill.id;
    let repo = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let canonical = repo
        .get(&skill_id)?
        .ok_or_else(|| MsError::SkillNotFound(skill_id.clone()))?;
    let resolved = resolve_full(&canonical, &repo)?;
    let mut spec = resolved.spec;
    let overlays =
        apply_overlays_from_dir_with_warnings(&mut spec, &ctx.ms_root, &OverlayContext::from_env());
    crate::core::validation::validate_conditional_blocks(&spec)?;
    let mut warnings = reference.warnings;
    warnings.extend(
        resolved
            .warnings
            .iter()
            .map(|warning| format!("{warning:?}")),
    );
    warnings.extend(overlays.warnings.iter().map(ToString::to_string));

    let ids: Vec<_> = SkillSlicer::slice(&spec)
        .slices
        .into_iter()
        .filter(|slice| matches!(slice.slice_type, SliceType::Rule | SliceType::Policy))
        .map(|slice| slice.id)
        .collect();
    let exposures = rules::capture_exposures(&spec, &ids)?;
    let statistics = rules::outcome_stats(&ctx.db, &skill_id)?;
    let previous = rules::calibrations(&ctx.db, &skill_id)?;
    let by_identity: HashMap<_, _> = statistics
        .iter()
        .map(|stat| ((stat.rule_id.as_str(), stat.content_hash.as_str()), stat))
        .collect();
    let previous_by_id: HashMap<_, _> = previous
        .iter()
        .map(|record| (record.rule_id.as_str(), record))
        .collect();
    let current: HashSet<_> = exposures
        .iter()
        .map(|exposure| (exposure.rule_id.as_str(), exposure.content_hash.as_str()))
        .collect();
    let stale_observations = statistics
        .iter()
        .filter(|stat| !current.contains(&(stat.rule_id.as_str(), stat.content_hash.as_str())))
        .fold(0u64, |count, stat| {
            count
                .saturating_add(stat.successful)
                .saturating_add(stat.failed)
                .saturating_add(stat.not_followed)
        });

    let now = chrono::Utc::now().to_rfc3339();
    let mut records = Vec::new();
    let mut report_rules = Vec::new();
    let mut updated_rules = Vec::new();
    for exposure in &exposures {
        let stat = by_identity.get(&(exposure.rule_id.as_str(), exposure.content_hash.as_str()));
        let successful = stat.map_or(0, |stat| stat.successful);
        let failed = stat.map_or(0, |stat| stat.failed);
        let not_followed = stat.map_or(0, |stat| stat.not_followed);
        let observations = successful.saturating_add(failed);
        let old = previous_by_id
            .get(exposure.rule_id.as_str())
            .copied()
            .filter(|record| record.content_hash == exposure.content_hash);
        // A uniform Beta(1,1) prior avoids certainty from a handful of trials.
        // Non-followed rules and skill-wide success never become rule evidence.
        let strength = (observations >= args.min_observations)
            .then(|| (successful as f64 + 1.0) / (observations as f64 + 2.0));
        if let Some(strength) = strength {
            let unchanged = old.is_some_and(|record| {
                record.strength == strength && record.sample_count == observations
            });
            if !unchanged {
                updated_rules.push(exposure.rule_id.clone());
            }
            records.push(RuleCalibration {
                rule_id: exposure.rule_id.clone(),
                content_hash: exposure.content_hash.clone(),
                strength,
                sample_count: observations,
                updated_at: old
                    .filter(|_| unchanged)
                    .map_or_else(|| now.clone(), |record| record.updated_at.clone()),
            });
        }
        report_rules.push(CalibrationRule {
            rule_id: exposure.rule_id.clone(),
            content_hash: exposure.content_hash.clone(),
            successful,
            failed,
            not_followed,
            observations,
            previous_strength: old.map(|record| record.strength),
            strength,
            status: if strength.is_some() {
                "calibrated"
            } else {
                "insufficient_observations"
            },
        });
    }
    let retained: HashSet<_> = records
        .iter()
        .map(|record| record.rule_id.as_str())
        .collect();
    let removed_calibrations: Vec<_> = previous
        .iter()
        .filter(|record| !retained.contains(record.rule_id.as_str()))
        .map(|record| record.rule_id.clone())
        .collect();
    let changed = !updated_rules.is_empty() || !removed_calibrations.is_empty();
    if changed && !args.dry_run {
        rules::store_calibrations(&ctx.db, &skill_id, &records)?;
    }
    Ok(CalibrationReport {
        skill_id,
        dry_run: args.dry_run,
        applied: changed && !args.dry_run,
        min_observations: args.min_observations,
        updated_rules,
        removed_calibrations,
        stale_observations,
        rules: report_rules,
        warnings,
    })
}
