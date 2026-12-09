//! E2E Scenario: Experiment/A-B Testing Workflow Integration Tests
//!
//! Covers experiment creation, variant definition, traffic allocation,
//! metrics collection, result analysis, and experiment conclusion.

use super::fixture::{CommandOutput, E2EFixture};
use ms::error::Result;

// =============================================================================
// SKILL DEFINITIONS
// =============================================================================

const SKILL_FOR_EXPERIMENT: &str = r#"---
name: Rust Error Handling
description: Best practices for Rust error handling
tags: [rust, errors]
---

# Rust Error Handling

Use `thiserror` for library errors and `anyhow` for application errors.

## Rules

- Prefer `Result` over panicking
- Use `?` operator for propagation
"#;

const SKILL_ALT: &str = r#"---
name: Python Testing
description: Python testing patterns
tags: [python, testing]
---

# Python Testing

Use pytest for testing Python projects.

## Rules

- Write tests alongside source files
- Use fixtures for setup
"#;

// =============================================================================
// HELPER: Setup fixture with skills
// =============================================================================

fn setup_experiment_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skills for experiment testing");
    fixture.create_skill("rust-error-handling", SKILL_FOR_EXPERIMENT)?;
    fixture.create_skill("python-testing", SKILL_ALT)?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    // Verify skills are indexed
    fixture.log_step("Verify skills indexed");
    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list");
    let json = output.json();
    let skills = json["skills"].as_array().expect("skills array");
    assert!(
        skills.len() >= 2,
        "Expected at least 2 skills indexed, got {}",
        skills.len()
    );

    Ok(fixture)
}

/// Create an experiment and return its ID.
fn create_experiment(fixture: &mut E2EFixture) -> Result<String> {
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control",
        "--variant",
        "concise",
    ]);
    fixture.assert_success(&output, "experiment create");

    let json = output.json();
    let experiment_id = json["experiment"]["id"]
        .as_str()
        .expect("experiment should have id")
        .to_string();
    println!("[VERIFY] Created experiment: {}", experiment_id);
    Ok(experiment_id)
}

fn load_trial(fixture: &mut E2EFixture, experiment: &str, variant: &str) -> String {
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "load",
        experiment,
        "--variant",
        variant,
        "--session",
        "trial-agent",
        "--full",
    ]);
    fixture.assert_success(&output, "load experiment trial");
    output.json()["data"]["usage_id"]
        .as_str()
        .expect("tracked trial receipt")
        .to_owned()
}

fn record_trial(
    fixture: &mut E2EFixture,
    experiment: &str,
    variant: &str,
    metric: &str,
) -> CommandOutput {
    let usage = load_trial(fixture, experiment, variant);
    fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        experiment,
        variant,
        "--usage",
        &usage,
        "--session",
        "trial-agent",
        "--metric",
        metric,
    ])
}

fn assert_trial_counts(stats: &serde_json::Value, variant: &str, outcomes: u64, successes: u64) {
    let actual = stats
        .as_array()
        .unwrap()
        .iter()
        .find(|stat| stat["id"] == variant)
        .expect("variant statistics");
    assert_eq!(actual["outcomes"], outcomes, "{variant} outcomes");
    assert_eq!(actual["successes"], successes, "{variant} successes");
}

