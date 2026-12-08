//! Database migrations

use crate::storage::conn::Connection;

use crate::error::{MsError, Result};

const MIGRATIONS: [&str; 16] = [
    include_str!("../../migrations/001_initial_schema.sql"),
    include_str!("../../migrations/002_add_fts.sql"),
    include_str!("../../migrations/003_add_vectors.sql"),
    include_str!("../../migrations/004_add_acip_quarantine.sql"),
    include_str!("../../migrations/005_add_acip_quarantine_reviews.sql"),
    include_str!("../../migrations/006_add_embedding_metadata.sql"),
    include_str!("../../migrations/007_add_session_quality.sql"),
    include_str!("../../migrations/008_add_skill_experiment_events.sql"),
    include_str!("../../migrations/009_add_skill_feedback.sql"),
    include_str!("../../migrations/010_add_resolution_cache.sql"),
    include_str!("../../migrations/011_add_user_preferences.sql"),
    include_str!("../../migrations/012_add_resolution_warnings.sql"),
    include_str!("../../migrations/013_fix_fts.sql"),
    include_str!("../../migrations/014_add_skill_origins.sql"),
    include_str!("../../migrations/015_add_usage_receipts.sql"),
    include_str!("../../migrations/016_add_rule_observations.sql"),
];

pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// Run all migrations on the database
pub fn run_migrations(conn: &Connection) -> Result<u32> {
    use fsqlite::compat::RowExt;

    let current_version: u32 = conn
        .query_row("PRAGMA user_version;")
        .and_then(|row| row.get_typed::<u32>(0))
        .map_err(|err| MsError::TransactionFailed(err.to_string()))?;

    if current_version == 0 {
        // The initial migration enables foreign keys. SQLite ignores that
        // pragma inside a transaction, so preserve it before opening one.
        conn.execute("PRAGMA foreign_keys = ON;").map_err(|err| {
            MsError::TransactionFailed(format!("failed to enable foreign keys: {err}"))
        })?;
    }

    for (idx, sql) in MIGRATIONS.iter().enumerate() {
        let target_version = (idx + 1) as u32;
        if current_version >= target_version {
            continue;
        }

        apply_migration(conn, target_version, sql)?;
    }

    Ok(SCHEMA_VERSION)
}

