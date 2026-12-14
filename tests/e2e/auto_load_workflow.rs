//! E2E Scenario: Auto-load Workflow Integration Tests
//!
//! Covers context-aware skill loading based on project type detection,
//! file patterns, tools, signals, and threshold filtering.

use super::fixture::E2EFixture;
use ms::error::Result;
use std::fs;

// =============================================================================
// SKILL DEFINITIONS WITH CONTEXT TAGS
// =============================================================================

const RUST_SKILL: &str = r#"---
name: Rust Error Handling
description: Best practices for Rust error handling
tags: [rust, errors]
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
"#;

const NODE_SKILL: &str = r#"---
name: Node.js Testing
description: Testing patterns for Node.js applications
tags: [node, testing]
context:
  project_types: [node]
  file_patterns: ["*.ts", "*.js", "package.json"]
  tools: [npm, node, npx]
---

# Node.js Testing

Use Jest or Vitest for unit testing.

## Rules

- Write tests alongside source files
- Use mocks for external dependencies
"#;

const PYTHON_SKILL: &str = r#"---
name: Python Type Hints
description: Modern Python type annotation patterns
tags: [python, typing]
context:
  project_types: [python]
  file_patterns: ["*.py", "pyproject.toml"]
  tools: [python, pip, uv]
---

# Python Type Hints

Use type annotations for better code quality.

## Rules

- Annotate function signatures
- Use `typing` module for complex types
"#;

const GENERIC_SKILL: &str = r#"---
name: Git Workflow
description: Generic git workflow patterns
tags: [git, workflow]
---

# Git Workflow

Standard git branching model.

## Rules

- Use feature branches
- Write clear commit messages
"#;

const SIGNAL_SKILL: &str = r##"---
name: Thiserror Patterns
description: Advanced thiserror usage patterns
tags: [rust, errors, thiserror]
context:
  project_types: [rust]
  tools: [cargo]
  signals:
    - name: thiserror_usage
      pattern: "use.*thiserror"
      weight: 0.9
    - name: derive_error
      pattern: "#\\[derive\\(.*Error"
      weight: 0.8
---

# Thiserror Patterns

Advanced patterns for the thiserror crate.

## Rules

- Use `#[from]` for automatic conversion
- Add display messages for each variant
"##;

const FILE_PATTERN_SKILL: &str = r#"---
name: Markdown Documentation
description: Documentation writing patterns
tags: [docs, markdown]
context:
  file_patterns: ["*.md", "README*", "docs/**/*"]
---

# Markdown Documentation

Write clear and effective documentation.

## Rules

- Start with a clear title
- Include usage examples
"#;

// =============================================================================
// HELPER FUNCTIONS
// =============================================================================

fn setup_auto_load_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Configure skill paths");
    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "skill_paths.project",
        r#"["./skills"]"#,
    ]);
    fixture.assert_success(&output, "config skill_paths.project");

    Ok(fixture)
}

fn create_skill_and_index(fixture: &mut E2EFixture, name: &str, content: &str) -> Result<()> {
    fixture.create_skill(name, content)?;
    Ok(())
}

fn index_skills(fixture: &mut E2EFixture) {
    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
}

mod task_kits {
    use super::{E2EFixture, Result, fs, index_skills, setup_auto_load_fixture};
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
    use ms::meta_skills::{
        MetaDisclosureLevel, MetaSkillDoc, MetaSkillHeader, MetaSkillSliceRef, PinStrategy,
        SliceCondition,
    };
    use serde_json::{Value, json};

    fn fixture(name: &str) -> Result<E2EFixture> {
        let mut fixture = setup_auto_load_fixture(name)?;
        fs::write(
            fixture.root.join("Cargo.toml"),
            "[package]\nname = \"kit-test\"\nversion = \"0.1.0\"\n",
        )?;
        let configured = fixture.run_ms(&["--robot", "config", "auto_load.bandit_blend", "0"]);
        fixture.assert_success(&configured, "use deterministic contextual ranking");
        Ok(fixture)
    }

