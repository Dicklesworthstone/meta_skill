//! ms test - Run skill tests

use clap::Args;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_json};
use crate::error::{MsError, Result};
use crate::testing::{SkillTestRunner, TestOptions, TestStatus};

#[derive(Args, Debug)]
pub struct TestArgs {
    /// Skill to test (or all if not specified)
    pub skill: Option<String>,

    /// Run tests for all skills
    #[arg(long)]
    pub all: bool,

    /// Run a specific test by name
    #[arg(long)]
    pub test: Option<String>,

    /// Only run tests with these tags (comma-separated)
    #[arg(long)]
    pub tags: Option<String>,

    /// Skip tests with these tags (comma-separated)
    #[arg(long)]
    pub exclude_tags: Option<String>,

    /// Shared setup/main timeout (e.g., 30s, 2m); cleanup gets up to 5s separately
    #[arg(long)]
    pub timeout: Option<String>,

    /// Stop on first failure
    #[arg(long)]
    pub fail_fast: bool,
}

pub fn run(ctx: &AppContext, args: &TestArgs) -> Result<()> {
    let options = TestOptions {
        verbose: ctx.verbosity > 0,
        fail_fast: args.fail_fast,
        test_name: args.test.clone(),
        include_tags: parse_tags(args.tags.as_deref()),
        exclude_tags: parse_tags(args.exclude_tags.as_deref()),
        timeout_override: args.timeout.as_deref().map(parse_duration).transpose()?,
    };

    let runner = SkillTestRunner::new(ctx, options);

    let reports = if args.all || args.skill.is_none() {
        runner.run_all()?
    } else {
        vec![runner.run_for_skill(args.skill.as_ref().unwrap())?]
    };

    let failed = reports.iter().filter(|r| !r.success()).count();

    if ctx.output_format != OutputFormat::Human {
        let status = if failed > 0 { "partial" } else { "ok" };
        let payload = serde_json::json!({
            "status": status,
            "count": reports.len(),
            "reports": reports,
        });
        emit_json(&payload)?;
    } else {
        render_human(&reports);
    }

    if failed > 0 {
        return Err(MsError::TestsFailed(format!(
            "tests failed for {failed} of {} skill(s)",
            reports.len()
        )));
    }
    Ok(())
}

fn render_human(reports: &[crate::testing::SkillTestReport]) {
    let mut layout = HumanLayout::new();
    layout.title("Skill Tests");

    for report in reports {
        let status = if report.failed == 0 { "PASS" } else { "FAIL" };
        layout
            .section(&format!("{} ({})", report.skill_id, status))
            .kv("Tests", &report.tests_run.to_string())
            .kv("Passed", &report.passed.to_string())
            .kv("Failed", &report.failed.to_string())
            .kv("Skipped", &report.skipped.to_string())
            .kv("Duration", &format!("{}ms", report.duration_ms))
            .blank();

        for result in &report.results {
            let line = match result.status {
                TestStatus::Passed => format!("[PASS] {}", result.name),
                TestStatus::Failed => format!("[FAIL] {}", result.name),
                TestStatus::Skipped => format!("[SKIP] {}", result.name),
                TestStatus::Timeout => format!("[TIME] {}", result.name),
            };
            layout.push_line(line);
            if !result.failures.is_empty() {
                for failure in &result.failures {
                    layout.push_line(format!("  - {failure}"));
                }
            }
        }
        layout.blank();
    }

    crate::cli::output::emit_human(layout);
}

fn parse_tags(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(std::string::ToString::to_string)
        .collect()
}

fn parse_duration(raw: &str) -> Result<std::time::Duration> {
    let trimmed = raw.trim();
    let invalid = || {
        MsError::ValidationFailed(format!(
            "invalid --timeout {raw:?}; use a positive whole number followed by ms, s, or m (for example 250ms, 30s, or 2m)"
        ))
    };
    let split = trimmed
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (value, suffix) = trimmed.split_at(split);
    let value: u64 = value.parse().map_err(|_| invalid())?;
    let duration = match suffix {
        "ms" => std::time::Duration::from_millis(value),
        "s" | "" => std::time::Duration::from_secs(value),
        "m" => std::time::Duration::from_secs(value.checked_mul(60).ok_or_else(invalid)?),
        _ => return Err(invalid()),
    };
    if duration.is_zero() || std::time::Instant::now().checked_add(duration).is_none() {
        return Err(invalid());
    }
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timeout_accepts_only_positive_durations_with_a_supported_suffix() {
        for (raw, expected) in [
            ("250ms", Duration::from_millis(250)),
            ("30s", Duration::from_secs(30)),
            ("2m", Duration::from_secs(120)),
            ("7", Duration::from_secs(7)),
            (" 20s ", Duration::from_secs(20)),
        ] {
            assert_eq!(parse_duration(raw).unwrap(), expected);
        }
        for raw in [
            "",
            "ms",
            "0",
            "0ms",
            "0s",
            "0m",
            "-1s",
            "+1s",
            "1.5s",
            "1s2",
            "1m2",
            "1 2s",
            "1h",
            "later",
            "18446744073709551616s",
            "18446744073709551615m",
        ] {
            assert!(parse_duration(raw).is_err(), "accepted {raw:?}");
        }
    }
}
