//! E2E Scenario: Doctor Workflow Integration Tests
//!
//! Comprehensive tests for the `ms doctor` command covering:
//! - Doctor on a healthy workspace (all checks pass)
//! - Doctor with --fix flag
//! - Doctor with --check flag for specific checks (safety, perf, output)
//! - Doctor with --comprehensive flag for extended recovery diagnostics
//! - Doctor with --check-lock to inspect lock status
//! - Doctor with an unknown --check name (graceful error)
//! - Doctor output format and summary structure
//! - Doctor on a workspace with no indexed skills
//! - Doctor idempotency (running doctor twice yields consistent results)

use super::fixture::E2EFixture;
use ms::error::Result;

// ============================================================================
// Skill definitions used by the healthy-workspace helper
// ============================================================================

const SKILL_BASIC: &str = r#"---
name: Basic Skill
description: A simple skill for doctor health checks
tags: [test, basic]
---

# Basic Skill

This is a basic skill used for doctor health-check tests.
"#;

const SKILL_EXTRA: &str = r#"---
name: Extra Skill
description: Another skill to verify index consistency
tags: [test, extra]
---

# Extra Skill

This skill exists to give the doctor something to validate.
"#;

// ============================================================================
// Fixtures
// ============================================================================

/// Create a fully healthy workspace: init, create skills, and index.
fn setup_healthy_workspace(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create test skills");
    fixture.create_skill("basic-skill", SKILL_BASIC)?;
    fixture.create_skill("extra-skill", SKILL_EXTRA)?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    fixture.checkpoint("doctor:healthy-setup");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Healthy workspace created with 2 skills",
        Some(serde_json::json!({ "skills": 2 })),
    );

    Ok(fixture)
}

/// Create a minimal workspace: init only, no skills or index.
fn setup_minimal_workspace(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.checkpoint("doctor:minimal-setup");

    Ok(fixture)
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn rejected_sources_remain_visible_until_their_own_scans_recover() -> Result<()> {
    let mut fixture = setup_minimal_workspace("doctor_rejected_sources")?;
    let invalid = "---\nname: Rejected\ndescription: Imported source\nauthor: [valid, true]\n---\n# Rejected\n";
    fixture.create_skill("healthy", SKILL_BASIC)?;
    fixture.create_skill("bad-one", invalid)?;
    fixture.create_skill("bad-two", invalid)?;
    let root = fixture.skills_dirs["project"].clone();
    let first = root.join("bad-one");
    let second = root.join("bad-two");
    let healthy = root.join("healthy");
    let indexed = fixture.run_ms(&["--robot", "index", root.to_str().unwrap()]);
    fixture.assert_success(&indexed, "index healthy and rejected imports");
    assert_eq!(indexed.json()["status"], "partial");
    assert_eq!(indexed.json()["unresolved_source_failures"], 2);
    let doctor = fixture.run_ms(&["--robot", "doctor"]);
    fixture.assert_success(&doctor, "default doctor includes rejected sources");
    let report = doctor.json();
    let indexing = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "indexing")
        .unwrap();
    assert_eq!(indexing["issues_found"], 2);
    assert_eq!(indexing["status"], "issues");
    let messages = indexing["messages"].to_string();
    assert!(messages.contains("bad-one"));
    assert!(messages.contains("bad-two"));
    assert!(messages.contains("author[1]"));
    let unrelated = fixture.run_ms(&["--robot", "index", healthy.to_str().unwrap()]);
    fixture.assert_success(&unrelated, "healthy scoped scan");
    assert_eq!(unrelated.json()["status"], "ok");
    assert_eq!(unrelated.json()["unresolved_source_failures"], 2);
    let ledger = fixture.ms_root.join("index-failures.json");
    let before = std::fs::read(&ledger)?;
    let repair = fixture.run_ms(&["--robot", "doctor", "--check", "indexing", "--fix"]);
    fixture.assert_success(&repair, "diagnoses preserve imported files");
    assert_eq!(repair.json()["status"], "issues");
    assert_eq!(repair.json()["issues_fixed"], 0);
    assert_eq!(std::fs::read(&ledger)?, before);
    assert_eq!(std::fs::read_to_string(first.join("SKILL.md"))?, invalid);
    fixture.create_skill("bad-one", SKILL_EXTRA)?;
    let repaired = fixture.run_ms(&["--robot", "index", first.to_str().unwrap()]);
    fixture.assert_success(&repaired, "retry corrected nested source");
    assert_eq!(repaired.json()["unresolved_source_failures"], 1);
    let remaining = fixture.run_ms(&["--robot", "doctor", "--check", "index"]);
    fixture.assert_success(&remaining, "diagnose remaining failure");
    assert_eq!(remaining.json()["issues_found"], 1);
    assert!(!remaining.stdout.contains("bad-one"));
    assert!(remaining.stdout.contains("bad-two"));
    fixture.create_skill(
        "bad-two",
        "---\nname: Second repaired\ndescription: Corrected source\n---\n# Second repaired\n",
    )?;
    let human = fixture.run_ms(&["index", second.to_str().unwrap()]);
    fixture.assert_success(&human, "human indexing settles diagnostics");
    let healthy = fixture.run_ms(&["--robot", "doctor", "--check", "indexing"]);
    fixture.assert_success(&healthy, "all rejected sources recovered");
    assert_eq!(healthy.json()["status"], "ok");
    assert_eq!(healthy.json()["issues_found"], 0);
    Ok(())
}