#[test]
fn test_ordinary_outcomes_feed_experiment_status_and_allocation_once() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_ordinary_outcomes")?;
    let created = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control",
        "--variant",
        "concise",
        "--strategy",
        "bandit",
    ]);
    fixture.assert_success(&created, "create bandit experiment");
    let experiment = created.json()["experiment"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let control = load_trial(&mut fixture, &experiment, "control");
    let direct = fixture.run_ms(&[
        "--robot",
        "load",
        "rust-error-handling",
        "--experiment-id",
        &experiment,
        "--variant-id",
        "concise",
        "--session",
        "trial-agent",
        "--full",
    ]);
    fixture.assert_success(&direct, "direct attributed skill load");
    let concise = direct.json()["data"]["usage_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _pending = load_trial(&mut fixture, &experiment, "control");
    for (usage, flag) in [(&control, "--success"), (&concise, "--failure")] {
        for replayed in [false, true] {
            let output = fixture.run_ms(&[
                "--robot",
                "outcome",
                "rust-error-handling",
                flag,
                "--usage",
                usage,
                "--session",
                "trial-agent",
            ]);
            fixture.assert_success(&output, "ordinary receipt outcome");
            assert_eq!(output.json()["replayed"], replayed);
        }
    }
    let status = fixture.run_ms(&["--robot", "experiment", "status", &experiment]);
    fixture.assert_success(&status, "receipt-backed experiment status");
    let status = status.json();
    assert_eq!(status["metric"], "task_success");
    assert_eq!(status["unattributed_outcomes"], 0);
    assert_trial_counts(&status["variants"], "control", 1, 1);
    assert_trial_counts(&status["variants"], "concise", 1, 0);

    // Inspect the exact evidence supplied to Thompson sampling, independent
    // of the random draw. An unobserved load and retries contribute nothing.
    let selected = fixture.run_ms(&["--robot", "experiment", "assign", &experiment]);
    fixture.assert_success(&selected, "allocate from actual outcomes");
    let selected = selected.json();
    assert_trial_counts(&selected["allocation_stats"], "control", 1, 1);
    assert_trial_counts(&selected["allocation_stats"], "concise", 1, 0);
    let loaded = fixture.run_ms(&[
        "--robot",
        "experiment",
        "load",
        &experiment,
        "--session",
        "trial-agent",
        "--full",
    ]);
    fixture.assert_success(&loaded, "load allocated variant");
    assert_trial_counts(
        &loaded.json()["experiment"]["allocation_stats"],
        "control",
        1,
        1,
    );
    assert_trial_counts(
        &loaded.json()["experiment"]["allocation_stats"],
        "concise",
        1,
        0,
    );

    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    assert!(
        db.list_skill_experiment_events(&experiment)?
            .iter()
            .all(|event| event.event_type != "outcome"),
        "ordinary outcomes require no duplicate event write"
    );
    Ok(())
}

#[test]
fn test_experiment_metrics_require_owned_receipts_and_converge_with_outcomes() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_owned_metrics")?;
    let experiment = create_experiment(&mut fixture)?;
    let other = create_experiment(&mut fixture)?;
    let usage = load_trial(&mut fixture, &experiment, "control");
    for (owner, variant, receipt, session) in [
        (other.as_str(), "control", usage.as_str(), "trial-agent"),
        (
            experiment.as_str(),
            "concise",
            usage.as_str(),
            "trial-agent",
        ),
        (
            experiment.as_str(),
            "control",
            usage.as_str(),
            "another-agent",
        ),
        (
            experiment.as_str(),
            "control",
            "missing-receipt",
            "trial-agent",
        ),
    ] {
        let output = fixture.run_ms(&[
            "--robot",
            "experiment",
            "record",
            owner,
            variant,
            "--usage",
            receipt,
            "--session",
            session,
            "--metric",
            "task_success=true",
        ]);
        assert!(!output.success, "wrong trial ownership must be rejected");
    }
    let missing = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--metric",
        "task_success=true",
    ]);
    assert!(!missing.success, "a label alone is not trial evidence");

    let ordinary_load = fixture.run_ms(&[
        "--robot",
        "load",
        "rust-error-handling",
        "--session",
        "trial-agent",
        "--full",
    ]);
    fixture.assert_success(&ordinary_load, "load without experiment attribution");
    let ordinary_usage = ordinary_load.json()["data"]["usage_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let not_a_trial = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--usage",
        &ordinary_usage,
        "--session",
        "trial-agent",
        "--metric",
        "task_success=true",
    ]);
    assert!(
        !not_a_trial.success,
        "an unrelated load cannot be relabeled as a trial"
    );

    let recorded = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--usage",
        &usage,
        "--session",
        "trial-agent",
        "--metric",
        "task_success=true",
        "--metric",
        "reviewed=true",
    ]);
    fixture.assert_success(&recorded, "record exact trial metrics");
    let recorded = recorded.json();
    assert_eq!(recorded["event"]["usage_receipt_id"], usage);
    assert_eq!(recorded["event"]["session_id"], "trial-agent");
    assert_eq!(recorded["replayed"], false);
    let retried = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--usage",
        &usage,
        "--session",
        "trial-agent",
        "--metric",
        "reviewed=true",
        "--metric",
        "task_success=true",
    ]);
    fixture.assert_success(&retried, "retry with reordered metrics");
    assert_eq!(retried.json()["event"]["id"], recorded["event"]["id"]);
    assert_eq!(retried.json()["replayed"], true);
    let changed = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--usage",
        &usage,
        "--session",
        "trial-agent",
        "--metric",
        "reviewed=false",
        "--metric",
        "task_success=true",
    ]);
    assert!(
        !changed.success,
        "a retry cannot replace previously recorded metrics"
    );

    let journal = fixture.ms_root.join("pending-feedback.json");
    let before = std::fs::read(&journal)?;
    let conflicting = fixture.run_ms(&[
        "--robot",
        "outcome",
        "rust-error-handling",
        "--failure",
        "--usage",
        &usage,
        "--session",
        "trial-agent",
    ]);
    assert!(
        !conflicting.success,
        "ordinary outcomes must agree with task_success"
    );
    assert_eq!(
        std::fs::read(&journal)?,
        before,
        "reject before preparing a learning journal"
    );
    let matching = fixture.run_ms(&[
        "--robot",
        "outcome",
        "rust-error-handling",
        "--success",
        "--usage",
        &usage,
        "--session",
        "trial-agent",
    ]);
    fixture.assert_success(&matching, "matching observation still learns normally");
    let second = load_trial(&mut fixture, &experiment, "control");
    let outcome = fixture.run_ms(&[
        "--robot",
        "outcome",
        "rust-error-handling",
        "--failure",
        "--usage",
        &second,
        "--session",
        "trial-agent",
    ]);
    fixture.assert_success(&outcome, "record ordinary outcome first");
    let conflicting = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--usage",
        &second,
        "--session",
        "trial-agent",
        "--metric",
        "task_success=true",
    ]);
    assert!(
        !conflicting.success,
        "metrics must agree with an existing ordinary outcome"
    );
    let matching = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--usage",
        &second,
        "--session",
        "trial-agent",
        "--metric",
        "task_success=false",
    ]);
    fixture.assert_success(&matching, "attach matching trial metrics");
    let status = fixture.run_ms(&["--robot", "experiment", "status", &experiment]);
    fixture.assert_success(
        &status,
        "one observation per receipt across reporting paths",
    );
    assert_trial_counts(&status.json()["variants"], "control", 2, 1);
    Ok(())
}