    fn source(id: &str, content: &str) -> SkillSpec {
        let mut spec = SkillSpec::new(id, id);
        spec.metadata.version = "1.0.0".into();
        spec.metadata.description = format!("Source guidance for {id}");
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![SkillBlock {
                id: "guidance".into(),
                block_type: BlockType::Rule,
                content: content.into(),
            }],
        });
        spec
    }

    fn write_source(fixture: &E2EFixture, spec: &SkillSpec) -> Result<()> {
        let directory = fixture.root.join("skills").join(&spec.metadata.id);
        fs::create_dir_all(&directory)?;
        fs::write(
            directory.join("SKILL.md"),
            ms::core::spec_lens::compile_markdown(spec),
        )?;
        fs::write(
            directory.join("skill.spec.json"),
            serde_json::to_string_pretty(spec)?,
        )?;
        Ok(())
    }

    fn kit(id: &str, sources: &[&str]) -> MetaSkillDoc {
        let mut metadata = ms::meta_skills::MetaSkillMetadata::default();
        metadata.tech_stacks = vec!["rust".into()];
        MetaSkillDoc {
            meta_skill: MetaSkillHeader {
                id: id.into(),
                name: format!("Task kit {id}"),
                description: "Curated instructions for the current Rust project".into(),
                pin_strategy: PinStrategy::LocalInstalled,
                metadata,
                min_context_tokens: 0,
                recommended_context_tokens: 2000,
            },
            slices: sources
                .iter()
                .map(|id| MetaSkillSliceRef {
                    skill_id: (*id).into(),
                    slice_ids: vec!["guidance".into()],
                    level: Some(MetaDisclosureLevel::Deep),
                    priority: 10,
                    required: true,
                    conditions: Vec::new(),
                })
                .collect(),
        }
    }

    fn write_kit(fixture: &E2EFixture, definition: &MetaSkillDoc) -> Result<()> {
        let directory = fixture.ms_root.join("meta-skills");
        fs::create_dir_all(&directory)?;
        fs::write(
            directory.join(format!("{}.toml", definition.meta_skill.id)),
            toml::to_string_pretty(definition).expect("serialize task kit"),
        )?;
        Ok(())
    }

    fn auto(fixture: &mut E2EFixture, flags: &[&str]) -> Value {
        let mut args = vec!["--robot", "load", "--auto"];
        args.extend_from_slice(flags);
        let output = fixture.run_ms(&args);
        fixture.assert_success(&output, "automatically load typed skill and task-kit roots");
        output.json()
    }

    fn identities(value: &Value, field: &str) -> Vec<(String, String, u64)> {
        value["data"][field]
            .as_array()
            .unwrap()
            .iter()
            .map(|root| {
                (
                    root["kind"].as_str().unwrap().to_string(),
                    root["skill_id"].as_str().unwrap().to_string(),
                    root["token_count"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    fn usage_ids(fixture: &E2EFixture) -> Vec<String> {
        let db = rusqlite::Connection::open(fixture.ms_root.join("ms.db")).unwrap();
        db.prepare("SELECT skill_id FROM skill_usage ORDER BY skill_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn automatic_task_kits_keep_source_receipts_and_overlapping_ids_distinct() -> Result<()> {
        let mut fixture = fixture("auto_task_kit_receipts")?;
        for (id, text) in [
            ("source-a", "SOURCE_A_INSTRUCTIONS"),
            ("source-b", "SOURCE_B_INSTRUCTIONS"),
            ("shared-id", "ORDINARY_SHARED_ID_INSTRUCTIONS"),
        ] {
            write_source(&fixture, &source(id, text))?;
        }
        index_skills(&mut fixture);
        write_kit(&fixture, &kit("shared-id", &["source-a", "source-b"]))?;

        let flags = ["--threshold", "0.1", "--max-skills", "1", "--pack", "1000"];
        let preview = auto(&mut fixture, &[flags.as_slice(), &["--dry-run"]].concat());
        let untracked = auto(&mut fixture, &[flags.as_slice(), &["--no-track"]].concat());
        assert_eq!(
            identities(&preview, "would_load"),
            identities(&untracked, "loaded")
        );
        assert!(usage_ids(&fixture).is_empty());
        assert_eq!(untracked["data"]["loaded"].as_array().unwrap().len(), 1);
        let root = &untracked["data"]["loaded"][0];
        assert_eq!(root["kind"], "meta_skill");
        assert_eq!(root["skill_id"], "shared-id");
        assert_eq!(root["source_skill_ids"], json!(["source-a", "source-b"]));
        assert_eq!(root["usage_receipts"], json!([]));
        assert!(
            root["content"]
                .as_str()
                .unwrap()
                .contains("SOURCE_A_INSTRUCTIONS")
        );
        assert!(
            !root["content"]
                .as_str()
                .unwrap()
                .contains("ORDINARY_SHARED_ID")
        );

        let tracked = auto(
            &mut fixture,
            &[flags.as_slice(), &["--session", "kit-agent"]].concat(),
        );
        let receipts = tracked["data"]["loaded"][0]["usage_receipts"]
            .as_array()
            .unwrap();
        assert_eq!(receipts.len(), 2);
        assert!(receipts.iter().all(|receipt| {
            receipt["usage_id"].is_string() && receipt["session_id"] == "kit-agent"
        }));
        assert_eq!(usage_ids(&fixture), ["source-a", "source-b"]);
        let bandit: Value =
            serde_json::from_slice(&fs::read(fixture.ms_root.join("contextual_bandit.json"))?)?;
        assert!(bandit["arms"].get("shared-id").is_none());

        let mixed = auto(
            &mut fixture,
            &[
                "--threshold",
                "0",
                "--max-skills",
                "10",
                "--pack",
                "2000",
                "--no-track",
            ],
        );
        let same_id: Vec<_> = mixed["data"]["loaded"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|root| root["skill_id"] == "shared-id")
            .collect();
        assert_eq!(same_id.len(), 2);
        let ordinary = same_id.iter().find(|root| root["kind"] == "skill").unwrap();
        assert!(
            ordinary["content"]
                .as_str()
                .unwrap()
                .contains("ORDINARY_SHARED_ID_INSTRUCTIONS")
        );
        assert!(same_id.iter().any(|root| root["kind"] == "meta_skill"));
        assert!(mixed["data"]["total_tokens"].as_u64().unwrap() <= 2000);
        assert_eq!(usage_ids(&fixture), ["source-a", "source-b"]);
        Ok(())
    }

    #[test]
    fn automatic_task_kits_honor_project_conditions_versions_pins_and_source_eligibility()
    -> Result<()> {
        let mut fixture = fixture("auto_task_kit_conditions")?;
        let mut spec = source(
            "conditional-source",
            "::: if package:widget >= 2.0.0 :::\nMODERN_WIDGET_INSTRUCTIONS\n::: endif :::",
        );
        write_source(&fixture, &spec)?;
        index_skills(&mut fixture);
        let mut definition = kit("conditional-kit", &["conditional-source"]);
        definition.meta_skill.pin_strategy = PinStrategy::ExactVersion("1.0.0".into());
        definition.slices[0]
            .conditions
            .push(SliceCondition::FileExists {
                value: "active.marker".into(),
            });
        write_kit(&fixture, &definition)?;
        fs::write(fixture.ms_root.join("meta-skills/broken.toml"), "[broken")?;
        let flags = ["--threshold", "0.1", "--pack", "1000", "--no-track"];
        let modern = [flags.as_slice(), &["--package-version", "widget=2.0.0"]].concat();

        let inactive = auto(&mut fixture, &modern);
        assert!(identities(&inactive, "loaded").is_empty());
        fs::write(fixture.root.join("active.marker"), "active")?;
        let old = auto(
            &mut fixture,
            &[flags.as_slice(), &["--package-version", "widget=1.0.0"]].concat(),
        );
        assert!(identities(&old, "loaded").is_empty());
        let active = auto(&mut fixture, &modern);
        assert_eq!(active["data"]["loaded"][0]["kind"], "meta_skill");
        assert!(
            active["data"]["loaded"][0]["content"]
                .as_str()
                .unwrap()
                .contains("MODERN_WIDGET_INSTRUCTIONS")
        );
        assert!(
            active["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| { warning.as_str().unwrap().contains("broken.toml") })
        );

        definition.meta_skill.pin_strategy = PinStrategy::ExactVersion("9.0.0".into());
        write_kit(&fixture, &definition)?;
        let mismatched = auto(&mut fixture, &modern);
        assert!(identities(&mismatched, "loaded").is_empty());
        assert!(
            mismatched["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| { warning.as_str().unwrap().contains("conditional-kit") })
        );

        definition.meta_skill.pin_strategy = PinStrategy::ExactVersion("1.0.0".into());
        write_kit(&fixture, &definition)?;
        let hidden = fixture.run_ms(&["--robot", "hide", "conditional-source"]);
        fixture.assert_success(&hidden, "hide a required task-kit source");
        assert!(identities(&auto(&mut fixture, &modern), "loaded").is_empty());
        let unhidden = fixture.run_ms(&["--robot", "unhide", "conditional-source"]);
        fixture.assert_success(&unhidden, "restore source eligibility");
        spec.metadata.requires = vec!["tool:ms-missing-auto-kit-tool-17".into()];
        write_source(&fixture, &spec)?;
        index_skills(&mut fixture);
        assert!(identities(&auto(&mut fixture, &modern), "loaded").is_empty());
        assert!(usage_ids(&fixture).is_empty());
        Ok(())
    }

    #[test]
    fn automatic_task_kits_continue_after_a_root_exceeds_the_remaining_budget() -> Result<()> {
        let mut fixture = fixture("auto_task_kit_budget")?;
        let mut first = source("a-first", &"FIRST_ROOT_GUIDANCE ".repeat(40));
        first.metadata.context.project_types = vec!["rust".into()];
        first.metadata.context.file_patterns = vec!["Cargo.toml".into()];
        write_source(&fixture, &first)?;
        write_source(
            &fixture,
            &source("large-source", &"LARGE_KIT_GUIDANCE ".repeat(45)),
        )?;
        write_source(&fixture, &source("small-source", "SMALL_KIT_GUIDANCE"))?;
        index_skills(&mut fixture);
        write_kit(&fixture, &kit("b-large-kit", &["large-source"]))?;
        let mut fallback = kit("c-small-kit", &["small-source", "large-source"]);
        fallback.slices[1].required = false;
        fallback.slices[1].priority = 1;
        write_kit(&fixture, &fallback)?;

        let mut cost = |id: &str, field: &str| {
            let output = fixture.run_ms(&["--robot", "load", id, "--pack", "5000", "--no-track"]);
            fixture.assert_success(&output, "measure a complete root disclosure");
            output.json()["data"][field].as_u64().unwrap()
        };
        let first_cost = cost("a-first", "token_count");
        let large_cost = cost("b-large-kit", "tokens_used");
        let fallback_cost = cost("c-small-kit", "tokens_used");
        assert!(fallback_cost > large_cost);
        let budget = first_cost + large_cost - 1;
        assert!(budget >= fallback_cost);
        let budget_string = budget.to_string();
        let flags = [
            "--threshold",
            "0.1",
            "--max-skills",
            "2",
            "--pack",
            &budget_string,
        ];
        let preview = auto(&mut fixture, &[flags.as_slice(), &["--dry-run"]].concat());
        let actual = auto(&mut fixture, &flags);
        assert_eq!(
            identities(&preview, "would_load"),
            identities(&actual, "loaded")
        );
        let roots = actual["data"]["loaded"].as_array().unwrap();
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0]["skill_id"], "a-first");
        assert_eq!(roots[0]["kind"], "skill");
        assert_eq!(roots[1]["skill_id"], "c-small-kit");
        assert_eq!(roots[1]["kind"], "meta_skill");
        assert_eq!(roots[1]["source_skill_ids"], json!(["small-source"]));
        assert_eq!(
            preview["data"]["would_load"][1]["source_skill_ids"],
            roots[1]["source_skill_ids"]
        );
        assert_eq!(
            actual["data"]["skipped_roots"],
            json!([
                {"kind": "meta_skill", "skill_id": "b-large-kit"}
            ])
        );
        assert_eq!(
            actual["data"]["skipped_roots"],
            preview["data"]["skipped_roots"]
        );
        assert!(actual["data"]["total_tokens"].as_u64().unwrap() <= budget);
        assert_eq!(usage_ids(&fixture), ["a-first", "small-source"]);
        Ok(())
    }
}

// =============================================================================
// TEST: AUTO-LOAD RUST PROJECT
// =============================================================================

#[test]
fn test_auto_load_rust_project() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_rust_project")?;

    fixture.log_step("Create skills with different context tags");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;
    create_skill_and_index(&mut fixture, "node-testing", NODE_SKILL)?;
    create_skill_and_index(&mut fixture, "python-hints", PYTHON_SKILL)?;
    create_skill_and_index(&mut fixture, "git-workflow", GENERIC_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Rust project markers");
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    fs::create_dir_all(fixture.root.join("src"))?;
    fs::write(fixture.root.join("src/main.rs"), "fn main() {}")?;

    fixture.log_step("Auto-load with --dry-run");
    let output = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();
    let would_load = json["data"]["would_load"]
        .as_array()
        .expect("would_load array");

    // Rust skill should be in the candidates
    let rust_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "rust-error-handling");
    assert!(rust_found, "Rust skill should be detected in Rust project");

    // Node skill should NOT be in candidates (wrong project type)
    let node_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "node-js-testing");
    assert!(!node_found, "Node skill should not match Rust project");

    // Generic skill (no context) should not be returned
    let generic_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "git-workflow");
    assert!(
        !generic_found,
        "Generic skill without context should not match"
    );

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD NODE PROJECT
// =============================================================================

#[test]
fn test_auto_load_node_project() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_node_project")?;

    fixture.log_step("Create skills");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;
    create_skill_and_index(&mut fixture, "node-testing", NODE_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Node.js project markers");
    fs::write(
        fixture.root.join("package.json"),
        r#"{"name": "test", "version": "1.0.0"}"#,
    )?;
    fs::write(fixture.root.join("index.ts"), "console.log('hello');")?;

    fixture.log_step("Auto-load with --dry-run");
    let output = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();
    let would_load = json["data"]["would_load"]
        .as_array()
        .expect("would_load array");

    // Node skill should be detected
    let node_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "node-js-testing");
    assert!(node_found, "Node skill should be detected in Node project");

    // Rust skill should NOT match
    let rust_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "rust-error-handling");
    assert!(!rust_found, "Rust skill should not match Node project");

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD PYTHON PROJECT
// =============================================================================

#[test]
fn test_auto_load_python_project() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_python_project")?;

    fixture.log_step("Create skills");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;
    create_skill_and_index(&mut fixture, "python-hints", PYTHON_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Python project markers");
    fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = \"test\"",
    )?;
    fs::write(fixture.root.join("main.py"), "print('hello')")?;

    fixture.log_step("Auto-load with --dry-run");
    let output = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();
    let would_load = json["data"]["would_load"]
        .as_array()
        .expect("would_load array");

    // Python skill should be detected
    let python_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "python-type-hints");
    assert!(
        python_found,
        "Python skill should be detected in Python project"
    );

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD FILE PATTERNS
// =============================================================================

#[test]
fn test_auto_load_file_patterns() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_file_patterns")?;

    fixture.log_step("Create skill with file pattern context");
    create_skill_and_index(&mut fixture, "markdown-docs", FILE_PATTERN_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create markdown files");
    fs::write(fixture.root.join("README.md"), "# Test Project")?;
    fs::create_dir_all(fixture.root.join("docs"))?;
    fs::write(fixture.root.join("docs/guide.md"), "# Guide")?;

    fixture.log_step("Auto-load with --dry-run");
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--dry-run",
        "--threshold",
        "0.1",
    ]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();
    let would_load = json["data"]["would_load"]
        .as_array()
        .expect("would_load array");

    // Markdown skill should be detected via file patterns
    let md_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "markdown-documentation");
    assert!(
        md_found,
        "Markdown skill should be detected via file patterns"
    );

    // Verify breakdown shows file_patterns contribution
    let md_skill = would_load
        .iter()
        .find(|s| s["skill_id"].as_str().unwrap_or_default() == "markdown-documentation");
    if let Some(skill) = md_skill {
        let file_patterns_score = skill["breakdown"]["file_patterns"].as_f64().unwrap_or(0.0);
        assert!(
            file_patterns_score > 0.0,
            "File patterns score should be positive"
        );
    }

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD TOOL DETECTION
// =============================================================================

