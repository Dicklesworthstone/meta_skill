//! E2E Scenario: Suggestions/Bandit Workflow Integration Tests
//!
//! Covers context-aware suggestions, feedback recording,
//! bandit learning updates, state persistence, and cold start behavior.

use super::fixture::E2EFixture;
use ms::error::Result;

// =============================================================================
// SKILL DEFINITIONS
// =============================================================================

const SKILL_RUST_ERRORS: &str = r#"---
name: Rust Error Handling
description: Best practices for Rust error handling with thiserror and anyhow
tags: [rust, errors, thiserror]
context:
  project_types: [rust]
  file_patterns: ["*.rs", "Cargo.toml"]
  tools: [cargo, rustc]
---

# Rust Error Handling

Use `thiserror` for library errors and `anyhow` for application errors.

## Rules

- Prefer `Result` over panicking
- Use `?` operator for propagation
- Include context when wrapping errors
"#;

const SKILL_RUST_TESTING: &str = r#"---
name: Rust Testing Patterns
description: Comprehensive testing patterns for Rust projects
tags: [rust, testing, cargo]
context:
  project_types: [rust]
  file_patterns: ["*.rs"]
  tools: [cargo]
---

# Rust Testing Patterns

Use inline `#[cfg(test)]` modules and integration tests in `tests/`.

## Rules

- Test happy path, edge cases, and error conditions
- Use proptest for property-based testing
- Prefer real implementations over mocks
"#;

const SKILL_GIT_WORKFLOW: &str = r#"---
name: Git Workflow
description: Standard git branching and workflow patterns
tags: [git, workflow, vcs]
---

# Git Workflow

Standard git branching model with feature branches.

## Rules

- Use feature branches
- Write clear commit messages
- Squash before merge
"#;

const SKILL_DEBUGGING: &str = r#"---
name: Debug Techniques
description: Systematic debugging approaches for complex issues
tags: [debugging, troubleshooting]
---

# Debug Techniques

Systematic approaches to finding and fixing bugs.

## Rules

- Reproduce before fixing
- Binary search through commits with git bisect
- Use logging and tracing
"#;

const SKILL_PERFORMANCE: &str = r#"---
name: Performance Optimization
description: Performance profiling and optimization patterns
tags: [performance, profiling, optimization]
---

# Performance Optimization

Profile first, optimize second. Measure everything.

## Rules

- Profile before optimizing
- Use flamegraphs for CPU analysis
- Benchmark with criterion
"#;

// =============================================================================
// HELPER: Setup fixture with skills
// =============================================================================

fn setup_suggest_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skills for suggestion testing");
    fixture.create_skill("rust-error-handling", SKILL_RUST_ERRORS)?;
    fixture.create_skill("rust-testing-patterns", SKILL_RUST_TESTING)?;
    fixture.create_skill("git-workflow", SKILL_GIT_WORKFLOW)?;
    fixture.create_skill("debug-techniques", SKILL_DEBUGGING)?;
    fixture.create_skill("performance-optimization", SKILL_PERFORMANCE)?;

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
        skills.len() >= 5,
        "Expected at least 5 skills indexed, got {}",
        skills.len()
    );

    Ok(fixture)
}

// =============================================================================
// TEST: Cold start suggestions with no history
// =============================================================================

#[test]
fn test_suggest_cold_start() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_cold_start")?;

    fixture.log_step("checkpoint:suggest:setup");
    fixture.checkpoint("suggest_setup");

    fixture.log_step("checkpoint:suggest:pre_suggest");

    fixture.log_step("Run suggest with no prior history (cold start)");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--ignore-cooldowns",
        "--reset-bandit",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest cold start");

    fixture.log_step("checkpoint:suggest:post_suggest");

    // Verify output structure
    let json = output.json();
    assert!(
        json.get("suggestions").is_some() || json.get("items").is_some(),
        "Suggest output should contain suggestions or items field: {json}"
    );

    // In cold start, we should still get suggestions (exploration mode)
    let suggestions = json
        .get("suggestions")
        .or_else(|| json.get("items"))
        .and_then(|v| v.as_array());

    if let Some(items) = suggestions {
        println!("[VERIFY] Cold start returned {} suggestions", items.len());
        // With 5 skills indexed, should get some suggestions
        assert!(
            !items.is_empty(),
            "Cold start should still generate suggestions via exploration"
        );
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_cold_start_done");

    Ok(())
}

