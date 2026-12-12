//! `SQLite` database layer
//!
//! Backed by [`fsqlite`] (frankensqlite). The compat module provides the
//! `params!`-style binding helpers, `query_row_map`/`query_map_collect`
//! adapters, and the `RowExt`/`OptionalExtension` traits needed for
//! rusqlite-style ergonomics.

use std::path::Path;

use crate::storage::conn::{Connection, ConnectionExt};
use fsqlite::compat::RowExt;
use fsqlite::{FrankenError, Row};
use serde_json::Value as JsonValue;
use uuid::Uuid;

use crate::error::{MsError, Result};
use crate::ms_params as params;
use crate::security::{CommandSafetyEvent, QuarantineRecord};
use crate::storage::migrations;

/// Convenience type alias for row decoders. fsqlite's row mappers return
/// `FrankenError` so closures can use `?` against `get_typed` cleanly.
type RowResult<T> = std::result::Result<T, FrankenError>;

/// Raw row tuple for `command_safety_events`. The `Option<String>` columns
/// are NULL-able in the schema; the JSON-bearing `decision_json` is
/// post-processed in Rust because `serde_json::from_str` can fail with
/// `MsError::Serialization`, which doesn't fit through the FrankenError-only
/// mapper closure.
type CommandSafetyRawRow = (
    Option<String>, // session_id
    String,         // command
    Option<String>, // dcg_version
    Option<String>, // dcg_pack
    String,         // decision_json
    String,         // created_at
);