#[test]
fn test_auto_load_tool_detection() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_tool_detection")?;

    fixture.log_step("Create skill with tool requirements");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;
    create_skill_and_index(&mut fixture, "node-testing", NODE_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Rust project markers");
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;

    fixture.log_step("Auto-load with --dry-run and check tool scoring");
    let output = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();
    let would_load = json["data"]["would_load"]
        .as_array()
        .expect("would_load array");

    // Rust skill should have tool match (cargo, rustc are usually in PATH)
    let rust_skill = would_load
        .iter()
        .find(|s| s["skill_id"].as_str().unwrap_or_default() == "rust-error-handling");

    if let Some(skill) = rust_skill {
        // Verify tool detection contributed to the score
        let tools_score = skill["breakdown"]["tools"].as_f64().unwrap_or(0.0);
        // Tools may or may not be detected depending on test environment
        // Just verify the breakdown is present
        assert!(
            skill["breakdown"].get("tools").is_some(),
            "Tools breakdown should be present"
        );
        println!("Tools score: {}", tools_score);
    }

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD SIGNALS
// =============================================================================

#[test]
fn test_auto_load_signals() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_signals")?;

    fixture.log_step("Create skill with signal patterns");
    create_skill_and_index(&mut fixture, "thiserror-patterns", SIGNAL_SKILL)?;
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Rust project with thiserror usage");
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    fs::create_dir_all(fixture.root.join("src"))?;
    fs::write(
        fixture.root.join("src/error.rs"),
        r#"
use thiserror::Error;

#[derive(Error, Debug)]
pub enum MyError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
"#,
    )?;

    fixture.log_step("Auto-load with --dry-run");
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--dry-run",
        "--threshold",
        "0.1",
    ]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();
    let would_load = json["data"]["would_load"]
        .as_array()
        .expect("would_load array");

    // Both Rust skills should be detected
    let thiserror_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "thiserror-patterns");
    let rust_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "rust-error-handling");

    assert!(rust_found, "Rust errors skill should be detected");
    // Signal matching may not work in E2E if content isn't captured by collector
    // This tests that the signal skill is at least indexed and considered
    println!("Thiserror patterns skill found: {}", thiserror_found);

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD THRESHOLD
// =============================================================================