// =============================================================================
// TEST: Context-aware suggestions
// =============================================================================

#[test]
fn test_suggest_context_aware() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_context_aware")?;

    fixture.log_step("Create Rust project context files");
    let cargo_toml = r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#;
    std::fs::write(fixture.root.join("Cargo.toml"), cargo_toml)?;
    std::fs::create_dir_all(fixture.root.join("src"))?;
    std::fs::write(
        fixture.root.join("src/main.rs"),
        "fn main() { println!(\"hello\"); }",
    )?;

    let cwd = fixture.root.display().to_string();
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--cwd",
        &cwd,
        "--no-bandit",
        "--limit",
        "2",
        "--explain",
        "--ignore-cooldowns",
        "--reset-bandit",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest context-aware");

    let json = output.json();
    let items = json["suggestions"].as_array().expect("suggestions array");
    assert_eq!(items.len(), 2);
    for item in items {
        assert!(
            matches!(
                item["skill_id"].as_str(),
                Some("rust-error-handling" | "rust-testing-patterns")
            ),
            "Cold-start suggestions must favor the Rust context over alphabetically earlier unrelated skills: {json}"
        );
        assert!(item["breakdown"]["context_pct"].as_f64().unwrap() > 0.0);
    }
    assert_eq!(json["context"]["cwd"], cwd);
    Ok(())
}

#[test]
fn test_suggest_changes_with_project_context_without_history() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_project_context_switch")?;
    // A plain language tag must also be useful before explicit context tags or
    // usage history exist. Its ID sorts after every original fixture skill.
    fixture.create_skill(
        "zz-python",
        "---\nid: zz-python\nname: Python Patterns\ndescription: Python application conventions\ntags: [python]\n---\n\n# Python Patterns\n\n## Rules\n\n- Use context managers for resources.\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index Python skill");
    let python_dir = fixture.root.join("python-project");
    std::fs::create_dir_all(&python_dir)?;
    std::fs::write(
        python_dir.join("pyproject.toml"),
        "[project]\nname = \"example\"\n",
    )?;
    let cwd = python_dir.display().to_string();
    for _ in 0..2 {
        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--cwd",
            &cwd,
            "--no-bandit",
            "--limit",
            "1",
            "--ignore-cooldowns",
            "--reset-bandit",
            "--explain",
        ]);
        fixture.assert_success(&output, "suggest in Python project");
        let json = output.json();
        assert_eq!(json["suggestions"][0]["skill_id"], "zz-python", "{json}");
        assert_eq!(json["context"]["cwd"], cwd);
        assert!(
            json["suggestions"][0]["breakdown"]["context_pct"]
                .as_f64()
                .unwrap()
                > 0.0
        );
    }
    Ok(())
}

#[test]
fn test_suggest_domain_finds_eligible_skill_beyond_first_catalog_page() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_full_catalog_domain")?;
    // Populate the real registry in a single transaction. The wanted skill is
    // older than 1000 unrelated records and sorts last in deterministic ranking.
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    let template = db
        .get_skill("git-workflow")?
        .expect("indexed fixture skill");
    db.with_transaction(|db| {
        for index in 0..1001 {
            let mut skill = template.clone();
            skill.id = format!("a-unrelated-{index:04}");
            skill.name = format!("Unrelated {index}");
            skill.modified_at = "2099-01-01T00:00:00Z".to_string();
            db.upsert_skill(&skill)?;
        }
        let mut wanted = template.clone();
        wanted.id = "zz-wanted".to_string();
        wanted.name = "Specialized topic".to_string();
        wanted.description = "Domain-specific workflow".to_string();
        wanted.metadata_json = r#"{"tags":["needle-domain"]}"#.to_string();
        wanted.modified_at = "2000-01-01T00:00:00Z".to_string();
        db.upsert_skill(&wanted)
    })?;
    drop(db);

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "needle-domain",
        "--no-bandit",
        "--limit",
        "1",
        "--ignore-cooldowns",
        "--discover",
    ]);
    fixture.assert_success(&output, "suggest beyond first page");
    let json = output.json();
    let suggestions = json["suggestions"].as_array().expect("suggestions array");
    assert_eq!(suggestions.len(), 1, "{json}");
    assert_eq!(suggestions[0]["skill_id"], "zz-wanted", "{json}");
    assert!(
        json["discovery_suggestions"].as_array().unwrap().is_empty(),
        "Discovery must honor the same domain: {json}"
    );
    Ok(())
}

