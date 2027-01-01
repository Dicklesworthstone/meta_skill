//! E2E Scenario: Load Workflow Integration Tests
//!
//! Comprehensive tests for the `ms load` command covering:
//! - Loading a skill by ID after indexing
//! - Loading with different disclosure levels
//! - Loading a non-existent skill
//! - Loading with --full and --complete flags
//! - Loading with token budget (--pack)
//! - Robot/JSON output format verification
//! - Which programs a skill's tool checks can run

use super::fixture::E2EFixture;
use ms::error::Result;

/// A skill can name a tool in a block condition, in `requires` or in `context.tools`, and
/// skills reach a machine through imports, bundles and remotes. These run the real binary
/// against an executable that records every run, so "nothing ran" is observed, not assumed.
#[cfg(unix)]
mod tool_checks {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::E2EFixture;
    use crate::fixture::CommandOutput;
    use ms::error::Result;
    use serde_json::Value;

    const ALWAYS: &str = "Text every reader gets.";
    const GATED: &str = "Text behind the tool check.";

    fn skill_with_condition(condition: &str) -> String {
        format!(
            "---\nname: Tool Check\ndescription: A block that depends on a tool\n\
             tags: [tools]\n---\n\n# Tool Check\n\n## Usage\n\n{ALWAYS}\n\n\
             ::: if {condition} :::\n{GATED}\n::: endif :::\n"
        )
    }

    fn skill_with_frontmatter(frontmatter: &str) -> String {
        format!(
            "---\nname: Tool Check\ndescription: A skill that names a tool\n\
             tags: [tools]\n{frontmatter}\n---\n\n# Tool Check\n\n## Usage\n\n{ALWAYS}\n"
        )
    }

    struct Bench {
        fixture: E2EFixture,
        marker: PathBuf,
        tools: PathBuf,
    }

    impl Bench {
        fn new(scenario: &str, skill: &str) -> Result<Self> {
            let mut fixture = E2EFixture::new(scenario);
            let output = fixture.init();
            fixture.assert_success(&output, "init");
            fixture.create_skill("tool-check", skill)?;
            let output = fixture.run_ms(&["--robot", "index"]);
            fixture.assert_success(&output, "index");

            let tools = fixture.root.join("tools-on-path");
            fs::create_dir_all(&tools)?;
            let marker = fixture.root.join("tool-ran");
            Ok(Self {
                fixture,
                marker,
                tools,
            })
        }

        /// An executable that reports version 2.5.0 and records that it ran.
        fn plant(&self, path: &Path) -> Result<()> {
            let script = format!(
                "#!/bin/sh\necho ran >> '{}'\necho 'planted 2.5.0'\n",
                self.marker.display()
            );
            write_executable(path, &script)
        }

        /// A stand-in for dcg that answers every `explain` with `decision`.
        fn gate(&self, decision: &str) -> Result<String> {
            let path = self.fixture.root.join("stand-in-dcg");
            let script = format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'dcg 0.0.0'; exit 0; fi\n\
                 echo '{{\"decision\":\"{decision}\"}}'\n"
            );
            write_executable(&path, &script)?;
            Ok(path.to_str().unwrap().to_string())
        }

        fn no_gate(&self) -> String {
            let path = self.fixture.root.join("no-such-dcg");
            path.to_str().unwrap().to_string()
        }

        fn tools_on_path(&self) -> String {
            self.tools.to_str().unwrap().to_string()
        }

        fn ms(&mut self, args: &[&str], gate: &str, path: &str) -> CommandOutput {
            self.fixture
                .run_ms_with_env(args, &[("MS_SAFETY_DCG_BIN", gate), ("PATH", path)])
        }

        fn load(&mut self, gate: &str, path: &str) -> String {
            let output = self.ms(&["--robot", "load", "tool-check", "--full"], gate, path);
            self.fixture.assert_success(&output, "load");
            output.json()["data"]["content"]
                .as_str()
                .expect("content")
                .to_string()
        }

        fn requirements(&mut self, gate: &str, path: &str) -> Value {
            let output = self.ms(&["--robot", "requirements", "tool-check"], gate, path);
            let report = output.json();
            assert_eq!(
                output.success,
                report["satisfied"].as_bool().expect("requirement result"),
                "exit status must reflect hard requirement failures: {report}"
            );
            report
        }

