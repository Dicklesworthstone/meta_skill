//! Skill tests exercise the same canonical loading path as the load command.

use std::fs;
use std::path::PathBuf;

use super::fixture::E2EFixture;
use ms::core::skill::{IncludePosition, IncludeTarget, SkillInclude};
use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
use ms::error::Result;
use serde_json::{Value, json};

fn source(id: &str, content: &str) -> SkillSpec {
    let mut spec = SkillSpec::new(id, id);
    spec.metadata.description = format!("Skill-test fixture for {id}");
    spec.sections.push(SkillSection {
        id: "rules".into(),
        title: "Rules".into(),
        blocks: vec![SkillBlock {
            id: format!("{id}-rule"),
            block_type: BlockType::Rule,
            content: content.into(),
        }],
    });
    spec
}

fn write_source(fixture: &E2EFixture, spec: &SkillSpec) -> Result<PathBuf> {
    fixture.create_skill(
        &spec.metadata.id,
        &ms::core::spec_lens::compile_markdown(spec),
    )?;
    let path = fixture.skills_dirs["project"].join(&spec.metadata.id);
    fs::write(
        path.join("skill.spec.json"),
        serde_json::to_vec_pretty(spec)?,
    )?;
    Ok(path)
}

fn write_test(fixture: &E2EFixture, skill: &str, name: &str, steps: Value) -> Result<()> {
    let directory = fixture
        .ms_root
        .join("archive/skills/by-id")
        .join(skill)
        .join("tests");
    fs::create_dir_all(&directory)?;
    // JSON is valid YAML and preserves platform-specific path escaping.
    fs::write(
        directory.join(format!("{name}.yaml")),
        serde_json::to_vec_pretty(&json!({ "name": name, "steps": steps }))?,
    )?;
    Ok(())
}

fn nested(steps: Value) -> Value {
    json!({
        "if": {
            "condition": { "platform": "never-a-platform" },
            "then": [{ "load_skill": { "level": "unselected-invalid-level" } }],
            "else": [{
                "if": {
                    "condition": {},
                    "then": steps
                }
            }]
        }
    })
}

fn archive_head(fixture: &E2EFixture) -> Result<String> {
    let repository = git2::Repository::open(fixture.ms_root.join("archive"))?;
    Ok(repository.head()?.peel_to_commit()?.id().to_string())
}

#[test]
fn nested_skill_tests_load_canonical_composition_aliases_and_companions() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_composition");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    write_source(&fixture, &source("test-parent", "PARENT_CANARY"))?;
    write_source(&fixture, &source("test-included", "INCLUDED_CANARY"))?;
    write_source(
        &fixture,
        &source("test-prerequisite", "PREREQUISITE_CANARY"),
    )?;
    let mut child = source("tested-child", "CHILD_CANARY");
    child.extends = Some("test-parent".into());
    child.metadata.requires = vec!["test-prerequisite".into()];
    child.includes.push(SkillInclude {
        skill: "test-included".into(),
        id_namespace: None,
        into: IncludeTarget::Rules,
        prefix: None,
        sections: None,
        position: IncludePosition::Append,
    });
    child.sections[0].blocks.push(SkillBlock {
        id: "conditional-rule".into(),
        block_type: BlockType::Rule,
        content: "::: if file:feature.flag :::\nCONDITIONAL_CANARY\n::: endif :::".into(),
    });
    let child_path = write_source(&fixture, &child)?;
    fs::create_dir_all(child_path.join("references"))?;
    fs::write(child_path.join("references/check.md"), "COMPANION_CANARY\n")?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index canonical packages");
    let output = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "test-shortcut",
        "--target",
        "tested-child",
    ]);
    fixture.assert_success(&output, "create alias");

    let enabled = fixture.root.join("enabled-project");
    let disabled = fixture.root.join("disabled-project");
    fs::create_dir_all(&enabled)?;
    fs::create_dir_all(&disabled)?;
    fs::write(enabled.join("feature.flag"), "enabled")?;
    write_test(
        &fixture,
        "tested-child",
        "canonical_nested_load",
        json!([nested(json!([
            { "load_skill": { "level": "full", "context": { "cwd": enabled } } },
            { "assert": { "skill_loaded": true, "sections_present": ["rules"],
                "content_contains": "PARENT_CANARY" } },
            { "assert": { "content_contains": "INCLUDED_CANARY" } },
            { "assert": { "content_contains": "CHILD_CANARY" } },
            { "assert": { "content_contains": "test-prerequisite",
                "content_not_contains": "PREREQUISITE_CANARY" } },
            { "assert": { "content_contains": "CONDITIONAL_CANARY",
                "content_not_contains": "COMPANION_CANARY" } },
            { "load_skill": { "level": "full", "context": { "cwd": disabled } } },
            { "assert": { "content_not_contains": "CONDITIONAL_CANARY" } },
            { "load_skill": { "level": "complete" } },
            { "assert": { "content_contains": "COMPANION_CANARY" } }
        ]))]),
    )?;

    // A mutable Markdown view must not replace the committed canonical package.
    fs::write(
        fixture
            .ms_root
            .join("archive/skills/by-id/tested-child/SKILL.md"),
        "# Stale view\n\n## Rules\n\nSTALE_VIEW_CANARY\n",
    )?;
    let before = archive_head(&fixture)?;
    let output = fixture.run_ms(&["--robot", "test", "test-shortcut"]);
    fixture.assert_success(&output, "test through alias");
    let document = output.json();
    assert_eq!(document["reports"][0]["skill_id"], "tested-child");
    assert_eq!(document["reports"][0]["passed"], 1);
    assert_eq!(document["reports"][0]["failed"], 0);
    assert_eq!(archive_head(&fixture)?, before);
    let database = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    for id in [
        "test-parent",
        "test-included",
        "test-prerequisite",
        "tested-child",
    ] {
        assert_eq!(
            database.count_skill_usage(id)?,
            0,
            "test load recorded usage for {id}"
        );
    }
    Ok(())
}