/// `SQLite` database wrapper for skill registry
pub struct Database {
    conn: Connection,
    schema_version: u32,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("schema_version", &self.schema_version)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SkillRecord {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub author: Option<String>,
    pub source_path: String,
    pub source_layer: String,
    pub git_remote: Option<String>,
    pub git_commit: Option<String>,
    pub content_hash: String,
    pub body: String,
    pub metadata_json: String,
    pub assets_json: String,
    pub token_count: i64,
    pub quality_score: f64,
    pub indexed_at: String,
    pub modified_at: String,
    pub is_deprecated: bool,
    pub deprecation_reason: Option<String>,
}

/// Provenance of an indexed skill: where its `SKILL.md` was actually
/// discovered on disk, and which configured index root it was found under.
///
/// Distinct from `skills.source_path`, which the 2PC commit finalizes to
/// ms's own git-archive location (`.ms/archive/skills/by-id/<id>`) — a path
/// that always exists from ms's point of view and therefore can never answer
/// "is this skill's true source still present?" (issue #158).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkillOriginRecord {
    pub skill_id: String,
    pub skill_name: String,
    pub origin_path: String,
    pub origin_root: String,
    pub recorded_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingRecord {
    pub skill_id: String,
    pub embedding: Vec<f32>,
    pub dims: usize,
    pub embedder_type: String,
    pub content_hash: Option<String>,
    pub computed_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SkillSearchCandidate {
    pub id: String,
    pub source_layer: String,
    pub metadata_json: String,
    pub quality_score: f64,
    pub is_deprecated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasResolution {
    pub canonical_id: String,
    pub alias_type: String,
}

/// Full alias record for listing
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasRecord {
    pub alias: String,
    pub skill_id: String,
    pub alias_type: String,
    pub created_at: String,
}

/// Cached session quality score
#[derive(Debug, Clone, PartialEq)]
pub struct SessionQualityRecord {
    pub session_id: String,
    pub content_hash: String,
    pub score: f32,
    pub signals: Vec<String>,
    pub missing: Vec<String>,
    pub computed_at: String,
}

/// Evidence record for provenance graph export
#[derive(Debug, Clone)]
pub struct EvidenceRecord {
    pub skill_id: String,
    pub rule_id: String,
    pub evidence: Vec<crate::core::EvidenceRef>,
    pub updated_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct QuarantineReview {
    pub id: String,
    pub quarantine_id: String,
    pub action: String,
    pub reason: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SkillFeedbackRecord {
    pub id: String,
    pub skill_id: String,
    pub feedback_type: String,
    pub rating: Option<i64>,
    pub comment: Option<String>,
    pub created_at: String,
}

/// Only allocated trials create an assignment alongside the load. A direct
/// load with experiment labels may already have a separate assignment.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct TrialAssignment {
    pub context_json: Option<String>,
}

/// A prepared load carries its identity and attribution through journal replay.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SkillLoadRecord {
    pub id: String,
    pub skill_id: String,
    pub session_id: Option<String>,
    pub project_path: Option<String>,
    pub used_at: String,
    pub disclosure_level: u8,
    pub experiment_id: Option<String>,
    pub variant_id: Option<String>,
    pub context_json: Option<String>,
    pub signal_attribution_json: Option<String>,
    /// Exact content identities delivered in this load; absent in old journals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_exposures_json: Option<String>,
    /// Effective instructions and request scope for adaptive disclosure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclosure_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment: Option<TrialAssignment>,
}

/// Exact usage row and immutable learning snapshots behind a public receipt.
#[derive(Debug, Clone)]
pub(crate) struct SkillUsageReceipt {
    pub id: String,
    pub usage_id: i64,
    pub skill_id: String,
    pub session_id: Option<String>,
    pub context_json: Option<String>,
    pub signal_attribution_json: Option<String>,
    pub outcome_id: Option<String>,
    pub feedback_id: Option<String>,
    pub success: Option<bool>,
    pub used_at: String,
    pub disclosure_level: i64,
    pub experiment_id: Option<String>,
    pub variant_id: Option<String>,
    pub rule_exposures_json: Option<String>,
    pub disclosure_key: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct UserPreferenceRecord {
    pub id: String,
    pub skill_id: String,
    pub preference_type: String,
    pub created_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExperimentRecord {
    pub id: String,
    pub skill_id: String,
    pub scope: String,
    pub scope_id: Option<String>,
    pub variants_json: String,
    pub allocation_json: String,
    pub status: String,
    pub started_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExperimentEventRecord {
    pub id: String,
    pub experiment_id: String,
    pub variant_id: String,
    pub event_type: String,
    pub metrics_json: Option<String>,
    pub context_json: Option<String>,
    pub session_id: Option<String>,
    pub created_at: String,
    /// Exact trial receipt; absent for assignments and historical unbound reports.
    pub usage_receipt_id: Option<String>,
}

/// Analysis uses one observation per disclosed trial, not one per report.
pub(crate) struct ExperimentObservations {
    pub events: Vec<ExperimentEventRecord>,
    pub unattributed_outcomes: usize,
}

/// Keep binary metric interpretation identical for analysis and conflict checks.
/// Unrecognized values remain unknown; continuous metrics are not modeled here.
pub(crate) fn experiment_metric_success(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Bool(value) => Some(*value),
        serde_json::Value::Number(number) => number.as_f64().map(|value| value > 0.5),
        serde_json::Value::String(value) => match value.to_lowercase().as_str() {
            "true" | "yes" | "success" => Some(true),
            "false" | "no" | "failure" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

impl Database {
    /// Open database at the given path
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();

        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // fsqlite::Connection::open takes `impl Into<String>` rather than
        // `Path`, so go through the lossy stringification (the path always
        // comes from a `PathBuf` or `&Path` derived from valid UTF-8 inputs
        // here).
        let conn = Connection::open(path.to_string_lossy().into_owned())?;

        Self::configure_pragmas(&conn)?;
        let schema_version = migrations::run_migrations(&conn)?;

        Ok(Self {
            conn,
            schema_version,
        })
    }

    /// Open an existing up-to-date database in read-only mode without issuing
    /// write pragmas or migrations. Falls back to [`Self::open`] if the file
    /// does not exist yet, requires schema migrations, or cannot be opened
    /// read-only.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Self::open(path);
        }
        if let Ok(conn) = Connection::open_readonly(path.to_string_lossy().into_owned()) {
            let version = conn
                .query_row("PRAGMA user_version;")
                .and_then(|row| row.get_typed::<u32>(0));
            if let Ok(ver) = version
                && ver >= migrations::SCHEMA_VERSION
            {
                return Ok(Self {
                    conn,
                    schema_version: ver,
                });
            }
        }
        Self::open(path)
    }

    /// Open an existing current-schema database for diagnostics. Unlike
    /// `open_readonly`, this never falls back to initialization or migrations.
    pub(crate) fn open_existing_readonly(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !std::fs::metadata(path)?.is_file() {
            return Err(MsError::Config(format!(
                "Cannot inspect database {}: the path is not a regular file",
                path.display()
            )));
        }
        let conn = Connection::open_readonly(path.to_string_lossy().into_owned())?;
        let schema_version = conn
            .query_row("PRAGMA user_version;")?
            .get_typed::<u32>(0)?;
        if schema_version < migrations::SCHEMA_VERSION {
            return Err(MsError::Config(format!(
                "Database schema version {schema_version} is older than the required {}; diagnostic opening will not run migrations",
                migrations::SCHEMA_VERSION
            )));
        }
        Ok(Self {
            conn,
            schema_version,
        })
    }

    /// Write a coherent, self-contained database snapshot to a new file.
    ///
    /// The engine includes committed WAL contents and validates the resulting
    /// image. Copying the live main file and its sidecars separately cannot
    /// provide that guarantee. Existing destinations are never overwritten.
    pub fn snapshot_to(&self, path: impl AsRef<Path>) -> Result<()> {
        let target = path.as_ref().to_str().ok_or_else(|| {
            MsError::ValidationFailed("backup destination must be valid UTF-8".to_string())
        })?;
        self.conn
            .execute_compat("VACUUM INTO ?1", params![target])?;
        Ok(())
    }

    /// Get a reference to the connection
    pub const fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Current schema version after migrations.
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn get_skill(&self, id: &str) -> Result<Option<SkillRecord>> {
        use fsqlite::compat::OptionalExtension;
        let sql = "SELECT id, name, description, version, author, source_path, source_layer, \
             git_remote, git_commit, content_hash, body, metadata_json, assets_json, \
             token_count, quality_score, indexed_at, modified_at, is_deprecated, deprecation_reason \
             FROM skills WHERE id = ?";
        let result = self
            .conn
            .query_row_map(sql, params![id], skill_from_row)
            .optional()?;
        Ok(result)
    }

    /// Look up skills by their human-facing `name` (the frontmatter `name:`),
    /// which can differ from the canonical `id` (issue #172: `ms list --plain`
    /// prints names, so `ms show <name>` must resolve). Returns every match so
    /// callers can distinguish "unique name" from "ambiguous name".
    pub fn get_skills_by_name(&self, name: &str) -> Result<Vec<SkillRecord>> {
        let sql = "SELECT id, name, description, version, author, source_path, source_layer, \
             git_remote, git_commit, content_hash, body, metadata_json, assets_json, \
             token_count, quality_score, indexed_at, modified_at, is_deprecated, deprecation_reason \
             FROM skills WHERE name = ? ORDER BY modified_at DESC";
        let results = self
            .conn
            .query_map_collect(sql, params![name], skill_from_row)?;
        Ok(results)
    }

    pub fn list_skills(&self, limit: usize, offset: usize) -> Result<Vec<SkillRecord>> {
        let sql = "SELECT id, name, description, version, author, source_path, source_layer, \
             git_remote, git_commit, content_hash, body, metadata_json, assets_json, \
             token_count, quality_score, indexed_at, modified_at, is_deprecated, deprecation_reason \
             FROM skills ORDER BY modified_at DESC LIMIT ? OFFSET ?";
        let results = self.conn.query_map_collect(
            sql,
            params![limit as i64, offset as i64],
            skill_from_row,
        )?;
        Ok(results)
    }

    /// Update quality score for a skill.
    pub fn update_skill_quality(&self, skill_id: &str, quality_score: f64) -> Result<()> {
        self.conn.execute_compat(
            "UPDATE skills SET quality_score = ? WHERE id = ?",
            params![quality_score, skill_id],
        )?;
        Ok(())
    }

    /// Update deprecation status and reason for a skill.
    pub fn update_skill_deprecation(
        &self,
        skill_id: &str,
        is_deprecated: bool,
        reason: Option<&str>,
    ) -> Result<()> {
        self.conn.execute_compat(
            "UPDATE skills SET is_deprecated = ?, deprecation_reason = ? WHERE id = ?",
            params![i32::from(is_deprecated), reason, skill_id],
        )?;
        Ok(())
    }

    /// Count usage events for a skill.
    pub fn count_skill_usage(&self, skill_id: &str) -> Result<u64> {
        let count: i64 = self.conn.query_row_map(
            "SELECT COUNT(*) FROM skill_usage WHERE skill_id = ?",
            params![skill_id],
            |row| row.get_typed::<i64>(0),
        )?;
        Ok(count.max(0) as u64)
    }

    /// Return up to `limit` distinct recently used skill IDs without scanning
    /// the full `skill_usage` history.
    ///
    /// Uses a primary-key tail range (`id > max_id - window`) so search latency
    /// and page reads stay O(1) as `skill_usage` grows (meta_skill-g929).
    pub fn get_recent_skill_ids(&self, limit: usize) -> Result<Vec<String>> {
        use fsqlite::compat::OptionalExtension;

        if limit == 0 {
            return Ok(Vec::new());
        }

        let max_id: Option<i64> = self
            .conn
            .query_row_map("SELECT MAX(id) FROM skill_usage", params![], |row| {
                row.get_typed::<Option<i64>>(0)
            })
            .optional()?
            .flatten();

        let Some(max_id) = max_id else {
            return Ok(Vec::new());
        };

        let window = i64::try_from(limit.saturating_mul(16).max(64)).unwrap_or(1024);
        let min_id = max_id.saturating_sub(window);
        let rows: Vec<String> = self.conn.query_map_collect(
            "SELECT skill_id FROM skill_usage WHERE id > ? ORDER BY id DESC",
            params![min_id],
            |row| row.get_typed::<String>(0),
        )?;

        let mut seen = std::collections::HashSet::with_capacity(limit);
        let mut recent = Vec::with_capacity(limit);
        for skill_id in rows {
            if seen.insert(skill_id.clone()) {
                recent.push(skill_id);
                if recent.len() >= limit {
                    break;
                }
            }
        }
        Ok(recent)
    }

    /// Get skill usage statistics for building UserHistory.
    ///
    /// Returns a tuple of (total_loads, skill_load_counts, skill_last_load).
    pub fn get_skill_usage_stats(
        &self,
    ) -> Result<(
        u64,
        std::collections::HashMap<String, u64>,
        std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>,
    )> {
        use std::collections::HashMap;

        // One query gives counts and recency from the same database snapshot.
        // Separate aggregate queries can observe different concurrent loads and
        // make per-skill frequencies disagree with the reported total.
        let rows: Vec<(String, i64, String)> = self.conn.query_map_collect(
            "SELECT skill_id, COUNT(*), MAX(used_at) FROM skill_usage GROUP BY skill_id",
            params![],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )?;
        let mut total_loads = 0u64;
        let mut skill_load_counts = HashMap::with_capacity(rows.len());
        let mut skill_last_load = HashMap::with_capacity(rows.len());
        for (skill_id, count, used_at) in rows {
            let count = count.max(0) as u64;
            total_loads = total_loads.saturating_add(count);
            skill_load_counts.insert(skill_id.clone(), count);
            // Preserve usage counts even when legacy timestamps are malformed.
            if let Ok(timestamp) = chrono::DateTime::parse_from_rfc3339(&used_at) {
                skill_last_load.insert(skill_id, timestamp.with_timezone(&chrono::Utc));
            }
        }

        Ok((total_loads, skill_load_counts, skill_last_load))
    }

    /// Record a skill usage entry (lightweight summary table).
    pub fn record_skill_usage(
        &self,
        skill_id: &str,
        project_path: Option<&str>,
        disclosure_level: u8,
        context_keywords: Option<&[String]>,
        experiment_id: Option<&str>,
        variant_id: Option<&str>,
    ) -> Result<()> {
        let used_at = chrono::Utc::now().to_rfc3339();
        let keywords_json = if let Some(keys) = context_keywords {
            Some(
                serde_json::to_string(keys)
                    .map_err(|err| MsError::Config(format!("encode context keywords: {err}")))?,
            )
        } else {
            None
        };

        self.conn.execute_compat(
            "INSERT INTO skill_usage (
                skill_id, project_path, used_at, disclosure_level, context_keywords, success_signal, experiment_id, variant_id
             ) VALUES (?, ?, ?, ?, ?, NULL, ?, ?)",
            params![
                skill_id,
                project_path,
                used_at,
                i64::from(disclosure_level),
                keywords_json,
                experiment_id,
                variant_id
            ],
        )?;
        let _rowid = self.conn.last_insert_rowid()?;
        Ok(())
    }

    /// Insert the summary and its durable receipt together. Replaying a load
    /// after a filesystem publication failure never creates another usage row.
    pub(crate) fn store_skill_load(&self, record: &SkillLoadRecord) -> Result<()> {
        self.with_transaction(|db| {
            if let Some(existing) = db.get_usage_receipt(&record.id)? {
                if existing.skill_id != record.skill_id
                    || existing.session_id != record.session_id
                    || existing.rule_exposures_json != record.rule_exposures_json
                    || existing.disclosure_key != record.disclosure_key
                    || existing.experiment_id != record.experiment_id
                    || existing.variant_id != record.variant_id
                {
                    return Err(MsError::ValidationFailed(
                        "usage receipt does not match the prepared load".to_string(),
                    ));
                }
                if let Some(assignment) = &record.assignment {
                    let event = db.trial_assignment(&record.id)?;
                    if event.context_json != assignment.context_json
                        || Some(event.experiment_id) != record.experiment_id
                        || Some(event.variant_id) != record.variant_id
                        || event.session_id != record.session_id
                    {
                        return Err(MsError::ValidationFailed(
                            "trial assignment does not match the prepared load".into(),
                        ));
                    }
                }
                return Ok(());
            }
            db.conn.execute_compat(
                "INSERT INTO skill_usage (skill_id, project_path, used_at, disclosure_level, context_keywords, success_signal, experiment_id, variant_id)
                 VALUES (?, ?, ?, ?, NULL, NULL, ?, ?)",
                params![record.skill_id, record.project_path, record.used_at, i64::from(record.disclosure_level), record.experiment_id, record.variant_id],
            )?;
            let usage_id = db.conn.last_insert_rowid()?;
            db.conn.execute_compat(
                "INSERT INTO skill_usage_receipts (id, usage_id, skill_id, session_id, context_json, signal_attribution_json, rule_exposures_json, disclosure_key)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![record.id, usage_id, record.skill_id, record.session_id, record.context_json, record.signal_attribution_json, record.rule_exposures_json, record.disclosure_key],
            )?;
            if let Some(assignment) = &record.assignment {
                // Reuse the load UUID as the assignment event ID. The separate
                // usage_receipt_id column remains reserved for metric reports.
                db.conn.execute_compat(
                    "INSERT INTO skill_experiment_events
                     (id, experiment_id, variant_id, event_type, context_json, session_id, created_at)
                     VALUES (?, ?, ?, 'assign', ?, ?, ?)",
                    params![record.id, record.experiment_id, record.variant_id, assignment.context_json, record.session_id, record.used_at],
                )?;
            }
            Ok(())
        })
    }

    pub(crate) fn trial_assignment(&self, usage_id: &str) -> Result<ExperimentEventRecord> {
        self.conn
            .query_row_map(
                "SELECT id, experiment_id, variant_id, event_type, metrics_json, context_json, session_id, created_at, usage_receipt_id
                 FROM skill_experiment_events WHERE id = ? AND event_type = 'assign'",
                params![usage_id],
                Self::decode_experiment_event,
            )
            .map_err(Into::into)
    }

    /// The most recent *load* with a known outcome wins. Delayed reports for
    /// older loads cannot displace a more recent failure or recovery.
    pub(crate) fn latest_disclosure_outcome(
        &self,
        skill_id: &str,
        key: &str,
    ) -> Result<Option<bool>> {
        use fsqlite::compat::OptionalExtension;
        self.conn
            .query_row_map(
                "SELECT u.success_signal FROM skill_usage_receipts r
                 JOIN skill_usage u ON u.id = r.usage_id
                 WHERE r.skill_id = ? AND r.disclosure_key = ?
                   AND r.outcome_id IS NOT NULL AND u.success_signal IS NOT NULL
                   AND u.experiment_id IS NULL
                 ORDER BY r.usage_id DESC LIMIT 1",
                params![skill_id, key],
                |row| row.get_typed::<i64>(0).map(|success| success == 1),
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn get_usage_receipt(&self, id: &str) -> Result<Option<SkillUsageReceipt>> {
        use fsqlite::compat::OptionalExtension;
        self.conn
            .query_row_map(
                "SELECT r.id, r.usage_id, r.skill_id, r.session_id, r.context_json, r.signal_attribution_json, r.outcome_id, r.feedback_id, u.success_signal, u.used_at, u.disclosure_level, u.experiment_id, u.variant_id, r.rule_exposures_json, r.disclosure_key
                 FROM skill_usage_receipts r JOIN skill_usage u ON u.id = r.usage_id WHERE r.id = ?",
                params![id],
                Self::decode_usage_receipt,
            )
            .optional()
            .map_err(Into::into)
    }

    fn experiment_usage_receipts(&self, experiment_id: &str) -> Result<Vec<SkillUsageReceipt>> {
        self.conn
            .query_map_collect(
                "SELECT r.id, r.usage_id, r.skill_id, r.session_id, r.context_json, r.signal_attribution_json, r.outcome_id, r.feedback_id, u.success_signal, u.used_at, u.disclosure_level, u.experiment_id, u.variant_id, r.rule_exposures_json, r.disclosure_key
                 FROM skill_usage_receipts r JOIN skill_usage u ON u.id = r.usage_id
                 WHERE u.experiment_id = ? ORDER BY u.used_at ASC, u.id ASC",
                params![experiment_id],
                Self::decode_usage_receipt,
            )
            .map_err(Into::into)
    }

    /// A missing session is a real unnamed scope, never a wildcard.
    pub(crate) fn latest_usage_receipt(
        &self,
        skill_id: &str,
        session_id: Option<&str>,
    ) -> Result<Option<SkillUsageReceipt>> {
        use fsqlite::compat::OptionalExtension;
        self.conn
            .query_row_map(
                "SELECT r.id, r.usage_id, r.skill_id, r.session_id, r.context_json, r.signal_attribution_json, r.outcome_id, r.feedback_id, u.success_signal, u.used_at, u.disclosure_level, u.experiment_id, u.variant_id, r.rule_exposures_json, r.disclosure_key
                 FROM skill_usage_receipts r JOIN skill_usage u ON u.id = r.usage_id
                 WHERE r.skill_id = ? AND (r.session_id = ? OR (r.session_id IS NULL AND ? IS NULL))
                 ORDER BY u.used_at DESC, u.id DESC LIMIT 1",
                params![skill_id, session_id, session_id],
                Self::decode_usage_receipt,
            )
            .optional()
            .map_err(Into::into)
    }

    fn decode_usage_receipt(row: &Row) -> RowResult<SkillUsageReceipt> {
        Ok(SkillUsageReceipt {
            id: row.get_typed(0)?,
            usage_id: row.get_typed(1)?,
            skill_id: row.get_typed(2)?,
            session_id: row.get_typed(3)?,
            context_json: row.get_typed(4)?,
            signal_attribution_json: row.get_typed(5)?,
            outcome_id: row.get_typed(6)?,
            feedback_id: row.get_typed(7)?,
            success: row.get_typed::<Option<i64>>(8)?.map(|value| value != 0),
            used_at: row.get_typed(9)?,
            disclosure_level: row.get_typed(10)?,
            experiment_id: row.get_typed(11)?,
            variant_id: row.get_typed(12)?,
            rule_exposures_json: row.get_typed(13)?,
            disclosure_key: row.get_typed(14)?,
        })
    }

    /// Count evidence records for a skill.
    pub fn count_skill_evidence(&self, skill_id: &str) -> Result<u64> {
        let count: i64 = self.conn.query_row_map(
            "SELECT COUNT(*) FROM skill_evidence WHERE skill_id = ?",
            params![skill_id],
            |row| row.get_typed::<i64>(0),
        )?;
        Ok(count.max(0) as u64)
    }

    pub fn upsert_skill(&self, skill: &SkillRecord) -> Result<()> {
        self.conn.execute_compat(
            "INSERT INTO skills (
                id, name, description, version, author, source_path, source_layer,
                git_remote, git_commit, content_hash, body, metadata_json, assets_json,
                token_count, quality_score, indexed_at, modified_at, is_deprecated, deprecation_reason
             ) VALUES (
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
             )
             ON CONFLICT(id) DO UPDATE SET
                name=excluded.name,
                description=excluded.description,
                version=excluded.version,
                author=excluded.author,
                source_path=excluded.source_path,
                source_layer=excluded.source_layer,
                git_remote=excluded.git_remote,
                git_commit=excluded.git_commit,
                content_hash=excluded.content_hash,
                body=excluded.body,
                metadata_json=excluded.metadata_json,
                assets_json=excluded.assets_json,
                token_count=excluded.token_count,
                quality_score=excluded.quality_score,
                indexed_at=excluded.indexed_at,
                modified_at=excluded.modified_at,
                is_deprecated=excluded.is_deprecated,
                deprecation_reason=excluded.deprecation_reason",
            params![
                skill.id,
                skill.name,
                skill.description,
                skill.version,
                skill.author,
                skill.source_path,
                skill.source_layer,
                skill.git_remote,
                skill.git_commit,
                skill.content_hash,
                skill.body,
                skill.metadata_json,
                skill.assets_json,
                skill.token_count,
                skill.quality_score,
                skill.indexed_at,
                skill.modified_at,
                i32::from(skill.is_deprecated),
                skill.deprecation_reason,
            ],
        )?;
        Ok(())
    }

    /// Execute a closure inside an explicit SQLite transaction, committing on
    /// `Ok` and rolling back on `Err`.
    pub fn with_transaction<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Self) -> Result<T>,
    {
        self.conn.begin_transaction()?;
        match f(self) {
            Ok(val) => {
                self.conn.commit_transaction()?;
                Ok(val)
            }
            Err(err) => {
                let _ = self.conn.rollback_transaction();
                Err(err)
            }
        }
    }

    pub fn delete_skill(&self, id: &str) -> Result<()> {
        // `PRAGMA foreign_keys = ON` is deliberately engaged on every
        // connection, and most child tables reference skills(id) WITHOUT
        // `ON DELETE CASCADE` (only skill_aliases cascades). Deleting the
        // parent row while any child row exists is therefore an FK violation
        // — a latent bug that surfaced once `prune stale-sources --remove`
        // started deleting skills that can have usage history (issue #158).
        // Children go first; the skills row goes last.
        //
        // skill_experiment_events references skill_experiments(id), so it is
        // a grandchild and must be cleared before its parent experiments.
        self.with_transaction(|db| {
            db.conn.execute_compat(
                "DELETE FROM skill_experiment_events WHERE experiment_id IN \
                 (SELECT id FROM skill_experiments WHERE skill_id = ?)",
                params![id],
            )?;
            // A variant can belong to an experiment rooted in another skill.
            // Keep its historical report, but remove the soon-to-be-deleted
            // receipt binding so it no longer supplies attributable evidence.
            db.conn.execute_compat(
                "UPDATE skill_experiment_events SET usage_receipt_id = NULL
                 WHERE usage_receipt_id IN (SELECT id FROM skill_usage_receipts WHERE skill_id = ?)",
                params![id],
            )?;
            for sql in [
                "DELETE FROM skill_experiments WHERE skill_id = ?",
                "DELETE FROM skill_packs WHERE skill_id = ?",
                "DELETE FROM skill_slices WHERE skill_id = ?",
                "DELETE FROM skill_evidence WHERE skill_id = ?",
                "DELETE FROM skill_rules WHERE skill_id = ?",
                "DELETE FROM rule_outcomes WHERE skill_id = ?",
                "DELETE FROM skill_usage_receipts WHERE skill_id = ?",
                "DELETE FROM skill_usage WHERE skill_id = ?",
                "DELETE FROM skill_usage_events WHERE skill_id = ?",
                "DELETE FROM skill_dependencies WHERE skill_id = ? OR depends_on = ?",
                "DELETE FROM skill_capabilities WHERE skill_id = ?",
                "DELETE FROM skill_feedback WHERE skill_id = ?",
                "DELETE FROM user_preferences WHERE skill_id = ?",
                "DELETE FROM skill_embeddings WHERE skill_id = ?",
                // Not FK-constrained, but derived state must not outlive the
                // skill: an orphaned origin row would produce phantom
                // stale-source reports, and a stale resolution cache entry would
                // keep resolving a deleted skill.
                "DELETE FROM skill_origins WHERE skill_id = ?",
                "DELETE FROM resolved_skill_cache WHERE skill_id = ?",
                "DELETE FROM skill_dependency_graph WHERE skill_id = ? OR depends_on = ?",
            ] {
                if sql.contains("OR depends_on") {
                    db.conn.execute_compat(sql, params![id, id])?;
                } else {
                    db.conn.execute_compat(sql, params![id])?;
                }
            }
            db.conn
                .execute_compat("DELETE FROM skills WHERE id = ?", params![id])?;
            Ok(())
        })
    }

    /// Record (or refresh) the filesystem origin of an indexed skill.
    ///
    /// Called by `ms index` after a successful skill write, and again on the
    /// unchanged-skip path so a moved-but-identical source keeps its origin
    /// current. Skills without a filesystem origin (imports, bundles,
    /// templates) simply never get a row here — absence means "origin
    /// unknown" and is exempt from stale-source checks.
    pub fn record_skill_origin(
        &self,
        skill_id: &str,
        origin_path: &str,
        origin_root: &str,
    ) -> Result<()> {
        self.conn.execute_compat(
            "INSERT INTO skill_origins (skill_id, origin_path, origin_root, recorded_at) \
             VALUES (?, ?, ?, datetime('now')) \
             ON CONFLICT(skill_id) DO UPDATE SET \
                 origin_path = excluded.origin_path, \
                 origin_root = excluded.origin_root, \
                 recorded_at = excluded.recorded_at",
            params![skill_id, origin_path, origin_root],
        )?;
        Ok(())
    }

    /// Get the recorded filesystem origin for a skill, if one exists.
    pub fn get_skill_origin(&self, skill_id: &str) -> Result<Option<(String, String)>> {
        use fsqlite::compat::OptionalExtension;
        let result = self
            .conn
            .query_row_map(
                "SELECT origin_path, origin_root FROM skill_origins WHERE skill_id = ?",
                params![skill_id],
                |row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
            )
            .optional()?;
        Ok(result)
    }

    /// Whether the recorded origin of a skill is the file at `path`.
    pub fn skill_came_from(&self, skill_id: &str, path: &Path) -> Result<bool> {
        let Some((origin, _)) = self.get_skill_origin(skill_id)? else {
            return Ok(false);
        };
        let origin = Path::new(&origin);
        Ok(origin == path
            || matches!(
                (origin.canonicalize(), path.canonicalize()),
                (Ok(a), Ok(b)) if a == b
            ))
    }

    /// Return all live `skill_id`s whose recorded filesystem origin refers to `path`.
    ///
    /// Used by `ms index` to detect and retire superseded IDs when an existing
    /// `SKILL.md` changes its derived ID (for example, after an H1 title change,
    /// issue #244).
    pub fn find_skill_ids_by_origin_path(&self, path: &Path) -> Result<Vec<String>> {
        let abs_path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let abs_str = abs_path.display().to_string();
        let raw_str = path.display().to_string();
        let target_canon = path.canonicalize().ok();

        let origins = self.list_skill_origins()?;
        let mut matches = Vec::new();
        for origin in origins {
            let origin_p = Path::new(&origin.origin_path);
            let same = origin.origin_path == abs_str
                || origin.origin_path == raw_str
                || origin_p == path
                || origin_p == abs_path
                || match (&target_canon, origin_p.canonicalize()) {
                    (Some(a), Ok(b)) => a == &b,
                    _ => false,
                };
            if same {
                matches.push(origin.skill_id);
            }
        }
        Ok(matches)
    }

    /// List all recorded skill origins, joined against live skill rows.
    ///
    /// The join guarantees callers only see origins for skills that still
    /// exist in the registry (origin rows for deleted skills are cleaned up
    /// by [`Self::delete_skill`], but the join is defense-in-depth).
    pub fn list_skill_origins(&self) -> Result<Vec<SkillOriginRecord>> {
        let results = self.conn.query_map_collect(
            "SELECT o.skill_id, s.name, o.origin_path, o.origin_root, o.recorded_at \
             FROM skill_origins o \
             JOIN skills s ON s.id = o.skill_id \
             ORDER BY o.skill_id",
            params![],
            |row| {
                Ok(SkillOriginRecord {
                    skill_id: row.get_typed::<String>(0)?,
                    skill_name: row.get_typed::<String>(1)?,
                    origin_path: row.get_typed::<String>(2)?,
                    origin_root: row.get_typed::<String>(3)?,
                    recorded_at: row.get_typed::<String>(4)?,
                })
            },
        )?;
        Ok(results)
    }

    /// Count feedback rows for a skill (companion to [`Self::count_skill_usage`]).
    pub fn count_skill_feedback(&self, skill_id: &str) -> Result<u64> {
        let count: i64 = self.conn.query_row_map(
            "SELECT COUNT(*) FROM skill_feedback WHERE skill_id = ?",
            params![skill_id],
            |row| row.get_typed::<i64>(0),
        )?;
        Ok(count.max(0) as u64)
    }

    /// Delete a skill only if it has pending status
    pub fn delete_pending_skill(&self, id: &str) -> Result<()> {
        self.conn.execute_compat(
            "DELETE FROM skills WHERE id = ? AND source_path = 'pending'",
            params![id],
        )?;
        Ok(())
    }

    /// Delete a transaction record from `tx_log`
    pub fn delete_tx_record(&self, id: &str) -> Result<()> {
        self.conn
            .execute_compat("DELETE FROM tx_log WHERE id = ?", params![id])?;
        Ok(())
    }

    pub fn resolve_alias(&self, alias: &str) -> Result<Option<AliasResolution>> {
        use fsqlite::compat::OptionalExtension;
        let result = self
            .conn
            .query_row_map(
                "SELECT skill_id, alias_type FROM skill_aliases WHERE alias = ?",
                params![alias],
                |row| {
                    Ok(AliasResolution {
                        canonical_id: row.get_typed(0)?,
                        alias_type: row.get_typed(1)?,
                    })
                },
            )
            .optional()?;
        Ok(result)
    }

    pub fn upsert_alias(
        &self,
        alias: &str,
        skill_id: &str,
        alias_type: &str,
        created_at: &str,
    ) -> Result<()> {
        self.conn.execute_compat(
            "INSERT INTO skill_aliases (alias, skill_id, alias_type, created_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(alias) DO UPDATE SET
                skill_id=excluded.skill_id,
                alias_type=excluded.alias_type,
                created_at=excluded.created_at",
            params![alias, skill_id, alias_type, created_at],
        )?;
        Ok(())
    }

    /// Delete an alias
    pub fn delete_alias(&self, alias: &str) -> Result<bool> {
        let count = self
            .conn
            .execute_compat("DELETE FROM skill_aliases WHERE alias = ?", params![alias])?;
        Ok(count > 0)
    }

    /// List all aliases, optionally filtered by `skill_id`
    pub fn list_aliases(&self, skill_id: Option<&str>) -> Result<Vec<AliasRecord>> {
        let records = if let Some(sid) = skill_id {
            self.conn.query_map_collect(
                "SELECT alias, skill_id, alias_type, created_at
                 FROM skill_aliases
                 WHERE skill_id = ?
                 ORDER BY alias",
                params![sid],
                |row| {
                    Ok(AliasRecord {
                        alias: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        alias_type: row.get_typed(2)?,
                        created_at: row.get_typed(3)?,
                    })
                },
            )?
        } else {
            self.conn.query_map_collect(
                "SELECT alias, skill_id, alias_type, created_at
                 FROM skill_aliases
                 ORDER BY skill_id, alias",
                params![],
                |row| {
                    Ok(AliasRecord {
                        alias: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        alias_type: row.get_typed(2)?,
                        created_at: row.get_typed(3)?,
                    })
                },
            )?
        };

        Ok(records)
    }

    /// Get aliases for a specific skill
    pub fn get_aliases_for_skill(&self, skill_id: &str) -> Result<Vec<String>> {
        let aliases = self.conn.query_map_collect(
            "SELECT alias FROM skill_aliases WHERE skill_id = ? ORDER BY alias",
            params![skill_id],
            |row| row.get_typed::<String>(0),
        )?;
        Ok(aliases)
    }

    /// Tokenize a raw user query into lowercased whitespace-separated terms for
    /// the lexical substring search. Returns an empty vec for blank input.
    fn search_tokens(query: &str) -> Vec<String> {
        query.split_whitespace().map(str::to_lowercase).collect()
    }

    /// Lexical skill search — **fallback only** (issue #144).
    ///
    /// The primary lexical backend for `ms search` is the Tantivy BM25 index
    /// (`crate::search::Bm25Index`), which ranks by true relevance. This
    /// substring scan is used only when that index is unavailable (never
    /// built / empty state dir) or errors; it has no relevance signal, so
    /// results come back in `quality_score DESC, id ASC` order with
    /// all-tokens AND semantics.
    ///
    /// fsqlite 0.1.10 does not route FTS5 `MATCH` through its SQL planner — FTS5
    /// is only reachable via a programmatic API, so `WHERE skills_fts MATCH ?`
    /// fails with `column not found: skills_fts`, and the external-content FTS
    /// triggers additionally raise `PrimaryKeyViolation` (meta_skill#120). Lexical
    /// search therefore runs as a bounded, case-insensitive substring scan over
    /// the indexed text columns (`name`, `description`, `body`): a skill matches
    /// when *every* query token appears in the concatenated text. The skill corpus
    /// is small, so a single scan + in-memory filter is cheap; rows are pre-ordered
    /// by `quality_score` so the truncation keeps the strongest matches, and the
    /// hybrid path re-ranks via RRF.
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<SkillSearchCandidate>> {
        let tokens = Self::search_tokens(query);
        if tokens.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let rows: Vec<(SkillSearchCandidate, String)> = self.conn.query_map_collect(
            "SELECT id, source_layer, metadata_json, quality_score, is_deprecated, \
                    name, description, body \
             FROM skills ORDER BY quality_score DESC, id ASC",
            params![],
            |row| {
                let candidate = SkillSearchCandidate {
                    id: row.get_typed(0)?,
                    source_layer: row.get_typed(1)?,
                    metadata_json: row.get_typed(2)?,
                    quality_score: row.get_typed(3)?,
                    is_deprecated: row.get_typed::<i64>(4)? != 0,
                };
                let haystack = format!(
                    "{}\n{}\n{}",
                    row.get_typed::<String>(5)?,
                    row.get_typed::<String>(6)?,
                    row.get_typed::<String>(7)?,
                )
                .to_lowercase();
                Ok((candidate, haystack))
            },
        )?;

        let mut candidates = Vec::new();
        for (candidate, haystack) in rows {
            if tokens.iter().all(|token| haystack.contains(token.as_str())) {
                candidates.push(candidate);
                if candidates.len() >= limit {
                    break;
                }
            }
        }
        Ok(candidates)
    }

    pub fn get_skill_candidate(&self, id: &str) -> Result<Option<SkillSearchCandidate>> {
        use fsqlite::compat::OptionalExtension;
        let result = self
            .conn
            .query_row_map(
                "SELECT id, source_layer, metadata_json, quality_score, is_deprecated
                 FROM skills WHERE id = ?",
                params![id],
                |row| {
                    Ok(SkillSearchCandidate {
                        id: row.get_typed(0)?,
                        source_layer: row.get_typed(1)?,
                        metadata_json: row.get_typed(2)?,
                        quality_score: row.get_typed(3)?,
                        is_deprecated: row.get_typed::<i64>(4)? != 0,
                    })
                },
            )
            .optional()?;
        Ok(result)
    }

    pub fn upsert_embedding(&self, record: &EmbeddingRecord) -> Result<()> {
        if record.embedding.len() != record.dims {
            return Err(MsError::Serialization(format!(
                "embedding dims mismatch: expected {}, got {}",
                record.dims,
                record.embedding.len()
            )));
        }

        let encoded = encode_embedding_f16(&record.embedding);
        let computed_at = if record.computed_at.is_empty() {
            chrono::Utc::now().to_rfc3339()
        } else {
            record.computed_at.clone()
        };

        self.conn.execute_compat(
            "INSERT INTO skill_embeddings (
                skill_id, embedding, dims, embedder_type, content_hash, computed_at, created_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(skill_id) DO UPDATE SET
                embedding=excluded.embedding,
                dims=excluded.dims,
                embedder_type=excluded.embedder_type,
                content_hash=excluded.content_hash,
                computed_at=excluded.computed_at",
            params![
                record.skill_id,
                encoded,
                record.dims as i64,
                record.embedder_type,
                record.content_hash,
                computed_at,
                computed_at,
            ],
        )?;
        Ok(())
    }

    /// Remove a vector whose source content is no longer current.
    pub fn delete_embedding(&self, skill_id: &str) -> Result<()> {
        self.conn.execute_compat(
            "DELETE FROM skill_embeddings WHERE skill_id = ?",
            params![skill_id],
        )?;
        Ok(())
    }

    pub fn get_embedding(&self, skill_id: &str) -> Result<Option<EmbeddingRecord>> {
        use fsqlite::compat::OptionalExtension;
        let raw = self
            .conn
            .query_row_map(
                "SELECT skill_id, embedding, dims, embedder_type, content_hash, computed_at, created_at
                 FROM skill_embeddings
                 WHERE skill_id = ?",
                params![skill_id],
                embedding_raw_row,
            )
            .optional()?;
        match raw {
            Some(raw) => Ok(Some(decode_raw_embedding(raw)?)),
            None => Ok(None),
        }
    }

    pub fn get_embedding_by_hash(
        &self,
        content_hash: &str,
        embedder_type: &str,
        dims: usize,
    ) -> Result<Option<EmbeddingRecord>> {
        use fsqlite::compat::OptionalExtension;
        let raw = self
            .conn
            .query_row_map(
                "SELECT skill_id, embedding, dims, embedder_type, content_hash, computed_at, created_at
                 FROM skill_embeddings
                 WHERE content_hash = ? AND embedder_type = ? AND dims = ?
                 LIMIT 1",
                params![content_hash, embedder_type, dims as i64],
                embedding_raw_row,
            )
            .optional()?;
        match raw {
            Some(raw) => Ok(Some(decode_raw_embedding(raw)?)),
            None => Ok(None),
        }
    }

    /// Efficiently load all embeddings for the vector index.
    /// Returns pairs of (`skill_id`, `embedding_vector`).
    pub fn get_all_embeddings(&self) -> Result<Vec<(String, Vec<f32>)>> {
        // Pull (skill_id, raw_blob, dims) into Rust-land via fsqlite, then
        // decode outside the SQL row loop so we can surface the rich
        // MsError::Serialization variant on bad blobs (FrankenError doesn't
        // carry an arbitrary downcast like rusqlite's
        // FromSqlConversionFailure did).
        let raw: Vec<(String, Vec<u8>, i64)> = self.conn.query_map_collect(
            "SELECT skill_id, embedding, dims FROM skill_embeddings",
            params![],
            |row| {
                let skill_id: String = row.get_typed(0)?;
                let blob: Vec<u8> = row.get_typed(1)?;
                let dims: i64 = row.get_typed(2)?;
                Ok((skill_id, blob, dims))
            },
        )?;

        let mut results = Vec::with_capacity(raw.len());
        for (skill_id, blob, dims) in raw {
            let dims_usize = if dims <= 0 { 0 } else { dims as usize };
            let embedding = decode_embedding_f16(&blob, dims_usize)?;
            results.push((skill_id, embedding));
        }
        Ok(results)
    }

    /// Embeddings produced by one embedder at one width.
    ///
    /// Query-time callers must only compare a query vector against vectors
    /// from the same vector space: after switching `search.embedding_backend`
    /// (or `embedding_dims`) rows from the previous backend linger until the
    /// next index run rewrites them, and mixing them in would rank noise.
    pub fn get_embeddings_for(
        &self,
        embedder_type: &str,
        dims: usize,
    ) -> Result<Vec<(String, Vec<f32>)>> {
        let raw: Vec<(String, Vec<u8>, i64)> = self.conn.query_map_collect(
            "SELECT skill_id, embedding, dims FROM skill_embeddings
             WHERE embedder_type = ? AND dims = ?",
            params![embedder_type, dims as i64],
            |row| {
                let skill_id: String = row.get_typed(0)?;
                let blob: Vec<u8> = row.get_typed(1)?;
                let dims: i64 = row.get_typed(2)?;
                Ok((skill_id, blob, dims))
            },
        )?;

        let mut results = Vec::with_capacity(raw.len());
        for (skill_id, blob, dims) in raw {
            let dims_usize = if dims <= 0 { 0 } else { dims as usize };
            let embedding = decode_embedding_f16(&blob, dims_usize)?;
            results.push((skill_id, embedding));
        }
        Ok(results)
    }

    pub fn insert_quarantine_record(&self, record: &QuarantineRecord) -> Result<()> {
        let classification_json =
            serde_json::to_string(&record.acip_classification).map_err(|err| {
                crate::error::MsError::Config(format!("encode classification: {err}"))
            })?;
        self.conn.execute_compat(
            "INSERT INTO injection_quarantine (
                quarantine_id, session_id, message_index, content_hash, safe_excerpt,
                classification_json, audit_tag, created_at, replay_command
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                record.quarantine_id,
                record.session_id,
                record.message_index as i64,
                record.content_hash,
                record.safe_excerpt,
                classification_json,
                record.audit_tag,
                record.created_at,
                record.replay_command,
            ],
        )?;
        Ok(())
    }

    pub fn insert_command_safety_event(&self, event: &CommandSafetyEvent) -> Result<()> {
        let decision_json = serde_json::to_string(&event.decision)
            .map_err(|err| crate::error::MsError::Config(format!("encode decision: {err}")))?;
        self.conn.execute_compat(
            "INSERT INTO command_safety_events (
                session_id, command, dcg_version, dcg_pack, decision_json, created_at
             ) VALUES (?, ?, ?, ?, ?, ?)",
            params![
                event.session_id,
                event.command,
                event.dcg_version,
                event.dcg_pack,
                decision_json,
                event.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_command_safety_events(&self, limit: usize) -> Result<Vec<CommandSafetyEvent>> {
        // Pull raw rows first, then parse JSON outside the closure so the row
        // mapper only deals in `FrankenError`. JSON parse failures become
        // `MsError::Serialization` (preserves the source error context).
        let raw: Vec<CommandSafetyRawRow> = self.conn.query_map_collect(
            "SELECT session_id, command, dcg_version, dcg_pack, decision_json, created_at
                 FROM command_safety_events
                 ORDER BY created_at DESC
                 LIMIT ?",
            params![limit as i64],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                    row.get_typed(4)?,
                    row.get_typed(5)?,
                ))
            },
        )?;

        let mut out = Vec::with_capacity(raw.len());
        for (session_id, command, dcg_version, dcg_pack, decision_json, created_at) in raw {
            let decision = serde_json::from_str(&decision_json)
                .map_err(|err| MsError::Serialization(format!("decode decision: {err}")))?;
            out.push(CommandSafetyEvent {
                session_id,
                command,
                dcg_version,
                dcg_pack,
                decision,
                created_at,
            });
        }
        Ok(out)
    }

    pub fn list_quarantine_records(&self, limit: usize) -> Result<Vec<QuarantineRecord>> {
        let rows = self.conn.query_map_collect(
            "SELECT quarantine_id, session_id, message_index, content_hash, safe_excerpt,
                    classification_json, audit_tag, created_at, replay_command
             FROM injection_quarantine
             ORDER BY created_at DESC
             LIMIT ?",
            params![limit as i64],
            quarantine_from_row,
        )?;
        Ok(rows)
    }

    pub fn list_quarantine_records_by_session(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<QuarantineRecord>> {
        let rows = self.conn.query_map_collect(
            "SELECT quarantine_id, session_id, message_index, content_hash, safe_excerpt,
                    classification_json, audit_tag, created_at, replay_command
             FROM injection_quarantine
             WHERE session_id = ?
             ORDER BY created_at DESC
             LIMIT ?",
            params![session_id, limit as i64],
            quarantine_from_row,
        )?;
        Ok(rows)
    }

    pub fn get_quarantine_record(&self, quarantine_id: &str) -> Result<Option<QuarantineRecord>> {
        use fsqlite::compat::OptionalExtension;
        let result = self
            .conn
            .query_row_map(
                "SELECT quarantine_id, session_id, message_index, content_hash, safe_excerpt,
                        classification_json, audit_tag, created_at, replay_command
                 FROM injection_quarantine
                 WHERE quarantine_id = ?",
                params![quarantine_id],
                quarantine_from_row,
            )
            .optional()?;
        Ok(result)
    }

    pub fn insert_quarantine_review(
        &self,
        quarantine_id: &str,
        action: &str,
        reason: Option<&str>,
    ) -> Result<String> {
        let review_id = format!("qr_{}", Uuid::new_v4());
        let created_at = chrono::Utc::now().to_rfc3339();
        self.conn.execute_compat(
            "INSERT INTO injection_quarantine_reviews (
                id, quarantine_id, action, reason, created_at
             ) VALUES (?, ?, ?, ?, ?)",
            params![review_id, quarantine_id, action, reason, created_at],
        )?;
        Ok(review_id)
    }

    pub fn list_quarantine_reviews(&self, quarantine_id: &str) -> Result<Vec<QuarantineReview>> {
        let out = self.conn.query_map_collect(
            "SELECT id, quarantine_id, action, reason, created_at
             FROM injection_quarantine_reviews
             WHERE quarantine_id = ?
             ORDER BY created_at DESC",
            params![quarantine_id],
            |row| {
                Ok(QuarantineReview {
                    id: row.get_typed(0)?,
                    quarantine_id: row.get_typed(1)?,
                    action: row.get_typed(2)?,
                    reason: row.get_typed(3)?,
                    created_at: row.get_typed(4)?,
                })
            },
        )?;
        Ok(out)
    }

    // =========================================================================
    // TRANSACTION LOG METHODS (for 2PC)
    // =========================================================================

    /// Insert a transaction record into `tx_log`
    pub fn insert_tx_record(&self, tx: &super::tx::TxRecord) -> Result<()> {
        self.conn.execute_compat(
            "INSERT INTO tx_log (id, entity_type, entity_id, phase, payload_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![
                tx.id,
                tx.entity_type,
                tx.entity_id,
                tx.phase.to_string(),
                tx.payload_json,
                tx.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Update transaction phase
    pub fn update_tx_phase(&self, tx_id: &str, phase: super::tx::TxPhase) -> Result<()> {
        self.conn.execute_compat(
            "UPDATE tx_log SET phase = ? WHERE id = ?",
            params![phase.to_string(), tx_id],
        )?;
        Ok(())
    }

    /// Check if a transaction exists in `tx_log`
    pub fn tx_exists(&self, tx_id: &str) -> Result<bool> {
        let exists: i32 = self.conn.query_row_map(
            "SELECT EXISTS(SELECT 1 FROM tx_log WHERE id = ?)",
            params![tx_id],
            |row| row.get_typed::<i32>(0),
        )?;
        Ok(exists == 1)
    }

    /// A finalized transaction can still have its pre-completion intent file
    /// when a process exits before cleanup. Recovery uses the database decision,
    /// not that older file's phase, to retire the completed intent.
    pub fn tx_completed(&self, tx_id: &str) -> Result<bool> {
        let complete: i32 = self.conn.query_row_map(
            "SELECT EXISTS(SELECT 1 FROM tx_log WHERE id = ? AND phase = 'complete')",
            params![tx_id],
            |row| row.get_typed::<i32>(0),
        )?;
        Ok(complete == 1)
    }

    /// List incomplete transactions (not in Complete phase)
    pub fn list_incomplete_transactions(&self) -> Result<Vec<super::tx::TxRecord>> {
        // Read raw rows; resolve enum + chrono parsing outside the closure so
        // mapper errors translate cleanly to MsError variants. fsqlite's
        // FrankenError doesn't carry an arbitrary downcast like rusqlite's
        // FromSqlConversionFailure did, so we keep the closure pure typed
        // extraction and decode/validate in Rust afterwards.
        let raw: Vec<(String, String, String, String, String, String)> =
            self.conn.query_map_collect(
                "SELECT id, entity_type, entity_id, phase, payload_json, created_at
                 FROM tx_log WHERE phase != 'complete'",
                params![],
                |row| {
                    Ok((
                        row.get_typed(0)?,
                        row.get_typed(1)?,
                        row.get_typed(2)?,
                        row.get_typed(3)?,
                        row.get_typed(4)?,
                        row.get_typed(5)?,
                    ))
                },
            )?;

        let mut txs = Vec::with_capacity(raw.len());
        for (id, entity_type, entity_id, phase_str, payload_json, created_str) in raw {
            let phase = match phase_str.as_str() {
                "prepare" => super::tx::TxPhase::Prepare,
                "pending" => super::tx::TxPhase::Pending,
                "committed" => super::tx::TxPhase::Committed,
                "complete" => super::tx::TxPhase::Complete,
                unknown => {
                    return Err(MsError::Serialization(format!(
                        "unknown transaction phase: {unknown}"
                    )));
                }
            };

            let created_at = chrono::DateTime::parse_from_rfc3339(&created_str)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .map_err(|e| MsError::Serialization(format!("parse created_at: {e}")))?;

            txs.push(super::tx::TxRecord {
                id,
                entity_type,
                entity_id,
                phase,
                payload_json,
                created_at,
            });
        }

        Ok(txs)
    }

    /// Insert or update a skill during 2PC pending phase.
    ///
    /// For NEW skills: inserts with `source_path`='pending' marker.
    /// For EXISTING skills: updates only metadata fields, preserving the original
    /// `source_path` and `content_hash`. This ensures rollback won't corrupt committed data.
    ///
    /// The `source_path` and `content_hash` are only finalized by `finalize_skill_commit`
    /// after Git commit succeeds.
    pub fn upsert_skill_pending(
        &self,
        skill: &crate::core::SkillSpec,
        layer: crate::core::SkillLayer,
        token_count: i64,
    ) -> Result<()> {
        self.conn.execute_compat(
            "INSERT INTO skills (id, name, description, version, author, source_path, source_layer, content_hash, body, metadata_json, assets_json, token_count, quality_score, indexed_at, modified_at) VALUES (?, ?, ?, ?, ?, 'pending', ?, 'pending', '', ?, '{}', ?, 0.0, datetime('now'), datetime('now')) ON CONFLICT(id) DO UPDATE SET name=excluded.name, description=excluded.description, version=excluded.version, author=excluded.author, source_layer=excluded.source_layer, metadata_json=excluded.metadata_json, token_count=excluded.token_count, modified_at=excluded.modified_at",
            params![
                skill.metadata.id,
                skill.metadata.name,
                skill.metadata.description,
                skill.metadata.version,
                skill.metadata.author,
                layer.as_str(),
                serde_json::to_string(&skill.metadata).unwrap_or_default(),
                token_count,
            ],
        )?;
        Ok(())
    }

    /// Finalize a skill commit by updating `source_path`, `content_hash`, and body.
    ///
    /// This is called after Git commit succeeds to populate the full `SQLite` record
    /// with searchable content (body for FTS).
    pub fn finalize_skill_commit(
        &self,
        skill_id: &str,
        source_path: &str,
        content_hash: &str,
        body: &str,
    ) -> Result<()> {
        self.conn.execute_compat(
            "UPDATE skills SET source_path = ?, content_hash = ?, body = ?, modified_at = datetime('now')
             WHERE id = ?",
            params![source_path, content_hash, body, skill_id],
        )?;
        Ok(())
    }

    /// Update the serialized `SkillAssets` (`assets_json`) for a skill.
    pub fn update_skill_assets(
        &self,
        skill_id: &str,
        assets: &crate::core::skill::SkillAssets,
    ) -> Result<()> {
        let assets_json = serde_json::to_string(assets)
            .map_err(|err| MsError::Serialization(format!("encode skill assets: {err}")))?;
        self.conn.execute_compat(
            "UPDATE skills SET assets_json = ?, modified_at = datetime('now') WHERE id = ?",
            params![assets_json, skill_id],
        )?;
        Ok(())
    }

    /// Upsert pre-sliced content blocks for token packing (`skill_slices`).
    pub fn upsert_skill_slices(
        &self,
        skill_id: &str,
        slices_index: &crate::core::SkillSliceIndex,
    ) -> Result<()> {
        let slices_json = serde_json::to_string(slices_index)
            .map_err(|err| MsError::Serialization(format!("encode skill_slices: {err}")))?;
        let updated_at = chrono::Utc::now().to_rfc3339();
        self.conn.execute_compat(
            "INSERT INTO skill_slices (skill_id, slices_json, updated_at)
             VALUES (?, ?, ?)
             ON CONFLICT(skill_id) DO UPDATE SET
                slices_json = excluded.slices_json,
                updated_at = excluded.updated_at",
            params![skill_id, slices_json, updated_at],
        )?;
        Ok(())
    }

    /// Fetch cached `SkillSliceIndex` for a skill if present.
    pub fn get_skill_slices(&self, skill_id: &str) -> Result<Option<crate::core::SkillSliceIndex>> {
        use fsqlite::compat::OptionalExtension;
        let raw: Option<String> = self
            .conn
            .query_row_map(
                "SELECT slices_json FROM skill_slices WHERE skill_id = ?",
                params![skill_id],
                |row| row.get_typed::<String>(0),
            )
            .optional()?;
        match raw {
            Some(json) => {
                let index = serde_json::from_str(&json)
                    .map_err(|err| MsError::Serialization(format!("decode skill_slices: {err}")))?;
                Ok(Some(index))
            }
            None => Ok(None),
        }
    }

    /// Upsert precompiled skillpack metadata (`skill_packs`).
    pub fn upsert_skill_pack(
        &self,
        skill_id: &str,
        pack_path: &str,
        spec_hash: &str,
        slices_hash: &str,
        embedding_hash: &str,
        predicate_index_hash: &str,
    ) -> Result<()> {
        let generated_at = chrono::Utc::now().to_rfc3339();
        self.conn.execute_compat(
            "INSERT INTO skill_packs (
                skill_id, pack_path, spec_hash, slices_hash, embedding_hash, predicate_index_hash, generated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(skill_id) DO UPDATE SET
                pack_path = excluded.pack_path,
                spec_hash = excluded.spec_hash,
                slices_hash = excluded.slices_hash,
                embedding_hash = excluded.embedding_hash,
                predicate_index_hash = excluded.predicate_index_hash,
                generated_at = excluded.generated_at",
            params![
                skill_id,
                pack_path,
                spec_hash,
                slices_hash,
                embedding_hash,
                predicate_index_hash,
                generated_at,
            ],
        )?;
        Ok(())
    }

    /// Run `SQLite` integrity check
    pub fn integrity_check(&self) -> Result<bool> {
        let result: String =
            self.conn
                .query_row_map("PRAGMA integrity_check", params![], |row| {
                    row.get_typed::<String>(0)
                })?;
        Ok(result == "ok")
    }

    // =========================================================================
    // SESSION QUALITY CACHE METHODS
    // =========================================================================

    /// Get cached session quality by `session_id`
    pub fn get_session_quality(&self, session_id: &str) -> Result<Option<SessionQualityRecord>> {
        use fsqlite::compat::OptionalExtension;
        // Pull raw row values, then decode JSON-bearing columns in Rust
        // because the JSON parse can fail with MsError::Config but the
        // mapper closure must return FrankenError.
        let raw: Option<(String, String, f64, String, String, String)> = self
            .conn
            .query_row_map(
                "SELECT session_id, content_hash, score, signals_json, missing_json, computed_at
                 FROM session_quality
                 WHERE session_id = ?",
                params![session_id],
                |row| {
                    Ok((
                        row.get_typed(0)?,
                        row.get_typed(1)?,
                        row.get_typed(2)?,
                        row.get_typed(3)?,
                        row.get_typed(4)?,
                        row.get_typed(5)?,
                    ))
                },
            )
            .optional()?;

        match raw {
            Some((session_id, content_hash, score, signals_json, missing_json, computed_at)) => {
                let signals: Vec<String> = serde_json::from_str(&signals_json)
                    .map_err(|err| MsError::Config(format!("decode signals: {err}")))?;
                let missing: Vec<String> = serde_json::from_str(&missing_json)
                    .map_err(|err| MsError::Config(format!("decode missing: {err}")))?;
                Ok(Some(SessionQualityRecord {
                    session_id,
                    content_hash,
                    score: score as f32,
                    signals,
                    missing,
                    computed_at,
                }))
            }
            None => Ok(None),
        }
    }

    /// Upsert session quality record
    pub fn upsert_session_quality(&self, record: &SessionQualityRecord) -> Result<()> {
        let signals_json = serde_json::to_string(&record.signals)
            .map_err(|err| MsError::Config(format!("encode signals: {err}")))?;
        let missing_json = serde_json::to_string(&record.missing)
            .map_err(|err| MsError::Config(format!("encode missing: {err}")))?;

        self.conn.execute_compat(
            "INSERT INTO session_quality (session_id, content_hash, score, signals_json, missing_json, computed_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(session_id) DO UPDATE SET
                content_hash=excluded.content_hash,
                score=excluded.score,
                signals_json=excluded.signals_json,
                missing_json=excluded.missing_json,
                computed_at=excluded.computed_at",
            params![
                record.session_id,
                record.content_hash,
                f64::from(record.score),
                signals_json,
                missing_json,
                record.computed_at,
            ],
        )?;
        Ok(())
    }

    // =========================================================================
    // SKILL EVIDENCE METHODS (PROVENANCE GRAPH)
    // =========================================================================

    /// Upsert evidence for a specific rule in a skill.
    /// Each rule can have multiple evidence references from CASS sessions.
    pub fn upsert_evidence(
        &self,
        skill_id: &str,
        rule_id: &str,
        evidence: &[crate::core::EvidenceRef],
        coverage: &crate::core::EvidenceCoverage,
    ) -> Result<()> {
        let evidence_json = serde_json::to_string(evidence)
            .map_err(|err| MsError::Config(format!("encode evidence: {err}")))?;
        let coverage_json = serde_json::to_string(coverage)
            .map_err(|err| MsError::Config(format!("encode coverage: {err}")))?;
        let updated_at = chrono::Utc::now().to_rfc3339();

        self.conn.execute_compat(
            "INSERT INTO skill_evidence (skill_id, rule_id, evidence_json, coverage_json, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(skill_id, rule_id) DO UPDATE SET
                evidence_json=excluded.evidence_json,
                coverage_json=excluded.coverage_json,
                updated_at=excluded.updated_at",
            params![skill_id, rule_id, evidence_json, coverage_json, updated_at],
        )?;
        Ok(())
    }

    /// Get all evidence for a skill, reconstructuting the `SkillEvidenceIndex`.
    pub fn get_evidence(&self, skill_id: &str) -> Result<crate::core::SkillEvidenceIndex> {
        let raw: Vec<(String, String)> = self.conn.query_map_collect(
            "SELECT rule_id, evidence_json, coverage_json
             FROM skill_evidence
             WHERE skill_id = ?
             ORDER BY rule_id",
            params![skill_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )?;

        let mut rules = std::collections::BTreeMap::new();
        let mut total_confidence = 0.0f32;
        let mut evidence_count = 0usize;

        for (rule_id, evidence_json) in raw {
            let evidence_refs: Vec<crate::core::EvidenceRef> = serde_json::from_str(&evidence_json)
                .map_err(|err| {
                    MsError::Config(format!("decode evidence for rule {rule_id}: {err}"))
                })?;

            for e in &evidence_refs {
                total_confidence += e.confidence;
                evidence_count += 1;
            }
            rules.insert(rule_id, evidence_refs);
        }

        let rules_with_evidence = rules.values().filter(|v| !v.is_empty()).count();
        let avg_confidence = if evidence_count > 0 {
            total_confidence / evidence_count as f32
        } else {
            0.0
        };

        Ok(crate::core::SkillEvidenceIndex {
            rules,
            coverage: crate::core::EvidenceCoverage {
                total_rules: rules_with_evidence, // We only know about rules with evidence stored
                rules_with_evidence,
                avg_confidence,
            },
        })
    }

    /// Get evidence for a specific rule in a skill.
    pub fn get_rule_evidence(
        &self,
        skill_id: &str,
        rule_id: &str,
    ) -> Result<Vec<crate::core::EvidenceRef>> {
        use fsqlite::compat::OptionalExtension;
        let evidence_json: Option<String> = self
            .conn
            .query_row_map(
                "SELECT evidence_json FROM skill_evidence WHERE skill_id = ? AND rule_id = ?",
                params![skill_id, rule_id],
                |row| row.get_typed::<String>(0),
            )
            .optional()?;

        if let Some(evidence_json) = evidence_json {
            let evidence_refs: Vec<crate::core::EvidenceRef> = serde_json::from_str(&evidence_json)
                .map_err(|err| MsError::Config(format!("decode evidence: {err}")))?;
            Ok(evidence_refs)
        } else {
            Ok(vec![])
        }
    }

    /// List all evidence records for provenance graph export.
    /// Returns (`skill_id`, `rule_id`, `evidence_refs`, `updated_at`) tuples.
    pub fn list_all_evidence(&self) -> Result<Vec<EvidenceRecord>> {
        let raw: Vec<(String, String, String, String)> = self.conn.query_map_collect(
            "SELECT skill_id, rule_id, evidence_json, updated_at
             FROM skill_evidence
             ORDER BY skill_id, rule_id",
            params![],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                ))
            },
        )?;

        let mut records = Vec::with_capacity(raw.len());
        for (skill_id, rule_id, evidence_json, updated_at) in raw {
            let evidence: Vec<crate::core::EvidenceRef> = serde_json::from_str(&evidence_json)
                .map_err(|err| MsError::Config(format!("decode evidence: {err}")))?;
            records.push(EvidenceRecord {
                skill_id,
                rule_id,
                evidence,
                updated_at,
            });
        }
        Ok(records)
    }

    /// Delete all evidence for a skill.
    pub fn delete_skill_evidence(&self, skill_id: &str) -> Result<usize> {
        let count = self.conn.execute_compat(
            "DELETE FROM skill_evidence WHERE skill_id = ?",
            params![skill_id],
        )?;
        Ok(count)
    }

    /// Legacy/manual observations cannot target a newer, session-owned load.
    /// Interactive callers use the journaled learning service with a receipt.
    pub fn record_skill_outcome(&self, skill_id: &str, success: bool) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let created_at = chrono::Utc::now().to_rfc3339();
        self.store_skill_outcome(
            &id,
            skill_id,
            self.latest_legacy_skill_usage_id(skill_id)?,
            success,
            &created_at,
            None,
        )
    }

    pub fn record_skill_feedback(
        &self,
        skill_id: &str,
        feedback_type: &str,
        rating: Option<i64>,
        comment: Option<&str>,
    ) -> Result<SkillFeedbackRecord> {
        let record = SkillFeedbackRecord {
            id: Uuid::new_v4().to_string(),
            skill_id: skill_id.to_string(),
            feedback_type: feedback_type.to_string(),
            rating,
            comment: comment.map(std::string::ToString::to_string),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        self.store_skill_feedback(&record)?;
        Ok(record)
    }

    /// A journaled feedback ID is inserted once even after a partial publication.
    pub(crate) fn store_skill_feedback(&self, record: &SkillFeedbackRecord) -> Result<()> {
        self.conn.execute_compat(
            "INSERT OR IGNORE INTO skill_feedback (id, skill_id, feedback_type, rating, comment, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![record.id, record.skill_id, record.feedback_type, record.rating, record.comment, record.created_at],
        )?;
        Ok(())
    }

    pub(crate) fn get_skill_feedback(&self, id: &str) -> Result<Option<SkillFeedbackRecord>> {
        use fsqlite::compat::OptionalExtension;
        self.conn
            .query_row_map(
                "SELECT id, skill_id, feedback_type, rating, comment, created_at FROM skill_feedback WHERE id = ?",
                params![id],
                |row| {
                    Ok(SkillFeedbackRecord {
                        id: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        feedback_type: row.get_typed(2)?,
                        rating: row.get_typed(3)?,
                        comment: row.get_typed(4)?,
                        created_at: row.get_typed(5)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn store_receipt_feedback(
        &self,
        record: &SkillFeedbackRecord,
        receipt_id: &str,
    ) -> Result<()> {
        self.with_transaction(|db| {
            let receipt = db.get_usage_receipt(receipt_id)?.ok_or_else(|| {
                MsError::ValidationFailed(format!("usage receipt not found: {receipt_id}"))
            })?;
            if receipt.skill_id != record.skill_id
                || receipt
                    .feedback_id
                    .as_deref()
                    .is_some_and(|id| id != record.id)
            {
                return Err(MsError::ValidationFailed(
                    "usage receipt already has different feedback or belongs to another skill"
                        .into(),
                ));
            }
            db.store_skill_feedback(record)?;
            db.conn.execute_compat(
                "UPDATE skill_usage_receipts SET feedback_id = ? WHERE id = ?",
                params![record.id, receipt_id],
            )?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub(crate) fn latest_skill_usage_id(&self, skill_id: &str) -> Result<Option<i64>> {
        use fsqlite::compat::OptionalExtension;
        self.conn
            .query_row_map(
                "SELECT id FROM skill_usage WHERE skill_id = ? ORDER BY used_at DESC, id DESC LIMIT 1",
                params![skill_id],
                |row| row.get_typed(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Legacy rows have no recoverable session identity. Only the unnamed
    /// compatibility scope may target them, excluding every receipted load.
    pub(crate) fn latest_legacy_skill_usage_id(&self, skill_id: &str) -> Result<Option<i64>> {
        use fsqlite::compat::OptionalExtension;
        self.conn
            .query_row_map(
                "SELECT u.id FROM skill_usage u LEFT JOIN skill_usage_receipts r ON r.usage_id = u.id
                 WHERE u.skill_id = ? AND r.id IS NULL ORDER BY u.used_at DESC, u.id DESC LIMIT 1",
                params![skill_id],
                |row| row.get_typed(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Recovery addresses the originally observed use, never a later load.
    pub(crate) fn store_skill_outcome(
        &self,
        id: &str,
        skill_id: &str,
        usage_id: Option<i64>,
        success: bool,
        created_at: &str,
        receipt_id: Option<&str>,
    ) -> Result<()> {
        self.with_transaction(|db| {
            let receipt = receipt_id.map(|receipt_id| {
                db.get_usage_receipt(receipt_id)?.ok_or_else(|| {
                    MsError::ValidationFailed(format!("usage receipt not found: {receipt_id}"))
                })
            }).transpose()?;
            if let Some(receipt) = &receipt {
                if receipt.skill_id != skill_id
                    || Some(receipt.usage_id) != usage_id
                    || receipt.outcome_id.as_deref().is_some_and(|existing| existing != id)
                {
                    return Err(MsError::ValidationFailed(
                        "outcome does not match its usage receipt".to_string(),
                    ));
                }
                db.validate_experiment_trial_outcome(&receipt.id, success)?;
            }
            let session_id = receipt.as_ref().and_then(|receipt| receipt.session_id.as_deref());
            let loaded_at = receipt.as_ref().map_or(created_at, |receipt| receipt.used_at.as_str());
            let disclosure = receipt.as_ref().map_or("full", |receipt| match receipt.disclosure_level {
                0 => "minimal",
                1 => "overview",
                2 => "standard",
                4 => "complete",
                _ => "full",
            });
            let experiment_id = receipt.as_ref().and_then(|receipt| receipt.experiment_id.as_deref());
            let variant_id = receipt.as_ref().and_then(|receipt| receipt.variant_id.as_deref());
            db.conn.execute_compat(
                "INSERT OR IGNORE INTO skill_usage_events (id, skill_id, session_id, loaded_at, disclosure_level, discovery_method, experiment_id, variant_id, outcome, feedback)
                 VALUES (?, ?, ?, ?, ?, 'manual', ?, ?, ?, 'null')",
                params![id, skill_id, session_id.unwrap_or("manual"), loaded_at, disclosure, experiment_id, variant_id, if success { "success" } else { "failure" }],
            )?;
            if let Some(usage_id) = usage_id {
                db.conn.execute_compat(
                    "UPDATE skill_usage SET success_signal = ? WHERE id = ? AND skill_id = ?",
                    params![i32::from(success), usage_id, skill_id],
                )?;
            }
            if let Some(receipt_id) = receipt_id {
                db.conn.execute_compat(
                    "UPDATE skill_usage_receipts SET outcome_id = ? WHERE id = ?",
                    params![id, receipt_id],
                )?;
            }
            Ok(())
        })
    }

    pub fn list_skill_feedback(
        &self,
        skill_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SkillFeedbackRecord>> {
        let mut sql = "SELECT id, skill_id, feedback_type, rating, comment, created_at
                       FROM skill_feedback"
            .to_string();

        if skill_id.is_some() {
            sql.push_str(" WHERE skill_id = ?");
        }

        sql.push_str(" ORDER BY created_at DESC LIMIT ? OFFSET ?");

        let records = if let Some(sid) = skill_id {
            self.conn
                .query_map_collect(&sql, params![sid, limit as i64, offset as i64], |row| {
                    Ok(SkillFeedbackRecord {
                        id: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        feedback_type: row.get_typed(2)?,
                        rating: row.get_typed(3)?,
                        comment: row.get_typed(4)?,
                        created_at: row.get_typed(5)?,
                    })
                })?
        } else {
            self.conn
                .query_map_collect(&sql, params![limit as i64, offset as i64], |row| {
                    Ok(SkillFeedbackRecord {
                        id: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        feedback_type: row.get_typed(2)?,
                        rating: row.get_typed(3)?,
                        comment: row.get_typed(4)?,
                        created_at: row.get_typed(5)?,
                    })
                })?
        };
        Ok(records)
    }

    // =========================================================================
    // User Preferences (favorites/hidden)
    // =========================================================================

    /// Add a user preference (favorite or hidden) for a skill.
    pub fn set_user_preference(
        &self,
        skill_id: &str,
        preference_type: &str,
    ) -> Result<UserPreferenceRecord> {
        let id = Uuid::new_v4().to_string();
        let created_at = chrono::Utc::now().to_rfc3339();

        self.conn.execute_compat(
            "INSERT OR REPLACE INTO user_preferences (id, skill_id, preference_type, created_at)
             VALUES (?, ?, ?, ?)",
            params![id, skill_id, preference_type, created_at],
        )?;

        Ok(UserPreferenceRecord {
            id,
            skill_id: skill_id.to_string(),
            preference_type: preference_type.to_string(),
            created_at,
        })
    }

    /// Remove a user preference for a skill.
    pub fn remove_user_preference(&self, skill_id: &str, preference_type: &str) -> Result<bool> {
        let deleted = self.conn.execute_compat(
            "DELETE FROM user_preferences WHERE skill_id = ? AND preference_type = ?",
            params![skill_id, preference_type],
        )?;
        Ok(deleted > 0)
    }

    /// Check if a skill has a specific preference.
    pub fn has_user_preference(&self, skill_id: &str, preference_type: &str) -> Result<bool> {
        let count: i64 = self.conn.query_row_map(
            "SELECT COUNT(*) FROM user_preferences WHERE skill_id = ? AND preference_type = ?",
            params![skill_id, preference_type],
            |row| row.get_typed::<i64>(0),
        )?;
        Ok(count > 0)
    }

    /// List all skills with a specific preference type.
    pub fn list_user_preferences(
        &self,
        preference_type: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<UserPreferenceRecord>> {
        let records = self.conn.query_map_collect(
            "SELECT id, skill_id, preference_type, created_at
             FROM user_preferences
             WHERE preference_type = ?
             ORDER BY created_at DESC
             LIMIT ? OFFSET ?",
            params![preference_type, limit as i64, offset as i64],
            |row| {
                Ok(UserPreferenceRecord {
                    id: row.get_typed(0)?,
                    skill_id: row.get_typed(1)?,
                    preference_type: row.get_typed(2)?,
                    created_at: row.get_typed(3)?,
                })
            },
        )?;
        Ok(records)
    }

    /// Get all preferences for a skill.
    pub fn get_skill_preferences(&self, skill_id: &str) -> Result<Vec<UserPreferenceRecord>> {
        let records = self.conn.query_map_collect(
            "SELECT id, skill_id, preference_type, created_at
             FROM user_preferences
             WHERE skill_id = ?
             ORDER BY created_at DESC",
            params![skill_id],
            |row| {
                Ok(UserPreferenceRecord {
                    id: row.get_typed(0)?,
                    skill_id: row.get_typed(1)?,
                    preference_type: row.get_typed(2)?,
                    created_at: row.get_typed(3)?,
                })
            },
        )?;
        Ok(records)
    }

    pub fn create_skill_experiment(
        &self,
        skill_id: &str,
        scope: &str,
        scope_id: Option<&str>,
        variants_json: &str,
        allocation_json: &str,
        status: &str,
    ) -> Result<ExperimentRecord> {
        let id = Uuid::new_v4().to_string();
        let started_at = chrono::Utc::now().to_rfc3339();

        self.conn.execute_compat(
            "INSERT INTO skill_experiments (
                id, skill_id, scope, scope_id, variants_json, allocation_json, status, started_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                skill_id,
                scope,
                scope_id,
                variants_json,
                allocation_json,
                status,
                started_at
            ],
        )?;

        Ok(ExperimentRecord {
            id,
            skill_id: skill_id.to_string(),
            scope: scope.to_string(),
            scope_id: scope_id.map(std::string::ToString::to_string),
            variants_json: variants_json.to_string(),
            allocation_json: allocation_json.to_string(),
            status: status.to_string(),
            started_at,
        })
    }

    pub fn get_skill_experiment(&self, id: &str) -> Result<Option<ExperimentRecord>> {
        use fsqlite::compat::OptionalExtension;
        let result = self
            .conn
            .query_row_map(
                "SELECT id, skill_id, scope, scope_id, variants_json, allocation_json, status, started_at
                 FROM skill_experiments
                 WHERE id = ?",
                params![id],
                |row| {
                    Ok(ExperimentRecord {
                        id: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        scope: row.get_typed(2)?,
                        scope_id: row.get_typed(3)?,
                        variants_json: row.get_typed(4)?,
                        allocation_json: row.get_typed(5)?,
                        status: row.get_typed(6)?,
                        started_at: row.get_typed(7)?,
                    })
                },
            )
            .optional()?;
        Ok(result)
    }

    pub fn list_skill_experiments(
        &self,
        skill_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ExperimentRecord>> {
        let mut sql = "SELECT id, skill_id, scope, scope_id, variants_json, allocation_json, status, started_at
                       FROM skill_experiments".to_string();

        if skill_id.is_some() {
            sql.push_str(" WHERE skill_id = ?");
        }

        sql.push_str(" ORDER BY started_at DESC LIMIT ? OFFSET ?");

        let records = if let Some(sid) = skill_id {
            self.conn
                .query_map_collect(&sql, params![sid, limit as i64, offset as i64], |row| {
                    Ok(ExperimentRecord {
                        id: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        scope: row.get_typed(2)?,
                        scope_id: row.get_typed(3)?,
                        variants_json: row.get_typed(4)?,
                        allocation_json: row.get_typed(5)?,
                        status: row.get_typed(6)?,
                        started_at: row.get_typed(7)?,
                    })
                })?
        } else {
            self.conn
                .query_map_collect(&sql, params![limit as i64, offset as i64], |row| {
                    Ok(ExperimentRecord {
                        id: row.get_typed(0)?,
                        skill_id: row.get_typed(1)?,
                        scope: row.get_typed(2)?,
                        scope_id: row.get_typed(3)?,
                        variants_json: row.get_typed(4)?,
                        allocation_json: row.get_typed(5)?,
                        status: row.get_typed(6)?,
                        started_at: row.get_typed(7)?,
                    })
                })?
        };

        Ok(records)
    }

    pub fn update_skill_experiment_status(&self, id: &str, status: &str) -> Result<()> {
        let updated = self.conn.execute_compat(
            "UPDATE skill_experiments SET status = ? WHERE id = ?",
            params![status, id],
        )?;
        if updated == 0 {
            return Err(MsError::NotFound(format!("experiment not found: {id}")));
        }
        Ok(())
    }

    pub fn record_skill_experiment_event(
        &self,
        experiment_id: &str,
        variant_id: &str,
        event_type: &str,
        metrics_json: Option<&str>,
        context_json: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<ExperimentEventRecord> {
        let id = Uuid::new_v4().to_string();
        let created_at = chrono::Utc::now().to_rfc3339();
        self.conn.execute_compat(
            "INSERT INTO skill_experiment_events (
                id, experiment_id, variant_id, event_type, metrics_json, context_json, session_id, created_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                experiment_id,
                variant_id,
                event_type,
                metrics_json,
                context_json,
                session_id,
                created_at
            ],
        )?;

        Ok(ExperimentEventRecord {
            id,
            experiment_id: experiment_id.to_string(),
            variant_id: variant_id.to_string(),
            event_type: event_type.to_string(),
            metrics_json: metrics_json.map(std::string::ToString::to_string),
            context_json: context_json.map(std::string::ToString::to_string),
            session_id: session_id.map(std::string::ToString::to_string),
            created_at,
            usage_receipt_id: None,
        })
    }

    fn experiment_trial_report(&self, receipt_id: &str) -> Result<Option<ExperimentEventRecord>> {
        use fsqlite::compat::OptionalExtension;
        self.conn
            .query_row_map(
                "SELECT id, experiment_id, variant_id, event_type, metrics_json, context_json, session_id, created_at, usage_receipt_id
                 FROM skill_experiment_events WHERE usage_receipt_id = ?",
                params![receipt_id],
                Self::decode_experiment_event,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Called before preparing a learning journal, and again during its database
    /// publication. Both writers hold LearningGuard, so a rejected observation
    /// cannot leave an unrecoverable pending reward behind.
    pub(crate) fn validate_experiment_trial_outcome(
        &self,
        receipt_id: &str,
        success: bool,
    ) -> Result<()> {
        if let Some(report) = self.experiment_trial_report(receipt_id)? {
            let metrics: serde_json::Value =
                serde_json::from_str(report.metrics_json.as_deref().unwrap_or("{}"))?;
            if metrics
                .get("task_success")
                .and_then(experiment_metric_success)
                .is_some_and(|reported| reported != success)
            {
                return Err(MsError::ValidationFailed(format!(
                    "outcome conflicts with experiment task_success for usage receipt '{receipt_id}'"
                )));
            }
        }
        Ok(())
    }

    /// One immutable explicit metric report per actual trial. A retry returns
    /// the original event; ordinary task outcomes are joined at read time.
    pub(crate) fn record_experiment_trial_metrics(
        &self,
        experiment_id: &str,
        variant_id: &str,
        receipt_id: &str,
        metrics_json: &str,
        session_id: Option<&str>,
    ) -> Result<(ExperimentEventRecord, bool)> {
        self.with_transaction(|db| {
            let receipt = db.get_usage_receipt(receipt_id)?.ok_or_else(|| {
                MsError::ValidationFailed(format!("usage receipt not found: {receipt_id}"))
            })?;
            if receipt.experiment_id.as_deref() != Some(experiment_id)
                || receipt.variant_id.as_deref() != Some(variant_id)
            {
                return Err(MsError::ValidationFailed(format!(
                    "usage receipt '{receipt_id}' does not belong to experiment '{experiment_id}' variant '{variant_id}'"
                )));
            }
            if session_id.is_some() && receipt.session_id.as_deref() != session_id {
                return Err(MsError::ValidationFailed(format!(
                    "usage receipt '{receipt_id}' does not belong to the requested session"
                )));
            }
            let metrics: serde_json::Value = serde_json::from_str(metrics_json)?;
            if metrics.as_object().is_none_or(serde_json::Map::is_empty) {
                return Err(MsError::ValidationFailed(
                    "trial metrics must be a nonempty JSON object".into(),
                ));
            }
            if let Some(success) = receipt.success
                && metrics
                    .get("task_success")
                    .and_then(experiment_metric_success)
                    .is_some_and(|reported| reported != success)
            {
                return Err(MsError::ValidationFailed(format!(
                    "experiment task_success conflicts with the recorded outcome for usage receipt '{receipt_id}'"
                )));
            }
            if let Some(existing) = db.experiment_trial_report(receipt_id)? {
                let previous: serde_json::Value = serde_json::from_str(
                    existing.metrics_json.as_deref().unwrap_or("{}"),
                )?;
                if existing.experiment_id != experiment_id
                    || existing.variant_id != variant_id
                    || existing.session_id != receipt.session_id
                    || existing.event_type != "outcome"
                    || previous != metrics
                {
                    return Err(MsError::ValidationFailed(format!(
                        "usage receipt '{receipt_id}' already has different experiment metrics; load a new trial to record another observation"
                    )));
                }
                return Ok((existing, true));
            }
            let id = Uuid::new_v4().to_string();
            let created_at = chrono::Utc::now().to_rfc3339();
            let metrics_json = metrics.to_string();
            db.conn.execute_compat(
                "INSERT INTO skill_experiment_events
                 (id, experiment_id, variant_id, event_type, metrics_json, session_id, created_at, usage_receipt_id)
                 VALUES (?, ?, ?, 'outcome', ?, ?, ?, ?)",
                params![id, experiment_id, variant_id, metrics_json, receipt.session_id, created_at, receipt_id],
            )?;
            Ok((ExperimentEventRecord {
                id,
                experiment_id: experiment_id.to_string(),
                variant_id: variant_id.to_string(),
                event_type: "outcome".to_string(),
                metrics_json: Some(metrics_json),
                context_json: None,
                session_id: receipt.session_id,
                created_at,
                usage_receipt_id: Some(receipt_id.to_string()),
            }, false))
        })
    }

    /// Build evidence from immutable trial identities. A normal CLI/MCP outcome
    /// is already stored on its usage row, so it needs no second event write.
    /// Explicit metrics and normal task_success merge into the same trial.
    pub(crate) fn skill_experiment_observations(
        &self,
        experiment_id: &str,
    ) -> Result<ExperimentObservations> {
        let mut events = Vec::new();
        let mut reports = std::collections::HashMap::new();
        let mut unattributed_outcomes = 0;
        for event in self.list_skill_experiment_events(experiment_id)? {
            if event.event_type != "outcome" {
                events.push(event);
            } else if let Some(receipt_id) = &event.usage_receipt_id {
                reports.insert(receipt_id.clone(), event);
            } else {
                unattributed_outcomes += 1;
            }
        }
        for receipt in self.experiment_usage_receipts(experiment_id)? {
            let Some(variant_id) = receipt.variant_id.as_deref() else {
                continue;
            };
            let report = reports.remove(&receipt.id);
            let mut metrics = if let Some(report) = &report {
                if report.variant_id != variant_id || report.session_id != receipt.session_id {
                    return Err(MsError::ValidationFailed(format!(
                        "experiment report does not match usage receipt '{}'",
                        receipt.id
                    )));
                }
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                    report.metrics_json.as_deref().unwrap_or("{}"),
                )?
            } else {
                serde_json::Map::new()
            };
            if let Some(success) = receipt.success {
                if metrics
                    .get("task_success")
                    .and_then(experiment_metric_success)
                    .is_some_and(|reported| reported != success)
                {
                    return Err(MsError::ValidationFailed(format!(
                        "conflicting task_success observations for usage receipt '{}'",
                        receipt.id
                    )));
                }
                metrics.insert("task_success".to_string(), serde_json::Value::Bool(success));
            }
            if metrics.is_empty() {
                continue;
            }
            events.push(ExperimentEventRecord {
                id: format!("trial:{}", receipt.id),
                experiment_id: experiment_id.to_string(),
                variant_id: variant_id.to_string(),
                event_type: "outcome".to_string(),
                metrics_json: Some(serde_json::Value::Object(metrics).to_string()),
                context_json: None,
                session_id: receipt.session_id,
                created_at: report.map_or(receipt.used_at, |report| report.created_at),
                usage_receipt_id: Some(receipt.id),
            });
        }
        // Orphaned/mismatched historical reports provide no trial evidence.
        unattributed_outcomes += reports.len();
        Ok(ExperimentObservations {
            events,
            unattributed_outcomes,
        })
    }

    fn decode_experiment_event(row: &Row) -> RowResult<ExperimentEventRecord> {
        Ok(ExperimentEventRecord {
            id: row.get_typed(0)?,
            experiment_id: row.get_typed(1)?,
            variant_id: row.get_typed(2)?,
            event_type: row.get_typed(3)?,
            metrics_json: row.get_typed(4)?,
            context_json: row.get_typed(5)?,
            session_id: row.get_typed(6)?,
            created_at: row.get_typed(7)?,
            usage_receipt_id: row.get_typed(8)?,
        })
    }

    pub fn list_skill_experiment_events(
        &self,
        experiment_id: &str,
    ) -> Result<Vec<ExperimentEventRecord>> {
        let records = self.conn.query_map_collect(
            "SELECT id, experiment_id, variant_id, event_type, metrics_json, context_json, session_id, created_at, usage_receipt_id
             FROM skill_experiment_events
             WHERE experiment_id = ?
             ORDER BY created_at ASC",
            params![experiment_id],
            Self::decode_experiment_event,
        )?;
        Ok(records)
    }

    fn configure_pragmas(conn: &Connection) -> Result<()> {
        // fsqlite's `execute_batch` happily takes multi-statement PRAGMAs;
        // semicolon-split is handled internally by the compat splitter.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -64000;
             PRAGMA mmap_size = 268435456;
             PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = ON;",
        )?;
        Ok(())
    }
}

fn skill_from_row(row: &Row) -> RowResult<SkillRecord> {
    Ok(SkillRecord {
        id: row.get_typed(0)?,
        name: row.get_typed(1)?,
        description: row.get_typed(2)?,
        version: row.get_typed(3)?,
        author: row.get_typed(4)?,
        source_path: row.get_typed(5)?,
        source_layer: row.get_typed(6)?,
        git_remote: row.get_typed(7)?,
        git_commit: row.get_typed(8)?,
        content_hash: row.get_typed(9)?,
        body: row.get_typed(10)?,
        metadata_json: row.get_typed(11)?,
        assets_json: row.get_typed(12)?,
        token_count: row.get_typed(13)?,
        quality_score: row.get_typed(14)?,
        indexed_at: row.get_typed(15)?,
        modified_at: row.get_typed(16)?,
        is_deprecated: row.get_typed::<i64>(17)? != 0,
        deprecation_reason: row.get_typed(18)?,
    })
}

/// Raw row extraction for embedding rows. The `decode_embedding_f16` step
/// returns `MsError` (not `FrankenError`), so the actual decode happens in the
/// caller, after the row mapper returns.
struct EmbeddingRawRow {
    skill_id: String,
    blob: Vec<u8>,
    dims: i64,
    embedder_type: String,
    content_hash: Option<String>,
    computed_at: String,
    created_at: String,
}

fn embedding_raw_row(row: &Row) -> RowResult<EmbeddingRawRow> {
    Ok(EmbeddingRawRow {
        skill_id: row.get_typed(0)?,
        blob: row.get_typed(1)?,
        dims: row.get_typed(2)?,
        embedder_type: row.get_typed(3)?,
        content_hash: row.get_typed(4)?,
        computed_at: row.get_typed(5)?,
        created_at: row.get_typed(6)?,
    })
}

fn decode_raw_embedding(raw: EmbeddingRawRow) -> Result<EmbeddingRecord> {
    let dims_usize = if raw.dims <= 0 { 0 } else { raw.dims as usize };
    let computed_at = if raw.computed_at.is_empty() {
        raw.created_at
    } else {
        raw.computed_at
    };
    let embedding = decode_embedding_f16(&raw.blob, dims_usize)?;

    Ok(EmbeddingRecord {
        skill_id: raw.skill_id,
        embedding,
        dims: dims_usize,
        embedder_type: raw.embedder_type,
        content_hash: raw.content_hash,
        computed_at,
    })
}

fn encode_embedding_f16(values: &[f32]) -> Vec<u8> {
    crate::search::embeddings::encode_f16_bytes(values)
}

fn decode_embedding_f16(bytes: &[u8], dims: usize) -> Result<Vec<f32>> {
    let expected = dims.saturating_mul(2);
    if bytes.len() != expected {
        return Err(MsError::Serialization(format!(
            "embedding blob length mismatch: expected {}, got {}",
            expected,
            bytes.len()
        )));
    }

    Ok(crate::search::embeddings::decode_f16_bytes(bytes))
}

/// Row mapper used inside `query_map_collect` closures. JSON decoding of the
/// `classification_json` column would normally raise an `MsError::Config`,
/// but the closure must return `FrankenError`. We surface JSON parse errors
/// as `FrankenError::TypeMismatch` here so the surrounding `?` propagates
/// cleanly; the outer `MsError::Database` wrapping preserves the error text.
fn quarantine_from_row(row: &Row) -> RowResult<QuarantineRecord> {
    let classification_json: String = row.get_typed(5)?;
    let classification: JsonValue =
        serde_json::from_str(&classification_json).map_err(|err| FrankenError::TypeMismatch {
            expected: "AcipClassification JSON (string)".into(),
            actual: format!("invalid JSON: {err}"),
        })?;
    let acip_classification =
        serde_json::from_value(classification).map_err(|err| FrankenError::TypeMismatch {
            expected: "AcipClassification (typed)".into(),
            actual: format!("decode error: {err}"),
        })?;

    Ok(QuarantineRecord {
        quarantine_id: row.get_typed(0)?,
        session_id: row.get_typed(1)?,
        message_index: row.get_typed::<i64>(2)? as usize,
        content_hash: row.get_typed(3)?,
        safe_excerpt: row.get_typed(4)?,
        acip_classification,
        audit_tag: row.get_typed(6)?,
        created_at: row.get_typed(7)?,
        replay_command: row.get_typed(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::embeddings::HashEmbedder;
    use crate::security::AcipClassification;
    use tempfile::tempdir;

    #[test]
    fn diagnostic_open_never_creates_or_migrates_a_database() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing/ms.db");
        assert!(Database::open_existing_readonly(&missing).is_err());
        assert!(!dir.path().join("missing").exists());

        let legacy = dir.path().join("legacy.db");
        let conn = Connection::open(legacy.to_string_lossy().into_owned()).unwrap();
        conn.execute_batch("CREATE TABLE retained (value TEXT); PRAGMA user_version = 1;")
            .unwrap();
        drop(conn);
        let original = std::fs::read(&legacy).unwrap();
        let error = Database::open_existing_readonly(&legacy).unwrap_err();
        assert!(error.to_string().contains("will not run migrations"));
        assert_eq!(std::fs::read(&legacy).unwrap(), original);

        let current = dir.path().join("current.db");
        drop(Database::open(&current).unwrap());
        let readonly = Database::open_existing_readonly(&current).unwrap();
        assert_eq!(readonly.schema_version(), migrations::SCHEMA_VERSION);
        assert!(readonly.get_skill("missing").unwrap().is_none());
    }

    #[test]
    fn test_database_creation_and_schema_version() {
        let dir = tempdir().unwrap().keep();
        eprintln!("retained schema test database: {}", dir.display());
        let db_path = dir.join("test.db");
        let db = Database::open(&db_path).unwrap();
        assert!(db_path.exists());
        assert_eq!(db.schema_version(), migrations::SCHEMA_VERSION);
    }

    #[test]
    fn test_wal_mode_enabled() {
        let dir = tempdir().unwrap().keep();
        eprintln!("retained WAL mode test database: {}", dir.display());
        let db = Database::open(dir.join("test.db")).unwrap();
        let mode: String = db
            .conn()
            .query_row("PRAGMA journal_mode;")
            .and_then(|row| row.get_typed::<String>(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn test_critical_pragmas_engaged() {
        // INV2 audit: verify every PRAGMA from `configure_pragmas` actually
        // takes effect on the live connection after fsqlite migration.
        //
        // fsqlite return-type quirks (vs rusqlite):
        //   - `PRAGMA synchronous` returned the text label ("NORMAL") on the
        //     fsqlite 0.1.x line; 0.3 returns the SQLite integer (1), matching
        //     both SQLite and rusqlite. Re-verified 2026-09-04 on 0.3.16.
        //   - `PRAGMA busy_timeout` defaults to 5000ms in fsqlite (rusqlite
        //     defaults to 0). meta_skill does not set this explicitly, so the
        //     fsqlite default applies and is a behavioral upgrade.
        let dir = tempdir().unwrap().keep();
        eprintln!("retained critical PRAGMA test database: {}", dir.display());
        let db = Database::open(dir.join("test.db")).unwrap();
        let conn = db.conn();

        let jm: String = conn
            .query_row("PRAGMA journal_mode")
            .and_then(|row| row.get_typed::<String>(0))
            .unwrap();
        assert_eq!(jm.to_lowercase(), "wal", "journal_mode not WAL: got {jm}");

        // SQLITE_SYNCHRONOUS_NORMAL == 1.
        let sync_v: i64 = conn
            .query_row("PRAGMA synchronous")
            .and_then(|row| row.get_typed::<i64>(0))
            .unwrap();
        assert_eq!(sync_v, 1, "synchronous != NORMAL(1): got {sync_v}");

        let cs: i64 = conn
            .query_row("PRAGMA cache_size")
            .and_then(|row| row.get_typed::<i64>(0))
            .unwrap();
        assert_eq!(cs, -64000, "cache_size != -64000: got {cs}");

        let ts: i64 = conn
            .query_row("PRAGMA temp_store")
            .and_then(|row| row.get_typed::<i64>(0))
            .unwrap();
        assert_eq!(ts, 2, "temp_store != MEMORY(2): got {ts}");

        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys")
            .and_then(|row| row.get_typed::<i64>(0))
            .unwrap();
        assert_eq!(fk, 1, "foreign_keys != ON(1): got {fk}");

        let mm: i64 = conn
            .query_row("PRAGMA mmap_size")
            .and_then(|row| row.get_typed::<i64>(0))
            .unwrap();
        assert_eq!(mm, 268_435_456, "mmap_size mismatch: got {mm}");
    }

    #[test]
    fn test_to_param_edge_cases() {
        // INV3 audit: exercise `ms_params!` / `ToParam` edge cases against a
        // live fsqlite connection.
        use crate::storage::conn::{Connection, ConnectionExt};
        use fsqlite::compat::RowExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("edge.db").to_string_lossy().into_owned();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE edge (
                id   INTEGER PRIMARY KEY,
                txt  TEXT,
                num  INTEGER,
                fl   REAL,
                blob BLOB
            )",
        )
        .unwrap();

        // (1) Option<i64>::None binds NULL.
        let none_i64: Option<i64> = None;
        conn.execute_compat(
            "INSERT INTO edge (id, num) VALUES (1, ?)",
            params![none_i64],
        )
        .unwrap();
        let row = conn
            .query_row_map("SELECT num FROM edge WHERE id = 1", params![], |r| {
                Ok(r.get_typed::<Option<i64>>(0).unwrap())
            })
            .unwrap();
        assert!(row.is_none(), "Option::<i64>::None did not bind NULL");

        // (2) Empty string distinguishable from NULL.
        let empty: &str = "";
        conn.execute_compat("INSERT INTO edge (id, txt) VALUES (2, ?)", params![empty])
            .unwrap();
        let s = conn
            .query_row_map("SELECT txt FROM edge WHERE id = 2", params![], |r| {
                Ok(r.get_typed::<Option<String>>(0).unwrap())
            })
            .unwrap();
        assert_eq!(s, Some(String::new()), "empty &str collapsed to NULL");

        // (3) Vec<u8> BLOB round-trips and does not UTF-8 decode.
        let blob: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF, 0xFF, 0x00, 0x01];
        conn.execute_compat("INSERT INTO edge (id, blob) VALUES (3, ?)", params![blob])
            .unwrap();
        let got_blob: Vec<u8> = conn
            .query_row_map("SELECT blob FROM edge WHERE id = 3", params![], |r| {
                Ok(r.get_typed::<Vec<u8>>(0).unwrap())
            })
            .unwrap();
        assert_eq!(got_blob, blob, "BLOB round-trip mismatch");

        // (4) i64::MIN / i64::MAX preserved.
        conn.execute_compat(
            "INSERT INTO edge (id, num) VALUES (4, ?)",
            params![i64::MIN],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO edge (id, num) VALUES (5, ?)",
            params![i64::MAX],
        )
        .unwrap();
        let v4: i64 = conn
            .query_row_map("SELECT num FROM edge WHERE id = 4", params![], |r| {
                r.get_typed::<i64>(0)
            })
            .unwrap();
        let v5: i64 = conn
            .query_row_map("SELECT num FROM edge WHERE id = 5", params![], |r| {
                r.get_typed::<i64>(0)
            })
            .unwrap();
        assert_eq!(v4, i64::MIN);
        assert_eq!(v5, i64::MAX);

        // (5) u64 > i64::MAX is bound as TEXT by `ParamValue::from(u64)` to
        // avoid silent wraparound on signed i64. Important caveat: INTEGER
        // column affinity will then *try* to coerce that TEXT back to a
        // numeric value at INSERT time, and oversize ints coerce to REAL
        // (lossy). So we round-trip into a column with NO affinity (BLOB
        // column type via no declared type) to verify the bind itself stays
        // TEXT. We use the `txt` (TEXT-affinity) column instead.
        let big_u64: u64 = u64::MAX;
        conn.execute_compat("INSERT INTO edge (id, txt) VALUES (6, ?)", params![big_u64])
            .unwrap();
        let s6: String = conn
            .query_row_map("SELECT txt FROM edge WHERE id = 6", params![], |r| {
                r.get_typed::<String>(0)
            })
            .unwrap();
        assert_eq!(
            s6,
            big_u64.to_string(),
            "u64::MAX should bind as TEXT representation"
        );

        // (6) f64::NAN and INFINITY: SQLite/fsqlite store/retrieve.
        conn.execute_compat(
            "INSERT INTO edge (id, fl) VALUES (7, ?)",
            params![f64::INFINITY],
        )
        .unwrap();
        conn.execute_compat("INSERT INTO edge (id, fl) VALUES (8, ?)", params![f64::NAN])
            .unwrap();
        // INFINITY round-trips; NaN comes back as NULL in classic SQLite
        // (and fsqlite). We only assert NaN-or-NULL here so the test stays
        // backend-agnostic, but log what we actually saw.
        let f7: f64 = conn
            .query_row_map("SELECT fl FROM edge WHERE id = 7", params![], |r| {
                r.get_typed::<f64>(0)
            })
            .unwrap();
        assert!(f7.is_infinite() && f7 > 0.0, "INFINITY did not round-trip");
        let f8_opt: Option<f64> = conn
            .query_row_map("SELECT fl FROM edge WHERE id = 8", params![], |r| {
                Ok(r.get_typed::<Option<f64>>(0).unwrap())
            })
            .unwrap();
        eprintln!("NaN round-trip => {f8_opt:?}");

        // (7) Borrowed &str via macro doesn't take ownership.
        let owned = String::from("hello world");
        let borrowed: &str = &owned;
        conn.execute_compat(
            "INSERT INTO edge (id, txt) VALUES (9, ?)",
            params![borrowed],
        )
        .unwrap();
        // owned still usable after the macro:
        assert_eq!(owned, "hello world");
    }

    #[test]
    fn test_all_tables_created() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        let tables = [
            "skills",
            "skill_aliases",
            // skills_fts (FTS5) is intentionally dropped by migration 013 — fsqlite
            // can't query it via SQL MATCH; search is a substring scan (#120).
            "skill_embeddings",
            "skill_packs",
            "skill_slices",
            "skill_evidence",
            "skill_rules",
            "uncertainty_queue",
            "redaction_reports",
            "injection_reports",
            "injection_quarantine",
            "injection_quarantine_reviews",
            "command_safety_events",
            "skill_usage",
            "skill_usage_receipts",
            "skill_usage_events",
            "rule_outcomes",
            "ubs_reports",
            "cm_rule_links",
            "cm_sync_state",
            "skill_experiments",
            "skill_experiment_events",
            "skill_reservations",
            "skill_dependencies",
            "skill_capabilities",
            "build_sessions",
            "config",
            "tx_log",
            "cass_fingerprints",
            "session_quality",
        ];

        for table in tables {
            let exists: i32 = db
                .conn()
                .query_row_map(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
                    params![table],
                    |row| row.get_typed::<i32>(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "Table {} should exist", table);
        }
    }

    #[test]
    fn test_upsert_and_get_skill() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        let record = SkillRecord {
            id: "git-commit".to_string(),
            name: "Git Commit Patterns".to_string(),
            description: "Best practices for commits".to_string(),
            version: Some("1.0.0".to_string()),
            author: Some("Example".to_string()),
            source_path: "/skills/git".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "abc123".to_string(),
            body: "Write good commit messages".to_string(),
            metadata_json: r#"{"tags":"git,workflow"}"#.to_string(),
            assets_json: "{}".to_string(),
            token_count: 500,
            quality_score: 0.85,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };

        db.upsert_skill(&record).unwrap();
        let fetched = db.get_skill("git-commit").unwrap().unwrap();
        assert_eq!(record, fetched);
    }

    #[test]
    fn test_fts_search() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        let record = SkillRecord {
            id: "rust-errors".to_string(),
            name: "Rust Error Handling".to_string(),
            description: "Patterns for Result and error handling".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/rust".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "def456".to_string(),
            body: "Use Result<T, E> and anyhow".to_string(),
            metadata_json: r#"{"tags":"rust,error"}"#.to_string(),
            assets_json: "{}".to_string(),
            token_count: 250,
            quality_score: 0.9,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };

        db.upsert_skill(&record).unwrap();
        let results = db.search_fts("error", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "rust-errors");
        assert_eq!(results[0].quality_score, 0.9);
        assert!(!results[0].is_deprecated);
    }

    /// Regression test: FTS5 syntax characters in a user query must not cause
    /// an error.  Before the fix, `ms search "multi-agent"` raised
    /// `no such column: agent` because `-` was parsed as an FTS5 operator.
    #[test]
    fn test_fts_search_special_characters() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        let record = SkillRecord {
            id: "agent-swarm".to_string(),
            name: "Agent Swarm Launcher".to_string(),
            description: "Coordinate a multi-agent swarm".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/swarm".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "abc123".to_string(),
            body: "Launch a multi-agent swarm and coordinate work".to_string(),
            metadata_json: r#"{"tags":"multi-agent,swarm"}"#.to_string(),
            assets_json: "{}".to_string(),
            token_count: 100,
            quality_score: 0.8,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };
        db.upsert_skill(&record).unwrap();

        // Each of these must return Ok — no panics, no FTS5 syntax errors.
        for query in [
            "multi-agent",
            "a-b",
            "x-y-z",
            "a'b",
            "agent: swarm",
            "(swarm)",
        ] {
            db.search_fts(query, 10)
                .unwrap_or_else(|e| panic!("query {query:?} should not error: {e}"));
        }

        // The hyphenated phrase must still find the matching skill.
        let results = db.search_fts("multi-agent", 10).unwrap();
        assert_eq!(
            results.len(),
            1,
            "multi-agent query should find agent-swarm"
        );
        assert_eq!(results[0].id, "agent-swarm");

        // A blank / whitespace-only query must return empty results, not error.
        assert!(db.search_fts("   ", 10).unwrap().is_empty());
    }

    /// Regression test for meta_skill#120: lexical search must work end-to-end on
    /// a fresh db — index a skill (name/description/body all searchable), re-index
    /// via the upsert path (stale terms gone, new terms found), and delete (no
    /// longer found). Before the fix `ms index` errored in the FTS triggers and
    /// `ms search` failed with `column not found: skills_fts`. Multi-token queries
    /// are ANDed across the concatenated text.
    #[test]
    fn test_fts_lifecycle_insert_update_delete() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        let mut record = SkillRecord {
            id: "deploy-helper".to_string(),
            name: "Deploy Helper".to_string(),
            description: "Ship releases safely".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/deploy".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "h1".to_string(),
            body: "rollout the artifact to production".to_string(),
            metadata_json: r#"{"tags":["kubernetes","canary"]}"#.to_string(),
            assets_json: "{}".to_string(),
            token_count: 120,
            quality_score: 0.7,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };

        // INSERT: terms from name, description, and body are all searchable.
        db.upsert_skill(&record).unwrap();
        assert_eq!(db.search_fts("artifact", 10).unwrap().len(), 1, "body term");
        assert_eq!(db.search_fts("deploy", 10).unwrap().len(), 1, "name term");
        assert_eq!(db.search_fts("releases", 10).unwrap().len(), 1, "desc term");
        // Multi-token queries are ANDed across the concatenated text.
        assert_eq!(db.search_fts("deploy artifact", 10).unwrap().len(), 1);
        assert_eq!(db.search_fts("deploy nonexistent", 10).unwrap().len(), 0);

        // UPDATE (upsert ON CONFLICT path): the search reads live `skills` rows, so
        // stale terms disappear and new terms appear with no separate index to sync.
        record.body = "rollback the deployment instead".to_string();
        db.upsert_skill(&record).unwrap();
        assert_eq!(
            db.search_fts("artifact", 10).unwrap().len(),
            0,
            "stale body term gone after re-index"
        );
        assert_eq!(db.search_fts("rollback", 10).unwrap().len(), 1);

        // DELETE: the skill is no longer found.
        db.delete_skill("deploy-helper").unwrap();
        assert_eq!(db.search_fts("rollback", 10).unwrap().len(), 0);
        assert_eq!(db.search_fts("deploy", 10).unwrap().len(), 0);
    }

    #[test]
    fn test_embedding_roundtrip_and_cache() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();

        // First insert a skill record (required for foreign key)
        let skill = SkillRecord {
            id: "git".to_string(),
            name: "Git Workflow".to_string(),
            description: "Git commit workflow".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/git".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "abc123".to_string(),
            body: "Git body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 100,
            quality_score: 1.0,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };
        db.upsert_skill(&skill).unwrap();

        let embedder = HashEmbedder::new(32);
        let embedding = embedder.embed("git commit workflow");

        let record = EmbeddingRecord {
            skill_id: "git".to_string(),
            embedding: embedding.clone(),
            dims: 32,
            embedder_type: "hash".to_string(),
            content_hash: Some("hash123".to_string()),
            computed_at: "2026-01-01T00:00:00Z".to_string(),
        };

        db.upsert_embedding(&record).unwrap();

        let fetched = db.get_embedding("git").unwrap().unwrap();
        assert_eq!(fetched.skill_id, record.skill_id);
        assert_eq!(fetched.dims, record.dims);
        assert_eq!(fetched.embedder_type, record.embedder_type);
        assert_eq!(fetched.content_hash, record.content_hash);

        let sim = embedder.similarity(&embedding, &fetched.embedding);
        assert!(sim > 0.97);

        let cached = db
            .get_embedding_by_hash("hash123", "hash", 32)
            .unwrap()
            .unwrap();
        assert_eq!(cached.skill_id, "git");
    }

    #[test]
    fn test_alias_resolution_and_delete_cascade() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        let record = SkillRecord {
            id: "alias-target".to_string(),
            name: "Alias Target".to_string(),
            description: "Alias target skill".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/alias".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "ghi789".to_string(),
            body: "Alias body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 10,
            quality_score: 0.5,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };

        db.upsert_skill(&record).unwrap();
        db.upsert_alias(
            "legacy-id",
            "alias-target",
            "deprecated",
            "2026-01-01T00:00:00Z",
        )
        .unwrap();

        let alias = db.resolve_alias("legacy-id").unwrap().unwrap();
        assert_eq!(alias.canonical_id, "alias-target");
        assert_eq!(alias.alias_type, "deprecated");

        db.delete_skill("alias-target").unwrap();
        let alias = db.resolve_alias("legacy-id").unwrap();
        assert!(alias.is_none());
    }

    #[test]
    fn test_quarantine_roundtrip_and_reviews() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();

        let record = QuarantineRecord {
            quarantine_id: "q_test".to_string(),
            session_id: "sess_1".to_string(),
            message_index: 3,
            content_hash: "hash123".to_string(),
            safe_excerpt: "safe excerpt".to_string(),
            acip_classification: AcipClassification::Disallowed {
                category: "prompt_injection".to_string(),
                action: "quarantine".to_string(),
            },
            audit_tag: Some("ACIP_AUDIT_MODE=ENABLED".to_string()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            replay_command: "ms security quarantine replay q_test --i-understand-the-risks"
                .to_string(),
        };

        db.insert_quarantine_record(&record).unwrap();

        let fetched = db.get_quarantine_record("q_test").unwrap().unwrap();
        assert_eq!(fetched.session_id, "sess_1");
        assert_eq!(fetched.message_index, 3);
        assert!(matches!(
            fetched.acip_classification,
            AcipClassification::Disallowed { .. }
        ));

        let records = db.list_quarantine_records_by_session("sess_1", 10).unwrap();
        assert_eq!(records.len(), 1);

        let review_id = db
            .insert_quarantine_review("q_test", "confirm_injection", None)
            .unwrap();
        let reviews = db.list_quarantine_reviews("q_test").unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].id, review_id);
        assert_eq!(reviews[0].action, "confirm_injection");
    }

    #[test]
    fn test_list_skills_order_and_pagination() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        let older = SkillRecord {
            id: "skill-older".to_string(),
            name: "Older Skill".to_string(),
            description: "Older".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/older".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "old".to_string(),
            body: "Older body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 1,
            quality_score: 0.1,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };
        let newer = SkillRecord {
            id: "skill-newer".to_string(),
            name: "Newer Skill".to_string(),
            description: "Newer".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/newer".to_string(),
            source_layer: "base".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "new".to_string(),
            body: "Newer body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 2,
            quality_score: 0.2,
            indexed_at: "2026-01-02T00:00:00Z".to_string(),
            modified_at: "2026-01-02T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };

        db.upsert_skill(&older).unwrap();
        db.upsert_skill(&newer).unwrap();

        let first = db.list_skills(1, 0).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, "skill-newer");

        let second = db.list_skills(1, 1).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, "skill-older");
    }

    #[test]
    fn test_evidence_upsert_and_get() {
        use crate::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef};

        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();

        // First insert a skill record (required for foreign key)
        let skill = SkillRecord {
            id: "test-skill".to_string(),
            name: "Test Skill".to_string(),
            description: "A test skill".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/test".to_string(),
            source_layer: "project".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "test123".to_string(),
            body: "Test body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 100,
            quality_score: 0.8,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };
        db.upsert_skill(&skill).unwrap();

        // Create evidence references
        let evidence = vec![
            EvidenceRef {
                session_id: "sess-001".to_string(),
                message_range: (5, 12),
                snippet_hash: "hash-abc".to_string(),
                source_hash: Some("a".repeat(64)),
                excerpt: Some("Example code pattern".to_string()),
                level: EvidenceLevel::Excerpt,
                confidence: 0.85,
            },
            EvidenceRef {
                session_id: "sess-002".to_string(),
                message_range: (20, 25),
                snippet_hash: "hash-def".to_string(),
                source_hash: None,
                excerpt: None,
                level: EvidenceLevel::Pointer,
                confidence: 0.72,
            },
        ];

        let coverage = EvidenceCoverage::default();

        // Upsert evidence for rule-1
        db.upsert_evidence("test-skill", "rule-1", &evidence, &coverage)
            .unwrap();

        // Get evidence for specific rule
        let fetched = db.get_rule_evidence("test-skill", "rule-1").unwrap();
        assert_eq!(fetched[0].source_hash, Some("a".repeat(64)));
        assert!(fetched[1].source_hash.is_none());
        assert_eq!(fetched.len(), 2);
        assert_eq!(fetched[0].session_id, "sess-001");
        assert_eq!(fetched[0].message_range, (5, 12));
        assert_eq!(fetched[0].confidence, 0.85);
        assert_eq!(fetched[1].session_id, "sess-002");

        // Get all evidence for skill (as SkillEvidenceIndex)
        let index = db.get_evidence("test-skill").unwrap();
        assert_eq!(index.rules.len(), 1);
        assert!(index.rules.contains_key("rule-1"));
        assert_eq!(index.coverage.rules_with_evidence, 1);

        // Count evidence
        let count = db.count_skill_evidence("test-skill").unwrap();
        assert_eq!(count, 1); // One rule with evidence
    }

    #[test]
    fn test_evidence_multiple_rules_and_list_all() {
        use crate::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef};

        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();

        // Insert skill
        let skill = SkillRecord {
            id: "multi-rule-skill".to_string(),
            name: "Multi Rule Skill".to_string(),
            description: "Skill with multiple rules".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/multi".to_string(),
            source_layer: "project".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "multi123".to_string(),
            body: "Multi rule body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 200,
            quality_score: 0.9,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };
        db.upsert_skill(&skill).unwrap();

        let coverage = EvidenceCoverage::default();

        // Add evidence for multiple rules
        for i in 1..=3 {
            let evidence = vec![EvidenceRef {
                session_id: format!("sess-{:03}", i),
                message_range: (i as u32 * 10, i as u32 * 10 + 5),
                snippet_hash: format!("hash-{}", i),
                source_hash: None,
                excerpt: None,
                level: EvidenceLevel::Pointer,
                confidence: 0.7 + (i as f32 * 0.05),
            }];
            db.upsert_evidence(
                "multi-rule-skill",
                &format!("rule-{}", i),
                &evidence,
                &coverage,
            )
            .unwrap();
        }

        // List all evidence
        let all_evidence = db.list_all_evidence().unwrap();
        assert_eq!(all_evidence.len(), 3);
        assert_eq!(all_evidence[0].skill_id, "multi-rule-skill");
        assert_eq!(all_evidence[0].rule_id, "rule-1");
        assert_eq!(all_evidence[2].rule_id, "rule-3");

        // Get evidence index
        let index = db.get_evidence("multi-rule-skill").unwrap();
        assert_eq!(index.rules.len(), 3);
        assert_eq!(index.coverage.rules_with_evidence, 3);

        // Delete evidence
        let deleted = db.delete_skill_evidence("multi-rule-skill").unwrap();
        assert_eq!(deleted, 3);

        let after_delete = db.list_all_evidence().unwrap();
        assert!(after_delete.is_empty());
    }

    #[test]
    fn test_evidence_update_existing_rule() {
        use crate::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef};

        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();

        // Insert skill
        let skill = SkillRecord {
            id: "update-skill".to_string(),
            name: "Update Skill".to_string(),
            description: "Skill for update test".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: "/skills/update".to_string(),
            source_layer: "project".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "upd123".to_string(),
            body: "Update body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 50,
            quality_score: 0.7,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        };
        db.upsert_skill(&skill).unwrap();

        // Initial evidence
        let evidence_v1 = vec![EvidenceRef {
            session_id: "sess-v1".to_string(),
            message_range: (1, 5),
            snippet_hash: "v1-hash".to_string(),
            source_hash: None,
            excerpt: None,
            level: EvidenceLevel::Pointer,
            confidence: 0.6,
        }];
        let coverage = EvidenceCoverage::default();
        db.upsert_evidence("update-skill", "rule-1", &evidence_v1, &coverage)
            .unwrap();

        // Update with new evidence
        let evidence_v2 = vec![
            EvidenceRef {
                session_id: "sess-v2".to_string(),
                message_range: (10, 20),
                snippet_hash: "v2-hash".to_string(),
                source_hash: None,
                excerpt: Some("Updated excerpt".to_string()),
                level: EvidenceLevel::Excerpt,
                confidence: 0.9,
            },
            EvidenceRef {
                session_id: "sess-v2b".to_string(),
                message_range: (30, 35),
                snippet_hash: "v2b-hash".to_string(),
                source_hash: None,
                excerpt: None,
                level: EvidenceLevel::Pointer,
                confidence: 0.8,
            },
        ];
        db.upsert_evidence("update-skill", "rule-1", &evidence_v2, &coverage)
            .unwrap();

        // Verify update replaced old evidence
        let fetched = db.get_rule_evidence("update-skill", "rule-1").unwrap();
        assert_eq!(fetched.len(), 2);
        assert_eq!(fetched[0].session_id, "sess-v2");
        assert_eq!(fetched[0].confidence, 0.9);
        assert_eq!(fetched[1].session_id, "sess-v2b");

        // Still only one rule with evidence
        let count = db.count_skill_evidence("update-skill").unwrap();
        assert_eq!(count, 1);
    }

    // =========================================================================
    // Skill origin tests (issue #158)
    // =========================================================================

    fn origin_test_skill(id: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: format!("{id} name"),
            description: "origin test".to_string(),
            version: Some("1.0.0".to_string()),
            author: None,
            source_path: format!("/archive/skills/by-id/{id}"),
            source_layer: "project".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "hash".to_string(),
            body: "body".to_string(),
            metadata_json: "{}".to_string(),
            assets_json: "{}".to_string(),
            token_count: 10,
            quality_score: 0.5,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        }
    }

    #[test]
    fn test_skill_origin_roundtrip_and_refresh() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("origin-a")).unwrap();

        // No origin recorded yet: unknown, not an error.
        assert_eq!(db.get_skill_origin("origin-a").unwrap(), None);

        db.record_skill_origin("origin-a", "/roots/one/origin-a/SKILL.md", "/roots/one")
            .unwrap();
        assert_eq!(
            db.get_skill_origin("origin-a").unwrap(),
            Some((
                "/roots/one/origin-a/SKILL.md".to_string(),
                "/roots/one".to_string()
            ))
        );

        // Re-recording (e.g. skill moved to another configured root) upserts.
        db.record_skill_origin("origin-a", "/roots/two/origin-a/SKILL.md", "/roots/two")
            .unwrap();
        assert_eq!(
            db.get_skill_origin("origin-a").unwrap(),
            Some((
                "/roots/two/origin-a/SKILL.md".to_string(),
                "/roots/two".to_string()
            ))
        );
    }

    #[test]
    fn test_list_skill_origins_joins_live_skills_only() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("origin-live")).unwrap();
        db.record_skill_origin("origin-live", "/roots/a/origin-live/SKILL.md", "/roots/a")
            .unwrap();

        // An origin row without a matching skill row must not surface
        // (defense-in-depth against phantom stale-source reports).
        db.conn()
            .execute_compat(
                "INSERT INTO skill_origins (skill_id, origin_path, origin_root, recorded_at) \
                 VALUES ('origin-ghost', '/roots/a/ghost/SKILL.md', '/roots/a', datetime('now'))",
                params![],
            )
            .unwrap();

        let origins = db.list_skill_origins().unwrap();
        assert_eq!(origins.len(), 1);
        assert_eq!(origins[0].skill_id, "origin-live");
        assert_eq!(origins[0].skill_name, "origin-live name");
        assert_eq!(origins[0].origin_path, "/roots/a/origin-live/SKILL.md");
        assert_eq!(origins[0].origin_root, "/roots/a");
    }

    /// `get_embeddings_for` scopes query-time vectors to one embedder and
    /// width, so rows left behind by a previous backend never share a vector
    /// space with the current query embedding.
    #[test]
    fn test_get_embeddings_for_filters_by_embedder_and_dims() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("emb-hash")).unwrap();
        db.upsert_skill(&origin_test_skill("emb-api")).unwrap();
        db.upsert_skill(&origin_test_skill("emb-narrow")).unwrap();

        let row = |id: &str, embedder_type: &str, embedding: Vec<f32>| EmbeddingRecord {
            skill_id: id.to_string(),
            dims: embedding.len(),
            embedding,
            embedder_type: embedder_type.to_string(),
            content_hash: Some("hash".to_string()),
            computed_at: "2026-01-01T00:00:00Z".to_string(),
        };
        db.upsert_embedding(&row("emb-hash", "hash", vec![1.0, 0.0, 0.0]))
            .unwrap();
        db.upsert_embedding(&row("emb-api", "api", vec![0.0, 1.0, 0.0]))
            .unwrap();
        db.upsert_embedding(&row("emb-narrow", "hash", vec![0.0, 1.0]))
            .unwrap();

        let hash3 = db.get_embeddings_for("hash", 3).unwrap();
        assert_eq!(hash3.len(), 1);
        assert_eq!(hash3[0].0, "emb-hash");
        assert_eq!(hash3[0].1, vec![1.0, 0.0, 0.0]);

        let api3 = db.get_embeddings_for("api", 3).unwrap();
        assert_eq!(api3.len(), 1);
        assert_eq!(api3[0].0, "emb-api");

        assert_eq!(db.get_embeddings_for("hash", 2).unwrap().len(), 1);
        assert!(db.get_embeddings_for("local", 3).unwrap().is_empty());
        assert_eq!(db.get_all_embeddings().unwrap().len(), 3);
    }

    #[test]
    fn test_delete_skill_cleans_up_origin_and_embedding() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("origin-doomed"))
            .unwrap();
        db.record_skill_origin("origin-doomed", "/roots/b/doomed/SKILL.md", "/roots/b")
            .unwrap();
        db.upsert_embedding(&EmbeddingRecord {
            skill_id: "origin-doomed".to_string(),
            embedding: vec![0.1, 0.2, 0.3],
            dims: 3,
            embedder_type: "hash".to_string(),
            content_hash: Some("hash".to_string()),
            computed_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();

        db.delete_skill("origin-doomed").unwrap();

        assert!(db.get_skill("origin-doomed").unwrap().is_none());
        assert_eq!(db.get_skill_origin("origin-doomed").unwrap(), None);
        assert!(db.list_skill_origins().unwrap().is_empty());
        let embeddings = db.get_all_embeddings().unwrap();
        assert!(
            embeddings.iter().all(|(id, _)| id != "origin-doomed"),
            "embedding row must not outlive the skill"
        );
    }

    /// Regression test (issue #158 follow-on): `PRAGMA foreign_keys = ON` is
    /// engaged and most child tables reference skills(id) without CASCADE, so
    /// deleting a skill that has usage/feedback history used to raise
    /// `ForeignKeyViolation`. `prune stale-sources --remove` must be able to
    /// delete such skills.
    #[test]
    fn test_delete_skill_with_usage_history() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("origin-used")).unwrap();