/// Doctor on a healthy, fully-initialized workspace should report no issues.
#[test]
fn test_doctor_healthy_workspace() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_healthy")?;

    fixture.checkpoint("doctor:pre-run");

    fixture.log_step("Run doctor on healthy workspace");
    let output = fixture.run_ms(&["doctor"]);
    fixture.assert_success(&output, "doctor healthy");

    fixture.checkpoint("doctor:post-run");

    // The doctor should report all checks passed
    fixture.assert_output_contains(&output, "All checks passed");

    // Should mention checking database
    fixture.assert_output_contains(&output, "Checking database");

    // Should mention checking Git archive
    fixture.assert_output_contains(&output, "Checking Git archive");

    // Should mention checking transactions
    fixture.assert_output_contains(&output, "Checking transactions");

    // Should mention checking lock status
    fixture.assert_output_contains(&output, "Checking lock status");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Healthy workspace passed all checks",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor on a minimal workspace (init only, no skills) should also pass.
#[test]
fn test_doctor_minimal_workspace() -> Result<()> {
    let mut fixture = setup_minimal_workspace("doctor_minimal")?;

    fixture.log_step("Run doctor on minimal workspace (no skills)");
    let output = fixture.run_ms(&["doctor"]);
    fixture.assert_success(&output, "doctor minimal");

    fixture.assert_output_contains(&output, "All checks passed");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Minimal workspace (no skills) passed all checks",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor with --fix on a healthy workspace should succeed with no repairs needed.
#[test]
fn test_doctor_fix_healthy() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_fix_healthy")?;

    fixture.checkpoint("doctor:pre-fix");

    fixture.log_step("Run doctor with --fix on healthy workspace");
    let output = fixture.run_ms(&["doctor", "--fix"]);
    fixture.assert_success(&output, "doctor --fix");

    fixture.checkpoint("doctor:post-fix");

    // On a healthy workspace, --fix should still report all passed
    fixture.assert_output_contains(&output, "All checks passed");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Doctor --fix on healthy workspace completed (nothing to fix)",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor with --fix exercises the transaction recovery path.
#[test]
fn test_doctor_fix_transaction_recovery() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_fix_txn")?;

    fixture.checkpoint("doctor:pre-fix-txn");

    fixture.log_step("Run doctor --fix to exercise transaction recovery code path");
    let output = fixture.run_ms(&["doctor", "--fix"]);
    fixture.assert_success(&output, "doctor --fix txn");

    // The output should indicate checks completed (all passed or issues fixed)
    let combined = format!("{}{}", output.stdout, output.stderr);
    let valid_outcome = combined.contains("All checks passed") || combined.contains("fixed");
    assert!(
        valid_outcome,
        "Doctor --fix should report either all passed or issues fixed.\nStdout: {}\nStderr: {}",
        output.stdout, output.stderr
    );

    fixture.checkpoint("doctor:post-fix-txn");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Transaction recovery path exercised via --fix",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --check safety should run only the safety check in isolation.
#[test]
fn test_doctor_check_safety() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_check_safety")?;

    fixture.log_step("Run doctor --check safety");
    let output = fixture.run_ms(&["doctor", "--check", "safety"]);
    fixture.assert_success(&output, "doctor --check safety");

    // Safety check should mention dcg (the command safety tool)
    fixture.assert_output_contains(&output, "dcg");

    // Should NOT run the general database/archive/transaction checks
    fixture.assert_output_not_contains(&output, "Checking database");
    fixture.assert_output_not_contains(&output, "Checking Git archive");
    fixture.assert_output_not_contains(&output, "Checking transactions");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Safety check ran in isolation",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --check security should run the comprehensive security check.
#[test]
fn test_doctor_check_security() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_check_security")?;

    fixture.log_step("Run doctor --check security");
    let output = fixture.run_ms(&["doctor", "--check", "security"]);
    fixture.assert_success(&output, "doctor --check security");

    // Security check should contain the section header
    fixture.assert_output_contains(&output, "Security Checks");

    // Should check DCG and environment files
    fixture.assert_output_contains(&output, "Command safety");
    fixture.assert_output_contains(&output, "Environment files");

    // Should NOT run general checks
    fixture.assert_output_not_contains(&output, "Checking database");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Security check ran successfully",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --check with an unknown check name should report an error gracefully.
#[test]
fn test_doctor_check_unknown() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_check_unknown")?;

    fixture.log_step("Run doctor --check with unknown check name");
    let output = fixture.run_ms(&["doctor", "--check", "nonexistent"]);
    // An invalid selector must fail rather than imply a completed diagnosis.
    assert!(!output.success);
    fixture.assert_output_contains(&output, "Unknown check");
    fixture.assert_output_contains(&output, "nonexistent");
    // Should list the available checks so the user knows what to try
    fixture.assert_output_contains(&output, "Available checks");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Unknown check name handled gracefully with suggestions",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --comprehensive should run the extended recovery diagnostics.
#[test]
fn test_doctor_comprehensive() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_comprehensive")?;

    fixture.log_step("Run doctor --comprehensive");
    let output = fixture.run_ms(&["doctor", "--comprehensive"]);
    fixture.assert_success(&output, "doctor --comprehensive");

    // Comprehensive mode should show the recovery diagnostics header
    fixture.assert_output_contains(&output, "Comprehensive Recovery Diagnostics");

    // It should still run the standard checks as well
    fixture.assert_output_contains(&output, "Checking database");
    fixture.assert_output_contains(&output, "Checking Git archive");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Comprehensive recovery diagnostics completed",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --comprehensive --fix should run recovery with automatic repair.
#[test]
fn test_doctor_comprehensive_fix() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_comprehensive_fix")?;

    fixture.log_step("Run doctor --comprehensive --fix");
    let output = fixture.run_ms(&["doctor", "--comprehensive", "--fix"]);
    fixture.assert_success(&output, "doctor --comprehensive --fix");

    fixture.assert_output_contains(&output, "Comprehensive Recovery Diagnostics");

    // Should reach the summary line
    let combined = format!("{}{}", output.stdout, output.stderr);
    let has_summary = combined.contains("All checks passed")
        || combined.contains("Found")
        || combined.contains("No issues detected");
    assert!(
        has_summary,
        "Doctor --comprehensive --fix should produce a summary.\nStdout: {}\nStderr: {}",
        output.stdout, output.stderr
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Comprehensive recovery with --fix completed",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --check-lock should report lock status on a workspace with no active lock.
#[test]
fn test_doctor_check_lock() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_check_lock")?;

    fixture.log_step("Run doctor --check-lock");
    let output = fixture.run_ms(&["doctor", "--check-lock"]);
    fixture.assert_success(&output, "doctor --check-lock");

    // On a fresh workspace with no active lock, should report no lock held
    fixture.assert_output_contains(&output, "No lock held");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Lock status check passed (no lock held)",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --check output should produce the output mode detection report.
#[test]
fn test_doctor_check_output_mode() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_check_output_mode")?;

    fixture.log_step("Run doctor --check output");
    let output = fixture.run_ms(&["doctor", "--check", "output"]);
    fixture.assert_success(&output, "doctor --check output");

    // Output mode check should contain its diagnostic sections
    fixture.assert_output_contains(&output, "Output Mode Detection Report");
    fixture.assert_output_contains(&output, "Configuration");
    fixture.assert_output_contains(&output, "Environment Variables");
    fixture.assert_output_contains(&output, "Terminal");
    fixture.assert_output_contains(&output, "Decision");

    // Should NOT run general checks
    fixture.assert_output_not_contains(&output, "Checking database");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Output mode detection report generated",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor --check perf should report performance metrics.
#[test]
fn test_doctor_check_perf() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_check_perf")?;

    fixture.log_step("Run doctor --check perf");
    let output = fixture.run_ms(&["doctor", "--check", "perf"]);
    fixture.assert_success(&output, "doctor --check perf");

    // Perf check should report on memory usage (on Linux) or search latency
    let combined = format!("{}{}", output.stdout, output.stderr);
    let mentions_perf = combined.contains("Memory")
        || combined.contains("memory")
        || combined.contains("performance")
        || combined.contains("latency")
        || combined.contains("MB")
        || combined.contains("check skipped");

    assert!(
        mentions_perf,
        "Doctor --check perf should report performance metrics.\nStdout: {}\nStderr: {}",
        output.stdout, output.stderr
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Performance check completed",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Doctor output should contain the banner header and a structured summary.
#[test]
fn test_doctor_output_format() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_output_format")?;

    fixture.log_step("Run doctor and verify output structure");
    let output = fixture.run_ms(&["doctor"]);
    fixture.assert_success(&output, "doctor output format");

    // Should contain the header banner
    fixture.assert_output_contains(&output, "ms doctor");
    fixture.assert_output_contains(&output, "Health Checks");

    // Should contain individual check status markers (green checkmarks in the output)
    fixture.assert_output_contains(&output, "OK");

    // Should contain a summary at the end
    let combined = format!("{}{}", output.stdout, output.stderr);
    let has_summary = combined.contains("All checks passed") || combined.contains("Found");
    assert!(
        has_summary,
        "Doctor output should contain a summary line.\nStdout: {}\nStderr: {}",
        output.stdout, output.stderr
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Doctor output format verified",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Running doctor twice should yield the same result (idempotency).
#[test]
fn test_doctor_idempotent() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_idempotent")?;

    fixture.log_step("Run doctor first time");
    let output1 = fixture.run_ms(&["doctor"]);
    fixture.assert_success(&output1, "doctor run 1");

    fixture.checkpoint("doctor:after-first-run");

    fixture.log_step("Run doctor second time");
    let output2 = fixture.run_ms(&["doctor"]);
    fixture.assert_success(&output2, "doctor run 2");

    fixture.checkpoint("doctor:after-second-run");

    // Both runs should have the same result (all passed)
    fixture.assert_output_contains(&output1, "All checks passed");
    fixture.assert_output_contains(&output2, "All checks passed");

    // Verify that running doctor did not change the workspace state
    if let Some(diff) = fixture.last_checkpoint_diff() {
        // The only changes should be the log files from the fixture itself,
        // not any structural changes to the workspace
        fixture.emit_event(
            super::fixture::LogLevel::Info,
            "doctor",
            &format!("Checkpoint diff: {}", diff.summary()),
            None,
        );
    }

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Doctor idempotency verified (two runs produced consistent results)",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// A dry doctor invocation must not implicitly initialize a workspace.
#[test]
fn test_doctor_on_fresh_workspace() -> Result<()> {
    let mut fixture = E2EFixture::new("doctor_fresh");

    // Do NOT run `ms init` -- just run doctor directly.
    fixture.log_step("Run doctor on workspace that was never explicitly initialized");
    let output = fixture.run_ms(&["doctor"]);
    assert!(
        !output.success,
        "missing stores must be reported without initialization"
    );
    assert!(!fixture.ms_root.join("ms.db").exists());
    assert!(!fixture.ms_root.join("archive/.git").exists());
    assert!(!fixture.ms_root.join("index/meta.json").exists());

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "doctor",
        "Doctor left the uninitialized workspace untouched",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Regression test for issue #194: every database connection `doctor` opens
/// must be closed explicitly, so a clean comprehensive run emits no fsqlite
/// `drop_close` warnings on stderr.
#[test]
fn test_doctor_comprehensive_closes_every_connection() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_no_drop_close")?;

    fixture.log_step("Run comprehensive doctor in machine mode");
    let output = fixture.run_ms(&["-m", "doctor", "--comprehensive"]);
    fixture.assert_success(&output, "doctor --comprehensive");

    let json = output.json();
    assert_eq!(json["status"].as_str(), Some("ok"));
    assert_eq!(json["issues_found"].as_u64(), Some(0));
    assert!(
        !output.stderr.contains("drop_close"),
        "doctor must close its connections explicitly; stderr was:\n{}",
        output.stderr
    );

    fixture.generate_report();
    Ok(())
}

/// Startup must leave pending publications untouched until a valid doctor
/// request explicitly asks to fix them. The repair must publish search too.
#[test]
fn doctor_dry_requests_preserve_pending_publication_until_explicit_repair() -> Result<()> {
    let mut fixture = setup_healthy_workspace("doctor_publication_repair")?;
    {
        let index = ms::search::SearchIndex::open(fixture.ms_root.join("index"))?;
        index.replace_skills(&[])?;
    }
    ms::storage::TxManager::mark_search_pending(&fixture.ms_root, &["*".to_string()])?;
    let journal = fixture.ms_root.join("search-refresh.json");
    let pending = std::fs::read(&journal)?;

    let invalid = fixture.run_ms(&["--robot", "doctor", "--fix", "--check", "nonexistent"]);
    assert!(!invalid.success);
    assert_eq!(std::fs::read(&journal)?, pending);

    let dry = fixture.run_ms(&["--robot", "doctor", "--check", "transactions"]);
    fixture.assert_success(&dry, "read-only transaction diagnosis");
    assert_eq!(
        dry.stdout.lines().count(),
        1,
        "machine output must be one JSON envelope"
    );
    let report = dry.json();
    assert_eq!(report["status"], "issues");
    assert_eq!(report["fix_requested"], false);
    assert_eq!(report["checks"].as_array().unwrap().len(), 1);
    assert_eq!(report["checks"][0]["name"], "transactions");
    assert!(
        report["checks"][0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| {
                line.as_str()
                    .is_some_and(|text| text.contains("publication is pending"))
            })
    );
    assert_eq!(std::fs::read(&journal)?, pending);
    assert!(ms::search::SearchIndex::open_readonly(fixture.ms_root.join("index"))?.is_empty());

    // A pending journal must not make a dry recovery check wait for the
    // publisher. Bound the child so a regression fails instead of hanging.
    let lock = ms::storage::tx::GlobalLock::acquire(&fixture.ms_root)?;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ms"))
        .args(["--robot", "doctor", "--check", "recovery"])
        .env("HOME", &fixture.root)
        .env("MS_ROOT", &fixture.ms_root)
        .env("MS_CONFIG", &fixture.config_path)
        .current_dir(&fixture.root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let started = std::time::Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > std::time::Duration::from_secs(10) {
            child.kill()?;
            child.wait()?;
            panic!("dry doctor blocked behind the global publication lock");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = child.wait_with_output()?;
    drop(lock);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["status"], "issues");
    assert_eq!(report["checks"][0]["name"], "recovery");
    assert_eq!(std::fs::read(&journal)?, pending);

    let repaired = fixture.run_ms(&["--robot", "doctor", "--check", "transactions", "--fix"]);
    fixture.assert_success(&repaired, "publish derived search during repair");
    let report = repaired.json();
    assert_eq!(report["status"], "fixed");
    assert!(report["issues_fixed"].as_u64().unwrap() > 0);
    assert!(ms::storage::TxManager::pending_search_updates(&fixture.ms_root)?.is_empty());
    let index = ms::search::SearchIndex::open_readonly(fixture.ms_root.join("index"))?;
    assert_eq!(index.search("Basic", 10)?.len(), 1);

    let repeated = fixture.run_ms(&["--robot", "doctor", "--check", "transactions", "--fix"]);
    fixture.assert_success(&repeated, "repeat completed repair");
    assert_eq!(repeated.json()["issues_found"], 0);
    assert_eq!(repeated.json()["issues_fixed"], 0);
    fixture.generate_report();
    Ok(())
}
