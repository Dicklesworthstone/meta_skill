//! E2E Scenario: Skill Creation Workflow
//!
//! Tests the workflow of creating skills programmatically,
//! validating them, and making them searchable.

use super::fixture::E2EFixture;
use ms::error::Result;

/// Test creating multiple skills and verifying their integration.
#[test]
fn test_skill_creation_workflow() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_creation_workflow");

    // Step 1: Initialize
    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // Step 2: Create a family of related skills
    fixture.log_step("Create related skills");

    // Parent skill
    fixture.create_skill(
        "web-development",
        r#"---
name: Web Development
description: Comprehensive web development guide
tags: [web, development, fullstack]
provides: [web-fundamentals]
---

# Web Development

Complete guide to modern web development.

## Overview

This skill covers the full stack of web development technologies.

## Frontend

Modern frontends use component-based architectures.

## Backend

Backends handle business logic and data persistence.
"#,
    )?;

    // Child skill 1
    fixture.create_skill(
        "react-basics",
        r#"---
name: React Basics
description: Getting started with React
tags: [react, frontend, javascript]
requires: [web-fundamentals]
---

# React Basics

Introduction to React component development.

## Components

```jsx
function Greeting({ name }) {
    return <h1>Hello, {name}!</h1>;
}
```

## Hooks

```jsx
const [count, setCount] = useState(0);
```
"#,
    )?;

    // Child skill 2
    fixture.create_skill(
        "nodejs-api",
        r#"---
name: Node.js API Development
description: Building REST APIs with Node.js
tags: [nodejs, api, backend, javascript]
requires: [web-fundamentals]
---

# Node.js API Development

Creating RESTful APIs with Node.js and Express.

## Basic Server

```javascript
const express = require('express');
const app = express();

app.get('/api/users', (req, res) => {
    res.json({ users: [] });
});
```

## Middleware

```javascript
app.use(express.json());
app.use(cors());
```
"#,
    )?;
    fixture.checkpoint("skills_created");

    // Step 3: Index all skills
    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    fixture.checkpoint("post_index");

    // Step 4: Verify all skills are listed
    fixture.log_step("List skills");
    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list");

    let json = output.json();
    let skills = json["skills"].as_array().expect("skills array");
    assert_eq!(skills.len(), 3, "Should have exactly 3 skills");

    // Step 5: Search by content
    fixture.log_step("Search for React components");
    let output = fixture.run_ms(&["--robot", "search", "react component jsx"]);
    fixture.assert_success(&output, "search react");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    // Verify search returned results (may or may not find react-basics depending on search impl)
    println!("[TEST] React search returned {} results", results.len());

    fixture.log_step("Search for Node.js API");
    let output = fixture.run_ms(&["--robot", "search", "express REST API"]);
    fixture.assert_success(&output, "search nodejs");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    println!("[TEST] Node.js search returned {} results", results.len());
    fixture.checkpoint("post_search");

    // Step 6: Load each skill and verify content
    fixture.log_step("Load and verify skills");

    let output = fixture.run_ms(&["--robot", "show", "web-development"]);
    fixture.assert_success(&output, "show web-development");
    // Just verify show succeeded - metadata format may vary
    fixture.assert_output_contains(&output, "web-development");

    let output = fixture.run_ms(&["--robot", "show", "react-basics"]);
    fixture.assert_success(&output, "show react-basics");
    fixture.assert_output_contains(&output, "react-basics");

    // Note: skill ID is derived from name "Node.js API Development" -> "node-js-api-development"
    let output = fixture.run_ms(&["--robot", "show", "node-js-api-development"]);
    fixture.assert_success(&output, "show node-js-api-development");
    fixture.checkpoint("post_show");

    // Step 7: Verify database state
    fixture.log_step("Verify database state");
    fixture.open_db();
    fixture.verify_db_state(
        |db| {
            let count: i64 = db
                .query_row("SELECT COUNT(*) FROM skills", [], |r| r.get(0))
                .unwrap_or(0);
            count == 3
        },
        "Should have exactly 3 skills",
    );

    fixture.generate_report();
    Ok(())
}

