use crate::fixture::TestFixture;
use fsqlite::compat::RowExt;
use ms::storage::Database;

fn probe_values(db: &Database) -> String {
    db.conn()
        .query("SELECT value FROM backup_probe ORDER BY id")
        .unwrap()
        .iter()
        .map(|row| row.get_typed::<String>(0).unwrap())
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn database_snapshot_contains_committed_wal_without_live_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let source = Database::open(temp.path().join("source.db")).unwrap();
    source
        .conn()
        .execute_batch(
            "CREATE TABLE backup_probe(id INTEGER PRIMARY KEY, value TEXT NOT NULL); \
             INSERT INTO backup_probe VALUES (1, 'before');",
        )
        .unwrap();
    let snapshot = temp.path().join("snapshot's.db");
    source.snapshot_to(&snapshot).unwrap();
    assert!(!temp.path().join("snapshot's.db-wal").exists());
    assert!(!temp.path().join("snapshot's.db-shm").exists());
    source
        .conn()
        .execute("INSERT INTO backup_probe VALUES (2, 'after')")
        .unwrap();
    let restored = Database::open(&snapshot).unwrap();
    assert_eq!(probe_values(&restored), "before");
    assert_eq!(probe_values(&source), "before,after");
    drop(restored);

    let occupied = temp.path().join("occupied.db");
    std::fs::write(&occupied, b"keep existing destination").unwrap();
    assert!(source.snapshot_to(&occupied).is_err());
    assert_eq!(
        std::fs::read(occupied).unwrap(),
        b"keep existing destination"
    );
}

#[test]
fn backup_create_and_restore_roundtrip() {
    let fixture = TestFixture::new("backup_roundtrip");
    let init = fixture.init();
    assert!(init.success, "init failed: {}", init.stderr);

    let original_config = std::fs::read_to_string(&fixture.config_path).expect("read config");

    let backup = fixture.run_ms(&["--robot", "backup", "create", "--id", "roundtrip"]);
    assert!(backup.success, "backup create failed: {}", backup.stderr);

    let backup_dir = fixture.ms_root.join("backups").join("roundtrip");
    assert!(backup_dir.exists(), "backup dir missing");

    std::fs::write(&fixture.config_path, "changed = true\n").expect("write config");

    let restore = fixture.run_ms(&["--robot", "backup", "restore", "roundtrip", "--approve"]);
    assert!(restore.success, "backup restore failed: {}", restore.stderr);

    let restored_config =
        std::fs::read_to_string(&fixture.config_path).expect("read restored config");
    assert_eq!(restored_config, original_config);
}

#[test]
fn backup_restore_missing_id_errors() {
    let fixture = TestFixture::new("backup_missing_id");
    let init = fixture.init();
    assert!(init.success, "init failed: {}", init.stderr);

    let restore = fixture.run_ms(&["--robot", "backup", "restore", "missing", "--approve"]);
    assert!(!restore.success, "restore should fail for missing backup");
    assert!(restore.stdout.contains("\"error\""));
}

