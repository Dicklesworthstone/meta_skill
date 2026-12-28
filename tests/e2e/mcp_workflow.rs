//! E2E Scenario: MCP Server Workflow
//!
//! Tests the Model Context Protocol server functionality including:
//! - Server startup and shutdown
//! - Protocol compliance (JSON-RPC 2.0)
//! - All MCP tools (search, load, list, show, doctor, lint, etc.)
//! - Output safety (no ANSI escape codes)
//! - Error handling

use super::fixture::E2EFixture;
use ms::error::Result;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
mod mining {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn server(fixture: &mut E2EFixture) -> Result<McpClient> {
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "init");
        let ignored = fixture.run_ms(&["--robot", "mark", "skipped", "--ignore"]);
        fixture.assert_success(&ignored, "ignore one source");
        let cass = fixture.root.join("catalog");
        let dcg = fixture.root.join("guard");
        fs::write(
            &cass,
            r#"#!/bin/sh
case "$1" in
    --version) echo 'cass 0.9.0' ;;
    search)
        if test -f projects.json; then cat projects.json; exit 0; fi
        echo '{"hits":[{"source_path":"/sessions/alpha.jsonl","workspace":"/projects/release-engineering"},{"source_path":"/sessions/alpha.jsonl","session_id":"alias","workspace":"/projects/release-engineering"},{"source_path":"/sessions/skipped.jsonl","workspace":"/projects/release-engineering"}],"_meta":{"next_cursor":null}}' ;;
    export)
        echo "$2" >> exports
        if test -f projects.json; then
            case "$2" in
                /sessions/alpha/run.jsonl) cat alpha.json ;;
                /sessions/beta/run.jsonl) cat beta.json ;;
                *) exit 4 ;;
            esac
            exit $?
        fi
        test "$2" = /sessions/alpha.jsonl || exit 4
        if test -f delay-first-export && test ! -f retried; then
            touch retried
            exec sleep 4
        fi
        if test -f live-source.json; then cat live-source.json; exit 0; fi
        echo '[{"role":"assistant","content":"Check the workspace.","tool_calls":[{"id":"check","name":"Bash","arguments":{"command":"cargo test --workspace"}}]}]' ;;
    *) exit 3 ;;
esac
"#,
        )?;
        fs::write(
            &dcg,
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'dcg 0.0.0'; exit 0; fi
echo '{"decision":"allow","reason":"test"}'
"#,
        )?;
        for path in [&cass, &dcg] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        let mut client = McpClient::spawn_with_env(
            fixture,
            false,
            &[
                ("MS_CASS_PATH", cass.to_str().unwrap()),
                ("MS_SAFETY_DCG_BIN", dcg.to_str().unwrap()),
            ],
        )?;
        assert!(client.initialize()?.is_success());
        Ok(client)
    }

    fn suggest(client: &mut McpClient) -> Result<Value> {
        let result = client.call_tool("coverage", json!({"view":"suggest","min_sessions":1}))?;
        assert!(!result.tool_is_error(), "{}", result.raw);
        Ok(serde_json::from_str(result.tool_text().unwrap())?)
    }

    fn small_build(report: &Value) -> Value {
        let mut args = report["topics"][0]["build_arguments"].clone();
        assert_eq!(args["source_paths"], json!(["/sessions/alpha.jsonl"]));
        args["min_sessions"] = json!(1);
        args["min_patterns"] = json!(1);
        args["min_confidence"] = json!(0.1);
        args["min_session_quality"] = json!(0.0);
        args
    }

    #[test]
    fn publish_selected_sources_and_load_from_the_same_server() -> Result<()> {
        let mut fixture = E2EFixture::new("mcp_build_publish");
        let mut client = server(&mut fixture)?;
        let args = small_build(&suggest(&mut client)?);
        for forbidden in [
            json!({"query":"x","output":"/tmp/output"}),
            json!({"query":"x","cass_path":"external"}),
            json!({"query":"x","no_redact":true}),
            json!({"query":"x","no_injection_filter":true}),
            json!({"query":"x","source_paths":[]}),
            json!({"query":"x","duration_seconds":0}),
            json!({"resume":"../../bad"}),
        ] {
            assert!(client.call_tool("build", forbidden)?.tool_is_error());
        }
        let result = client.call_tool("build", args.clone())?;
        assert!(!result.tool_is_error(), "{}", result.raw);
        let built: Value = serde_json::from_str(result.tool_text().unwrap())?;
        assert_eq!(built["status"], "complete");
        assert_eq!(built["skill_id"], args["name"]);
        assert_eq!(built["sessions_used"], 1);
        assert!(!result.tool_text().unwrap().contains("Check the workspace."));
        let output = fixture
            .ms_root
            .join("builds")
            .join(built["session_id"].as_str().unwrap());
        assert!(output.join("SKILL.md").is_file());
        assert!(output.join("evidence.json").is_file());
        let loaded = client.call_tool("load", json!({"skill":built["skill_id"],"level":"full"}))?;
        assert!(!loaded.tool_is_error(), "{}", loaded.raw);
        assert!(loaded.tool_text().unwrap().contains("cargo test"));
        let searched = client.call_tool("search", json!({"query":"release"}))?;
        assert!(!searched.tool_is_error(), "{}", searched.raw);
        assert!(
            searched
                .tool_text()
                .unwrap()
                .contains(built["skill_id"].as_str().unwrap())
        );
        assert_eq!(suggest(&mut client)?["total_gaps"], 0);
        assert_eq!(
            fs::read_to_string(fixture.root.join("exports"))?,
            "/sessions/alpha.jsonl\n"
        );
        Ok(())
    }

    #[test]
    fn verify_mined_evidence_detects_replaced_command_in_the_same_turn() -> Result<()> {
        let mut fixture = E2EFixture::new("mcp_source_drift");
        let mut client = server(&mut fixture)?;
        let args = small_build(&suggest(&mut client)?);
        let result = client.call_tool("build", args)?;
        assert!(!result.tool_is_error(), "{}", result.raw);
        let built: Value = serde_json::from_str(result.tool_text().unwrap())?;
        let id = &built["skill_id"];
        let request = json!({"action":"verify","skill":id});
        let path = fixture.root.join("live-source.json");
        let mut export = json!([
            {"tool_calls":[{"arguments":{"command":"cargo test --workspace"},"name":"Bash","id":"check"}],
             "content":"Check the workspace.","role":"assistant"},
            {"role":"user","content":"private followup"}
        ]);
        fs::write(&path, serde_json::to_vec(&export)?)?;
        let initial = client.call_tool("evidence", request.clone())?;
        assert!(!initial.tool_is_error(), "{}", initial.raw);
        let audit: Value = serde_json::from_str(initial.tool_text().unwrap())?;
        assert!(audit["verified"].as_u64().unwrap() > 0, "{audit}");
        assert_eq!(audit["verified"], audit["checked"]);
        assert_eq!(audit["citations"][0]["status"], "verified");

        export[0]["tool_calls"][0]["arguments"]["command"] =
            json!("cargo check --features private");
        fs::write(&path, serde_json::to_vec(&export)?)?;
        let altered = client.call_tool("evidence", request)?;
        assert!(altered.tool_is_error(), "{}", altered.raw);
        let failed: Value = serde_json::from_str(altered.tool_text().unwrap())?;
        assert_eq!(failed["changed"], audit["checked"]);
        assert_eq!(failed["failed"], failed["changed"]);
        assert_eq!(failed["citations"][0]["status"], "source_changed");
        let expanded = client.call_tool("evidence", json!({"skill":id,"expand_context":1}))?;
        assert!(expanded.tool_is_error(), "{}", expanded.raw);
        for response in [initial, altered, expanded] {
            assert!(!response.raw.contains("private"));
        }
        Ok(())
    }

    #[test]
    fn interrupted_mcp_build_restarts_from_saved_inputs() -> Result<()> {
        let mut fixture = E2EFixture::new("mcp_build_resume");
        let mut client = server(&mut fixture)?;
        let mut args = small_build(&suggest(&mut client)?);
        fs::write(fixture.root.join("delay-first-export"), b"")?;
        args["duration_seconds"] = json!(1);
        let first = client.call_tool("build", args)?;
        assert!(first.tool_is_error(), "{}", first.raw);
        let timeout: Value = serde_json::from_str(first.tool_text().unwrap())?;
        assert_eq!(timeout["status"], "timeout", "{timeout}");
        let id = &timeout["session_id"];
        let status = client.call_tool("build_status", json!({"session_id": id}))?;
        let report: Value = serde_json::from_str(status.tool_text().unwrap())?;
        let resume = &report["builds"][0]["mcp_build_arguments"];
        assert_eq!(resume, &json!({"resume":id}));
        assert_eq!(*resume, timeout["mcp_build_arguments"]);
        let changed = client.call_tool("build", json!({"resume":id, "query":"different"}))?;
        assert!(changed.tool_is_error());
        let second = client.call_tool("build", resume.clone())?;
        assert!(!second.tool_is_error(), "{}", second.raw);
        let built: Value = serde_json::from_str(second.tool_text().unwrap())?;
        assert_eq!(built["status"], "complete");
        assert_eq!(built["session_id"], *id);
        assert!(
            !fixture
                .ms_root
                .join("checkpoints")
                .join(format!("{}.json", id.as_str().unwrap()))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn reconcile_links_a_native_mcp_load_to_an_observed_test() -> Result<()> {
        let fixture = setup_mcp_fixture("mcp_reconcile")?;
        let cass = fixture.root.join("cass");
        fs::write(
            &cass,
            r#"#!/bin/sh
case "$1" in
    --version) echo 'cass 0.9.0' ;;
    search) echo '{"hits":[{"source_path":"/sessions/ms-reconcile.jsonl"}],"_meta":{"next_cursor":null}}' ;;
    export) test "$2" = /sessions/ms-reconcile.jsonl && cat transcript.json ;;
    *) exit 3 ;;
esac
"#,
        )?;
        fs::set_permissions(&cass, fs::Permissions::from_mode(0o755))?;
        let mut client = McpClient::spawn_with_env(
            &fixture,
            false,
            &[("MS_CASS_PATH", cass.to_str().unwrap())],
        )?;
        assert!(client.initialize()?.is_success());
        let args = json!({"skill":"rust-testing","session_id":"ms-reconcile"});
        let loaded = client.call_tool("load", args.clone())?;
        assert!(!loaded.tool_is_error(), "{}", loaded.raw);
        let receipt: Value = serde_json::from_str(loaded.tool_text().unwrap())?;
        let usage = receipt["usage_id"].as_str().unwrap();
        let transcript = fixture.root.join("transcript.json");
        fs::write(&transcript, b"[]")?;
        let apply = json!({"usage_id":usage,"apply":true});
        let unknown = client.call_tool("reconcile", apply.clone())?;
        let report: Value = serde_json::from_str(unknown.tool_text().unwrap())?;
        assert_eq!(report["status"], "inconclusive");
        assert_eq!(report["recorded"], false);
        fs::write(
            &transcript,
            serde_json::to_vec(&json!([
                {"role":"assistant","tool_calls":[{"name":"mcp__ms__load","id":"l","arguments":args}]},
                {"role":"tool","tool_call_id":"l","content":loaded.raw},
                {"role":"assistant","tool_calls":[{"name":"Bash","id":"t","arguments":{"command":"cargo test"}}]},
                {"role":"tool","tool_call_id":"t","content":"Process exited with code 0\nOutput:\nprivate detail"}
            ]))?,
        )?;
        for invalid in [
            json!({"usage_id":usage,"apply":"true"}),
            json!({"usage_id":usage,"success":true}),
            json!({"usage_id":usage,"cass_path":"elsewhere"}),
        ] {
            assert!(client.call_tool("reconcile", invalid)?.tool_is_error());
        }
        for (args, recorded, replayed) in [
            (json!({"usage_id":usage}), false, false),
            (apply.clone(), true, false),
            (apply, true, true),
        ] {
            let result = client.call_tool("reconcile", args)?;
            assert!(!result.tool_is_error(), "{}", result.raw);
            assert!(!result.raw.contains("private detail"));
            let report: Value = serde_json::from_str(result.tool_text().unwrap())?;
            assert_eq!(report["skill_id"], "rust-testing");
            assert_eq!(report["success"], true, "{report}");
            assert_eq!(report["recorded"], recorded);
            assert_eq!(report["replayed"], replayed);
        }
        Ok(())
    }

    #[test]
    fn cross_project_recipes_select_sources_and_observe_publication() -> Result<()> {
        let mut fixture = E2EFixture::new("mcp_cross_project");
        let mut client = server(&mut fixture)?;
        fs::write(
            fixture.root.join("projects.json"),
            serde_json::to_vec(&json!({
                "hits":[
                    {"source_path":"/sessions/alpha/run.jsonl","workspace":"/projects/alpha"},
                    {"source_path":"/sessions/alpha/run.jsonl","workspace":"/projects/alpha"},
                    {"source_path":"/sessions/beta/run.jsonl","workspace":"/projects/beta"},
                    {"source_path":"/sessions/skipped.jsonl","workspace":"/projects/skipped"}
                ], "_meta":{"next_cursor":null}
            }))?,
        )?;
        for (file, setup) in [("alpha.json", "git status"), ("beta.json", "pwd")] {
            let mut turns = Vec::new();
            for (index, command) in [setup, "cargo fmt --check", "cargo test --workspace"]
                .iter()
                .enumerate()
            {
                let id = format!("call-{index}");
                turns.push(json!({"role":"assistant","tool_calls":[{"name":"Bash","id":id,"arguments":{"command":command}}]}));
                turns.push(json!({"role":"tool","tool_results":[{"tool_call_id":id,"content":"Exit code: 0\nprivate report"}]}));
            }
            fs::write(fixture.root.join(file), serde_json::to_vec(&turns)?)?;
        }
        for bad in [
            json!({"view":"gaps","cass_path":"external"}),
            json!({"view":"patterns","min_projects":0}),
            json!({"view":"summary","min_occurrences":1}),
            json!({"view":"gaps","limit":0}),
            json!({"view":"gaps","min_score":-1}),
        ] {
            assert!(client.call_tool("cross_project", bad)?.tool_is_error());
        }
        let summary = client.call_tool("cross_project", json!({}))?;
        assert!(!summary.tool_is_error(), "{}", summary.raw);
        let report: Value = serde_json::from_str(summary.tool_text().unwrap())?;
        assert_eq!(report["total_projects"], 2);
        assert_eq!(report["total_sessions"], 2);
        assert!(!fixture.root.join("exports").exists());
        let mut build = Value::Null;
        let mut id = Value::Null;
        for view in ["patterns", "gaps"] {
            let response = client.call_tool("cross_project", json!({"view":view}))?;
            assert!(!response.tool_is_error(), "{}", response.raw);
            assert!(!response.raw.contains("private report"));
            let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
            assert_eq!(report["scanned_sessions"], 2);
            let recipe = report[view]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["label"] == "Recipe: cargo fmt → cargo test")
                .unwrap_or_else(|| panic!("missing recipe in {report}"));
            assert_eq!(recipe["occurrences"], 2);
            assert_eq!(recipe["projects"].as_array().unwrap().len(), 2);
            assert!(recipe.get("example").is_none());
            assert!(recipe.get("build_argv").is_none());
            assert_eq!(
                recipe["build_arguments"]["source_paths"],
                json!(["/sessions/alpha/run.jsonl", "/sessions/beta/run.jsonl"])
            );
            if view == "patterns" {
                build = recipe["build_arguments"].clone();
                id = recipe["pattern_id"].clone();
            } else {
                assert_eq!(recipe["build_arguments"], build);
                assert_eq!(recipe["pattern_id"], id);
            }
        }
        assert_eq!(build["pattern_id"], id);
        assert_eq!(build["min_patterns"], 1);
        build["min_sessions"] = json!(2);
        build["min_confidence"] = json!(0.1);
        build["min_session_quality"] = json!(0.0);
        let mut stale = build.clone();
        stale["name"] = json!("missing-recipe");
        stale["pattern_id"] = json!(format!("pattern_{}", "0".repeat(64)));
        let rejected = client.call_tool("build", stale)?;
        assert!(rejected.tool_is_error(), "{}", rejected.raw);
        assert!(
            client
                .call_tool("load", json!({"skill":"missing-recipe"}))?
                .tool_is_error()
        );
        let result = client.call_tool("build", build)?;
        assert!(!result.tool_is_error(), "{}", result.raw);
        let built: Value = serde_json::from_str(result.tool_text().unwrap())?;
        assert_eq!(built["sessions_used"], 2);
        assert_eq!(built["pattern_id"], id);
        let load = client.call_tool("load", json!({"skill":built["skill_id"],"level":"full"}))?;
        assert!(!load.tool_is_error(), "{}", load.raw);
        let contents: Value = serde_json::from_str(load.tool_text().unwrap())?;
        let text = contents["content"].as_str().unwrap();
        assert!(
            text.contains("cargo fmt") && text.contains("cargo test"),
            "{text}"
        );
        assert!(
            !text.contains("git status") && !text.contains("pwd"),
            "{text}"
        );
        let verify = client.call_tool(
            "evidence",
            json!({"action":"verify","skill":built["skill_id"]}),
        )?;
        assert!(!verify.tool_is_error(), "{}", verify.raw);
        let audit: Value = serde_json::from_str(verify.tool_text().unwrap())?;
        assert_eq!(audit["verified"], 4, "{audit}");
        for path in ["/sessions/alpha/run.jsonl", "/sessions/beta/run.jsonl"] {
            assert_eq!(
                audit["citations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|entry| entry["session_id"] == path)
                    .count(),
                2
            );
        }
        let after = client.call_tool("cross_project", json!({"view":"gaps"}))?;
        assert!(!after.tool_is_error(), "{}", after.raw);
        let report: Value = serde_json::from_str(after.tool_text().unwrap())?;
        assert!(
            !report["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|gap| gap["pattern_id"] == id)
        );
        Ok(())
    }

    #[test]
    fn coverage_matches_cli_without_exporting_transcripts() -> Result<()> {
        let mut fixture = E2EFixture::new("mcp_coverage");
        let mut client = server(&mut fixture)?;
        let report = suggest(&mut client)?;
        assert_eq!(report["total_gaps"], 1);
        let item = &report["topics"][0];
        assert_eq!(item["topic"], "release-engineering");
        assert_eq!(item["source_paths"], json!(["/sessions/alpha.jsonl"]));
        let cass = fixture.root.join("catalog");
        let dcg = fixture.root.join("guard");
        let cli = fixture.run_ms_with_env(
            &["--robot", "coverage", "suggest", "--min-sessions", "1"],
            &[
                ("MS_CASS_PATH", cass.to_str().unwrap()),
                ("MS_SAFETY_DCG_BIN", dcg.to_str().unwrap()),
            ],
        );
        fixture.assert_success(&cli, "coverage suggest");
        assert_eq!(cli.json(), report);
        for args in [
            json!({"limit":0}),
            json!({"view":"invalid"}),
            json!({"cass_path":"external"}),
        ] {
            assert!(client.call_tool("coverage", args)?.tool_is_error());
        }
        assert!(!fixture.root.join("exports").exists());
        Ok(())
    }
}

#[test]
fn test_mcp_build_status_discovers_and_validates_saved_builds() -> Result<()> {
    let mut fixture = E2EFixture::new("mcp_build_status");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let output = fixture.root.join("mcp-saved-build");
    let started = fixture.run_ms(&[
        "--robot",
        "build",
        "--guided",
        "--from-cass",
        "durable recovery",
        "--name",
        "mcp-saved-build",
        "--output",
        output.to_str().unwrap(),
    ]);
    fixture.assert_success(&started, "create guided checkpoint");
    let started = started.json();
    let id = started["checkpoint_id"].as_str().unwrap();
    let checkpoint = fixture
        .ms_root
        .join("checkpoints")
        .join(format!("{id}.json"));
    let original = std::fs::read(&checkpoint)?;
    let mut client = McpClient::spawn(&fixture, false)?;
    assert!(client.initialize()?.is_success());
    let tools = client.list_tools()?;
    assert!(
        tools.result().unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "build_status")
    );
    // Guided and CLI checkpoints may specify arbitrary local destinations or
    // integration settings. The server may inspect them, never execute them.
    let rejected = client.call_tool("build", json!({"resume": id}))?;
    assert!(rejected.tool_is_error(), "{}", rejected.raw);
    assert_eq!(std::fs::read(&checkpoint)?, original);
    // Checkpoint inspection must remain available without replaying an unrelated
    // interrupted publication or opening a new store generation.
    let transaction = fixture
        .ms_root
        .join("archive/bundles/transactions/status-inspection");
    std::fs::create_dir_all(&transaction)?;
    let journal = transaction.join("publication.json");
    std::fs::write(&journal, b"{invalid publication journal")?;
    let listed = client.call_tool("build_status", json!({"limit": 1}))?;
    assert!(!listed.tool_is_error(), "{}", listed.raw);
    let catalog: Value = serde_json::from_str(listed.tool_text().unwrap())?;
    assert_eq!(catalog["total"], 1);
    assert_eq!(catalog["builds"][0]["session_id"], id);
    let exact = client.call_tool("build_status", json!({"session_id": id}))?;
    assert!(!exact.tool_is_error(), "{}", exact.raw);
    let report: Value = serde_json::from_str(exact.tool_text().unwrap())?;
    assert_eq!(report["builds"][0]["mode"], "guided");
    assert_eq!(report["builds"][0]["phase"], started["phase"]);
    assert_eq!(report["builds"][0]["resume_supported"], true);
    assert_eq!(
        report["builds"][0]["resume"]["args"],
        json!(["build", "--resume", id])
    );
    assert_eq!(std::fs::read(&checkpoint)?, original);
    assert_eq!(std::fs::read(&journal)?, b"{invalid publication journal");
    assert!(!output.join("SKILL.md").exists());
    for arguments in [
        json!({"session_id": "../outside"}),
        json!({"session_id": id, "offset": 1}),
        json!({"limit": 0}),
        json!({"limit": 1001}),
        json!({"limit": "10"}),
        json!({"unknown": true}),
    ] {
        let invalid = client.call_tool("build_status", arguments)?;
        assert!(invalid.tool_is_error(), "{}", invalid.raw);
    }
    let mut damaged: Value = serde_json::from_slice(&original)?;
    damaged["state"]["wizard_snapshot"] = json!("{}");
    std::fs::write(&checkpoint, serde_json::to_vec(&damaged)?)?;
    let exact = client.call_tool("build_status", json!({"session_id": id}))?;
    assert!(exact.tool_is_error(), "{}", exact.raw);
    let listed = client.call_tool("build_status", json!({}))?;
    assert!(!listed.tool_is_error(), "{}", listed.raw);
    let catalog: Value = serde_json::from_str(listed.tool_text().unwrap())?;
    assert_eq!(catalog["builds"][0]["state"], "invalid");
    assert_eq!(catalog["builds"][0]["resume_supported"], false);
    assert_eq!(std::fs::read(&journal)?, b"{invalid publication journal");
    Ok(())
}

// ============================================================================
// Test Skills
// ============================================================================

const SKILL_RUST_ERROR: &str = r#"---
name: Rust Error Handling
description: Best practices for error handling in Rust
tags: [rust, error-handling, result]
---

# Rust Error Handling

Use Result<T, E> for fallible operations.

## Key Patterns

- Use `?` operator for error propagation
- Define custom error types with thiserror
- Use anyhow for application code

## Example

```rust
fn read_file(path: &str) -> Result<String, std::io::Error> {
    std::fs::read_to_string(path)
}
```
"#;

const SKILL_RUST_TESTING: &str = r#"---
name: Rust Testing
description: Unit and integration testing in Rust
tags: [rust, testing, unit-tests]
---

# Rust Testing

Write tests with `#[test]` attribute.

## Unit Tests

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_example() {
        assert_eq!(2 + 2, 4);
    }
}
```

## Integration Tests

Place in `tests/` directory.
"#;

const SKILL_PYTHON_ASYNC: &str = r#"---
name: Python Async
description: Async programming in Python with asyncio
tags: [python, async, asyncio]
---

# Python Async

Use async/await for concurrent I/O operations.

## Example

```python
import asyncio

async def fetch_data():
    await asyncio.sleep(1)
    return "data"

