//! Canonical requirement diagnostics through the public CLI.

use super::fixture::E2EFixture;
use ms::core::skill::{IncludePosition, IncludeTarget, SkillInclude};
use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
use ms::error::Result;
use ms::storage::Database;
use serde_json::Value;

fn skill(id: &str) -> SkillSpec {
    let mut spec = SkillSpec::new(id, id);
    spec.metadata.version = "1.0.0".into();
    spec.metadata.description = format!("Requirement fixture for {id}");
    spec.sections.push(SkillSection {
        id: "rules".into(),
        title: "Rules".into(),
        blocks: vec![SkillBlock {
            id: format!("{id}-rule"),
            block_type: BlockType::Rule,
            content: "Validate the workspace before deployment.".into(),
        }],
    });
    spec
}

fn index(fixture: &mut E2EFixture, spec: &SkillSpec) -> Result<()> {
    let path = fixture.root.join(format!("package-{}", spec.metadata.id));
    std::fs::create_dir_all(&path)?;
    std::fs::write(
        path.join("SKILL.md"),
        ms::core::spec_lens::compile_markdown(spec),
    )?;
    std::fs::write(
        path.join("skill.spec.json"),
        serde_json::to_vec_pretty(spec)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index", path.to_str().unwrap()]);
    fixture.assert_success(&output, "index requirement fixture");
    Ok(())
}

fn missing_binary() -> String {
    "bin:ms_requirements_nonexistent_binary_4c0b7a12".into()
}

fn report_for<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["skill_id"] == id)
        .unwrap()
}

#[test]
fn inherited_requirements_fail_with_one_json_report() -> Result<()> {
    let mut fixture = E2EFixture::new("requirements_inheritance");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let mut parent = skill("parent");
    parent.metadata.requires = vec![missing_binary()];
    index(&mut fixture, &parent)?;
    let mut child = skill("child");
    child.extends = Some("parent".into());
    index(&mut fixture, &child)?;

    let output = fixture.run_ms(&["--robot", "requirements", "child"]);
    assert!(!output.success);
    let report = output.json();
    assert_eq!(report["skill_id"], "child");
    assert_eq!(report["satisfied"], false);
    assert!(report["checks"].as_array().unwrap().iter().any(|check| {
        check["category"] == "tool" && check["required"] == true && check["satisfied"] == false
    }));
    Ok(())
}

#[test]
fn unusable_providers_cannot_satisfy_capabilities_or_exact_names() -> Result<()> {
    let mut fixture = E2EFixture::new("requirements_provider_withdrawal");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    // Git is present in the test environment, but an indexed skill of that
    // name owns its namespace and cannot fall back to the executable.
    let mut provider = skill("git");
    provider.metadata.requires = vec![missing_binary()];
    provider.metadata.provides = vec!["deploy-capability".into()];
    index(&mut fixture, &provider)?;
    let mut consumer = skill("consumer");
    consumer.metadata.requires = vec!["git".into(), "deploy-capability".into()];
    index(&mut fixture, &consumer)?;

    let output = fixture.run_ms(&["--robot", "requirements", "--all"]);
    assert!(!output.success);
    let report = output.json();
    let consumer = report_for(&report, "consumer");
    assert_eq!(consumer["satisfied"], false);
    for name in ["git", "deploy-capability"] {
        assert!(
            consumer["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| { check["name"] == name && check["satisfied"] == false })
        );
    }
    Ok(())
}

#[test]
fn retired_reference_checks_its_active_replacement() -> Result<()> {
    let mut fixture = E2EFixture::new("requirements_retired_alias");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    index(&mut fixture, &skill("retired"))?;
    let mut replacement = skill("replacement");
    replacement.metadata.requires = vec![missing_binary()];
    index(&mut fixture, &replacement)?;
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        db.update_skill_deprecation("retired", true, Some("Use replacement"))?;
    }
    let output = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "retired",
        "--target",
        "replacement",
        "--kind",
        "deprecated",
    ]);
    fixture.assert_success(&output, "link retired identifier");

    let output = fixture.run_ms(&["--robot", "requirements", "retired"]);
    assert!(!output.success);
    let report = output.json();
    assert_eq!(report["skill_id"], "replacement");
    assert_eq!(report["satisfied"], false);
    Ok(())
}

#[test]
fn unresolved_include_blocks_its_own_and_downstream_requirements() -> Result<()> {
    let mut fixture = E2EFixture::new("requirements_missing_include");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let mut provider = skill("incomplete");
    provider.metadata.provides = vec!["complete-procedure".into()];
    provider.includes.push(SkillInclude {
        skill: "absent-source".into(),
        id_namespace: None,
        prefix: None,
        sections: None,
        into: IncludeTarget::Rules,
        position: IncludePosition::Append,
    });
    index(&mut fixture, &provider)?;
    let mut child = skill("composed-child");
    child.extends = Some("incomplete".into());
    index(&mut fixture, &child)?;
    let mut consumer = skill("consumer");
    consumer.metadata.requires = vec!["complete-procedure".into()];
    index(&mut fixture, &consumer)?;

    let output = fixture.run_ms(&["--robot", "requirements", "--all"]);
    assert!(!output.success);
    let report = output.json();
    assert_eq!(report["status"], "error");
    assert!(report["parse_error_count"].as_u64().unwrap() >= 2);
    for id in ["incomplete", "composed-child", "consumer"] {
        assert_eq!(report_for(&report, id)["satisfied"], false);
    }
    assert!(
        report_for(&report, "incomplete")["checks"]
            .to_string()
            .contains("absent-source")
    );
    Ok(())
}

#[test]
fn canonical_content_wins_over_stale_compiled_rows() -> Result<()> {
    let mut fixture = E2EFixture::new("requirements_canonical_authority");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    index(&mut fixture, &skill("canonical"))?;
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        let mut record = db.get_skill("canonical")?.unwrap();
        record.body = "---\nname: [invalid frontmatter\n---\n".into();
        db.upsert_skill(&record)?;
    }
    let output = fixture.run_ms(&["--robot", "requirements", "canonical"]);
    fixture.assert_success(&output, "use committed canonical requirements");
    assert_eq!(output.json()["satisfied"], true);
    Ok(())
}

#[test]
fn corrupt_legacy_rows_remain_visible_without_hiding_healthy_results() -> Result<()> {
    let mut fixture = E2EFixture::new("requirements_legacy_corruption");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    index(&mut fixture, &skill("healthy"))?;
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        let mut record = db.get_skill("healthy")?.unwrap();
        record.id = "broken-legacy".into();
        record.name = "Broken legacy skill".into();
        record.body = "---\nname: [invalid frontmatter\n---\n".into();
        record.content_hash = "legacy-only".into();
        record.source_path = "legacy-only".into();
        db.upsert_skill(&record)?;
    }
    let output = fixture.run_ms(&["--robot", "requirements", "--all"]);
    assert!(!output.success);
    let report = output.json();
    assert_eq!(report["status"], "error");
    assert_eq!(report_for(&report, "healthy")["satisfied"], true);
    assert_eq!(report_for(&report, "broken-legacy")["satisfied"], false);
    assert!(report["parse_errors"].to_string().contains("frontmatter"));
    Ok(())
}
