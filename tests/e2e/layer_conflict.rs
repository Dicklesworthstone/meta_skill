//! E2E Scenario: Multi-Layer Skill Conflict Resolution
//!
//! Tests the behavior when the same skill exists in multiple layers
//! and verifies the correct resolution based on layer priority.

use super::fixture::E2EFixture;
use ms::error::Result;

/// Test basic skill loading from project layer.
#[test]
fn test_project_layer_skill_loading() -> Result<()> {
    let mut fixture = E2EFixture::new("project_layer_skill_loading");

    // Step 1: Initialize
    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // Step 2: Create skill in project layer
    fixture.log_step("Create skill in project layer");
    fixture.create_skill_in_layer(
        "project-skill",
        r#"---
name: Project Skill
description: A skill in the project layer
tags: [test, project]
---

# Project Layer Skill

This skill exists in the project layer.

## Content

Project-specific content here.
"#,
        "project",
    )?;
    fixture.checkpoint("skill_created");

    // Step 3: Index
    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    fixture.checkpoint("post_index");

    // Step 4: Load skill
    // Note: skill ID is derived from the H1 heading "Project Layer Skill" -> "project-layer-skill"
    fixture.log_step("Load skill");
    let output = fixture.run_ms(&["--robot", "load", "project-layer-skill"]);
    fixture.assert_success(&output, "load");
    // Load command returns skill body content, just verify it succeeded
    fixture.checkpoint("post_load");

    fixture.generate_report();
    Ok(())
}

/// Test multiple project-layer skills.
#[test]
fn test_multiple_project_skills() -> Result<()> {
    let mut fixture = E2EFixture::new("multiple_project_skills");

    fixture.log_step("Initialize");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    // Create multiple skills in project layer
    fixture.log_step("Create skills in project layer");

    fixture.create_skill_in_layer(
        "skill-alpha",
        r#"---
name: Skill Alpha
description: First test skill
tags: [test, alpha]
---

# Skill Alpha

First skill for testing.
"#,
        "project",
    )?;

    fixture.create_skill_in_layer(
        "skill-beta",
        r#"---
name: Skill Beta
description: Second test skill
tags: [test, beta]
---

# Skill Beta

Second skill for testing.
"#,
        "project",
    )?;

    fixture.create_skill_in_layer(
        "skill-gamma",
        r#"---
name: Skill Gamma
description: Third test skill
tags: [test, gamma]
---

# Skill Gamma

Third skill for testing.
"#,
        "project",
    )?;

    fixture.checkpoint("skills_created");

    // Index all skills
    fixture.log_step("Index all skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    // List should show all three
    fixture.log_step("List all skills");
    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list");

    let json = output.json();
    let skills = json["skills"].as_array().expect("skills array");
    assert!(skills.len() >= 3, "Should have at least 3 skills indexed");

    // Load each skill
    for name in &["skill-alpha", "skill-beta", "skill-gamma"] {
        let output = fixture.run_ms(&["--robot", "load", name]);
        fixture.assert_success(&output, &format!("load {}", name));
    }

    fixture.generate_report();
    Ok(())
}

/// Reindexing a changed lower layer must preserve the higher-layer package
/// across the archive, SQLite metadata, and lexical search.
#[test]
fn test_layer_priority_resolution() -> Result<()> {
    let mut fixture = E2EFixture::new("layer_priority_resolution");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "skill_paths.global",
        r#"["./global_skills"]"#,
    ]);
    fixture.assert_success(&output, "configure global skills");

    let package = |id: &str, marker: &str| {
        format!("# {id}\n\n## Instructions\n\nUse the {marker} workflow.\n")
    };
    fixture.create_skill_in_layer("shared", &package("Shared", "basemarker"), "global")?;
    fixture.create_skill_in_layer("shared", &package("Shared", "topmarker"), "project")?;

    let global_root = fixture.skills_dirs["global"].display().to_string();
    for args in [
        vec!["--robot", "index"],
        vec!["--robot", "index", "./global_skills"],
        vec!["--robot", "index", "--force", &global_root],
        vec!["--robot", "index"],
    ] {
        let output = fixture.run_ms(&args);
        fixture.assert_success(&output, "index layered packages");
        assert_eq!(output.json()["status"], "ok");

        let show = fixture.run_ms(&["--robot", "show", "--full", "shared"]);
        fixture.assert_success(&show, "show effective package");
        assert_eq!(show.json()["skill"]["layer"], "project");
        assert!(show.stdout.contains("topmarker"));
        let load = fixture.run_ms(&["--robot", "load", "--full", "shared"]);
        fixture.assert_success(&load, "load effective package");
        assert!(load.stdout.contains("topmarker"));
        let search = fixture.run_ms(&["--robot", "search", "--search-type", "bm25", "topmarker"]);
        fixture.assert_success(&search, "search effective package");
        assert_eq!(search.json()["results"][0]["id"], "shared");
        fixture.create_skill_in_layer("shared", &package("Shared", "updatedbase"), "global")?;
    }

    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "layers.priority",
        r#"["global","project"]"#,
    ]);
    fixture.assert_success(&output, "give organization skills priority");
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "apply configured precedence");
    let show = fixture.run_ms(&["--robot", "show", "--full", "shared"]);
    fixture.assert_success(&show, "show configured override");
    assert_eq!(show.json()["skill"]["layer"], "org");
    assert!(show.stdout.contains("updatedbase"));

    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "layers.priority",
        r#"["project","global"]"#,
    ]);
    fixture.assert_success(&output, "restore project precedence");
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "restore project override");

    // Renaming the higher-layer skill must let the still-present lower layer
    // take over its old ID without being retired by origin reconciliation.
    fixture.create_skill_in_layer("shared", &package("Renamed", "topmarker"), "project")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index renamed override");
    assert_eq!(indexed.json()["status"], "ok");
    let show = fixture.run_ms(&["--robot", "show", "--full", "shared"]);
    fixture.assert_success(&show, "show promoted global package");
    assert_eq!(show.json()["skill"]["layer"], "org");
    assert!(show.stdout.contains("updatedbase"));
    let search = fixture.run_ms(&["--robot", "search", "--search-type", "bm25", "topmarker"]);
    fixture.assert_success(&search, "search renamed override");
    assert_eq!(search.json()["results"][0]["id"], "renamed");
    Ok(())
}

