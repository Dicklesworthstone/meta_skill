//! Collective planning delivers independent, bounded contexts without learning writes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use ms::core::overlay::{OverlayModification, SkillOverlay};
use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
use ms::error::Result;
use serde_json::{Value, json};

use super::fixture::E2EFixture;

const LEARNING_FILES: [&str; 5] = [
    "contextual_bandit.json",
    "bandit.json",
    "suggestion_tracking.json",
    "cooldowns.json",
    "pending-feedback.json",
];

fn source(id: &str, blocks: &[(&str, BlockType, &str)]) -> SkillSpec {
    let mut spec = SkillSpec::new(id, id);
    spec.metadata.description = "Collective packing source".into();
    spec.sections.push(SkillSection {
        id: "guidance".into(),
        title: "Guidance".into(),
        blocks: blocks
            .iter()
            .map(|(id, kind, content)| SkillBlock {
                id: (*id).into(),
                block_type: kind.clone(),
                content: (*content).into(),
            })
            .collect(),
    });
    spec
}

fn fixture(name: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(name);
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "initialize swarm fixture");
    let foundation = source(
        "swarm-foundation",
        &[
            (
                "policy-foundation",
                BlockType::Rule,
                "SWARM_FOUNDATION_POLICY",
            ),
            (
                "foundation-rule",
                BlockType::Rule,
                "SWARM_FOUNDATION_OVERVIEW\nDetailed provider guidance.",
            ),
        ],
    );
    let parent = source(
        "swarm-parent",
        &[("inherited-review", BlockType::Rule, "SWARM_OLD_REVIEW")],
    );
    let mut work = source(
        "swarm-work",
        &[
            ("policy-boundary", BlockType::Rule, "SWARM_LOCAL_POLICY"),
            ("decision", BlockType::Text, "SWARM_LEADER_OVERVIEW"),
            ("preflight", BlockType::Command, "SWARM_PREFLIGHT"),
            (
                "apply",
                BlockType::Command,
                "::: requires preflight :::\nSWARM_APPLY",
            ),
            ("example", BlockType::Code, "SWARM_WORKER_EXAMPLE"),
            ("hazard", BlockType::Pitfall, "SWARM_PITFALL"),
            (
                "inactive",
                BlockType::Command,
                "::: if file:missing-swarm.flag :::\nSWARM_INACTIVE\n::: endif :::",
            ),
        ],
    );
    work.extends = Some("swarm-parent".into());
    work.metadata.requires = vec!["swarm-runtime-alias".into()];
    work.metadata.tags = vec!["swarm".into()];
    let mut review = source(
        "swarm-review",
        &[
            ("policy-review", BlockType::Rule, "SWARM_REVIEW_POLICY"),
            ("review-check", BlockType::Rule, "SWARM_REVIEW_CHECK"),
        ],
    );
    review.metadata.requires = vec!["swarm-runtime-alias".into()];
    review.metadata.tags = vec!["swarm".into()];
    for spec in [foundation, parent, work, review] {
        fixture.create_skill(
            &spec.metadata.id,
            &ms::core::spec_lens::compile_markdown(&spec),
        )?;
        fs::write(
            fixture.skills_dirs["project"]
                .join(&spec.metadata.id)
                .join("skill.spec.json"),
            serde_json::to_vec_pretty(&spec)?,
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index swarm source specs");
    let alias = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "swarm-runtime-alias",
        "--target",
        "swarm-foundation",
    ]);
    fixture.assert_success(&alias, "name shared prerequisite");
    let overlays = fixture.ms_root.join("overlays");
    fs::create_dir_all(&overlays)?;
    fs::write(
        overlays.join("swarm.json"),
        serde_json::to_vec_pretty(&SkillOverlay {
            id: "swarm-overlay".into(),
            skill_id: "swarm-work".into(),
            priority: 1,
            conditions: vec![],
            modifications: vec![OverlayModification::ReplaceBlock {
                block_id: "inherited-review".into(),
                content: "SWARM_EFFECTIVE_REVIEW".into(),
            }],
        })?,
    )?;
    // A pending recommendation is deliberately present: planning must not
    // settle it as ignored or create another exposure round.
    let suggested = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "swarm",
        "--ignore-cooldowns",
        "--no-bandit",
    ]);
    fixture.assert_success(&suggested, "seed pending recommendation round");
    Ok(fixture)
}