#[test]
fn test_experiment_unknown_and_unbound_reports_provide_no_trial_evidence() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_unknown_outcomes")?;
    let experiment = create_experiment(&mut fixture)?;
    let unknown = record_trial(&mut fixture, &experiment, "control", "task_success=unknown");
    fixture.assert_success(&unknown, "retain unknown metric without inventing failure");
    {
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        for variant in ["control", "concise"] {
            db.record_skill_experiment_event(
                &experiment,
                variant,
                "outcome",
                Some("{\"task_success\":true}"),
                None,
                None,
            )?;
        }
    }
    let status = fixture.run_ms(&["--robot", "experiment", "status", &experiment]);
    fixture.assert_success(&status, "exclude unknown and unbound reports");
    let status = status.json();
    assert_eq!(status["unattributed_outcomes"], 2);
    assert_trial_counts(&status["variants"], "control", 0, 0);
    assert_trial_counts(&status["variants"], "concise", 0, 0);
    Ok(())
}

#[test]
fn test_delayed_experiment_receipts_survive_source_changes_and_conclusion() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_delayed_trials")?;
    let experiment = create_experiment(&mut fixture)?;
    let control = load_trial(&mut fixture, &experiment, "control");
    let concise = load_trial(&mut fixture, &experiment, "concise");
    let concluded = fixture.run_ms(&[
        "--robot",
        "experiment",
        "conclude",
        &experiment,
        "--winner",
        "control",
    ]);
    fixture.assert_success(&concluded, "conclude before delayed observations arrive");
    fixture.create_skill(
        "rust-error-handling",
        &SKILL_FOR_EXPERIMENT.replace(
            "Prefer `Result` over panicking",
            "Use a revised error handling policy",
        ),
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index edited trial source");
    let outcome = fixture.run_ms(&[
        "--robot",
        "outcome",
        "rust-error-handling",
        "--success",
        "--usage",
        &control,
        "--session",
        "trial-agent",
    ]);
    fixture.assert_success(&outcome, "accept historically owned ordinary outcome");
    for replayed in [false, true] {
        let metrics = fixture.run_ms(&[
            "--robot",
            "experiment",
            "record",
            &experiment,
            "concise",
            "--usage",
            &concise,
            "--session",
            "trial-agent",
            "--metric",
            "task_success=false",
        ]);
        fixture.assert_success(&metrics, "accept historically owned explicit metrics");
        assert_eq!(metrics.json()["replayed"], replayed);
    }
    let status = fixture.run_ms(&["--robot", "experiment", "status", &experiment]);
    fixture.assert_success(&status, "review final experiment evidence");
    let status = status.json();
    assert_eq!(status["experiment"]["status"], "concluded");
    assert_eq!(status["winner"], "control");
    assert_trial_counts(&status["variants"], "control", 1, 1);
    assert_trial_counts(&status["variants"], "concise", 1, 0);
    for command in ["assign", "load"] {
        let output = fixture.run_ms(&["--robot", "experiment", command, &experiment]);
        assert!(
            !output.success,
            "concluded experiments cannot issue new trials"
        );
    }
    Ok(())
}

// =============================================================================
// TEST: Create new experiment
// =============================================================================