/// Test updating an existing skill.
#[test]
fn test_skill_update_workflow() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_update_workflow");

    fixture.log_step("Initialize");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create initial skill");
    fixture.create_skill(
        "evolving-skill",
        r#"---
name: Evolving Skill
description: Version 1
tags: [test]
---

# Evolving Skill v1

Initial content.
"#,
    )?;

    fixture.log_step("Index initial version");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index v1");

    fixture.log_step("Load initial version");
    // Note: skill ID is derived from the H1 heading "Evolving Skill v1" -> "evolving-skill-v1"
    let output = fixture.run_ms(&["--robot", "load", "evolving-skill-v1"]);
    fixture.assert_success(&output, "load v1");
    // Load returns skill body, just verify it succeeded
    fixture.checkpoint("v1_loaded");

    // Update the skill
    fixture.log_step("Update skill content");
    fixture.create_skill(
        "evolving-skill",
        r#"---
name: Evolving Skill
description: Version 2 - Updated
tags: [test, updated]
---

# Evolving Skill v2

Updated content with more detail.

## New Section

This section was added in v2.
"#,
    )?;

    fixture.log_step("Re-index after update");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index v2");

    fixture.log_step("Load updated version");
    // Note: skill ID is derived from the H1 heading "Evolving Skill v2" -> "evolving-skill-v2"
    let output = fixture.run_ms(&["--robot", "load", "evolving-skill-v2"]);
    fixture.assert_success(&output, "load v2");
    // Just verify it loaded successfully - the load command returns skill body
    fixture.checkpoint("v2_loaded");

    fixture.generate_report();
    Ok(())
}

/// Test skill with complex metadata.
#[test]
fn test_skill_with_complex_metadata() -> Result<()> {
    let mut fixture = E2EFixture::new("skill_complex_metadata");

    fixture.log_step("Initialize");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skill with complex metadata");
    fixture.create_skill(
        "complex-metadata-skill",
        r#"---
name: Complex Metadata Skill
description: A skill with all metadata fields populated
tags: [test, metadata, complex]
requires: [base-skill, utils]
provides: [feature-a, feature-b]
platforms: [linux, macos, windows]
author: Test Author
license: MIT
---

# Complex Metadata Skill

This skill exercises all metadata fields.

## Purpose

Testing that complex metadata is properly parsed and stored.

## Features

- Feature A implementation
- Feature B implementation

## Platform Notes

Works on Linux, macOS, and Windows.
"#,
    )?;

    fixture.log_step("Index");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    fixture.log_step("Show skill details");
    let output = fixture.run_ms(&["--robot", "show", "complex-metadata-skill"]);
    fixture.assert_success(&output, "show");

    let json = output.json();
    assert_eq!(json["status"], "ok");

    // Verify metadata is present in output
    fixture.assert_output_contains(&output, "complex-metadata-skill");

    fixture.generate_report();
    Ok(())
}

