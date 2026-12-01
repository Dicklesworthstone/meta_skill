#![allow(deprecated)]
use assert_cmd::Command;
use tempfile::tempdir;

#[test]
fn compile_works_outside_a_workspace_and_preserves_input_and_prior_output() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("skill.spec.json");
    let output = dir.path().join("SKILL.md");
    let spec = ms::core::spec_lens::parse_markdown(
        "# Compile Test\n\nDescription.\n\n## Rules\n\nKeep this instruction.\n",
    )
    .unwrap();
    let original = serde_json::to_vec(&spec).unwrap();
    std::fs::write(&input, &original).unwrap();
    let expected = ms::core::spec_lens::compile_markdown(&spec);

    let run = |args: &[&str]| {
        Command::cargo_bin("ms")
            .unwrap()
            .current_dir(dir.path())
            .env("MS_ROOT", dir.path().join("absent"))
            .args(args)
            .assert()
    };
    run(&["compile", "skill.spec.json", "-O", "plain"])
        .success()
        .stdout(expected.clone());
    let json = run(&["compile", "skill.spec.json", "-m"]).success();
    let report: serde_json::Value = serde_json::from_slice(&json.get_output().stdout).unwrap();
    assert_eq!(report["markdown"], expected);
    for _ in 0..2 {
        run(&["compile", "skill.spec.json", "--out", "SKILL.md"]).success();
        assert_eq!(std::fs::read_to_string(&output).unwrap(), expected);
    }
    run(&["compile", "skill.spec.json", "--out", "./skill.spec.json"]).failure();
    assert_eq!(std::fs::read(&input).unwrap(), original);
    let mut broken = spec;
    let duplicate = broken.sections[0].blocks[0].clone();
    broken.sections[0].blocks.push(duplicate);
    std::fs::write(&input, serde_json::to_vec(&broken).unwrap()).unwrap();
    run(&["compile", "skill.spec.json", "--out", "SKILL.md"]).failure();
    assert_eq!(std::fs::read_to_string(&output).unwrap(), expected);
    assert!(!dir.path().join("absent").exists());
}

#[test]
fn agent_exports_have_native_frontmatter_and_apply_the_selected_project_context() {
    let dir = tempdir().unwrap();
    let spec = ms::core::spec_lens::parse_markdown(
        "# Format Code\n\nDescription: format source.\n\n## When enabled\n\n::: if file:enabled :::\nONLY_WHEN_ENABLED\n::: endif :::\n\n## Always\n\nALWAYS_VISIBLE\n",
    ).unwrap();
    std::fs::write(
        dir.path().join("skill.spec.json"),
        serde_json::to_vec(&spec).unwrap(),
    )
    .unwrap();
    for target in ["claude", "openai", "cursor"] {
        let run = |extra: &[&str]| {
            Command::cargo_bin("ms")
                .unwrap()
                .current_dir(dir.path())
                .args([
                    "compile",
                    "skill.spec.json",
                    "--target",
                    target,
                    "-O",
                    "plain",
                ])
                .args(extra)
                .assert()
        };
        run(&[]).failure();
        for enabled in [false, true] {
            let context = dir.path().join(format!("{target}-{enabled}"));
            std::fs::create_dir(&context).unwrap();
            if enabled {
                std::fs::write(context.join("enabled"), "").unwrap();
            }
            let result = run(&["--context-dir", context.to_str().unwrap()]).success();
            let md = std::str::from_utf8(&result.get_output().stdout).unwrap();
            let (yaml, body) = md
                .strip_prefix("---\n")
                .unwrap()
                .split_once("\n---\n")
                .unwrap();
            let header: serde_json::Value = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(header["description"], "Description: format source.");
            if target == "cursor" {
                assert_eq!(header["alwaysApply"], false);
            } else {
                assert_eq!(header["name"], "format-code");
            }
            assert!(body.contains("ALWAYS_VISIBLE"));
            assert_eq!(body.contains("ONLY_WHEN_ENABLED"), enabled);
            assert!(!body.contains("::: if"));
        }
    }
}
