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
