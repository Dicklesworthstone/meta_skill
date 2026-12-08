use clap::{Args, Subcommand};

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_human, emit_json};
use crate::error::{MsError, Result};
use crate::sync::{ConflictStrategy, SkillSyncStatus, SyncConfig, SyncState};

#[derive(Args, Debug)]
pub struct ConflictsArgs {
    #[command(subcommand)]
    pub command: ConflictsCommand,
}

#[derive(Subcommand, Debug)]
pub enum ConflictsCommand {
    /// List unresolved conflicts
    List,
    /// Resolve a conflict by choosing a strategy
    Resolve(ConflictsResolveArgs),
}

#[derive(Args, Debug)]
pub struct ConflictsResolveArgs {
    pub skill: String,

    /// Strategy: prefer-local | prefer-remote | prefer-newest | keep-both
    #[arg(long)]
    pub strategy: String,

    /// Apply this skill's strategy immediately, preserving unrelated skills
    #[arg(long)]
    pub apply: bool,

    /// Sync a specific remote when applying
    #[arg(long)]
    pub remote: Option<String>,
}

pub fn run(ctx: &AppContext, args: &ConflictsArgs) -> Result<()> {
    match &args.command {
        ConflictsCommand::List => list(ctx),
        ConflictsCommand::Resolve(args) => resolve(ctx, args),
    }
}

fn list(ctx: &AppContext) -> Result<()> {
    let state = SyncState::load(&ctx.ms_root)?;
    let mut conflicts: Vec<_> = state
        .skill_states
        .values()
        .filter(|entry| {
            matches!(
                entry.status,
                SkillSyncStatus::Conflict | SkillSyncStatus::Diverged
            )
        })
        .map(|entry| entry.skill_id.clone())
        .collect();
    conflicts.sort();

    if ctx.output_format != OutputFormat::Human {
        emit_json(&serde_json::json!({
            "status": "ok",
            "conflicts": conflicts,
        }))
    } else {
        let mut layout = HumanLayout::new();
        layout.title("Sync Conflicts");
        if conflicts.is_empty() {
            layout.bullet("No conflicts recorded.");
        } else {
            for skill in conflicts {
                layout.bullet(&skill);
            }
        }
        emit_human(layout);
        Ok(())
    }
}

fn resolve(ctx: &AppContext, args: &ConflictsResolveArgs) -> Result<()> {
    let strategy = parse_strategy(&args.strategy)?;
    let skill_id = if ctx.db.get_skill(&args.skill)?.is_some() {
        args.skill.clone()
    } else if let Some(reference) =
        crate::core::resolution::resolve_skill_reference(&ctx.db, &args.skill)?
    {
        reference.skill.id
    } else {
        args.skill.clone()
    };
    ctx.git.skill_path(&skill_id).ok_or_else(|| {
        MsError::ValidationFailed(format!("invalid archived skill ID: {skill_id}"))
    })?;
    let mut config = SyncConfig::load()?;
    config
        .conflict_strategies
        .insert(skill_id.clone(), strategy);
    config.save()?;

    let mut sync_report = serde_json::Value::Null;
    let (applied, outcome) = if args.apply {
        let sync_args = super::sync::SyncArgs {
            remote: args.remote.clone(),
            force: true,
            ..Default::default()
        };
        super::sync::run_into(ctx, &sync_args, Some(&skill_id), Some(&mut sync_report))?;
        let reports = sync_report["reports"].as_array().ok_or_else(|| {
            MsError::Config("scoped sync did not return a resolution report".to_string())
        })?;
        let unresolved: Vec<_> = reports
            .iter()
            .filter(|report| sync_report_has_skill(report, "conflicts", &skill_id))
            .filter_map(|report| report["remote"].as_str())
            .collect();
        let changed: Vec<_> = reports
            .iter()
            .filter(|report| {
                sync_report_has_skill(report, "pulled", &skill_id)
                    || sync_report_has_skill(report, "pushed", &skill_id)
                    || (sync_report_has_skill(report, "resolved", &skill_id)
                        && !sync_report_has_skill(report, "conflicts", &skill_id))
            })
            .filter_map(|report| report["remote"].as_str())
            .collect();
        if !unresolved.is_empty() {
            let progress = if changed.is_empty() {
                String::new()
            } else {
                format!("; applied on {}", changed.join(", "))
            };
            return Err(MsError::Config(format!(
                "conflict for {skill_id} remains unresolved on {}; check the strategy and remote sync direction{progress}",
                unresolved.join(", ")
            )));
        }
        let applied = !changed.is_empty();
        let observed = applied
            || reports
                .iter()
                .any(|report| sync_report_has_skill(report, "skipped", &skill_id));
        if !observed {
            return Err(MsError::SkillNotFound(skill_id));
        }
        (applied, if applied { "applied" } else { "unchanged" })
    } else {
        (false, "strategy_saved")
    };

    if ctx.output_format != OutputFormat::Human {
        let mut payload = serde_json::json!({
            "status": "ok",
            "skill": skill_id,
            "strategy": args.strategy,
            "applied": applied,
            "outcome": outcome,
        });
        if args.apply {
            payload["sync"] = sync_report;
        }
        emit_json(&payload)
    } else {
        let mut layout = HumanLayout::new();
        layout
            .title(if args.apply {
                "Conflict Resolution"
            } else {
                "Conflict Strategy Updated"
            })
            .kv("Skill", &skill_id)
            .kv("Strategy", &args.strategy)
            .kv("Applied", &applied.to_string())
            .kv("Outcome", outcome);
        emit_human(layout);
        Ok(())
    }
}

fn sync_report_has_skill(report: &serde_json::Value, field: &str, skill_id: &str) -> bool {
    let deleted = format!("{skill_id} (deleted)");
    report[field].as_array().is_some_and(|values| {
        values.iter().any(|value| {
            value
                .as_str()
                .is_some_and(|id| id == skill_id || id == deleted.as_str())
        })
    })
}

fn parse_strategy(raw: &str) -> Result<ConflictStrategy> {
    match raw {
        "prefer-local" | "local" => Ok(ConflictStrategy::PreferLocal),
        "prefer-remote" | "remote" => Ok(ConflictStrategy::PreferRemote),
        "prefer-newest" | "newest" => Ok(ConflictStrategy::PreferNewest),
        "keep-both" | "both" => Ok(ConflictStrategy::KeepBoth),
        _ => Err(MsError::Config(format!("unknown conflict strategy: {raw}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parse_conflicts_list() {
        let args = crate::cli::Cli::parse_from(["ms", "conflicts", "list"]);
        if let crate::cli::Commands::Conflicts(conflicts) = args.command {
            if !matches!(conflicts.command, ConflictsCommand::List) {
                panic!("expected list command");
            }
        } else {
            panic!("expected conflicts command");
        }
    }
}