#[test]
fn test_suggest_discovery_respects_filters_and_cooldowns() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_discovery_filters")?;
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("git-workflow", "hidden")?;
    db.update_skill_deprecation("debug-techniques", true, Some("Replaced"))?;
    drop(db);

    let args = [
        "--robot",
        "suggest",
        "--no-bandit",
        "--domain",
        "rust",
        "--limit",
        "1",
        "--discover",
    ];
    let output = fixture.run_ms(&args);
    fixture.assert_success(&output, "first discovery suggestions");
    let first = output.json();
    let main = first["suggestions"].as_array().expect("suggestions array");
    let discovery = first["discovery_suggestions"]
        .as_array()
        .expect("discovery array");
    assert_eq!(main.len(), 1, "{first}");
    assert_eq!(discovery.len(), 1, "{first}");
    assert_ne!(main[0]["skill_id"], discovery[0]["skill_id"]);
    for item in main.iter().chain(discovery.iter()) {
        assert!(
            item["skill_id"].as_str().unwrap().starts_with("rust-"),
            "{first}"
        );
    }

    let output = fixture.run_ms(&args);
    fixture.assert_success(&output, "discovery suggestions on cooldown");
    let second = output.json();
    assert_eq!(
        first["context"]["fingerprint"],
        second["context"]["fingerprint"]
    );
    assert!(
        second["suggestions"].as_array().unwrap().is_empty(),
        "{second}"
    );
    assert!(
        second["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Discovery must not bypass cooldowns: {second}"
    );

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--no-bandit",
        "--limit",
        "10",
        "--discover",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest with hidden and deprecated skills");
    let json = output.json();
    let ids: Vec<_> = json["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .chain(json["discovery_suggestions"].as_array().unwrap())
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3, "{json}");
    assert!(!ids.contains(&"git-workflow"), "{json}");
    assert!(!ids.contains(&"debug-techniques"), "{json}");
    Ok(())
}

#[test]
fn test_suggest_zero_and_tiny_budgets_do_not_load_or_track_skills() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_tiny_budget")?;
    for budget in ["0", "1"] {
        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--no-bandit",
            "--ignore-cooldowns",
            "--budget",
            budget,
            "--discover",
        ]);
        fixture.assert_success(&output, "suggest with tiny budget");
        let json = output.json();
        assert!(json["suggestions"].as_array().unwrap().is_empty(), "{json}");
        assert!(
            json["discovery_suggestions"].as_array().unwrap().is_empty(),
            "{json}"
        );

        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--no-bandit",
            "--ignore-cooldowns",
            "--load",
            "--budget",
            budget,
        ]);
        fixture.assert_success(&output, "auto-load with tiny budget");
        let json = output.json();
        assert!(
            json.get("loaded_skills").is_none()
                || json["loaded_skills"].as_array().unwrap().is_empty(),
            "Nothing fits, so no skill may be reported loaded: {json}"
        );
    }
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in [
        "rust-error-handling",
        "rust-testing-patterns",
        "git-workflow",
        "debug-techniques",
        "performance-optimization",
    ] {
        assert_eq!(
            db.count_skill_usage(id)?,
            0,
            "Rejected skill {id} was tracked"
        );
    }
    Ok(())
}