#[test]
fn test_experiment_create() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_create")?;

    fixture.log_step("checkpoint:experiment:setup");
    fixture.checkpoint("experiment_setup");

    fixture.log_step("Create experiment with two variants");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control",
        "--variant",
        "concise",
    ]);
    fixture.assert_success(&output, "experiment create");

    fixture.log_step("checkpoint:experiment:create");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Create should succeed"
    );

    let experiment = &json["experiment"];
    assert!(
        experiment["id"].as_str().is_some(),
        "Experiment should have an ID"
    );
    assert_eq!(
        experiment["skill_id"].as_str().unwrap_or(""),
        "rust-error-handling",
        "Experiment should reference the skill"
    );
    assert_eq!(
        experiment["scope"].as_str().unwrap_or(""),
        "skill",
        "Default scope should be skill"
    );
    assert_eq!(
        experiment["status"].as_str().unwrap_or(""),
        "running",
        "Default status should be running"
    );

    println!(
        "[VERIFY] Experiment created: id={}, skill={}",
        experiment["id"].as_str().unwrap_or("?"),
        experiment["skill_id"].as_str().unwrap_or("?")
    );

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_create_done");

    Ok(())
}

// =============================================================================
// TEST: Define variants with strategies
// =============================================================================

#[test]
fn test_experiment_variants() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_variants")?;

    fixture.log_step("checkpoint:experiment:setup");

    // Create with named variants using id:name format
    fixture.log_step("Create experiment with named variants");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control:Full Detail",
        "--variant",
        "compact:Compact Version",
    ]);
    fixture.assert_success(&output, "experiment create with named variants");

    fixture.log_step("checkpoint:experiment:configure");

    let json = output.json();
    let variants_str = json["experiment"]["variants_json"].as_str().unwrap_or("{}");
    println!("[VERIFY] Variants JSON: {}", variants_str);

    // Verify the variants are stored
    let experiment_id = json["experiment"]["id"].as_str().expect("experiment id");

    // Check status shows variants
    fixture.log_step("Get experiment status to verify variants");
    let output = fixture.run_ms(&["--robot", "experiment", "status", experiment_id]);
    fixture.assert_success(&output, "experiment status");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Status should be ok"
    );

    // Verify variants exist in the output
    if let Some(variants) = json.get("variants").and_then(|v| v.as_array()) {
        assert!(variants.len() >= 2, "Should have at least 2 variant stats");
        for v in variants {
            let id = v["id"].as_str().unwrap_or("unknown");
            println!("[VERIFY] Variant: {}", id);
        }
    }

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_variants_done");

    Ok(())
}

// =============================================================================
// TEST: Traffic allocation strategies
// =============================================================================

#[test]
fn test_experiment_traffic() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_traffic")?;

    fixture.log_step("checkpoint:experiment:setup");

    // Create with weighted strategy
    fixture.log_step("Create experiment with weighted strategy");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control",
        "--variant",
        "treatment",
        "--strategy",
        "weighted",
        "--weight",
        "control=0.7",
        "--weight",
        "treatment=0.3",
    ]);
    fixture.assert_success(&output, "experiment create weighted");

    fixture.log_step("checkpoint:experiment:configure");

    let json = output.json();
    let experiment_id = json["experiment"]["id"]
        .as_str()
        .expect("experiment id")
        .to_string();

    // Assign variant - should respect weights
    fixture.log_step("Assign variant with weighted allocation");
    let output = fixture.run_ms(&["--robot", "experiment", "assign", &experiment_id]);
    fixture.assert_success(&output, "experiment assign");

    let json = output.json();
    let variant = json["variant"]["id"].as_str().unwrap_or("unknown");
    println!("[VERIFY] Assigned variant: {}", variant);
    assert!(
        variant == "control" || variant == "treatment",
        "Assigned variant should be one of the defined variants"
    );

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_traffic_done");

    Ok(())
}

// =============================================================================
// TEST: Start experiment and assign variants
// =============================================================================

#[test]
fn test_experiment_start() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_start")?;

    fixture.log_step("checkpoint:experiment:setup");

    let experiment_id = create_experiment(&mut fixture)?;

    fixture.log_step("checkpoint:experiment:start");

    // Run multiple assignments to simulate traffic
    fixture.log_step("Run multiple variant assignments");
    for i in 0..3 {
        let output = fixture.run_ms(&["--robot", "experiment", "assign", &experiment_id]);
        fixture.assert_success(&output, &format!("experiment assign {}", i));

        let json = output.json();
        let variant = json["variant"]["id"].as_str().unwrap_or("unknown");
        println!("[VERIFY] Assignment {}: variant={}", i, variant);
    }

    // Check status shows assignments
    fixture.log_step("Verify assignments in status");
    let output = fixture.run_ms(&["--robot", "experiment", "status", &experiment_id]);
    fixture.assert_success(&output, "experiment status after assignments");

    let json = output.json();
    if let Some(variants) = json.get("variants").and_then(|v| v.as_array()) {
        let total_assignments: u64 = variants
            .iter()
            .map(|v| v["assignments"].as_u64().unwrap_or(0))
            .sum();
        println!("[VERIFY] Total assignments: {}", total_assignments);
        assert!(total_assignments >= 3, "Should have at least 3 assignments");
    }

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_start_done");

    Ok(())
}