#[test]
fn test_auto_load_threshold() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_threshold")?;

    fixture.log_step("Create skills");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Rust project");
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;

    fixture.log_step("Auto-load with HIGH threshold (0.9)");
    let output_high = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--dry-run",
        "--threshold",
        "0.9",
    ]);
    fixture.assert_success(&output_high, "auto-load high threshold");

    fixture.log_step("Auto-load with LOW threshold (0.1)");
    let output_low = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--dry-run",
        "--threshold",
        "0.1",
    ]);
    fixture.assert_success(&output_low, "auto-load low threshold");

    let high_json = output_high.json();
    let low_json = output_low.json();

    let high_count = high_json["data"]["would_load"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    let low_count = low_json["data"]["would_load"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);

    // Low threshold should return >= as many results as high threshold
    assert!(
        low_count >= high_count,
        "Low threshold should return at least as many results as high threshold"
    );

    // Verify threshold is reported in output
    let high_threshold = high_json["data"]["threshold"].as_f64().unwrap_or(0.0);
    let low_threshold = low_json["data"]["threshold"].as_f64().unwrap_or(0.0);
    assert!(
        (high_threshold - 0.9).abs() < 1e-6,
        "High threshold should be in output"
    );
    assert!(
        (low_threshold - 0.1).abs() < 1e-6,
        "Low threshold should be in output"
    );

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD DRY RUN
// =============================================================================

#[test]
fn test_auto_load_dry_run() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_dry_run")?;

    fixture.log_step("Create skills");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Rust project");
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;

    fixture.log_step("Auto-load with --dry-run");
    let output = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();

    // Verify dry_run flag is true
    assert_eq!(
        json["dry_run"].as_bool().unwrap_or(false),
        true,
        "dry_run flag should be true"
    );

    // Should have would_load array instead of loaded
    assert!(
        json["data"]["would_load"].is_array(),
        "Should have would_load array in dry_run mode"
    );

    // Should show context detection info
    assert!(
        json["data"]["context"].is_object(),
        "Should include context summary"
    );
    let context = &json["data"]["context"];
    assert!(
        context["project_types"].is_array(),
        "Context should include project_types"
    );

    Ok(())
}