#[test]
fn test_suggest_auto_load_includes_prerequisites_in_shared_budget() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_dependency_budget")?;
    fixture.create_skill(
        "composed-task",
        "---\nname: Composed Task\ndescription: A task with prerequisites\ntags: [composed]\nrequires: [git-workflow]\n---\n\n# Composed Task\n\n## Rules\n\n- Apply the prerequisite workflow before changing files.\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index dependent skill");

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "composed",
        "--no-bandit",
        "--ignore-cooldowns",
        "--load",
        "--budget",
        "1000",
    ]);
    fixture.assert_success(&output, "auto-load dependent skill");
    let json = output.json();
    let loaded = json["loaded_skills"].as_array().expect("loaded skills");
    assert_eq!(loaded.len(), 2, "{json}");
    assert_eq!(loaded[0]["skill_id"], "git-workflow", "{json}");
    assert_eq!(loaded[1]["skill_id"], "composed-task", "{json}");
    assert!(
        loaded[0]["content"].as_str().unwrap().contains("## Rules"),
        "The prerequisite overview must accompany the root: {json}"
    );
    let total: u64 = loaded
        .iter()
        .map(|skill| skill["token_count"].as_u64().unwrap())
        .sum();
    assert!(total <= 1000, "{json}");

    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("git-workflow")?, 1);
    assert_eq!(db.count_skill_usage("composed-task")?, 1);
    drop(db);

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "composed",
        "--no-bandit",
        "--ignore-cooldowns",
        "--load",
        "--budget",
        "1",
    ]);
    fixture.assert_success(&output, "reject dependent skill outside budget");
    let json = output.json();
    assert!(json.get("loaded_skills").is_none(), "{json}");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("git-workflow")?, 1);
    assert_eq!(db.count_skill_usage("composed-task")?, 1);
    Ok(())
}

// =============================================================================
// TEST: Positive feedback recording
// =============================================================================

#[test]
fn test_suggest_feedback_positive() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_feedback_positive")?;

    fixture.log_step("checkpoint:suggest:setup");

    fixture.log_step("Record positive feedback for a skill");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
        "--comment",
        "Very helpful for error propagation patterns",
    ]);
    fixture.assert_success(&output, "feedback add positive");

    fixture.log_step("checkpoint:suggest:feedback_record");

    // Verify the feedback was recorded
    let json = output.json();
    let status = json["status"].as_str().unwrap_or("");
    assert_eq!(status, "ok", "Feedback should be recorded successfully");

    // Verify feedback appears in list
    fixture.log_step("List feedback for the skill");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "list",
        "--skill",
        "rust-error-handling",
    ]);
    fixture.assert_success(&output, "feedback list");

    let json = output.json();
    let records = json
        .get("records")
        .or_else(|| json.get("feedback"))
        .and_then(|v| v.as_array());

    if let Some(items) = records {
        assert!(
            !items.is_empty(),
            "Should have at least one feedback record"
        );
        println!("[VERIFY] Found {} feedback records", items.len());
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_feedback_positive_done");

    Ok(())
}

// =============================================================================
// TEST: Negative feedback recording
// =============================================================================

#[test]
fn test_suggest_feedback_negative() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_feedback_negative")?;

    fixture.log_step("checkpoint:suggest:setup");

    fixture.log_step("Record negative feedback with rating");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "git-workflow",
        "--negative",
        "--rating",
        "2",
        "--comment",
        "Too generic for our workflow",
    ]);
    fixture.assert_success(&output, "feedback add negative");

    fixture.log_step("checkpoint:suggest:feedback_record");

    let json = output.json();
    let status = json["status"].as_str().unwrap_or("");
    assert_eq!(status, "ok", "Negative feedback should be recorded");

    // Verify feedback appears in list
    fixture.log_step("Verify feedback in list");
    let output = fixture.run_ms(&["--robot", "feedback", "list", "--skill", "git-workflow"]);
    fixture.assert_success(&output, "feedback list");

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_feedback_negative_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit learning updates from feedback
// =============================================================================

