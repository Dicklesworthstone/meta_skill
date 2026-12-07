use std::fs;

use ms::core::SkillSpec;

use crate::fixture::TestFixture;

#[test]
fn migrate_sets_missing_format_version() {
    let fixture = TestFixture::with_sample_skills("migrate_sets_missing_format_version");
    let skill_id = "rust-error-handling";
    let spec_path = fixture
        .ms_root
        .join("archive/skills/by-id")
        .join(skill_id)
        .join("skill.spec.json");

    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&spec_path).unwrap()).unwrap();
    if let Some(obj) = json.as_object_mut() {
        obj.insert(
            "format_version".to_string(),
            serde_json::Value::String(String::new()),
        );
    }
    fs::write(&spec_path, serde_json::to_string_pretty(&json).unwrap()).unwrap();

    let output = fixture.run_ms(&["migrate", skill_id]);
    assert!(output.success, "migrate failed: {}", output.stderr);

    let updated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&spec_path).unwrap()).unwrap();
    assert_eq!(
        updated["format_version"],
        serde_json::Value::String(SkillSpec::FORMAT_VERSION.to_string())
    );
}

#[test]
fn migration_batch_preflights_all_targets_then_publishes_one_revision() {
    let fixture = TestFixture::with_sample_skills("migrate_atomic_batch");
    let archive = fixture.ms_root.join("archive");
    let repo = git2::Repository::open(&archive).unwrap();
    let head = || repo.head().unwrap().peel_to_commit().unwrap().id();
    let original_head = head();
    let mut ids: Vec<_> = fs::read_dir(archive.join("skills/by-id"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    ids.sort();
    let ids = &ids[..2];
    let paths: Vec<_> = ids
        .iter()
        .map(|id| archive.join("skills/by-id").join(id).join("skill.spec.json"))
        .collect();
    for path in &paths {
        let mut spec: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        spec["format_version"] = "0.9".into();
        fs::write(path, serde_json::to_vec_pretty(&spec).unwrap()).unwrap();
    }
    let before = fs::read(&paths[0]).unwrap();
    let failed = fixture.run_ms(&["migrate", &ids[0], "absent-migration-fixture"]);
    assert!(!failed.success);
    assert_eq!(head(), original_head);
    assert_eq!(fs::read(&paths[0]).unwrap(), before);

    let check = fixture.run_ms(&["migrate", "--check", &ids[0], &ids[1]]);
    assert!(check.success, "{}", check.stderr);
    assert_eq!(head(), original_head);
    assert_eq!(fs::read(&paths[0]).unwrap(), before);
    let done = fixture.run_ms(&["migrate", &ids[0], &ids[1], &ids[0]]);
    assert!(done.success, "{}", done.stderr);
    let commit = repo.find_commit(head()).unwrap();
    assert_eq!(commit.parent_id(0).unwrap(), original_head);
    for path in paths {
        let spec: SkillSpec = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(spec.format_version, SkillSpec::FORMAT_VERSION);
    }
}