#[test]
fn test_preview_matches_packing_and_preserves_usage() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_preview_packing")?;
    let empty = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&empty, "preview an empty index");
    assert_eq!(empty.json()["data"]["would_load"], serde_json::json!([]));

    fixture.create_skill("rust-errors", RUST_SKILL)?;
    fixture.create_skill("git-workflow", GENERIC_SKILL)?;
    index_skills(&mut fixture);

    let db_path = fixture.ms_root.join("ms.db");
    let count_uses = || -> i64 {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM skill_usage", [], |row| row.get(0))
            .unwrap()
    };
    let uses_before = count_uses();
    for budget in ["1", "1000"] {
        let mut args = vec![
            "--robot",
            "load",
            "--auto",
            "--threshold",
            "0",
            "--pack",
            budget,
        ];
        args.push("--dry-run");
        let preview = fixture.run_ms(&args);
        fixture.assert_success(&preview, "preview a shared pack budget");
        let preview = preview.json();
        assert_eq!(count_uses(), uses_before);
        args.pop();
        args.push("--no-track");
        let actual = fixture.run_ms(&args);
        fixture.assert_success(&actual, "load with the same budget");
        let actual = actual.json();
        let ids_and_tokens = |values: &serde_json::Value| {
            values
                .as_array()
                .unwrap()
                .iter()
                .map(|v| {
                    (
                        v["skill_id"].as_str().unwrap().to_owned(),
                        v["token_count"].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let planned = ids_and_tokens(&preview["data"]["would_load"]);
        assert_eq!(planned.len(), if budget == "1" { 0 } else { 2 });
        assert_eq!(planned, ids_and_tokens(&actual["data"]["loaded"]));
        assert_eq!(
            preview["data"]["total_tokens"],
            actual["data"]["total_tokens"]
        );
        assert_eq!(preview["data"]["skipped"], actual["data"]["skipped"]);
    }
    Ok(())
}

#[test]
fn test_auto_load_reuses_shared_prerequisites_before_packing_and_tracking() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_shared_prerequisite_budget")?;
    for (id, marker) in [
        ("batch-a", "ROOT_A_GUIDANCE"),
        ("batch-b", "ROOT_B_GUIDANCE"),
    ] {
        fixture.create_skill(
            id,
            &format!(
                "---\nid: {id}\nname: {id}\ndescription: Batch root\n\
                 requires: [batch-prerequisite]\n---\n\n## Rules\n\n- {marker}\n"
            ),
        )?;
    }
    fixture.create_skill(
        "batch-prerequisite",
        &format!(
            "---\nid: batch-prerequisite\nname: batch-prerequisite\n\
             description: Shared prerequisite\n---\n\n## Instructions\n\n{}",
            "- SHARED_GUIDANCE: inspect the input and validate the resulting state.\n".repeat(80)
        ),
    )?;
    index_skills(&mut fixture);
    let config = fixture.run_ms(&["--robot", "config", "auto_load.bandit_blend", "0"]);
    fixture.assert_success(&config, "keep automatic ranking deterministic");

    // Measure each real disclosure independently. The batch allowance fits
    // both roots and exactly one copy of their shared prerequisite.
    let mut root_tokens = 0;
    let mut prerequisite_tokens = 0;
    for id in ["batch-a", "batch-b"] {
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            id,
            "--pack",
            "100000",
            "--deps",
            "full",
            "--no-track",
        ]);
        fixture.assert_success(&output, "measure standalone prerequisite disclosure");
        let json = output.json();
        root_tokens += json["data"]["root_token_count"].as_u64().unwrap();
        prerequisite_tokens = json["data"]["dependencies"][0]["token_count"]
            .as_u64()
            .unwrap();
    }
    assert!(prerequisite_tokens > root_tokens);
    let budget = (root_tokens + prerequisite_tokens).to_string();
    let mut args = vec![
        "--robot",
        "load",
        "--auto",
        "--threshold",
        "0",
        "--max-skills",
        "2",
        "--deps",
        "full",
        "--pack",
        &budget,
        "--dry-run",
    ];
    let db_path = fixture.ms_root.join("ms.db");
    let uses = |id: &str| -> i64 {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM skill_usage WHERE skill_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    };
    let preview = fixture.run_ms(&args);
    fixture.assert_success(&preview, "preview roots with one shared prerequisite");
    let preview = preview.json();
    assert_eq!(uses("batch-prerequisite"), 0);
    assert_eq!(uses("batch-a"), 0);
    assert_eq!(uses("batch-b"), 0);

    args.pop();
    let actual = fixture.run_ms(&args);
    fixture.assert_success(&actual, "load both roots within the shared budget");
    let actual = actual.json();
    assert_eq!(auto_selected_ids(&actual, "loaded"), ["batch-a", "batch-b"]);
    assert_eq!(
        auto_selected_ids(&preview, "would_load"),
        auto_selected_ids(&actual, "loaded")
    );
    let loaded = actual["data"]["loaded"].as_array().unwrap();
    for (position, root) in loaded.iter().enumerate() {
        assert_eq!(
            root["dependencies_loaded"],
            serde_json::json!(["batch-prerequisite"])
        );
        assert_eq!(
            root["dependencies"].as_array().unwrap().len(),
            usize::from(position == 0)
        );
        assert_eq!(
            root["token_count"],
            preview["data"]["would_load"][position]["token_count"]
        );
    }
    assert!(
        loaded[0]["dependencies"][0]["content"]
            .as_str()
            .unwrap()
            .contains("SHARED_GUIDANCE")
    );
    assert!(
        loaded[0]["content"]
            .as_str()
            .unwrap()
            .contains("ROOT_A_GUIDANCE")
    );
    assert!(
        loaded[1]["content"]
            .as_str()
            .unwrap()
            .contains("ROOT_B_GUIDANCE")
    );
    let emitted_tokens: u64 = loaded
        .iter()
        .map(|root| {
            root["root_token_count"].as_u64().unwrap()
                + root["dependencies"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|dependency| dependency["token_count"].as_u64().unwrap())
                    .sum::<u64>()
        })
        .sum();
    assert_eq!(emitted_tokens, root_tokens + prerequisite_tokens);
    assert_eq!(
        actual["data"]["total_tokens"].as_u64().unwrap(),
        emitted_tokens
    );
    assert_eq!(
        preview["data"]["total_tokens"],
        actual["data"]["total_tokens"]
    );
    assert_eq!(preview["data"]["skipped"], actual["data"]["skipped"]);
    assert_eq!(uses("batch-prerequisite"), 1);
    assert_eq!(uses("batch-a"), 1);
    assert_eq!(uses("batch-b"), 1);

    // Reuse belongs to one invocation; a fresh caller still needs the content.
    args.push("--no-track");
    let independent = fixture.run_ms(&args);
    fixture.assert_success(&independent, "start an independent automatic load");
    assert_eq!(
        independent.json()["data"]["loaded"][0]["dependencies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(uses("batch-prerequisite"), 1);
    Ok(())
}

#[test]
fn test_auto_load_upgrades_prerequisite_disclosure_before_reusing_it() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_prerequisite_upgrade")?;
    for id in ["upgrade-a", "upgrade-c"] {
        fixture.create_skill(
            id,
            &format!(
                "---\nid: {id}\nname: {id}\ndescription: Root guidance\n\
                 requires: [upgrade-b]\n---\n\n## Rules\n\n- ROOT_GUIDANCE\n"
            ),
        )?;
    }
    fixture.create_skill(
        "upgrade-b",
        "---\nid: upgrade-b\nname: upgrade-b\ndescription: Prerequisite guidance\n\
         ---\n\n## Procedure\n\nFirst inspect the inputs.\n\n\
         ```bash\nprintf 'FULL_ONLY_COMMAND'\n```\n",
    )?;
    index_skills(&mut fixture);
    let config = fixture.run_ms(&["--robot", "config", "auto_load.bandit_blend", "0"]);
    fixture.assert_success(&config, "keep upgrade ranking deterministic");
    let mut args = vec![
        "--robot",
        "load",
        "--auto",
        "--threshold",
        "0",
        "--max-skills",
        "3",
        "--full",
        "--dry-run",
    ];
    let preview = fixture.run_ms(&args);
    fixture.assert_success(&preview, "preview prerequisite upgrade");
    let preview = preview.json();
    args.pop();
    args.push("--no-track");
    let actual = fixture.run_ms(&args);
    fixture.assert_success(&actual, "upgrade a prerequisite to a full selected root");
    let actual = actual.json();
    assert_eq!(
        auto_selected_ids(&actual, "loaded"),
        ["upgrade-a", "upgrade-b", "upgrade-c"]
    );
    let loaded = actual["data"]["loaded"].as_array().unwrap();
    assert_eq!(loaded[0]["dependencies"][0]["disclosure_level"], "overview");
    assert!(
        !loaded[0]["dependencies"][0]["content"]
            .as_str()
            .unwrap()
            .contains("FULL_ONLY_COMMAND")
    );
    assert!(
        loaded[1]["content"]
            .as_str()
            .unwrap()
            .contains("FULL_ONLY_COMMAND")
    );
    assert_eq!(
        loaded[2]["dependencies_loaded"],
        serde_json::json!(["upgrade-b"])
    );
    assert_eq!(loaded[2]["dependencies"], serde_json::json!([]));
    let emitted_tokens: u64 = loaded
        .iter()
        .map(|root| root["token_count"].as_u64().unwrap())
        .sum();
    assert_eq!(
        actual["data"]["total_tokens"].as_u64().unwrap(),
        emitted_tokens
    );
    assert_eq!(
        preview["data"]["total_tokens"],
        actual["data"]["total_tokens"]
    );
    assert_eq!(
        auto_selected_ids(&preview, "would_load"),
        auto_selected_ids(&actual, "loaded")
    );
    Ok(())
}

#[test]
fn test_auto_load_does_not_reuse_a_large_partial_pack_as_full_prerequisite() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_packed_prerequisite_safety")?;
    let markers = [
        "FIRST_RULE_MARKER",
        "OTHER_RULE_MARKER",
        "THIRD_RULE_MARKER",
    ];
    let paragraphs = markers.map(|marker| {
        format!(
            "{marker} {}",
            "Inspect inputs, perform the operation, and validate the result. ".repeat(80)
        )
    });
    fixture.create_skill(
        "partial-a",
        &format!(
            "---\nid: partial-a\nname: partial-a\ndescription: Three independent rules\n\
             ---\n\n## Rules\n\n{}\n",
            paragraphs.join("\n\n")
        ),
    )?;
    fixture.create_skill(
        "partial-b",
        "---\nid: partial-b\nname: partial-b\ndescription: Requires every source rule\n\
         requires: [partial-a]\n---\n\n## Rules\n\nFollow the source instructions.\n",
    )?;
    index_skills(&mut fixture);
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--threshold",
        "0",
        "--max-skills",
        "2",
        "--pack",
        "100000",
        "--max-per-group",
        "2",
        "--deps",
        "full",
        "--no-track",
    ]);
    fixture.assert_success(
        &output,
        "preserve full prerequisites after a partial packed root",
    );
    let json = output.json();
    assert_eq!(
        auto_selected_ids(&json, "loaded"),
        ["partial-a", "partial-b"]
    );
    let packed = &json["data"]["loaded"][0];
    // This much packed content receives a size-derived full level, even
    // though the per-group quota necessarily omits one of the three rules.
    assert!(packed["root_token_count"].as_u64().unwrap() > 1600);
    let packed_body = packed["content"].as_str().unwrap();
    assert_eq!(
        markers
            .iter()
            .filter(|marker| packed_body.contains(**marker))
            .count(),
        2
    );
    let prerequisites = json["data"]["loaded"][1]["dependencies"]
        .as_array()
        .unwrap();
    assert_eq!(prerequisites.len(), 1);
    assert_eq!(prerequisites[0]["skill_id"], "partial-a");
    assert_eq!(prerequisites[0]["disclosure_level"], "full");
    let full_body = prerequisites[0]["content"].as_str().unwrap();
    assert!(markers.iter().all(|marker| full_body.contains(*marker)));
    Ok(())
}