// =============================================================================
// TEST: Collect metrics
// =============================================================================

#[test]
fn test_experiment_metrics() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_metrics")?;

    fixture.log_step("checkpoint:experiment:setup");

    let experiment_id = create_experiment(&mut fixture)?;

    fixture.log_step("checkpoint:experiment:start");

    // Record metrics for control variant
    fixture.log_step("Record success metric for control");
    let output = record_trial(&mut fixture, &experiment_id, "control", "task_success=true");
    fixture.assert_success(&output, "record control success");

    fixture.log_step("checkpoint:experiment:collect");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Recording should succeed"
    );

    // Record metrics for concise variant
    fixture.log_step("Record failure metric for concise");
    let output = record_trial(
        &mut fixture,
        &experiment_id,
        "concise",
        "task_success=false",
    );
    fixture.assert_success(&output, "record concise failure");

    // Record more metrics for statistical significance
    fixture.log_step("Record additional metrics");
    for _ in 0..3 {
        let output = record_trial(&mut fixture, &experiment_id, "control", "task_success=true");
        fixture.assert_success(&output, "record control additional");
    }

    for _ in 0..2 {
        let output = record_trial(&mut fixture, &experiment_id, "concise", "task_success=true");
        fixture.assert_success(&output, "record concise additional");
    }

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_metrics_done");

    Ok(())
}

// =============================================================================
// TEST: Analyze results
// =============================================================================

#[test]
fn test_experiment_analyze() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_analyze")?;

    fixture.log_step("checkpoint:experiment:setup");

    let experiment_id = create_experiment(&mut fixture)?;

    // Record enough data for analysis
    fixture.log_step("Record data for analysis");
    for _ in 0..5 {
        let output = record_trial(&mut fixture, &experiment_id, "control", "task_success=true");
        fixture.assert_success(&output, "record control success");
    }

    for _ in 0..3 {
        let output = record_trial(&mut fixture, &experiment_id, "concise", "task_success=true");
        fixture.assert_success(&output, "record concise success");
    }
    for _ in 0..2 {
        let output = record_trial(
            &mut fixture,
            &experiment_id,
            "concise",
            "task_success=false",
        );
        fixture.assert_success(&output, "record concise failure");
    }

    // Analyze via status command
    fixture.log_step("checkpoint:experiment:analyze");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "status",
        &experiment_id,
        "--metric",
        "task_success",
    ]);
    fixture.assert_success(&output, "experiment status with analysis");

    let json = output.json();

    // Verify analysis structure
    if let Some(variants) = json.get("variants").and_then(|v| v.as_array()) {
        for v in variants {
            let id = v["id"].as_str().unwrap_or("unknown");
            let outcomes = v["outcomes"].as_u64().unwrap_or(0);
            let success_rate = v["success_rate"].as_f64().unwrap_or(-1.0);
            println!(
                "[VERIFY] Variant {}: outcomes={}, success_rate={:.2}",
                id, outcomes, success_rate
            );
        }
    }

    // Check for analysis section
    if let Some(analysis) = json.get("analysis") {
        println!(
            "[VERIFY] Analysis: {}",
            serde_json::to_string_pretty(analysis).unwrap_or_default()
        );
        // Analysis should have recommendation
        assert!(
            analysis.get("recommendation").is_some(),
            "Analysis should include a recommendation"
        );
    }

    fixture.log_step("checkpoint:experiment:verify");
    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_analyze_done");

    Ok(())
}

// =============================================================================
// TEST: Conclude experiment with winner
// =============================================================================

#[test]
fn test_experiment_conclude() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_conclude")?;

    fixture.log_step("checkpoint:experiment:setup");

    let experiment_id = create_experiment(&mut fixture)?;

    // Record some data
    fixture.log_step("Record data before concluding");
    let output = record_trial(&mut fixture, &experiment_id, "control", "task_success=true");
    fixture.assert_success(&output, "record data");

    // Conclude the experiment
    fixture.log_step("checkpoint:experiment:conclude");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "conclude",
        &experiment_id,
        "--winner",
        "control",
    ]);
    fixture.assert_success(&output, "experiment conclude");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Conclude should succeed"
    );
    assert_eq!(
        json["winner"].as_str().unwrap_or(""),
        "control",
        "Winner should be control"
    );
    assert_eq!(
        json["experiment_id"].as_str().unwrap_or(""),
        experiment_id,
        "Should reference correct experiment"
    );

    // Verify status is now concluded
    fixture.log_step("checkpoint:experiment:verify");
    let output = fixture.run_ms(&["--robot", "experiment", "status", &experiment_id]);
    fixture.assert_success(&output, "experiment status after conclude");

    let json = output.json();
    let status = json["experiment"]["status"].as_str().unwrap_or("");
    assert_eq!(status, "concluded", "Status should be concluded");

    println!("[VERIFY] Experiment concluded with winner=control");

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_conclude_done");

    Ok(())
}