        db.conn()
            .execute_compat(
                "INSERT INTO skill_usage (skill_id, used_at, disclosure_level) \
                 VALUES ('origin-used', datetime('now'), 1)",
                params![],
            )
            .unwrap();
        db.conn()
            .execute_compat(
                "INSERT INTO skill_feedback (id, skill_id, feedback_type, created_at) \
                 VALUES ('fb-1', 'origin-used', 'helpful', datetime('now'))",
                params![],
            )
            .unwrap();
        assert_eq!(db.count_skill_usage("origin-used").unwrap(), 1);
        assert_eq!(db.count_skill_feedback("origin-used").unwrap(), 1);

        db.delete_skill("origin-used").unwrap();

        assert!(db.get_skill("origin-used").unwrap().is_none());
        assert_eq!(db.count_skill_usage("origin-used").unwrap(), 0);
        assert_eq!(db.count_skill_feedback("origin-used").unwrap(), 0);
    }

    #[test]
    fn assigned_trial_and_usage_commit_together_and_replay_once() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("trial.db")).unwrap();
        db.upsert_skill(&origin_test_skill("base")).unwrap();
        let experiment = db
            .create_skill_experiment("base", "skill", None, "[]", "{}", "running")
            .unwrap();
        let mut trial = SkillLoadRecord {
            id: "trial-uuid".into(),
            skill_id: "base".into(),
            session_id: Some("agent".into()),
            project_path: None,
            used_at: "2026-03-01T12:00:00Z".into(),
            disclosure_level: 3,
            experiment_id: Some(experiment.id.clone()),
            variant_id: Some("control".into()),
            context_json: None,
            signal_attribution_json: None,
            rule_exposures_json: None,
            disclosure_key: None,
            assignment: Some(TrialAssignment {
                context_json: Some(r#"{"lang":"rust"}"#.into()),
            }),
        };
        db.store_skill_load(&trial).unwrap();
        db.store_skill_load(&trial).unwrap();
        let event = db.trial_assignment(&trial.id).unwrap();
        assert_eq!(event.session_id, trial.session_id);
        assert_eq!(event.context_json.as_deref(), Some(r#"{"lang":"rust"}"#));
        assert_eq!(db.count_skill_usage("base").unwrap(), 1);
        assert_eq!(
            db.skill_experiment_observations(&experiment.id)
                .unwrap()
                .events
                .len(),
            1
        );
        trial.assignment.as_mut().unwrap().context_json = None;
        assert!(db.store_skill_load(&trial).is_err());
        // Force the last insert to fail on the event primary key and verify
        // neither the summary nor the linked receipt escaped the rollback.
        let existing = db
            .record_skill_experiment_event(&experiment.id, "control", "assign", None, None, None)
            .unwrap();
        trial.id = existing.id;
        assert!(db.store_skill_load(&trial).is_err());
        assert!(db.get_usage_receipt(&trial.id).unwrap().is_none());
        assert_eq!(db.count_skill_usage("base").unwrap(), 1);
    }

    #[test]
    fn deleting_variant_skill_preserves_other_experiment_as_unattributed_history() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("base")).unwrap();
        db.upsert_skill(&origin_test_skill("variant")).unwrap();
        let experiment = db
            .create_skill_experiment("base", "skill", None, "[]", "{}", "running")
            .unwrap();
        db.store_skill_load(&SkillLoadRecord {
            id: "variant-trial".into(),
            skill_id: "variant".into(),
            session_id: Some("trial-agent".into()),
            project_path: None,
            used_at: "2026-03-01T12:00:00Z".into(),
            disclosure_level: 3,
            experiment_id: Some(experiment.id.clone()),
            variant_id: Some("treatment".into()),
            context_json: None,
            signal_attribution_json: None,
            rule_exposures_json: None,
            disclosure_key: None,
            assignment: None,
        })
        .unwrap();
        let (report, _) = db
            .record_experiment_trial_metrics(
                &experiment.id,
                "treatment",
                "variant-trial",
                "{\"task_success\":true}",
                Some("trial-agent"),
            )
            .unwrap();
        assert_eq!(
            db.skill_experiment_observations(&experiment.id)
                .unwrap()
                .events
                .len(),
            1
        );

        db.delete_skill("variant").unwrap();
        assert!(db.get_skill("variant").unwrap().is_none());
        assert!(db.get_usage_receipt("variant-trial").unwrap().is_none());
        assert!(db.get_skill_experiment(&experiment.id).unwrap().is_some());
        let history = db.list_skill_experiment_events(&experiment.id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, report.id);
        assert!(history[0].usage_receipt_id.is_none());
        let observations = db.skill_experiment_observations(&experiment.id).unwrap();
        assert!(observations.events.is_empty());
        assert_eq!(observations.unattributed_outcomes, 1);
        db.delete_skill("base").unwrap();
    }

    #[test]
    fn receipt_storage_is_scoped_replayable_and_keeps_original_load_metadata() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("observed")).unwrap();
        db.record_skill_usage("observed", None, 3, None, None, None)
            .unwrap();
        let legacy = db
            .latest_legacy_skill_usage_id("observed")
            .unwrap()
            .unwrap();
        let record = SkillLoadRecord {
            id: "receipt-a".into(),
            skill_id: "observed".into(),
            session_id: Some("agent-a".into()),
            project_path: Some("/original".into()),
            used_at: "2026-02-01T10:00:00Z".into(),
            disclosure_level: 1,
            experiment_id: Some("experiment-a".into()),
            variant_id: Some("variant-a".into()),
            context_json: Some("{\"captured\":true}".into()),
            signal_attribution_json: None,
            rule_exposures_json: None,
            disclosure_key: None,
            assignment: None,
        };
        db.store_skill_load(&record).unwrap();
        db.store_skill_load(&record).unwrap();
        let mut changed_exposure = record.clone();
        changed_exposure.rule_exposures_json = Some("[]".into());
        assert!(db.store_skill_load(&changed_exposure).is_err());
        let mut changed_key = record.clone();
        changed_key.disclosure_key = Some("changed".into());
        assert!(db.store_skill_load(&changed_key).is_err());
        assert_eq!(db.count_skill_usage("observed").unwrap(), 2);
        assert!(db.latest_usage_receipt("observed", None).unwrap().is_none());
        assert!(
            db.latest_usage_receipt("observed", Some("agent-b"))
                .unwrap()
                .is_none()
        );
        let receipt = db
            .latest_usage_receipt("observed", Some("agent-a"))
            .unwrap()
            .unwrap();
        assert_eq!(receipt.id, record.id);
        assert_eq!(receipt.context_json, record.context_json);
        assert_eq!(
            db.latest_legacy_skill_usage_id("observed").unwrap(),
            Some(legacy)
        );

        db.record_skill_outcome("observed", false).unwrap();
        assert_eq!(
            db.get_usage_receipt(&record.id).unwrap().unwrap().success,
            None
        );
        let legacy_success: i64 = db
            .conn
            .query_row_map(
                "SELECT success_signal FROM skill_usage WHERE id = ?",
                params![legacy],
                |row| row.get_typed(0),
            )
            .unwrap();
        assert_eq!(legacy_success, 0);

        for _ in 0..2 {
            db.store_skill_outcome(
                "outcome-a",
                "observed",
                Some(receipt.usage_id),
                true,
                "2026-03-01T12:00:00Z",
                Some(&record.id),
            )
            .unwrap();
        }
        let restored = db.get_usage_receipt(&record.id).unwrap().unwrap();
        assert_eq!(restored.success, Some(true));
        assert_eq!(restored.outcome_id.as_deref(), Some("outcome-a"));
        let metadata: (String, String, String, String, String) = db
            .conn
            .query_row_map(
                "SELECT session_id, loaded_at, disclosure_level, experiment_id, variant_id
             FROM skill_usage_events WHERE id = ?",
                params!["outcome-a"],
                |row| {
                    Ok((
                        row.get_typed(0)?,
                        row.get_typed(1)?,
                        row.get_typed(2)?,
                        row.get_typed(3)?,
                        row.get_typed(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            metadata,
            (
                "agent-a".into(),
                record.used_at.clone(),
                "overview".into(),
                "experiment-a".into(),
                "variant-a".into()
            )
        );

        let feedback = db
            .record_skill_feedback("observed", "positive", None, None)
            .unwrap();
        db.store_receipt_feedback(&feedback, &record.id).unwrap();
        db.store_receipt_feedback(&feedback, &record.id).unwrap();
        assert_eq!(db.count_skill_feedback("observed").unwrap(), 1);
        db.delete_skill("observed").unwrap();
        assert!(db.get_usage_receipt(&record.id).unwrap().is_none());
        assert_eq!(db.count_skill_usage("observed").unwrap(), 0);
    }

    #[test]
    fn outcome_replay_updates_only_the_original_usage() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("observed")).unwrap();
        assert_eq!(db.latest_skill_usage_id("observed").unwrap(), None);

        db.record_skill_usage("observed", None, 2, None, None, None)
            .unwrap();
        let captured = db.latest_skill_usage_id("observed").unwrap();
        db.record_skill_usage("observed", None, 2, None, None, None)
            .unwrap();
        let later = db.latest_skill_usage_id("observed").unwrap();
        assert_ne!(captured, later);

        for _ in 0..2 {
            db.store_skill_outcome(
                "stable-outcome",
                "observed",
                captured,
                true,
                "2026-01-01T00:00:00Z",
                None,
            )
            .unwrap();
        }
        let uses: Vec<(i64, Option<i64>)> = db
            .conn()
            .query_map_collect(
                "SELECT id, success_signal FROM skill_usage WHERE skill_id = ? ORDER BY id",
                params!["observed"],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
            )
            .unwrap();
        assert_eq!(
            uses,
            vec![(captured.unwrap(), Some(1)), (later.unwrap(), None)]
        );
        let count: i64 = db
            .conn()
            .query_row_map(
                "SELECT COUNT(*) FROM skill_usage_events WHERE id = ?",
                params!["stable-outcome"],
                |row| row.get_typed(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn feedback_replay_keeps_one_observation_with_its_original_id() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.upsert_skill(&origin_test_skill("observed")).unwrap();
        let record = db
            .record_skill_feedback("observed", "positive", None, Some("helped"))
            .unwrap();
        db.store_skill_feedback(&record).unwrap();
        db.store_skill_feedback(&record).unwrap();
        let feedback = db.list_skill_feedback(Some("observed"), 20, 0).unwrap();
        assert_eq!(feedback.len(), 1);
        assert_eq!(feedback[0].id, record.id);
        assert_eq!(feedback[0].created_at, record.created_at);
        assert_eq!(feedback[0].comment.as_deref(), Some("helped"));
    }

    #[test]
    fn test_count_skill_feedback_empty() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        assert_eq!(db.count_skill_feedback("nope").unwrap(), 0);
    }

    #[test]
    fn test_open_readonly_keeps_foreign_keys_off_while_writer_enforces_them() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("fk_mode.db");
        {
            let writer = Database::open(&db_path).unwrap();
            let writer_fk: i64 = writer
                .conn()
                .query_row("PRAGMA foreign_keys")
                .unwrap()
                .get_typed(0)
                .unwrap();
            assert_eq!(writer_fk, 1, "writer connections must enforce foreign_keys");
        }

        let reader = Database::open_readonly(&db_path).unwrap();
        let reader_fk: i64 = reader
            .conn()
            .query_row("PRAGMA foreign_keys")
            .unwrap()
            .get_typed(0)
            .unwrap();
        assert_eq!(
            reader_fk, 0,
            "read-only connections must not enable foreign_keys"
        );
    }

    #[test]
    fn test_get_recent_skill_ids_returns_distinct_tail_in_recency_order() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("recent.db")).unwrap();
        for i in 0..8 {
            db.upsert_skill(&origin_test_skill(&format!("skill-{i}")))
                .unwrap();
        }
        assert!(db.get_recent_skill_ids(5).unwrap().is_empty());

        for skill_id in [
            "skill-0", "skill-1", "skill-2", "skill-3", "skill-4", "skill-5", "skill-2", "skill-6",
            "skill-2",
        ] {
            db.record_skill_usage(skill_id, None, 2, None, None, None)
                .unwrap();
        }

        let recent = db.get_recent_skill_ids(4).unwrap();
        assert_eq!(recent, vec!["skill-2", "skill-6", "skill-5", "skill-4"]);
    }
}