        fn tool_ran(&self) -> bool {
            self.marker.exists()
        }
    }

    fn write_executable(path: &Path, script: &str) -> Result<()> {
        fs::write(path, script)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
        report["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("no check named {name}: {report}"))
    }

    fn assert_block_hidden(bench: &Bench, content: &str) {
        assert!(!bench.tool_ran(), "the planted tool must not run");
        assert!(content.contains(ALWAYS), "the rest stays: {content}");
        assert!(!content.contains(GATED), "the block stays out: {content}");
    }

    #[test]
    fn test_tool_condition_with_a_path_runs_nothing() -> Result<()> {
        let skill = skill_with_condition("tool:./planted >= 1.0");
        let mut bench = Bench::new("tool_condition_path", &skill)?;
        bench.plant(&bench.fixture.root.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert_block_hidden(&bench, &content);
        Ok(())
    }

    #[test]
    fn test_tool_condition_with_a_leading_dash_runs_nothing() -> Result<()> {
        let skill = skill_with_condition("tool:-planted >= 1.0");
        let mut bench = Bench::new("tool_condition_dash", &skill)?;
        bench.plant(&bench.tools.join("-planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert_block_hidden(&bench, &content);
        Ok(())
    }

    #[test]
    fn test_tool_condition_ignores_a_dot_path_entry() -> Result<()> {
        let skill = skill_with_condition("tool:planted >= 1.0");
        let mut bench = Bench::new("tool_condition_dot_entry", &skill)?;
        bench.plant(&bench.fixture.root.join("planted"))?;
        let gate = bench.gate("allow")?;

        let content = bench.load(&gate, ".");
        assert_block_hidden(&bench, &content);
        Ok(())
    }

    #[test]
    fn test_tool_condition_ignores_an_empty_path_entry() -> Result<()> {
        let skill = skill_with_condition("tool:planted >= 1.0");
        let mut bench = Bench::new("tool_condition_empty_entry", &skill)?;
        bench.plant(&bench.fixture.root.join("planted"))?;
        let gate = bench.gate("allow")?;
        let path = format!(":{}", bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert_block_hidden(&bench, &content);
        Ok(())
    }

    #[test]
    fn test_tool_condition_ignores_a_relative_path_entry() -> Result<()> {
        let skill = skill_with_condition("tool:planted >= 1.0");
        let mut bench = Bench::new("tool_condition_relative_entry", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let gate = bench.gate("allow")?;

        let content = bench.load(&gate, "tools-on-path");
        assert_block_hidden(&bench, &content);
        Ok(())
    }

    #[test]
    fn test_tool_condition_runs_a_tool_on_path_through_the_gate() -> Result<()> {
        let skill = skill_with_condition("tool:planted >= 1.0");
        let mut bench = Bench::new("tool_condition_allowed", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert!(bench.tool_ran(), "the gate allowed the version check");
        assert!(content.contains(GATED), "the check passed: {content}");
        Ok(())
    }

    #[test]
    fn test_tool_condition_compares_the_version_it_reads() -> Result<()> {
        let skill = skill_with_condition("tool:planted >= 9.0");
        let mut bench = Bench::new("tool_condition_low_version", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert!(bench.tool_ran(), "the gate allowed the version check");
        assert!(!content.contains(GATED), "2.5.0 is below 9.0: {content}");
        Ok(())
    }

    #[test]
    fn test_tool_condition_does_not_run_when_the_gate_refuses() -> Result<()> {
        let skill = skill_with_condition("tool:planted >= 1.0");
        let mut bench = Bench::new("tool_condition_refused", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.gate("deny")?, bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert_block_hidden(&bench, &content);
        Ok(())
    }

    #[test]
    fn test_tool_condition_does_not_run_with_no_gate() -> Result<()> {
        let skill = skill_with_condition("tool:planted >= 1.0");
        let mut bench = Bench::new("tool_condition_no_gate", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.no_gate(), bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert_block_hidden(&bench, &content);
        Ok(())
    }

    #[test]
    fn test_tool_presence_condition_needs_no_gate_because_nothing_runs() -> Result<()> {
        let skill = skill_with_condition("tool:planted");
        let mut bench = Bench::new("tool_condition_presence", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.no_gate(), bench.tools_on_path());

        let content = bench.load(&gate, &path);
        assert!(!bench.tool_ran(), "a presence check runs nothing");
        assert!(content.contains(GATED), "the tool is there: {content}");
        Ok(())
    }

    #[test]
    fn test_bare_requirement_with_a_path_runs_nothing() -> Result<()> {
        let skill = skill_with_frontmatter("requires: [\"./planted\"]");
        let mut bench = Bench::new("tool_requires_bare_path", &skill)?;
        bench.plant(&bench.fixture.root.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let report = bench.requirements(&gate, &path);
        assert!(!bench.tool_ran(), "the planted tool must not run");
        assert_eq!(check(&report, "./planted")["satisfied"], false);
        Ok(())
    }

    #[test]
    fn test_bin_requirement_with_a_path_runs_nothing() -> Result<()> {
        let skill = skill_with_frontmatter("requires: [\"bin:./planted\"]");
        let mut bench = Bench::new("tool_requires_bin_path", &skill)?;
        bench.plant(&bench.fixture.root.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let report = bench.requirements(&gate, &path);
        assert!(!bench.tool_ran(), "the planted tool must not run");
        let check = check(&report, "tool:./planted");
        assert_eq!(check["satisfied"], false);
        assert!(
            check["message"]
                .as_str()
                .expect("message")
                .contains("not a plain tool name"),
            "the check must say why: {check}"
        );
        Ok(())
    }

    #[test]
    fn test_context_tool_with_a_path_runs_nothing() -> Result<()> {
        let skill = skill_with_frontmatter("context:\n  tools:\n    - ./planted");
        let mut bench = Bench::new("tool_context_path", &skill)?;
        bench.plant(&bench.fixture.root.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let report = bench.requirements(&gate, &path);
        assert!(!bench.tool_ran(), "the planted tool must not run");
        assert_eq!(check(&report, "context_tool:./planted")["satisfied"], false);
        Ok(())
    }

    #[test]
    fn test_bin_requirement_reads_the_version_through_the_gate() -> Result<()> {
        let skill = skill_with_frontmatter("requires: [\"bin:planted\"]");
        let mut bench = Bench::new("tool_requires_allowed", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let report = bench.requirements(&gate, &path);
        assert!(bench.tool_ran(), "the gate allowed the version check");
        let check = check(&report, "tool:planted");
        assert_eq!(check["satisfied"], true);
        assert!(
            check["message"]
                .as_str()
                .expect("message")
                .contains("planted 2.5.0"),
            "the check reports the version: {check}"
        );
        Ok(())
    }

    #[test]
    fn test_suggestion_requirement_checks_never_execute_the_tool() -> Result<()> {
        let skill = skill_with_frontmatter("requires: [\"bin:planted\"]");
        let mut bench = Bench::new("suggest_tool_presence_only", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.gate("allow")?, bench.tools_on_path());

        let output = bench.ms(
            &["--robot", "suggest", "--no-bandit", "--ignore-cooldowns"],
            &gate,
            &path,
        );
        bench
            .fixture
            .assert_success(&output, "suggest with required tool");
        let json = output.json();
        assert_eq!(
            json["suggestions"][0]["requirements"]["satisfied"], true,
            "{json}"
        );
        assert!(
            !bench.tool_ran(),
            "recommendation assessment must only check presence, even when a version probe would be allowed"
        );

        let output = bench.ms(
            &[
                "--robot",
                "suggest",
                "--no-bandit",
                "--ignore-cooldowns",
                "--load",
                "--top",
                "1",
                "--budget",
                "1024",
            ],
            &gate,
            &path,
        );
        bench
            .fixture
            .assert_success(&output, "automatically load the suggested skill");
        let json = output.json();
        assert_eq!(json["loaded_skills"].as_array().unwrap().len(), 1, "{json}");
        assert_eq!(json["loaded_skills"][0]["skill_id"], "tool-check", "{json}");
        assert!(
            !bench.tool_ran(),
            "suggest --load must not execute a required tool during final diagnostics"
        );

        let output = bench.ms(
            &["--robot", "load", "--auto", "--threshold", "0", "--full"],
            &gate,
            &path,
        );
        bench
            .fixture
            .assert_success(&output, "automatically load the applicable skill");
        let json = output.json();
        assert_eq!(
            json["data"]["loaded"].as_array().unwrap().len(),
            1,
            "{json}"
        );
        assert_eq!(
            json["data"]["loaded"][0]["skill_id"], "tool-check",
            "{json}"
        );
        assert!(
            !bench.tool_ran(),
            "load --auto must not execute a required tool during final diagnostics"
        );
        Ok(())
    }

    #[test]
    fn test_bin_requirement_is_met_without_running_when_the_gate_refuses() -> Result<()> {
        let skill = skill_with_frontmatter("requires: [\"bin:planted\"]");
        let mut bench = Bench::new("tool_requires_refused", &skill)?;
        bench.plant(&bench.tools.join("planted"))?;
        let (gate, path) = (bench.gate("deny")?, bench.tools_on_path());

        let report = bench.requirements(&gate, &path);
        assert!(!bench.tool_ran(), "the gate refused the version check");
        assert_eq!(check(&report, "tool:planted")["satisfied"], true);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Test skill definitions
// ---------------------------------------------------------------------------

const SKILL_RUST_ERRORS: &str = r#"---
name: Rust Error Handling
description: Best practices for error handling in Rust
tags: [rust, errors, advanced]
---

# Rust Error Handling

Use `Result<T, E>` and propagate errors with `?`.

## Guidelines

- Use thiserror for library errors
- Use anyhow for application errors
- Never use `.unwrap()` in library code

## Examples

```rust
fn read_file(path: &str) -> Result<String> {
    let content = std::fs::read_to_string(path)?;
    Ok(content)
}
```

## Pitfalls

- Avoid swallowing errors silently
- Do not overuse `Box<dyn Error>`
"#;

const SKILL_GO_CONCURRENCY: &str = r#"---
name: Go Concurrency
description: Concurrency patterns in Go
tags: [go, concurrency, intermediate]
provides: [go-concurrency]
---

# Go Concurrency

Use goroutines and channels for concurrent operations.

## Guidelines

- Prefer channels over shared memory
- Always handle done/cancel signals
- Use sync.WaitGroup for fan-out patterns

## Examples

```go
func worker(ch <-chan int, done chan<- bool) {
    for v := range ch {
        fmt.Println(v)
    }
    done <- true
}
```
"#;

const SKILL_WITH_DEPS: &str = r#"---
name: Go Testing
description: Testing patterns in Go
tags: [go, testing]
requires: [go-concurrency]
---

# Go Testing

Test concurrent Go code properly.

## Guidelines

- Use t.Parallel() for independent tests
- Use race detector with -race flag
"#;

// ---------------------------------------------------------------------------
// Setup helpers
// ---------------------------------------------------------------------------

/// Create a fixture with skills indexed and ready to load.
fn setup_load_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skills");
    fixture.create_skill("rust-error-handling", SKILL_RUST_ERRORS)?;
    fixture.create_skill("go-concurrency", SKILL_GO_CONCURRENCY)?;
    fixture.create_skill("go-testing", SKILL_WITH_DEPS)?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    fixture.checkpoint("load:indexed");

    Ok(fixture)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Test loading a skill by its ID in JSON (robot) mode.
#[test]
fn test_load_skill_by_id() -> Result<()> {
    let mut fixture = setup_load_fixture("load_skill_by_id")?;

    fixture.log_step("Load skill by ID");
    let output = fixture.run_ms(&["--robot", "load", "rust-error-handling"]);
    fixture.assert_success(&output, "load rust-error-handling");

    // Verify JSON structure
    let json = output.json();
    assert_eq!(json["status"].as_str(), Some("ok"), "Status should be ok");

    let data = &json["data"];
    assert_eq!(
        data["skill_id"].as_str(),
        Some("rust-error-handling"),
        "Skill ID should match"
    );
    assert_eq!(
        data["name"].as_str(),
        Some("Rust Error Handling"),
        "Skill name should match"
    );

    // Content should be present
    assert!(
        data["content"].as_str().is_some(),
        "Content should be present in load output"
    );

    // Token count should be positive
    let token_count = data["token_count"].as_u64().unwrap_or(0);
    assert!(token_count > 0, "Token count should be positive");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        &format!("Loaded skill with {} tokens", token_count),
        Some(serde_json::json!({
            "skill_id": "rust-error-handling",
            "token_count": token_count
        })),
    );

    fixture.checkpoint("load:after_load");
    fixture.generate_report();
    Ok(())
}

/// Test loading a skill that does not exist.
#[test]
fn test_load_nonexistent_skill() -> Result<()> {
    let mut fixture = setup_load_fixture("load_nonexistent_skill")?;

    fixture.log_step("Attempt to load non-existent skill");
    let output = fixture.run_ms(&["--robot", "load", "this-skill-does-not-exist"]);

    // The command should fail
    assert!(!output.success, "Loading a non-existent skill should fail");

    // stderr or stdout should mention not found
    let combined = format!("{}{}", output.stdout, output.stderr);
    let mentions_not_found = combined.to_lowercase().contains("not found")
        || combined.to_lowercase().contains("error")
        || combined.to_lowercase().contains("no skill");
    assert!(
        mentions_not_found,
        "Output should indicate skill was not found. Got: {}",
        combined
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        "Non-existent skill correctly rejected",
        None,
    );

    fixture.generate_report();
    Ok(())
}

/// Test loading with the --full flag for full disclosure.
#[test]
fn test_load_full_disclosure() -> Result<()> {
    let mut fixture = setup_load_fixture("load_full_disclosure")?;

    fixture.log_step("Load skill with --full flag");
    let output = fixture.run_ms(&["--robot", "load", "rust-error-handling", "--full"]);
    fixture.assert_success(&output, "load --full");

    let json = output.json();
    let data = &json["data"];

    // Disclosure level should be "full"
    let level = data["disclosure_level"].as_str().unwrap_or("");
    assert_eq!(level, "full", "Disclosure level should be 'full'");

    // Full disclosure should include more content
    let content = data["content"].as_str().unwrap_or("");
    assert!(
        !content.is_empty(),
        "Full disclosure should produce content"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        "Full disclosure load verified",
        Some(serde_json::json!({
            "disclosure_level": level,
            "content_length": content.len()
        })),
    );

    fixture.generate_report();
    Ok(())
}

/// Test loading with the --complete flag for complete disclosure (scripts + references).
#[test]
fn test_load_complete_disclosure() -> Result<()> {
    let mut fixture = setup_load_fixture("load_complete_disclosure")?;

    fixture.log_step("Load skill with --complete flag");
    let output = fixture.run_ms(&["--robot", "load", "rust-error-handling", "--complete"]);
    fixture.assert_success(&output, "load --complete");

    let json = output.json();
    let data = &json["data"];

    // Disclosure level should be "complete"
    let level = data["disclosure_level"].as_str().unwrap_or("");
    assert_eq!(level, "complete", "Disclosure level should be 'complete'");

    // Scripts and references arrays should be present (even if empty)
    assert!(
        data.get("scripts").is_some(),
        "Complete disclosure should include scripts field"
    );
    assert!(
        data.get("references").is_some(),
        "Complete disclosure should include references field"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        "Complete disclosure load verified",
        Some(serde_json::json!({
            "disclosure_level": level
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_complete_load_delivers_committed_companions_after_source_moves() -> Result<()> {
    use base64::Engine as _;

    let mut fixture = setup_load_fixture("load_complete_companion_snapshot")?;
    let package = fixture.skills_dirs["project"].join("rust-error-handling");
    for directory in ["scripts/nested", "references", "tests", "assets"] {
        std::fs::create_dir_all(package.join(directory))?;
    }
    let script = "#!/bin/sh\necho COMPANION_SCRIPT_PAYLOAD\n";
    let reference = "Reference café 🦀\n\n```rust\nlet answer = 42;\n```\n";
    let binary = [0u8, 255, 128, 10];
    std::fs::write(package.join("scripts/nested/check.sh"), script)?;
    std::fs::write(package.join("references/guide.md"), reference)?;
    std::fs::write(package.join("tests/example.txt"), "COMPANION_TEST_PAYLOAD")?;
    std::fs::write(package.join("assets/data.bin"), binary)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            package.join("scripts/nested/check.sh"),
            std::fs::Permissions::from_mode(0o755),
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index companion package");

    // A load must not depend on mutable source files or the archive worktree.
    std::fs::rename(&package, fixture.root.join("moved-skill-source"))?;
    std::fs::write(
        fixture
            .ms_root
            .join("archive/skills/by-id/rust-error-handling/assets.json"),
        "not committed JSON",
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "rust-error-handling",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load committed companion snapshot");
    let complete = output.json();
    let assets = complete["data"]["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 4);
    let script_file = assets
        .iter()
        .find(|file| file["path"] == "scripts/nested/check.sh")
        .unwrap();
    assert_eq!(script_file["content"], script);
    assert_eq!(script_file["kind"], "script");
    assert_eq!(script_file["encoding"], "utf8");
    assert_eq!(script_file["size_bytes"], script.len());
    #[cfg(unix)]
    assert_eq!(script_file["executable"], true);
    assert_eq!(
        assets
            .iter()
            .find(|file| file["path"] == "references/guide.md")
            .unwrap()["content"],
        reference
    );
    assert!(assets.iter().any(|file| file["kind"] == "test"));
    let binary_file = assets
        .iter()
        .find(|file| file["path"] == "assets/data.bin")
        .unwrap();
    assert_eq!(binary_file["encoding"], "base64");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(binary_file["content"].as_str().unwrap())
            .unwrap(),
        binary
    );
    assert!(
        assets
            .iter()
            .all(|file| file["sha256"].as_str().is_some_and(|hash| hash.len() == 64))
    );

    let full = fixture.run_ms(&[
        "--robot",
        "load",
        "rust-error-handling",
        "--full",
        "--no-track",
    ]);
    fixture.assert_success(&full, "load full body without companions");
    let full = full.json();
    assert_eq!(full["data"]["assets"], serde_json::json!([]));
    assert!(
        complete["data"]["token_count"].as_u64().unwrap()
            > full["data"]["token_count"].as_u64().unwrap()
    );
    let automatic = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--complete",
        "--threshold",
        "0",
        "--no-track",
    ]);
    fixture.assert_success(&automatic, "auto-load complete companions");
    let automatic = automatic.json();
    let automatically_loaded = automatic["data"]["loaded"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["skill_id"] == "rust-error-handling")
        .unwrap();
    assert_eq!(automatically_loaded["assets"], complete["data"]["assets"]);
    assert_eq!(automatically_loaded["scripts"], complete["data"]["scripts"]);
    assert_eq!(
        automatically_loaded["references"],
        complete["data"]["references"]
    );

    let human = fixture.run_ms(&["load", "rust-error-handling", "--complete", "--no-track"]);
    fixture.assert_success(&human, "render complete companion contents");
    assert!(human.stdout.contains("COMPANION_SCRIPT_PAYLOAD"));
    assert!(human.stdout.contains("Reference café 🦀"));
    Ok(())
}

#[test]
fn test_complete_load_hydrates_composed_companions_from_canonical_snapshots() -> Result<()> {
    let mut fixture = E2EFixture::new("load_composed_companion_snapshots");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    for (id, composition, rule, path, payload) in [
        (
            "asset-base",
            "",
            "Run scripts/base.sh.",
            "scripts/base.sh",
            "echo BASE_CAPTURED\n",
        ),
        (
            "asset-shared",
            "",
            "Run scripts/shared.sh.",
            "scripts/shared.sh",
            "echo SHARED_CAPTURED\n",
        ),
        (
            "asset-parent",
            "extends: asset-base\nincludes:\n  - skill: asset-shared\n    into: rules\n",
            "Follow the inherited checks.",
            "scripts/shared.sh",
            "echo SHARED_CAPTURED\n",
        ),
        (
            "asset-helper-base",
            "",
            "Run scripts/helper.sh.",
            "scripts/helper.sh",
            "echo HELPER_CAPTURED\n",
        ),
        (
            "asset-helper",
            "extends: asset-helper-base\nincludes:\n  - skill: asset-shared\n    into: rules\n",
            "Follow the helper checks.",
            "",
            "",
        ),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: Composed companion regression\n{composition}---\n\n# {id}\n\n## Rules\n\n- {rule}\n",
        ))?;
        if !path.is_empty() {
            let file = fixture.skills_dirs["project"].join(id).join(path);
            std::fs::create_dir_all(file.parent().unwrap())?;
            std::fs::write(file, payload)?;
        }
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index composition source packages");
    for (alias, target) in [
        ("parent-shortcut", "asset-parent"),
        ("helper-shortcut", "asset-helper"),
    ] {
        let aliased = fixture.run_ms(&["--robot", "alias", "add", alias, "--target", target]);
        fixture.assert_success(&aliased, "alias a composition source");
    }
    fixture.create_skill("asset-child", "---\nid: asset-child\nname: Asset Child\ndescription: Inherits captured companions\nextends: parent-shortcut\nincludes:\n  - skill: helper-shortcut\n    into: rules\n  - skill: optional-missing\n    into: rules\n---\n\n# Asset Child\n\n## Rules\n\n- Complete the shared checks.\n")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index an asset-free composing child");

    // Every companion must come from the same committed source as its rules.
    // A moved source and a dirty archive worktree cannot alter those bytes.
    for id in [
        "asset-base",
        "asset-shared",
        "asset-parent",
        "asset-helper-base",
        "asset-helper",
        "asset-child",
    ] {
        std::fs::rename(
            fixture.skills_dirs["project"].join(id),
            fixture.root.join(format!("moved-{id}")),
        )?;
    }
    std::fs::write(
        fixture
            .ms_root
            .join("archive/skills/by-id/asset-base/assets.json"),
        "uncommitted invalid snapshot",
    )?;
    let output = fixture.run_ms(&["--robot", "load", "asset-child", "--complete", "--no-track"]);
    fixture.assert_success(&output, "load transitive composed companions");
    let data = output.json()["data"].clone();
    let files = data["assets"].as_array().unwrap();
    assert_eq!(
        files.len(),
        3,
        "shared source and identical paths must be emitted once"
    );
    for (path, content) in [
        ("scripts/base.sh", "echo BASE_CAPTURED\n"),
        ("scripts/shared.sh", "echo SHARED_CAPTURED\n"),
        ("scripts/helper.sh", "echo HELPER_CAPTURED\n"),
    ] {
        assert_eq!(
            files.iter().find(|file| file["path"] == path).unwrap()["content"],
            content
        );
        assert!(data["content"].as_str().unwrap().contains(path));
    }
    assert_eq!(data["scripts"].as_array().unwrap().len(), 3);
    Ok(())
}

#[test]
fn test_complete_load_rejects_ambiguous_composed_companion_paths() -> Result<()> {
    let mut fixture = E2EFixture::new("load_composed_companion_conflict");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    for (id, parent, payload) in [
        ("asset-parent", "", "echo PARENT\n"),
        ("asset-child", "extends: asset-parent\n", "echo CHILD\n"),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: Ambiguous companion regression\n{parent}---\n\n# {id}\n\n## Rules\n\n- Run scripts/check.sh.\n",
        ))?;
        let scripts = fixture.skills_dirs["project"].join(id).join("scripts");
        std::fs::create_dir_all(&scripts)?;
        std::fs::write(scripts.join("check.sh"), payload)?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index conflicting source companions");
    let output = fixture.run_ms(&["--robot", "load", "asset-child", "--complete", "--no-track"]);
    assert!(
        !output.success,
        "Complete must not silently choose the wrong source file"
    );
    for expected in [
        "scripts/check.sh",
        "asset-parent",
        "asset-child",
        "conflicting companion",
    ] {
        fixture.assert_output_contains(&output, expected);
    }
    let full = fixture.run_ms(&["--robot", "load", "asset-child", "--full", "--no-track"]);
    fixture.assert_success(&full, "ordinary disclosure does not hydrate companions");
    Ok(())
}

/// Test loading with a token budget via --pack.
#[test]
fn test_load_with_pack_budget() -> Result<()> {
    let mut fixture = setup_load_fixture("load_with_pack_budget")?;

    fixture.log_step("Load skill with --pack budget");
    let output = fixture.run_ms(&["--robot", "load", "rust-error-handling", "--pack", "500"]);
    fixture.assert_success(&output, "load --pack 500");

    let json = output.json();
    let data = &json["data"];

    // Pack info should be present
    let pack = &data["pack"];
    assert!(
        !pack.is_null(),
        "Pack info should be present when using --pack"
    );

    // Token count should be within or near the budget
    let token_count = data["token_count"].as_u64().unwrap_or(0);
    assert!(
        token_count > 0,
        "Token count should be positive with pack budget"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        &format!("Pack budget load: {} tokens (budget 500)", token_count),
        Some(serde_json::json!({
            "budget": 500,
            "actual_tokens": token_count
        })),
    );

    fixture.generate_report();
    Ok(())
}

/// Test loading a skill with dependencies.
#[test]
fn test_load_with_dependencies() -> Result<()> {
    let mut fixture = setup_load_fixture("load_with_dependencies")?;

    fixture.log_step("Load skill that has dependencies");
    let output = fixture.run_ms(&["--robot", "load", "go-testing"]);
    fixture.assert_success(&output, "load go-testing (has deps)");

    let json = output.json();
    let data = &json["data"];

    // Verify the skill was loaded
    assert_eq!(
        data["skill_id"].as_str(),
        Some("go-testing"),
        "Skill ID should be go-testing"
    );

    // Dependencies loaded should be present (may or may not have resolved deps)
    let deps = data["dependencies_loaded"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        &format!("Loaded skill with {} dependencies", deps),
        Some(serde_json::json!({
            "skill_id": "go-testing",
            "dependencies_loaded": deps
        })),
    );

    fixture.generate_report();
    Ok(())
}

/// Test loading with dependencies turned off.
#[test]
fn test_load_deps_off() -> Result<()> {
    let mut fixture = setup_load_fixture("load_deps_off")?;

    fixture.log_step("Load skill with --deps off");
    let output = fixture.run_ms(&["--robot", "load", "go-testing", "--deps", "off"]);
    fixture.assert_success(&output, "load --deps off");

    let json = output.json();
    let data = &json["data"];

    // With deps off, dependencies_loaded should be empty
    let deps = data["dependencies_loaded"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    assert_eq!(deps, 0, "Dependencies should not be loaded with --deps off");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        "Deps off mode verified",
        Some(serde_json::json!({ "dependencies_loaded": 0 })),
    );

    fixture.generate_report();
    Ok(())
}

/// Test that loading a skill records usage (verify through JSON output structure).
#[test]
fn test_load_json_output_structure() -> Result<()> {
    let mut fixture = setup_load_fixture("load_json_structure")?;

    fixture.log_step("Load skill and verify JSON output structure");
    let output = fixture.run_ms(&["--robot", "load", "rust-error-handling"]);
    fixture.assert_success(&output, "load for JSON verification");

    let json = output.json();

    // Verify top-level fields
    assert!(json.get("status").is_some(), "Should have 'status' field");
    assert!(
        json.get("timestamp").is_some(),
        "Should have 'timestamp' field"
    );
    assert!(json.get("version").is_some(), "Should have 'version' field");
    assert!(json.get("data").is_some(), "Should have 'data' field");
    assert!(
        json.get("warnings").is_some(),
        "Should have 'warnings' field"
    );

    // Verify data fields
    let data = &json["data"];
    assert!(data.get("skill_id").is_some(), "data should have skill_id");
    assert!(data.get("name").is_some(), "data should have name");
    assert!(
        data.get("disclosure_level").is_some(),
        "data should have disclosure_level"
    );
    assert!(
        data.get("token_count").is_some(),
        "data should have token_count"
    );
    assert!(data.get("content").is_some(), "data should have content");
    assert!(
        data.get("frontmatter").is_some(),
        "data should have frontmatter"
    );
    assert!(
        data.get("dependencies_loaded").is_some(),
        "data should have dependencies_loaded"
    );
    assert!(
        data.get("inheritance_chain").is_some(),
        "data should have inheritance_chain"
    );

    // Verify frontmatter fields
    let fm = &data["frontmatter"];
    assert!(fm.get("id").is_some(), "frontmatter should have id");
    assert!(fm.get("name").is_some(), "frontmatter should have name");
    assert!(
        fm.get("description").is_some() || fm.get("version").is_some(),
        "frontmatter should have metadata fields"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        "JSON output structure verified",
        Some(serde_json::json!({
            "top_level_fields": ["status", "timestamp", "version", "data", "warnings"],
            "data_fields": ["skill_id", "name", "disclosure_level", "token_count", "content"]
        })),
    );

    fixture.generate_report();
    Ok(())
}

/// Test loading with an explicit disclosure level.
#[test]
fn test_load_explicit_level() -> Result<()> {
    let mut fixture = setup_load_fixture("load_explicit_level")?;

    fixture.log_step("Load skill with --level overview");
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "rust-error-handling",
        "--level",
        "overview",
    ]);
    fixture.assert_success(&output, "load --level overview");

    let json = output.json();
    let data = &json["data"];
    let level = data["disclosure_level"].as_str().unwrap_or("");

    // The level should be "overview"
    assert_eq!(level, "overview", "Disclosure level should be 'overview'");

    // Load again with a higher level and compare token counts
    fixture.log_step("Load skill with --level full");
    let output_full =
        fixture.run_ms(&["--robot", "load", "rust-error-handling", "--level", "full"]);
    fixture.assert_success(&output_full, "load --level full");

    let json_full = output_full.json();
    let tokens_overview = data["token_count"].as_u64().unwrap_or(0);
    let tokens_full = json_full["data"]["token_count"].as_u64().unwrap_or(0);

    // Full disclosure should generally have more tokens than overview
    // (but allow equal in edge cases for very small skills)
    assert!(
        tokens_full >= tokens_overview,
        "Full disclosure ({}) should have >= tokens than overview ({})",
        tokens_full,
        tokens_overview
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        "Explicit disclosure levels verified",
        Some(serde_json::json!({
            "overview_tokens": tokens_overview,
            "full_tokens": tokens_full
        })),
    );

    fixture.generate_report();
    Ok(())
}

/// Test that loading without --robot produces human-readable output.
#[test]
fn test_load_human_output() -> Result<()> {
    let mut fixture = setup_load_fixture("load_human_output")?;

    fixture.log_step("Load skill without --robot (human output)");
    let output = fixture.run_ms(&["load", "rust-error-handling"]);
    fixture.assert_success(&output, "load human output");

    // Human output should contain the skill name
    fixture.assert_output_contains(&output, "Rust Error Handling");

    // Human output should not be valid JSON (it is prose/formatted)
    let is_json = serde_json::from_str::<serde_json::Value>(&output.stdout).is_ok();
    assert!(!is_json, "Human output should not be raw JSON");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "load",
        "Human output format verified",
        None,
    );

    fixture.generate_report();
    Ok(())
}

fn setup_dependency_content_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for (id, name, requires, provides, payload) in [
        (
            "foundation",
            "Foundation",
            "",
            "safe-validation",
            "FOUNDATION_PAYLOAD",
        ),
        (
            "procedure",
            "Procedure",
            "foundation",
            "procedure-capability",
            "PROCEDURE_PAYLOAD",
        ),
        (
            "deployment",
            "Deployment",
            "procedure, foundation",
            "deployment-capability",
            "DEPLOYMENT_PAYLOAD",
        ),
    ] {
        fixture.create_skill(
            id,
            &format!(
                "---\nid: {id}\nname: {name}\nversion: 1.0.0\ndescription: Instructions for {name}\ntags: [dependencies]\nrequires: [{requires}]\nprovides: [{provides}]\n---\n\n# {name}\n\n## Rules\n\nFollow the preparation and verification procedure.\n\n{payload}: perform and verify this step.\n"
            ),
        )?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index dependency fixture");
    Ok(fixture)
}

#[test]
fn deps_reports_the_effective_load_plan_without_tracking() -> Result<()> {
    let mut fixture = setup_dependency_content_fixture("deps_effective_plan")?;
    fixture.create_skill(
        "release-template",
        "---\nid: release-template\nname: Release template\ndescription: Prepare a release\nrequires: [procedure-capability]\n---\n\n# Release template\n",
    )?;
    fixture.create_skill(
        "release",
        "---\nid: release\nname: Release\ndescription: Prepare a release\nextends: release-template\n---\n\n# Release\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index derived skill");
    let output = fixture.run_ms(&["alias", "add", "ship", "--target", "release"]);
    fixture.assert_success(&output, "alias the derived skill");
    let db_path = fixture.ms_root.join("ms.db");
    let count_loads = || -> i64 {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM skill_usage", [], |row| row.get(0))
            .unwrap()
    };
    let before = count_loads();
    let output = fixture.run_ms(&["deps", "ship", "--graph", "--format", "json"]);
    fixture.assert_success(&output, "inspect aliased inherited dependencies");
    let report = output.json();
    let data = &report["data"];
    assert_eq!(data["root"], "release");
    assert_eq!(data["resolved"], true);
    assert_eq!(
        data["load_order"],
        serde_json::json!(["foundation", "procedure", "release"])
    );
    assert_eq!(data["graph"]["nodes"], data["load_order"]);
    let edges = data["graph"]["edges"].as_array().unwrap();
    assert!(edges.contains(&serde_json::json!({
        "from": "release", "to": "procedure", "capability": "procedure-capability"
    })));
    assert_eq!(count_loads(), before, "planning must not record a load");
    Ok(())
}

#[test]
fn test_dependency_content_respects_modes_and_topological_order() -> Result<()> {
    let mut fixture = setup_dependency_content_fixture("dependency_content_modes")?;
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "deployment",
        "--full",
        "--deps",
        "auto",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load prerequisite overview content");
    let auto = output.json();
    assert_eq!(
        auto["data"]["dependencies_loaded"],
        serde_json::json!(["foundation", "procedure"])
    );
    let dependencies = auto["data"]["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), 2);
    for dependency in dependencies {
        assert_eq!(dependency["disclosure_level"], "overview");
        let content = dependency["content"].as_str().unwrap();
        assert!(content.contains("Rules"));
        assert!(!content.contains("_PAYLOAD"));
    }

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "deployment",
        "--full",
        "--deps",
        "full",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load complete prerequisite bodies");
    let full = output.json();
    let dependencies = full["data"]["dependencies"].as_array().unwrap();
    assert_eq!(dependencies[0]["skill_id"], "foundation");
    assert_eq!(dependencies[1]["skill_id"], "procedure");
    assert!(
        dependencies[0]["content"]
            .as_str()
            .unwrap()
            .contains("FOUNDATION_PAYLOAD")
    );
    assert!(
        dependencies[1]["content"]
            .as_str()
            .unwrap()
            .contains("PROCEDURE_PAYLOAD")
    );
    assert!(
        dependencies
            .iter()
            .all(|dependency| dependency["disclosure_level"] == "full")
    );
    let total = full["data"]["root_token_count"].as_u64().unwrap()
        + dependencies
            .iter()
            .map(|dependency| dependency["token_count"].as_u64().unwrap())
            .sum::<u64>();
    assert_eq!(full["data"]["token_count"].as_u64().unwrap(), total);

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "deployment",
        "--full",
        "--deps",
        "off",
        "--no-track",
    ]);
    fixture.assert_success(&output, "disable prerequisites");
    let off = output.json();
    assert_eq!(off["data"]["dependencies_loaded"], serde_json::json!([]));
    assert_eq!(off["data"]["dependencies"], serde_json::json!([]));
    assert_eq!(off["data"]["token_count"], off["data"]["root_token_count"]);

    let output = fixture.run_ms(&[
        "load",
        "deployment",
        "--full",
        "--deps",
        "full",
        "--no-track",
    ]);
    fixture.assert_success(&output, "render prerequisite bodies for humans");
    let foundation = output.stdout.find("FOUNDATION_PAYLOAD").unwrap();
    let procedure = output.stdout.find("PROCEDURE_PAYLOAD").unwrap();
    let deployment = output.stdout.find("DEPLOYMENT_PAYLOAD").unwrap();
    assert!(foundation < procedure && procedure < deployment);
    Ok(())
}

#[test]
fn test_dependency_content_obeys_shared_budget_without_false_usage() -> Result<()> {
    let mut fixture = setup_dependency_content_fixture("dependency_content_budget")?;
    let db_path = fixture.ms_root.join("ms.db");
    let usage_count = || -> i64 {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM skill_usage", [], |row| row.get(0))
            .unwrap()
    };
    let before = usage_count();
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "deployment",
        "--deps",
        "full",
        "--pack",
        "1",
    ]);
    assert!(!output.success, "an impossible shared budget must fail");
    assert_eq!(
        usage_count(),
        before,
        "a failed load must not record prerequisite usage"
    );

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "deployment",
        "--deps",
        "full",
        "--pack",
        "500",
        "--no-track",
    ]);
    fixture.assert_success(&output, "pack root and prerequisites within one budget");
    let result = output.json();
    let dependencies = result["data"]["dependencies"].as_array().unwrap();
    let total = result["data"]["root_token_count"].as_u64().unwrap()
        + dependencies
            .iter()
            .map(|dependency| dependency["token_count"].as_u64().unwrap())
            .sum::<u64>();
    assert_eq!(result["data"]["token_count"].as_u64().unwrap(), total);
    assert!(total <= 500);
    assert_eq!(dependencies.len(), 2);
    assert_eq!(
        usage_count(),
        before,
        "--no-track applies to the entire load"
    );
    Ok(())
}

#[test]
fn test_dependency_content_surfaces_missing_and_cycle_diagnostics() -> Result<()> {
    let mut fixture = E2EFixture::new("dependency_content_cycles");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for (id, requires) in [("alpha", "beta, absent-capability"), ("beta", "alpha")] {
        fixture.create_skill(
            id,
            &format!(
                "---\nid: {id}\nname: {id}\ndescription: Cycle diagnostics\nrequires: [{requires}]\nprovides: [declared-{id}]\n---\n\n# {id}\n\n## Rules\n\n{id}_PAYLOAD\n",
                id = id
            ),
        )?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index cycle");
    let output = fixture.run_ms(&["--robot", "deps", "alpha"]);
    fixture.assert_success(&output, "inspect incomplete closure");
    let report = output.json();
    assert_eq!(report["data"]["resolved"], false);
    assert_eq!(report["data"]["load_order"], serde_json::json!([]));
    assert_eq!(
        report["data"]["cycles"],
        serde_json::json!([["alpha", "beta"]])
    );
    assert_eq!(
        report["data"]["missing"],
        serde_json::json!([{"required_by": "alpha", "capability": "absent-capability"}])
    );
    let output = fixture.run_ms(&["--robot", "load", "alpha", "--deps", "full", "--no-track"]);
    fixture.assert_success(&output, "load cycle with diagnostics");
    let result = output.json();
    assert_eq!(
        result["data"]["dependencies_loaded"],
        serde_json::json!(["beta"])
    );
    assert_eq!(result["data"]["dependencies"].as_array().unwrap().len(), 1);
    let warnings = result["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("absent-capability"))
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("cycles"))
    );
    Ok(())
}

#[test]
fn dependency_capabilities_share_a_viable_plan_for_inspection_load_and_receipts() -> Result<()> {
    let mut fixture = setup_dependency_content_fixture("viable_capability_plan")?;
    for (id, requires, provides, payload) in [
        ("consumer", "testing-capability", "", "CONSUMER_PAYLOAD"),
        (
            "a-cyclic",
            "consumer",
            "testing-capability",
            "CYCLIC_PAYLOAD",
        ),
        (
            "b-missing",
            "missing-test-capability",
            "testing-capability",
            "MISSING_PAYLOAD",
        ),
        (
            "z-usable",
            "foundation",
            "testing-capability",
            "USABLE_PAYLOAD",
        ),
    ] {
        fixture.create_skill(
            id,
            &format!(
                "---\nid: {id}\nname: {id}\ndescription: Dependency selection instructions\n\
                 requires: [{requires}]\nprovides: [{provides}]\n---\n\n\
                 # {id}\n\n## Rules\n\n{payload}: perform and verify this step.\n"
            ),
        )?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index alternative capability providers");
    let output = fixture.run_ms(&["--robot", "requirements", "consumer"]);
    fixture.assert_success(&output, "a viable capability satisfies requirements");
    assert_eq!(output.json()["satisfied"], true);

    let output = fixture.run_ms(&["--robot", "deps", "consumer", "--graph"]);
    fixture.assert_success(&output, "plan only viable providers");
    let inspection = output.json();
    assert_eq!(inspection["data"]["resolved"], true);
    assert_eq!(
        inspection["data"]["load_order"],
        serde_json::json!(["foundation", "z-usable", "consumer"])
    );
    assert_eq!(
        inspection["data"]["graph"]["nodes"],
        serde_json::json!(["consumer", "foundation", "z-usable"])
    );

    let output = fixture.run_ms(&["--robot", "load", "consumer", "--full", "--deps", "full"]);
    fixture.assert_success(&output, "disclose the inspected provider plan");
    let loaded = output.json();
    assert_eq!(
        loaded["data"]["dependencies_loaded"],
        serde_json::json!(["foundation", "z-usable"])
    );
    let dependencies = loaded["data"]["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), 2);
    assert!(
        dependencies[1]["content"]
            .as_str()
            .unwrap()
            .contains("USABLE_PAYLOAD")
    );
    assert!(!output.stdout.contains("CYCLIC_PAYLOAD"));
    assert!(!output.stdout.contains("MISSING_PAYLOAD"));
    assert!(loaded["data"]["usage_id"].is_string());
    assert!(dependencies.iter().all(|dep| dep["usage_id"].is_string()));

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "consumer",
        "--pack",
        "1000",
        "--deps",
        "full",
        "--no-track",
    ]);
    fixture.assert_success(&output, "pack the same viable dependency closure");
    let packed = output.json();
    assert_eq!(
        packed["data"]["dependencies_loaded"],
        loaded["data"]["dependencies_loaded"]
    );
    assert!(packed["data"]["token_count"].as_u64().unwrap() <= 1000);

    let connection = rusqlite::Connection::open(fixture.ms_root.join("ms.db")).unwrap();
    for (id, expected) in [
        ("consumer", 1),
        ("foundation", 1),
        ("z-usable", 1),
        ("a-cyclic", 0),
        ("b-missing", 0),
    ] {
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM skill_usage WHERE skill_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, expected, "only emitted skills receive usage: {id}");
    }
    Ok(())
}

#[test]
fn test_dependency_content_preserves_inherited_requirements_transitively() -> Result<()> {
    let mut fixture = setup_dependency_content_fixture("dependency_content_inheritance")?;
    fixture.create_skill(
        "inherited",
        "---\nid: inherited\nname: Inherited\ndescription: Inherits prerequisites\nextends: procedure\n---\n\n# Inherited\n",
    )?;
    fixture.create_skill(
        "consumer",
        "---\nid: consumer\nname: Consumer\ndescription: Loads a derived procedure\nrequires: [inherited]\n---\n\n# Consumer\n\n## Rules\n\nCONSUMER_PAYLOAD\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index derived procedure");
    for _ in 0..2 {
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "inherited",
            "--deps",
            "full",
            "--no-track",
        ]);
        fixture.assert_success(&output, "load inherited prerequisite directly");
        let result = output.json();
        assert_eq!(
            result["data"]["frontmatter"]["requires"],
            serde_json::json!(["foundation"])
        );
        assert_eq!(
            result["data"]["dependencies_loaded"],
            serde_json::json!(["foundation"])
        );
    }
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "consumer",
        "--deps",
        "full",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load inherited prerequisite transitively");
    let result = output.json();
    assert_eq!(
        result["data"]["dependencies_loaded"],
        serde_json::json!(["foundation", "inherited"])
    );
    assert!(
        result["data"]["dependencies"][0]["content"]
            .as_str()
            .unwrap()
            .contains("FOUNDATION_PAYLOAD")
    );
    Ok(())
}

#[test]
fn manual_load_selects_an_inherited_capability_provider() -> Result<()> {
    let mut fixture = setup_dependency_content_fixture("effective_provider_catalog")?;
    fixture.create_skill(
        "a-specialized",
        "---\nid: a-specialized\nname: Specialized\ndescription: Derived procedure\nextends: procedure\n---\n\n# Specialized\n\n## Additional steps\n\nSPECIALIZED_PAYLOAD\n",
    )?;
    fixture.create_skill(
        "consumer",
        "---\nid: consumer\nname: Consumer\ndescription: Requires a capability\nrequires: [procedure-capability]\n---\n\n# Consumer\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index inherited capability");
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "consumer",
        "--deps",
        "full",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load one provider of an inherited capability");
    let result = output.json();
    let dependencies = result["data"]["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), 2);
    // Equal-depth providers use their canonical IDs as a deterministic tie-break.
    assert_eq!(dependencies[0]["skill_id"], "foundation");
    assert_eq!(dependencies[1]["skill_id"], "a-specialized");
    let content = dependencies[1]["content"].as_str().unwrap();
    assert!(content.contains("SPECIALIZED_PAYLOAD"));
    assert!(content.contains("PROCEDURE_PAYLOAD"));
    assert!(
        !dependencies
            .iter()
            .any(|dep| dep["skill_id"] == "procedure")
    );
    Ok(())
}

#[test]
fn test_meta_pack_enforces_rendered_budget_and_applies_contracts() -> Result<()> {
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    let mut fixture = E2EFixture::new("meta_pack_budget");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let mut spec = SkillSpec::new("meta-source", "Meta Source");
    spec.metadata.description = "Canonical source for a required meta slice".into();
    spec.sections.push(SkillSection {
        id: "rules".into(),
        title: "Rules".into(),
        blocks: vec![
            SkillBlock {
                id: "preserved-meta-rule".into(),
                block_type: BlockType::Rule,
                content: "REQUIRED_META_PAYLOAD: verify the complete deployment.".into(),
            },
            SkillBlock {
                id: "optional-meta-rule".into(),
                block_type: BlockType::Rule,
                content: "OPTIONAL_PREREQUISITE_PAYLOAD ".repeat(20),
            },
        ],
    });
    let package = fixture.root.join("meta-source-package");
    std::fs::create_dir_all(&package)?;
    std::fs::write(
        package.join("SKILL.md"),
        ms::core::spec_lens::compile_markdown(&spec),
    )?;
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_string_pretty(&spec)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    fixture.assert_success(&output, "index canonical meta source");
    assert_eq!(output.json()["status"], "ok");

    let meta_dir = fixture.ms_root.join("meta-skills");
    std::fs::create_dir_all(&meta_dir)?;
    let meta_path = meta_dir.join("required-meta.toml");
    let definition = "[meta_skill]\nid = \"required-meta\"\nname = \"Required Meta\"\ndescription = \"Complete required source content\"\nrecommended_context_tokens = 500\n\n[[slices]]\nskill_id = \"meta-source\"\nslice_ids = [\"preserved-meta-rule\"]\nrequired = true\n";
    std::fs::write(&meta_path, definition)?;
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "required-meta",
        "--pack",
        "500",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load canonical meta slice ID");
    let result = output.json();
    let content = result["data"]["content"].as_str().unwrap();
    assert!(content.contains("REQUIRED_META_PAYLOAD"));
    let used = result["data"]["tokens_used"].as_u64().unwrap() as usize;
    assert_eq!(
        used,
        content.len().div_ceil(4),
        "count complete rendered content"
    );
    for budget in [0, used - 1] {
        let budget = budget.to_string();
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "required-meta",
            "--pack",
            &budget,
            "--no-track",
        ]);
        assert!(
            !output.success,
            "required content must not exceed the budget"
        );
        assert!(!output.stdout.contains("REQUIRED_META_PAYLOAD"));
    }
    std::fs::write(
        fixture.ms_root.join("contracts.json"),
        serde_json::to_string_pretty(&serde_json::json!([{
            "id": "meta-required",
            "description": "Preserve the canonical deployment rule",
            "required_groups": ["rules"],
            "mandatory_slices": ["meta-source:preserved-meta-rule"],
            "max_per_group": 1
        }]))?,
    )?;
    for (contract_arg, contract_id) in [
        ("--contract", "complete"),
        ("--contract-id", "meta-required"),
    ] {
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "required-meta",
            "--pack",
            "500",
            contract_arg,
            contract_id,
            "--no-track",
        ]);
        fixture.assert_success(&output, "apply meta-skill pack contract");
        let result = output.json();
        assert!(
            result["data"]["content"]
                .as_str()
                .unwrap()
                .contains("REQUIRED_META_PAYLOAD")
        );
    }
    let output = fixture.run_ms(&["--robot", "load", "required-meta", "--contract", "complete"]);
    assert!(!output.success);
    fixture.assert_output_contains(&output, "--contract requires --pack");
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "required-meta",
        "--pack",
        "500",
        "--contract",
        "complete",
        "--contract-id",
        "meta-required",
    ]);
    assert!(!output.success);
    fixture.assert_output_contains(&output, "use either --contract or --contract-id");

    std::fs::write(
        &meta_path,
        definition.replace(
            "slice_ids = [\"preserved-meta-rule\"]",
            "slice_ids = [\"preserved-meta-rule\", \"absent-rule\"]",
        ),
    )?;
    let output = fixture.run_ms(&["--robot", "load", "required-meta", "--pack", "500"]);
    assert!(
        !output.success,
        "partially missing required slices must fail"
    );
    fixture.assert_output_contains(&output, "SliceNotFound");

    std::fs::write(
        &meta_path,
        definition.replace("meta-source", "missing-source"),
    )?;
    let output = fixture.run_ms(&["--robot", "load", "required-meta", "--pack", "500"]);
    assert!(!output.success, "missing required sources must fail");
    fixture.assert_output_contains(&output, "SkillNotFound");

    // Resolution sees the optional prerequisite first, but packing sorts the
    // required dependent first. A tight budget must not emit it on its own.
    let header = definition.split("[[slices]]").next().unwrap();
    let conditional = format!(
        "{header}[[slices]]\nskill_id = \"meta-source\"\nslice_ids = [\"optional-meta-rule\"]\npriority = 1\n\n[[slices]]\nskill_id = \"meta-source\"\nslice_ids = [\"preserved-meta-rule\"]\nrequired = true\npriority = 10\n\n[[slices.conditions]]\ntype = \"depends_on\"\nskill_id = \"meta-source\"\nslice_id = \"optional-meta-rule\"\n"
    );
    std::fs::write(&meta_path, conditional)?;
    let tight_budget = used.to_string();
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "required-meta",
        "--pack",
        &tight_budget,
        "--no-track",
    ]);
    assert!(
        !output.success,
        "a loaded dependent must keep its prerequisite"
    );
    fixture.assert_output_contains(&output, "omitted that prerequisite");
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "required-meta",
        "--pack",
        "500",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load both conditional slices with enough budget");
    let result = output.json();
    let content = result["data"]["content"].as_str().unwrap();
    assert!(content.contains("REQUIRED_META_PAYLOAD"));
    assert!(content.contains("OPTIONAL_PREREQUISITE_PAYLOAD"));
    Ok(())
}