// =============================================================================
// TEST: List experiments
// =============================================================================

#[test]
fn test_experiment_list() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_list")?;

    fixture.log_step("checkpoint:experiment:setup");

    // Create multiple experiments
    fixture.log_step("Create first experiment");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control",
        "--variant",
        "compact",
    ]);
    fixture.assert_success(&output, "experiment create 1");

    fixture.log_step("Create second experiment");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "python-testing",
        "--variant",
        "a",
        "--variant",
        "b",
        "--variant",
        "c",
    ]);
    fixture.assert_success(&output, "experiment create 2");

    // List all experiments
    fixture.log_step("List all experiments");
    let output = fixture.run_ms(&["--robot", "experiment", "list"]);
    fixture.assert_success(&output, "experiment list all");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "List should succeed"
    );

    let count = json["count"].as_u64().unwrap_or(0);
    assert!(
        count >= 2,
        "Should have at least 2 experiments, got {}",
        count
    );

    if let Some(experiments) = json["experiments"].as_array() {
        for exp in experiments {
            let id = exp["id"].as_str().unwrap_or("?");
            let skill = exp["skill_id"].as_str().unwrap_or("?");
            let status = exp["status"].as_str().unwrap_or("?");
            println!(
                "[VERIFY] Experiment: id={}, skill={}, status={}",
                id, skill, status
            );
        }
    }

    // Filter by skill
    fixture.log_step("List experiments filtered by skill");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "list",
        "--skill",
        "rust-error-handling",
    ]);
    fixture.assert_success(&output, "experiment list filtered");

    let json = output.json();
    let filtered_count = json["count"].as_u64().unwrap_or(0);
    assert_eq!(
        filtered_count, 1,
        "Filtered list should have exactly 1 experiment for rust-error-handling"
    );

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_list_done");

    Ok(())
}

// =============================================================================
// TEST: Full A/B testing lifecycle
// =============================================================================

#[test]
fn test_experiment_full_lifecycle() -> Result<()> {
    let mut fixture = setup_experiment_fixture("experiment_full_lifecycle")?;

    fixture.log_step("checkpoint:experiment:setup");

    // 1. Create experiment
    fixture.log_step("checkpoint:experiment:create");
    let experiment_id = create_experiment(&mut fixture)?;

    // 2. Assign variants multiple times
    fixture.log_step("checkpoint:experiment:start");
    let mut assignment_counts: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();
    for i in 0..6 {
        let output = fixture.run_ms(&["--robot", "experiment", "assign", &experiment_id]);
        fixture.assert_success(&output, &format!("assign {}", i));

        let json = output.json();
        let variant = json["variant"]["id"]
            .as_str()
            .unwrap_or("unknown")
            .to_string();
        *assignment_counts.entry(variant).or_insert(0) += 1;
    }

    println!("[VERIFY] Assignment distribution: {:?}", assignment_counts);

    // 3. Record outcomes
    fixture.log_step("checkpoint:experiment:collect");
    // Control: 4 success, 1 failure
    for _ in 0..4 {
        let output = record_trial(&mut fixture, &experiment_id, "control", "task_success=true");
        fixture.assert_success(&output, "record control success");
    }
    let output = record_trial(
        &mut fixture,
        &experiment_id,
        "control",
        "task_success=false",
    );
    fixture.assert_success(&output, "record control failure");

    // Concise: 2 success, 3 failure
    for _ in 0..2 {
        let output = record_trial(&mut fixture, &experiment_id, "concise", "task_success=true");
        fixture.assert_success(&output, "record concise success");
    }
    for _ in 0..3 {
        let output = record_trial(
            &mut fixture,
            &experiment_id,
            "concise",
            "task_success=false",
        );
        fixture.assert_success(&output, "record concise failure");
    }

    // 4. Analyze
    fixture.log_step("checkpoint:experiment:analyze");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "status",
        &experiment_id,
        "--metric",
        "task_success",
    ]);
    fixture.assert_success(&output, "experiment status analysis");

    let json = output.json();
    if let Some(variants) = json.get("variants").and_then(|v| v.as_array()) {
        for v in variants {
            let id = v["id"].as_str().unwrap_or("?");
            let rate = v["success_rate"].as_f64().unwrap_or(-1.0);
            println!("[VERIFY] {} success_rate={:.2}", id, rate);
        }
    }

    // 5. Conclude
    fixture.log_step("checkpoint:experiment:conclude");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "conclude",
        &experiment_id,
        "--winner",
        "control",
    ]);
    fixture.assert_success(&output, "experiment conclude");

    // 6. Verify final state
    fixture.log_step("checkpoint:experiment:verify");
    let output = fixture.run_ms(&["--robot", "experiment", "status", &experiment_id]);
    fixture.assert_success(&output, "final status check");

    let json = output.json();
    assert_eq!(
        json["experiment"]["status"].as_str().unwrap_or(""),
        "concluded",
        "Final status should be concluded"
    );

    println!(
        "[VERIFY] Full A/B lifecycle complete for experiment {}",
        experiment_id
    );

    fixture.log_step("checkpoint:experiment:teardown");
    fixture.checkpoint("experiment_lifecycle_done");

    Ok(())
}

