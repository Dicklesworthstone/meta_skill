#![allow(deprecated)]
use assert_cmd::Command;

#[test]
fn canonical_files_can_be_compared_before_initializing_a_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("absent");
    let mut spec = ms::core::spec_lens::parse_markdown(
        "# Review\n\nDescription.\n\n## Rules\n\nRead the report.\n",
    )
    .unwrap();
    let write = |name: &str, content| std::fs::write(dir.path().join(name), content).unwrap();
    write("before.json", serde_json::to_vec(&spec).unwrap());
    spec.sections[0].blocks[0].content = "Read the updated report.".into();
    write("after.json", serde_json::to_vec(&spec).unwrap());

    let compare = |extra: &[&str]| {
        Command::cargo_bin("ms")
            .unwrap()
            .current_dir(dir.path())
            .env("MS_ROOT", &workspace)
            .args(["--robot", "diff", "before.json", "after.json"])
            .args(extra)
            .assert()
    };
    let result = compare(&["--semantic"]).success();
    let json: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(
        json["differences"],
        serde_json::json!(["sections[0].blocks[0].content differs"])
    );
    let result = compare(&["--structure-only"]).success();
    let json: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(json["same"], true);
    write("after.json", b"malformed".to_vec());
    compare(&[]).failure();
    assert!(!workspace.exists());
}