fn learning_state(fixture: &E2EFixture) -> Vec<Option<Vec<u8>>> {
    LEARNING_FILES
        .iter()
        .map(|path| fs::read(fixture.ms_root.join(path)).ok())
        .collect()
}

fn cli_plan(fixture: &mut E2EFixture, options: &[&str]) -> Value {
    let mut args = vec![
        "--robot",
        "suggest",
        "--for-ntm",
        "--domain",
        "swarm",
        "--budget",
        "600",
        "--max-per-group",
        "8",
        "--ignore-cooldowns",
        "--no-bandit",
    ];
    args.extend_from_slice(options);
    let result = fixture.run_ms(&args);
    fixture.assert_success(&result, "plan complementary swarm packs");
    result.json()["swarm_plan"].clone()
}

fn assert_closed_plan(plan: &Value) {
    let budget = plan["budget_per_agent"].as_u64().unwrap() as usize;
    let mut unique = BTreeSet::new();
    let mut copies = 0;
    let mut total = 0;
    for agent in plan["agents"].as_array().unwrap() {
        let content = agent["content"].as_str().unwrap();
        let tokens = agent["token_estimate"].as_u64().unwrap() as usize;
        assert_eq!(tokens, content.len().div_ceil(4));
        assert!(tokens <= budget);
        total += tokens;
        let mut local = BTreeSet::new();
        for slice in agent["slices"].as_array().unwrap() {
            let key = (
                slice["skill_id"].as_str().unwrap(),
                slice["slice_id"].as_str().unwrap(),
            );
            assert!(local.insert(key), "duplicate slice in one agent");
            unique.insert(key);
            copies += 1;
        }
        for assignment in agent["assignments"].as_array().unwrap() {
            assert_ne!(
                assignment["skill_id"], "swarm-foundation",
                "generated prerequisite overviews are not roots"
            );
            assert!(local.contains(&(
                assignment["skill_id"].as_str().unwrap(),
                assignment["slice_id"].as_str().unwrap()
            )));
        }
        if local.iter().any(|(source, _)| *source == "swarm-work") {
            assert!(content.contains("SWARM_LOCAL_POLICY"));
            assert!(content.contains("SWARM_FOUNDATION_POLICY"));
            assert!(content.contains("SWARM_FOUNDATION_OVERVIEW"));
        }
        if local.iter().any(|(source, _)| *source == "swarm-review") {
            assert!(content.contains("SWARM_REVIEW_POLICY"));
            assert!(content.contains("SWARM_FOUNDATION_POLICY"));
        }
        if local.contains(&("swarm-work", "apply")) {
            assert!(local.contains(&("swarm-work", "preflight")));
            assert!(content.find("SWARM_PREFLIGHT") < content.find("SWARM_APPLY"));
        }
        assert!(!content.contains("SWARM_INACTIVE"));
        assert!(!content.contains("SWARM_OLD_REVIEW"));
        assert!(!content.contains("swarm-runtime-alias"));
    }
    assert_eq!(plan["total_tokens"], total);
    assert_eq!(plan["unique_slice_count"], unique.len());
    assert_eq!(plan["duplicated_slice_count"], copies - unique.len());
}