#[test]
fn test_suggest_bandit_learning() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_learning")?;

    fixture.log_step("checkpoint:suggest:setup");

    // First, reset the bandit to a clean state
    fixture.log_step("Reset bandit state");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Bandit reset should succeed"
    );

    // Get initial bandit stats
    fixture.log_step("Get initial bandit stats");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats initial");

    let initial_stats = output.json();
    let initial_selections = initial_stats["total_selections"].as_u64().unwrap_or(999);
    println!("[VERIFY] Initial total_selections: {}", initial_selections);

    // Record positive feedback to update bandit
    fixture.log_step("Record feedback to trigger bandit learning");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
        "--rating",
        "5",
    ]);
    fixture.assert_success(&output, "feedback add for bandit");

    fixture.log_step("checkpoint:suggest:feedback_record");

    // Check bandit stats after feedback
    fixture.log_step("checkpoint:suggest:verify_weights");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats after feedback");

    let after_stats = output.json();
    println!(
        "[VERIFY] After-feedback stats: {}",
        serde_json::to_string_pretty(&after_stats).unwrap_or_default()
    );

    // The bandit should still be functional after feedback
    assert_eq!(
        after_stats["status"].as_str().unwrap_or(""),
        "ok",
        "Bandit stats should be ok after feedback"
    );

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_learning_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit stats command
// =============================================================================

#[test]
fn test_suggest_bandit_stats() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_stats")?;

    fixture.log_step("checkpoint:suggest:setup");

    // Reset first for clean state
    fixture.log_step("Reset bandit for clean stats");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    // Check stats
    fixture.log_step("Get bandit stats");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats");

    let json = output.json();

    // Verify stats structure
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Stats status should be ok"
    );
    assert!(
        json.get("total_selections").is_some(),
        "Stats should include total_selections"
    );
    assert!(json.get("config").is_some(), "Stats should include config");
    assert!(
        json.get("weights").is_some(),
        "Stats should include weights"
    );
    assert!(json.get("arms").is_some(), "Stats should include arms");

    // Verify config fields
    let config = &json["config"];
    assert!(
        config.get("exploration_factor").is_some(),
        "Config should include exploration_factor"
    );
    assert!(
        config.get("observation_decay").is_some(),
        "Config should include observation_decay"
    );

    // Log the arms
    if let Some(arms) = json["arms"].as_array() {
        println!("[VERIFY] Bandit has {} arms", arms.len());
        for arm in arms {
            let signal = arm["signal"].as_str().unwrap_or("unknown");
            let prob = arm["estimated_prob"].as_f64().unwrap_or(0.0);
            println!("[VERIFY] Arm: {} prob={:.3}", signal, prob);
        }
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_stats_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit reset clears learning
// =============================================================================

#[test]
fn test_suggest_bandit_reset() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_reset")?;

    fixture.log_step("checkpoint:suggest:setup");

    // Record some feedback first
    fixture.log_step("Record feedback before reset");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
        "--rating",
        "5",
    ]);
    fixture.assert_success(&output, "pre-reset feedback");

    // Reset the bandit
    fixture.log_step("Reset bandit state");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Reset should succeed"
    );
    assert_eq!(
        json["reset"].as_bool().unwrap_or(false),
        true,
        "Reset flag should be true"
    );

    // Verify stats are fresh after reset
    fixture.log_step("checkpoint:suggest:verify_weights");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats after reset");

    let json = output.json();
    let total = json["total_selections"].as_u64().unwrap_or(999);
    assert_eq!(total, 0, "Total selections should be 0 after reset");

    println!(
        "[VERIFY] Bandit successfully reset, total_selections={}",
        total
    );

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_reset_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit state persistence across runs
// =============================================================================