#[test]
fn skill_tests_assert_disclosed_levels_and_real_budget_packing() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_disclosure");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let mut spec = source("packed-test", "REQUIRED_RULE_CANARY");
    spec.sections.push(SkillSection {
        id: "examples".into(),
        title: "Examples".into(),
        blocks: vec![SkillBlock {
            id: "large-example".into(),
            block_type: BlockType::Code,
            content: format!("```text\n{}\n```", "OPTIONAL_EXAMPLE_CANARY ".repeat(800)),
        }],
    });
    write_source(&fixture, &spec)?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    write_test(
        &fixture,
        "packed-test",
        "level_and_packing",
        json!([
            { "load_skill": { "level": "minimal" } },
            { "assert": { "skill_loaded": true, "content_not_contains": "REQUIRED_RULE_CANARY" } },
            { "assert": { "content_not_contains": "OPTIONAL_EXAMPLE_CANARY" } },
            { "load_skill": { "level": "full" } },
            { "assert": { "content_contains": "REQUIRED_RULE_CANARY",
                "sections_present": ["rules", "examples"] } },
            { "assert": { "content_contains": "OPTIONAL_EXAMPLE_CANARY" } },
            nested(json!([
                { "load_skill": { "level": "full", "budget": 300 } },
                { "assert": { "content_contains": "REQUIRED_RULE_CANARY",
                    "content_not_contains": "OPTIONAL_EXAMPLE_CANARY",
                    "sections_present": ["rules"], "tokens_used_lt": 301 } }
            ]))
        ]),
    )?;
    let output = fixture.run_ms(&["--robot", "test", "packed-test"]);
    fixture.assert_success(&output, "real level and packing assertions");
    assert_eq!(output.json()["reports"][0]["passed"], 1);
    Ok(())
}

#[test]
fn nested_load_failure_is_reported_when_an_inherited_skill_is_missing() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_missing_parent");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    write_source(&fixture, &source("missing-parent", "PARENT_RULE"))?;
    let mut child = source("orphan-test", "CHILD_RULE");
    child.extends = Some("missing-parent".into());
    write_source(&fixture, &child)?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    write_test(
        &fixture,
        "orphan-test",
        "missing_nested_parent",
        json!([nested(json!([
            { "load_skill": { "level": "full" } },
            { "assert": { "skill_loaded": true } }
        ]))]),
    )?;
    {
        // Leave the child's canonical package and test intact while making its
        // inheritance reference genuinely unavailable in the isolated store.
        let database = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        database.delete_skill("missing-parent")?;
    }
    let output = fixture.run_ms(&["--robot", "test", "orphan-test"]);
    assert!(
        !output.success,
        "a missing parent must fail the test: {}",
        output.stdout
    );
    let document = output.json();
    assert_eq!(document["status"], "partial");
    assert_eq!(document["reports"][0]["failed"], 1);
    assert!(
        document["reports"][0]["results"][0]["failures"]
            .to_string()
            .contains("missing-parent")
    );
    Ok(())
}