#[test]
fn backup_restore_replaces_corrupt_live_state_and_retains_displaced_generation() {
    let fixture = TestFixture::new("backup_coherent_generation");
    let init = fixture.init();
    assert!(init.success, "init failed: {}", init.stderr);
    let db_path = fixture.ms_root.join("ms.db");
    {
        let db = Database::open(&db_path).unwrap();
        db.conn()
            .execute_batch(
                "CREATE TABLE backup_probe(id INTEGER PRIMARY KEY, value TEXT NOT NULL); \
                 INSERT INTO backup_probe VALUES (1, 'before');",
            )
            .unwrap();
    }
    let archive_marker = fixture.ms_root.join("archive/backup-marker");
    std::fs::write(&archive_marker, b"before").unwrap();
    let original_config = std::fs::read(&fixture.config_path).unwrap();
    let backup = fixture.run_ms(&["--robot", "backup", "create", "--id", "coherent"]);
    assert!(backup.success, "backup failed: {}", backup.stderr);
    let manifest: serde_json::Value = serde_json::from_str(&backup.stdout).unwrap();
    assert_eq!(manifest["format_version"], 2);
    assert!(manifest["entries"].as_array().unwrap().iter().all(|entry| {
        entry["name"] != "ms.db-wal"
            && entry["name"] != "ms.db-shm"
            && entry["sha256"]
                .as_str()
                .is_some_and(|hash| hash.len() == 64)
    }));

    // The current stores are deliberately unusable. Restore must not load
    // config, open this DB, or replay this newer journal before replacement.
    std::fs::write(&fixture.config_path, "[malformed config").unwrap();
    std::fs::write(&db_path, b"corrupt live database").unwrap();
    std::fs::write(fixture.ms_root.join("ms.db-wal"), b"stale WAL").unwrap();
    std::fs::write(fixture.ms_root.join("ms.db-shm"), b"stale SHM").unwrap();
    std::fs::write(&archive_marker, b"after").unwrap();
    std::fs::write(fixture.ms_root.join("archive/newer-file"), b"after").unwrap();
    std::fs::create_dir_all(fixture.ms_root.join("tx")).unwrap();
    std::fs::write(
        fixture.ms_root.join("tx/newer.json"),
        b"invalid newer intent",
    )
    .unwrap();
    std::fs::write(
        fixture.ms_root.join("pending-feedback.json"),
        b"invalid newer feedback",
    )
    .unwrap();

    let restored = fixture.run_ms(&["--robot", "backup", "restore", "coherent", "--approve"]);
    assert!(
        restored.success,
        "restore failed: {}\n{}",
        restored.stderr, restored.stdout
    );
    let result: serde_json::Value = serde_json::from_str(&restored.stdout).unwrap();
    let retained = std::path::Path::new(result["retained_generation"].as_str().unwrap());
    assert_eq!(
        std::fs::read(&fixture.config_path).unwrap(),
        original_config
    );
    assert_eq!(std::fs::read(&archive_marker).unwrap(), b"before");
    assert!(!fixture.ms_root.join("archive/newer-file").exists());
    assert!(!fixture.ms_root.join("tx/newer.json").exists());
    assert!(!fixture.ms_root.join("pending-feedback.json").exists());
    assert!(!fixture.ms_root.join("ms.db-wal").exists());
    assert!(!fixture.ms_root.join("ms.db-shm").exists());
    assert!(!fixture.ms_root.join("restore.pending.json").exists());
    assert_eq!(
        std::fs::read(retained.join("previous/ms.db-wal")).unwrap(),
        b"stale WAL"
    );
    assert_eq!(
        std::fs::read(retained.join("previous/archive/newer-file")).unwrap(),
        b"after"
    );
    assert!(retained.join("completed.json").exists());
    let db = Database::open(&db_path).unwrap();
    assert_eq!(probe_values(&db), "before");
}

#[test]
fn backup_restore_refuses_live_connections_and_succeeds_after_they_close() {
    let fixture = TestFixture::new("backup_live_connection");
    assert!(fixture.init().success);
    let backup = fixture.run_ms(&["--robot", "backup", "create", "--id", "live"]);
    assert!(backup.success, "backup failed: {}", backup.stderr);
    let original_config = std::fs::read(&fixture.config_path).unwrap();
    for readonly in [false, true] {
        let db = if readonly {
            Database::open_readonly(fixture.ms_root.join("ms.db"))
        } else {
            Database::open(fixture.ms_root.join("ms.db"))
        }
        .unwrap();
        let refused = fixture.run_ms(&["--robot", "backup", "restore", "live", "--approve"]);
        assert!(!refused.success);
        assert!(
            refused
                .stdout
                .contains("another database connection is open"),
            "{}",
            refused.stdout
        );
        assert!(!fixture.ms_root.join("restore.pending.json").exists());
        assert_eq!(
            std::fs::read(&fixture.config_path).unwrap(),
            original_config
        );
        assert_eq!(db.schema_version(), ms::storage::migrations::SCHEMA_VERSION);
        drop(db);
    }
    let restored = fixture.run_ms(&["--robot", "backup", "restore", "live", "--approve"]);
    assert!(
        restored.success,
        "restore failed: {}\n{}",
        restored.stderr, restored.stdout
    );
}

#[test]
fn backup_restore_reports_missing_database_without_leaving_pending_marker() {
    let fixture = TestFixture::new("backup_missing_live_database");
    assert!(fixture.init().success);
    let backup = fixture.run_ms(&["--robot", "backup", "create", "--id", "missing-db"]);
    assert!(backup.success, "backup failed: {}", backup.stderr);
    let db = fixture.ms_root.join("ms.db");
    let retained = fixture.ms_root.join("retained-original.db");
    std::fs::rename(&db, &retained).unwrap();
    let restored = fixture.run_ms(&["--robot", "backup", "restore", "missing-db", "--approve"]);
    assert!(!restored.success);
    assert!(
        restored
            .stdout
            .contains("cannot safely restore a missing live database")
    );
    assert!(!db.exists());
    assert!(retained.exists());
    assert!(!fixture.ms_root.join("restore.pending.json").exists());
}