#[test]
fn test_suggest_bandit_persistence() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_persistence")?;

    fixture.log_step("checkpoint:suggest:setup");

    // Reset for clean state
    fixture.log_step("Reset bandit");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    // Run suggest which will create/update bandit state
    fixture.log_step("Run suggest (first invocation)");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--ignore-cooldowns",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest first run");

    // Record feedback to modify the state
    fixture.log_step("Record feedback");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-testing-patterns",
        "--positive",
        "--rating",
        "4",
    ]);
    fixture.assert_success(&output, "feedback add for persistence");

    // Check stats at this point
    fixture.log_step("Get bandit stats after activity");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats mid-test");
    let mid_stats = output.json();

    // Run suggest again - bandit state should persist
    fixture.log_step("Run suggest (second invocation)");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--ignore-cooldowns",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest second run");

    // Stats should show the bandit state is still intact
    fixture.log_step("Verify bandit state persisted");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats final");
    let final_stats = output.json();

    // State should still be valid (not reset)
    assert_eq!(
        final_stats["status"].as_str().unwrap_or(""),
        "ok",
        "Bandit state should persist"
    );

    println!(
        "[VERIFY] Mid-test total_selections: {}",
        mid_stats["total_selections"]
    );
    println!(
        "[VERIFY] Final total_selections: {}",
        final_stats["total_selections"]
    );

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_persistence_done");

    Ok(())
}

// =============================================================================
// TEST: Suggestions with explain mode
// =============================================================================

#[test]
fn test_suggest_explain_mode() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_explain_mode")?;

    fixture.log_step("checkpoint:suggest:setup");

    fixture.log_step("Run suggest with --explain flag");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--explain",
        "--ignore-cooldowns",
        "--reset-bandit",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest with explain");

    fixture.log_step("checkpoint:suggest:post_suggest");

    let json = output.json();
    let suggestions = json
        .get("suggestions")
        .or_else(|| json.get("items"))
        .and_then(|v| v.as_array());

    if let Some(items) = suggestions {
        println!("[VERIFY] Explain mode returned {} suggestions", items.len());

        // In explain mode, suggestions should have breakdown data
        for (i, item) in items.iter().enumerate() {
            let id = item
                .get("skill_id")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let has_breakdown = item.get("breakdown").is_some()
                || item.get("score_breakdown").is_some()
                || item.get("percentage_breakdown").is_some();
            println!(
                "[VERIFY] Suggestion {}: id={}, has_breakdown={}",
                i, id, has_breakdown
            );
        }
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_explain_done");

    Ok(())
}

#[test]
fn test_feedback_learns_the_original_recommendation_context() -> Result<()> {
    use ms::suggestions::bandit::{ContextKey, SignalBandit};
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_suggest_fixture("feedback_original_context")?;
    std::fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = 'feedback'\n",
    )?;
    let rust_project = fixture.root.join("rust-project");
    std::fs::create_dir_all(&rust_project)?;
    std::fs::write(
        rust_project.join("Cargo.toml"),
        "[package]\nname = 'recommendation'\nversion = '0.1.0'\n",
    )?;

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--cwd",
        rust_project.to_str().unwrap(),
        "--domain",
        "thiserror",
        "--limit",
        "1",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest in Rust project");
    let tracking_path = FeedbackCollector::default_path(&fixture.ms_root);
    let tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert_eq!(
        tracking
            .context_for_skill("rust-error-handling")
            .unwrap()
            .features
            .project_type[0],
        1.0,
    );

    // This command runs in the Python project, but evaluates the Rust suggestion.
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
    ]);
    fixture.assert_success(&output, "feedback from another project");
    assert!(
        !output.stderr.contains("Failed to update bandit"),
        "{}",
        output.stderr
    );
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    let arm = &state["arms"]["rust-error-handling"];
    assert_eq!(arm["pulls"], 1);
    assert!(arm["feature_weights"][0].as_f64().unwrap() > 0.0);
    assert_eq!(arm["feature_weights"][2], 0.0);

    let signals = SignalBandit::load(&fixture.ms_root.join("bandit.json"))?;
    assert!(
        signals
            .context_modifiers
            .contains_key(&ContextKey::TechStack("rust".to_string()))
    );
    assert!(
        !signals
            .context_modifiers
            .contains_key(&ContextKey::TechStack("python".to_string()))
    );
    let tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert!(tracking.suggestions.pending_suggestions().is_empty());
    Ok(())
}

