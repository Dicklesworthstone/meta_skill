//! Reconcile a real tracked load with a structured CASS export.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use ms::error::Result;
use serde_json::{Value, json};

use super::fixture::E2EFixture;

fn run(fixture: &mut E2EFixture, args: &[&str]) -> Value {
    let cass = fixture.root.join("fixture-cass");
    let output = fixture.run_ms_with_env(args, &[("MS_CASS_PATH", cass.to_str().unwrap())]);
    fixture.assert_success(&output, &args.join(" "));
    output.json()
}

fn shell(id: &str, command: &str) -> Value {
    json!({"role":"assistant","tool_calls":[{"id":id,"name":"Bash","arguments":{"command":command}}]})
}

fn result(id: &str, content: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":content})
}

#[test]
fn reconcile_previews_then_records_exactly_once_and_rejects_conflicts() -> Result<()> {
    let mut fixture = E2EFixture::new("feedback_reconcile");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    let cass = fixture.root.join("fixture-cass");
    fs::write(
        &cass,
        r#"#!/bin/sh
case "$1" in
    --version) echo 'cass 0.9.0' ;;
    search) echo '{"hits":[{"source_path":"/sessions/receipt-session.jsonl"}],"_meta":{"next_cursor":null}}' ;;
    export)
        test "$2" = /sessions/receipt-session.jsonl || exit 3
        echo export >> exported
        cat transcript.json ;;
    *) exit 4 ;;
esac
"#,
    )?;
    fs::set_permissions(&cass, fs::Permissions::from_mode(0o755))?;
    fixture.create_skill("verify-build", "---\nname: Verify Build\ndescription: Verify the build\n---\n\n# Verify Build\n\nRun cargo test.\n")?;
    run(&mut fixture, &["--robot", "index"]);
    let receipt = run(
        &mut fixture,
        &[
            "--robot",
            "load",
            "verify-build",
            "--session",
            "receipt-session",
        ],
    );
    let id = receipt["data"]["usage_id"].as_str().unwrap();
    let args = ["--robot", "feedback", "reconcile", "--usage", id, "--apply"];
    let report = ["--robot", "feedback", "effectiveness", "verify-build"];
    let transcript = fixture.root.join("transcript.json");
    let marks = fixture.ms_root.join("session_marks.json");
    fs::write(
        &marks,
        json!([{"session_id":"/sessions/receipt-session.jsonl",
        "mark_type":"ignore","topics":[],"marked_at":"2025-01-01"}])
        .to_string(),
    )?;
    assert_eq!(run(&mut fixture, &args)["status"], "inconclusive");
    assert!(!fixture.root.join("exported").exists());
    fs::write(marks, "[]")?;

    let mut turns = vec![
        shell(
            "load",
            "ms --robot load verify-build --session receipt-session",
        ),
        result("load", &receipt.to_string()),
        shell("t1", "cargo test"),
        result(
            "t1",
            "Process exited with code 101\nOutput:\nprivate test detail\ntest result: FAILED. 0 passed; 1 failed",
        ),
    ];
    fs::write(&transcript, serde_json::to_vec(&turns)?)?;
    let failure = run(&mut fixture, &args[..5]);
    assert_eq!(failure["status"], "preview");
    assert_eq!(failure["success"], false);
    assert!(!failure.to_string().contains("private test detail"));
    assert_eq!(
        run(&mut fixture, &report)["report"]["recent_uses"][0]["outcome"],
        "unknown"
    );

    turns.extend([
        shell("retry", "cargo test"),
        result("retry", "Process running with session ID 91"),
        json!({"role":"assistant","tool_calls":[{"id":"poll","name":"write_stdin","arguments":{"session_id":91,"chars":""}}]}),
    ]);
    fs::write(&transcript, serde_json::to_vec(&turns)?)?;
    let pending = run(&mut fixture, &args);
    assert_eq!(pending["status"], "inconclusive");
    assert_eq!(pending["recorded"], false);
    turns.extend([
        result("poll", "Process exited with code 0\nOutput:\ndone"),
        json!({"role":"user","content":"Start another task"}),
        shell("different", "pytest"),
        result("different", "Exit code: 1"),
    ]);
    fs::write(&transcript, serde_json::to_vec(&turns)?)?;
    let applied = run(&mut fixture, &args);
    assert_eq!(applied["status"], "recorded");
    assert_eq!(applied["success"], true);
    assert_eq!(applied["replayed"], false);
    assert_eq!(
        applied["checks"],
        json!([{"runner":"cargo test","call_message":4,"result_message":7,"success":true}])
    );
    assert_eq!(run(&mut fixture, &args)["replayed"], true);

    fs::write(&transcript, serde_json::to_vec(&turns[..4])?)?;
    let conflict = fixture.run_ms_with_env(&args, &[("MS_CASS_PATH", cass.to_str().unwrap())]);
    assert!(!conflict.success);
    assert_eq!(
        run(&mut fixture, &report)["report"]["recent_uses"][0]["outcome"],
        "success"
    );
    Ok(())
}