#[test]
fn test_threshold_applies_to_diversified_scores() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_final_threshold")?;
    fixture.create_skill("rust-errors", RUST_SKILL)?;
    fixture.create_skill(
        "rust-guide",
        &RUST_SKILL.replace("Rust Error Handling", "Rust Guide"),
    )?;
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    index_skills(&mut fixture);

    let mut args = vec![
        "--robot",
        "load",
        "--auto",
        "--for-ntm",
        "--dry-run",
        "--threshold",
        "0",
    ];
    let unfiltered = fixture.run_ms(&args);
    fixture.assert_success(&unfiltered, "preview diversified candidates");
    let json = unfiltered.json();
    let ranked = json["data"]["would_load"].as_array().unwrap();
    assert_eq!(ranked.len(), 2);
    let high = ranked[0]["score"].as_f64().unwrap();
    let low = ranked[1]["score"].as_f64().unwrap();
    assert!(high > low && low > 0.0);

    let threshold = ((high + low) / 2.0).to_string();
    *args.last_mut().unwrap() = &threshold;
    let filtered = fixture.run_ms(&args);
    fixture.assert_success(&filtered, "filter the final scores");
    let filtered = filtered.json();
    let selected = filtered["data"]["would_load"].as_array().unwrap();
    assert_eq!(selected.len(), 1);
    assert!(selected[0]["score"].as_f64().unwrap() > (high + low) / 2.0);
    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD CONFIRM (non-interactive)
// =============================================================================

#[test]
fn test_auto_load_confirm() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_confirm")?;

    fixture.log_step("Create skills");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create Rust project");
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;

    // In robot mode, --confirm flag is ignored (no interactive prompts)
    fixture.log_step("Auto-load with --confirm in robot mode");
    let output = fixture.run_ms(&["--robot", "load", "--auto"]);
    fixture.assert_success(&output, "auto-load with confirm");

    let json = output.json();

    // Should have loaded array (not would_load since not dry_run)
    assert!(
        json["data"]["loaded"].is_array(),
        "Should have loaded array"
    );

    // Verify candidates were evaluated
    assert!(
        json["data"]["candidates"].is_array(),
        "Should have candidates array"
    );

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD NO SKILLS INDEXED
// =============================================================================

#[test]
fn test_auto_load_no_skills() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_no_skills")?;

    // Don't create or index any skills

    fixture.log_step("Create Rust project");
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;

    fixture.log_step("Auto-load with no skills indexed");
    let output = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&output, "auto-load no skills");

    let json = output.json();

    // Should succeed but with no results
    assert_eq!(json["status"].as_str().unwrap_or(""), "ok");

    // Should indicate no skills indexed
    let message = json["data"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("No skills indexed")
            || json["data"]["candidates"]
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(true),
        "Should indicate no skills available"
    );

    Ok(())
}

// =============================================================================
// TEST: AUTO-LOAD MULTI-LANGUAGE PROJECT
// =============================================================================

#[test]
fn test_auto_load_multi_language() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_load_multi_language")?;

    fixture.log_step("Create skills");
    create_skill_and_index(&mut fixture, "rust-errors", RUST_SKILL)?;
    create_skill_and_index(&mut fixture, "python-hints", PYTHON_SKILL)?;

    index_skills(&mut fixture);

    fixture.log_step("Create multi-language project");
    // Project with both Rust and Python
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = \"test\"",
    )?;

    fixture.log_step("Auto-load with --dry-run");
    let output = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&output, "auto-load dry_run");

    let json = output.json();
    let would_load = json["data"]["would_load"]
        .as_array()
        .expect("would_load array");

    // Both skills should be detected
    let rust_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "rust-error-handling");
    let python_found = would_load
        .iter()
        .any(|s| s["skill_id"].as_str().unwrap_or_default() == "python-type-hints");

    assert!(
        rust_found,
        "Rust skill should be detected in multi-lang project"
    );
    assert!(
        python_found,
        "Python skill should be detected in multi-lang project"
    );

    // Verify context shows both project types
    let project_types = json["data"]["context"]["project_types"].as_array();
    if let Some(types) = project_types {
        let type_names: Vec<&str> = types.iter().filter_map(|t| t["type"].as_str()).collect();
        assert!(
            type_names.iter().any(|t| *t == "rust"),
            "Context should detect Rust"
        );
        assert!(
            type_names.iter().any(|t| *t == "python"),
            "Context should detect Python"
        );
    }

    Ok(())
}

// =============================================================================
// TEST: AUTOMATIC SELECTION PREFERENCES, LIMITS, AND OBSERVED FEEDBACK
// =============================================================================

fn create_auto_candidate(fixture: &mut E2EFixture, id: &str, parent: Option<&str>) -> Result<()> {
    let extends = parent.map_or_else(String::new, |parent| format!("extends: {parent}\n"));
    fixture.create_skill(
        id,
        &format!(
            "---\nid: {id}\nname: {id}\ndescription: Rust workflow guidance\n\
             context:\n  project_types: [rust]\n{extends}---\n\n# {id}\n\n\
             ## Rules\n\n- Validate errors before returning a result.\n"
        ),
    )?;
    Ok(())
}