#[test]
fn test_slice_experiment_loads_only_the_selected_block() -> Result<()> {
    let mut fixture = setup_experiment_fixture("slice_experiment_content")?;
    // A contiguous Markdown list is one canonical block. Separate the rules
    // so the treatment targets one block and the second rule must stay intact.
    let base = SKILL_FOR_EXPERIMENT.replace("\n- Use", "\n\n- Use");
    let donor = SKILL_ALT.replace("\n- Use", "\n\n- Use");
    fixture.create_skill("rust-error-handling", &base)?;
    fixture.create_skill("python-testing", &donor)?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index distinct experiment blocks");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--scope",
        "slice",
        "--scope-id",
        "rules-block-1",
        "--variant",
        "control",
        "--variant",
        "treatment",
        "--variant-skill",
        "treatment=python-testing",
    ]);
    fixture.assert_success(&output, "create slice experiment");
    let experiment_id = output.json()["experiment"]["id"]
        .as_str()
        .expect("experiment id")
        .to_string();

    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "load",
        &experiment_id,
        "--variant",
        "treatment",
    ]);
    fixture.assert_success(&output, "load slice treatment");
    let payload = output.json();
    assert_eq!(payload["data"]["skill_id"], "rust-error-handling");
    assert_eq!(payload["data"]["disclosure_level"], "full");
    assert_eq!(payload["experiment"]["scope"], "slice");
    assert_eq!(payload["experiment"]["scope_id"], "rules-block-1");
    assert_eq!(
        payload["experiment"]["variant"]["skill_id"],
        "python-testing"
    );
    let body = payload["data"]["content"].as_str().expect("loaded body");
    assert!(body.contains("Write tests alongside source files"));
    assert!(body.contains("operator for propagation"));
    assert!(body.contains("library errors"));
    assert!(!body.contains("over panicking"));
    assert!(!body.contains("Use pytest"));
    assert!(!body.contains("Use fixtures for setup"));

    // Direct attributed loads use the same substitution and mandatory packing.
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "rust-error-handling",
        "--experiment-id",
        &experiment_id,
        "--variant-id",
        "treatment",
        "--pack",
        "300",
    ]);
    fixture.assert_success(&output, "pack attributed slice treatment");
    assert!(
        output.json()["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Write tests alongside source files")
    );

    // A trial cannot be counted when its target was never disclosed.
    for extra in [["--pack", "1"], ["--level", "minimal"]] {
        let mut args = vec![
            "--robot",
            "experiment",
            "load",
            &experiment_id,
            "--variant",
            "treatment",
        ];
        args.extend(extra);
        let output = fixture.run_ms(&args);
        assert!(!output.success, "undisclosed variant must be rejected");
    }
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "python-testing",
        "--experiment-id",
        &experiment_id,
        "--variant-id",
        "treatment",
        "--full",
    ]);
    assert!(!output.success, "slice trials must retain base identity");

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "rust-error-handling",
        "--full",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load unchanged canonical base");
    let payload = output.json();
    let body = payload["data"]["content"].as_str().unwrap();
    assert!(body.contains("over panicking"));
    assert!(!body.contains("Write tests alongside source files"));

    fixture.create_skill(
        "python-testing",
        &donor.replace(
            "Write tests alongside source files",
            "REVISED_TREATMENT_REQUIRES_NEW_EXPERIMENT",
        ),
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index revised treatment");
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "load",
        &experiment_id,
        "--variant",
        "treatment",
    ]);
    assert!(!output.success, "stale treatment must be rejected");
    fixture.assert_output_contains(&output, "changed since creation");

    let output = fixture.run_ms(&["--robot", "experiment", "status", &experiment_id]);
    fixture.assert_success(&output, "inspect assignments after failed loads");
    let payload = output.json();
    let treatment = payload["variants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|variant| variant["id"] == "treatment")
        .unwrap();
    assert_eq!(treatment["assignments"], 1);
    Ok(())
}