#[test]
fn swarm_packs_are_complementary_closed_and_deterministic_previews() -> Result<()> {
    let mut fixture = fixture("swarm_closed_previews")?;
    let before = learning_state(&fixture);
    let plan = cli_plan(&mut fixture, &["--limit", "1", "--discover"]);
    assert_closed_plan(&plan);
    assert_eq!(plan["agent_count"], 3);
    assert_eq!(plan["agents"][0]["role"], "leader");
    assert_eq!(plan["agents"][1]["role"], "worker");
    assert_eq!(plan["agents"][2]["role"], "reviewer");
    assert!(
        plan["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|agent| !agent["slices"].as_array().unwrap().is_empty())
    );
    let content: String = plan["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["content"].as_str().unwrap())
        .collect();
    assert!(content.contains("SWARM_EFFECTIVE_REVIEW"));
    let assignments: Vec<_> = plan["agents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|agent| agent["assignments"].as_array().unwrap())
        .map(Value::to_string)
        .collect();
    assert_eq!(
        assignments.len(),
        assignments.iter().collect::<BTreeSet<_>>().len()
    );
    assert_eq!(
        plan,
        cli_plan(&mut fixture, &["--limit", "1", "--discover"])
    );
    assert_eq!(before, learning_state(&fixture));
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    for source in ["swarm-work", "swarm-review", "swarm-foundation"] {
        assert_eq!(db.count_skill_usage(source)?, 0);
        assert_eq!(db.count_skill_feedback(source)?, 0);
    }
    Ok(())
}

#[test]
fn unavailable_favorite_cannot_take_the_only_swarm_source_slot() -> Result<()> {
    let mut fixture = fixture("swarm_eligible_source")?;
    fixture.create_skill(
        "blocked",
        "---\nid: blocked\nname: Blocked\ndescription: Unavailable source\ntags: [swarm]\nrequires: [bin:ms-unavailable-swarm-tool-a1bf3]\n---\n\n# Blocked\n\n## Rules\n\nUNAVAILABLE_SOURCE\n",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index unavailable source");
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("blocked", "favorite")?;
    drop(db);
    let before = learning_state(&fixture);
    let plan = cli_plan(&mut fixture, &["--limit", "1"]);
    assert!(plan["unique_slice_count"].as_u64().unwrap() > 0, "{plan}");
    assert!(!plan.to_string().contains("UNAVAILABLE_SOURCE"));
    assert_eq!(before, learning_state(&fixture));
    Ok(())
}

#[test]
fn swarm_objectives_and_replication_change_real_assignments() -> Result<()> {
    let mut fixture = fixture("swarm_objectives")?;
    let coverage = cli_plan(&mut fixture, &[]);
    let compact = cli_plan(&mut fixture, &["--objective", "redundancy-min"]);
    assert_closed_plan(&compact);
    assert!(
        compact["duplicated_slice_count"].as_u64() < coverage["duplicated_slice_count"].as_u64()
    );
    for options in [
        vec!["--replicate-pitfalls"],
        vec!["--objective", "safety_first"],
    ] {
        let safety = cli_plan(&mut fixture, &options);
        assert_closed_plan(&safety);
        assert!(
            safety["agents"]
                .as_array()
                .unwrap()
                .iter()
                .all(|agent| agent["content"].as_str().unwrap().contains("SWARM_PITFALL"))
        );
    }
    for options in [
        vec!["--for-ntm", "--budget", "1"],
        vec!["--for-ntm", "--agents", "0"],
        vec!["--for-ntm", "--load"],
        vec!["--for-ntm", "--reset-bandit"],
        vec!["--for-ntm", "--replicate-pitfalls", "--max-per-group", "1"],
    ] {
        let mut args = vec![
            "--robot",
            "suggest",
            "--domain",
            "swarm",
            "--ignore-cooldowns",
        ];
        args.extend(options);
        let result = fixture.run_ms(&args);
        assert!(
            !result.success,
            "invalid swarm constraints must fail: {}",
            result.stdout
        );
    }
    Ok(())
}

#[test]
fn mcp_swarm_preview_matches_cli_and_repeats_without_state_changes() -> Result<()> {
    let mut fixture = fixture("swarm_mcp_parity")?;
    let expected = cli_plan(&mut fixture, &["--limit", "1", "--discover"]);
    let before = learning_state(&fixture);
    let mut child = Command::new(env!("CARGO_BIN_EXE_ms"))
        .args(["mcp", "serve"])
        .env("HOME", &fixture.root)
        .env("MS_ROOT", &fixture.ms_root)
        .env("MS_CONFIG", &fixture.config_path)
        .env("MS_PLAIN_OUTPUT", "1")
        .env_remove("MS_SESSION_ID")
        .current_dir(&fixture.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let args = json!({"for_ntm": true, "domain": "swarm", "budget": 600, "max_per_group": 8, "ignore_cooldowns": true, "no_bandit": true, "discover": true, "limit": 1, "threshold": 0});
    let messages = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05", "clientInfo": {"name": "swarm-test", "version": "1"}, "capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "suggest", "arguments": args}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "suggest", "arguments": args}}),
    ];
    {
        let mut stdin = child.stdin.take().unwrap();
        for message in messages {
            writeln!(stdin, "{message}")?;
        }
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let responses: BTreeMap<_, Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter_map(|response| response["id"].as_u64().map(|id| (id, response)))
        .collect();
    for id in [2, 3] {
        let response = &responses[&id];
        assert_ne!(response["result"]["isError"], true, "{response}");
        let data: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())?;
        assert_eq!(data["swarm_plan"], expected);
    }
    assert_eq!(before, learning_state(&fixture));
    Ok(())
}