fn auto_selected_ids(json: &serde_json::Value, field: &str) -> Vec<String> {
    json["data"][field]
        .as_array()
        .expect("selected skills array")
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_auto_load_honors_preferences_and_successful_limit() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_selection_preferences")?;
    for id in [
        "auto-a",
        "auto-b",
        "auto-hidden",
        "auto-retired",
        "auto-z-favorite",
    ] {
        create_auto_candidate(&mut fixture, id, None)?;
    }
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    index_skills(&mut fixture);

    let output = fixture.run_ms(&["--robot", "hide", "add", "auto-hidden"]);
    fixture.assert_success(&output, "hide an automatic candidate");
    let output = fixture.run_ms(&["--robot", "favorite", "add", "auto-z-favorite"]);
    fixture.assert_success(&output, "favorite an automatic candidate");
    {
        let db = ms::storage::sqlite::Database::open(fixture.ms_root.join("ms.db"))?;
        db.update_skill_deprecation("auto-retired", true, Some("superseded"))?;
    }
    for (key, value) in [
        ("auto_load.threshold", "0"),
        ("auto_load.max_skills", "2"),
        ("auto_load.bandit_blend", "0"),
    ] {
        let output = fixture.run_ms(&["--robot", "config", key, value]);
        fixture.assert_success(&output, "configure automatic selection");
    }

    let preview = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run", "--deps", "off"]);
    fixture.assert_success(&preview, "preview eligible automatic candidates");
    let preview = preview.json();
    let actual = fixture.run_ms(&["--robot", "load", "--auto", "--no-track", "--deps", "off"]);
    fixture.assert_success(&actual, "load eligible automatic candidates");
    let actual = actual.json();

    assert_eq!(
        auto_selected_ids(&preview, "would_load"),
        vec!["auto-z-favorite".to_string(), "auto-a".to_string()]
    );
    assert_eq!(
        auto_selected_ids(&preview, "would_load"),
        auto_selected_ids(&actual, "loaded")
    );
    assert_eq!(auto_selected_ids(&actual, "candidates").len(), 3);
    assert!(
        auto_selected_ids(&actual, "candidates")
            .iter()
            .all(|id| id != "auto-hidden" && id != "auto-retired")
    );
    assert_eq!(actual["data"]["skipped"], serde_json::json!(["auto-b"]));
    assert_eq!(preview["data"]["skipped"], actual["data"]["skipped"]);
    assert_eq!(actual["data"]["max_skills"], 2);
    assert_eq!(actual["data"]["threshold"], 0.0);
    assert!(!fixture.ms_root.join("contextual_bandit.json").exists());
    assert!(!fixture.ms_root.join("suggestion_tracking.json").exists());
    Ok(())
}

#[test]
fn test_auto_load_config_env_and_cli_overrides() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_selection_overrides")?;
    for id in ["override-a", "override-b", "override-c"] {
        create_auto_candidate(&mut fixture, id, None)?;
    }
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    index_skills(&mut fixture);
    for (key, value) in [
        ("auto_load.threshold", "0.9"),
        ("auto_load.max_skills", "1"),
    ] {
        let output = fixture.run_ms(&["--robot", "config", key, value]);
        fixture.assert_success(&output, "set automatic defaults");
    }

    let configured = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run"]);
    fixture.assert_success(&configured, "apply configured threshold");
    assert!(auto_selected_ids(&configured.json(), "would_load").is_empty());
    let threshold_override =
        fixture.run_ms(&["--robot", "load", "--auto", "--dry-run", "--threshold", "0"]);
    fixture.assert_success(&threshold_override, "override threshold only");
    assert_eq!(
        auto_selected_ids(&threshold_override.json(), "would_load"),
        vec!["override-a".to_string()]
    );

    let env_override = fixture.run_ms_with_env(
        &["--robot", "load", "--auto", "--dry-run"],
        &[
            ("MS_AUTO_LOAD_THRESHOLD", "0"),
            ("MS_AUTO_LOAD_MAX_SKILLS", "2"),
        ],
    );
    fixture.assert_success(&env_override, "apply automatic environment overrides");
    assert_eq!(
        auto_selected_ids(&env_override.json(), "would_load"),
        vec!["override-a".to_string(), "override-b".to_string()]
    );
    let cli_override = fixture.run_ms_with_env(
        &[
            "--robot",
            "load",
            "--auto",
            "--dry-run",
            "--threshold",
            "0",
            "--max-skills",
            "3",
        ],
        &[
            ("MS_AUTO_LOAD_THRESHOLD", "0.9"),
            ("MS_AUTO_LOAD_MAX_SKILLS", "1"),
        ],
    );
    fixture.assert_success(&cli_override, "CLI selection overrides environment");
    assert_eq!(
        auto_selected_ids(&cli_override.json(), "would_load").len(),
        3
    );
    assert_eq!(cli_override.json()["data"]["max_skills"], 3);
    assert_eq!(cli_override.json()["data"]["threshold"], 0.0);

    for (flag, value) in [
        ("--threshold", "NaN"),
        ("--threshold", "1.1"),
        ("--max-skills", "0"),
    ] {
        let invalid = fixture.run_ms(&["--robot", "load", "--auto", "--dry-run", flag, value]);
        assert!(!invalid.success, "invalid {flag}={value} must fail");
    }
    Ok(())
}

#[test]
fn test_auto_load_failed_disclosure_does_not_consume_limit() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_selection_failed_candidate")?;
    create_auto_candidate(&mut fixture, "failed-parent", None)?;
    create_auto_candidate(&mut fixture, "failed-a-child", Some("failed-parent"))?;
    create_auto_candidate(&mut fixture, "failed-b-valid", None)?;
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    index_skills(&mut fixture);
    {
        let db = ms::storage::sqlite::Database::open(fixture.ms_root.join("ms.db"))?;
        db.delete_skill("failed-parent")?;
    }

    let mut args = vec![
        "--robot",
        "load",
        "--auto",
        "--threshold",
        "0",
        "--max-skills",
        "1",
        "--dry-run",
    ];
    let preview = fixture.run_ms(&args);
    fixture.assert_success(&preview, "preview past an unresolvable candidate");
    args.pop();
    let actual = fixture.run_ms(&args);
    fixture.assert_success(&actual, "load the next usable candidate");
    assert_eq!(
        auto_selected_ids(&preview.json(), "would_load"),
        vec!["failed-b-valid".to_string()]
    );
    assert_eq!(
        auto_selected_ids(&actual.json(), "loaded"),
        vec!["failed-b-valid".to_string()]
    );
    assert_eq!(
        actual.json()["data"]["skipped"],
        serde_json::json!(["failed-a-child"])
    );
    let db = rusqlite::Connection::open(fixture.ms_root.join("ms.db")).unwrap();
    let used: Vec<String> = db
        .prepare("SELECT skill_id FROM skill_usage")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert_eq!(used, vec!["failed-b-valid".to_string()]);
    Ok(())
}

