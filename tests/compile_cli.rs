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
            let result = run(&[
                "--context-dir",
                context.to_str().unwrap(),
                "--lens",
                "map.json",
            ])
            .success();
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
            let map: ms::core::skill::SpecLensMapping =
                serde_json::from_slice(&std::fs::read(dir.path().join("map.json")).unwrap())
                    .unwrap();
            let gated_id = &spec.sections[0].blocks[0].id;
            let gated = map.blocks.iter().find(|block| &block.block_id == gated_id);
            assert_eq!(gated.is_some(), enabled);
            if let Some(block) = gated {
                let (start, end) = block.byte_range;
                assert_eq!(&md[start as usize..end as usize], "ONLY_WHEN_ENABLED");
            }
        }
    }
}

#[test]
fn exporting_composed_specs_resolves_nested_inputs_and_leaves_files_intact_on_error() {
    let dir = tempdir().unwrap();
    let skill = |id: &str, text: &str| {
        ms::core::spec_lens::parse_markdown(&format!(
            "# {id}\n\nDescription.\n\n## Rules\n\n{text}\n"
        ))
        .unwrap()
    };
    let mut child = skill("child", "CHILD_RULE");
    child.extends = Some("parent".into());
    let mut parent = skill("parent", "PARENT_RULE");
    parent.includes =
        serde_json::from_value(serde_json::json!([{"skill":"common","into":"rules"}])).unwrap();
    let common = skill("common", "COMMON_RULE");
    for spec in [&child, &parent, &common] {
        std::fs::write(
            dir.path().join(format!("{}.json", spec.metadata.id)),
            serde_json::to_vec(spec).unwrap(),
        )
        .unwrap();
    }
    let path = dir.path().join("SKILL.md");
    std::fs::write(&path, "previous").unwrap();
    let export = |args: &[&str]| {
        Command::cargo_bin("ms")
            .unwrap()
            .current_dir(dir.path())
            .args(["compile", "child.json", "--target", "openai"])
            .args(args)
            .assert()
    };
    export(&["--with-spec", "parent.json", "--out", "SKILL.md"]).failure();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous");
    export(&[
        "--with-spec",
        "parent.json",
        "--with-spec",
        "common.json",
        "--out",
        "SKILL.md",
        "--lens",
        "map.json",
    ])
    .success();
    let document = std::fs::read_to_string(path).unwrap();
    let map: ms::core::skill::SpecLensMapping =
        serde_json::from_slice(&std::fs::read(dir.path().join("map.json")).unwrap()).unwrap();
    let mut ids = std::collections::HashSet::new();
    let mut mapped_text = Vec::new();
    for block in &map.blocks {
        assert!(
            ids.insert(&block.block_id),
            "duplicate resolved ID: {}",
            block.block_id
        );
        let (start, end) = block.byte_range;
        mapped_text.push(&document[start as usize..end as usize]);
    }
    mapped_text.sort_unstable();
    assert_eq!(mapped_text, ["CHILD_RULE", "COMMON_RULE", "PARENT_RULE"]);
    let before = std::fs::read(dir.path().join("parent.json")).unwrap();
    export(&[
        "--with-spec",
        "parent.json",
        "--with-spec",
        "common.json",
        "--out",
        "parent.json",
    ])
    .failure();
    assert_eq!(
        std::fs::read(dir.path().join("parent.json")).unwrap(),
        before
    );
    parent.extends = Some("child".into());
    std::fs::write(
        dir.path().join("parent.json"),
        serde_json::to_vec(&parent).unwrap(),
    )
    .unwrap();
    export(&["--with-spec", "parent.json", "--with-spec", "common.json"]).failure();
}

#[test]
fn exported_lens_addresses_the_exact_output_and_respects_file_boundaries() {
    let dir = tempdir().unwrap();
    let spec =
        ms::core::spec_lens::parse_markdown("# Repeated\n\nCafé.\n\n## Rules\n\nCafé.\n").unwrap();
    std::fs::write(
        dir.path().join("input.json"),
        serde_json::to_vec(&spec).unwrap(),
    )
    .unwrap();
    for target in ["generic-md", "openai", "claude", "cursor"] {
        let run = |lens: &str| {
            Command::cargo_bin("ms")
                .unwrap()
                .current_dir(dir.path())
                .args([
                    "compile",
                    "input.json",
                    "--target",
                    target,
                    "--out",
                    "doc",
                    "--lens",
                    lens,
                ])
                .assert()
        };
        run("lens.json").success();
        let mapping: ms::core::skill::SpecLensMapping =
            serde_json::from_slice(&std::fs::read(dir.path().join("lens.json")).unwrap()).unwrap();
        let doc = std::fs::read_to_string(dir.path().join("doc")).unwrap();
        let block = &mapping.blocks[0];
        let (start, end) = block.byte_range;
        assert_eq!(block.block_id, spec.sections[0].blocks[0].id);
        assert!(start as usize > doc.find("## Rules").unwrap());
        assert_eq!(&doc[start as usize..end as usize], "Café.");
        run("./doc").failure();
        run("./input.json").failure();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("doc")).unwrap(),
            doc
        );
    }
}