#[test]
fn invalid_loads_and_unobserved_assertions_cannot_pass() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_invalid_loads");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    write_source(&fixture, &source("invalid-test", "MANDATORY_CANARY"))?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    write_test(
        &fixture,
        "invalid-test",
        "misspelled_level",
        json!([nested(json!([{ "load_skill": { "level": "standrad" } }]))]),
    )?;
    write_test(
        &fixture,
        "invalid-test",
        "failed_load_clears_state",
        json!([
            { "load_skill": { "level": "full" } },
            nested(json!([{ "load_skill": { "level": "full", "budget": 1 } }])),
            { "assert": { "skill_loaded": false } }
        ]),
    )?;
    write_test(
        &fixture,
        "invalid-test",
        "minimal_omits_sections",
        json!([
            { "load_skill": { "level": "minimal" } },
            { "assert": { "sections_present": ["rules"] } }
        ]),
    )?;
    write_test(
        &fixture,
        "invalid-test",
        "missing_measurements",
        json!([
            { "assert": { "content_not_contains": "anything", "tokens_used_lt": 1000,
                "retrieval_rank_le": 1 } }
        ]),
    )?;
    let output = fixture.run_ms(&["--robot", "test", "invalid-test"]);
    assert!(
        !output.success,
        "invalid tests must fail: {}",
        output.stdout
    );
    let document = output.json();
    assert_eq!(document["reports"][0]["failed"], 4);
    assert_eq!(document["reports"][0]["passed"], 0);
    let results = document["reports"][0]["results"].as_array().unwrap();
    let cleared = results
        .iter()
        .find(|result| result["name"] == "failed_load_clears_state")
        .unwrap();
    assert_eq!(
        cleared["failures"].as_array().unwrap().len(),
        1,
        "only the budget error should fail; no stale load may survive: {cleared}"
    );
    let invalid = results
        .iter()
        .find(|result| result["name"] == "misspelled_level")
        .unwrap();
    assert!(
        invalid["failures"]
            .to_string()
            .contains("invalid load_skill level")
    );
    Ok(())
}

#[test]
fn nested_search_tests_use_real_ranking_aliases_and_filters() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_retrieval");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let mut target = source("tested-search", "quasarneedle");
    target.metadata.tags = vec!["retrieval".into()];
    write_source(&fixture, &target)?;
    write_source(&fixture, &source("related-search", "stellarneedle"))?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index retrieval fixtures");
    for (alias, target) in [
        ("retrieval-shortcut", "tested-search"),
        ("related-shortcut", "related-search"),
    ] {
        let output = fixture.run_ms(&["--robot", "alias", "add", alias, "--target", target]);
        fixture.assert_success(&output, "create retrieval alias");
    }
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "quasarneedle",
        "--search-type",
        "bm25",
        "--limit",
        "1",
    ]);
    fixture.assert_success(&output, "retrieve indexed fixture through CLI");
    assert_eq!(output.json()["results"][0]["id"], "tested-search");
    write_test(
        &fixture,
        "tested-search",
        "nested_retrieval",
        json!([
            { "set": { "name": "query", "value": "quasarneedle" } },
            { "set": { "name": "tag", "value": "retrieval" } },
            { "set": { "name": "layer", "value": "project" } },
            { "set": { "name": "project", "value": fixture.root.to_string_lossy() } },
            { "set": { "name": "target", "value": "related-shortcut" } },
            nested(json!([
                { "search": { "query": "${query}", "search_type": "bm25", "limit": 1,
                    "tags": ["${tag}"], "layer": "${layer}", "cwd": "${project}" } },
                { "assert": { "retrieval_rank_le": 1 } },
                { "search": { "query": "${target}", "target": "${target}" } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]))
        ]),
    )?;
    let head = archive_head(&fixture)?;
    let output = fixture.run_ms(&["--robot", "test", "retrieval-shortcut"]);
    fixture.assert_success(&output, "nested retrieval through canonical aliases");
    let document = output.json();
    assert_eq!(document["reports"][0]["skill_id"], "tested-search");
    assert_eq!(document["reports"][0]["passed"], 1);
    assert_eq!(document["reports"][0]["failed"], 0);
    assert_eq!(archive_head(&fixture)?, head);
    let database = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    for id in ["tested-search", "related-search"] {
        assert_eq!(database.count_skill_usage(id)?, 0);
    }
    Ok(())
}