#[test]
fn test_slice_winner_promotion_is_reusable_and_survives_reindex() -> Result<()> {
    let mut fixture = setup_experiment_fixture("slice_winner_promotion")?;
    let base = SKILL_FOR_EXPERIMENT.replace("\n- Use", "\n\n- Use");
    let donor = SKILL_ALT.replace("\n- Use", "\n\n- Use").replace(
        "Write tests alongside source files",
        "PROMOTEDSLICE: Write tests alongside source files",
    );
    fixture.create_skill("rust-error-handling", &base)?;
    fixture.create_skill("python-testing", &donor)?;
    let source = fixture.skills_dirs["project"].join("rust-error-handling");
    std::fs::create_dir_all(source.join("references"))?;
    std::fs::write(source.join("references/example.md"), "BASE_REFERENCE")?;
    let donor_source = fixture.skills_dirs["project"].join("python-testing");
    std::fs::create_dir_all(donor_source.join("references"))?;
    std::fs::write(
        donor_source.join("references/private.md"),
        "DONOR_REFERENCE",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index experiment packages");

    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--scope",
        "slice",
        "--scope-id",
        "rules-block-1",
        "--variant",
        "control",
        "--variant",
        "treatment",
        "--variant-skill",
        "treatment=python-testing",
    ]);
    fixture.assert_success(&output, "create slice experiment");
    let experiment_id = output.json()["experiment"]["id"]
        .as_str()
        .expect("experiment id")
        .to_string();
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "conclude",
        &experiment_id,
        "--winner",
        "treatment",
    ]);
    fixture.assert_success(&output, "conclude with tested winner");

    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "promote",
        &experiment_id,
        "--as",
        "reusable-winner",
        "--dry-run",
    ]);
    fixture.assert_success(&output, "preview winning package");
    let preview = output.json();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["winner"], "treatment");
    assert_eq!(preview["spec"]["metadata"]["id"], "reusable-winner");
    assert!(preview["spec"].to_string().contains("PROMOTEDSLICE"));
    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "verify preview did not publish");
    assert!(
        output.json()["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|skill| skill["id"] != "reusable-winner")
    );

    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "promote",
        &experiment_id,
        "--as",
        "reusable-winner",
    ]);
    fixture.assert_success(&output, "publish reusable slice winner");
    assert_eq!(output.json()["already_promoted"], false);
    assert_eq!(output.json()["scope"], "slice");

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "reusable-winner",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load winner without experiment attribution");
    let payload = output.json();
    assert_eq!(payload["data"]["skill_id"], "reusable-winner");
    let body = payload["data"]["content"].as_str().unwrap();
    assert!(body.contains("PROMOTEDSLICE"));
    assert!(body.contains("library errors"));
    assert!(body.contains("operator for propagation"));
    assert!(!body.contains("over panicking"));
    assert!(!body.contains("Use pytest"));
    assert!(!body.contains("Use fixtures for setup"));
    let assets = payload["data"]["assets"].as_array().unwrap();
    assert!(
        assets
            .iter()
            .any(|file| file["content"] == "BASE_REFERENCE")
    );
    assert!(
        !assets
            .iter()
            .any(|file| file["content"] == "DONOR_REFERENCE")
    );

    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "PROMOTEDSLICE",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "search immediately finds promoted guidance");
    assert!(
        output.json()["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skill| skill["id"] == "reusable-winner")
    );

    // Reindexing the original authoring sources must not undo the result.
    fixture.create_skill(
        "rust-error-handling",
        &base.replace("operator for propagation", "LATER_BASE_REVISION"),
    )?;
    fixture.create_skill(
        "python-testing",
        &donor.replace("PROMOTEDSLICE", "LATER_DONOR_REVISION"),
    )?;
    std::fs::write(source.join("references/example.md"), "LATER_BASE_REFERENCE")?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "reindex changed experiment sources");
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "reusable-winner",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load stable promoted package after reindex");
    let payload = output.json();
    let body = payload["data"]["content"].as_str().unwrap();
    assert!(body.contains("PROMOTEDSLICE"));
    assert!(body.contains("operator for propagation"));
    assert!(!body.contains("LATER_BASE_REVISION"));
    assert!(!body.contains("LATER_DONOR_REVISION"));
    assert!(
        payload["data"]["assets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["content"] == "BASE_REFERENCE")
    );

    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "promote",
        &experiment_id,
        "--as",
        "reusable-winner",
    ]);
    fixture.assert_success(&output, "repeat promotion after donor drift");
    assert_eq!(output.json()["already_promoted"], true);
    let output = fixture.run_ms(&["--robot", "experiment", "status", &experiment_id]);
    fixture.assert_success(&output, "inspect durable promotion lineage");
    assert_eq!(output.json()["winner"], "treatment");
    assert_eq!(output.json()["promotions"].as_array().unwrap().len(), 1);

    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "conclude",
        &experiment_id,
        "--winner",
        "control",
    ]);
    assert!(
        !output.success,
        "a promoted experiment cannot change its winner"
    );
    let output = fixture.run_ms(&[
        "--robot",
        "experiment",
        "promote",
        &experiment_id,
        "--as",
        "unverified-new-winner",
    ]);
    assert!(!output.success, "new promotions must reject source drift");
    fixture.assert_output_contains(&output, "changed since creation");
    Ok(())
}