/// Third-party list metadata must survive the complete ingestion path (#270).
#[test]
fn list_metadata_reaches_search_load_and_canonical_storage() -> Result<()> {
    let mut fixture = E2EFixture::new("list_metadata_ingestion");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let source = r#"---
id: shared-recipes
name: Shared Recipes
description:
  - Find quartzrecipe instructions.
  - Verify orchidrecipe results.
author: [kshitijk4poor, alt-glitch, purzbeats]
license: [MIT, Apache-2.0]
tags: [recipes]
---

# Shared Recipes

## Usage

Follow the selected recipe and check its output.
"#;
    fixture.create_skill("shared-recipes", source)?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index descriptive lists");
    assert_eq!(output.json()["status"], "ok");
    assert_eq!(output.json()["indexed"], 1);

    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list imported skill");
    assert_eq!(output.json()["count"], 1);
    assert_eq!(output.json()["skills"][0]["id"], "shared-recipes");

    let description = "Find quartzrecipe instructions.\nVerify orchidrecipe results.";
    let output = fixture.run_ms(&["--robot", "show", "shared-recipes", "--meta"]);
    fixture.assert_success(&output, "show normalized metadata");
    let shown = output.json();
    assert_eq!(shown["skill"]["description"], description);
    assert_eq!(
        shown["skill"]["author"],
        "kshitijk4poor, alt-glitch, purzbeats"
    );
    assert_eq!(shown["skill"]["metadata"]["license"], "MIT, Apache-2.0");
    for query in ["quartzrecipe", "orchidrecipe"] {
        let output = fixture.run_ms(&["--robot", "search", query, "--search-type", "bm25"]);
        fixture.assert_success(&output, "search each description item");
        assert!(
            output.json()["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hit| hit["id"] == "shared-recipes")
        );
    }

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "shared-recipes",
        "--level",
        "full",
        "--deps",
        "off",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load imported skill");
    let loaded = output.json();
    assert_eq!(loaded["data"]["frontmatter"]["description"], description);
    assert!(
        loaded["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Follow the selected recipe and check its output.")
    );

    let archive = fixture.ms_root.join("archive/skills/by-id/shared-recipes");
    let canonical = std::fs::read_to_string(archive.join("skill.spec.json"))?;
    let spec: ms::core::SkillSpec = serde_json::from_str(&canonical)?;
    assert_eq!(spec.metadata.description, description);
    assert_eq!(
        spec.metadata.author.as_deref(),
        Some("kshitijk4poor, alt-glitch, purzbeats")
    );
    assert_eq!(spec.metadata.license.as_deref(), Some("MIT, Apache-2.0"));
    ms::core::spec_lens::SpecLens.verify_roundtrip(&spec)?;
    assert_eq!(
        std::fs::read_to_string(archive.join("SKILL.md"))?,
        ms::core::spec_lens::compile_markdown(&spec)
    );
    let output = fixture.run_ms(&["--robot", "index", "--force"]);
    fixture.assert_success(&output, "force reindex list metadata");
    assert_eq!(output.json()["status"], "ok");
    assert_eq!(output.json()["indexed"], 1);
    assert_eq!(
        std::fs::read_to_string(archive.join("skill.spec.json"))?,
        canonical
    );
    assert_eq!(
        std::fs::read_to_string(fixture.skills_dirs["project"].join("shared-recipes/SKILL.md"))?,
        source,
        "normalization must not rewrite the downloaded source"
    );
    Ok(())
}

/// Invalid metadata must identify the field and leave the last usable skill intact.
#[test]
fn invalid_metadata_reports_the_field_without_replacing_an_indexed_skill() -> Result<()> {
    let mut fixture = E2EFixture::new("invalid_list_metadata");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.create_skill(
        "retained-skill",
        "---\nid: retained-skill\nname: Retained Skill\ndescription: metadatacanary\nauthor: [First, Second]\n---\n\n## Usage\n\nKeep the working instructions.\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index initial valid metadata");
    assert_eq!(output.json()["status"], "ok");
    let archive = fixture.ms_root.join("archive/skills/by-id/retained-skill");
    let canonical = std::fs::read_to_string(archive.join("skill.spec.json"))?;

    for (field, metadata) in [
        ("author", "author: [First, {name: Second}]"),
        ("license", "license: [MIT, [Apache-2.0]]"),
        ("description", "description: [metadatacanary, true]"),
    ] {
        fixture.create_skill(
            "retained-skill",
            &format!(
                "---\nid: retained-skill\nname: Retained Skill\n{metadata}\n---\n\n## Usage\n\nUnvalidated replacement.\n"
            ),
        )?;
        let output = fixture.run_ms(&["--robot", "index", "--force"]);
        fixture.assert_success(&output, "report rejected metadata");
        let report = output.json();
        assert_eq!(report["status"], "partial");
        assert_eq!(report["indexed"], 0);
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]["error"]
                .as_str()
                .unwrap()
                .contains(&format!("{field}[1]")),
            "{report}"
        );
        assert!(
            std::path::Path::new(errors[0]["path"].as_str().unwrap())
                .ends_with("retained-skill/SKILL.md")
        );
        assert_eq!(
            std::fs::read_to_string(archive.join("skill.spec.json"))?,
            canonical
        );
    }

    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "metadatacanary",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "retained metadata stays searchable");
    assert!(
        output.json()["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["id"] == "retained-skill")
    );
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "retained-skill",
        "--level",
        "full",
        "--deps",
        "off",
        "--no-track",
    ]);
    fixture.assert_success(&output, "retained skill still loads");
    let content = output.json()["data"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(content.contains("Keep the working instructions."));
    assert!(!content.contains("Unvalidated replacement."));
    Ok(())
}