#[test]
fn test_outcome_is_one_observation_and_preserves_other_active_skills() -> Result<()> {
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_suggest_fixture("outcome_scoped_feedback")?;
    std::fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = 'loaded-project'\nversion = '0.1.0'\n",
    )?;
    for skill in ["rust-error-handling", "git-workflow"] {
        let output = fixture.run_ms(&["--robot", "load", skill, "--level", "full"]);
        fixture.assert_success(&output, "load active skill");
    }
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "debugging",
        "--limit",
        "1",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "show another pending suggestion");

    let feedback_project = fixture.root.join("python-project");
    std::fs::create_dir_all(&feedback_project)?;
    std::fs::write(
        feedback_project.join("pyproject.toml"),
        "[project]\nname = 'other'\n",
    )?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ms"))
        .args(["--robot", "outcome", "rust-error-handling", "--success"])
        .env("HOME", &fixture.root)
        .env("MS_ROOT", &fixture.ms_root)
        .env("MS_CONFIG", &fixture.config_path)
        .current_dir(&feedback_project)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Failed to update bandit"));
    let response: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(response["contextual_reward"], 1.0);
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    assert_eq!(state["total_updates"], 1);
    let arm = &state["arms"]["rust-error-handling"];
    assert_eq!(arm["pulls"], 1);
    assert_eq!(arm["total_reward"], 1.0);
    assert!(arm["feature_weights"][0].as_f64().unwrap() > 0.0);
    assert_eq!(arm["feature_weights"][2], 0.0);

    let tracking_path = FeedbackCollector::default_path(&fixture.ms_root);
    let mut tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert!(!tracking.session.is_skill_loaded("rust-error-handling"));
    assert!(tracking.session.is_skill_loaded("git-workflow"));
    assert_eq!(tracking.suggestions.pending_suggestions().len(), 1);
    assert_eq!(
        tracking.suggestions.pending_suggestions()[0].skill_id,
        "debug-techniques"
    );
    let remaining = tracking.end_session();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().all(|(id, _)| id != "rust-error-handling"));
    Ok(())
}

#[test]
fn test_ignored_recommendations_keep_their_original_context() -> Result<()> {
    let mut fixture = setup_suggest_fixture("ignored_original_context")?;
    std::fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = 'next'\n",
    )?;
    let rust_project = fixture.root.join("rust-project");
    std::fs::create_dir_all(&rust_project)?;
    std::fs::write(
        rust_project.join("Cargo.toml"),
        "[package]\nname = 'previous'\nversion = '0.1.0'\n",
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--cwd",
        rust_project.to_str().unwrap(),
        "--domain",
        "thiserror",
        "--limit",
        "1",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "initial Rust suggestion");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "debugging",
        "--limit",
        "1",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "next Python suggestion");
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    let ignored_arm = &state["arms"]["rust-error-handling"];
    assert_eq!(ignored_arm["pulls"], 1);
    assert!(ignored_arm["feature_weights"][0].as_f64().unwrap() < 0.0);
    assert_eq!(ignored_arm["feature_weights"][2], 0.0);
    assert_eq!(state["arms"]["debug-techniques"]["pulls"], 0);
    Ok(())
}

#[test]
fn test_untracked_feedback_does_not_invent_current_project_attribution() -> Result<()> {
    use ms::suggestions::bandit::SignalBandit;

    let mut fixture = setup_suggest_fixture("feedback_unknown_context")?;
    std::fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = 'unrelated'\nversion = '0.1.0'\n",
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--negative",
    ]);
    fixture.assert_success(&output, "feedback without a tracked load or suggestion");
    assert!(
        !output.stderr.contains("Failed to update bandit"),
        "{}",
        output.stderr
    );
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    let arm = &state["arms"]["rust-error-handling"];
    assert_eq!(arm["pulls"], 1);
    assert_eq!(arm["total_reward"], 0.0);
    for weight in &arm["feature_weights"].as_array().unwrap()[..18] {
        assert_eq!(weight, &serde_json::json!(0.0));
    }
    let signals = SignalBandit::load(&fixture.ms_root.join("bandit.json"))?;
    assert!(signals.context_modifiers.is_empty());
    Ok(())
}