#[test]
fn retrieval_failures_cannot_reuse_a_previous_rank() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_retrieval_failures");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let mut primary = source("search-primary", "quasarlookup quasarlookup");
    // Matching in three indexed fields makes the first result unambiguous.
    primary.metadata.name = "Quasarlookup".into();
    primary.metadata.description = "quasarlookup".into();
    primary.metadata.tags = vec!["priority".into()];
    write_source(&fixture, &primary)?;
    write_source(
        &fixture,
        &source("search-secondary", "quasarlookup secondarybeacon"),
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index ranked retrieval fixtures");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "quasarlookup",
        "--search-type",
        "bm25",
        "--limit",
        "20",
    ]);
    fixture.assert_success(&output, "establish real result order");
    let document = output.json();
    assert_eq!(document["results"].as_array().unwrap().len(), 2);
    assert_eq!(document["results"][0]["id"], "search-primary");
    assert_eq!(document["results"][1]["id"], "search-secondary");

    let cases = [
        (
            "rank_boundary",
            json!([
                { "search": { "query": "quasarlookup", "search_type": "bm25", "limit": 2 } },
                { "assert": { "retrieval_rank_le": 2 } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]),
            1,
            "retrieval_rank_le: 2 > 1",
        ),
        (
            "outside_window",
            json!([
                { "search": { "query": "quasarlookup", "search_type": "bm25", "limit": 1 } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]),
            1,
            "not retrieved",
        ),
        (
            "filtered_out",
            json!([
                { "search": { "query": "secondarybeacon", "search_type": "bm25", "tags": ["priority"] } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]),
            1,
            "returned []",
        ),
        (
            "no_matches",
            json!([
                { "search": { "query": "absentqueryneedle", "search_type": "bm25" } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]),
            1,
            "returned []",
        ),
        (
            "invalid_query",
            json!([
                { "set": { "name": "empty_query", "value": "" } },
                { "search": { "query": "${empty_query}", "search_type": "bm25" } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]),
            2,
            "search.query must not be empty",
        ),
        (
            "missing_target",
            json!([
                { "search": { "query": "secondarybeacon", "target": "nonexistent-target", "search_type": "bm25" } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]),
            2,
            "nonexistent-target",
        ),
    ];
    for (name, following, _, _) in &cases {
        let mut steps = vec![
            json!({ "search": { "query": "secondarybeacon", "search_type": "bm25", "limit": 1 } }),
            json!({ "assert": { "retrieval_rank_le": 1 } }),
        ];
        steps.extend(following.as_array().unwrap().iter().cloned());
        write_test(&fixture, "search-secondary", name, json!(steps))?;
    }
    let head = archive_head(&fixture)?;
    let output = fixture.run_ms(&["--robot", "test", "search-secondary"]);
    assert!(
        !output.success,
        "invalid retrieval tests must fail: {}",
        output.stdout
    );
    let document = output.json();
    assert_eq!(document["status"], "partial");
    assert_eq!(document["reports"][0]["passed"], 0);
    assert_eq!(document["reports"][0]["failed"], cases.len());
    let results = document["reports"][0]["results"].as_array().unwrap();
    for (name, _, count, diagnostic) in &cases {
        let result = results
            .iter()
            .find(|result| result["name"] == *name)
            .unwrap();
        let failures = result["failures"].as_array().unwrap();
        assert_eq!(failures.len(), *count, "unexpected failures: {result}");
        let text = result["failures"].to_string();
        assert!(text.contains(*diagnostic), "missing diagnostic: {result}");
        if *count == 2 {
            assert!(
                text.contains("retrieval_rank_le: no retrieval rank recorded"),
                "a failed attempt must discard the earlier rank: {result}"
            );
        }
    }
    assert_eq!(archive_head(&fixture)?, head);
    let database = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    for id in ["search-primary", "search-secondary"] {
        assert_eq!(database.count_skill_usage(id)?, 0);
    }
    Ok(())
}

#[test]
fn unsupported_test_suites_are_rejected_before_setup_runs() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_invalid_documents");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    write_source(&fixture, &source("validated-search", "validationneedle"))?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    let directory = fixture
        .ms_root
        .join("archive/skills/by-id/validated-search/tests");
    fs::create_dir_all(&directory)?;
    let path = directory.join("document.yaml");
    let sentinel = fixture.root.join("setup-must-not-run");
    let head = archive_head(&fixture)?;
    let cases = [
        (
            json!({ "name": "retrieval_suite", "type": "retrieval", "tests": [
            { "query": "validationneedle", "expect": { "top_k": 1 } }
        ] }),
            "type/tests suites are not implemented",
        ),
        (
            json!({ "name": "packing_suite", "type": "packing", "tests": [
            { "budget": 1000, "expect_contains": ["validationneedle"] }
        ] }),
            "type/tests suites are not implemented",
        ),
        (
            json!({ "name": "missing_steps" }),
            "at least one executable step",
        ),
        (
            json!({ "name": "empty_steps", "steps": [] }),
            "at least one executable step",
        ),
        (
            json!({ "name": "typo_assertion", "steps": [
            { "assert": { "retrival_rank_le": 1 } }
        ] }),
            "invalid test YAML",
        ),
        (
            json!({ "name": "ambiguous_step", "steps": [
            { "search": { "query": "validationneedle" }, "assert": { "retrieval_rank_le": 1 } }
        ] }),
            "invalid test YAML",
        ),
    ];
    for (mut document, diagnostic) in cases {
        document["setup"] = json!([
            { "write_file": { "path": sentinel.to_string_lossy(), "content": "unexpected setup" } }
        ]);
        fs::write(&path, serde_json::to_vec_pretty(&document)?)?;
        let output = fixture.run_ms(&["--robot", "test", "validated-search"]);
        assert!(
            !output.success,
            "invalid document must not pass: {document}"
        );
        let diagnostics = format!("{}\n{}", output.stdout, output.stderr);
        assert!(
            diagnostics.contains(diagnostic),
            "unexpected error: {diagnostics}"
        );
        assert!(
            !output.stdout.contains("\"reports\""),
            "invalid documents must not emit a passing report"
        );
        assert!(
            !sentinel.exists(),
            "invalid document executed setup: {document}"
        );
    }
    fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "name": "valid_retrieval",
            "steps": [
                { "search": { "query": "validationneedle", "search_type": "bm25" } },
                { "assert": { "retrieval_rank_le": 1 } }
            ]
        }))?,
    )?;
    let output = fixture.run_ms(&["--robot", "test", "validated-search"]);
    fixture.assert_success(&output, "run corrected executable document");
    assert_eq!(output.json()["reports"][0]["passed"], 1);
    assert_eq!(archive_head(&fixture)?, head);
    let database = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    assert_eq!(database.count_skill_usage("validated-search")?, 0);
    Ok(())
}

