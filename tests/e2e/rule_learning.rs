//! Native CLI coverage for receipt-bound rule evidence and learned packing weights.

use std::fs;

use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
use ms::error::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::fixture::{CommandOutput, E2EFixture};

const SKILL: &str = "rule-learning";
const SESSION: &str = "rule-learning-agent";
const RULE: &str = "apply-rule";

fn source_spec(id: &str) -> SkillSpec {
    let mut spec = SkillSpec::new(id, "Rule learning");
    spec.metadata.description = "Instructions with explicitly observed rule outcomes".into();
    spec.metadata.version = "1.0.0".into();
    spec.sections.push(SkillSection {
        id: "instructions".into(),
        title: "Instructions".into(),
        blocks: vec![
            SkillBlock {
                id: RULE.into(),
                block_type: BlockType::Rule,
                content: "CHECK_THE_OBSERVED_RESULT before proceeding.".into(),
            },
            SkillBlock {
                id: "policy-preserve-data".into(),
                block_type: BlockType::Rule,
                content: "PRESERVE_USER_DATA while applying this skill.".into(),
            },
            SkillBlock {
                id: "explanation".into(),
                block_type: BlockType::Text,
                content: "This explanation is context, not a rule observation.".into(),
            },
            SkillBlock {
                id: "conditional-rule".into(),
                block_type: BlockType::Rule,
                content: "::: if file:rule-enabled.flag :::\nCONDITIONAL_GUIDANCE\n::: endif :::"
                    .into(),
            },
        ],
    });
    spec
}

fn write_source(fixture: &E2EFixture, spec: &SkillSpec) -> Result<()> {
    fixture.create_skill(
        &spec.metadata.id,
        &ms::core::spec_lens::compile_markdown(spec),
    )?;
    fs::write(
        fixture.skills_dirs["project"]
            .join(&spec.metadata.id)
            .join("skill.spec.json"),
        serde_json::to_string_pretty(spec)?,
    )?;
    Ok(())
}

fn setup(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "initialize rule learning fixture");
    write_source(&fixture, &source_spec(SKILL))?;
    write_source(&fixture, &source_spec("other-learning"))?;
    run_ok(&mut fixture, &["--robot", "index"]);
    Ok(fixture)
}

fn run_ok(fixture: &mut E2EFixture, args: &[&str]) -> Value {
    let output = fixture.run_ms(args);
    fixture.assert_success(&output, &args.join(" "));
    output.json()
}

fn load(fixture: &mut E2EFixture, extra: &[&str]) -> Value {
    let mut args = vec!["--robot", "load", SKILL, "--session", SESSION];
    args.extend_from_slice(extra);
    run_ok(fixture, &args)["data"].clone()
}

fn observe(
    fixture: &mut E2EFixture,
    usage: &str,
    rule: &str,
    success: bool,
    followed: bool,
) -> CommandOutput {
    let mut args = vec![
        "--robot",
        "outcome",
        SKILL,
        "--session",
        SESSION,
        "--usage",
        usage,
        "--rule",
        rule,
        if success { "--success" } else { "--failure" },
    ];
    if !followed {
        args.push("--not-followed");
    }
    fixture.run_ms(&args)
}

fn database(fixture: &E2EFixture) -> Connection {
    Connection::open(fixture.ms_root.join("ms.db")).unwrap()
}