mod meta_source_resolution {
    use super::{E2EFixture, Result};
    use ms::core::overlay::{OverlayModification, SkillOverlay};
    use ms::core::skill::{IncludePosition, IncludeTarget, SkillInclude};
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
    use ms::meta_skills::{
        MetaDisclosureLevel, MetaSkillDoc, MetaSkillHeader, MetaSkillSliceRef, PinStrategy,
    };

    fn source_spec(id: &str, blocks: &[(&str, &str)]) -> SkillSpec {
        let mut spec = SkillSpec::new(id, id);
        spec.metadata.description = format!("Canonical source {id}");
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: blocks
                .iter()
                .map(|(id, content)| SkillBlock {
                    id: (*id).into(),
                    block_type: BlockType::Rule,
                    content: (*content).into(),
                })
                .collect(),
        });
        spec
    }

    fn index_spec(fixture: &mut E2EFixture, spec: &SkillSpec) -> Result<()> {
        let path = fixture.root.join(format!("package-{}", spec.metadata.id));
        std::fs::create_dir_all(&path)?;
        std::fs::write(
            path.join("SKILL.md"),
            ms::core::spec_lens::compile_markdown(spec),
        )?;
        std::fs::write(
            path.join("skill.spec.json"),
            serde_json::to_string_pretty(spec)?,
        )?;
        let output = fixture.run_ms(&["--robot", "index", path.to_str().unwrap()]);
        fixture.assert_success(&output, "index canonical source");
        assert_eq!(output.json()["status"], "ok");
        Ok(())
    }

    fn source_ref(skill_id: &str, ids: &[&str], required: bool) -> MetaSkillSliceRef {
        MetaSkillSliceRef {
            skill_id: skill_id.into(),
            slice_ids: ids.iter().map(|id| (*id).into()).collect(),
            level: Some(MetaDisclosureLevel::Deep),
            priority: if required { 10 } else { 1 },
            required,
            conditions: vec![],
        }
    }

    fn write_meta(fixture: &E2EFixture, slices: Vec<MetaSkillSliceRef>) -> Result<()> {
        let definition = MetaSkillDoc {
            meta_skill: MetaSkillHeader {
                id: "resolution-kit".into(),
                name: "Resolution Kit".into(),
                description: "Load effective source guidance".into(),
                pin_strategy: PinStrategy::LocalInstalled,
                metadata: Default::default(),
                min_context_tokens: 0,
                recommended_context_tokens: 2000,
            },
            slices,
        };
        let path = fixture.ms_root.join("meta-skills");
        std::fs::create_dir_all(&path)?;
        std::fs::write(
            path.join("resolution-kit.toml"),
            toml::to_string_pretty(&definition).expect("serialize meta-skill"),
        )?;
        Ok(())
    }

    #[test]
    fn test_dependency_ranges_gate_full_packed_and_meta_disclosure() -> Result<()> {
        let mut fixture = E2EFixture::new("dependency_range_disclosure");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let spec = source_spec(
            "versioned-source",
            &[
                ("always", "UNCONDITIONAL_VERSION_GUIDANCE"),
                (
                    "legacy",
                    "::: if package:next < 16.0.0 :::\nLEGACY_VERSION_GUIDANCE\n::: endif :::",
                ),
                (
                    "modern",
                    "::: if package:next >= 16.0.0 :::\nMODERN_VERSION_GUIDANCE\n::: endif :::",
                ),
            ],
        );
        index_spec(&mut fixture, &spec)?;
        write_meta(&fixture, vec![source_ref("versioned-source", &[], true)])?;

        for (requirement, exact, legacy, modern) in [
            ("<16.0.0", None, true, false),
            ("^16 || ^17", None, false, true),
            ("^15 || ^16", None, false, false),
            ("file:../next-16.0.0", None, false, false),
            ("^15 || ^16", Some("next=16.1.0"), false, true),
            ("^15 || ^16", Some("next=15.3.2"), true, false),
            ("^16", Some("next=15.3.2"), true, false),
        ] {
            std::fs::write(
                fixture.root.join("package.json"),
                serde_json::to_string(&serde_json::json!({
                    "dependencies": {"next": requirement}
                }))?,
            )?;
            for mut args in [
                vec![
                    "--robot",
                    "load",
                    "versioned-source",
                    "--full",
                    "--no-track",
                ],
                vec![
                    "--robot",
                    "load",
                    "versioned-source",
                    "--pack",
                    "2000",
                    "--no-track",
                ],
                vec![
                    "--robot",
                    "load",
                    "resolution-kit",
                    "--pack",
                    "2000",
                    "--no-track",
                ],
            ] {
                if let Some(version) = exact {
                    args.extend([
                        "--package-version",
                        version,
                        "--package-version",
                        "@org/lib=1.2.3",
                    ]);
                }
                let output = fixture.run_ms(&args);
                fixture.assert_success(&output, "disclose only guaranteed version guidance");
                let result = output.json();
                let content = result["data"]["content"].as_str().unwrap();
                assert!(content.contains("UNCONDITIONAL_VERSION_GUIDANCE"));
                assert_eq!(
                    content.contains("LEGACY_VERSION_GUIDANCE"),
                    legacy,
                    "{requirement} with {args:?}: {content}"
                );
                assert_eq!(
                    content.contains("MODERN_VERSION_GUIDANCE"),
                    modern,
                    "{requirement} with {args:?}: {content}"
                );
            }
        }
        for invalid in [
            vec!["--package-version", "next=^16"],
            vec![
                "--package-version",
                "next=16.1.0",
                "--package-version",
                "next=15.3.2",
            ],
        ] {
            let mut args = vec!["--robot", "load", "versioned-source", "--full"];
            args.extend(invalid);
            assert!(!fixture.run_ms(&args).success, "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn test_meta_load_uses_inheritance_includes_overlays_and_source_predicates() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_effective_source");
        let output = fixture.init();
        fixture.assert_success(&output, "init");

        let parent = source_spec(
            "kit-parent",
            &[("inherited-rule", "ORIGINAL_PARENT_GUIDANCE")],
        );
        let included = source_spec(
            "kit-included",
            &[(
                "included-rule",
                "::: if file:enabled.flag :::\nINCLUDED_GUIDANCE\n::: endif :::",
            )],
        );
        let mut child = source_spec(
            "kit-child",
            &[
                (
                    "enabled-rule",
                    "::: if file:enabled.flag :::\nENABLED_GUIDANCE\n::: endif :::",
                ),
                (
                    "disabled-rule",
                    "::: if file:absent.flag :::\nINAPPLICABLE_GUIDANCE\n::: endif :::",
                ),
            ],
        );
        child.extends = Some(parent.metadata.id.clone());
        child.includes.push(SkillInclude {
            skill: included.metadata.id.clone(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: Some("[Included] ".into()),
            sections: None,
            position: IncludePosition::Append,
        });
        index_spec(&mut fixture, &parent)?;
        index_spec(&mut fixture, &included)?;
        index_spec(&mut fixture, &child)?;
        let inactive = fixture.run_ms(&["--robot", "load", "kit-child", "--full", "--no-track"]);
        fixture.assert_success(&inactive, "load an inactive prefixed include");
        let inactive = inactive.json();
        let inactive_content = inactive["data"]["content"].as_str().unwrap();
        assert!(!inactive_content.contains("INCLUDED_GUIDANCE"));
        assert!(!inactive_content.contains("ENABLED_GUIDANCE"));
        std::fs::write(fixture.root.join("enabled.flag"), "enabled")?;

        let overlays = fixture.ms_root.join("overlays");
        std::fs::create_dir_all(&overlays)?;
        let overlay = SkillOverlay {
            id: "kit-overlay".into(),
            skill_id: "kit-child".into(),
            priority: 1,
            conditions: vec![],
            modifications: vec![OverlayModification::ReplaceBlock {
                block_id: "inherited-rule".into(),
                content: "EFFECTIVE_PARENT_GUIDANCE".into(),
            }],
        };
        std::fs::write(
            overlays.join("kit.json"),
            serde_json::to_string_pretty(&overlay)?,
        )?;
        std::fs::write(overlays.join("broken.json"), "{invalid json")?;

        write_meta(
            &fixture,
            vec![
                source_ref(
                    "kit-child",
                    &[
                        "inherited-rule",
                        "included-rule",
                        "enabled-rule",
                        "disabled-rule",
                    ],
                    true,
                ),
                source_ref("kit-child", &["included-rule"], false),
            ],
        )?;
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            "2000",
            "--no-track",
        ]);
        fixture.assert_success(&output, "load effective meta-skill source");
        let result = output.json();
        let content = result["data"]["content"].as_str().expect("meta content");
        for expected in [
            "EFFECTIVE_PARENT_GUIDANCE",
            "INCLUDED_GUIDANCE",
            "ENABLED_GUIDANCE",
        ] {
            assert!(content.contains(expected), "{expected} missing: {content}");
        }
        assert!(!content.contains("ORIGINAL_PARENT_GUIDANCE"));
        assert!(!content.contains("INAPPLICABLE_GUIDANCE"));
        assert!(!content.contains(":::"));
        assert_eq!(content.matches("INCLUDED_GUIDANCE").count(), 1);
        assert!(content.contains("[Included] INCLUDED_GUIDANCE"));
        assert_eq!(result["data"]["slices_loaded"], 3);
        assert_eq!(result["data"]["slices_skipped"], 1);
        assert_eq!(
            result["data"]["tokens_used"].as_u64().unwrap() as usize,
            content.len().div_ceil(4)
        );
        assert!(
            result["warnings"]
                .as_array()
                .expect("source diagnostics")
                .iter()
                .any(|warning| warning.as_str().unwrap().contains("broken.json"))
        );

        let ordinary = fixture.run_ms(&["--robot", "load", "kit-child", "--full", "--no-track"]);
        fixture.assert_success(&ordinary, "load the same source directly");
        let ordinary = ordinary.json();
        let ordinary_content = ordinary["data"]["content"].as_str().unwrap();
        for expected in [
            "EFFECTIVE_PARENT_GUIDANCE",
            "INCLUDED_GUIDANCE",
            "ENABLED_GUIDANCE",
        ] {
            assert!(ordinary_content.contains(expected));
        }
        assert!(!ordinary_content.contains("INAPPLICABLE_GUIDANCE"));
        assert!(ordinary_content.contains("[Included] INCLUDED_GUIDANCE"));
        Ok(())
    }

    #[test]
    fn test_canonical_index_rejects_malformed_conditional_scopes() -> Result<()> {
        let mut fixture = E2EFixture::new("canonical_conditional_validation");
        let output = fixture.init();
        fixture.assert_success(&output, "init");

        for (id, body, diagnostic) in [
            (
                "multiple-scopes",
                "::: if file:absent.flag :::\nHIDDEN\n::: endif :::\n::: if file:present.flag :::\nVISIBLE\n::: endif :::",
                "multiple conditional scopes",
            ),
            (
                "nested-scopes",
                "::: if file:outer.flag :::\n::: if file:inner.flag :::\nHIDDEN\n::: endif :::\n::: endif :::",
                "nested conditional scopes",
            ),
            (
                "unknown-scope",
                "::: if unsupported:flag :::\nHIDDEN\n::: endif :::",
                "invalid conditional predicate",
            ),
            (
                "unclosed-scope",
                "::: if file:absent.flag :::\nHIDDEN",
                "unterminated conditional block",
            ),
        ] {
            let spec = source_spec(id, &[("guarded", body)]);
            let path = fixture.root.join(id);
            std::fs::create_dir_all(&path)?;
            std::fs::write(
                path.join("SKILL.md"),
                ms::core::spec_lens::compile_markdown(&spec),
            )?;
            std::fs::write(
                path.join("skill.spec.json"),
                serde_json::to_string_pretty(&spec)?,
            )?;
            let output = fixture.run_ms(&["--robot", "index", path.to_str().unwrap()]);
            let result = output.json();
            assert_eq!(result["status"], "partial", "{id}: {result}");
            assert_eq!(result["indexed"], 0);
            let error = result["errors"][0]["error"].as_str().unwrap();
            assert!(error.contains(diagnostic), "{id}: {error}");
            assert!(error.contains("guarded"), "{id}: {error}");
        }
        Ok(())
    }

    #[test]
    fn test_effective_overlay_scopes_are_validated_for_direct_and_meta_loads() -> Result<()> {
        fn write_overlay(fixture: &E2EFixture, content: &str) -> Result<()> {
            let overlay = SkillOverlay {
                id: "scope-overlay".into(),
                skill_id: "overlay-source".into(),
                priority: 1,
                conditions: vec![],
                modifications: vec![OverlayModification::ReplaceBlock {
                    block_id: "guarded".into(),
                    content: content.into(),
                }],
            };
            let path = fixture.ms_root.join("overlays");
            std::fs::create_dir_all(&path)?;
            std::fs::write(
                path.join("scope.json"),
                serde_json::to_string_pretty(&overlay)?,
            )?;
            Ok(())
        }

        let mut fixture = E2EFixture::new("effective_scope_validation");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        index_spec(
            &mut fixture,
            &source_spec("overlay-source", &[("guarded", "ORIGINAL_GUIDANCE")]),
        )?;
        index_spec(
            &mut fixture,
            &source_spec("safe-source", &[("safe", "SAFE_GUIDANCE")]),
        )?;
        write_meta(
            &fixture,
            vec![source_ref("overlay-source", &["guarded"], true)],
        )?;
        std::fs::write(fixture.root.join("present.flag"), "present")?;

        for (body, diagnostic) in [
            (
                "::: if file:absent.flag :::\nMUST_NOT_ESCAPE\n::: endif :::\n::: if file:present.flag :::\nVISIBLE\n::: endif :::",
                "multiple conditional scopes",
            ),
            (
                "::: if unsupported:flag :::\nMUST_NOT_ESCAPE\n::: endif :::",
                "invalid conditional predicate",
            ),
        ] {
            write_overlay(&fixture, body)?;
            for target in ["overlay-source", "resolution-kit"] {
                let output = fixture.run_ms(&["--robot", "load", target, "--full", "--no-track"]);
                assert!(
                    !output.success,
                    "malformed effective scope loaded: {target}"
                );
                fixture.assert_output_contains(&output, diagnostic);
                assert!(!output.stdout.contains("MUST_NOT_ESCAPE"));
            }
        }

        write_meta(
            &fixture,
            vec![
                source_ref("safe-source", &["safe"], true),
                source_ref("overlay-source", &["guarded"], false),
            ],
        )?;
        let optional = fixture.run_ms(&["--robot", "load", "resolution-kit", "--no-track"]);
        fixture.assert_success(&optional, "skip a malformed optional source");
        let result = optional.json();
        let content = result["data"]["content"].as_str().unwrap();
        assert!(content.contains("SAFE_GUIDANCE"));
        assert!(!content.contains("MUST_NOT_ESCAPE"));
        assert_eq!(result["data"]["slices_skipped"], 1);

        let literal =
            "~~~markdown\n::: if unsupported:example :::\nLITERAL_GUIDANCE\n::: endif :::\n~~~";
        write_overlay(&fixture, literal)?;
        write_meta(
            &fixture,
            vec![source_ref("overlay-source", &["guarded"], true)],
        )?;
        for target in ["overlay-source", "resolution-kit"] {
            let output = fixture.run_ms(&["--robot", "load", target, "--full", "--no-track"]);
            fixture.assert_success(&output, "keep directive-shaped fenced examples literal");
            let result = output.json();
            assert!(
                result["data"]["content"]
                    .as_str()
                    .unwrap()
                    .contains(literal)
            );
        }
        Ok(())
    }

    #[test]
    fn test_meta_load_expands_prerequisites_and_fails_closed_on_invalid_closures() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_slice_dependencies");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let spec = source_spec(
            "kit-dependencies",
            &[
                ("base", "BASE_GUIDANCE"),
                ("middle", "::: requires base :::\nMIDDLE_GUIDANCE"),
                ("step", "::: requires middle :::\nFINAL_GUIDANCE"),
                ("missing", "::: requires not-installed :::\nINVALID_MISSING"),
                ("cycle-a", "::: requires cycle-b :::\nINVALID_CYCLE_A"),
                ("cycle-b", "::: requires cycle-a :::\nINVALID_CYCLE_B"),
                (
                    "inactive",
                    "::: if file:absent.flag :::\nINACTIVE_PREREQUISITE\n::: endif :::",
                ),
                ("blocked", "::: requires inactive :::\nINVALID_BLOCKED"),
            ],
        );
        index_spec(&mut fixture, &spec)?;
        write_meta(
            &fixture,
            vec![
                source_ref("kit-dependencies", &["base"], false),
                source_ref("kit-dependencies", &["step"], true),
            ],
        )?;
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            "2000",
            "--no-track",
        ]);
        fixture.assert_success(&output, "load transitive prerequisite closure");
        let result = output.json();
        let content = result["data"]["content"].as_str().unwrap();
        let base = content.find("BASE_GUIDANCE").expect("base prerequisite");
        let middle = content
            .find("MIDDLE_GUIDANCE")
            .expect("middle prerequisite");
        let step = content.find("FINAL_GUIDANCE").expect("selected slice");
        assert!(base < middle && middle < step, "{content}");
        assert_eq!(content.matches("BASE_GUIDANCE").count(), 1);
        assert_eq!(result["data"]["slices_loaded"], 3);
        let used = result["data"]["tokens_used"].as_u64().unwrap() as usize;
        assert_eq!(used, content.len().div_ceil(4));
        let tight = (used - 1).to_string();
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            &tight,
            "--no-track",
        ]);
        assert!(!output.success, "required prerequisites must fit too");
        assert!(!output.stdout.contains("FINAL_GUIDANCE"));

        for (slice_id, diagnostic) in [
            ("missing", "requires missing slice"),
            ("cycle-a", "dependency cycle"),
            ("blocked", "requires inactive slice"),
        ] {
            write_meta(
                &fixture,
                vec![source_ref("kit-dependencies", &[slice_id], true)],
            )?;
            let output = fixture.run_ms(&["--robot", "load", "resolution-kit", "--no-track"]);
            assert!(!output.success, "invalid required closure {slice_id}");
            fixture.assert_output_contains(&output, diagnostic);

            write_meta(
                &fixture,
                vec![
                    source_ref("kit-dependencies", &[slice_id], false),
                    source_ref("kit-dependencies", &["step"], true),
                ],
            )?;
            let output = fixture.run_ms(&["--robot", "load", "resolution-kit", "--no-track"]);
            fixture.assert_success(&output, "skip invalid optional closure");
            let result = output.json();
            let content = result["data"]["content"].as_str().unwrap();
            assert!(content.contains("FINAL_GUIDANCE"));
            assert!(!content.contains("INVALID_"));
            assert_eq!(result["data"]["slices_skipped"], 1);
        }
        Ok(())
    }

    #[test]
    fn test_meta_load_omits_optional_fragments_when_prerequisites_do_not_fit() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_optional_closure_budget");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let large_prerequisite = "LONG_PREREQUISITE ".repeat(300);
        let spec = source_spec(
            "kit-optional",
            &[
                ("independent", "REQUIRED_INDEPENDENT_GUIDANCE"),
                ("large", &large_prerequisite),
                ("optional", "::: requires large :::\nOPTIONAL_DEPENDENT"),
            ],
        );
        index_spec(&mut fixture, &spec)?;
        write_meta(
            &fixture,
            vec![source_ref("kit-optional", &["independent"], true)],
        )?;
        let output = fixture.run_ms(&["--robot", "load", "resolution-kit", "--no-track"]);
        fixture.assert_success(&output, "measure required content budget");
        let used = output.json()["data"]["tokens_used"].as_u64().unwrap();
        let budget = (used + 50).to_string();

        write_meta(
            &fixture,
            vec![
                source_ref("kit-optional", &["independent"], true),
                source_ref("kit-optional", &["optional"], false),
            ],
        )?;
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            &budget,
            "--no-track",
        ]);
        fixture.assert_success(&output, "retain only complete optional closures");
        let result = output.json();
        let content = result["data"]["content"].as_str().unwrap();
        assert!(content.contains("REQUIRED_INDEPENDENT_GUIDANCE"));
        assert!(!content.contains("OPTIONAL_DEPENDENT"));
        assert!(!content.contains("LONG_PREREQUISITE"));
        assert_eq!(result["data"]["slices_loaded"], 1);
        assert_eq!(result["data"]["slices_skipped"], 2);
        assert_eq!(result["data"]["tokens_used"].as_u64().unwrap(), used);
        Ok(())
    }

    #[test]
    fn test_meta_contract_combines_coverage_and_preserves_active_policies() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_contract_collective_coverage");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let mut source = source_spec(
            "contract-source",
            &[
                ("ship", "SHIP_GUIDANCE"),
                ("preflight", "PREFLIGHT_CHECK"),
                (
                    "policy-approval",
                    "::: requires preflight :::\nAPPROVAL_REQUIRED",
                ),
                (
                    "policy-inactive",
                    "::: if file:absent.flag :::\nINACTIVE_POLICY_MUST_STAY_OUT\n::: endif :::",
                ),
            ],
        );
        source.sections[0].blocks[1].block_type = BlockType::Command;
        let mut cautions = source_spec("contract-cautions", &[("warning", "CAUTION_GUIDANCE")]);
        cautions.sections[0].blocks[0].block_type = BlockType::Pitfall;
        index_spec(&mut fixture, &source)?;
        index_spec(&mut fixture, &cautions)?;
        write_meta(
            &fixture,
            vec![
                source_ref("contract-source", &["ship"], true),
                source_ref("contract-cautions", &["warning"], false),
            ],
        )?;
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            "1000",
            "--contract",
            "debug",
            "--no-track",
        ]);
        fixture.assert_success(&output, "satisfy debug coverage across source skills");
        let result = output.json();
        let content = result["data"]["content"].as_str().unwrap();
        for expected in [
            "SHIP_GUIDANCE",
            "PREFLIGHT_CHECK",
            "APPROVAL_REQUIRED",
            "CAUTION_GUIDANCE",
        ] {
            assert!(content.contains(expected), "missing {expected}: {content}");
        }
        assert!(!content.contains("INACTIVE_POLICY_MUST_STAY_OUT"));
        assert!(!content.contains(":::"));
        assert_eq!(result["data"]["slices_loaded"], 4);
        let used = result["data"]["tokens_used"].as_u64().unwrap() as usize;
        assert_eq!(used, content.len().div_ceil(4));
        assert!(used <= 1000);

        let too_small = (used - 1).to_string();
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            &too_small,
            "--contract",
            "debug",
            "--no-track",
        ]);
        assert!(!output.success, "required contract and policies must fit");
        assert!(!output.stdout.contains("SHIP_GUIDANCE"));

        std::fs::write(
            fixture.ms_root.join("contracts.json"),
            serde_json::to_string_pretty(&serde_json::json!([{
                "id": "inactive-policy",
                "description": "Must not reactivate context-filtered content",
                "required_groups": [],
                "mandatory_slices": ["contract-source:policy-inactive"]
            }]))?,
        )?;
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            "1000",
            "--contract-id",
            "inactive-policy",
            "--no-track",
        ]);
        assert!(!output.success);
        fixture.assert_output_contains(&output, "missing or inactive");
        assert!(!output.stdout.contains("INACTIVE_POLICY_MUST_STAY_OUT"));
        Ok(())
    }

    #[test]
    fn test_meta_contract_namespaces_ids_and_uses_source_tag_weights() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_contract_ids_and_weights");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let alpha = source_spec("alpha", &[("shared", "ALPHA_PAYLOAD")]);
        let mut bravo = source_spec("bravo", &[("shared", "BRAVO_PAYLOAD")]);
        bravo.metadata.tags.push("preferred".into());
        index_spec(&mut fixture, &alpha)?;
        index_spec(&mut fixture, &bravo)?;
        write_meta(
            &fixture,
            vec![
                source_ref("alpha", &["shared"], false),
                source_ref("bravo", &["shared"], false),
            ],
        )?;
        std::fs::write(
            fixture.ms_root.join("contracts.json"),
            serde_json::to_string_pretty(&serde_json::json!([
                {
                    "id": "pick-alpha",
                    "description": "Require one exact source block",
                    "required_groups": ["rules"],
                    "mandatory_slices": ["alpha:shared"],
                    "max_per_group": 1
                },
                {
                    "id": "weighted",
                    "description": "Choose the source with the preferred tag",
                    "required_groups": [],
                    "mandatory_slices": [],
                    "max_per_group": 1,
                    "tag_weights": {"preferred": 5.0}
                },
                {
                    "id": "ambiguous",
                    "description": "A shared bare block ID must be rejected",
                    "required_groups": [],
                    "mandatory_slices": ["shared"]
                },
                {
                    "id": "missing",
                    "description": "Unavailable mandatory content must fail closed",
                    "required_groups": [],
                    "mandatory_slices": ["alpha:absent"]
                }
            ]))?,
        )?;
        for (contract, expected, excluded) in [
            ("pick-alpha", "ALPHA_PAYLOAD", "BRAVO_PAYLOAD"),
            ("weighted", "BRAVO_PAYLOAD", "ALPHA_PAYLOAD"),
        ] {
            let output = fixture.run_ms(&[
                "--robot",
                "load",
                "resolution-kit",
                "--pack",
                "1000",
                "--contract-id",
                contract,
                "--no-track",
            ]);
            fixture.assert_success(&output, "apply cross-source contract constraints");
            let result = output.json();
            let content = result["data"]["content"].as_str().unwrap();
            assert!(content.contains(expected));
            assert!(!content.contains(excluded));
            assert_eq!(result["data"]["slices_loaded"], 1);
        }
        for (contract, diagnostic) in [
            ("ambiguous", "ambiguous mandatory slice"),
            ("missing", "missing or inactive slice"),
        ] {
            let output = fixture.run_ms(&[
                "--robot",
                "load",
                "resolution-kit",
                "--pack",
                "1000",
                "--contract-id",
                contract,
                "--no-track",
            ]);
            assert!(!output.success);
            fixture.assert_output_contains(&output, diagnostic);
        }
        Ok(())
    }

    #[test]
    fn test_meta_optional_source_can_drop_but_cannot_lose_its_policy() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_optional_source_policy");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let large_policy = "REQUIRED_SAFETY_TEXT ".repeat(200);
        let optional = source_spec(
            "optional-source",
            &[
                ("step", "UNSAFE_WITHOUT_POLICY"),
                ("policy-safety", &large_policy),
            ],
        );
        let required = source_spec("foundation", &[("rule", "FOUNDATION_GUIDANCE")]);
        index_spec(&mut fixture, &optional)?;
        index_spec(&mut fixture, &required)?;
        write_meta(
            &fixture,
            vec![
                source_ref("optional-source", &["step"], false),
                source_ref("missing-source", &["unknown"], false),
                source_ref("foundation", &["rule"], true),
            ],
        )?;
        for contracted in [false, true] {
            let mut args = vec![
                "--robot",
                "load",
                "resolution-kit",
                "--pack",
                "150",
                "--no-track",
            ];
            if contracted {
                args.extend(["--contract", "complete"]);
            }
            let output = fixture.run_ms(&args);
            fixture.assert_success(&output, "skip optional source with unaffordable policies");
            let result = output.json();
            let content = result["data"]["content"].as_str().unwrap();
            assert!(content.contains("FOUNDATION_GUIDANCE"));
            assert!(!content.contains("UNSAFE_WITHOUT_POLICY"));
            assert!(!content.contains("REQUIRED_SAFETY_TEXT"));
            assert_eq!(result["data"]["slices_loaded"], 1);
            assert_eq!(
                result["data"]["tokens_used"].as_u64().unwrap() as usize,
                content.len().div_ceil(4)
            );
        }
        Ok(())
    }

    #[test]
    fn test_meta_contract_preserves_repeated_conditional_prerequisites() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_contract_conditional_prerequisite");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let source = source_spec(
            "conditional-source",
            &[
                ("preflight", "PREFLIGHT_GUIDANCE"),
                ("step", "::: requires preflight :::\nDEPENDENT_GUIDANCE"),
            ],
        );
        index_spec(&mut fixture, &source)?;
        let mut dependent = source_ref("conditional-source", &["step"], true);
        dependent
            .conditions
            .push(ms::meta_skills::SliceCondition::DependsOn {
                skill_id: "conditional-source".into(),
                slice_id: "preflight".into(),
            });
        write_meta(
            &fixture,
            vec![
                source_ref("conditional-source", &["preflight"], false),
                dependent,
            ],
        )?;
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            "1000",
            "--contract",
            "complete",
            "--no-track",
        ]);
        fixture.assert_success(&output, "preserve the previously selected prerequisite");
        let result = output.json();
        let content = result["data"]["content"].as_str().unwrap();
        assert!(content.contains("PREFLIGHT_GUIDANCE"));
        assert!(content.contains("DEPENDENT_GUIDANCE"));
        assert_eq!(result["data"]["slices_loaded"], 2);
        Ok(())
    }

    #[test]
    fn test_meta_contract_does_not_apply_root_conditions_to_policy_prerequisites() -> Result<()> {
        let mut fixture = E2EFixture::new("meta_contract_policy_condition_scope");
        let output = fixture.init();
        fixture.assert_success(&output, "init");
        let source = source_spec(
            "policy-source",
            &[
                ("preflight", "PREFLIGHT_GUIDANCE"),
                (
                    "policy-approval",
                    "::: requires preflight :::\nAPPROVAL_POLICY",
                ),
                ("step", "DEPENDENT_GUIDANCE"),
            ],
        );
        index_spec(&mut fixture, &source)?;
        let mut dependent = source_ref("policy-source", &["step"], true);
        dependent
            .conditions
            .push(ms::meta_skills::SliceCondition::DependsOn {
                skill_id: "policy-source".into(),
                slice_id: "policy-approval".into(),
            });
        write_meta(
            &fixture,
            vec![
                source_ref("policy-source", &["policy-approval"], false),
                dependent,
            ],
        )?;
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "resolution-kit",
            "--pack",
            "1000",
            "--contract",
            "complete",
            "--no-track",
        ]);
        fixture.assert_success(&output, "preserve the policy prerequisite DAG");
        let result = output.json();
        let content = result["data"]["content"].as_str().unwrap();
        for expected in [
            "PREFLIGHT_GUIDANCE",
            "APPROVAL_POLICY",
            "DEPENDENT_GUIDANCE",
        ] {
            assert!(content.contains(expected), "missing {expected}: {content}");
        }
        assert_eq!(result["data"]["slices_loaded"], 3);
        Ok(())
    }
}