#[test]
fn skill_test_deadlines_stop_nested_work_and_preserve_bounded_cleanup() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_test_deadline");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    write_source(&fixture, &source("deadline-test", "DEADLINE_CANARY"))?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index deadline fixture");
    let directory = fixture
        .ms_root
        .join("archive/skills/by-id/deadline-test/tests");
    fs::create_dir_all(&directory)?;
    let path = directory.join("deadline.yaml");
    let too_late = fixture.root.join("after-deadline.txt");
    let cleaned = fixture.root.join("cleanup-after-deadline.txt");
    fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "name": "shared-deadline",
            "timeout": "5s",
            "steps": [nested(json!([
                { "sleep": { "duration": "5s" } },
                { "write_file": { "path": too_late, "content": "must not run" } }
            ]))],
            "cleanup": [
                { "write_file": { "path": cleaned, "content": "cleanup ran" } }
            ]
        }))?,
    )?;
    let output = fixture.run_ms(&["--robot", "test", "deadline-test", "--timeout", "250ms"]);
    assert!(
        !output.success,
        "a timed-out test must fail: {}",
        output.stdout
    );
    let document = output.json();
    assert_eq!(document["status"], "partial");
    assert_eq!(document["reports"][0]["passed"], 0);
    assert_eq!(document["reports"][0]["failed"], 1);
    let result = &document["reports"][0]["results"][0];
    assert_eq!(result["status"], "timeout", "{result}");
    assert!(result["duration_ms"].as_u64().unwrap() < 3000, "{result}");
    assert!(!too_late.exists());
    assert_eq!(fs::read_to_string(&cleaned)?, "cleanup ran");

    let invalid_setup = fixture.root.join("invalid-timeout-setup.txt");
    fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "name": "must-validate-timeout",
            "setup": [
                { "write_file": { "path": invalid_setup, "content": "must not run" } }
            ],
            "steps": [{ "set": { "name": "ok", "value": "yes" } }]
        }))?,
    )?;
    for value in ["0", "1s2", "later", "18446744073709551615m"] {
        let output = fixture.run_ms(&["--robot", "test", "deadline-test", "--timeout", value]);
        assert!(!output.success, "invalid timeout {value:?} passed");
        let diagnostic = format!("{}\n{}", output.stdout, output.stderr);
        assert!(diagnostic.contains("invalid --timeout"), "{diagnostic}");
        assert!(
            !invalid_setup.exists(),
            "invalid timeout {value:?} ran setup"
        );
    }
    Ok(())
}