/// Keep a schema batch and its version in the same commit. In particular,
/// interrupted ALTER batches must not strand a database at the old version
/// with columns already added: replaying such a migration cannot succeed.
fn apply_migration(conn: &Connection, target_version: u32, sql: &str) -> Result<()> {
    conn.begin_transaction().map_err(|err| {
        MsError::TransactionFailed(format!("failed to begin migration {target_version}: {err}"))
    })?;
    let result = (|| -> Result<()> {
        conn.execute_batch(sql).map_err(|err| {
            MsError::TransactionFailed(format!("migration {target_version} failed: {err}"))
        })?;
        // fsqlite has no `pragma_update` analogue; PRAGMA writes are issued as
        // plain SQL statements through `execute`. This matches how the rest of
        // the fsqlite ecosystem (beads_rust, frankensearch) sets user_version.
        conn.execute(&format!("PRAGMA user_version = {target_version}"))
            .map_err(|err| {
                MsError::TransactionFailed(format!(
                    "failed to set user_version {target_version}: {err}"
                ))
            })?;
        conn.commit_transaction().map_err(|err| {
            MsError::TransactionFailed(format!(
                "failed to commit migration {target_version}: {err}"
            ))
        })?;
        Ok(())
    })();

    if let Err(err) = result {
        // A failed COMMIT can leave its transaction open (for example, a
        // deferred foreign-key violation). Roll back that path as well.
        return match conn.rollback_transaction() {
            Ok(()) => Err(err),
            Err(rollback) => Err(MsError::TransactionFailed(format!(
                "{err}; migration {target_version} rollback failed: {rollback}"
            ))),
        };
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_user_version(conn: &Connection) -> u32 {
        use fsqlite::compat::RowExt;
        conn.query_row("PRAGMA user_version;")
            .and_then(|row| row.get_typed::<u32>(0))
            .unwrap()
    }

    // =========================================================================
    // SCHEMA_VERSION tests
    // =========================================================================

    #[test]
    fn schema_version_matches_migrations_count() {
        assert_eq!(SCHEMA_VERSION, MIGRATIONS.len() as u32);
    }

    #[test]
    fn schema_version_is_16() {
        assert_eq!(SCHEMA_VERSION, 16);
    }

    #[test]
    fn receipt_migration_preserves_legacy_usage_without_inventing_attribution() {
        let conn = Connection::open(":memory:").unwrap();
        for sql in &MIGRATIONS[..14] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO skills (id, name, description, source_path, source_layer, content_hash,
                body, metadata_json, assets_json, token_count, quality_score, indexed_at, modified_at)
             VALUES ('legacy', 'Legacy', 'Retained history', '/legacy', 'project', 'hash',
                'body', '{}', '{}', 1, 0.5, '2026-01-01', '2026-01-01');
             INSERT INTO skill_usage (id, skill_id, used_at, disclosure_level, success_signal)
             VALUES (42, 'legacy', '2026-01-02', 2, 1);
             PRAGMA user_version = 14;",
        ).unwrap();

        assert_eq!(run_migrations(&conn).unwrap(), 16);
        assert_eq!(
            count_via_query(
                &conn,
                "SELECT count(*) FROM skill_usage WHERE id = 42 AND success_signal = 1"
            ),
            1
        );
        assert_eq!(
            count_via_query(&conn, "SELECT count(*) FROM skill_usage_receipts"),
            0
        );
        assert_eq!(run_migrations(&conn).unwrap(), 16);
        assert_eq!(
            count_via_query(&conn, "SELECT count(*) FROM skill_usage_receipts"),
            0
        );
    }

    #[test]
    fn rule_migration_preserves_legacy_records_without_inventing_exposure() {
        let conn = Connection::open(":memory:").unwrap();
        for sql in &MIGRATIONS[..15] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO skills (id, name, description, source_path, source_layer, content_hash,
                body, metadata_json, assets_json, token_count, quality_score, indexed_at, modified_at)
             VALUES ('legacy', 'Legacy', 'Retained history', '/legacy', 'project', 'hash',
                'body', '{}', '{}', 1, 0.5, '2026-01-01', '2026-01-01');
             INSERT INTO skill_usage (id, skill_id, used_at, disclosure_level, success_signal)
             VALUES (42, 'legacy', '2026-01-02', 4, 1);
             INSERT INTO skill_usage_receipts (id, usage_id, skill_id, session_id)
             VALUES ('receipt', 42, 'legacy', 'agent');
             INSERT INTO rule_outcomes (id, skill_id, rule_id, session_id, followed, outcome, created_at)
             VALUES ('old-outcome', 'legacy', 'rule', 'agent', 1, 'true', '2026-01-02');
             INSERT INTO skill_rules (skill_id, rule_id, strength, updated_at)
             VALUES ('legacy', 'rule', 0.9, '2026-01-02');
             PRAGMA user_version = 15;",
        ).unwrap();

        assert_eq!(run_migrations(&conn).unwrap(), 16);
        assert_eq!(
            count_via_query(
                &conn,
                "SELECT count(*) FROM skill_usage_receipts WHERE rule_exposures_json IS NULL"
            ),
            1,
        );
        assert_eq!(
            count_via_query(
                &conn,
                "SELECT count(*) FROM rule_outcomes WHERE usage_receipt_id IS NULL AND content_hash IS NULL"
            ),
            1,
        );
        assert_eq!(
            count_via_query(
                &conn,
                "SELECT count(*) FROM skill_rules WHERE strength = 0.9 AND content_hash IS NULL AND sample_count = 0"
            ),
            1,
        );
        assert_eq!(run_migrations(&conn).unwrap(), 16);
    }

    fn version_fifteen_database(path: &std::path::Path) -> Connection {
        let conn = Connection::open(path.to_string_lossy().into_owned()).unwrap();
        conn.execute("PRAGMA foreign_keys = ON;").unwrap();
        for (idx, sql) in MIGRATIONS[..15].iter().enumerate() {
            apply_migration(&conn, (idx + 1) as u32, sql).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO skills (id, name, description, source_path, source_layer, content_hash,
                body, metadata_json, assets_json, token_count, quality_score, indexed_at, modified_at)
             VALUES ('survivor', 'Survivor', 'Preserved history', '/survivor', 'project', 'hash',
                'body', '{}', '{}', 1, 0.5, '2026-01-01', '2026-01-01');
             INSERT INTO skill_usage (id, skill_id, used_at, disclosure_level)
             VALUES (42, 'survivor', '2026-01-02', 4);
             INSERT INTO skill_usage_receipts (id, usage_id, skill_id, session_id)
             VALUES ('retained-receipt', 42, 'survivor', 'agent');",
        )
        .unwrap();
        conn
    }

    fn assert_rule_migration_rolled_back(conn: &Connection) {
        assert_eq!(get_user_version(conn), 15);
        for sql in [
            "SELECT COUNT(rule_exposures_json) FROM skill_usage_receipts",
            "SELECT COUNT(usage_receipt_id) FROM rule_outcomes",
            "SELECT COUNT(content_hash) FROM rule_outcomes",
            "SELECT COUNT(content_hash) FROM skill_rules",
            "SELECT COUNT(sample_count) FROM skill_rules",
        ] {
            assert!(
                conn.query_row(sql).is_err(),
                "schema survived rollback: {sql}"
            );
        }
        assert_eq!(
            count_via_query(
                conn,
                "SELECT count(*) FROM sqlite_master WHERE name IN
                 ('idx_rule_outcomes_receipt', 'idx_rule_outcomes_content', 'migration_commit_probe')"
            ),
            0,
        );
        assert_eq!(
            count_via_query(
                conn,
                "SELECT count(*) FROM skill_usage_receipts WHERE id = 'retained-receipt'"
            ),
            1,
        );
    }

    #[test]
    fn failed_rule_migration_rolls_back_schema_and_can_retry_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("migration.db");
        let conn = version_fifteen_database(&path);
        // A runtime error after all of migration 016's DDL simulates a batch
        // failing after it has already changed several existing tables.
        let failing = format!(
            "{}\nCREATE INDEX invalid_migration_index ON missing_migration_table(id);",
            MIGRATIONS[15]
        );
        let err = apply_migration(&conn, 16, &failing).unwrap_err();
        assert!(err.to_string().contains("migration 16 failed"));
        assert_rule_migration_rolled_back(&conn);
        drop(conn);

        let reopened = Connection::open(path.to_string_lossy().into_owned()).unwrap();
        assert_rule_migration_rolled_back(&reopened);
        assert_eq!(run_migrations(&reopened).unwrap(), 16);
        assert_eq!(get_user_version(&reopened), 16);
        assert_eq!(
            count_via_query(
                &reopened,
                "SELECT count(*) FROM skill_usage_receipts
                 WHERE id = 'retained-receipt' AND rule_exposures_json IS NULL"
            ),
            1,
        );
    }

    #[test]
    fn failed_migration_commit_rolls_back_schema_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("migration.db");
        let conn = version_fifteen_database(&path);
        // The insert is accepted until COMMIT, so this exercises rollback
        // after user_version has also been changed inside the transaction.
        let failing = format!(
            "{}\nCREATE TABLE migration_commit_probe (
                id INTEGER PRIMARY KEY,
                skill_id TEXT REFERENCES skills(id) DEFERRABLE INITIALLY DEFERRED
             );
             INSERT INTO migration_commit_probe (id, skill_id) VALUES (1, 'missing-skill');",
            MIGRATIONS[15]
        );
        let err = apply_migration(&conn, 16, &failing).unwrap_err();
        assert!(err.to_string().contains("failed to commit migration 16"));
        assert_rule_migration_rolled_back(&conn);
        drop(conn);

        let reopened = Connection::open(path.to_string_lossy().into_owned()).unwrap();
        assert_rule_migration_rolled_back(&reopened);
        assert_eq!(run_migrations(&reopened).unwrap(), 16);
        assert_eq!(get_user_version(&reopened), 16);
    }

    #[test]
    fn initial_migration_enables_foreign_keys_before_its_transaction() {
        let conn = Connection::open(":memory:").unwrap();
        conn.execute("PRAGMA foreign_keys = OFF;").unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(count_via_query(&conn, "PRAGMA foreign_keys"), 1);
    }

    #[test]
    fn run_migrations_creates_skill_origins_table() {
        let conn = Connection::open(":memory:").unwrap();
        run_migrations(&conn).unwrap();

        let count = count_via_query(
            &conn,
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='skill_origins'",
        );
        assert_eq!(count, 1);
    }

    // =========================================================================
    // MIGRATIONS constant tests
    // =========================================================================

    #[test]
    fn migrations_are_not_empty() {
        for (idx, sql) in MIGRATIONS.iter().enumerate() {
            assert!(!sql.trim().is_empty(), "Migration {} is empty", idx + 1);
        }
    }

    #[test]
    fn migrations_contain_sql() {
        // Each migration should contain some SQL keywords
        for (idx, sql) in MIGRATIONS.iter().enumerate() {
            let lower = sql.to_lowercase();
            let has_sql = lower.contains("create")
                || lower.contains("alter")
                || lower.contains("insert")
                || lower.contains("drop");
            assert!(
                has_sql,
                "Migration {} doesn't appear to contain SQL",
                idx + 1
            );
        }
    }

    // =========================================================================
    // run_migrations tests
    // =========================================================================

    fn count_via_query(conn: &Connection, sql: &str) -> i64 {
        use fsqlite::compat::RowExt;
        conn.query_row(sql)
            .and_then(|row| row.get_typed::<i64>(0))
            .unwrap()
    }

    #[test]
    fn run_migrations_on_empty_database() {
        let conn = Connection::open(":memory:").unwrap();
        assert_eq!(get_user_version(&conn), 0);

        let result = run_migrations(&conn).unwrap();
        assert_eq!(result, SCHEMA_VERSION);
        assert_eq!(get_user_version(&conn), SCHEMA_VERSION);
    }

    #[test]
    fn run_migrations_is_idempotent() {
        let conn = Connection::open(":memory:").unwrap();

        // Run migrations twice
        let result1 = run_migrations(&conn).unwrap();
        let result2 = run_migrations(&conn).unwrap();

        // Both should return the same version
        assert_eq!(result1, SCHEMA_VERSION);
        assert_eq!(result2, SCHEMA_VERSION);
        assert_eq!(get_user_version(&conn), SCHEMA_VERSION);
    }

    #[test]
    fn run_migrations_multiple_times() {
        let conn = Connection::open(":memory:").unwrap();

        // Run migrations 5 times
        for _ in 0..5 {
            let result = run_migrations(&conn).unwrap();
            assert_eq!(result, SCHEMA_VERSION);
        }
    }

    #[test]
    fn run_migrations_already_at_latest() {
        let conn = Connection::open(":memory:").unwrap();

        // Run migrations to bring database to latest version
        run_migrations(&conn).unwrap();

        // Set version to latest (it should already be, but explicitly confirm)
        conn.execute(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .unwrap();

        // Running again should be a no-op
        let result = run_migrations(&conn).unwrap();
        assert_eq!(result, SCHEMA_VERSION);
    }

    #[test]
    fn run_migrations_noop_when_fully_migrated() {
        let conn = Connection::open(":memory:").unwrap();

        // Run initial migrations
        run_migrations(&conn).unwrap();
        assert_eq!(get_user_version(&conn), SCHEMA_VERSION);

        // Running again should be a no-op
        let result = run_migrations(&conn).unwrap();
        assert_eq!(result, SCHEMA_VERSION);
    }

    #[test]
    fn run_migrations_creates_skills_table() {
        let conn = Connection::open(":memory:").unwrap();
        run_migrations(&conn).unwrap();

        // Verify skills table exists
        let count = count_via_query(
            &conn,
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='skills'",
        );
        assert_eq!(count, 1);
    }

    #[test]
    fn run_migrations_creates_tables() {
        let conn = Connection::open(":memory:").unwrap();
        run_migrations(&conn).unwrap();

        // Count the number of tables created
        let count = count_via_query(
            &conn,
            "SELECT count(*) FROM sqlite_master WHERE type='table'",
        );
        // Should have created multiple tables
        assert!(count >= 3, "Expected at least 3 tables, got {count}");
    }

    #[test]
    fn run_migrations_creates_indexes() {
        let conn = Connection::open(":memory:").unwrap();
        run_migrations(&conn).unwrap();

        // Count the number of indexes created
        let count = count_via_query(
            &conn,
            "SELECT count(*) FROM sqlite_master WHERE type='index'",
        );
        // Should have created some indexes
        assert!(count >= 1, "Expected at least 1 index, got {count}");
    }
}