/// A pack grows with its budget up to the whole skill. Ten prose sections are
/// all one kind of slice; the default per-group cap only orders the first
/// selection, while an explicit `--max-per-group` stays a hard limit.
#[test]
fn test_load_pack_grows_with_the_budget() -> Result<()> {
    let mut fixture = E2EFixture::new("load_pack_grows_with_the_budget");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let mut skill = String::from("# Long Skill\n\nA procedure in ten steps.\n");
    for step in 1..=10 {
        skill.push_str(&format!(
            "\n## Step {step}\n\nStepmarker{step}x explains step {step} of the procedure in a sentence long enough to count.\n"
        ));
    }
    fixture.create_skill("long-skill", &skill)?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    let mut load = |extra: &[&str]| {
        let mut args = vec!["--robot", "load", "long-skill", "--no-track"];
        args.extend_from_slice(extra);
        let output = fixture.run_ms(&args);
        fixture.assert_success(&output, "load --pack");
        let steps = (1..=10)
            .filter(|step| output.stdout.contains(&format!("Stepmarker{step}x")))
            .count();
        let tokens = output.json()["data"]["token_count"].as_u64().unwrap_or(0);
        (steps, tokens)
    };
    let (small_steps, small_tokens) = load(&["--pack", "200"]);
    let (large_steps, large_tokens) = load(&["--pack", "5000"]);
    let (capped_steps, _) = load(&["--pack", "5000", "--max-per-group", "2"]);

    assert!(small_steps < 10, "a 200-token pack holds part of the skill");
    assert_eq!(large_steps, 10, "a 5000-token pack holds every step");
    assert!(
        large_tokens > small_tokens,
        "{large_tokens} tokens at 5000 vs {small_tokens} at 200"
    );
    assert!(
        capped_steps <= 2,
        "an explicit cap of 2 keeps {capped_steps} steps"
    );
    Ok(())
}