asyncio.run(fetch_data())
```
"#;

// ============================================================================
// MCP Server Helper
// ============================================================================

/// Helper to interact with MCP server via JSON-RPC
struct McpClient {
    child: Child,
    request_id: u64,
}

impl McpClient {
    /// Spawn MCP server process
    fn spawn(fixture: &E2EFixture, debug: bool) -> Result<Self> {
        Self::spawn_with_env(fixture, debug, &[])
    }

    fn spawn_with_env(fixture: &E2EFixture, debug: bool, env: &[(&str, &str)]) -> Result<Self> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ms"));
        cmd.args(["mcp", "serve"])
            .env("HOME", &fixture.root)
            .env("MS_ROOT", &fixture.ms_root)
            .env("MS_CONFIG", &fixture.config_path)
            .env("MS_PLAIN_OUTPUT", "1")
            .env_remove("MS_SESSION_ID")
            .envs(env.iter().copied())
            .current_dir(&fixture.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if debug {
                Stdio::inherit()
            } else {
                Stdio::null()
            });

        if debug {
            cmd.arg("--debug");
        }

        let child = cmd.spawn().expect("Failed to spawn MCP server");

        Ok(Self {
            child,
            request_id: 0,
        })
    }

    /// Send a JSON-RPC request and get response
    fn request(&mut self, method: &str, params: Value) -> Result<McpResponse> {
        self.request_id += 1;
        let id = self.request_id;

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        let stdin = self.child.stdin.as_mut().expect("No stdin");
        let request_str = serde_json::to_string(&request).expect("Failed to serialize request");
        writeln!(stdin, "{}", request_str).expect("Failed to write request");
        stdin.flush().expect("Failed to flush");

        // Read response with timeout
        let stdout = self.child.stdout.as_mut().expect("No stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();

        let start = Instant::now();
        let timeout = Duration::from_secs(10);

        loop {
            if start.elapsed() > timeout {
                return Err(ms::error::MsError::Timeout(
                    "MCP response timeout".to_string(),
                ));
            }

            match reader.read_line(&mut line) {
                Ok(0) => {
                    return Err(ms::error::MsError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "MCP server closed stdout",
                    )));
                }
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(e) => return Err(ms::error::MsError::Io(e)),
            }
        }

        let response: Value = serde_json::from_str(&line).expect("Failed to parse response");

        Ok(McpResponse {
            raw: line,
            json: response,
            request_id: id,
        })
    }

    /// Send notification (no response expected)
    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });

        let stdin = self.child.stdin.as_mut().expect("No stdin");
        let request_str =
            serde_json::to_string(&notification).expect("Failed to serialize notification");
        writeln!(stdin, "{}", request_str).expect("Failed to write notification");
        stdin.flush().expect("Failed to flush");

        Ok(())
    }

    /// Initialize the MCP connection
    fn initialize(&mut self) -> Result<McpResponse> {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "clientInfo": {
                    "name": "ms-e2e-test",
                    "version": "1.0.0"
                },
                "capabilities": {}
            }),
        )?;

        // Send initialized notification
        self.notify("initialized", json!({}))?;

        Ok(response)
    }

    /// Call a tool
    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<McpResponse> {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments
            }),
        )
    }

    /// List available tools
    fn list_tools(&mut self) -> Result<McpResponse> {
        self.request("tools/list", json!({}))
    }

    /// Shutdown the server
    #[allow(dead_code)]
    fn shutdown(&mut self) -> Result<McpResponse> {
        self.request("shutdown", json!({}))
    }

    /// Kill the server process
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.kill();
    }
}

/// TCP fixtures bind an OS-assigned port and read the actual address from the
/// server's debug stream, avoiding a reserve-port/drop/rebind race in CI.
struct TcpMcpServer {
    child: Child,
    address: SocketAddr,
}

impl TcpMcpServer {
    fn spawn(fixture: &E2EFixture) -> Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ms"))
            .args(["mcp", "serve", "--tcp-port", "0", "--debug"])
            .env("HOME", &fixture.root)
            .env("MS_ROOT", &fixture.ms_root)
            .env("MS_CONFIG", &fixture.config_path)
            .env("MS_PLAIN_OUTPUT", "1")
            .current_dir(&fixture.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = child.stderr.take().expect("TCP server stderr");
        let (ready, address) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if let Some(address) = line.strip_prefix("[ms-mcp] TCP transport listening on ") {
                    let _ = ready.send(address.parse::<SocketAddr>());
                }
                // Keep draining stderr after startup so debug output cannot
                // fill the child's pipe and interfere with transport tests.
            }
        });
        match address.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(address)) => Ok(Self { child, address }),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                Err(ms::error::MsError::Timeout(format!(
                    "MCP TCP server did not report its address: {result:?}"
                )))
            }
        }
    }

    fn connect(&self) -> Result<TcpMcpClient> {
        let stream = TcpStream::connect_timeout(&self.address, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        Ok(TcpMcpClient {
            stream: BufReader::new(stream),
            request_id: 0,
        })
    }
}

impl Drop for TcpMcpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TcpMcpClient {
    stream: BufReader<TcpStream>,
    request_id: u64,
}

impl TcpMcpClient {
    fn send(&mut self, value: &Value) -> Result<()> {
        writeln!(self.stream.get_mut(), "{value}")?;
        self.stream.get_mut().flush()?;
        Ok(())
    }

    fn read_response(&mut self) -> Result<McpResponse> {
        let mut raw = String::new();
        if self.stream.read_line(&mut raw)? == 0 {
            return Err(ms::error::MsError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "MCP TCP server closed connection",
            )));
        }
        let json = serde_json::from_str(&raw)?;
        Ok(McpResponse {
            raw,
            json,
            request_id: self.request_id,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<McpResponse> {
        self.request_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": self.request_id,
            "method": method,
            "params": params,
        }))?;
        let response = self.read_response()?;
        assert_eq!(response.json["id"], self.request_id);
        assert!(!response.contains_ansi(), "{}", response.raw);
        Ok(response)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<McpResponse> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }
}

/// Response from MCP server
struct McpResponse {
    raw: String,
    json: Value,
    request_id: u64,
}

impl McpResponse {
    /// Check if response contains ANSI escape codes
    fn contains_ansi(&self) -> bool {
        self.raw.contains('\x1b')
    }

    /// Check if response is a success (has result, no error)
    fn is_success(&self) -> bool {
        self.json.get("result").is_some() && self.json.get("error").is_none()
    }

    /// Check if response is an error
    fn is_error(&self) -> bool {
        self.json.get("error").is_some()
    }

    /// Get the result value
    fn result(&self) -> Option<&Value> {
        self.json.get("result")
    }

    /// Get the error value
    fn error(&self) -> Option<&Value> {
        self.json.get("error")
    }

    /// Get error code
    fn error_code(&self) -> Option<i64> {
        self.error()?.get("code")?.as_i64()
    }

    /// Get tool content text (for tools/call responses)
    fn tool_text(&self) -> Option<&str> {
        self.result()?
            .get("content")?
            .as_array()?
            .first()?
            .get("text")?
            .as_str()
    }

    /// Check if tool result is an error
    fn tool_is_error(&self) -> bool {
        self.result()
            .and_then(|r| r.get("isError"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }
}

// ============================================================================
// Test Setup
// ============================================================================

fn setup_mcp_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Configure global skill path");
    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "skill_paths.global",
        r#"["./global_skills"]"#,
    ]);
    fixture.assert_success(&output, "config skill_paths.global");

    fixture.log_step("Create test skills");
    fixture.create_skill_in_layer("rust-error-handling", SKILL_RUST_ERROR, "project")?;
    fixture.create_skill_in_layer("rust-testing", SKILL_RUST_TESTING, "project")?;
    fixture.create_skill_in_layer("python-async", SKILL_PYTHON_ASYNC, "global")?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    fixture.checkpoint("checkpoint:mcp:setup");

    Ok(fixture)
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn test_mcp_tcp_idle_client_does_not_block_shared_index_and_search() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_tcp_concurrent_clients")?;
    let server = TcpMcpServer::spawn(&fixture)?;
    let mut first = server.connect()?;
    assert!(first.request("initialize", json!({}))?.is_success());

    // Keep the first session connected and idle. The old accept/read loop
    // could never answer this second client until the first disconnected.
    let mut second = server.connect()?;
    assert!(second.request("ping", json!({}))?.is_success());
    fixture.create_skill_in_layer(
        "tcp-shared-skill",
        "---\nid: tcp-shared-skill\nname: Shared TCP Skill\ndescription: Verify the tcpnebula protocol\n---\n\n## Rules\n\n- Inspect the tcpnebula before changing it.\n",
        "project",
    )?;
    let indexed = second.call_tool("index", json!({}))?;
    assert!(!indexed.tool_is_error(), "{}", indexed.raw);
    let index: Value = serde_json::from_str(indexed.tool_text().unwrap())?;
    assert_eq!(index["status"], "ok");

    // A different, already-connected agent must immediately observe the
    // committed index through the same dispatcher and reopened reader.
    let searched = first.call_tool("search", json!({"query": "tcpnebula"}))?;
    assert!(!searched.tool_is_error(), "{}", searched.raw);
    let search: Value = serde_json::from_str(searched.tool_text().unwrap())?;
    assert_eq!(search["results"][0]["id"], "tcp-shared-skill");
    let loaded = second.call_tool("load", json!({"skill": "tcp-shared-skill"}))?;
    assert!(!loaded.tool_is_error(), "{}", loaded.raw);
    let load: Value = serde_json::from_str(loaded.tool_text().unwrap())?;
    assert!(load["content"].as_str().unwrap().contains("tcpnebula"));
    assert!(first.request("ping", json!({}))?.is_success());
    Ok(())
}

#[test]
fn test_mcp_tcp_partial_requests_notifications_and_disconnects_are_isolated() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_tcp_client_isolation")?;
    let server = TcpMcpServer::spawn(&fixture)?;
    let mut first = server.connect()?;
    assert!(first.request("initialize", json!({}))?.is_success());
    first.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {},
    }))?;
    // A notification must produce no socket response and must release the
    // worker to read the subsequent request with its own response ID.
    assert!(first.request("ping", json!({}))?.is_success());

    let mut partial = server.connect()?;
    partial
        .stream
        .get_mut()
        .write_all(b"{\"jsonrpc\":\"2.0\"")?;
    partial.stream.get_mut().flush()?;
    assert!(first.request("ping", json!({}))?.is_success());

    let mut malformed = server.connect()?;
    malformed.stream.get_mut().write_all(b"not-json\n")?;
    malformed.stream.get_mut().flush()?;
    assert_eq!(malformed.read_response()?.error_code(), Some(-32700));
    assert!(malformed.request("ping", json!({}))?.is_success());

    drop(partial);
    drop(malformed);
    assert!(first.request("ping", json!({}))?.is_success());
    let mut replacement = server.connect()?;
    assert!(replacement.request("ping", json!({}))?.is_success());
    Ok(())
}

#[test]
fn test_mcp_stdio_notifications_execute_once_without_responses() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_stdio_notification_dispatch")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    for method in [
        "ping",
        "tools/list",
        "resources/list",
        "unknown/notification",
    ] {
        client.notify(method, json!({}))?;
        let response = client.request("ping", json!({}))?;
        assert_eq!(response.json["id"], response.request_id, "{}", response.raw);
    }
    client.notify("tools/call", json!({"name": "missing-tool"}))?;
    client.notify(
        "tools/call",
        json!({
            "name": "feedback",
            "arguments": {"skill_id": "rust-error-handling", "helpful": true},
        }),
    )?;
    let response = client.request("ping", json!({}))?;
    assert_eq!(response.json["id"], response.request_id, "{}", response.raw);

    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    let records = db.list_skill_feedback(Some("rust-error-handling"), 10, 0)?;
    assert_eq!(records.len(), 1, "notification must execute exactly once");
    assert_eq!(records[0].feedback_type, "positive");
    assert_eq!(
        records[0].rating, None,
        "boolean feedback is not a star rating"
    );
    Ok(())
}

#[test]
fn test_mcp_tcp_notifications_and_null_request_ids() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_tcp_notification_dispatch")?;
    let server = TcpMcpServer::spawn(&fixture)?;
    let mut client = server.connect()?;

    for method in [
        "ping",
        "tools/list",
        "resources/list",
        "unknown/notification",
    ] {
        client.send(&json!({"jsonrpc": "2.0", "method": method}))?;
        assert!(client.request("ping", json!({}))?.is_success());
    }
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "tools/call",
        "params": {"name": "missing-tool"},
    }))?;
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "tools/call",
        "params": {
            "name": "feedback",
            "arguments": {"skill_id": "rust-error-handling", "helpful": false},
        },
    }))?;
    assert!(client.request("ping", json!({}))?.is_success());
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    let records = db.list_skill_feedback(Some("rust-error-handling"), 10, 0)?;
    assert_eq!(records.len(), 1, "notification must execute exactly once");
    assert_eq!(records[0].feedback_type, "negative");
    assert_eq!(
        records[0].rating, None,
        "boolean feedback is not a star rating"
    );

    client.send(&json!({"jsonrpc": "2.0", "method": "ping", "id": null}))?;
    let response = client.read_response()?;
    assert!(response.is_success());
    assert_eq!(response.json.get("id"), Some(&Value::Null));

    for invalid in [
        json!({"jsonrpc": "1.0", "method": "ping", "id": 3}),
        json!({"jsonrpc": "2.0", "method": "ping", "id": false}),
        json!({"jsonrpc": "2.0", "method": 5}),
        json!({"jsonrpc": "2.0", "method": "ping", "params": false}),
    ] {
        client.send(&invalid)?;
        let response = client.read_response()?;
        assert_eq!(response.error_code(), Some(-32600));
        assert_eq!(response.json.get("id"), Some(&Value::Null));
    }
    assert!(client.request("ping", json!({}))?.is_success());
    Ok(())
}

/// A rebuild has a gap between moving the old store aside and publishing its
/// replacement. Failed tool requests during that gap must not reach the old DB.
#[cfg(unix)]
fn verify_mcp_store_replacement(
    fixture: &mut E2EFixture,
    mut request: impl FnMut(&str, Value) -> Result<McpResponse>,
) -> Result<()> {
    let archived = fixture.root.join("archived-ms-store");
    std::fs::rename(&fixture.ms_root, &archived)?;
    let feedback = json!({
        "name": "feedback",
        "arguments": {"skill_id": "rust-error-handling", "helpful": true},
    });
    let missing = request("tools/call", feedback.clone())?;
    assert_eq!(missing.error_code(), Some(-32603), "{}", missing.raw);
    assert_eq!(missing.json["error"]["data"]["retryable"], true);
    assert!(!fixture.ms_root.exists(), "must not fabricate a new store");
    assert!(request("ping", json!({}))?.is_success());

    // A database may appear before the other replacement components are ready.
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "initialize incomplete replacement store");
    let index = fixture.ms_root.join("index");
    let unpublished_index = fixture.root.join("unpublished-index");
    std::fs::rename(&index, &unpublished_index)?;
    let missing_index = request("tools/call", feedback.clone())?;
    assert_eq!(
        missing_index.error_code(),
        Some(-32603),
        "{}",
        missing_index.raw
    );
    assert!(
        !index.exists(),
        "must not initialize an empty replacement index"
    );
    std::fs::rename(&unpublished_index, &index)?;

    // Existing but unreadable replacement files also keep the gate closed.
    std::fs::rename(
        fixture.ms_root.join("ms.db"),
        fixture.ms_root.join("unpublished.ms.db"),
    )?;
    std::fs::write(fixture.ms_root.join("ms.db"), b"incomplete database")?;
    let incomplete = request("tools/call", feedback.clone())?;
    assert_eq!(incomplete.error_code(), Some(-32603), "{}", incomplete.raw);
    assert_eq!(incomplete.json["error"]["data"]["retryable"], true);
    let stale_read = request("tools/call", json!({"name": "list", "arguments": {}}))?;
    assert_eq!(stale_read.error_code(), Some(-32603));

    let archived_db = ms::storage::Database::open_readonly(archived.join("ms.db"))?;
    assert_eq!(archived_db.count_skill_feedback("rust-error-handling")?, 0);

    // Preserve the incomplete store, then publish a valid replacement using
    // the real CLI while the same server process and connection remain alive.
    std::fs::rename(&fixture.ms_root, fixture.root.join("incomplete-ms-store"))?;
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "initialize replacement store");
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index replacement store");
    let recovered = request("tools/call", feedback)?;
    assert!(recovered.is_success(), "{}", recovered.raw);
    assert!(!recovered.tool_is_error(), "{}", recovered.raw);
    let recorded: Value = serde_json::from_str(recovered.tool_text().unwrap())?;
    assert_eq!(recorded["recorded"], true);

    let live_db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    assert_eq!(live_db.count_skill_feedback("rust-error-handling")?, 1);
    assert_eq!(archived_db.count_skill_feedback("rust-error-handling")?, 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_mcp_stdio_blocks_orphaned_store_access_and_recovers() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_stdio_store_recovery")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    verify_mcp_store_replacement(&mut fixture, |method, params| {
        client.request(method, params)
    })
}

#[cfg(unix)]
#[test]
fn test_mcp_tcp_blocks_orphaned_store_access_and_recovers() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_tcp_store_recovery")?;
    let server = TcpMcpServer::spawn(&fixture)?;
    let mut client = server.connect()?;
    assert!(client.request("initialize", json!({}))?.is_success());
    verify_mcp_store_replacement(&mut fixture, |method, params| {
        client.request(method, params)
    })
}

#[test]
fn test_mcp_server_startup() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_server_startup")?;

    fixture.log_step("Start MCP server");
    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:server_start",
        None,
    );

    let mut client = McpClient::spawn(&fixture, false)?;

    fixture.log_step("Initialize connection");
    let response = client.initialize()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:verify",
        Some(json!({ "response_id": response.request_id })),
    );

    // Verify response structure
    assert!(response.is_success(), "Initialize should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let result = response.result().expect("Should have result");
    assert_eq!(
        result["protocolVersion"].as_str(),
        Some("2024-11-05"),
        "Protocol version should match"
    );
    assert!(
        result["serverInfo"]["name"].as_str().is_some(),
        "Server name should be present"
    );
    assert!(
        result["serverInfo"]["version"].as_str().is_some(),
        "Server version should be present"
    );
    assert!(
        result["capabilities"]["tools"].is_object(),
        "Tools capability should be present"
    );

    fixture.log_step("Shutdown server");
    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:server_stop",
        None,
    );
    client.kill();

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:teardown",
        None,
    );

    Ok(())
}

#[test]
fn test_mcp_tool_list() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_tool_list")?;

    fixture.log_step("Start MCP server and list tools");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_call:tools_list",
        None,
    );

    let response = client.list_tools()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_response:tools_list",
        Some(json!({ "success": response.is_success() })),
    );

    assert!(response.is_success(), "tools/list should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let result = response.result().expect("Should have result");
    let tools = result["tools"].as_array().expect("Should have tools array");

    // Verify expected tools are present
    let tool_names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();

    assert!(tool_names.contains(&"search"), "search tool should exist");
    assert!(tool_names.contains(&"load"), "load tool should exist");
    assert!(tool_names.contains(&"list"), "list tool should exist");
    assert!(tool_names.contains(&"show"), "show tool should exist");
    assert!(tool_names.contains(&"doctor"), "doctor tool should exist");
    assert!(tool_names.contains(&"lint"), "lint tool should exist");
    assert!(tool_names.contains(&"suggest"), "suggest tool should exist");

    println!("[MCP] Found {} tools: {:?}", tools.len(), tool_names);

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_search_tool() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_search_tool")?;

    fixture.log_step("Test search tool");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_call:search",
        Some(json!({ "query": "rust error" })),
    );

    let response = client.call_tool(
        "search",
        json!({
            "query": "rust error",
            "limit": 10
        }),
    )?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_response:search",
        Some(json!({ "success": response.is_success() })),
    );

    assert!(response.is_success(), "search tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );
    assert!(!response.tool_is_error(), "Tool result should not be error");

    let text = response.tool_text().expect("Should have tool text");
    println!("[MCP] Search result: {}", &text[..text.len().min(500)]);

    // Parse the tool output as JSON
    let results: Value = serde_json::from_str(text).expect("Tool output should be valid JSON");
    assert!(
        results["results"].is_array(),
        "Should have results array in output"
    );

    let results_array = results["results"].as_array().unwrap();
    assert!(!results_array.is_empty(), "Should find at least one result");

    // First result should be rust-error-handling
    let first_id = results_array[0]["id"].as_str().unwrap_or_default();
    assert!(
        first_id.contains("rust-error") || first_id.contains("error-handling"),
        "First result should be about rust error handling, got: {}",
        first_id
    );

    client.kill();
    Ok(())
}

#[test]
fn alias_changes_republish_composite_search_for_a_running_mcp_reader() -> Result<()> {
    use ms::storage::{Database, GlobalLock, TxManager};

    let mut fixture = E2EFixture::new("mcp_alias_publication");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for (id, word) in [
        ("source-one", "firstcanary"),
        ("source-two", "secondcanary"),
    ] {
        fixture.create_skill(
            id,
            &format!("---\nid: {id}\nname: {id}\ndescription: Source guidance\n---\n\n# {id}\n\n## Rules\n\n- Apply {word}.\n"),
        )?;
    }
    fixture.create_skill(
        "composite",
        "---\nid: composite\nname: Composite\ndescription: Current source\nincludes:\n  - skill: current-source\n    into: rules\n---\n\n# Composite\n\n## Rules\n\n- Always check output.\n",
    )?;
    fixture.create_skill(
        "nested",
        "---\nid: nested\nname: Nested\ndescription: Consumer\nextends: composite\n---\n\n# Nested\n",
    )?;
    let index = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&index, "index optional include and transitive consumer");
    let db_path = fixture.ms_root.join("ms.db");
    let vector = || -> Result<Vec<f32>> {
        Ok(Database::open(&db_path)?
            .get_embedding("nested")?
            .expect("nested embedding")
            .embedding)
    };

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let mut check = |query: &str, expected: bool| -> Result<()> {
        let response =
            client.call_tool("search", json!({"query": query, "search_type": "bm25"}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
        let matches = payload["results"].as_array().expect("search results");
        for id in ["composite", "nested"] {
            assert_eq!(
                matches.iter().any(|item| item["id"] == id),
                expected,
                "{payload}"
            );
        }
        Ok(())
    };
    check("firstcanary", false)?;
    let empty = vector()?;
    let add = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "current-source",
        "--target",
        "source-one",
    ]);
    fixture.assert_success(&add, "introduce previously missing alias");
    check("firstcanary", true)?;
    let first = vector()?;
    assert_ne!(first, empty);

    let retarget = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "current-source",
        "--target",
        "source-two",
    ]);
    fixture.assert_success(&retarget, "retarget alias");
    check("firstcanary", false)?;
    check("secondcanary", true)?;
    assert_ne!(first, vector()?);

    let remove = fixture.run_ms(&["--robot", "alias", "remove", "current-source"]);
    fixture.assert_success(&remove, "remove alias");
    check("secondcanary", false)?;
    assert_eq!(empty, vector()?);

    // Reproduce the durable state after the mapping committed but before
    // either the lexical documents or vectors were published. The same
    // already-open reader must complete recovery before answering.
    {
        let _lock = GlobalLock::acquire(&fixture.ms_root)?;
        TxManager::mark_search_pending(&fixture.ms_root, &[String::from("*")])?;
        Database::open(&db_path)?.upsert_alias(
            "current-source",
            "source-one",
            "short",
            "2025-01-01",
        )?;
    }
    check("firstcanary", true)?;
    assert_eq!(first, vector()?);
    assert!(TxManager::pending_search_updates(&fixture.ms_root)?.is_empty());
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_search_matches_cli_ranking_and_filters_across_requests() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_search_parity")?;
    std::fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"",
    )?;
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    db.update_skill_quality("rust-testing", 0.95)?;
    db.update_skill_quality("rust-error-handling", 0.3)?;
    db.update_skill_deprecation("rust-testing", true, Some("superseded"))?;
    db.record_skill_usage("rust-testing", None, 1, None, None, None)?;
    drop(db);

    let cli = fixture.run_ms(&[
        "--robot",
        "search",
        "rust",
        "--layer",
        "project",
        "--tags",
        "RUST",
        "--min-quality",
        "0.8",
        "--include-deprecated",
        "--limit",
        "1",
        "--explain",
    ]);
    fixture.assert_success(&cli, "CLI explained hybrid search");
    let expected = cli.json();
    assert_eq!(expected["results"][0]["id"], "rust-testing");
    assert!(
        expected["results"][0]["explanation"]["context_boost"]
            .as_f64()
            .unwrap()
            > 0.0
    );

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    // A long-lived server must not reuse another layer's cached candidate set.
    let other = client.call_tool(
        "search",
        json!({"query": "rust", "layer": "org", "limit": 1}),
    )?;
    assert!(!other.tool_is_error(), "{}", other.raw);
    let args = json!({
        "query": "rust", "limit": 1, "explain": true, "cwd": fixture.root,
        "filters": {"layer": "project", "tags": ["RUST"], "min_quality": 0.8, "include_deprecated": true}
    });
    let response = client.call_tool("search", args.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let actual: Value = serde_json::from_str(response.tool_text().unwrap())?;
    for field in ["results", "filter_audit", "search_context", "search_type"] {
        assert_eq!(actual[field], expected[field], "{field}");
    }

    let mut exclude = args.clone();
    exclude["include_deprecated"] = json!(false);
    let response = client.call_tool("search", exclude)?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let filtered: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(filtered["count"], 0);

    for mode in ["bm25", "semantic"] {
        let mut request = args.clone();
        request["search_type"] = json!(mode);
        request["explain"] = json!(false);
        request["snippets"] = json!(true);
        let response = client.call_tool("search", request)?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(payload["search_type"], mode);
        assert_eq!(payload["results"][0]["id"], "rust-testing");
        assert!(
            payload["results"][0]["snippet"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("rust")
        );
    }
    for invalid in [
        json!({"query": "rust", "layer": "missing-layer"}),
        json!({"query": "rust", "filters": {"min_quality": 2.0}}),
        json!({"query": "rust", "limit": -1}),
        json!({"query": "rust", "search_type": "typo"}),
    ] {
        assert!(client.call_tool("search", invalid)?.tool_is_error());
    }
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_filtered_search_reaches_past_the_initial_candidate_window() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_filtered_search_window")?;
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    let mut skill = db
        .get_skill("rust-testing")?
        .expect("indexed fixture skill");
    skill.name = "Window needle".to_string();
    db.with_transaction(|db| {
        for index in 0..55 {
            skill.id = format!("window-{index:02}");
            db.upsert_skill(&skill)?;
        }
        skill.id = "zz-window-winner".to_string();
        skill.metadata_json = r#"{"tags":["raretag"]}"#.to_string();
        db.upsert_skill(&skill)
    })?;
    drop(db);
    ms::search::SearchIndex::open(fixture.ms_root.join("index"))?.clear()?;

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "search",
        json!({
            "query": "window needle", "limit": 1, "search_type": "bm25", "tags": ["raretag"]
        }),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["results"][0]["id"], "zz-window-winner");
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_search_registry_when_text_index_is_empty() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_registry_search")?;
    let added = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "opaque-key",
        "--target",
        "rust-testing",
    ]);
    fixture.assert_success(&added, "add search alias");
    ms::search::SearchIndex::open(fixture.ms_root.join("index"))?.clear()?;

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    for (args, expected_id) in [
        (json!({"query":"opaque-key"}), Some("rust-testing")),
        (json!({"query":"opaque-key","layer":"org"}), None),
        (json!({"query":"opaque-key","limit":0}), None),
        (json!({"query":"asyncio","limit":1}), Some("python-async")),
    ] {
        let response = client.call_tool("search", args)?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let result: Value = serde_json::from_str(response.tool_text().expect("search output"))?;
        assert_eq!(
            result["count"].as_u64(),
            Some(u64::from(expected_id.is_some()))
        );
        assert_eq!(result["results"][0]["id"].as_str(), expected_id);
    }
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_load_tool() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_load_tool")?;

    fixture.log_step("Test load tool");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_call:load",
        Some(json!({ "skill": "rust-error-handling" })),
    );

    let response = client.call_tool(
        "load",
        json!({
            "skill": "rust-error-handling"
        }),
    )?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_response:load",
        Some(json!({ "success": response.is_success() })),
    );

    assert!(response.is_success(), "load tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );
    assert!(!response.tool_is_error(), "Tool result should not be error");

    let text = response.tool_text().expect("Should have tool text");
    println!("[MCP] Load result length: {} chars", text.len());

    // The default call must return instructions, not merely searchable metadata.
    let loaded: Value = serde_json::from_str(text)?;
    assert_eq!(loaded["skill_id"], "rust-error-handling");
    assert_eq!(loaded["level"], "standard");
    assert!(
        loaded["content"]
            .as_str()
            .unwrap()
            .contains("Use `?` operator"),
        "default load must include the skill's instructions"
    );
    assert!(loaded["token_estimate"].as_u64().unwrap() > 0);

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_load_meta_skill_content_and_budget() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_load_meta_skill")?;
    let meta_dir = fixture.ms_root.join("meta-skills");
    std::fs::create_dir_all(&meta_dir)?;
    std::fs::write(
        meta_dir.join("rust-kit.toml"),
        r#"
[meta_skill]
id = "rust-kit"
name = "Rust Kit"
description = "Error handling and tests for Rust work"
recommended_context_tokens = 2000

[[slices]]
skill_id = "rust-error-handling"
level = "deep"
required = true

[[slices]]
skill_id = "rust-testing"
level = "deep"
required = true
"#,
    )?;

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "load",
        json!({"skill": "rust-kit", "session_id": "meta-agent"}),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let loaded: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(loaded["type"], "meta_skill");
    assert_eq!(loaded["skill_id"], "rust-kit");
    let content = loaded["content"].as_str().unwrap();
    assert!(content.contains("Use `?` operator"));
    assert!(content.contains("test_example"));
    assert!(loaded["token_estimate"].as_u64().unwrap() <= 2000);
    assert!(loaded["slices_included"].as_u64().unwrap() > 0);
    let receipts = loaded["usage_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for receipt in receipts {
        assert_eq!(receipt["session_id"], "meta-agent");
        assert!(
            receipt["usage_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        assert!(
            loaded["source_skill_ids"]
                .as_array()
                .unwrap()
                .contains(&receipt["skill_id"])
        );
    }

    let rejected = client.call_tool("load", json!({"skill": "rust-kit", "pack": 1}))?;
    assert!(rejected.tool_is_error());
    assert!(!rejected.tool_text().unwrap().contains("test_example"));
    client.kill();
    Ok(())
}

#[test]
fn mcp_allocates_pinned_trials_and_reports_receipt_bound_metrics() -> Result<()> {
    fn payload(response: McpResponse) -> Value {
        assert!(!response.tool_is_error(), "{}", response.raw);
        serde_json::from_str(response.tool_text().unwrap()).unwrap()
    }
    let mut fixture = setup_mcp_fixture("mcp_allocated_trials")?;
    let created = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control",
        "--variant",
        "alternate",
        "--variant-skill",
        "alternate=rust-testing",
        "--strategy",
        "bandit",
    ]);
    fixture.assert_success(&created, "pin trial packages");
    let id = created.json()["experiment"]["id"].clone();
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    for invalid in [
        json!({"experiment_id":id,"no_track":true}),
        json!({"experiment_id":id,"skill":"rust-testing"}),
        json!({"experiment_id":id,"pack":1}),
        json!({"experiment_id":id,"level":"minimal"}),
        json!({"experiment_id":id,"level":"overview"}),
        json!({"experiment_id":id,"variant_id":"unknown"}),
    ] {
        assert!(
            client
                .call_tool("experiment_load", invalid)?
                .tool_is_error()
        );
    }
    let trial = payload(client.call_tool(
        "experiment_load",
        json!({
            "experiment_id":id, "variant_id":"alternate", "session_id":"agent-a",
            "level":"full", "context":{"project":"fixture"}
        }),
    )?);
    let usage = &trial["data"]["usage_id"];
    assert!(usage.is_string());
    assert_eq!(trial["experiment"]["variant"]["id"], "alternate");
    assert_eq!(trial["data"]["skill_id"], "rust-testing");
    assert!(
        trial["data"]["content"]
            .as_str()
            .unwrap()
            .contains("test_example")
    );
    let event = &trial["experiment"]["event"];
    assert_eq!(&event["id"], usage);
    assert_eq!(event["session_id"], "agent-a");
    assert_eq!(event["context_json"], r#"{"project":"fixture"}"#);
    let report = json!({
        "experiment_id":id, "variant_id":"alternate", "usage_id":usage,
        "session_id":"agent-a", "metrics":{"task_success":true,"compiled":true}
    });
    for (key, value) in [
        ("variant_id", json!("control")),
        ("session_id", json!("agent-b")),
        ("metrics", json!({})),
        ("metrics", json!({"nested":[]})),
    ] {
        let mut rejected = report.clone();
        rejected[key] = value;
        assert!(
            client
                .call_tool("experiment_record", rejected)?
                .tool_is_error()
        );
    }
    for replayed in [false, true] {
        let result = payload(client.call_tool("experiment_record", report.clone())?);
        assert_eq!(result["replayed"], replayed);
        assert_eq!(&result["event"]["usage_receipt_id"], usage);
    }
    let status = payload(client.call_tool(
        "experiment_status",
        json!({
            "experiment_id":id, "metric":"compiled"
        }),
    )?);
    let stats = status["variants"].as_array().unwrap();
    assert_eq!(
        stats
            .iter()
            .map(|v| v["assignments"].as_u64().unwrap())
            .sum::<u64>(),
        1
    );
    let observed = stats.iter().find(|v| v["id"] == "alternate").unwrap();
    assert_eq!(observed["outcomes"], 1);
    assert_eq!(observed["successes"], 1);
    let next = payload(client.call_tool(
        "experiment_load",
        json!({
            "experiment_id":id, "metric":"compiled"
        }),
    )?);
    assert_eq!(next["experiment"]["allocation_stats"], status["variants"]);
    assert_ne!(&next["data"]["usage_id"], usage);
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_outcomes_close_experiment_trials_without_duplicate_evidence() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_experiment_trial_outcomes")?;
    let created = fixture.run_ms(&[
        "--robot",
        "experiment",
        "create",
        "rust-error-handling",
        "--variant",
        "control",
        "--variant",
        "treatment",
        "--strategy",
        "bandit",
    ]);
    fixture.assert_success(&created, "create experiment");
    let experiment = created.json()["experiment"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut receipts = Vec::new();
    for variant in ["control", "treatment"] {
        let loaded = fixture.run_ms(&[
            "--robot",
            "experiment",
            "load",
            &experiment,
            "--variant",
            variant,
            "--session",
            "experiment-agent",
            "--full",
        ]);
        fixture.assert_success(&loaded, "disclose trial through CLI");
        receipts.push(
            loaded.json()["data"]["usage_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let explicit = fixture.run_ms(&[
        "--robot",
        "experiment",
        "record",
        &experiment,
        "control",
        "--usage",
        &receipts[0],
        "--session",
        "experiment-agent",
        "--metric",
        "task_success=true",
    ]);
    fixture.assert_success(&explicit, "record compatible explicit metric");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let conflict = client.call_tool(
        "outcome",
        json!({
            "skill_id": "rust-error-handling", "success": false,
            "usage_id": receipts[0], "session_id": "experiment-agent",
        }),
    )?;
    assert!(conflict.tool_is_error(), "{}", conflict.raw);
    for (receipt, success) in [(&receipts[0], true), (&receipts[1], false)] {
        for replayed in [false, true] {
            let response = client.call_tool(
                "outcome",
                json!({
                    "skill_id": "rust-error-handling", "success": success,
                    "usage_id": receipt, "session_id": "experiment-agent",
                }),
            )?;
            assert!(!response.tool_is_error(), "{}", response.raw);
            let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
            assert_eq!(payload["replayed"], replayed);
        }
    }
    client.kill();
    for (command, field) in [("status", "variants"), ("assign", "allocation_stats")] {
        let output = fixture.run_ms(&["--robot", "experiment", command, &experiment]);
        fixture.assert_success(&output, "observe outcomes reported through MCP");
        let payload = output.json();
        for (id, successes) in [("control", 1), ("treatment", 0)] {
            let stat = payload[field]
                .as_array()
                .unwrap()
                .iter()
                .find(|stat| stat["id"] == id)
                .unwrap();
            assert_eq!(stat["outcomes"], 1, "one observation per actual trial");
            assert_eq!(stat["successes"], successes);
        }
    }
    Ok(())
}

#[test]
fn test_mcp_receipts_isolate_sessions_and_target_delayed_feedback() -> Result<()> {
    fn payload(response: McpResponse) -> Value {
        assert!(!response.tool_is_error(), "{}", response.raw);
        serde_json::from_str(response.tool_text().unwrap()).expect("tool JSON")
    }
    fn outcome(db_path: &std::path::Path, receipt: &str) -> Option<i64> {
        let db = rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open receipt database");
        db.query_row(
            "SELECT u.success_signal FROM skill_usage_receipts r
             JOIN skill_usage u ON u.id = r.usage_id WHERE r.id = ?1",
            [receipt],
            |row| row.get(0),
        )
        .expect("inspect exact usage outcome")
    }
    fn receipt_count(db_path: &std::path::Path) -> i64 {
        let db = rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open receipt database");
        db.query_row("SELECT COUNT(*) FROM skill_usage_receipts", [], |row| {
            row.get(0)
        })
        .expect("count usage receipts")
    }

    let fixture = setup_mcp_fixture("mcp_session_receipts")?;
    let db_path = fixture.ms_root.join("ms.db");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let mut receipts = Vec::new();
    for session in ["agent-a", "agent-b", "agent-a"] {
        let loaded = payload(client.call_tool(
            "load",
            json!({"skill": "rust-error-handling", "session_id": session}),
        )?);
        assert_eq!(loaded["session_id"], session);
        receipts.push(
            loaded["usage_id"]
                .as_str()
                .expect("tracked receipt")
                .to_owned(),
        );
    }
    assert_ne!(receipts[0], receipts[1]);
    assert_ne!(receipts[0], receipts[2]);
    assert_eq!(receipt_count(&db_path), 3);

    let preview = payload(client.call_tool(
        "load",
        json!({
            "skill": "rust-error-handling", "session_id": "preview-agent", "no_track": true
        }),
    )?);
    assert_eq!(preview["usage_id"], Value::Null);
    assert_eq!(preview["session_id"], Value::Null);
    payload(client.call_tool(
        "pack",
        json!({
            "skill_ids": ["rust-error-handling", "rust-testing"], "budget_tokens": 2000
        }),
    )?);
    assert_eq!(
        receipt_count(&db_path),
        3,
        "planning must not create usage receipts"
    );

    for invalid in [
        json!({"skill_id": "rust-error-handling", "helpful": true,
            "session_id": "agent-a", "usage_id": receipts[1]}),
        json!({"skill_id": "rust-testing", "helpful": true,
            "session_id": "agent-a", "usage_id": receipts[0]}),
        json!({"skill_id": "rust-error-handling", "helpful": "true"}),
        json!({"skill_id": "rust-error-handling", "helpful": true, "session_id": " "}),
    ] {
        let rejected = client.call_tool("feedback", invalid)?;
        assert!(rejected.tool_is_error(), "{}", rejected.raw);
    }
    let feedback = json!({
        "skill_id": "rust-error-handling", "helpful": true,
        "session_id": "agent-a", "usage_id": receipts[0], "comment": "Earlier task"
    });
    let recorded = payload(client.call_tool("feedback", feedback.clone())?);
    assert_eq!(recorded["usage_id"], receipts[0]);
    assert_eq!(recorded["session_id"], "agent-a");
    assert_eq!(recorded["replayed"], false);
    let retried = payload(client.call_tool("feedback", feedback)?);
    assert_eq!(retried["feedback_id"], recorded["feedback_id"]);
    assert_eq!(retried["replayed"], true);

    // A portable receipt finds its original session even when the reporting
    // request omits a session, and never closes that agent's newer load.
    let report = json!({
        "skill_id": "rust-error-handling", "success": true, "usage_id": receipts[0]
    });
    let recorded = payload(client.call_tool("outcome", report.clone())?);
    assert_eq!(recorded["session_id"], "agent-a");
    assert_eq!(recorded["usage_id"], receipts[0]);
    assert_eq!(recorded["replayed"], false);
    let retried = payload(client.call_tool("outcome", report)?);
    for (session, expected) in [("agent-a", "standard"), ("agent-b", "full")] {
        let adaptive = payload(client.call_tool(
            "load",
            json!({
                "skill": "rust-error-handling", "level": "auto", "session_id": session,
                "no_track": true
            }),
        )?);
        assert_eq!(adaptive["level"], expected);
        assert!(adaptive["usage_id"].is_null());
    }
    assert_eq!(receipt_count(&db_path), 3);
    assert_eq!(retried["replayed"], true);
    assert_eq!(outcome(&db_path, &receipts[0]), Some(1));
    assert_eq!(outcome(&db_path, &receipts[1]), None);
    assert_eq!(outcome(&db_path, &receipts[2]), None);

    for (session, receipt) in [("agent-b", &receipts[1]), ("agent-a", &receipts[2])] {
        let recorded = payload(client.call_tool(
            "outcome",
            json!({
                "skill_id": "rust-error-handling", "success": false, "session_id": session
            }),
        )?);
        assert_eq!(recorded["usage_id"], receipt.as_str());
        assert_eq!(outcome(&db_path, receipt), Some(0));
    }
    let conflict = client.call_tool(
        "outcome",
        json!({
            "skill_id": "rust-error-handling", "success": false, "usage_id": receipts[0]
        }),
    )?;
    assert!(conflict.tool_is_error(), "{}", conflict.raw);
    let wrong_scope = client.call_tool(
        "outcome",
        json!({
            "skill_id": "rust-error-handling", "success": true,
            "session_id": "agent-a", "usage_id": receipts[1]
        }),
    )?;
    assert!(wrong_scope.tool_is_error(), "{}", wrong_scope.raw);
    let invalid = client.call_tool(
        "outcome",
        json!({
            "skill_id": "rust-error-handling", "success": "true", "usage_id": receipts[0]
        }),
    )?;
    assert!(invalid.tool_is_error(), "{}", invalid.raw);
    client.kill();

    let db = ms::storage::Database::open_readonly(&db_path)?;
    assert_eq!(db.count_skill_usage("rust-error-handling")?, 3);
    assert_eq!(db.count_skill_feedback("rust-error-handling")?, 1);
    assert_eq!(receipt_count(&db_path), 3);
    Ok(())
}

mod rule_learning {
    use super::*;
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    const SKILL: &str = "rule-learning";
    const RULE: &str = "validate-input";

    fn fixture(scenario: &str) -> Result<E2EFixture> {
        let mut fixture = E2EFixture::new(scenario);
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "init");
        let mut spec = SkillSpec::new(SKILL, "Rule Learning");
        spec.metadata.description = "Explicit guidance with independently observable rules".into();
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![
                SkillBlock {
                    id: RULE.into(),
                    block_type: BlockType::Rule,
                    content: "Validate the complete input before publishing any changes.".into(),
                },
                SkillBlock {
                    id: "preserve-context".into(),
                    block_type: BlockType::Rule,
                    content: "Preserve the original context when reporting a result.".into(),
                },
                SkillBlock {
                    id: "conditional-rule".into(),
                    block_type: BlockType::Rule,
                    content: "::: if file:mcp-rule-gate.flag :::\nCheck the gated workflow.\n::: endif :::".into(),
                },
            ],
        });
        fixture.create_skill(SKILL, &ms::core::spec_lens::compile_markdown(&spec))?;
        std::fs::write(
            fixture.skills_dirs["project"]
                .join(SKILL)
                .join("skill.spec.json"),
            serde_json::to_vec_pretty(&spec)?,
        )?;
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, "index canonical rules");
        Ok(fixture)
    }

    fn payload(response: McpResponse) -> Value {
        assert!(!response.tool_is_error(), "{}", response.raw);
        serde_json::from_str(response.tool_text().unwrap()).expect("tool JSON")
    }

    fn rule<'a>(report: &'a Value, id: &str) -> &'a Value {
        report["rules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|rule| rule["rule_id"] == id)
            .expect("rule calibration report")
    }

    #[test]
    fn test_mcp_rule_outcomes_bind_exact_exposure_and_replay() -> Result<()> {
        let fixture = fixture("mcp_rule_receipts")?;
        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let first = payload(client.call_tool(
            "load",
            json!({"skill": SKILL, "level": "full", "session_id": "rule-a"}),
        )?);
        let later = payload(client.call_tool(
            "load",
            json!({"skill": SKILL, "level": "full", "session_id": "rule-b"}),
        )?);
        let minimal = payload(client.call_tool(
            "load",
            json!({"skill": SKILL, "level": "minimal", "session_id": "rule-a"}),
        )?);
        let preview = payload(client.call_tool(
            "load",
            json!({"skill": SKILL, "level": "full", "no_track": true}),
        )?);
        assert_eq!(minimal["rule_exposures"], json!([]));
        assert_eq!(preview["usage_id"], Value::Null);
        assert_eq!(preview["rule_exposures"], first["rule_exposures"]);
        let exposures = first["rule_exposures"].as_array().unwrap();
        assert_eq!(exposures.len(), 2);
        let exposure = exposures
            .iter()
            .find(|item| item["rule_id"] == RULE)
            .unwrap();
        assert!(
            exposure["content_hash"]
                .as_str()
                .unwrap()
                .starts_with("rule-v1:")
        );
        assert!(
            exposures
                .iter()
                .all(|item| item["rule_id"] != "conditional-rule")
        );

        // Reporting an earlier receipt without a session still targets that
        // disclosure, even after another agent and a summary-only load.
        let report = json!({
            "skill_id": SKILL, "rule_id": RULE, "success": true,
            "usage_id": first["usage_id"]
        });
        let recorded = payload(client.call_tool("outcome", report.clone())?);
        assert_eq!(recorded["usage_id"], first["usage_id"]);
        assert_eq!(recorded["session_id"], "rule-a");
        assert_eq!(recorded["content_hash"], exposure["content_hash"]);
        assert_eq!(recorded["followed"], true);
        assert_eq!(recorded["replayed"], false);
        let mut explicit_retry = report.clone();
        explicit_retry["followed"] = json!(true);
        let retried = payload(client.call_tool("outcome", explicit_retry)?);
        assert_eq!(retried["replayed"], true);
        assert_eq!(retried["content_hash"], recorded["content_hash"]);
        let skipped = payload(client.call_tool(
            "outcome",
            json!({
                "skill_id": SKILL, "rule_id": RULE, "success": false,
                "followed": false, "usage_id": later["usage_id"], "session_id": "rule-b"
            }),
        )?);
        assert_eq!(skipped["followed"], false);

        for invalid in [
            json!({"skill_id": SKILL, "rule_id": RULE, "success": true, "session_id": "rule-a"}),
            json!({"skill_id": SKILL, "success": true, "followed": false, "usage_id": first["usage_id"]}),
            json!({"skill_id": SKILL, "success": true, "rule_id": null, "usage_id": first["usage_id"]}),
            json!({"skill_id": SKILL, "rule_id": RULE, "success": true, "followed": null, "usage_id": first["usage_id"]}),
            json!({"skill_id": SKILL, "rule_id": "conditional-rule", "success": true, "usage_id": first["usage_id"]}),
            json!({"skill_id": SKILL, "rule_id": RULE, "success": true, "usage_id": first["usage_id"], "session_id": "rule-b"}),
            json!({"skill_id": SKILL, "rule_id": RULE, "success": true, "usage_id": minimal["usage_id"]}),
            json!({"skill_id": SKILL, "rule_id": RULE, "success": false, "usage_id": first["usage_id"]}),
            json!({"skill_id": SKILL, "rule_id": RULE, "success": true, "followed": "true", "usage_id": first["usage_id"]}),
        ] {
            let rejected = client.call_tool("outcome", invalid)?;
            assert!(rejected.tool_is_error(), "{}", rejected.raw);
        }
        client.kill();

        let db = rusqlite::Connection::open_with_flags(
            fixture.ms_root.join("ms.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open persisted rule observations");
        let observations: i64 = db
            .query_row("SELECT COUNT(*) FROM rule_outcomes", [], |row| row.get(0))
            .expect("count independent observations");
        let whole_skill_outcomes: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM skill_usage WHERE success_signal IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .expect("count whole-skill outcomes");
        let receipts: i64 = db
            .query_row("SELECT COUNT(*) FROM skill_usage_receipts", [], |row| {
                row.get(0)
            })
            .expect("count tracked disclosures");
        assert_eq!(
            observations, 2,
            "replay and rejected reports must not add evidence"
        );
        assert_eq!(
            whole_skill_outcomes, 0,
            "rule feedback must not infer skill-wide success"
        );
        assert_eq!(receipts, 3, "preview must not create a usable receipt");
        Ok(())
    }

    #[test]
    fn test_mcp_calibration_matches_cli_and_excludes_unfollowed_rules() -> Result<()> {
        let mut fixture = fixture("mcp_rule_calibration")?;
        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let tools = client.list_tools()?;
        assert!(
            tools.result().unwrap()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "calibrate")
        );
        let mut exposure = Value::Null;
        for (index, success) in [true, true, true, false, false].into_iter().enumerate() {
            let loaded = payload(client.call_tool(
                "load",
                json!({
                    "skill": SKILL, "level": "full", "session_id": "calibration-agent"
                }),
            )?);
            exposure = loaded["rule_exposures"].clone();
            payload(client.call_tool("outcome", json!({
                "skill_id": SKILL, "rule_id": RULE, "usage_id": loaded["usage_id"], "success": success
            }))?);
            if index == 3 {
                let insufficient =
                    payload(client.call_tool("calibrate", json!({"skill_id": SKILL}))?);
                assert_eq!(insufficient["min_observations"], 5);
                assert_eq!(insufficient["applied"], false);
                assert_eq!(rule(&insufficient, RULE)["observations"], 4);
                assert_eq!(rule(&insufficient, RULE)["strength"], Value::Null);
            }
        }
        let skipped = payload(client.call_tool(
            "load",
            json!({
                "skill": SKILL, "level": "full", "session_id": "calibration-agent"
            }),
        )?);
        payload(client.call_tool(
            "outcome",
            json!({
                "skill_id": SKILL, "rule_id": RULE, "usage_id": skipped["usage_id"],
                "success": false, "followed": false
            }),
        )?);
        // Whole-skill success supplies no evidence for any unreported rule.
        payload(client.call_tool(
            "outcome",
            json!({
                "skill_id": SKILL, "usage_id": skipped["usage_id"], "success": true
            }),
        )?);

        let proposed = payload(client.call_tool(
            "calibrate",
            json!({
                "skill_id": SKILL, "dry_run": true
            }),
        )?);
        assert_eq!(proposed["applied"], false);
        assert_eq!(proposed["updated_rules"], json!([RULE]));
        let observed = rule(&proposed, RULE);
        assert_eq!(observed["successful"], 3);
        assert_eq!(observed["failed"], 2);
        assert_eq!(observed["not_followed"], 1);
        assert_eq!(observed["observations"], 5);
        assert_eq!(observed["previous_strength"], Value::Null);
        assert!((observed["strength"].as_f64().unwrap() - 4.0 / 7.0).abs() < 1e-12);
        assert_eq!(rule(&proposed, "preserve-context")["observations"], 0);
        assert_eq!(rule(&proposed, "preserve-context")["strength"], Value::Null);

        let native = fixture.run_ms(&["--robot", "calibrate", SKILL, "--dry-run"]);
        fixture.assert_success(&native, "native calibration preview");
        assert_eq!(
            native.json()["calibration"],
            proposed,
            "CLI and MCP must share calibration semantics"
        );
        let applied = payload(client.call_tool("calibrate", json!({"skill_id": SKILL}))?);
        assert_eq!(applied["dry_run"], false);
        assert_eq!(applied["applied"], true);
        assert_eq!(applied["updated_rules"], json!([RULE]));
        let unchanged = payload(client.call_tool("calibrate", json!({"skill_id": SKILL}))?);
        assert_eq!(unchanged["applied"], false);
        assert_eq!(unchanged["updated_rules"], json!([]));
        assert_eq!(
            rule(&unchanged, RULE)["previous_strength"],
            observed["strength"]
        );
        let after = payload(client.call_tool(
            "load",
            json!({
                "skill": SKILL, "level": "full", "no_track": true
            }),
        )?);
        assert_eq!(
            after["rule_exposures"], exposure,
            "learned weights must preserve rule identities"
        );

        for invalid in [
            json!({"skill_id": SKILL, "min_observations": 0}),
            json!({"skill_id": SKILL, "min_observations": -1}),
            json!({"skill_id": SKILL, "min_observations": 1.5}),
            json!({"skill_id": SKILL, "min_observations": "5"}),
            json!({"skill_id": SKILL, "dry_run": "false"}),
            json!({"skill_id": " "}),
            json!({"dry_run": true}),
            json!({"skill_id": SKILL, "unknown": true}),
        ] {
            let rejected = client.call_tool("calibrate", invalid)?;
            assert!(rejected.tool_is_error(), "{}", rejected.raw);
        }
        client.kill();
        Ok(())
    }

    #[test]
    fn test_mcp_meta_load_exposes_rules_with_their_source_receipts() -> Result<()> {
        let fixture = fixture("mcp_meta_rule_receipts")?;
        let meta_dir = fixture.ms_root.join("meta-skills");
        std::fs::create_dir_all(&meta_dir)?;
        std::fs::write(
            meta_dir.join("rule-kit.toml"),
            r#"
[meta_skill]
id = "rule-kit"
name = "Rule Kit"
description = "Observable source rules"
recommended_context_tokens = 2000

[[slices]]
skill_id = "rule-learning"
level = "deep"
required = true
"#,
        )?;
        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let loaded = payload(client.call_tool(
            "load",
            json!({
                "skill": "rule-kit", "session_id": "meta-rules"
            }),
        )?);
        assert_eq!(loaded["type"], "meta_skill");
        let receipts = loaded["usage_receipts"].as_array().unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0]["skill_id"], SKILL);
        let exposures = loaded["rule_exposures"][SKILL].as_array().unwrap();
        assert_eq!(exposures.len(), 2);
        let exposed = exposures
            .iter()
            .find(|item| item["rule_id"] == RULE)
            .unwrap();
        let recorded = payload(client.call_tool("outcome", json!({
            "skill_id": SKILL, "rule_id": RULE, "usage_id": receipts[0]["usage_id"], "success": true
        }))?);
        assert_eq!(recorded["session_id"], "meta-rules");
        assert_eq!(recorded["content_hash"], exposed["content_hash"]);
        let preview = payload(client.call_tool(
            "load",
            json!({
                "skill": "rule-kit", "no_track": true
            }),
        )?);
        assert_eq!(preview["usage_receipts"], json!([]));
        assert_eq!(preview["rule_exposures"], loaded["rule_exposures"]);
        let report = payload(client.call_tool(
            "calibrate",
            json!({
                "skill_id": SKILL, "min_observations": 1, "dry_run": true
            }),
        )?);
        assert_eq!(report["applied"], false);
        assert_eq!(rule(&report, RULE)["observations"], 1);
        assert_eq!(rule(&report, RULE)["content_hash"], exposed["content_hash"]);
        assert_eq!(rule(&report, "preserve-context")["observations"], 0);
        client.kill();
        Ok(())
    }
}

fn setup_mcp_scoped_source_fixture(scenario: &str) -> Result<E2EFixture> {
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    let mut fixture = setup_mcp_fixture(scenario)?;
    for directory in ["alpha", "beta"] {
        let project = fixture.root.join(directory);
        std::fs::create_dir_all(&project)?;
        std::fs::write(project.join(format!("{directory}.flag")), "enabled")?;
    }
    std::fs::write(fixture.root.join("server.flag"), "enabled")?;

    for (skill_id, marker) in [
        ("scoped-prerequisite", "DEPENDENCY"),
        ("scoped-source", "ROOT"),
    ] {
        let mut spec = SkillSpec::new(skill_id, skill_id);
        spec.metadata.description = "Guidance for the requested working directory".to_string();
        if skill_id == "scoped-source" {
            spec.metadata.requires = vec!["scoped-prerequisite".to_string()];
        }
        spec.sections.push(SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: ["alpha", "beta", "server"]
                .into_iter()
                .map(|context| SkillBlock {
                    id: format!("{context}-guidance"),
                    block_type: BlockType::Rule,
                    content: format!(
                        "::: if file:{context}.flag :::\n{marker}_{}_GUIDANCE\n::: endif :::",
                        context.to_uppercase()
                    ),
                })
                .chain(
                    [("legacy", "<"), ("modern", ">=")].map(|(era, op)| SkillBlock {
                        id: format!("{era}-guidance"),
                        block_type: BlockType::Rule,
                        content: format!(
                            "::: if package:next {op} 16.0.0 :::\n{marker}_{}_NEXT\n::: endif :::",
                            era.to_uppercase()
                        ),
                    }),
                )
                .collect(),
        });
        fixture.create_skill_in_layer(
            skill_id,
            &ms::core::spec_lens::compile_markdown(&spec),
            "project",
        )?;
        std::fs::write(
            fixture.skills_dirs["project"]
                .join(skill_id)
                .join("skill.spec.json"),
            serde_json::to_string_pretty(&spec)?,
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index scoped source and prerequisite");
    Ok(fixture)
}

#[test]
fn mcp_exact_package_versions_are_local_to_load_and_pack_requests() -> Result<()> {
    let fixture = setup_mcp_scoped_source_fixture("mcp_package_versions")?;
    let project = fixture.root.join("alpha");
    let manifest = project.join("package.json");
    let legacy_manifest = r#"{"dependencies":{"next":"^15.0.0"}}"#;
    std::fs::write(&manifest, legacy_manifest)?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let tools = client.list_tools()?;
    let tools = tools.result().unwrap()["tools"].as_array().unwrap();
    for (tool, base) in [
        (
            "load",
            json!({
                "skill": "scoped-source", "level": "full", "cwd": project,
                "deps": "full", "no_track": true
            }),
        ),
        (
            "pack",
            json!({
                "skill_ids": ["scoped-source"], "budget_tokens": 2000,
                "cwd": project, "deps": "full", "max_per_group": 5
            }),
        ),
    ] {
        let definition = tools.iter().find(|entry| entry["name"] == tool).unwrap();
        let schema = &definition["inputSchema"]["properties"]["package_versions"];
        assert_eq!(schema["type"], "array");
        assert_eq!(schema["items"]["type"], "string");

        // Keep the same server, project and source. The manifest must govern
        // both sets of instructions again on the very next request.
        for overridden in [false, true, false] {
            let mut arguments = base.clone();
            if overridden {
                arguments["package_versions"] = json!(["next=16.1.0"]);
            }
            let response = client.call_tool(tool, arguments)?;
            assert!(!response.tool_is_error(), "{}", response.raw);
            let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
            let root = if tool == "pack" {
                &payload["skills"][0]
            } else {
                &payload
            };
            let dependency = &payload["dependencies"][0];
            assert_eq!(dependency["skill_id"], "scoped-prerequisite");
            for (view, marker) in [(root, "ROOT"), (dependency, "DEPENDENCY")] {
                let content = view["content"].as_str().unwrap();
                assert!(
                    content.contains(&format!("{marker}_ALPHA_GUIDANCE")),
                    "{content}"
                );
                assert_eq!(
                    content.contains(&format!("{marker}_MODERN_NEXT")),
                    overridden,
                    "{tool}: {content}"
                );
                assert_eq!(
                    content.contains(&format!("{marker}_LEGACY_NEXT")),
                    !overridden,
                    "{tool}: {content}"
                );
            }
        }

        for invalid in [
            json!("next=16.1.0"),
            json!([42]),
            json!(["next=^16.1.0"]),
            json!(["next=16.1"]),
            json!(["next=16.1.0", "next=15.0.0"]),
            json!(["next=16.1.0", "next=16.1.0"]),
        ] {
            let mut arguments = base.clone();
            arguments["package_versions"] = invalid;
            if tool == "load" {
                arguments["no_track"] = json!(false);
            }
            let response = client.call_tool(tool, arguments)?;
            assert!(response.tool_is_error(), "{}", response.raw);
        }
    }
    client.kill();
    assert_eq!(std::fs::read_to_string(manifest)?, legacy_manifest);
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    for id in ["scoped-source", "scoped-prerequisite"] {
        assert_eq!(db.count_skill_usage(id)?, 0);
    }
    Ok(())
}

#[test]
fn test_mcp_load_uses_request_directory_for_sources_and_prerequisites() -> Result<()> {
    let fixture = setup_mcp_scoped_source_fixture("mcp_load_request_context")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    for (directory, level) in [("alpha", "full"), ("beta", "overview")] {
        let project = fixture.root.join(directory);
        let response = client.call_tool(
            "load",
            json!({"skill": "scoped-source", "cwd": project, "level": level}),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(payload["cwd"], project.to_string_lossy().as_ref());
        let marker = directory.to_uppercase();
        let content = payload["content"].as_str().unwrap();
        assert!(
            content.contains(&format!("ROOT_{marker}_GUIDANCE")),
            "{content}"
        );
        assert!(!content.contains("ROOT_SERVER_GUIDANCE"), "{content}");
        let dependencies = payload["dependencies"].as_array().unwrap();
        assert_eq!(dependencies.len(), 1, "{payload}");
        assert_eq!(dependencies[0]["skill_id"], "scoped-prerequisite");
        let prerequisite = dependencies[0]["content"].as_str().unwrap();
        assert!(
            prerequisite.contains(&format!("DEPENDENCY_{marker}_GUIDANCE")),
            "{prerequisite}"
        );
        for other in ["ALPHA", "BETA", "SERVER"] {
            if other != marker {
                assert!(!content.contains(&format!("ROOT_{other}_GUIDANCE")));
                assert!(!prerequisite.contains(&format!("DEPENDENCY_{other}_GUIDANCE")));
            }
        }
    }

    let response = client.call_tool(
        "load",
        json!({
            "skill": "scoped-source",
            "cwd": fixture.root.join("alpha"),
            "pack": 2000,
            "deps": "full"
        }),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let packed: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert!(
        packed["content"]
            .as_str()
            .unwrap()
            .contains("ROOT_ALPHA_GUIDANCE")
    );
    assert!(
        packed["dependencies"][0]["content"]
            .as_str()
            .unwrap()
            .contains("DEPENDENCY_ALPHA_GUIDANCE")
    );
    assert!(packed["token_estimate"].as_u64().unwrap() <= 2000);

    let response = client.call_tool("load", json!({"skill": "scoped-source", "level": "full"}))?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let default: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(default["cwd"], fixture.root.to_string_lossy().as_ref());
    let content = default["content"].as_str().unwrap();
    assert!(content.contains("ROOT_SERVER_GUIDANCE"));
    assert!(!content.contains("ROOT_ALPHA_GUIDANCE"));
    assert!(!content.contains("ROOT_BETA_GUIDANCE"));

    for cwd in [
        json!(""),
        json!(42),
        json!(fixture.root.join("missing-directory")),
        json!(fixture.root.join("server.flag")),
    ] {
        let response = client.call_tool("load", json!({"skill": "scoped-source", "cwd": cwd}))?;
        assert!(response.tool_is_error(), "{}", response.raw);
    }
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_load_discovers_meta_skills_in_each_request_project() -> Result<()> {
    use ms::meta_skills::{
        MetaDisclosureLevel, MetaSkillDoc, MetaSkillHeader, MetaSkillSliceRef, PinStrategy,
        SliceCondition,
    };

    let fixture = setup_mcp_scoped_source_fixture("mcp_load_project_meta")?;
    for directory in ["alpha", "beta"] {
        let definition = MetaSkillDoc {
            meta_skill: MetaSkillHeader {
                id: "project-kit".to_string(),
                name: format!("{directory} kit"),
                description: format!("Guidance for the {directory} project"),
                pin_strategy: PinStrategy::LocalInstalled,
                metadata: Default::default(),
                min_context_tokens: 0,
                recommended_context_tokens: 2000,
            },
            slices: vec![MetaSkillSliceRef {
                skill_id: "scoped-source".to_string(),
                slice_ids: vec![format!("{directory}-guidance")],
                level: Some(MetaDisclosureLevel::Deep),
                priority: 10,
                required: true,
                conditions: vec![SliceCondition::FileExists {
                    value: format!("{directory}.flag"),
                }],
            }],
        };
        let meta_dir = fixture.root.join(directory).join(".ms/meta-skills");
        std::fs::create_dir_all(&meta_dir)?;
        std::fs::write(
            meta_dir.join("project-kit.toml"),
            toml::to_string_pretty(&definition).expect("serialize project meta-skill"),
        )?;
    }

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    for directory in ["alpha", "beta"] {
        let project = fixture.root.join(directory);
        let response = client.call_tool(
            "load",
            json!({"skill": "project-kit", "cwd": project, "pack": 2000}),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(payload["type"], "meta_skill");
        assert_eq!(payload["name"], format!("{directory} kit"));
        assert_eq!(payload["cwd"], project.to_string_lossy().as_ref());
        assert_eq!(payload["slices_included"], 2, "{payload}");
        assert_eq!(
            payload["source_skill_ids"],
            json!(["scoped-prerequisite", "scoped-source"]),
            "{payload}"
        );
        let content = payload["content"].as_str().unwrap();
        let marker = directory.to_uppercase();
        let prerequisite = content
            .find(&format!("DEPENDENCY_{marker}_GUIDANCE"))
            .expect("the request project's prerequisite must be disclosed");
        let dependent = content
            .find(&format!("ROOT_{marker}_GUIDANCE"))
            .expect("the request project's source must be disclosed");
        assert!(prerequisite < dependent, "{content}");
        for other in ["ALPHA", "BETA", "SERVER"] {
            if other != marker {
                assert!(!content.contains(&format!("DEPENDENCY_{other}_GUIDANCE")));
                assert!(!content.contains(&format!("ROOT_{other}_GUIDANCE")));
            }
        }
        assert_eq!(
            payload["token_estimate"].as_u64().unwrap(),
            content.len().div_ceil(4) as u64
        );
        assert!(payload["token_estimate"].as_u64().unwrap() <= 2000);

        let packed = client.call_tool(
            "pack",
            json!({"skill_ids": ["project-kit"], "cwd": project, "budget_tokens": 2000}),
        )?;
        assert!(!packed.tool_is_error(), "{}", packed.raw);
        let packed: Value = serde_json::from_str(packed.tool_text().unwrap())?;
        let kit = &packed["skills"][0];
        for key in [
            "type",
            "name",
            "content",
            "source_skill_ids",
            "token_estimate",
        ] {
            assert_eq!(kit[key], payload[key], "{directory}: {key}");
        }
        // The kit's own document already contains its prerequisite slices.
        assert_eq!(packed["dependencies"], json!([]));
    }

    // Project-local definitions must not leak into later requests without cwd.
    let response = client.call_tool("load", json!({"skill": "project-kit"}))?;
    assert!(response.tool_is_error(), "{}", response.raw);
    let response = client.call_tool(
        "pack",
        json!({"skill_ids": ["project-kit"], "budget_tokens": 2000}),
    )?;
    assert!(response.tool_is_error(), "{}", response.raw);
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_complete_load_returns_archived_companion_contents() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_complete_companions")?;
    let package = fixture.skills_dirs["project"].join("rust-error-handling");
    std::fs::create_dir_all(package.join("scripts/nested"))?;
    std::fs::write(
        package.join("scripts/nested/verify.sh"),
        "echo MCP_COMPANION_PAYLOAD\n",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index MCP companion package");
    std::fs::rename(&package, fixture.root.join("moved-mcp-source"))?;

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "load",
        json!({"skill": "rust-error-handling", "level": "complete"}),
    )?;
    assert!(!response.tool_is_error());
    let complete: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(complete["level"], "complete");
    assert_eq!(complete["assets"][0]["path"], "scripts/nested/verify.sh");
    assert_eq!(
        complete["assets"][0]["content"],
        "echo MCP_COMPANION_PAYLOAD\n"
    );
    assert_eq!(complete["scripts"][0]["language"], "bash");

    let response = client.call_tool(
        "load",
        json!({"skill": "rust-error-handling", "level": "full"}),
    )?;
    assert!(!response.tool_is_error());
    let full: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(full["assets"], json!([]));
    assert!(
        complete["token_estimate"].as_u64().unwrap() > full["token_estimate"].as_u64().unwrap()
    );
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_load_respects_packing_failure_and_minimal_disclosure() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_load_budget_and_minimal")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    let rejected = client.call_tool("load", json!({"skill": "rust-error-handling", "pack": 1}))?;
    assert!(rejected.tool_is_error(), "an impossible pack must fail");
    assert!(
        !rejected
            .tool_text()
            .unwrap_or_default()
            .contains("fn read_file"),
        "a packing failure must not return the unrestricted skill body"
    );

    let minimal = client.call_tool(
        "load",
        json!({"skill": "rust-error-handling", "level": "minimal"}),
    )?;
    assert!(!minimal.tool_is_error());
    let payload: Value = serde_json::from_str(minimal.tool_text().unwrap())?;
    assert_eq!(payload["content"], "");
    assert_eq!(payload["level"], "minimal");

    for invalid in [
        json!({"skill": "rust-error-handling", "pack": -1}),
        json!({"skill": "rust-error-handling", "pack": "100"}),
        json!({"skill": "rust-error-handling", "level": "typo"}),
        json!({"skill": "rust-error-handling", "full": "false"}),
    ] {
        let rejected = client.call_tool("load", invalid)?;
        assert!(rejected.tool_is_error(), "{}", rejected.raw);
        assert!(
            !rejected.tool_text().unwrap().contains("fn read_file"),
            "invalid disclosure arguments must not fall back to unrestricted content"
        );
    }
    client.kill();
    Ok(())
}

fn setup_mcp_packing_fixture(scenario: &str) -> Result<E2EFixture> {
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    let mut fixture = setup_mcp_fixture(scenario)?;
    let mut spec = SkillSpec::new("mcp-packing", "MCP Packing");
    spec.metadata.description = "Constrained packing instructions".to_string();
    spec.sections.push(SkillSection {
        id: "choices".to_string(),
        title: "Choices".to_string(),
        blocks: [
            ("rule-one", BlockType::Rule, "RULE_GUIDANCE_1"),
            ("rule-two", BlockType::Rule, "RULE_GUIDANCE_2"),
            ("risk-one", BlockType::Pitfall, "RISK_GUIDANCE_1"),
            ("risk-two", BlockType::Pitfall, "RISK_GUIDANCE_2"),
            ("exec-one", BlockType::Command, "EXEC_GUIDANCE_1"),
        ]
        .into_iter()
        .map(|(id, block_type, marker)| SkillBlock {
            id: id.to_string(),
            block_type,
            // Equal-sized slices make the selection depend on packing strategy.
            content: format!("{marker} {}", "x".repeat(100)),
        })
        .collect(),
    });
    let mut child = SkillSpec::new("mcp-packing-child", "MCP Packing Child");
    child.metadata.description = "Inherited packing instructions".to_string();
    child.extends = Some("mcp-packing".to_string());
    child.sections.push(SkillSection {
        id: "child".to_string(),
        title: "Child".to_string(),
        blocks: vec![SkillBlock {
            id: "child-check".to_string(),
            block_type: BlockType::Rule,
            content: "CHILD_GUIDANCE: use the inherited checks.".to_string(),
        }],
    });

    for spec in [spec, child] {
        fixture.create_skill_in_layer(
            &spec.metadata.id,
            &ms::core::spec_lens::compile_markdown(&spec),
            "project",
        )?;
        std::fs::write(
            fixture.skills_dirs["project"]
                .join(&spec.metadata.id)
                .join("skill.spec.json"),
            serde_json::to_string_pretty(&spec)?,
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index canonical packing fixtures");
    Ok(fixture)
}

fn setup_mcp_multi_pack_fixture(scenario: &str) -> Result<E2EFixture> {
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    let mut fixture = setup_mcp_packing_fixture(scenario)?;
    for (id, marker) in [
        ("pack-shared", "SHARED_PACK_PREREQUISITE"),
        ("pack-first", "FIRST_PACK_ROOT"),
        ("pack-second", "SECOND_PACK_ROOT"),
    ] {
        let mut spec = SkillSpec::new(id, id);
        spec.metadata.description = "Explicit multi-skill packing fixture".into();
        if id != "pack-shared" {
            spec.metadata.requires = vec!["pack-shared".into()];
        }
        if id == "pack-second" {
            spec.extends = Some("mcp-packing".into());
        }
        spec.sections.push(SkillSection {
            id: "root".into(),
            title: "Root".into(),
            blocks: vec![SkillBlock {
                id: "root-guidance".into(),
                block_type: BlockType::Rule,
                content: marker.into(),
            }],
        });
        fixture.create_skill_in_layer(
            id,
            &ms::core::spec_lens::compile_markdown(&spec),
            "project",
        )?;
        std::fs::write(
            fixture.skills_dirs["project"]
                .join(id)
                .join("skill.spec.json"),
            serde_json::to_vec_pretty(&spec)?,
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index explicit pack fixtures");
    let alias = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "pack-alias",
        "--target",
        "pack-first",
    ]);
    fixture.assert_success(&alias, "create explicit pack alias");
    Ok(fixture)
}

fn write_mcp_pack_kit(
    fixture: &E2EFixture,
    id: &str,
    source: &str,
    pin_strategy: ms::meta_skills::PinStrategy,
    conditions: Vec<ms::meta_skills::SliceCondition>,
) -> Result<()> {
    use ms::meta_skills::{MetaDisclosureLevel, MetaSkillDoc, MetaSkillHeader, MetaSkillSliceRef};

    let definition = MetaSkillDoc {
        meta_skill: MetaSkillHeader {
            id: id.into(),
            name: format!("{id} task kit"),
            description: "Explicitly selected task-kit guidance".into(),
            pin_strategy,
            metadata: Default::default(),
            min_context_tokens: 0,
            recommended_context_tokens: 2000,
        },
        slices: vec![MetaSkillSliceRef {
            skill_id: source.into(),
            slice_ids: Vec::new(),
            level: Some(MetaDisclosureLevel::Deep),
            priority: 10,
            required: true,
            conditions,
        }],
    };
    let directory = fixture.ms_root.join("meta-skills");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(
        directory.join(format!("{id}.toml")),
        toml::to_string_pretty(&definition).expect("serialize task-kit fixture"),
    )?;
    Ok(())
}

#[test]
fn test_mcp_pack_mixes_task_kits_and_skills_without_false_dependency_credit() -> Result<()> {
    use ms::meta_skills::PinStrategy;

    let fixture = setup_mcp_multi_pack_fixture("mcp_pack_mixed_task_kits")?;
    // A kit and an ordinary skill may have the same ID. Exact lookup selects
    // the kit, while the existing alias still selects the indexed skill.
    write_mcp_pack_kit(
        &fixture,
        "pack-first",
        "pack-shared",
        PinStrategy::LocalInstalled,
        Vec::new(),
    )?;
    let state_paths = [
        "suggestion_tracking.json",
        "cooldowns.json",
        "contextual_bandit.json",
        "bandit.json",
        "pending-feedback.json",
    ];
    let before: Vec<_> = state_paths
        .iter()
        .map(|path| std::fs::read(fixture.ms_root.join(path)).ok())
        .collect();
    let cache_count = || {
        let db = rusqlite::Connection::open_with_flags(
            fixture.ms_root.join("ms.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open fixture database");
        db.query_row("SELECT COUNT(*) FROM resolved_skill_cache", [], |row| {
            row.get::<_, i64>(0)
        })
        .expect("count cached resolutions")
    };
    let cached_before = cache_count();
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let mut individual = Vec::new();
    for skill in ["pack-first", "pack-alias"] {
        let response = client.call_tool(
            "load",
            json!({"skill": skill, "pack": 4000, "deps": "full", "no_track": true}),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        individual.push(serde_json::from_str::<Value>(
            response.tool_text().unwrap(),
        )?);
    }
    // Recommendations identify the root kind explicitly so a same-name kit
    // cannot redirect the caller to different guidance when it is selected.
    for (kind, expected) in [("meta_skill", &individual[0]), ("skill", &individual[1])] {
        let response = client.call_tool(
            "load",
            json!({"skill": "pack-first", "kind": kind, "pack": 4000, "deps": "full", "no_track": true}),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let loaded: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(loaded["type"], kind);
        assert_eq!(loaded["skill_id"], expected["skill_id"]);
        assert_eq!(loaded["content"], expected["content"]);
        assert_eq!(loaded["token_estimate"], expected["token_estimate"]);
    }
    for arguments in [
        json!({"skill": "pack-second", "kind": "meta_skill", "no_track": true}),
        json!({"skill": "pack-first", "kind": "unknown", "no_track": true}),
    ] {
        let rejected = client.call_tool("load", arguments)?;
        assert!(rejected.tool_is_error(), "{}", rejected.raw);
    }
    let budget: u64 = individual
        .iter()
        .map(|root| root["token_estimate"].as_u64().unwrap())
        .sum();
    let arguments = json!({
        "skill_ids": ["pack-first", "pack-alias", "pack-first", "pack-alias"],
        "budget_tokens": budget, "deps": "full"
    });
    let response = client.call_tool("pack", arguments.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let packed: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(packed["status"], "ok");
    assert_eq!(packed["skills"].as_array().unwrap().len(), 2);
    assert_eq!(packed["skills"][0]["type"], "meta_skill");
    assert_eq!(packed["skills"][1]["type"], "skill");
    for (index, loaded) in individual.iter().enumerate() {
        assert_eq!(packed["skills"][index]["skill_id"], loaded["skill_id"]);
        assert_eq!(packed["skills"][index]["name"], loaded["name"]);
        assert_eq!(packed["skills"][index]["content"], loaded["content"]);
    }
    assert_eq!(
        packed["skills"][0]["source_skill_ids"],
        json!(["pack-shared"])
    );
    assert_eq!(
        packed["skills"][0]["token_estimate"],
        individual[0]["token_estimate"]
    );
    assert_eq!(
        packed["skills"][1]["token_estimate"],
        individual[1]["root_token_estimate"]
    );
    // A partial kit is not evidence that an ordinary prerequisite view has
    // already been loaded. The later ordinary root receives and pays for it.
    assert_eq!(packed["dependencies"], individual[1]["dependencies"]);
    assert_eq!(packed["dependencies"].as_array().unwrap().len(), 1);
    assert_eq!(packed["dependencies"][0]["skill_id"], "pack-shared");
    assert_eq!(packed["requests"][0]["kind"], "meta_skill");
    assert_eq!(packed["requests"][1]["kind"], "skill");
    for index in 2..4 {
        assert_eq!(packed["requests"][index]["status"], "duplicate");
        assert_eq!(packed["requests"][index]["duplicate_of"], index - 2);
        assert_eq!(packed["requests"][index]["packed_index"], index - 2);
        assert_eq!(packed["requests"][index]["token_estimate"], 0);
    }
    assert_eq!(packed["token_estimate"], budget);
    assert_eq!(packed["remaining_tokens"], 0);
    let repeated = client.call_tool("pack", arguments)?;
    assert!(!repeated.tool_is_error(), "{}", repeated.raw);
    assert_eq!(
        serde_json::from_str::<Value>(repeated.tool_text().unwrap())?,
        packed
    );
    client.kill();

    for (path, before) in state_paths.iter().zip(before) {
        assert_eq!(
            std::fs::read(fixture.ms_root.join(path)).ok(),
            before,
            "{path}"
        );
    }
    assert_eq!(cache_count(), cached_before);
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    for id in ["pack-first", "pack-shared"] {
        assert_eq!(db.count_skill_usage(id)?, 0);
        assert_eq!(db.count_skill_feedback(id)?, 0);
    }
    Ok(())
}

#[test]
fn test_mcp_pack_keeps_valid_roots_when_other_task_kit_definitions_are_broken() -> Result<()> {
    use ms::meta_skills::PinStrategy;

    let fixture = setup_mcp_multi_pack_fixture("mcp_pack_broken_kit_discovery")?;
    write_mcp_pack_kit(
        &fixture,
        "working-kit",
        "pack-shared",
        PinStrategy::LocalInstalled,
        Vec::new(),
    )?;
    let directory = fixture.ms_root.join("meta-skills");
    std::fs::write(
        directory.join("a-invalid-definition.toml"),
        r#"[meta_skill]
id = "pack-second"
name = "Rejected task kit"
description = "This kit has no instruction slices"
"#,
    )?;
    std::fs::write(
        directory.join("b-invalid-syntax.toml"),
        "[meta_skill]\nid = \"broken-syntax-kit\"\nname = [\n",
    )?;
    // A failed read cannot supply a reliable kit ID. In particular, its
    // filename must not shadow the ordinary skill with the same spelling.
    std::fs::write(directory.join("pack-first.toml"), [0xff, 0xfe])?;

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "pack",
        json!({"skill_ids": ["pack-first", "working-kit"], "budget_tokens": 4000}),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let healthy: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(healthy["status"], "ok");
    assert_eq!(healthy["skills"][0]["skill_id"], "pack-first");
    assert_eq!(healthy["skills"][0]["type"], "skill");
    assert_eq!(healthy["skills"][1]["skill_id"], "working-kit");
    assert_eq!(healthy["skills"][1]["type"], "meta_skill");
    let warnings = healthy["requests"][0]["warnings"].to_string();
    for path in [
        "a-invalid-definition.toml",
        "b-invalid-syntax.toml",
        "pack-first.toml",
    ] {
        assert!(warnings.contains(path), "{warnings}");
    }

    let response = client.call_tool(
        "pack",
        json!({
            "skill_ids": [
                "pack-second", "pack-second", "broken-syntax-kit", "pack-first", "working-kit"
            ],
            "budget_tokens": 4000
        }),
    )?;
    assert!(response.tool_is_error(), "{}", response.raw);
    let partial: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(partial["status"], "partial");
    // A rejected definition with a readable ID remains a kit failure, even
    // when an indexed ordinary skill owns the same ID.
    assert_eq!(partial["requests"][0]["kind"], "meta_skill");
    assert_eq!(partial["requests"][0]["status"], "error");
    let rejection = partial["requests"][0]["error"].as_str().unwrap();
    assert!(
        rejection.contains("a-invalid-definition.toml"),
        "{rejection}"
    );
    assert!(rejection.contains("at least one slice"), "{rejection}");
    assert_eq!(partial["requests"][1]["status"], "duplicate");
    assert_eq!(partial["requests"][1]["duplicate_of"], 0);
    assert_eq!(partial["requests"][1]["packed_index"], Value::Null);
    assert_eq!(
        partial["requests"][1]["error"],
        partial["requests"][0]["error"]
    );
    assert_eq!(partial["requests"][2]["status"], "error");
    assert!(
        partial["requests"][2]["warnings"]
            .to_string()
            .contains("b-invalid-syntax.toml")
    );
    for request in partial["requests"].as_array().unwrap().iter().take(3) {
        assert_eq!(request["token_estimate"], 0);
        assert_eq!(request["budget_available"], 4000);
    }
    assert_eq!(partial["skills"], healthy["skills"]);
    assert_eq!(partial["dependencies"], healthy["dependencies"]);
    assert_eq!(partial["token_estimate"], healthy["token_estimate"]);

    // Preserve root precedence for both successful and rejected definitions:
    // a project rejection cannot silently reveal an older kit, and a valid
    // project override can repair an earlier invalid definition.
    let project = fixture.root.join("kit-overrides");
    let project_kits = project.join(".ms/meta-skills");
    std::fs::create_dir_all(&project_kits)?;
    std::fs::write(
        project_kits.join("working-kit.toml"),
        r#"[meta_skill]
id = "working-kit"
name = "Rejected project override"
description = "The newer definition must report its missing slices"
"#,
    )?;
    let mut repaired: ms::meta_skills::MetaSkillDoc = toml::from_str(&std::fs::read_to_string(
        directory.join("working-kit.toml"),
    )?)
    .expect("parse the valid task-kit fixture");
    repaired.meta_skill.id = "pack-second".into();
    repaired.meta_skill.name = "Repaired project task kit".into();
    std::fs::write(
        project_kits.join("pack-second.toml"),
        toml::to_string_pretty(&repaired).expect("serialize the repaired project task kit"),
    )?;
    let response = client.call_tool(
        "pack",
        json!({
            "skill_ids": ["working-kit", "pack-second"],
            "budget_tokens": 4000,
            "cwd": project
        }),
    )?;
    assert!(response.tool_is_error(), "{}", response.raw);
    let overridden: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(overridden["status"], "partial");
    assert_eq!(overridden["requests"][0]["status"], "error");
    assert_eq!(overridden["requests"][0]["token_estimate"], 0);
    assert!(
        overridden["requests"][0]["error"]
            .as_str()
            .unwrap()
            .contains("kit-overrides")
    );
    assert_eq!(overridden["requests"][1]["status"], "packed");
    assert_eq!(overridden["requests"][1]["budget_available"], 4000);
    assert_eq!(overridden["skills"].as_array().unwrap().len(), 1);
    assert_eq!(overridden["skills"][0]["type"], "meta_skill");
    assert_eq!(overridden["skills"][0]["skill_id"], "pack-second");
    assert_eq!(overridden["skills"][0]["name"], "Repaired project task kit");
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_pack_isolates_unavailable_task_kits_and_preserves_the_shared_budget() -> Result<()> {
    use ms::meta_skills::{PinStrategy, SliceCondition};

    let fixture = setup_mcp_multi_pack_fixture("mcp_pack_kit_failures")?;
    for (id, pin, conditions) in [
        ("good-kit", PinStrategy::LocalInstalled, Vec::new()),
        (
            "wrong-version-kit",
            PinStrategy::ExactVersion("999.0.0".into()),
            Vec::new(),
        ),
        (
            "inactive-kit",
            PinStrategy::LocalInstalled,
            vec![SliceCondition::FileExists {
                value: "not-present.flag".into(),
            }],
        ),
    ] {
        write_mcp_pack_kit(&fixture, id, "pack-shared", pin, conditions)?;
    }
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "pack",
        json!({
            "skill_ids": ["wrong-version-kit", "wrong-version-kit", "inactive-kit", "pack-second", "good-kit"],
            "budget_tokens": 4000, "deps": "full"
        }),
    )?;
    assert!(response.tool_is_error(), "{}", response.raw);
    let partial: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["requests"][0]["status"], "error");
    assert!(
        partial["requests"][0]["error"]
            .as_str()
            .unwrap()
            .contains("999.0.0")
    );
    assert_eq!(partial["requests"][1]["status"], "duplicate");
    assert_eq!(partial["requests"][1]["packed_index"], Value::Null);
    assert_eq!(
        partial["requests"][1]["error"],
        partial["requests"][0]["error"]
    );
    assert_eq!(partial["requests"][2]["status"], "skipped");
    assert!(
        partial["requests"][2]["error"]
            .as_str()
            .unwrap()
            .contains("no task-kit instruction slices")
    );
    for request in partial["requests"].as_array().unwrap().iter().take(3) {
        assert_eq!(request["token_estimate"], 0);
        assert_eq!(request["budget_available"], 4000);
    }
    assert_eq!(partial["requests"][3]["status"], "packed");
    assert_eq!(partial["requests"][3]["budget_available"], 4000);
    assert_eq!(partial["requests"][4]["status"], "packed");
    assert_eq!(partial["skills"][0]["skill_id"], "pack-second");
    assert_eq!(partial["skills"][1]["skill_id"], "good-kit");

    let single = client.call_tool(
        "pack",
        json!({"skill_ids": ["good-kit"], "budget_tokens": 2000}),
    )?;
    assert!(!single.tool_is_error(), "{}", single.raw);
    let single: Value = serde_json::from_str(single.tool_text().unwrap())?;
    let budget = single["token_estimate"].as_u64().unwrap();
    let exhausted = client.call_tool(
        "pack",
        json!({"skill_ids": ["good-kit", "pack-second", "good-kit"], "budget_tokens": budget}),
    )?;
    assert!(exhausted.tool_is_error(), "{}", exhausted.raw);
    let exhausted: Value = serde_json::from_str(exhausted.tool_text().unwrap())?;
    assert_eq!(exhausted["requests"][1]["status"], "skipped");
    assert_eq!(exhausted["requests"][1]["budget_available"], 0);
    assert_eq!(exhausted["requests"][2]["status"], "duplicate");
    assert_eq!(exhausted["requests"][2]["packed_index"], 0);
    assert_eq!(exhausted["token_estimate"], budget);
    assert_eq!(exhausted["skills"], single["skills"]);

    let too_small = client.call_tool(
        "pack",
        json!({"skill_ids": ["good-kit"], "budget_tokens": 1}),
    )?;
    assert!(too_small.tool_is_error(), "{}", too_small.raw);
    let too_small: Value = serde_json::from_str(too_small.tool_text().unwrap())?;
    assert_eq!(too_small["status"], "unavailable");
    assert_eq!(too_small["token_estimate"], 0);
    assert_eq!(too_small["skills"], json!([]));
    assert_eq!(too_small["dependencies"], json!([]));
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_pack_honors_task_kit_contracts_and_request_local_package_versions() -> Result<()> {
    use ms::meta_skills::PinStrategy;

    let fixture = setup_mcp_scoped_source_fixture("mcp_pack_kit_contracts")?;
    write_mcp_pack_kit(
        &fixture,
        "version-kit",
        "scoped-source",
        PinStrategy::LocalInstalled,
        Vec::new(),
    )?;
    let project = fixture.root.join("alpha");
    let manifest = project.join("package.json");
    let legacy_manifest = r#"{"dependencies":{"next":"^15.0.0"}}"#;
    std::fs::write(&manifest, legacy_manifest)?;
    std::fs::write(
        fixture.ms_root.join("contracts.json"),
        serde_json::to_vec_pretty(&json!([{
            "id": "modern-guidance",
            "description": "Require the modern source instruction",
            "required_groups": [],
            "mandatory_slices": ["scoped-source:modern-guidance"],
            "max_per_group": 5,
            "group_weights": null,
            "tag_weights": null
        }]))?,
    )?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let base = json!({
        "skill_ids": ["version-kit"], "budget_tokens": 2000,
        "cwd": project, "deps": "full", "max_per_group": 5
    });
    for overridden in [false, true, false] {
        let mut arguments = base.clone();
        if overridden {
            arguments["package_versions"] = json!(["next=16.1.0"]);
            arguments["contract_id"] = json!("modern-guidance");
        }
        let response = client.call_tool("pack", arguments)?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let packed: Value = serde_json::from_str(response.tool_text().unwrap())?;
        let content = packed["skills"][0]["content"].as_str().unwrap();
        for marker in ["ROOT", "DEPENDENCY"] {
            assert!(
                content.contains(&format!("{marker}_ALPHA_GUIDANCE")),
                "{content}"
            );
            assert_eq!(
                content.contains(&format!("{marker}_MODERN_NEXT")),
                overridden,
                "{content}"
            );
            assert_eq!(
                content.contains(&format!("{marker}_LEGACY_NEXT")),
                !overridden,
                "{content}"
            );
            assert!(!content.contains(&format!("{marker}_SERVER_GUIDANCE")));
            assert!(!content.contains(&format!("{marker}_BETA_GUIDANCE")));
        }
        assert_eq!(packed["token_estimate"], content.len().div_ceil(4));
        assert_eq!(packed["dependencies"], json!([]));
    }
    let mut inactive_contract = base.clone();
    inactive_contract["contract_id"] = json!("modern-guidance");
    let response = client.call_tool("pack", inactive_contract)?;
    assert!(response.tool_is_error(), "{}", response.raw);
    let rejected: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(rejected["status"], "unavailable");
    assert_eq!(rejected["token_estimate"], 0);
    assert!(
        rejected["requests"][0]["error"]
            .as_str()
            .unwrap()
            .contains("missing or inactive")
    );

    let mut without_dependencies = base;
    without_dependencies["deps"] = json!("off");
    let response = client.call_tool("pack", without_dependencies)?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let root_only: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(
        root_only["skills"][0]["source_skill_ids"],
        json!(["scoped-source"])
    );
    assert!(
        !root_only["skills"][0]["content"]
            .as_str()
            .unwrap()
            .contains("DEPENDENCY_")
    );
    client.kill();
    assert_eq!(std::fs::read_to_string(manifest)?, legacy_manifest);
    Ok(())
}

#[test]
fn test_mcp_pack_shares_prerequisites_deduplicates_aliases_and_preserves_state() -> Result<()> {
    let mut fixture = setup_mcp_multi_pack_fixture("mcp_multi_pack_shared")?;
    let state_paths = [
        "suggestion_tracking.json",
        "cooldowns.json",
        "contextual_bandit.json",
        "bandit.json",
        "pending-feedback.json",
    ];
    let before: Vec<_> = state_paths
        .iter()
        .map(|path| std::fs::read(fixture.ms_root.join(path)).ok())
        .collect();
    let db_path = fixture.ms_root.join("ms.db");
    let cache_count = || {
        let db = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open fixture database for inspection");
        db.query_row(
            "SELECT COUNT(*) FROM resolved_skill_cache WHERE skill_id = ?1",
            ["pack-second"],
            |row| row.get::<_, i64>(0),
        )
        .expect("count cached resolutions")
    };
    let cached_before = cache_count();
    let mut cli_roots = Vec::new();
    for id in ["pack-first", "pack-second"] {
        let loaded = fixture.run_ms(&[
            "--robot",
            "load",
            id,
            "--pack",
            "4000",
            "--deps",
            "full",
            "--no-track",
        ]);
        fixture.assert_success(&loaded, "read individual root for pack parity");
        cli_roots.push(loaded.json()["data"].clone());
    }
    let dependency_tokens = cli_roots[0]["dependencies"][0]["token_count"]
        .as_u64()
        .unwrap();
    let budget = cli_roots
        .iter()
        .map(|root| root["token_count"].as_u64().unwrap())
        .sum::<u64>()
        - dependency_tokens;

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let tools = client.list_tools()?;
    let pack_tool = tools.result().unwrap()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "pack")
        .expect("pack tool advertised");
    assert_eq!(pack_tool["inputSchema"]["additionalProperties"], false);
    assert_eq!(
        pack_tool["inputSchema"]["required"],
        json!(["skill_ids", "budget_tokens"])
    );

    let arguments = json!({
        "skill_ids": ["pack-alias", "pack-second", "pack-first"],
        "budget_tokens": budget,
        "deps": "full"
    });
    let response = client.call_tool("pack", arguments.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let packed: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(packed["status"], "ok");
    assert_eq!(packed["selection_order"], "caller");
    assert_eq!(packed["skills"].as_array().unwrap().len(), 2);
    assert_eq!(packed["dependencies"].as_array().unwrap().len(), 1);
    assert_eq!(packed["dependencies"][0], cli_roots[0]["dependencies"][0]);
    assert!(
        packed["dependencies"][0]["content"]
            .as_str()
            .unwrap()
            .contains("SHARED_PACK_PREREQUISITE")
    );
    for (index, cli) in cli_roots.iter().enumerate() {
        assert_eq!(packed["skills"][index]["skill_id"], cli["skill_id"]);
        assert_eq!(packed["skills"][index]["content"], cli["content"]);
        assert_eq!(
            packed["skills"][index]["token_estimate"],
            cli["root_token_count"]
        );
        assert_eq!(
            packed["skills"][index]["dependencies_loaded"],
            json!(["pack-shared"])
        );
        assert_eq!(packed["requests"][index]["status"], "packed");
    }
    assert_eq!(packed["requests"][2]["status"], "duplicate");
    assert_eq!(packed["requests"][2]["duplicate_of"], 0);
    assert_eq!(packed["requests"][2]["packed_index"], 0);
    assert_eq!(packed["requests"][2]["token_estimate"], 0);
    let charged: u64 = packed["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|request| request["token_estimate"].as_u64().unwrap())
        .sum();
    let disclosed: u64 = packed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| root["token_estimate"].as_u64().unwrap())
        .sum::<u64>()
        + packed["dependencies"][0]["token_count"].as_u64().unwrap();
    assert_eq!(packed["token_estimate"], charged);
    assert_eq!(charged, disclosed);
    assert!(charged <= budget);
    assert_eq!(packed["remaining_tokens"], budget - charged);
    let repeated = client.call_tool("pack", arguments)?;
    assert!(!repeated.tool_is_error(), "{}", repeated.raw);
    assert_eq!(
        serde_json::from_str::<Value>(repeated.tool_text().unwrap())?,
        packed
    );
    client.kill();

    for (path, before) in state_paths.iter().zip(before) {
        assert_eq!(
            std::fs::read(fixture.ms_root.join(path)).ok(),
            before,
            "{path}"
        );
    }
    assert_eq!(
        cache_count(),
        cached_before,
        "planning must not publish resolutions"
    );
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    for id in ["pack-first", "pack-second", "pack-shared"] {
        assert_eq!(db.count_skill_usage(id)?, 0, "{id}");
        assert_eq!(db.count_skill_feedback(id)?, 0, "{id}");
    }
    Ok(())
}

#[test]
fn test_mcp_pack_reports_budget_exhaustion_and_isolates_failed_roots() -> Result<()> {
    let fixture = setup_mcp_multi_pack_fixture("mcp_multi_pack_failures")?;
    std::fs::write(
        fixture.ms_root.join("contracts.json"),
        serde_json::to_vec_pretty(&json!([{
            "id": "mandatory-risk",
            "description": "Require the inherited risk instruction",
            "required_groups": [],
            "mandatory_slices": ["risk-two"],
            "max_per_group": 1,
            "group_weights": null,
            "tag_weights": null
        }]))?,
    )?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let single = client.call_tool(
        "pack",
        json!({
            "skill_ids": ["pack-first"], "budget_tokens": 2000,
            "max_per_group": 0, "deps": "full"
        }),
    )?;
    assert!(!single.tool_is_error(), "{}", single.raw);
    let single: Value = serde_json::from_str(single.tool_text().unwrap())?;
    let first_budget = single["token_estimate"].as_u64().unwrap();
    assert_eq!(single["skills"][0]["slices_included"], 0);
    let response = client.call_tool(
        "pack",
        json!({
            "skill_ids": ["pack-first", "pack-second", "pack-alias"],
            "budget_tokens": first_budget, "max_per_group": 0, "deps": "full"
        }),
    )?;
    assert!(response.tool_is_error(), "{}", response.raw);
    let partial: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["requests"][0]["status"], "packed");
    assert_eq!(partial["requests"][1]["status"], "skipped");
    assert_eq!(partial["requests"][1]["budget_available"], 0);
    assert_eq!(partial["requests"][2]["status"], "duplicate");
    assert_eq!(partial["requests"][2]["packed_index"], 0);
    assert_eq!(partial["token_estimate"], first_budget);
    assert_eq!(partial["skills"], single["skills"]);
    assert_eq!(partial["dependencies"], single["dependencies"]);

    // The first root cannot meet this contract. Its planned prerequisite must
    // neither consume budget nor satisfy the later successful root implicitly.
    let response = client.call_tool(
        "pack",
        json!({
            "skill_ids": ["pack-first", "pack-alias", "missing-pack-root", "pack-second"],
            "budget_tokens": 2000, "contract_id": "mandatory-risk", "deps": "full"
        }),
    )?;
    assert!(response.tool_is_error(), "{}", response.raw);
    let partial: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["requests"][0]["status"], "error");
    assert!(
        partial["requests"][0]["error"]
            .as_str()
            .unwrap()
            .contains("mandatory")
    );
    assert_eq!(partial["requests"][1]["status"], "duplicate");
    assert_eq!(partial["requests"][1]["packed_index"], Value::Null);
    assert_eq!(
        partial["requests"][1]["error"],
        partial["requests"][0]["error"]
    );
    assert_eq!(partial["requests"][2]["status"], "error");
    assert_eq!(partial["requests"][2]["skill_id"], Value::Null);
    assert_eq!(partial["requests"][3]["status"], "packed");
    assert_eq!(partial["requests"][3]["budget_available"], 2000);
    assert_eq!(
        partial["requests"][3]["token_estimate"],
        partial["token_estimate"]
    );
    assert_eq!(partial["skills"].as_array().unwrap().len(), 1);
    assert_eq!(partial["skills"][0]["skill_id"], "pack-second");
    assert!(
        partial["skills"][0]["content"]
            .as_str()
            .unwrap()
            .contains("RISK_GUIDANCE_2")
    );
    assert_eq!(partial["dependencies"].as_array().unwrap().len(), 1);
    assert_eq!(partial["dependencies"][0]["skill_id"], "pack-shared");

    let unavailable = client.call_tool(
        "pack",
        json!({
            "skill_ids": ["pack-first", "pack-second"], "budget_tokens": 1
        }),
    )?;
    assert!(unavailable.tool_is_error(), "{}", unavailable.raw);
    let unavailable: Value = serde_json::from_str(unavailable.tool_text().unwrap())?;
    assert_eq!(unavailable["status"], "unavailable");
    assert_eq!(unavailable["token_estimate"], 0);
    assert_eq!(unavailable["skills"], json!([]));
    assert_eq!(unavailable["dependencies"], json!([]));
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_pack_uses_request_context_and_validates_shared_options() -> Result<()> {
    let fixture = setup_mcp_scoped_source_fixture("mcp_multi_pack_context")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    for directory in ["alpha", "beta"] {
        let response = client.call_tool(
            "pack",
            json!({
                "skill_ids": ["scoped-source"], "budget_tokens": 2000,
                "cwd": fixture.root.join(directory), "deps": "full"
            }),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let packed: Value = serde_json::from_str(response.tool_text().unwrap())?;
        let root = packed["skills"][0]["content"].as_str().unwrap();
        let dependency = packed["dependencies"][0]["content"].as_str().unwrap();
        for context in ["alpha", "beta", "server"] {
            let marker = context.to_uppercase();
            assert_eq!(
                root.contains(&format!("ROOT_{marker}_GUIDANCE")),
                context == directory
            );
            assert_eq!(
                dependency.contains(&format!("DEPENDENCY_{marker}_GUIDANCE")),
                context == directory
            );
        }
    }
    for invalid in [
        json!({"skill_ids": []}),
        json!({"skill_ids": [" "]}),
        json!({"skill_ids": ["scoped-source", 1]}),
        json!({"skill_ids": "scoped-source"}),
        json!({"budget_tokens": 0}),
        json!({"budget_tokens": -1}),
        json!({"budget_tokens": "1000"}),
        json!({"mode": "unknown"}),
        json!({"contract": "unknown"}),
        json!({"contract": "debug", "contract_id": "conflicting"}),
        json!({"contract_id": " "}),
        json!({"contract_id": "unknown-contract"}),
        json!({"max_per_group": -1}),
        json!({"deps": "unknown"}),
        json!({"cwd": " "}),
        json!({"cwd": fixture.root.join("does-not-exist")}),
        json!({"for_ntm": "true"}),
        json!({"no_track": false}),
        json!({"budget": 1000}),
    ] {
        let mut arguments = json!({"skill_ids": ["scoped-source"], "budget_tokens": 2000});
        arguments
            .as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        let response = client.call_tool("pack", arguments)?;
        assert!(response.tool_is_error(), "{}", response.raw);
        assert!(
            !response
                .tool_text()
                .unwrap()
                .contains("ROOT_SERVER_GUIDANCE")
        );
    }
    let healthy = client.call_tool(
        "pack",
        json!({
            "skill_ids": ["scoped-source"], "budget_tokens": 2000, "deps": "off"
        }),
    )?;
    assert!(!healthy.tool_is_error(), "{}", healthy.raw);
    let healthy: Value = serde_json::from_str(healthy.tool_text().unwrap())?;
    assert_eq!(healthy["dependencies"], json!([]));
    assert_eq!(healthy["skills"][0]["dependencies_loaded"], json!([]));
    assert!(
        healthy["skills"][0]["content"]
            .as_str()
            .unwrap()
            .contains("ROOT_SERVER_GUIDANCE")
    );
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_load_applies_packing_modes_and_group_limits() -> Result<()> {
    let fixture = setup_mcp_packing_fixture("mcp_packing_modes")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    let metadata = client.call_tool(
        "load",
        json!({
            "skill": "mcp-packing", "pack": 1000, "max_per_group": 0, "no_track": true
        }),
    )?;
    assert!(!metadata.tool_is_error(), "{}", metadata.raw);
    let metadata: Value = serde_json::from_str(metadata.tool_text().unwrap())?;
    assert_eq!(metadata["slices_included"], 0);
    assert_eq!(metadata["content"], "");
    // Forty tokens fit any one equal-sized slice, but cannot fit two.
    let budget = metadata["token_estimate"].as_u64().unwrap() + 40;

    for (mode, expected, excluded) in [
        ("balanced", "RULE_GUIDANCE_1", "RISK_GUIDANCE"),
        ("utility-first", "RULE_GUIDANCE_1", "RISK_GUIDANCE"),
        ("coverage-first", "RULE_GUIDANCE_1", "RISK_GUIDANCE"),
        ("pitfall-safe", "RISK_GUIDANCE_1", "RULE_GUIDANCE"),
    ] {
        let response = client.call_tool(
            "load",
            json!({
                "skill": "mcp-packing", "pack": budget, "mode": mode, "no_track": true
            }),
        )?;
        assert!(!response.tool_is_error(), "{mode}: {}", response.raw);
        let loaded: Value = serde_json::from_str(response.tool_text().unwrap())?;
        let content = loaded["content"].as_str().unwrap();
        assert!(content.contains(expected), "{mode}: {content}");
        assert!(!content.contains(excluded), "{mode}: {content}");
        assert_eq!(loaded["slices_included"], 1);
        assert!(loaded["token_estimate"].as_u64().unwrap() <= budget);
    }

    for (limit, count) in [(1, 3), (2, 5)] {
        let response = client.call_tool(
            "load",
            json!({
                "skill": "mcp-packing", "pack": 1000,
                "max_per_group": limit, "no_track": true
            }),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let loaded: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(loaded["slices_included"], count);
    }
    client.kill();
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("mcp-packing")?, 0);
    Ok(())
}

#[test]
fn test_mcp_load_contracts_require_coverage_and_fail_without_tracking() -> Result<()> {
    let fixture = setup_mcp_packing_fixture("mcp_packing_contracts")?;
    std::fs::write(
        fixture.ms_root.join("contracts.json"),
        serde_json::to_vec_pretty(&json!([{
            "id": "mandatory-risk",
            "description": "Preserve the second risk instruction",
            "required_groups": [],
            "mandatory_slices": ["risk-two"],
            "max_per_group": 1,
            "group_weights": null,
            "tag_weights": null
        }]))?,
    )?;
    let state_paths = [
        "suggestion_tracking.json",
        "cooldowns.json",
        "contextual_bandit.json",
    ];
    let state_before: Vec<_> = state_paths
        .iter()
        .map(|path| std::fs::read(fixture.ms_root.join(path)).ok())
        .collect();
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    let metadata = client.call_tool(
        "load",
        json!({
            "skill": "mcp-packing", "pack": 1000, "max_per_group": 0, "no_track": true
        }),
    )?;
    assert!(!metadata.tool_is_error(), "{}", metadata.raw);
    let metadata: Value = serde_json::from_str(metadata.tool_text().unwrap())?;
    let header_tokens = metadata["token_estimate"].as_u64().unwrap();
    let response = client.call_tool(
        "load",
        json!({
            "skill": "mcp-packing", "pack": header_tokens + 40,
            "contract_id": "mandatory-risk", "no_track": true
        }),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let loaded: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(loaded["slices_included"], 1);
    assert!(
        loaded["content"]
            .as_str()
            .unwrap()
            .contains("RISK_GUIDANCE_2")
    );
    assert!(
        !loaded["content"]
            .as_str()
            .unwrap()
            .contains("RULE_GUIDANCE")
    );

    // This budget fits metadata, but none of the mandatory slice. Tracking is
    // enabled to prove a rejected contract is not counted as a successful load.
    let rejected = client.call_tool(
        "load",
        json!({
            "skill": "mcp-packing", "pack": header_tokens,
            "contract_id": "mandatory-risk"
        }),
    )?;
    assert!(rejected.tool_is_error(), "{}", rejected.raw);
    assert!(rejected.tool_text().unwrap().contains("mandatory"));
    assert!(!rejected.tool_text().unwrap().contains("RISK_GUIDANCE_2"));

    let debug = client.call_tool(
        "load",
        json!({
            "skill": "mcp-packing", "pack": 1000, "contract": "debug", "no_track": true
        }),
    )?;
    assert!(!debug.tool_is_error(), "{}", debug.raw);
    let debug: Value = serde_json::from_str(debug.tool_text().unwrap())?;
    let content = debug["content"].as_str().unwrap();
    for marker in ["RULE_GUIDANCE", "RISK_GUIDANCE", "EXEC_GUIDANCE"] {
        assert!(content.contains(marker), "{content}");
    }

    for invalid in [
        json!({"mode": "unknown", "pack": 1000}),
        json!({"contract": "unknown", "pack": 1000}),
        json!({"contract": "debug"}),
        json!({"contract_id": "mandatory-risk"}),
        json!({"contract": "debug", "contract_id": "mandatory-risk", "pack": 1000}),
        json!({"contract_id": " ", "pack": 1000}),
        json!({"contract_id": "missing-contract", "pack": 1000}),
        json!({"max_per_group": -1, "pack": 1000}),
        json!({"max_per_group": "1", "pack": 1000}),
        json!({"no_track": "true"}),
    ] {
        let mut arguments = json!({"skill": "mcp-packing"});
        arguments
            .as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        let rejected = client.call_tool("load", arguments)?;
        assert!(rejected.tool_is_error(), "{}", rejected.raw);
        assert!(!rejected.tool_text().unwrap().contains("RULE_GUIDANCE"));
    }
    client.kill();

    for (path, before) in state_paths.iter().zip(state_before) {
        assert_eq!(std::fs::read(fixture.ms_root.join(path)).ok(), before);
    }
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("mcp-packing")?, 0);
    assert_eq!(db.count_skill_feedback("mcp-packing")?, 0);
    Ok(())
}

#[test]
fn test_mcp_no_track_preserves_usage_feedback_and_resolution_state() -> Result<()> {
    let fixture = setup_mcp_packing_fixture("mcp_load_no_track")?;
    let cache_count = || {
        let db = rusqlite::Connection::open_with_flags(
            fixture.ms_root.join("ms.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open fixture database for inspection");
        db.query_row(
            "SELECT COUNT(*) FROM resolved_skill_cache WHERE skill_id = ?1",
            ["mcp-packing-child"],
            |row| row.get::<_, i64>(0),
        )
        .expect("count cached resolutions")
    };
    assert_eq!(cache_count(), 0);
    let state_paths = [
        "suggestion_tracking.json",
        "cooldowns.json",
        "contextual_bandit.json",
    ];
    let state_before: Vec<_> = state_paths
        .iter()
        .map(|path| std::fs::read(fixture.ms_root.join(path)).ok())
        .collect();

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let readonly = client.call_tool(
        "load",
        json!({"skill": "mcp-packing-child", "full": true, "no_track": true}),
    )?;
    assert!(!readonly.tool_is_error(), "{}", readonly.raw);
    let loaded: Value = serde_json::from_str(readonly.tool_text().unwrap())?;
    assert!(
        loaded["content"]
            .as_str()
            .unwrap()
            .contains("RULE_GUIDANCE_1")
    );
    client.kill();

    assert_eq!(
        cache_count(),
        0,
        "read-only loads must not publish resolutions"
    );
    for (path, before) in state_paths.iter().zip(state_before) {
        assert_eq!(std::fs::read(fixture.ms_root.join(path)).ok(), before);
    }
    {
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        assert_eq!(db.count_skill_usage("mcp-packing-child")?, 0);
        assert_eq!(db.count_skill_feedback("mcp-packing-child")?, 0);
    }

    // Default loads still learn; opting out must also preserve existing state.
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let tracked = client.call_tool("load", json!({"skill": "mcp-packing-child", "full": true}))?;
    assert!(!tracked.tool_is_error(), "{}", tracked.raw);
    assert!(fixture.ms_root.join("suggestion_tracking.json").is_file());
    let tracked_state: Vec<_> = state_paths
        .iter()
        .map(|path| std::fs::read(fixture.ms_root.join(path)).ok())
        .collect();
    let readonly = client.call_tool(
        "load",
        json!({"skill": "mcp-packing-child", "full": true, "no_track": true}),
    )?;
    assert!(!readonly.tool_is_error(), "{}", readonly.raw);
    client.kill();

    for (path, before) in state_paths.iter().zip(tracked_state) {
        assert_eq!(std::fs::read(fixture.ms_root.join(path)).ok(), before);
    }
    assert_eq!(cache_count(), 1);
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("mcp-packing-child")?, 1);
    Ok(())
}

#[test]
fn test_mcp_load_returns_dependency_content_and_shared_token_count() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_dependency_content")?;
    fixture.create_skill_in_layer(
        "dependency-leaf",
        "---\nid: dependency-leaf\nname: Dependency Leaf\ndescription: Required preparation\nprovides: [preparation-capability]\n---\n\n## Preparation\n\nPREREQUISITE CONTENT: inspect the environment.\n",
        "project",
    )?;
    fixture.create_skill_in_layer(
        "dependency-root",
        "---\nid: dependency-root\nname: Dependency Root\ndescription: The requested operation\nrequires: [dependency-leaf]\n---\n\n## Operation\n\nROOT CONTENT: execute the prepared operation.\n",
        "project",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index dependency skills");

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "load",
        json!({"skill": "dependency-root", "full": true, "deps": "full"}),
    )?;
    assert!(!response.tool_is_error());
    let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(payload["dependencies_loaded"], json!(["dependency-leaf"]));
    let dependencies = payload["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), 1);
    assert!(
        dependencies[0]["content"]
            .as_str()
            .unwrap()
            .contains("PREREQUISITE CONTENT")
    );
    assert_eq!(
        payload["token_estimate"].as_u64().unwrap(),
        payload["root_token_estimate"].as_u64().unwrap()
            + dependencies[0]["token_count"].as_u64().unwrap()
    );

    let off = client.call_tool(
        "load",
        json!({"skill": "dependency-root", "full": true, "deps": "off"}),
    )?;
    assert!(!off.tool_is_error());
    let payload: Value = serde_json::from_str(off.tool_text().unwrap())?;
    assert_eq!(payload["dependencies"], json!([]));
    assert_eq!(payload["dependencies_loaded"], json!([]));
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_preflight_matches_cli_dependencies_and_requirements_without_tracking() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_preflight_parity")?;
    for (id, requires, provides) in [
        ("preflight-base", vec![], vec!["prepare-workspace"]),
        ("preflight-root", vec!["prepare-workspace"], vec![]),
        (
            "preflight-blocked",
            vec!["bin:ms_preflight_missing_binary_568fa1"],
            vec!["blocked-capability"],
        ),
        ("preflight-consumer", vec!["blocked-capability"], vec![]),
        (
            "preflight-missing",
            vec!["missing-capability-568fa1"],
            vec![],
        ),
        ("preflight-cycle-a", vec!["preflight-cycle-b"], vec![]),
        ("preflight-cycle-b", vec!["preflight-cycle-a"], vec![]),
    ] {
        let mut spec = ms::core::SkillSpec::new(id, id);
        spec.metadata.description = "Prerequisite inspection fixture".into();
        spec.metadata.version = "1.0.0".into();
        spec.metadata.requires = requires.into_iter().map(str::to_string).collect();
        spec.metadata.provides = provides.into_iter().map(str::to_string).collect();
        spec.sections.push(ms::core::SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![ms::core::SkillBlock {
                id: "rule".into(),
                block_type: ms::core::BlockType::Rule,
                content: "Inspect prerequisites before carrying out the task.".into(),
            }],
        });
        fixture.create_skill_in_layer(
            id,
            &ms::core::spec_lens::compile_markdown(&spec),
            "project",
        )?;
        std::fs::write(
            fixture.skills_dirs["project"]
                .join(id)
                .join("skill.spec.json"),
            serde_json::to_vec_pretty(&spec)?,
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index preflight skills");
    let alias = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "preflight-alias",
        "--target",
        "preflight-root",
    ]);
    fixture.assert_success(&alias, "create prerequisite alias");

    let state_paths = [
        "suggestion_tracking.json",
        "cooldowns.json",
        "contextual_bandit.json",
        "bandit.json",
        "pending-feedback.json",
    ];
    let before: Vec<_> = state_paths
        .iter()
        .map(|path| std::fs::read(fixture.ms_root.join(path)).ok())
        .collect();
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let tools = client.list_tools()?;
    for name in ["deps", "requirements"] {
        assert!(
            tools.result().unwrap()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name)
        );
    }

    for (skill, resolved) in [
        ("preflight-alias", true),
        ("preflight-missing", false),
        ("preflight-cycle-a", false),
    ] {
        let cli = fixture.run_ms(&["--robot", "deps", skill, "--graph"]);
        fixture.assert_success(&cli, "inspect CLI prerequisite graph");
        let response = client.call_tool("deps", json!({"skill": skill, "graph": true}))?;
        assert_eq!(response.tool_is_error(), !resolved, "{}", response.raw);
        let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(report, cli.json());
        assert_eq!(report["data"]["resolved"], resolved);
        if resolved {
            assert_eq!(
                report["data"]["load_order"],
                json!(["preflight-base", "preflight-root"])
            );
        } else {
            assert_eq!(report["data"]["load_order"], json!([]));
        }
    }
    let concise = client.call_tool("deps", json!({"skill": "preflight-root"}))?;
    let concise: Value = serde_json::from_str(concise.tool_text().unwrap())?;
    assert!(concise["data"].get("graph").is_none());

    for (skill, satisfied) in [("preflight-alias", true), ("preflight-consumer", false)] {
        let cli = fixture.run_ms(&["--robot", "requirements", skill]);
        assert_eq!(cli.success, satisfied);
        let response = client.call_tool("requirements", json!({"skill": skill}))?;
        assert_eq!(response.tool_is_error(), !satisfied, "{}", response.raw);
        let mut report: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert!(report["warnings"].is_array());
        report.as_object_mut().unwrap().remove("warnings");
        assert_eq!(report, cli.json());
    }
    let cli = fixture.run_ms(&["--robot", "requirements", "--all"]);
    assert!(!cli.success);
    let response = client.call_tool("requirements", json!({"all": true}))?;
    assert!(response.tool_is_error());
    let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(report, cli.json());
    let consumer = report["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|report| report["skill_id"] == "preflight-consumer")
        .unwrap();
    assert_eq!(consumer["satisfied"], false);
    assert!(
        consumer["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| { check["name"] == "blocked-capability" && check["satisfied"] == false })
    );
    client.kill();

    for (path, previous) in state_paths.iter().zip(before) {
        assert_eq!(std::fs::read(fixture.ms_root.join(path)).ok(), previous);
    }
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    for skill in ["preflight-base", "preflight-root", "preflight-consumer"] {
        assert_eq!(db.count_skill_usage(skill)?, 0);
        assert_eq!(db.count_skill_feedback(skill)?, 0);
    }
    Ok(())
}

#[test]
fn test_mcp_preflight_scopes_conditions_and_rejects_invalid_requests() -> Result<()> {
    let fixture = setup_mcp_scoped_source_fixture("mcp_preflight_context")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    for (project, expected) in [
        ("alpha", "alpha.flag"),
        ("beta", "beta.flag"),
        ("", "server.flag"),
    ] {
        let response = client.call_tool(
            "requirements",
            json!({"skill": "scoped-source", "cwd": fixture.root.join(project)}),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
        let conditions: Vec<_> = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|check| check["category"] == "block_condition")
            .collect();
        assert_eq!(conditions.len(), 3, "{report}");
        for condition in conditions {
            assert_eq!(condition["required"], false);
            assert_eq!(
                condition["satisfied"],
                condition["name"].as_str().unwrap().contains(expected)
            );
        }
    }
    for args in [
        json!({}),
        json!({"skill": ""}),
        json!({"skill": 4}),
        json!({"skill": "scoped-source", "graph": "true"}),
        json!({"skill": "scoped-source", "unexpected": true}),
        json!({"skill": "missing-preflight-skill"}),
    ] {
        let response = client.call_tool("deps", args)?;
        assert!(response.tool_is_error(), "{}", response.raw);
    }
    for args in [
        json!({}),
        json!({"all": false}),
        json!({"skill": "   "}),
        json!({"skill": "scoped-source", "all": true}),
        json!({"all": "true"}),
        json!({"skill": "scoped-source", "cwd": ""}),
        json!({"skill": "scoped-source", "cwd": fixture.root.join("server.flag")}),
        json!({"all": true, "cwd": fixture.root.join("nonexistent-project")}),
        json!({"all": true, "unexpected": 1}),
        json!({"skill": "missing-preflight-skill"}),
    ] {
        let response = client.call_tool("requirements", args)?;
        assert!(response.tool_is_error(), "{}", response.raw);
    }
    let healthy = client.call_tool("requirements", json!({"skill": "scoped-source"}))?;
    assert!(
        !healthy.tool_is_error(),
        "invalid requests must not poison later calls"
    );
    client.kill();
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("scoped-source")?, 0);
    Ok(())
}

#[cfg(unix)]
mod evidence_inspection {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;

    const SECRET: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    const SOURCE: &str = "/sessions/evidence-session.jsonl";

    fn evidence_cass(fixture: &E2EFixture) -> Result<PathBuf> {
        let directory = fixture.root.join("evidence-cass");
        fs::create_dir_all(&directory)?;
        let messages: Vec<_> = (0..9)
            .map(|index| {
                let content = if index == 2 {
                    format!("SOURCE_MESSAGE_{index} {SECRET}")
                } else {
                    format!("SOURCE_MESSAGE_{index}")
                };
                json!({"role": "assistant", "content": content})
            })
            .collect();
        fs::write(
            directory.join("session.json"),
            serde_json::to_vec(&messages)?,
        )?;
        fs::write(directory.join("mode"), "ok")?;
        let binary = directory.join("cass");
        fs::write(
            &binary,
            format!(
                r#"#!/bin/sh
DATA='{directory}'
case "$1" in
  --version) echo 'cass 0.6.0' ;;
  search)
    echo search >> "$DATA/searches.log"
    if [ "$(cat "$DATA/mode")" = no-index ]; then exit 9; fi
    echo '{{"hits":[{{"source_path":"{SOURCE}"}},{{"source_path":"/one/ambiguous.jsonl"}},{{"source_path":"/two/ambiguous.jsonl"}}]}}'
    ;;
  export)
    printf '%s\n' "$2" >> "$DATA/exports.log"
    if [ "$(cat "$DATA/mode")" = 'fail' ]; then
      echo 'source export unavailable' >&2
      exit 9
    fi
    [ "$2" = '{SOURCE}' ] || exit 8
    cat "$DATA/session.json"
    ;;
  *) exit 8 ;;
esac
"#,
                directory = directory.display(),
            ),
        )?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
        ms::cli::commands::config::set_config_key_value(
            &fixture.config_path,
            "cass.cass_path",
            &serde_json::to_string(&binary)?,
        )?;
        Ok(directory)
    }

    fn record(
        fixture: &E2EFixture,
        rule: &str,
        range: (u32, u32),
        excerpt: Option<String>,
    ) -> Result<()> {
        record_at(fixture, rule, SOURCE, range, excerpt)
    }

    fn record_at(
        fixture: &E2EFixture,
        rule: &str,
        source: &str,
        range: (u32, u32),
        excerpt: Option<String>,
    ) -> Result<()> {
        let level = if excerpt.is_some() {
            ms::core::EvidenceLevel::Excerpt
        } else {
            ms::core::EvidenceLevel::Pointer
        };
        let reference = ms::core::EvidenceRef {
            session_id: source.to_string(),
            message_range: range,
            snippet_hash: format!("hash-{rule}"),
            source_hash: None,
            excerpt,
            level,
            confidence: 0.9,
        };
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        db.upsert_evidence(
            "rust-error-handling",
            rule,
            &[reference],
            &ms::core::EvidenceCoverage::default(),
        )
    }

    #[test]
    fn verify_live_citations_reports_all_problems_and_checks_each_source_once() -> Result<()> {
        let mut fixture = setup_mcp_fixture("verify_live_citations")?;
        let directory = evidence_cass(&fixture)?;
        record(&fixture, "cached", (2, 2), Some(SECRET.into()))?;
        record_at(&fixture, "legacy", "evidence-session", (0, 0), None)?;
        record(&fixture, "stale", (7, 30), Some("obsolete source".into()))?;
        record_at(&fixture, "missing", "gone", (0, 0), None)?;
        record_at(&fixture, "ambiguous", "ambiguous", (0, 0), None)?;
        let args = ["--robot", "evidence", "verify", "rust-error-handling"];
        let result = fixture.run_ms(&args);
        assert_ne!(result.exit_code, 0);
        let report: Value = serde_json::from_str(&result.stdout)?;
        assert_eq!(report["checked"], 5);
        assert_eq!(report["reachable"], 2);
        assert_eq!(report["location_only"], 2);
        assert_eq!(report["verified"], 0);
        assert_eq!(report["changed"], 0);
        assert_eq!(report["failed"], 3);
        let statuses = report["citations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["rule_id"].as_str().unwrap(),
                    row["status"].as_str().unwrap(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(statuses["ambiguous"], "ambiguous_session");
        assert_eq!(statuses["missing"], "session_not_found");
        assert_eq!(statuses["stale"], "invalid_range");
        assert_eq!(statuses["cached"], "reachable");
        assert_eq!(statuses["legacy"], "reachable");
        assert!(!result.stdout.contains(SECRET));
        assert!(!result.stdout.contains("SOURCE_MESSAGE"));
        assert_eq!(
            fs::read_to_string(directory.join("exports.log"))?
                .lines()
                .count(),
            1
        );
        assert_eq!(
            fs::read_to_string(directory.join("searches.log"))?
                .lines()
                .count(),
            1
        );

        let filtered = fixture.run_ms(&[
            "--robot",
            "evidence",
            "validate",
            "rust-error-handling",
            "--rule",
            "cached",
        ]);
        fixture.assert_success(&filtered, "check just the selected rule");
        assert_eq!(filtered.json()["checked"], 1);
        fs::write(directory.join("mode"), "no-index")?;
        let partial = fixture.run_ms(&args);
        assert_ne!(partial.exit_code, 0);
        let report: Value = serde_json::from_str(&partial.stdout)?;
        assert_eq!(report["reachable"], 1);
        assert!(
            report["citations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["rule_id"] == "legacy" && row["status"] == "index_unavailable")
        );
        let empty = fixture.run_ms(&["--robot", "evidence", "verify", "rust-testing"]);
        assert_ne!(empty.exit_code, 0);
        assert_eq!(empty.json()["status"], "no_evidence");
        Ok(())
    }

    #[test]
    fn mcp_traces_source_impact_from_stored_citations() -> Result<()> {
        let mut fixture = setup_mcp_fixture("mcp_source_impact")?;
        record(&fixture, "procedure", (2, 5), Some(SECRET.into()))?;
        record(&fixture, "other", (6, 7), None)?;
        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let result =
            client.call_tool("evidence_impact", json!({"session": SOURCE, "message": 5}))?;
        assert!(!result.tool_is_error(), "{}", result.raw);
        assert!(!result.raw.contains(SECRET));
        let report: Value = serde_json::from_str(result.tool_text().unwrap())?;
        let cli = fixture.run_ms(&[
            "--robot",
            "evidence",
            "export",
            "--session",
            SOURCE,
            "--message",
            "5",
        ]);
        fixture.assert_success(&cli, "trace a source at the inclusive endpoint");
        assert_eq!(report, cli.json());
        assert_eq!(report["edges"].as_array().unwrap().len(), 2);
        assert!(
            report["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["label"] == "procedure")
        );
        let missing =
            client.call_tool("evidence_impact", json!({"session": SOURCE, "message": 1}))?;
        let empty: Value = serde_json::from_str(missing.tool_text().unwrap())?;
        assert_eq!(empty["nodes"], json!([]));
        for invalid in [
            json!({"message": 5}),
            json!({"session": " "}),
            json!({"session": SOURCE, "message": -1}),
            json!({"session": SOURCE, "rule_id": "procedure"}),
            json!({"session": SOURCE, "excerpts": true}),
        ] {
            assert!(
                client
                    .call_tool("evidence_impact", invalid)?
                    .tool_is_error()
            );
        }
        client.kill();
        Ok(())
    }

    #[test]
    fn mcp_evidence_verify_keeps_structured_failures_without_excerpts() -> Result<()> {
        let mut fixture = setup_mcp_fixture("mcp_evidence_verify")?;
        let directory = evidence_cass(&fixture)?;
        record(&fixture, "reachable", (2, 2), Some(SECRET.into()))?;
        record(
            &fixture,
            "stale",
            (31, 34),
            Some("obsolete transcript".into()),
        )?;
        let cli = fixture.run_ms(&["--robot", "evidence", "verify", "rust-error-handling"]);
        assert_ne!(cli.exit_code, 0);

        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let response = client.call_tool(
            "evidence",
            json!({"action":"verify", "skill":"rust-error-handling"}),
        )?;
        assert!(response.tool_is_error(), "{}", response.raw);
        let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(report, cli.json());
        assert_eq!(report["citations"][1]["status"], "invalid_range");
        assert!(!response.raw.contains(SECRET));
        assert!(!response.raw.contains("obsolete transcript"));
        assert!(!response.raw.contains("SOURCE_MESSAGE"));
        assert_eq!(
            fs::read_to_string(directory.join("exports.log"))?
                .lines()
                .count(),
            2
        );

        let good = client.call_tool(
            "evidence",
            json!({"action":"verify", "skill":"rust-error-handling", "rule_id":"reachable"}),
        )?;
        assert!(!good.tool_is_error(), "{}", good.raw);
        let good: Value = serde_json::from_str(good.tool_text().unwrap())?;
        assert_eq!(good["status"], "ok");
        assert_eq!(good["checked"], 1);
        assert_eq!(good["rule_id"], "reachable");
        let empty = client.call_tool(
            "evidence",
            json!({"action":"verify", "skill":"rust-testing"}),
        )?;
        assert!(empty.tool_is_error());
        let empty: Value = serde_json::from_str(empty.tool_text().unwrap())?;
        assert_eq!(empty["status"], "no_evidence");

        for args in [
            json!({"action":"verify", "skill":"rust-error-handling", "excerpts":true}),
            json!({"action":"verify", "skill":"rust-error-handling", "expand_context":1}),
            json!({"action":"verify", "skill":"rust-error-handling", "rule_id":" "}),
            json!({"action":"unknown", "skill":"rust-error-handling"}),
        ] {
            assert!(client.call_tool("evidence", args)?.tool_is_error());
        }
        assert_eq!(
            fs::read_to_string(directory.join("exports.log"))?
                .lines()
                .count(),
            3
        );
        client.kill();
        Ok(())
    }

    #[test]
    fn test_mcp_evidence_matches_cli_expansion_and_reuses_redacted_sources() -> Result<()> {
        let mut fixture = setup_mcp_fixture("mcp_evidence_source_context")?;
        let directory = evidence_cass(&fixture)?;
        let alias = fixture.run_ms(&[
            "--robot",
            "alias",
            "add",
            "proof",
            "--target",
            "rust-error-handling",
        ]);
        fixture.assert_success(&alias, "create evidence alias");
        record(&fixture, "rule-a", (4, 4), None)?;
        record(&fixture, "rule-b", (2, 2), None)?;

        let cli = fixture.run_ms(&["--robot", "evidence", "show", "proof", "--expand"]);
        fixture.assert_success(&cli, "expand canonical CLI evidence through alias");
        assert_eq!(
            fs::read_to_string(directory.join("exports.log"))?
                .lines()
                .count(),
            1
        );

        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let tools = client.list_tools()?;
        let schema = &tools.result().unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "evidence")
            .unwrap()["inputSchema"];
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["show", "verify"])
        );
        assert_eq!(schema["properties"]["action"]["default"], "show");
        assert_eq!(schema["properties"]["expand_context"]["maximum"], 50);
        let response =
            client.call_tool("evidence", json!({"skill": "proof", "expand_context": 3}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        assert!(!response.raw.contains(SECRET));
        let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(report, cli.json());
        assert_eq!(report["skill_id"], "rust-error-handling");
        let expanded = report["rules"]["rule-a"][0]["excerpt"].as_str().unwrap();
        for index in [1, 4, 7] {
            assert!(
                expanded.contains(&format!("SOURCE_MESSAGE_{index}")),
                "{expanded}"
            );
        }
        assert!(!expanded.contains("SOURCE_MESSAGE_0"), "{expanded}");
        assert!(!expanded.contains("SOURCE_MESSAGE_8"), "{expanded}");
        assert!(expanded.contains("REDACTED"), "{expanded}");
        assert_eq!(report["rules"]["rule-a"][0]["level"], "expanded");
        assert_eq!(
            fs::read_to_string(directory.join("exports.log"))?
                .lines()
                .count(),
            2
        );

        let narrow = client.call_tool(
            "evidence",
            json!({"skill": "proof", "rule_id": "rule-a", "expand_context": 1}),
        )?;
        assert!(!narrow.tool_is_error(), "{}", narrow.raw);
        let narrow: Value = serde_json::from_str(narrow.tool_text().unwrap())?;
        let excerpt = narrow["evidence"][0]["excerpt"].as_str().unwrap();
        for index in [3, 4, 5] {
            assert!(
                excerpt.contains(&format!("SOURCE_MESSAGE_{index}")),
                "{excerpt}"
            );
        }
        assert!(!excerpt.contains("SOURCE_MESSAGE_2"));
        assert!(!excerpt.contains("SOURCE_MESSAGE_6"));

        let cli = fixture.run_ms(&[
            "--robot",
            "evidence",
            "show",
            "proof",
            "--rule",
            "rule-a",
            "--excerpts",
        ]);
        fixture.assert_success(&cli, "retrieve one CLI source excerpt");
        let response = client.call_tool(
            "evidence",
            json!({"skill": "proof", "rule_id": "rule-a", "excerpts": true}),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(report, cli.json());
        assert_eq!(report["evidence"][0]["excerpt"], "SOURCE_MESSAGE_4");
        assert_eq!(report["evidence"][0]["level"], "excerpt");
        client.kill();

        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        let stored = db.get_evidence("rust-error-handling")?;
        assert!(
            stored
                .rules
                .values()
                .flatten()
                .all(|reference| reference.excerpt.is_none())
        );
        assert_eq!(db.count_skill_usage("rust-error-handling")?, 0);
        assert_eq!(db.count_skill_feedback("rust-error-handling")?, 0);
        Ok(())
    }

    #[test]
    fn test_mcp_evidence_preserves_offline_cache_and_reports_source_and_argument_errors()
    -> Result<()> {
        let fixture = setup_mcp_fixture("mcp_evidence_failure_semantics")?;
        let directory = evidence_cass(&fixture)?;
        fs::write(directory.join("mode"), "fail")?;
        let cached = format!("Cached source excerpt {SECRET}");
        record(&fixture, "cached", (4, 4), Some(cached.clone()))?;
        record(&fixture, "pointer", (4, 4), None)?;
        record(&fixture, "stale", (0, 99), None)?;
        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;

        for excerpts in [false, true] {
            let response = client.call_tool(
                "evidence",
                json!({"skill": "rust-error-handling", "rule_id": "cached", "excerpts": excerpts}),
            )?;
            assert!(!response.tool_is_error(), "{}", response.raw);
            assert!(!response.raw.contains(SECRET));
            let report: Value = serde_json::from_str(response.tool_text().unwrap())?;
            assert!(
                report["evidence"][0]["excerpt"]
                    .as_str()
                    .unwrap()
                    .contains("REDACTED")
            );
        }
        assert!(
            !directory.join("exports.log").exists(),
            "cached excerpts must work offline"
        );

        let empty = client.call_tool("evidence", json!({"skill": "rust-testing"}))?;
        assert!(!empty.tool_is_error(), "{}", empty.raw);
        let empty: Value = serde_json::from_str(empty.tool_text().unwrap())?;
        assert_eq!(empty["rules"], json!({}));
        for args in [
            json!({}),
            json!({"skill": ""}),
            json!({"skill": "missing-evidence-skill"}),
            json!({"skill": "rust-error-handling", "rule_id": " "}),
            json!({"skill": "rust-error-handling", "rule_id": 1}),
            json!({"skill": "rust-error-handling", "excerpts": "true"}),
            json!({"skill": "rust-error-handling", "expand_context": -1}),
            json!({"skill": "rust-error-handling", "expand_context": 51}),
            json!({"skill": "rust-error-handling", "unexpected": true}),
        ] {
            let response = client.call_tool("evidence", args)?;
            assert!(response.tool_is_error(), "{}", response.raw);
        }
        assert!(
            !directory.join("exports.log").exists(),
            "invalid requests must not export sources"
        );

        for args in [
            json!({"skill": "rust-error-handling", "rule_id": "pointer", "excerpts": true}),
            json!({"skill": "rust-error-handling", "rule_id": "cached", "expand_context": 3}),
        ] {
            let response = client.call_tool("evidence", args)?;
            assert!(response.tool_is_error(), "{}", response.raw);
            assert!(
                response
                    .tool_text()
                    .unwrap()
                    .contains("source export unavailable"),
                "{}",
                response.raw
            );
        }
        fs::write(directory.join("mode"), "ok")?;
        let stale = client.call_tool(
            "evidence",
            json!({"skill": "rust-error-handling", "rule_id": "stale", "expand_context": 3}),
        )?;
        assert!(stale.tool_is_error(), "{}", stale.raw);
        assert!(stale.tool_text().unwrap().contains("outside session"));
        client.kill();

        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        let stored = db.get_rule_evidence("rust-error-handling", "cached")?;
        assert_eq!(stored[0].excerpt.as_deref(), Some(cached.as_str()));
        assert_eq!(db.count_skill_usage("rust-error-handling")?, 0);
        Ok(())
    }
}

#[test]
fn test_mcp_list_show_tools() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_list_show_tools")?;

    fixture.log_step("Test list tool");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_call:list",
        None,
    );

    let response = client.call_tool(
        "list",
        json!({
            "limit": 50,
            "offset": 0
        }),
    )?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_response:list",
        Some(json!({ "success": response.is_success() })),
    );

    assert!(response.is_success(), "list tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let text = response.tool_text().expect("Should have tool text");
    let list_result: Value = serde_json::from_str(text).expect("Should be valid JSON");

    let skills = list_result["skills"]
        .as_array()
        .expect("Should have skills array");
    assert!(skills.len() >= 3, "Should have at least 3 skills indexed");

    // Get first skill ID for show test
    let first_skill_id = skills[0]["id"].as_str().expect("Should have skill id");

    fixture.log_step("Test show tool");
    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_call:show",
        Some(json!({ "skill": first_skill_id })),
    );

    let response = client.call_tool(
        "show",
        json!({
            "skill": first_skill_id,
            "full": false
        }),
    )?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_response:show",
        Some(json!({ "success": response.is_success() })),
    );

    assert!(response.is_success(), "show tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let show_text = response.tool_text().expect("Should have tool text");
    let show_result: Value = serde_json::from_str(show_text).expect("Should be valid JSON");
    assert!(
        show_result.is_object(),
        "Show result should be a skill object"
    );
    assert_eq!(
        show_result["id"].as_str(),
        Some(first_skill_id),
        "Show result should describe the requested skill"
    );

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_source_paths_resolve_skill_resources() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_source_paths")?;
    let sources = [
        ("project", "rust-error-handling", "rust-package"),
        ("global", "python-async", "python-package"),
    ];
    for (layer, id, directory) in sources {
        let root = &fixture.skills_dirs[layer];
        let package = root.join(directory);
        std::fs::rename(root.join(id), &package)?;
        std::fs::create_dir_all(package.join("references"))?;
        std::fs::write(
            package.join("references/guide.md"),
            format!("Guide for {id}"),
        )?;
        let path = package.join("SKILL.md");
        let mut body = std::fs::read_to_string(&path)?;
        body.push_str("\nRead [the guide](references/guide.md).\n");
        std::fs::write(path, body)?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "reindex renamed packages");

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    for (layer, id, directory) in sources {
        let response = client.call_tool("search", json!({"query": id, "limit": 10}))?;
        assert!(response.is_success());
        let search: Value = serde_json::from_str(response.tool_text().expect("search JSON"))?;
        assert!(
            search["results"]
                .as_array()
                .expect("search results")
                .iter()
                .any(|hit| hit["id"] == id)
        );

        for (tool, options) in [
            ("show", json!({})),
            ("show", json!({"full": true})),
            ("load", json!({})),
            ("load", json!({"full": true})),
            ("load", json!({"level": "overview"})),
            ("load", json!({"pack": 1000})),
            ("load", json!({"for_ntm": true})),
        ] {
            let mut args = options;
            args["skill"] = json!(id);
            let response = client.call_tool(tool, args.clone())?;
            assert!(response.is_success(), "{tool} {args}");
            let result: Value = serde_json::from_str(response.tool_text().expect("tool JSON"))?;
            let path = std::path::Path::new(
                result["origin_path"]
                    .as_str()
                    .expect("show/load must return the indexed SKILL.md source path"),
            );
            assert!(path.is_absolute());
            assert_eq!(
                path.canonicalize()?,
                fixture.skills_dirs[layer]
                    .join(directory)
                    .join("SKILL.md")
                    .canonicalize()?
            );
            let origin_root =
                std::path::Path::new(result["origin_root"].as_str().expect("discovery root"));
            assert!(origin_root.is_absolute());
            assert_eq!(
                origin_root.canonicalize()?,
                fixture.skills_dirs[layer].canonicalize()?
            );

            // Consume only returned provenance and the source's relative link.
            let body = std::fs::read_to_string(path)?;
            let reference = body
                .split("[the guide](")
                .nth(1)
                .expect("guide link")
                .split(')')
                .next()
                .expect("relative target");
            let guide =
                std::fs::read_to_string(path.parent().expect("package directory").join(reference))?;
            assert_eq!(guide, format!("Guide for {id}"));
        }
    }
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_companion_manifest_read_file_and_path_policy() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_companion_manifest")?;
    let package = fixture.skills_dirs["project"].join("rust-error-handling");
    std::fs::create_dir_all(package.join("references/nested"))?;
    std::fs::create_dir_all(package.join("scripts"))?;
    std::fs::write(
        package.join("references/prototype.md"),
        "prototype line 1\nline 2\n",
    )?;
    std::fs::write(package.join("references/nested/seat.md"), "seat")?;
    std::fs::write(
        package.join("references/large.md"),
        "large line\n".repeat(120_000),
    )?;
    std::fs::write(package.join("scripts/run.sh"), "#!/bin/sh\necho ok\n")?;
    std::fs::write(package.join("probe.js"), "console.log('probe')\n")?;
    let output = fixture.run_ms(&["--robot", "index", "--force"]);
    fixture.assert_success(&output, "reindex companion files");

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    for tool in ["show", "load"] {
        let args = if tool == "show" {
            json!({"skill": "rust-error-handling", "full": false})
        } else {
            json!({"skill": "rust-error-handling", "level": "overview"})
        };
        let response = client.call_tool(tool, args)?;
        assert!(response.is_success());
        let result: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert!(
            result["skill_dir"]
                .as_str()
                .unwrap()
                .ends_with("rust-error-handling")
        );
        assert_eq!(result["references"].as_array().unwrap().len(), 3);
        assert_eq!(result["scripts"].as_array().unwrap().len(), 2);
        assert!(
            result["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == "probe.js")
        );
    }

    let response = client.call_tool(
        "list_files",
        json!({"skill": "rust-error-handling", "limit": 1}),
    )?;
    assert!(!response.tool_is_error());
    let listing: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(listing["total"], 5);
    assert_eq!(listing["files"].as_array().unwrap().len(), 1);
    assert_eq!(listing["next_offset"], 1);
    assert!(listing["files"][0]["size_bytes"].as_u64().unwrap() > 0);

    let response = client.call_tool(
        "read_file",
        json!({"skill": "rust-error-handling", "path": "references/prototype.md", "start_line": 2, "max_lines": 1}),
    )?;
    assert!(!response.tool_is_error());
    let content: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(content["content"], "line 2");

    let response = client.call_tool(
        "read_file",
        json!({"skill": "rust-error-handling", "path": "references/large.md", "start_line": 120_000, "max_lines": 1}),
    )?;
    assert!(!response.tool_is_error());
    let content: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(content["content"], "large line");

    for path in ["../../.ssh/id_rsa", "/etc/hosts", "references/../SKILL.md"] {
        let response = client.call_tool(
            "read_file",
            json!({"skill": "rust-error-handling", "path": path}),
        )?;
        assert!(response.tool_is_error(), "path must be rejected: {path}");
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/hosts", package.join("references/outside.md"))?;
        let response = client.call_tool(
            "read_file",
            json!({"skill": "rust-error-handling", "path": "references/outside.md"}),
        )?;
        assert!(response.tool_is_error(), "outside symlink must be rejected");
    }
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_unknown_and_stale_source_paths() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_unknown_stale_origins")?;
    // Model an imported/legacy record with no discovery provenance.
    fixture.open_db();
    fixture
        .db
        .as_ref()
        .expect("fixture database")
        .execute(
            "DELETE FROM skill_origins WHERE skill_id = ?1",
            ["rust-testing"],
        )
        .expect("remove fixture provenance");
    let old_path = fixture.skills_dirs["global"]
        .join("python-async/SKILL.md")
        .canonicalize()?;
    std::fs::rename(&old_path, old_path.with_extension("moved"))?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    for tool in ["show", "load"] {
        for full in [false, true] {
            let response =
                client.call_tool(tool, json!({"skill": "rust-testing", "full": full}))?;
            assert!(response.is_success());
            let result: Value = serde_json::from_str(response.tool_text().expect("tool JSON"))?;
            assert_eq!(result.get("origin_path"), Some(&Value::Null));
            assert_eq!(result.get("origin_root"), Some(&Value::Null));
            let response =
                client.call_tool(tool, json!({"skill": "python-async", "full": full}))?;
            assert!(response.is_success());
            let result: Value = serde_json::from_str(response.tool_text().expect("tool JSON"))?;
            assert_eq!(result["origin_path"], json!(old_path));
            assert!(!std::path::Path::new(result["origin_path"].as_str().unwrap()).exists());
        }
    }
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_config_tool_cannot_write() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_config_cannot_write")?;
    let config_before = std::fs::read(&fixture.config_path)?;

    fixture.log_step("The config tool advertises no way to write");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.list_tools()?;
    let tools = response.result().expect("tools/list result")["tools"]
        .as_array()
        .expect("tools array");
    let config_tool = tools
        .iter()
        .find(|tool| tool["name"] == "config")
        .expect("config tool");
    assert_eq!(
        config_tool["inputSchema"]["properties"]["action"]["enum"],
        json!(["get", "list"])
    );

    fixture.log_step("Setting a key the safety gate reads is refused");
    for (key, value) in [
        ("safety.require_verbatim_approval", "false"),
        ("safety.dcg_bin", "/tmp/not-the-guard"),
        ("cass.cass_path", "/tmp/not-cass"),
    ] {
        let response = client.call_tool(
            "config",
            json!({ "action": "set", "key": key, "value": value }),
        )?;
        assert!(
            response.raw.contains("read-only through MCP"),
            "set {key} should be refused: {}",
            response.raw
        );
        assert_eq!(
            std::fs::read(&fixture.config_path)?,
            config_before,
            "set {key} must leave the config file alone"
        );
    }

    fixture.log_step("The CLI can still write, and the tool reads what it wrote");
    let response = client.call_tool("config", json!({ "action": "list" }))?;
    assert!(response.is_success(), "list: {}", response.raw);
    client.kill();

    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "safety.require_verbatim_approval",
        "false",
    ]);
    fixture.assert_success(&output, "config set through the CLI");
    assert_ne!(std::fs::read(&fixture.config_path)?, config_before);

    Ok(())
}

mod doctor_inspection {
    use super::*;
    use ms::search::SearchIndex;
    use ms::storage::{Database, GlobalLock, TxManager};

    fn payload(response: &McpResponse) -> Result<Value> {
        assert!(response.is_success(), "{}", response.raw);
        assert!(!response.contains_ansi(), "{}", response.raw);
        Ok(serde_json::from_str(
            response.tool_text().expect("structured doctor report"),
        )?)
    }

    #[test]
    fn rejected_source_diagnostics_match_cli_and_refresh_in_a_running_server() -> Result<()> {
        let mut fixture = setup_mcp_fixture("mcp_rejected_source")?;
        fixture.create_skill(
            "rejected-import",
            "---\nname: Rejected\ndescription: Import\nlicense: [true]\n---\n# Rejected\n",
        )?;
        let source = fixture.skills_dirs["project"].join("rejected-import");
        let indexed = fixture.run_ms(&["--robot", "index", source.to_str().unwrap()]);
        fixture.assert_success(&indexed, "record failed import");
        assert_eq!(indexed.json()["status"], "partial");
        let cli = fixture.run_ms(&["--robot", "doctor", "--check", "indexing"]);
        fixture.assert_success(&cli, "CLI source diagnostics");
        let expected = cli.json();
        assert_eq!(expected["issues_found"], 1);
        let ledger = fixture.ms_root.join("index-failures.json");
        let before = std::fs::read(&ledger)?;

        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let tools = client.list_tools()?;
        let schema = &tools.result().unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "doctor")
            .unwrap()["inputSchema"];
        assert!(
            schema["properties"]["check"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!("indexing"))
        );
        let response = client.call_tool("doctor", json!({"check":"indexing"}))?;
        assert!(response.tool_is_error());
        assert_eq!(payload(&response)?, expected);
        assert!(response.tool_text().unwrap().contains("license[0]"));
        assert_eq!(std::fs::read(&ledger)?, before);

        fixture.create_skill("rejected-import", "---\nname: Repaired source\ndescription: Corrected license\nlicense: [MIT]\n---\n# Repaired source\n")?;
        let repaired = fixture.run_ms(&["--robot", "index", source.to_str().unwrap()]);
        fixture.assert_success(&repaired, "reindex while the diagnostic server is running");
        assert_eq!(repaired.json()["unresolved_source_failures"], 0);
        let response = client.call_tool("doctor", json!({"check":"indexing"}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        assert_eq!(payload(&response)?["issues_found"], 0);
        Ok(())
    }

    #[test]
    #[cfg_attr(windows, ignore = "Windows cannot replace a store with live handles")]
    fn test_mcp_doctor_reads_replacement_without_initializing_it() -> Result<()> {
        let fixture = setup_mcp_fixture("mcp_doctor_old_generation")?;
        let replacement = setup_mcp_fixture("mcp_doctor_new_generation")?;
        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;

        let origin = Database::open(replacement.ms_root.join("ms.db"))?
            .get_skill_origin("rust-error-handling")?
            .expect("replacement source origin");
        std::fs::rename(&origin.0, replacement.root.join("retained-origin.md"))?;
        let archive = replacement.ms_root.join("archive");
        {
            let repo = git2::Repository::open(&archive)?;
            repo.config()?.set_bool("core.fsyncObjectFiles", false)?;
        }
        for name in ["builds", "bundles"] {
            if archive.join(name).exists() {
                std::fs::rename(archive.join(name), replacement.root.join(name))?;
            }
        }
        let config = std::fs::read(archive.join(".git/config"))?;
        let previous = fixture.root.join("previous-ms-generation");
        std::fs::rename(&fixture.ms_root, &previous)?;
        std::fs::rename(&replacement.ms_root, &fixture.ms_root)?;

        let response = client.call_tool("doctor", json!({"check": "unknown", "fix": true}))?;
        assert!(response.tool_is_error(), "{}", response.raw);
        assert!(response.tool_text().unwrap().contains("Unknown check"));
        let response = client.call_tool("doctor", json!({"check": "origins", "fix": false}))?;
        assert!(response.tool_is_error(), "{}", response.raw);
        let report = payload(&response)?;
        assert_eq!(report["issues_found"], 1);
        assert!(response.tool_text().unwrap().contains(&origin.0));
        assert_eq!(
            std::fs::read(fixture.ms_root.join("archive/.git/config"))?,
            config,
            "diagnosis must not enable Git writes while reopening a generation"
        );
        for name in ["builds", "bundles"] {
            assert!(!fixture.ms_root.join("archive").join(name).exists());
        }

        // A temporary diagnostic view must not make the persistent server's
        // ordinary tools read-only or leave them attached to the old generation.
        let response = client.call_tool(
            "feedback",
            json!({"skill_id": "rust-testing", "helpful": true}),
        )?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        client.kill();
        assert_eq!(
            Database::open(fixture.ms_root.join("ms.db"))?.count_skill_feedback("rust-testing")?,
            1
        );
        assert_eq!(
            Database::open(previous.join("ms.db"))?.count_skill_feedback("rust-testing")?,
            0
        );
        Ok(())
    }

    #[test]
    fn test_mcp_doctor_matches_cli_and_preserves_unrepaired_diagnostics() -> Result<()> {
        let mut fixture = setup_mcp_fixture("mcp_doctor_diagnostics")?;
        let db_path = fixture.ms_root.join("ms.db");
        let origin = Database::open(&db_path)?
            .get_skill_origin("rust-error-handling")?
            .expect("indexed source origin");
        std::fs::rename(&origin.0, fixture.root.join("retained-origin.md"))?;
        let cache = fixture.ms_root.join("cache");
        std::fs::create_dir_all(&cache)?;
        let stale = cache.join("unfinished.tmp");
        std::fs::write(&stale, "retain until recovery is requested")?;

        let cli = fixture.run_ms(&["--robot", "doctor", "--check", "origins"]);
        fixture.assert_success(&cli, "CLI reports missing origins");
        let expected: Value = serde_json::from_str(&cli.stdout)?;
        assert_eq!(expected["status"], "issues");
        assert_eq!(expected["issues_found"], 1);
        assert_eq!(expected["issues_fixed"], 0);

        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        let tools = client.list_tools()?;
        let schema = &tools.result().unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "doctor")
            .unwrap()["inputSchema"];
        assert_eq!(schema["additionalProperties"], false);
        assert!(
            schema["properties"]["check"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!("recovery"))
        );
        assert_eq!(schema["properties"]["comprehensive"]["default"], false);

        let response = client.call_tool("doctor", json!({"check": "origins"}))?;
        assert!(
            response.tool_is_error(),
            "unresolved issues must be actionable"
        );
        let report = payload(&response)?;
        assert_eq!(report, expected);
        assert_eq!(report["checks"][0]["name"], "origins");
        assert!(
            report["checks"][0]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message.as_str().unwrap().contains(&origin.0))
        );
        assert!(
            response
                .tool_text()
                .unwrap()
                .contains("rust-error-handling")
        );
        assert!(
            stale.exists(),
            "a selected diagnostic cannot clean unrelated cache"
        );

        for arguments in [
            json!({"fix": "true"}),
            json!({"check": true}),
            json!({"check": ""}),
            json!({"check": "unknown", "fix": true}),
            json!({"comprehensive": "true", "fix": true}),
            json!({"break_lock": true, "fix": true}),
            json!({"fix": true, "unexpected": true}),
            json!([]),
        ] {
            let response = client.call_tool("doctor", arguments)?;
            assert!(response.tool_is_error(), "{}", response.raw);
            assert!(stale.exists(), "invalid arguments must precede any repair");
        }

        let response = client.call_tool("doctor", json!({"check": "origins", "fix": true}))?;
        assert!(
            response.tool_is_error(),
            "unrepairable origins must remain issues"
        );
        let report = payload(&response)?;
        assert_eq!(report["fix_requested"], true);
        assert_eq!(report["issues_found"], 1);
        assert_eq!(report["issues_fixed"], 0);
        assert_eq!(report["checks"][0]["status"], "issues");
        assert!(stale.exists());

        let response = client.call_tool("doctor", json!({"check": "database"}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        assert_eq!(payload(&response)?["checks"][0]["name"], "database");
        client.kill();
        let db = Database::open(&db_path)?;
        assert!(db.get_skill("rust-error-handling")?.is_some());
        assert_eq!(db.count_skill_usage("rust-error-handling")?, 0);
        assert_eq!(db.count_skill_feedback("rust-error-handling")?, 0);
        Ok(())
    }

    #[test]
    fn test_mcp_doctor_repairs_publication_and_cache_under_writer_guards() -> Result<()> {
        let fixture = setup_mcp_fixture("mcp_doctor_recovery")?;
        let db_path = fixture.ms_root.join("ms.db");
        let index_path = fixture.ms_root.join("index");
        let cache = fixture.ms_root.join("cache");
        std::fs::create_dir_all(&cache)?;
        let stale = cache.join("unfinished.tmp");
        let valid = cache.join("retained.bin");
        std::fs::write(&stale, "incomplete cached content")?;
        std::fs::write(&valid, "valid cached content")?;

        let mut client = McpClient::spawn(&fixture, false)?;
        client.initialize()?;
        {
            let _lock = GlobalLock::acquire(&fixture.ms_root)?;
            SearchIndex::open(&index_path)?.replace_skills(&[])?;
        }
        let response = client.call_tool("doctor", json!({"check": "recovery"}))?;
        assert!(
            response.tool_is_error(),
            "empty derived search must be diagnosed"
        );
        assert_eq!(payload(&response)?["issues_fixed"], 0);
        assert!(stale.exists());
        assert!(SearchIndex::open_readonly(&index_path)?.is_empty());
        let response =
            client.call_tool("search", json!({"query": "error", "search_type": "bm25"}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let empty: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert!(empty["results"].as_array().unwrap().is_empty());

        // Simulate an interrupted publication after this server opened its
        // handles. A diagnostic request must retain both the journal and the
        // missing SQLite projection instead of silently running preflight repair.
        {
            let _lock = GlobalLock::acquire(&fixture.ms_root)?;
            Database::open(&db_path)?.delete_skill("rust-error-handling")?;
            TxManager::mark_search_pending(&fixture.ms_root, &["*".to_string()])?;
        }
        let pending = TxManager::pending_search_updates(&fixture.ms_root)?;
        assert!(!pending.is_empty());
        let response = client.call_tool("doctor", json!({"check": "recovery", "fix": "true"}))?;
        assert!(response.tool_is_error(), "{}", response.raw);
        assert_eq!(
            TxManager::pending_search_updates(&fixture.ms_root)?,
            pending
        );
        let response = client.call_tool("doctor", json!({"check": "recovery", "fix": false}))?;
        assert!(response.tool_is_error(), "{}", response.raw);
        let diagnosed = payload(&response)?;
        assert_eq!(diagnosed["fix_requested"], false);
        assert_eq!(diagnosed["issues_fixed"], 0);
        assert!(diagnosed["issues_found"].as_u64().unwrap() >= 2);
        assert_eq!(
            TxManager::pending_search_updates(&fixture.ms_root)?,
            pending
        );
        assert!(
            Database::open(&db_path)?
                .get_skill("rust-error-handling")?
                .is_none()
        );
        assert!(stale.exists());

        {
            let _lock = GlobalLock::acquire(&fixture.ms_root)?;
            let response = client.call_tool("doctor", json!({"check": "recovery", "fix": true}))?;
            assert!(
                response.tool_is_error(),
                "a live global writer must block repair"
            );
            assert!(response.tool_text().unwrap().contains("lock"));
            assert!(stale.exists());
            assert_eq!(
                TxManager::pending_search_updates(&fixture.ms_root)?,
                pending
            );
        }
        {
            let _writer = SearchIndex::open(&index_path)?;
            let response = client.call_tool("doctor", json!({"check": "recovery", "fix": true}))?;
            assert!(
                response.tool_is_error(),
                "a live search writer must block repair"
            );
            assert!(
                Database::open(&db_path)?
                    .get_skill("rust-error-handling")?
                    .is_none()
            );
            assert!(
                stale.exists(),
                "writer admission must precede cache mutation"
            );
            assert_eq!(
                TxManager::pending_search_updates(&fixture.ms_root)?,
                pending
            );
        }

        let response = client.call_tool("doctor", json!({"check": "recovery", "fix": true}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let repaired = payload(&response)?;
        assert_eq!(repaired["fix_requested"], true);
        assert_eq!(repaired["status"], "fixed");
        assert!(repaired["issues_fixed"].as_u64().unwrap() > 0);
        assert!(!stale.exists());
        assert_eq!(std::fs::read_to_string(&valid)?, "valid cached content");
        assert!(TxManager::pending_search_updates(&fixture.ms_root)?.is_empty());
        let db = Database::open(&db_path)?;
        assert!(db.get_skill("rust-error-handling")?.is_some());
        assert!(db.get_embedding("rust-error-handling")?.is_some());
        drop(db);
        assert!(!SearchIndex::open_readonly(&index_path)?.is_empty());

        // Use the same query that was empty before repair: the existing native
        // reader and its query cache must observe the newly published documents.
        let response =
            client.call_tool("search", json!({"query": "error", "search_type": "bm25"}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let searched: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert!(
            searched["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|result| result["id"] == "rust-error-handling")
        );
        let response = client.call_tool("doctor", json!({"check": "recovery", "fix": true}))?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let repeated = payload(&response)?;
        assert_eq!(repeated["issues_found"], 0);
        assert_eq!(repeated["issues_fixed"], 0);
        let response = client.call_tool("doctor", json!({"comprehensive": true}))?;
        let comprehensive = payload(&response)?;
        assert_eq!(comprehensive["comprehensive"], true);
        assert!(
            comprehensive["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| check["name"] == "recovery")
        );

        // An interrupted backup restore belongs to its dedicated recovery
        // protocol. Doctor must leave its journal and state untouched.
        let restore = fixture.ms_root.join("restore.pending.json");
        std::fs::write(&restore, "retained interrupted-restore journal")?;
        std::fs::write(&stale, "retain while restore is unresolved")?;
        for fix in [false, true] {
            let response = client.call_tool("doctor", json!({"check": "recovery", "fix": fix}))?;
            assert!(response.tool_is_error(), "{}", response.raw);
            assert!(response.tool_text().unwrap().contains("interrupted"));
            assert_eq!(
                std::fs::read_to_string(&restore)?,
                "retained interrupted-restore journal"
            );
            assert_eq!(
                std::fs::read_to_string(&stale)?,
                "retain while restore is unresolved"
            );
        }
        assert!(client.request("ping", json!({}))?.is_success());
        client.kill();
        Ok(())
    }
}

#[test]
fn test_mcp_doctor_tool() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_doctor_tool")?;

    fixture.log_step("Test doctor tool");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_call:doctor",
        None,
    );

    let response = client.call_tool(
        "doctor",
        json!({
            "fix": false
        }),
    )?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_response:doctor",
        Some(json!({ "success": response.is_success() })),
    );

    assert!(response.is_success(), "doctor tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let text = response.tool_text().expect("Should have tool text");
    println!("[MCP] Doctor result: {}", &text[..text.len().min(500)]);

    // Doctor output should contain health check info
    assert!(
        text.contains("health")
            || text.contains("ok")
            || text.contains("check")
            || text.contains("status"),
        "Doctor output should contain health-related information"
    );

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_lint_tool() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_lint_tool")?;

    fixture.log_step("Test lint tool with skill ID");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_call:lint",
        Some(json!({ "skill": "rust-error-handling" })),
    );

    let response = client.call_tool(
        "lint",
        json!({
            "skill": "rust-error-handling"
        }),
    )?;

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "checkpoint",
        "checkpoint:mcp:tool_response:lint",
        Some(json!({ "success": response.is_success() })),
    );

    assert!(response.is_success(), "lint tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let text = response.tool_text().expect("Should have tool text");
    println!("[MCP] Lint result: {}", &text[..text.len().min(500)]);

    // Lint output should be parseable
    let lint_result: Value = serde_json::from_str(text).expect("Lint output should be valid JSON");
    assert!(
        lint_result.is_object(),
        "Lint result should be a JSON object"
    );

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_protocol_compliance() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_protocol_compliance")?;

    fixture.log_step("Test protocol compliance");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    // Test 1: Invalid method should return METHOD_NOT_FOUND (-32601)
    fixture.log_step("Test invalid method error");
    let response = client.request("invalid/method", json!({}))?;
    assert!(response.is_error(), "Invalid method should return error");
    assert_eq!(
        response.error_code(),
        Some(-32601),
        "Should be METHOD_NOT_FOUND error code"
    );

    // Test 2: Ping should work
    fixture.log_step("Test ping");
    let response = client.request("ping", json!({}))?;
    assert!(response.is_success(), "Ping should succeed");

    // Test 3: Invalid tool should return error in tool result
    fixture.log_step("Test invalid tool call");
    let response = client.call_tool("nonexistent_tool", json!({}))?;
    // This might succeed at JSON-RPC level but have isError in tool result
    // or it might fail at the MCP level - both are valid
    println!(
        "[MCP] Invalid tool response: success={}, tool_error={}",
        response.is_success(),
        response.tool_is_error()
    );

    // Test 4: Missing required params should return error
    fixture.log_step("Test missing required params");
    let response = client.call_tool(
        "search",
        json!({}), // Missing required "query" param
    )?;
    // Should indicate an error somehow
    assert!(
        response.is_error() || response.tool_is_error(),
        "Missing required param should result in error"
    );

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_no_ansi_in_all_responses() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_no_ansi")?;

    fixture.log_step("Verify no ANSI codes in any response");
    let mut client = McpClient::spawn(&fixture, false)?;

    // Test initialize
    let response = client.initialize()?;
    assert!(
        !response.contains_ansi(),
        "Initialize response should not contain ANSI"
    );

    // Test tools/list
    let response = client.list_tools()?;
    assert!(
        !response.contains_ansi(),
        "Tools list response should not contain ANSI"
    );

    // Test search
    let response = client.call_tool("search", json!({"query": "rust"}))?;
    assert!(
        !response.contains_ansi(),
        "Search response should not contain ANSI"
    );

    // Test list
    let response = client.call_tool("list", json!({}))?;
    assert!(
        !response.contains_ansi(),
        "List response should not contain ANSI"
    );

    // Test load
    let response = client.call_tool(
        "load",
        json!({"skill": "rust-error-handling", "full": true}),
    )?;
    assert!(
        !response.contains_ansi(),
        "Load response should not contain ANSI"
    );

    // Test doctor
    let response = client.call_tool("doctor", json!({}))?;
    assert!(
        !response.contains_ansi(),
        "Doctor response should not contain ANSI"
    );

    // Test error responses
    let response = client.request("invalid/method", json!({}))?;
    assert!(
        !response.contains_ansi(),
        "Error response should not contain ANSI"
    );

    client.kill();
    Ok(())
}

// ============================================================================
// Additional Edge Case Tests
// ============================================================================

#[test]
fn test_mcp_config_tool() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_config_tool")?;

    fixture.log_step("Test config list");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    let response = client.call_tool(
        "config",
        json!({
            "action": "list"
        }),
    )?;

    assert!(response.is_success(), "config list should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let text = response.tool_text().expect("Should have tool text");
    println!("[MCP] Config list result: {}", &text[..text.len().min(500)]);

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_validate_tool() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_validate_tool")?;

    fixture.log_step("Test validate tool with valid content");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    let valid_skill = r#"---
name: Test Skill
description: A test skill for validation
tags: [test]
---

# Test Skill

This is a test.
"#;

    let response = client.call_tool(
        "validate",
        json!({
            "content": valid_skill
        }),
    )?;

    assert!(response.is_success(), "validate tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );

    let text = response.tool_text().expect("Should have tool text");
    println!("[MCP] Validate result: {}", &text[..text.len().min(500)]);

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_suggest_discovers_and_loads_task_kits_with_cli_parity() -> Result<()> {
    use ms::meta_skills::PinStrategy;
    use ms::storage::sqlite::Database;

    let mut fixture = setup_mcp_fixture("mcp_suggest_task_kit")?;
    write_mcp_pack_kit(
        &fixture,
        "launch-composition",
        "rust-error-handling",
        PinStrategy::LocalInstalled,
        Vec::new(),
    )?;
    let cli = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--query",
        "launch-composition",
        "--pack",
        "2000",
        "--no-bandit",
        "--explain",
        "--limit",
        "1",
    ]);
    fixture.assert_success(&cli, "CLI task-kit recommendation preview");
    let cli = cli.json();
    assert_eq!(cli["suggestions"][0]["kind"], "meta_skill", "{cli}");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let preview = client.call_tool(
        "suggest",
        json!({
            "query": "launch-composition", "pack": 2000, "limit": 1,
            "threshold": 0.0, "no_bandit": true, "explain": true
        }),
    )?;
    assert!(!preview.tool_is_error(), "{}", preview.raw);
    assert!(!preview.contains_ansi());
    let payload: Value = serde_json::from_str(preview.tool_text().unwrap())?;
    let kit = &payload["suggestions"][0];
    for field in [
        "kind",
        "skill_id",
        "source_skill_ids",
        "requirements",
        "pack_budget",
        "packed_token_estimate",
        "slice_count",
    ] {
        assert_eq!(
            kit[field], cli["suggestions"][0][field],
            "{field}: {payload}"
        );
    }
    assert_eq!(kit["score"], cli["suggestions"][0]["confidence"]);
    assert!(payload["loaded_skills"].as_array().unwrap().is_empty());
    let loaded = client.call_tool(
        "suggest",
        json!({
            "query": "launch-composition", "budget": 2000, "limit": 1,
            "threshold": 0.0, "no_bandit": true, "load": true, "top": 1,
            "session_id": "kit-agent"
        }),
    )?;
    assert!(!loaded.tool_is_error(), "{}", loaded.raw);
    let payload: Value = serde_json::from_str(loaded.tool_text().unwrap())?;
    let roots = payload["loaded_skills"].as_array().unwrap();
    assert_eq!(roots.len(), 1, "{payload}");
    assert_eq!(roots[0]["kind"], "meta_skill");
    assert_eq!(roots[0]["skill_id"], "launch-composition");
    assert_eq!(roots[0]["source_skill_ids"], json!(["rust-error-handling"]));
    assert_eq!(roots[0]["usage_receipts"].as_array().unwrap().len(), 1);
    assert_eq!(
        roots[0]["usage_receipts"][0]["skill_id"],
        "rust-error-handling"
    );
    assert_eq!(roots[0]["usage_receipts"][0]["session_id"], "kit-agent");
    assert!(roots[0]["usage_receipts"][0]["usage_id"].is_string());
    assert!(
        roots[0]["content"]
            .as_str()
            .unwrap()
            .contains("error propagation")
    );
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert!(db.get_skill("launch-composition")?.is_none());
    assert_eq!(db.count_skill_usage("rust-error-handling")?, 1);
    assert_eq!(db.count_skill_usage("launch-composition")?, 0);
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_suggest_tool_matches_cli_contextual_ranking() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_suggest_tool")?;
    let project = fixture.root.join("rust-project");
    std::fs::create_dir_all(project.join("src"))?;
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"suggest-context\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n")?;
    let cwd = project.to_string_lossy().into_owned();

    let cli = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--cwd",
        &cwd,
        "--file",
        "src/main.rs",
        "--limit",
        "2",
        "--explain",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&cli, "CLI context-aware suggestions");
    let cli = cli.json();

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "suggest",
        json!({
            "cwd": cwd,
            "file": "src/main.rs",
            "limit": 2,
            "explain": true,
            "threshold": 0.0,
            "no_bandit": true,
            "ignore_cooldowns": true
        }),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    assert!(!response.contains_ansi());
    let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["cwd"], cwd);
    assert_eq!(payload["context"]["cwd"], cwd);
    assert_eq!(
        payload["context"]["fingerprint"],
        cli["context"]["fingerprint"]
    );
    assert_eq!(payload["context"]["active_file"], "src/main.rs");
    assert_eq!(payload["count"], 2);
    assert!(
        payload["detected_contexts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|context| context["project_type"] == "Rust")
    );
    let mcp_items = payload["suggestions"].as_array().unwrap();
    let cli_items = cli["suggestions"].as_array().unwrap();
    assert_eq!(mcp_items.len(), cli_items.len());
    for (mcp, cli) in mcp_items.iter().zip(cli_items) {
        assert_eq!(mcp["skill_id"], cli["skill_id"]);
        assert!(mcp["skill_id"].as_str().unwrap().starts_with("rust-"));
        assert!(
            (mcp["score"].as_f64().unwrap() - cli["confidence"].as_f64().unwrap()).abs()
                < 0.000_001
        );
        assert_eq!(mcp["breakdown"], cli["breakdown"]);
        assert!(mcp["breakdown"]["context_pct"].as_f64().unwrap() > 0.0);
        assert!(!mcp["explanation"].as_str().unwrap().is_empty());
    }
    assert!(
        payload["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(payload["loaded_skills"].as_array().unwrap().is_empty());
    client.kill();
    Ok(())
}

#[test]
fn test_task_suggestions_retrieve_body_text_and_scope_cooldowns() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_suggest_task")?;
    let db = ms::storage::sqlite::Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("python-async", "favorite")?;
    db.set_user_preference("rust-testing", "hidden")?;
    drop(db);
    let cwd = fixture.root.to_string_lossy().into_owned();
    let cli = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--query",
        "thiserror",
        "--cwd",
        &cwd,
        "--no-bandit",
        "--explain",
        "--discover",
    ]);
    fixture.assert_success(&cli, "CLI task-directed suggestions");
    let cli = cli.json();
    let items = cli["suggestions"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{cli}");
    assert_eq!(items[0]["skill_id"], "rust-error-handling");
    assert!(items[0]["breakdown"]["query_pct"].as_f64().unwrap() > 0.0);
    assert!(cli["discovery_suggestions"].as_array().unwrap().is_empty());

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let mut args = json!({
        "cwd": cwd, "no_bandit": true, "query": "thiserror", "discover": true,
        "explain": true, "threshold": 0.0,
    });
    // A suggestion shown by the CLI is already on cooldown in MCP.
    let response = client.call_tool("suggest", args.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let same_task: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(
        same_task["context"]["fingerprint"],
        cli["context"]["fingerprint"]
    );
    assert_eq!(same_task["count"], 0);

    // Both Rust skills match this task; the hidden one remains ineligible.
    args["query"] = json!("rust");
    args["load"] = json!(true);
    let response = client.call_tool("suggest", args.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let different_task: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_ne!(
        different_task["context"]["fingerprint"],
        cli["context"]["fingerprint"]
    );
    assert_eq!(different_task["count"], 1, "{different_task}");
    assert_eq!(
        different_task["suggestions"][0]["skill_id"],
        "rust-error-handling"
    );
    assert_eq!(different_task["loaded_skills"].as_array().unwrap().len(), 1);
    assert!(
        different_task["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    args["query"] = json!("quasarhandbook");
    let response = client.call_tool("suggest", args.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let absent: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(absent["count"], 0);
    assert!(absent["loaded_skills"].as_array().unwrap().is_empty());
    assert!(
        absent["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    args["query"] = json!("   ");
    assert!(client.call_tool("suggest", args)?.tool_is_error());
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_suggest_full_catalog_filters_threshold_and_cooldowns() -> Result<()> {
    use ms::storage::sqlite::Database;
    use ms::suggestions::FeedbackCollector;

    let fixture = setup_mcp_fixture("mcp_suggest_full_catalog")?;
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    let template = db
        .get_skill("python-async")?
        .expect("indexed fixture skill");
    db.with_transaction(|db| {
        for index in 0..201 {
            let mut skill = template.clone();
            skill.id = format!("a-unrelated-{index:04}");
            skill.name = format!("Unrelated {index}");
            skill.modified_at = "2099-01-01T00:00:00Z".to_string();
            db.upsert_skill(&skill)?;
        }
        for id in ["zz-wanted", "zz-discovery", "zz-hidden", "zz-deprecated"] {
            let mut skill = template.clone();
            skill.id = id.to_string();
            skill.name = id.to_string();
            skill.description = "Specialized workflow".to_string();
            skill.metadata_json = r#"{"tags":["needle-domain"]}"#.to_string();
            skill.modified_at = "2000-01-01T00:00:00Z".to_string();
            db.upsert_skill(&skill)?;
        }
        Ok(())
    })?;
    db.set_user_preference("zz-wanted", "favorite")?;
    db.set_user_preference("zz-hidden", "hidden")?;
    db.update_skill_deprecation("zz-deprecated", true, Some("Replaced"))?;
    drop(db);

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let mut args = json!({
        "cwd": fixture.root,
        "limit": 1,
        "domain": "needle-domain",
        "discover": true,
        "no_bandit": true,
        "threshold": 1.0
    });

    // A threshold rejection must not record unseen candidates or cool them down.
    let response = client.call_tool("suggest", args.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let rejected: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(rejected["count"], 0);
    assert!(
        rejected["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let tracking_path = FeedbackCollector::default_path(&fixture.ms_root);
    let tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert!(tracking.suggestions.all_suggestions().is_empty());

    args["threshold"] = json!(0.0);
    let response = client.call_tool("suggest", args.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let first: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(first["count"], 1);
    assert_eq!(first["suggestions"][0]["skill_id"], "zz-wanted");
    let discovery = first["discovery_suggestions"].as_array().unwrap();
    assert_eq!(discovery.len(), 1, "{first}");
    assert_eq!(discovery[0]["skill_id"], "zz-discovery");
    assert_eq!(discovery[0]["is_discovery"], true);

    let tracking = FeedbackCollector::load_checked(&tracking_path)?;
    let shown = tracking.suggestions.all_suggestions();
    assert_eq!(shown.len(), 2);
    for record in shown {
        assert!(["zz-wanted", "zz-discovery"].contains(&record.skill_id.as_str()));
        assert_eq!(
            record.context_fingerprint_hash,
            first["context"]["fingerprint"].as_u64()
        );
    }

    let response = client.call_tool("suggest", args)?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let second: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(
        first["context"]["fingerprint"],
        second["context"]["fingerprint"]
    );
    assert_eq!(second["count"], 0, "{second}");
    assert!(
        second["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Discovery must respect the same cooldowns: {second}"
    );
    client.kill();
    Ok(())
}

#[test]
fn suggested_roots_share_prerequisites_once_per_cli_or_mcp_request() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_mcp_fixture("suggest_shared_batch")?;
    let mut foundation =
        "---\nname: Shared foundation\ndescription: Common preconditions\n---\n\n".to_string();
    for step in 1..=24 {
        foundation.push_str(&format!(
            "## Setup check {step}\n\n- Inspect the inputs for step {step}.\n\n"
        ));
    }
    fixture.create_skill("shared-foundation", &foundation)?;
    for id in ["batch-alpha", "batch-beta"] {
        fixture.create_skill(id, &format!(
            "---\nname: {id}\ndescription: Batch task\ntags: [shared-plan]\nrequires: [shared-foundation]\n---\n\n## Rules\n\n- Follow the {id} guidance.\n",
        ))?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index shared prerequisites");

    let mut root_tokens = 0;
    let mut foundation_tokens = 0;
    for id in ["batch-alpha", "batch-beta"] {
        let result = fixture.run_ms(&["--robot", "load", id, "--pack", "100000", "--no-track"]);
        fixture.assert_success(&result, "measure independent disclosure");
        let payload = result.json();
        root_tokens += payload["data"]["root_token_count"].as_u64().unwrap();
        foundation_tokens = payload["data"]["dependencies"][0]["token_count"]
            .as_u64()
            .unwrap();
    }
    // Either order fits with one copy. A second copy alone exceeds the
    // allowance left after the first root.
    assert!(foundation_tokens > root_tokens);
    let budget = root_tokens + foundation_tokens;
    let verify = |payload: &Value| {
        let loaded = payload["loaded_skills"].as_array().unwrap();
        assert_eq!(loaded.len(), 3, "{payload}");
        assert_eq!(loaded[0]["skill_id"], "shared-foundation");
        assert!(
            loaded[0]["content"]
                .as_str()
                .unwrap()
                .contains("Setup check")
        );
        let mut ids = Vec::new();
        for root in &loaded[1..] {
            let id = root["skill_id"].as_str().unwrap();
            assert!(root["content"].as_str().unwrap().contains(id), "{payload}");
            assert_eq!(root["dependencies_loaded"], json!(["shared-foundation"]));
            ids.push(id);
        }
        ids.sort_unstable();
        assert_eq!(ids, ["batch-alpha", "batch-beta"]);
        assert_eq!(
            loaded
                .iter()
                .map(|item| item["token_count"].as_u64().unwrap())
                .sum::<u64>(),
            budget
        );
    };
    let actual = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "shared-plan",
        "--no-bandit",
        "--ignore-cooldowns",
        "--load",
        "--top",
        "2",
        "--limit",
        "2",
        "--budget",
        &budget.to_string(),
    ]);
    fixture.assert_success(&actual, "load recommended roots together");
    verify(&actual.json());

    // A new MCP request needs its own copy of the provider. Requesting per-root
    // previews must keep their standalone estimates intact alongside the batch.
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let response = client.call_tool(
        "suggest",
        json!({
            "domain": "shared-plan", "threshold": 0, "no_bandit": true, "ignore_cooldowns": true,
            "load": true, "top": 2, "limit": 2, "budget": budget, "pack": 100000
        }),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
    verify(&payload);
    let standalone = payload["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["packed_token_estimate"].as_u64().unwrap())
        .sum::<u64>();
    assert_eq!(standalone, budget + foundation_tokens);
    client.kill();
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in ["batch-alpha", "batch-beta", "shared-foundation"] {
        assert_eq!(
            db.count_skill_usage(id)?,
            2,
            "each request must track {id} once"
        );
    }
    Ok(())
}

#[test]
fn test_mcp_suggest_loads_dependencies_with_shared_budget_and_request_context() -> Result<()> {
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
    use ms::storage::sqlite::Database;

    let mut fixture = setup_mcp_fixture("mcp_suggest_load_budget")?;
    let project = fixture.root.join("requested-project");
    std::fs::create_dir_all(&project)?;
    std::fs::write(project.join("request.flag"), "enabled")?;
    std::fs::write(fixture.root.join("server.flag"), "enabled")?;

    let mut spec = SkillSpec::new("composed-task", "Composed Task");
    spec.metadata.description = "Context-sensitive task with prerequisites".to_string();
    spec.metadata.tags = vec!["composed".to_string()];
    spec.metadata.requires = vec!["rust-error-handling".to_string()];
    spec.sections.push(SkillSection {
        id: "rules".to_string(),
        title: "Rules".to_string(),
        blocks: vec![
            SkillBlock {
                id: "foundation".to_string(),
                block_type: BlockType::Rule,
                content: "Apply the prerequisite guidance before changing files.".to_string(),
            },
            SkillBlock {
                id: "request-context".to_string(),
                block_type: BlockType::Rule,
                content: "::: if file:request.flag :::\nREQUEST_CONTEXT_GUIDANCE\n::: endif :::"
                    .to_string(),
            },
            SkillBlock {
                id: "server-context".to_string(),
                block_type: BlockType::Rule,
                content: "::: if file:server.flag :::\nSERVER_CONTEXT_GUIDANCE\n::: endif :::"
                    .to_string(),
            },
        ],
    });
    fixture.create_skill_in_layer(
        "composed-task",
        &ms::core::spec_lens::compile_markdown(&spec),
        "project",
    )?;
    std::fs::write(
        fixture.skills_dirs["project"].join("composed-task/skill.spec.json"),
        serde_json::to_string_pretty(&spec)?,
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index context-sensitive suggested skill");

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let mut args = json!({
        "cwd": project,
        "session_id": "suggest-agent",
        "domain": "composed",
        "threshold": 0.0,
        "no_bandit": true,
        "ignore_cooldowns": true,
        "discover": true,
        "limit": 1,
        "top": 1
    });
    for budget in [0, 1] {
        args["budget"] = json!(budget);
        args["load"] = json!(false);
        let response = client.call_tool("suggest", args.clone())?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert_eq!(payload["count"], 0, "{payload}");
        assert!(
            payload["discovery_suggestions"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        args["load"] = json!(true);
        let response = client.call_tool("suggest", args.clone())?;
        assert!(!response.tool_is_error(), "{}", response.raw);
        let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
        assert!(
            payload["loaded_skills"].as_array().unwrap().is_empty(),
            "{payload}"
        );
    }
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("composed-task")?, 0);
    assert_eq!(db.count_skill_usage("rust-error-handling")?, 0);
    drop(db);

    args["budget"] = json!(1000);
    let response = client.call_tool("suggest", args.clone())?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
    let loaded = payload["loaded_skills"].as_array().unwrap();
    assert_eq!(loaded.len(), 2, "{payload}");
    assert_eq!(loaded[0]["skill_id"], "rust-error-handling");
    assert_eq!(loaded[1]["skill_id"], "composed-task");
    for skill in loaded {
        assert_eq!(skill["session_id"], "suggest-agent");
        assert!(skill["usage_id"].as_str().is_some_and(|id| !id.is_empty()));
    }
    assert!(
        loaded[0]["content"]
            .as_str()
            .unwrap()
            .contains("## Key Patterns")
    );
    let content = loaded[1]["content"].as_str().unwrap();
    assert!(content.contains("REQUEST_CONTEXT_GUIDANCE"), "{content}");
    assert!(!content.contains("SERVER_CONTEXT_GUIDANCE"), "{content}");
    let used: u64 = loaded
        .iter()
        .map(|skill| skill["token_count"].as_u64().unwrap())
        .sum();
    assert!(used <= 1000, "{payload}");

    let mut preview_args = args.clone();
    preview_args["load"] = json!(false);
    preview_args["pack"] = json!(1000);
    preview_args["mode"] = json!("balanced");
    preview_args["max_per_group"] = json!(2);
    let preview = client.call_tool("suggest", preview_args)?;
    assert!(!preview.tool_is_error(), "{}", preview.raw);
    let preview: Value = serde_json::from_str(preview.tool_text().unwrap())?;
    let item = &preview["suggestions"][0];
    assert_eq!(item["skill_id"], "composed-task");
    assert_eq!(item["pack_budget"], 1000);
    assert_eq!(item["packed_token_estimate"], used);
    assert!(item["slice_count"].as_u64().unwrap() > 0);
    assert_eq!(item["dependencies"], json!(["rust-error-handling"]));
    assert!(preview["loaded_skills"].as_array().unwrap().is_empty());

    // A subsequent request without cwd still uses the server's directory.
    // Loading with explicit context must not change the process directory.
    args.as_object_mut().unwrap().remove("cwd");
    args.as_object_mut().unwrap().remove("session_id");
    let response = client.call_tool("suggest", args)?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(payload["cwd"], fixture.root.to_string_lossy().as_ref());
    assert_eq!(payload["loaded_skills"][0]["session_id"], Value::Null);
    assert_eq!(payload["loaded_skills"][1]["session_id"], Value::Null);
    let content = payload["loaded_skills"][1]["content"].as_str().unwrap();
    assert!(content.contains("SERVER_CONTEXT_GUIDANCE"), "{content}");
    assert!(!content.contains("REQUEST_CONTEXT_GUIDANCE"), "{content}");
    client.kill();

    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("composed-task")?, 2);
    assert_eq!(db.count_skill_usage("rust-error-handling")?, 2);
    Ok(())
}

#[test]
fn test_mcp_suggest_validates_parameters_and_preserves_empty_context() -> Result<()> {
    let mut fixture = E2EFixture::new("mcp_suggest_validation");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    std::fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = \"empty-catalog\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let state_paths = [
        "suggestion_tracking.json",
        "cooldowns.json",
        "contextual_bandit.json",
    ];
    let state_before: Vec<_> = state_paths
        .iter()
        .map(|path| std::fs::read(fixture.ms_root.join(path)).ok())
        .collect();
    for invalid in [
        json!({"limit": -1}),
        json!({"limit": "5"}),
        json!({"threshold": -0.1}),
        json!({"threshold": 1.1}),
        json!({"threshold": "0.3"}),
        json!({"threshold": 1e40}),
        json!({"budget": -1}),
        json!({"top": -1}),
        json!({"explain": "true"}),
        json!({"discover": 1}),
        json!({"no_bandit": "false"}),
        json!({"domain": " "}),
        json!({"file": " "}),
        json!({"cwd": ""}),
        json!({"cwd": fixture.root.join("missing-directory")}),
        json!({"unknown_filter": true}),
    ] {
        let response = client.call_tool("suggest", invalid)?;
        assert!(response.tool_is_error(), "{}", response.raw);
    }
    for (path, before) in state_paths.iter().zip(state_before) {
        assert_eq!(std::fs::read(fixture.ms_root.join(path)).ok(), before);
    }

    let response = client.call_tool(
        "suggest",
        json!({"cwd": fixture.root, "discover": true, "no_bandit": true}),
    )?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let payload: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(payload["count"], 0);
    assert_eq!(payload["cwd"], fixture.root.to_string_lossy().as_ref());
    assert!(payload["context"]["fingerprint"].as_u64().is_some());
    assert!(
        payload["detected_contexts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|context| context["project_type"] == "Rust")
    );
    assert!(payload["suggestions"].as_array().unwrap().is_empty());
    assert!(
        payload["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(payload["loaded_skills"].as_array().unwrap().is_empty());
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_index_tool() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_index_tool")?;

    fixture.log_step("Index a new package through MCP");
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;

    // This source is deliberately outside the configured roots. Both its spec
    // and companion must flow through the normal persistent indexing pipeline.
    let source = fixture.root.join("external-package");
    std::fs::create_dir_all(source.join("scripts"))?;
    std::fs::write(
        source.join("SKILL.md"),
        "---\nid: mcp-created\nname: MCP Created\ndescription: Quasarwidget maintenance\n---\n\n## Rules\n\n- Inspect the quasarwidget before applying changes.\n",
    )?;
    std::fs::write(
        source.join("scripts/check.sh"),
        "echo MCP_INDEX_COMPANION\n",
    )?;
    let response = client.call_tool(
        "index",
        json!({
            "paths": [source],
            "force": true
        }),
    )?;

    assert!(response.is_success(), "index tool should succeed");
    assert!(
        !response.contains_ansi(),
        "Response should not contain ANSI codes"
    );
    assert!(!response.tool_is_error(), "{}", response.raw);
    let indexed: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(indexed["status"], "ok");
    assert_eq!(indexed["indexed"], 1);
    assert_eq!(indexed["package_summary"]["skills_with_companions"], 1);

    // No delay or new server: subsequent requests must observe the commit.
    let searched = client.call_tool("search", json!({"query": "quasarwidget"}))?;
    assert!(!searched.tool_is_error(), "{}", searched.raw);
    let search: Value = serde_json::from_str(searched.tool_text().unwrap())?;
    assert_eq!(search["results"][0]["id"], "mcp-created");

    // Loading still works after the source disappears because indexing archived
    // the complete package, rather than only populating the search index.
    std::fs::rename(&source, fixture.root.join("moved-external-package"))?;
    let response =
        client.call_tool("load", json!({"skill": "mcp-created", "level": "complete"}))?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let loaded: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert!(
        loaded["content"]
            .as_str()
            .unwrap()
            .contains("Inspect the quasarwidget")
    );
    assert_eq!(loaded["assets"][0]["path"], "scripts/check.sh");
    assert_eq!(loaded["assets"][0]["content"], "echo MCP_INDEX_COMPANION\n");

    // A finished MCP indexing request must release its writer lock so the CLI
    // can update the catalog while this same server remains alive.
    let cli_index = fixture.run_ms(&["--robot", "index", "--force"]);
    fixture.assert_success(&cli_index, "CLI index after MCP indexing");
    assert_eq!(cli_index.json()["indexed"], 3);

    client.kill();
    Ok(())
}

#[test]
fn test_mcp_index_rejects_invalid_parameters_and_writer_conflicts() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_index_rejects_invalid")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    fixture.create_skill_in_layer(
        "pending-skill",
        "---\nid: pending-skill\nname: Pending Skill\ndescription: Pending indexing\n---\n\n## Rules\n\n- Verify the pending task.\n",
        "project",
    )?;

    for invalid in [
        json!({"paths": "./skills"}),
        json!({"paths": [123]}),
        json!({"paths": [""]}),
        json!({"force": "true"}),
    ] {
        let response = client.call_tool("index", invalid)?;
        assert!(response.tool_is_error(), "{}", response.raw);
    }
    let writer = ms::search::SearchIndex::open(fixture.ms_root.join("index"))?;
    let response = client.call_tool("index", json!({}))?;
    assert!(
        response.tool_is_error(),
        "a competing writer must fail before persistence"
    );
    let missing = client.call_tool("load", json!({"skill": "pending-skill"}))?;
    assert!(
        missing.tool_is_error(),
        "failed indexing must not persist the pending skill"
    );
    drop(writer);

    // Retry uses configured paths when no override is provided.
    let response = client.call_tool("index", json!({}))?;
    assert!(!response.tool_is_error(), "{}", response.raw);
    let indexed: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(indexed["status"], "ok");
    assert_eq!(indexed["indexed"], 4);
    let loaded = client.call_tool("load", json!({"skill": "pending-skill"}))?;
    assert!(!loaded.tool_is_error(), "{}", loaded.raw);
    let payload: Value = serde_json::from_str(loaded.tool_text().unwrap())?;
    assert!(
        payload["content"]
            .as_str()
            .unwrap()
            .contains("Verify the pending task")
    );
    client.kill();
    Ok(())
}

#[test]
fn test_mcp_index_reports_partial_failure_and_keeps_valid_skills_searchable() -> Result<()> {
    let fixture = setup_mcp_fixture("mcp_index_partial_failure")?;
    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    fixture.create_skill_in_layer(
        "valid-addition",
        "---\nid: valid-addition\nname: Valid Addition\ndescription: Nebulalens repair\n---\n\n## Rules\n\n- Inspect the nebulalens.\n",
        "project",
    )?;
    fixture.create_skill_in_layer("malformed", "---\nname: [unterminated\n---\n", "project")?;

    let response = client.call_tool("index", json!({}))?;
    assert!(
        response.tool_is_error(),
        "partial failures must be visible to the agent"
    );
    let indexed: Value = serde_json::from_str(response.tool_text().unwrap())?;
    assert_eq!(indexed["status"], "partial");
    assert_eq!(indexed["errors"].as_array().unwrap().len(), 1);
    assert!(
        indexed["errors"][0]["path"]
            .as_str()
            .unwrap()
            .contains("malformed")
    );
    let searched = client.call_tool("search", json!({"query": "nebulalens"}))?;
    assert!(!searched.tool_is_error(), "{}", searched.raw);
    let search: Value = serde_json::from_str(searched.tool_text().unwrap())?;
    assert_eq!(search["results"][0]["id"], "valid-addition");

    let _writer = ms::search::SearchIndex::open(fixture.ms_root.join("index"))?;
    client.kill();
    Ok(())
}

/// Regression test for issue #193: a long-lived `ms mcp serve` must not hold
/// the Tantivy writer lock for its lifetime, otherwise `ms index` fails for
/// as long as any agent session is open. The server must keep a read-only
/// handle between requests, acquiring a temporary writer only for indexing.
#[test]
fn test_index_succeeds_while_mcp_server_is_running() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_index_while_serving")?;

    fixture.log_step("Start MCP server and keep it alive");
    let mut client = McpClient::spawn(&fixture, false)?;
    let response = client.initialize()?;
    assert!(response.is_success(), "Initialize should succeed");

    fixture.log_step("Re-index the catalog while the server is running");
    let output = fixture.run_ms(&["--robot", "index", "--force"]);
    fixture.assert_success(&output, "index --force while mcp serve runs");
    let json = output.json();
    assert_eq!(json["status"].as_str(), Some("ok"));
    assert_eq!(json["indexed"].as_u64(), Some(3));

    fixture.log_step("Add a skill and index it incrementally");
    fixture.create_skill_in_layer("rust-lifetimes", SKILL_RUST_TESTING, "project")?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "incremental index while mcp serve runs");

    fixture.log_step("The running server still answers searches");
    let response = client.call_tool("search", json!({ "query": "rust", "limit": 5 }))?;
    assert!(
        response.is_success(),
        "search tool should succeed: {}",
        response.raw
    );

    client.kill();
    fixture.generate_report();
    Ok(())
}

#[test]
fn mcp_inspects_a_new_release_in_an_existing_session() -> Result<()> {
    let mut fixture = setup_mcp_fixture("mcp_release_inspection")?;
    let mut spec = ms::core::SkillSpec::new("release-inspection", "Release inspection");
    spec.metadata.version = "1.0.0".into();
    spec.metadata.description = "Inspect a release across live MCP requests.".into();
    fixture.create_skill_in_layer(
        &spec.metadata.id,
        &ms::core::spec_lens::compile_markdown(&spec),
        "project",
    )?;
    std::fs::write(
        fixture.skills_dirs["project"]
            .join(&spec.metadata.id)
            .join("skill.spec.json"),
        serde_json::to_vec_pretty(&spec)?,
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index first release");

    let mut client = McpClient::spawn(&fixture, false)?;
    client.initialize()?;
    let initial = client.call_tool(
        "version_history",
        json!({"skill": spec.metadata.id,"limit":1}),
    )?;
    let initial: Value = serde_json::from_str(initial.tool_text().unwrap())?;
    assert_eq!(initial["entries"][0]["version"], "1.0.0");

    let release = fixture.run_ms(&[
        "--robot",
        "version",
        "bump",
        &spec.metadata.id,
        "--major",
        "--message",
        "New contract",
        "--breaking",
        "Changed input",
    ]);
    fixture.assert_success(&release, "publish release while MCP reader is active");
    let history = client.call_tool("version_history", json!({"skill": spec.metadata.id}))?;
    let history: Value = serde_json::from_str(history.tool_text().unwrap())?;
    assert_eq!(
        history["entries"][0]["revision"],
        release.json()["revision"]
    );
    assert_eq!(
        history["entries"][0]["breaking_changes"],
        json!(["Changed input"])
    );
    let checked = client.call_tool(
        "version_check",
        json!({"skill": spec.metadata.id, "from": "1.0.0"}),
    )?;
    assert!(!checked.tool_is_error(), "{}", checked.raw);
    let check: Value = serde_json::from_str(checked.tool_text().unwrap())?;
    let expected = fixture.run_ms(&[
        "--robot",
        "version",
        "check",
        &spec.metadata.id,
        "--from",
        "1.0.0",
    ]);
    fixture.assert_success(&expected, "plan a local upgrade");
    assert_eq!(check, expected.json());
    assert_eq!(check["review_steps"], 1);
    assert_eq!(
        check["steps"][0]["breaking_changes"],
        json!(["Changed input"])
    );
    let diff = client.call_tool(
        "version_diff",
        json!({"skill": spec.metadata.id, "from": "v1.0.0"}),
    )?;
    let diff: Value = serde_json::from_str(diff.tool_text().unwrap())?;
    let cli = fixture.run_ms(&[
        "--robot",
        "version",
        "diff",
        &spec.metadata.id,
        "1.0.0",
        "v2.0.0",
    ]);
    fixture.assert_success(&cli, "compare published versions");
    assert_eq!(diff, cli.json());
    assert_eq!(diff["same"], false);
    for (name, input) in [
        (
            "version_check",
            json!({"skill": spec.metadata.id, "from": "HEAD"}),
        ),
        (
            "version_check",
            json!({"skill": spec.metadata.id, "apply": true}),
        ),
        (
            "version_history",
            json!({"skill": spec.metadata.id, "limit": 0}),
        ),
        (
            "version_diff",
            json!({"skill": spec.metadata.id, "from": "8.0.0"}),
        ),
        (
            "version_diff",
            json!({"skill": spec.metadata.id, "from": "HEAD", "approve": true}),
        ),
    ] {
        assert!(client.call_tool(name, input)?.tool_is_error());
    }
    client.kill();
    Ok(())
}