fn stored_weight(fixture: &E2EFixture) -> Option<(String, f64, u64)> {
    use rusqlite::OptionalExtension;

    database(fixture)
        .query_row(
            "SELECT content_hash, strength, sample_count FROM skill_rules \
             WHERE skill_id = ?1 AND rule_id = ?2",
            params![SKILL, RULE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .unwrap()
}

fn rule_report(report: &Value) -> &Value {
    report["calibration"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|rule| rule["rule_id"] == RULE)
        .unwrap()
}

fn exposure_hash(loaded: &Value, rule: &str) -> String {
    loaded["rule_exposures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|exposure| exposure["rule_id"] == rule)
        .unwrap()["content_hash"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn adaptive_load_replays_pending_failures_before_selecting_the_level() -> Result<()> {
    use ms::suggestions::bandit::{ContextualBandit, SignalBandit, SkillFeedback};
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup("adaptive_disclosure_recovery")?;
    let automatic = &["--level", "auto"];
    let overview = load(&mut fixture, &["--level", "overview"]);
    run_ok(
        &mut fixture,
        &[
            "--robot",
            "outcome",
            SKILL,
            "--usage",
            overview["usage_id"].as_str().unwrap(),
            "--success",
        ],
    );
    let full = load(&mut fixture, automatic);
    assert_eq!(
        full["disclosure_level"], "full",
        "a summary does not teach the instructions"
    );
    run_ok(
        &mut fixture,
        &[
            "--robot",
            "outcome",
            SKILL,
            "--usage",
            full["usage_id"].as_str().unwrap(),
            "--success",
        ],
    );
    let familiar = load(&mut fixture, automatic);
    assert_eq!(familiar["disclosure_level"], "standard");

    // Recreate the interruption after journaling a failure, before SQLite
    // records it. Use the real receipt, session and post-feedback models.
    let receipt = familiar["usage_id"].as_str().unwrap();
    let usage: i64 = database(&fixture)
        .query_row(
            "SELECT usage_id FROM skill_usage_receipts WHERE id = ?1",
            [receipt],
            |row| row.get(0),
        )
        .unwrap();
    let mut tracking = FeedbackCollector::load_for_session(&fixture.ms_root, Some(SESSION))?;
    let mut contextual = ContextualBandit::load(&fixture.ms_root.join("contextual_bandit.json"))?;
    let context = tracking
        .context_for_skill(SKILL)
        .cloned()
        .unwrap_or_default();
    contextual.update(SKILL, &context.features, &SkillFeedback::not_helpful(None));
    tracking.on_explicit_feedback_for_usage(SKILL, Some(receipt));
    let pending = json!({
        "observation": {"Outcome": {
            "id": "interrupted-failure", "skill_id": SKILL, "usage_id": usage,
            "success": false, "created_at": "2026-01-01T00:00:00Z"
        }},
        "tracking_session": SESSION,
        "receipt_id": receipt,
        "tracking": tracking,
        "contextual": contextual,
        "signals": SignalBandit::load(&fixture.ms_root.join("bandit.json"))?
    });
    let journal = fixture.ms_root.join("pending-feedback.json");
    let bytes = serde_json::to_vec(&pending)?;
    fs::write(&journal, &bytes)?;
    let preview = load(&mut fixture, &["--level", "auto", "--no-track"]);
    assert!(preview["usage_id"].is_null());
    assert_eq!(
        fs::read(&journal)?,
        bytes,
        "previews must leave recovery to a writer"
    );

    let recovered = load(&mut fixture, automatic);
    assert_eq!(recovered["disclosure_level"], "full");
    assert!(recovered["usage_id"].is_string());
    assert_eq!(fs::read(&journal)?, b"null\n");
    let replayed = run_ok(
        &mut fixture,
        &["--robot", "outcome", SKILL, "--usage", receipt, "--failure"],
    );
    assert_eq!(replayed["replayed"], true);
    Ok(())
}

#[test]
fn adaptive_load_uses_only_the_latest_matching_task_outcome() -> Result<()> {
    let mut fixture = setup("adaptive_disclosure")?;
    let automatic = &["--level", "auto"];
    let preview = &["--level", "auto", "--no-track"];
    let first = load(&mut fixture, automatic);
    assert_eq!(first["disclosure_level"], "full");
    let second = load(&mut fixture, automatic);
    assert_eq!(
        second["disclosure_level"], "full",
        "loads alone prove nothing"
    );
    let report = |fixture: &mut E2EFixture, view: &Value, flag: &str| {
        run_ok(
            fixture,
            &[
                "--robot",
                "outcome",
                SKILL,
                "--usage",
                view["usage_id"].as_str().unwrap(),
                flag,
            ],
        );
    };
    report(&mut fixture, &second, "--success");
    let familiar = load(&mut fixture, automatic);
    assert_eq!(familiar["disclosure_level"], "standard");
    assert_eq!(
        load(&mut fixture, &["--full", "--no-track"])["disclosure_level"],
        "full"
    );
    assert_eq!(
        run_ok(
            &mut fixture,
            &[
                "--robot",
                "load",
                SKILL,
                "--session",
                "other-agent",
                "--level",
                "auto",
                "--no-track",
            ]
        )["data"]["disclosure_level"],
        "full"
    );
    report(&mut fixture, &familiar, "--failure");
    report(&mut fixture, &first, "--success");
    assert_eq!(load(&mut fixture, preview)["disclosure_level"], "full");
    let retry = load(&mut fixture, automatic);
    report(&mut fixture, &retry, "--success");
    assert_eq!(load(&mut fixture, preview)["disclosure_level"], "standard");

    // No reindex, version bump or edit: a newly visible rule changes the view.
    fs::write(fixture.root.join("rule-enabled.flag"), "enabled")?;
    let changed = load(&mut fixture, preview);
    assert_eq!(changed["disclosure_level"], "full");
    assert!(
        changed["content"]
            .as_str()
            .unwrap()
            .contains("CONDITIONAL_GUIDANCE")
    );
    assert!(changed["usage_id"].is_null());
    Ok(())
}

#[test]
fn native_load_receipts_capture_only_complete_disclosed_rules() -> Result<()> {
    let mut fixture = setup("rule_learning_exposure")?;
    let levels: &[&[&str]] = &[
        &["--level", "minimal"],
        &["--level", "overview"],
        &["--level", "standard"],
        &["--full"],
        &["--complete"],
        &["--pack", "2000"],
    ];
    for (index, args) in levels.iter().enumerate() {
        let loaded = load(&mut fixture, args);
        let exposures = loaded["rule_exposures"].as_array().unwrap();
        let ids: Vec<_> = exposures
            .iter()
            .map(|exposure| exposure["rule_id"].as_str().unwrap())
            .collect();
        if index < 2 {
            assert!(
                ids.is_empty(),
                "a summary cannot establish complete exposure"
            );
        } else {
            assert_eq!(ids.len(), 2);
            assert!(ids.contains(&RULE));
            assert!(ids.contains(&"policy-preserve-data"));
            assert!(
                !loaded["content"]
                    .as_str()
                    .unwrap()
                    .contains("CONDITIONAL_GUIDANCE")
            );
        }
        let usage = loaded["usage_id"].as_str().unwrap();
        assert_eq!(loaded["session_id"], SESSION);
        let saved: String = database(&fixture)
            .query_row(
                "SELECT rule_exposures_json FROM skill_usage_receipts WHERE id = ?1",
                [usage],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&saved)?,
            loaded["rule_exposures"]
        );
        if index < 2 {
            let outcome = observe(&mut fixture, usage, RULE, true, true);
            assert!(
                !outcome.success,
                "summary receipts must reject rule feedback"
            );
            fixture.assert_output_contains(&outcome, "not completely disclosed");
        }
    }

    fs::write(fixture.root.join("rule-enabled.flag"), "enabled")?;
    let enabled = load(&mut fixture, &["--full"]);
    assert_eq!(enabled["rule_exposures"].as_array().unwrap().len(), 3);
    assert!(
        enabled["content"]
            .as_str()
            .unwrap()
            .contains("CONDITIONAL_GUIDANCE")
    );
    assert!(exposure_hash(&enabled, "conditional-rule").starts_with("rule-v1:"));
    let receipt_count: u64 = database(&fixture)
        .query_row("SELECT COUNT(*) FROM skill_usage_receipts", [], |row| {
            row.get(0)
        })
        .unwrap();
    let untracked = load(&mut fixture, &["--full", "--no-track"]);
    assert!(untracked["usage_id"].is_null());
    assert_eq!(untracked["rule_exposures"], enabled["rule_exposures"]);
    let after: u64 = database(&fixture)
        .query_row("SELECT COUNT(*) FROM skill_usage_receipts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(after, receipt_count);
    Ok(())
}

#[test]
fn native_meta_receipts_distinguish_selected_rules_from_prerequisite_summaries() -> Result<()> {
    const PREREQUISITE: &str = "prerequisite-learning";
    let mut fixture = setup("rule_learning_meta_exposure")?;
    let mut prerequisite = SkillSpec::new(PREREQUISITE, "Prerequisite summary");
    prerequisite.metadata.description = "A prerequisite available at overview disclosure".into();
    prerequisite.metadata.version = "1.0.0".into();
    prerequisite.sections.push(SkillSection {
        id: "prerequisite-rules".into(),
        title: "Prerequisite rules".into(),
        blocks: vec![SkillBlock {
            id: "prerequisite-rule".into(),
            block_type: BlockType::Rule,
            content: "PREREQUISITE_SUMMARY\nCOMPLETE_PREREQUISITE_DETAIL".into(),
        }],
    });
    write_source(&fixture, &prerequisite)?;
    let mut spec = source_spec(SKILL);
    spec.metadata.requires.push(PREREQUISITE.into());
    write_source(&fixture, &spec)?;
    run_ok(&mut fixture, &["--robot", "index"]);
    run_ok(
        &mut fixture,
        &[
            "--robot",
            "meta",
            "create",
            "rule-kit",
            "--from",
            "rule-learning:apply-rule",
        ],
    );
    let loaded = run_ok(
        &mut fixture,
        &["--robot", "meta", "load", "rule-kit", "--session", SESSION],
    );
    let content = loaded["content"].as_str().unwrap();
    assert!(content.contains("CHECK_THE_OBSERVED_RESULT"));
    assert!(content.contains("PRESERVE_USER_DATA"));
    assert!(content.contains("PREREQUISITE_SUMMARY"));
    assert!(!content.contains("COMPLETE_PREREQUISITE_DETAIL"));
    let exposures = loaded["rule_exposures"][SKILL].as_array().unwrap();
    let ids: Vec<_> = exposures
        .iter()
        .map(|exposure| exposure["rule_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&RULE));
    assert!(ids.contains(&"policy-preserve-data"));
    let receipts = loaded["usage_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for receipt in receipts {
        let source = receipt["skill_id"].as_str().unwrap();
        let usage = receipt["usage_id"].as_str().unwrap();
        let saved: String = database(&fixture)
            .query_row(
                "SELECT rule_exposures_json FROM skill_usage_receipts WHERE id = ?1",
                [usage],
                |row| row.get(0),
            )
            .unwrap();
        let saved: Value = serde_json::from_str(&saved)?;
        if source == SKILL {
            assert_eq!(saved, loaded["rule_exposures"][SKILL]);
            let observed = observe(&mut fixture, usage, RULE, true, true);
            fixture.assert_success(
                &observed,
                "observe the rule actually selected by a meta-skill",
            );
        } else {
            assert_eq!(source, PREREQUISITE);
            assert_eq!(saved, json!([]));
            let rejected = fixture.run_ms(&[
                "--robot",
                "outcome",
                PREREQUISITE,
                "--session",
                SESSION,
                "--usage",
                usage,
                "--rule",
                "prerequisite-rule",
                "--success",
            ]);
            assert!(
                !rejected.success,
                "a prerequisite summary is not a complete rule exposure"
            );
            fixture.assert_output_contains(&rejected, "not completely disclosed");
        }
    }
    Ok(())
}

#[test]
fn native_rule_outcomes_are_exact_replayable_and_separate_from_skill_success() -> Result<()> {
    let mut fixture = setup("rule_learning_outcomes")?;
    let loaded = load(&mut fixture, &["--full"]);
    let usage = loaded["usage_id"].as_str().unwrap();
    let first = observe(&mut fixture, usage, RULE, true, true);
    fixture.assert_success(&first, "record an explicitly followed rule");
    let recorded = first.json();
    assert_eq!(recorded["replayed"], false);
    assert_eq!(recorded["content_hash"], exposure_hash(&loaded, RULE));
    let replay = observe(&mut fixture, usage, RULE, true, true);
    fixture.assert_success(&replay, "replay the exact rule judgment");
    assert_eq!(replay.json()["replayed"], true);

    for (success, followed) in [(false, true), (true, false)] {
        let conflict = observe(&mut fixture, usage, RULE, success, followed);
        assert!(
            !conflict.success,
            "conflicting evidence must never overwrite a judgment"
        );
        fixture.assert_output_contains(&conflict, "different outcome");
    }
    for rule in ["conditional-rule", "explanation", "missing-rule"] {
        let undisclosed = observe(&mut fixture, usage, rule, true, true);
        assert!(!undisclosed.success);
        fixture.assert_output_contains(&undisclosed, "not completely disclosed");
    }
    for (skill, session) in [("other-learning", SESSION), (SKILL, "another-agent")] {
        let mismatch = fixture.run_ms(&[
            "--robot",
            "outcome",
            skill,
            "--session",
            session,
            "--usage",
            usage,
            "--rule",
            RULE,
            "--success",
        ]);
        assert!(
            !mismatch.success,
            "a receipt cannot be reused for another skill or session"
        );
    }
    let no_receipt = fixture.run_ms(&["--robot", "outcome", SKILL, "--rule", RULE, "--success"]);
    assert!(!no_receipt.success);
    fixture.assert_output_contains(&no_receipt, "--usage");

    let connection = database(&fixture);
    let observations: u64 = connection
        .query_row("SELECT COUNT(*) FROM rule_outcomes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(observations, 1);
    let skill_success: Option<i64> = connection
        .query_row(
            "SELECT u.success_signal FROM skill_usage_receipts r \
             JOIN skill_usage u ON u.id = r.usage_id WHERE r.id = ?1",
            [usage],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        skill_success, None,
        "rule success must not reward the whole skill"
    );
    drop(connection);
    let skill_outcome = run_ok(
        &mut fixture,
        &[
            "--robot",
            "outcome",
            SKILL,
            "--session",
            SESSION,
            "--usage",
            usage,
            "--success",
        ],
    );
    assert_eq!(skill_outcome["replayed"], false);
    let observations: u64 = database(&fixture)
        .query_row("SELECT COUNT(*) FROM rule_outcomes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        observations, 1,
        "whole-skill success must not create more rule evidence"
    );
    Ok(())
}

#[test]
fn calibration_honors_threshold_preview_and_exact_content_versions() -> Result<()> {
    let mut fixture = setup("rule_learning_calibration")?;
    for _ in 0..4 {
        let loaded = load(&mut fixture, &["--full"]);
        let observed = observe(
            &mut fixture,
            loaded["usage_id"].as_str().unwrap(),
            RULE,
            true,
            true,
        );
        fixture.assert_success(&observed, "record successful rule use");
    }
    let not_followed = load(&mut fixture, &["--full"]);
    let observed = observe(
        &mut fixture,
        not_followed["usage_id"].as_str().unwrap(),
        RULE,
        false,
        false,
    );
    fixture.assert_success(&observed, "record non-use separately");
    let whole_skill = load(&mut fixture, &["--full"]);
    run_ok(
        &mut fixture,
        &[
            "--robot",
            "outcome",
            SKILL,
            "--session",
            SESSION,
            "--usage",
            whole_skill["usage_id"].as_str().unwrap(),
            "--success",
        ],
    );

    let below = run_ok(&mut fixture, &["--robot", "calibrate", SKILL]);
    assert_eq!(below["calibration"]["min_observations"], 5);
    assert_eq!(below["calibration"]["applied"], false);
    assert_eq!(rule_report(&below)["observations"], 4);
    assert_eq!(rule_report(&below)["not_followed"], 1);
    assert_eq!(rule_report(&below)["status"], "insufficient_observations");
    assert!(stored_weight(&fixture).is_none());

    let fifth = load(&mut fixture, &["--full"]);
    let old_hash = exposure_hash(&fifth, RULE);
    let observed = observe(
        &mut fixture,
        fifth["usage_id"].as_str().unwrap(),
        RULE,
        false,
        true,
    );
    fixture.assert_success(&observed, "record the fifth followed observation");
    let preview = run_ok(&mut fixture, &["--robot", "calibrate", SKILL, "--dry-run"]);
    assert_eq!(preview["calibration"]["applied"], false);
    assert_eq!(preview["calibration"]["updated_rules"], json!([RULE]));
    assert_eq!(rule_report(&preview)["successful"], 4);
    assert_eq!(rule_report(&preview)["failed"], 1);
    assert_eq!(rule_report(&preview)["observations"], 5);
    assert!((rule_report(&preview)["strength"].as_f64().unwrap() - 5.0 / 7.0).abs() < 1e-12);
    assert!(
        stored_weight(&fixture).is_none(),
        "preview must not store a weight"
    );

    let applied = run_ok(&mut fixture, &["--robot", "calibrate", SKILL]);
    assert_eq!(applied["calibration"]["applied"], true);
    let stored = stored_weight(&fixture).unwrap();
    assert_eq!(stored.0, old_hash);
    assert!((stored.1 - 5.0 / 7.0).abs() < 1e-12);
    assert_eq!(stored.2, 5);
    let unchanged = run_ok(&mut fixture, &["--robot", "calibrate", SKILL]);
    assert_eq!(unchanged["calibration"]["applied"], false);
    assert_eq!(unchanged["calibration"]["updated_rules"], json!([]));

    // A delayed outcome belongs to the delivered text even after the same
    // stable rule ID is edited and reindexed.
    let delayed = load(&mut fixture, &["--full"]);
    let mut updated = source_spec(SKILL);
    updated.sections[0].blocks[0].content = "CHECK_THE_REVISED_RESULT before proceeding.".into();
    write_source(&fixture, &updated)?;
    run_ok(&mut fixture, &["--robot", "index"]);
    let current = load(&mut fixture, &["--full"]);
    assert_ne!(exposure_hash(&current, RULE), old_hash);
    let delayed_outcome = observe(
        &mut fixture,
        delayed["usage_id"].as_str().unwrap(),
        RULE,
        true,
        true,
    );
    fixture.assert_success(
        &delayed_outcome,
        "attribute delayed feedback to its original content",
    );
    assert_eq!(delayed_outcome.json()["content_hash"], old_hash);

    let stale = run_ok(&mut fixture, &["--robot", "calibrate", SKILL, "--dry-run"]);
    assert_eq!(stale["calibration"]["stale_observations"], 7);
    assert_eq!(stale["calibration"]["removed_calibrations"], json!([RULE]));
    assert_eq!(rule_report(&stale)["observations"], 0);
    assert!(rule_report(&stale)["strength"].is_null());
    assert!(
        stored_weight(&fixture).is_some(),
        "preview must preserve the stored record"
    );
    let removed = run_ok(&mut fixture, &["--robot", "calibrate", SKILL]);
    assert_eq!(removed["calibration"]["applied"], true);
    assert!(stored_weight(&fixture).is_none());

    let current_outcome = observe(
        &mut fixture,
        current["usage_id"].as_str().unwrap(),
        RULE,
        true,
        true,
    );
    fixture.assert_success(&current_outcome, "observe the revised rule independently");
    let explicit_threshold = run_ok(
        &mut fixture,
        &["--robot", "calibrate", SKILL, "--min-observations", "1"],
    );
    assert_eq!(rule_report(&explicit_threshold)["observations"], 1);
    let stored = stored_weight(&fixture).unwrap();
    assert_eq!(stored.0, exposure_hash(&current, RULE));
    assert!((stored.1 - 2.0 / 3.0).abs() < 1e-12);
    assert_eq!(stored.2, 1);
    Ok(())
}

#[test]
fn calibrated_outcomes_change_native_packing_without_displacing_policies() -> Result<()> {
    const ALTERNATIVE: &str = "alternate-rule";
    let mut fixture = setup("rule_learning_packing")?;
    let mut spec = source_spec(SKILL);
    spec.sections[0].blocks[0].content = "CHOOSE_ALPHA_ACTION carefully.".into();
    spec.sections[0].blocks.push(SkillBlock {
        id: ALTERNATIVE.into(),
        block_type: BlockType::Rule,
        content: "CHOOSE_BRAVO_ACTION carefully.".into(),
    });
    write_source(&fixture, &spec)?;
    run_ok(&mut fixture, &["--robot", "index"]);
    let pack_args = [
        "--pack",
        "2000",
        "--mode",
        "utility-first",
        "--max-per-group",
        "1",
        "--no-track",
    ];
    let selected_rule = |loaded: &Value| {
        let ids: Vec<_> = loaded["rule_exposures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|exposure| exposure["rule_id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"policy-preserve-data"));
        let alternatives: Vec<_> = ids
            .into_iter()
            .filter(|id| [RULE, ALTERNATIVE].contains(id))
            .collect();
        assert_eq!(
            alternatives.len(),
            1,
            "the coverage limit must retain exactly one alternative"
        );
        alternatives[0].to_owned()
    };
    let initial = load(&mut fixture, &pack_args);
    let initially_selected = selected_rule(&initial);
    let better_rule = if initially_selected == RULE {
        ALTERNATIVE
    } else {
        RULE
    };

    // Observe both complete rules on each full receipt. The initially omitted
    // alternative earns the stronger estimate, independent of tie ordering.
    for _ in 0..5 {
        let full = load(&mut fixture, &["--full"]);
        let usage = full["usage_id"].as_str().unwrap();
        let unsuccessful = observe(&mut fixture, usage, &initially_selected, false, true);
        fixture.assert_success(&unsuccessful, "observe an unsuccessful alternative");
        let successful = observe(&mut fixture, usage, better_rule, true, true);
        fixture.assert_success(&successful, "observe the more useful alternative");
    }
    let calibrated = run_ok(&mut fixture, &["--robot", "calibrate", SKILL]);
    assert_eq!(calibrated["calibration"]["applied"], true);
    assert_eq!(
        calibrated["calibration"]["updated_rules"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let learned = load(&mut fixture, &pack_args);
    assert_eq!(selected_rule(&learned), better_rule);
    assert!(
        learned["content"]
            .as_str()
            .unwrap()
            .contains("PRESERVE_USER_DATA")
    );
    let expected = if better_rule == RULE {
        "CHOOSE_ALPHA_ACTION"
    } else {
        "CHOOSE_BRAVO_ACTION"
    };
    let omitted = if better_rule == RULE {
        "CHOOSE_BRAVO_ACTION"
    } else {
        "CHOOSE_ALPHA_ACTION"
    };
    assert!(learned["content"].as_str().unwrap().contains(expected));
    assert!(!learned["content"].as_str().unwrap().contains(omitted));
    Ok(())
}