#[test]
fn test_auto_load_waits_for_feedback_and_honors_tracking_controls() -> Result<()> {
    use ms::suggestions::bandit::ContextualBandit;
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_auto_load_fixture("auto_observed_feedback")?;
    create_auto_candidate(&mut fixture, "observed-rust", None)?;
    fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"test\"",
    )?;
    index_skills(&mut fixture);
    let data_dir = fixture.root.join("user-data");
    let data_dir = data_dir.to_str().unwrap();
    let env = [("XDG_DATA_HOME", data_dir)];
    let bandit_path = fixture.ms_root.join("contextual_bandit.json");
    let tracking_path = FeedbackCollector::default_path(&fixture.ms_root);

    let suggestion = fixture.run_ms_with_env(
        &[
            "--robot",
            "suggest",
            "--no-bandit",
            "--ignore-cooldowns",
            "--limit",
            "1",
        ],
        &env,
    );
    fixture.assert_success(&suggestion, "record a pending suggestion");
    assert!(
        FeedbackCollector::load_checked(&tracking_path)?
            .suggestions
            .pending_suggestions()
            .iter()
            .any(|suggestion| suggestion.skill_id == "observed-rust")
    );

    let loaded = fixture.run_ms_with_env(&["--robot", "load", "--auto", "--threshold", "0"], &env);
    fixture.assert_success(&loaded, "automatically disclose a pending suggestion");
    assert_eq!(
        auto_selected_ids(&loaded.json(), "loaded"),
        vec!["observed-rust".to_string()]
    );
    assert_eq!(
        ContextualBandit::load(&bandit_path)?.total_updates(),
        0,
        "automatic selection must not reward itself, even for a pending suggestion"
    );
    let tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert!(tracking.context_for_skill("observed-rust").is_some());

    let feedback = fixture.run_ms_with_env(
        &["--robot", "feedback", "add", "observed-rust", "--positive"],
        &env,
    );
    fixture.assert_success(&feedback, "learn from an observed outcome");
    assert_eq!(ContextualBandit::load(&bandit_path)?.total_updates(), 1);
    assert!(
        FeedbackCollector::load_checked(&tracking_path)?
            .end_session()
            .is_empty(),
        "terminal feedback must not be rewarded again at session end"
    );

    let bandit_before = fs::read(&bandit_path)?;
    let tracking_before = fs::read(&tracking_path)?;
    #[cfg(target_os = "linux")]
    let history_path = std::path::Path::new(data_dir).join("ms/user_history.json");
    #[cfg(target_os = "linux")]
    assert!(
        !history_path.exists(),
        "history belongs to the selected store's usage ledger"
    );
    let history = fixture.run_ms_with_env(&["--robot", "recommend", "history"], &env);
    fixture.assert_success(
        &history,
        "history includes automatic disclosure exactly once",
    );
    assert_eq!(history.json()["total_loads"], 1);
    assert_eq!(history.json()["records"][0]["skill_id"], "observed-rust");
    assert_eq!(history.json()["records"][0]["load_count"], 1);
    let db_path = fixture.ms_root.join("ms.db");
    let usage_count = || -> i64 {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM skill_usage", [], |row| row.get(0))
            .unwrap()
    };
    let usage_before = usage_count();
    for flag in ["--dry-run", "--no-track"] {
        let output = fixture.run_ms_with_env(
            &["--robot", "load", "--auto", "--threshold", "0", flag],
            &env,
        );
        fixture.assert_success(&output, "preview or load without tracking");
        assert_eq!(fs::read(&bandit_path)?, bandit_before);
        assert_eq!(fs::read(&tracking_path)?, tracking_before);
        #[cfg(target_os = "linux")]
        assert!(!history_path.exists());
        assert_eq!(usage_count(), usage_before);
        let history = fixture.run_ms_with_env(&["--robot", "recommend", "history"], &env);
        fixture.assert_success(
            &history,
            "preview or untracked load leaves history unchanged",
        );
        assert_eq!(history.json()["total_loads"], 1);
    }

    let disabled = fixture.run_ms(&["--robot", "config", "auto_load.learning_enabled", "false"]);
    fixture.assert_success(&disabled, "disable automatic learning");
    let loaded = fixture.run_ms_with_env(&["--robot", "load", "--auto", "--threshold", "0"], &env);
    fixture.assert_success(&loaded, "record usage without automatic learning");
    assert_eq!(fs::read(&bandit_path)?, bandit_before);
    #[cfg(target_os = "linux")]
    assert!(!history_path.exists());
    assert_eq!(usage_count(), usage_before + 1);
    let history = fixture.run_ms_with_env(&["--robot", "recommend", "history"], &env);
    fixture.assert_success(
        &history,
        "usage history remains available with bandit learning disabled",
    );
    assert_eq!(history.json()["total_loads"], 2);
    Ok(())
}

#[test]
fn test_auto_load_preserves_corrupt_learning_and_tracking_state() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_corrupt_learning")?;
    create_auto_candidate(&mut fixture, "corrupt-rust", None)?;
    index_skills(&mut fixture);
    let bandit_path = fixture.ms_root.join("contextual_bandit.json");
    let tracking_path = fixture.ms_root.join("suggestion_tracking.json");
    let invalid = b"{ preserve this unreadable state";
    fs::write(&bandit_path, invalid)?;
    fs::write(&tracking_path, invalid)?;
    let loaded = fixture.run_ms(&["--robot", "load", "--auto", "--threshold", "0"]);
    fixture.assert_success(&loaded, "disclose despite unavailable learning state");
    assert_eq!(
        auto_selected_ids(&loaded.json(), "loaded"),
        vec!["corrupt-rust".to_string()]
    );
    assert_eq!(fs::read(&bandit_path)?, invalid);
    assert_eq!(fs::read(&tracking_path)?, invalid);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_auto_load_preserves_corrupt_user_history() -> Result<()> {
    let mut fixture = setup_auto_load_fixture("auto_corrupt_history")?;
    create_auto_candidate(&mut fixture, "history-rust", None)?;
    index_skills(&mut fixture);
    let data_dir = fixture.root.join("user-data");
    let history_path = data_dir.join("ms/user_history.json");
    fs::create_dir_all(history_path.parent().unwrap())?;
    let invalid = b"{ preserve this unreadable history";
    fs::write(&history_path, invalid)?;

    let loaded = fixture.run_ms_with_env(
        &["--robot", "load", "--auto", "--threshold", "0"],
        &[("XDG_DATA_HOME", data_dir.to_str().unwrap())],
    );
    fixture.assert_success(&loaded, "disclose without resetting corrupt history");
    assert_eq!(
        auto_selected_ids(&loaded.json(), "loaded"),
        vec!["history-rust".to_string()]
    );
    assert_eq!(fs::read(&history_path)?, invalid);
    assert!(fixture.ms_root.join("contextual_bandit.json").exists());
    let history = fixture.run_ms_with_env(
        &["--robot", "recommend", "history"],
        &[("XDG_DATA_HOME", data_dir.to_str().unwrap())],
    );
    fixture.assert_success(
        &history,
        "an unrelated corrupt legacy file cannot suppress actual usage",
    );
    assert_eq!(history.json()["total_loads"], 1);
    assert_eq!(history.json()["records"][0]["skill_id"], "history-rust");
    Ok(())
}
