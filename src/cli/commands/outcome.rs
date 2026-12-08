//! ms outcome - Record implicit success/failure outcomes.

use clap::Args;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_json};
use crate::error::{MsError, Result};

#[derive(Args, Debug)]
pub struct OutcomeArgs {
    /// Skill ID or name
    pub skill: String,

    /// Mark latest usage as success
    #[arg(long)]
    pub success: bool,

    /// Mark latest usage as failure
    #[arg(long)]
    pub failure: bool,

    /// Session that received the skill (defaults to MS_SESSION_ID)
    #[arg(long)]
    pub session: Option<String>,

    /// Exact usage receipt returned by load; supports delayed outcomes
    #[arg(long)]
    pub usage: Option<String>,

    /// Record an outcome for one complete rule delivered by this usage receipt
    #[arg(long, requires = "usage")]
    pub rule: Option<String>,

    /// Record that the rule was not followed; excluded from strength calibration
    #[arg(long, requires = "rule")]
    pub not_followed: bool,
}

pub fn run(ctx: &AppContext, args: &OutcomeArgs) -> Result<()> {
    if args.success == args.failure {
        return Err(MsError::ValidationFailed(
            "provide exactly one of --success or --failure".to_string(),
        ));
    }

    if let Some(rule_id) = &args.rule {
        let result = crate::suggestions::rules::record_rule_outcome(
            ctx,
            &args.skill,
            rule_id,
            args.success,
            !args.not_followed,
            crate::suggestions::learning::FeedbackTarget {
                session_id: args.session.as_deref(),
                usage_id: args.usage.as_deref(),
            },
        )?;
        if ctx.output_format != OutputFormat::Human {
            return emit_json(&serde_json::json!({
                "status": "ok",
                "skill_id": result.skill_id,
                "rule_id": result.rule_id,
                "usage_id": result.usage_id,
                "session_id": result.session_id,
                "content_hash": result.content_hash,
                "success": result.success,
                "followed": result.followed,
                "replayed": result.replayed,
            }));
        }
        let mut layout = HumanLayout::new();
        layout
            .title("Rule Outcome Recorded")
            .kv("Skill", &result.skill_id)
            .kv("Rule", &result.rule_id)
            .kv("Usage", &result.usage_id)
            .kv("Followed", if result.followed { "yes" } else { "no" })
            .kv(
                "Outcome",
                if result.success { "success" } else { "failure" },
            );
        crate::cli::output::emit_human(layout);
        return Ok(());
    }

    let success = args.success;
    let result = crate::suggestions::learning::record_outcome(
        ctx,
        &args.skill,
        success,
        crate::suggestions::learning::FeedbackTarget {
            session_id: args.session.as_deref(),
            usage_id: args.usage.as_deref(),
        },
    )?;
    let contextual_reward = if success { 1.0 } else { 0.0 };
    let aggregated_reward = contextual_reward;

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "skill_id": result.skill_id,
            "usage_id": result.usage_id,
            "session_id": result.session_id,
            "replayed": result.replayed,
            "success": success,
            "contextual_reward": contextual_reward,
            "aggregated_reward": aggregated_reward,
        });
        return emit_json(&payload);
    }

    let mut layout = HumanLayout::new();
    layout
        .title("Outcome Recorded")
        .kv("Skill", &result.skill_id)
        .kv("Outcome", if success { "success" } else { "failure" })
        .kv("Reward", &format!("{aggregated_reward:.2}"));
    if let Some(usage_id) = &result.usage_id {
        layout.kv("Usage", usage_id);
    }
    if let Some(session_id) = &result.session_id {
        layout.kv("Session", session_id);
    }
    crate::cli::output::emit_human(layout);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Parser, Subcommand};

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: TestCommand,
    }

    #[derive(Subcommand)]
    enum TestCommand {
        Outcome(OutcomeArgs),
    }

    #[test]
    fn parse_outcome_success() {
        let parsed = TestCli::parse_from([
            "test",
            "outcome",
            "skill-1",
            "--success",
            "--session",
            "agent-a",
            "--usage",
            "load-receipt",
        ]);
        let TestCommand::Outcome(args) = parsed.cmd;
        assert_eq!(args.skill, "skill-1");
        assert!(args.success);
        assert!(!args.failure);
        assert_eq!(args.session.as_deref(), Some("agent-a"));
        assert_eq!(args.usage.as_deref(), Some("load-receipt"));
    }

    #[test]
    fn parse_outcome_failure() {
        let parsed = TestCli::parse_from(["test", "outcome", "skill-1", "--failure"]);
        let TestCommand::Outcome(args) = parsed.cmd;
        assert_eq!(args.skill, "skill-1");
        assert!(!args.success);
        assert!(args.failure);
    }
}