#[test]
fn scoped_index_preserves_same_layer_owner_until_its_id_changes() -> Result<()> {
    let mut fixture = E2EFixture::new("same_layer_scoped_index");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    fixture.create_skill("a", "# Shared\n\n## Instructions\n\nWinnercontent.\n")?;
    fixture.create_skill("z", "# Shared\n\n## Instructions\n\nOthercontent.\n")?;
    for args in [
        vec!["--robot", "index"],
        vec!["--robot", "index", "--force", "./skills/z"],
    ] {
        let indexed = fixture.run_ms(&args);
        fixture.assert_success(&indexed, "index competing project packages");
        assert_eq!(indexed.json()["status"], "ok");
        let show = fixture.run_ms(&["--robot", "show", "--full", "shared"]);
        fixture.assert_success(&show, "read winner");
        assert!(show.stdout.contains("Winnercontent"));
    }

    fixture.create_skill("a", "# Renamed\n\n## Instructions\n\nWinnercontent.\n")?;
    let indexed = fixture.run_ms(&["--robot", "index", "./skills/z"]);
    fixture.assert_success(
        &indexed,
        "promote fallback after the other source changed ID",
    );
    assert_eq!(indexed.json()["status"], "ok");
    let show = fixture.run_ms(&["--robot", "show", "--full", "shared"]);
    fixture.assert_success(&show, "read promoted fallback");
    assert!(show.stdout.contains("Othercontent"));
    Ok(())
}

/// Two packages in one layer whose titles give one skill ID: one is indexed
/// and the other is reported in `id_collisions`, by a full and a scoped index.
/// Packages with different IDs report nothing.
#[test]
fn same_layer_packages_with_one_id_are_reported_not_dropped_silently() -> Result<()> {
    let mut fixture = E2EFixture::new("same_layer_id_collision_reported");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    fixture.create_skill(
        "token-expiration-manager-ops",
        "# Token Expiration Manager — ops\n\n## Instructions\n\nFirstpackage.\n",
    )?;
    fixture.create_skill(
        "token-manager-ops",
        "# Token Expiration Manager Ops\n\n## Instructions\n\nSecondpackage.\n",
    )?;

    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index colliding packages");
    let json = indexed.json();
    assert_eq!(json["indexed"], 1, "{json}");
    let collisions = json["id_collisions"]
        .as_array()
        .expect("id_collisions array");
    assert_eq!(collisions.len(), 1, "{json}");
    assert_eq!(collisions[0]["id"], "token-expiration-manager-ops");
    let kept = collisions[0]["indexed"].as_str().expect("indexed path");
    let dropped = collisions[0]["not_indexed"]
        .as_str()
        .expect("not_indexed path");
    assert!(
        kept.ends_with("/token-expiration-manager-ops/SKILL.md"),
        "{kept}"
    );
    assert!(
        dropped.ends_with("/token-manager-ops/SKILL.md"),
        "{dropped}"
    );
    let show = fixture.run_ms(&["--robot", "show", "--full", "token-expiration-manager-ops"]);
    fixture.assert_success(&show, "read the indexed package");
    assert!(show.stdout.contains("Firstpackage"));

    let scoped = fixture.run_ms(&["--robot", "index", "./skills/token-manager-ops"]);
    fixture.assert_success(&scoped, "scoped index of the package that was not indexed");
    let json = scoped.json();
    let collisions = json["id_collisions"]
        .as_array()
        .expect("id_collisions array");
    assert_eq!(collisions.len(), 1, "{json}");
    assert_eq!(collisions[0]["id"], "token-expiration-manager-ops");
    let kept = collisions[0]["indexed"].as_str().expect("indexed path");
    let dropped = collisions[0]["not_indexed"]
        .as_str()
        .expect("not_indexed path");
    assert!(
        kept.ends_with("/token-expiration-manager-ops/SKILL.md"),
        "{kept}"
    );
    assert!(
        dropped.ends_with("/token-manager-ops/SKILL.md"),
        "{dropped}"
    );

    fixture.create_skill(
        "token-manager-ops",
        "# Token Manager Ops\n\n## Instructions\n\nSecondpackage.\n",
    )?;
    let distinct = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&distinct, "index packages with distinct IDs");
    let json = distinct.json();
    assert_eq!(json["status"], "ok", "{json}");
    assert_eq!(json["indexed"], 2, "{json}");
    assert_eq!(json["id_collisions"], serde_json::json!([]), "{json}");
    Ok(())
}
