//! Feature extraction for contextual bandit recommendations.
//!
//! Extracts features from working context for use in contextual multi-armed bandits.
//! Features include project type encodings, time-based features, activity patterns,
//! and historical usage patterns.

use std::collections::HashMap;

use chrono::{Datelike, Local, Timelike};
use serde::{Deserialize, Serialize};

use crate::context::collector::CollectedContext;
use crate::context::detector::ProjectType;
use crate::context::scoring::WorkingContext;

/// Feature vector dimension (project_types + time + activity + history).
/// Project types: 18, Time: 4, Activity: 3, History: 3 = 28 dimensions
pub const FEATURE_DIM: usize = 28;

/// Context features for contextual bandit recommendations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextFeatures {
    /// Routing metadata, deliberately outside the persisted numeric vector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,

    /// Project type one-hot encoding (18 dimensions).
    pub project_type: Vec<f32>,

    /// Time features: [hour_sin, hour_cos, day_sin, day_cos] (4 dimensions).
    pub time_features: Vec<f32>,

    /// Activity features: [files_ratio, tools_present, has_git] (3 dimensions).
    pub activity_features: Vec<f32>,

    /// Historical features: [skill_frequency, recency, session_depth] (3 dimensions).
    pub history_features: Vec<f32>,
}

impl Default for ContextFeatures {
    fn default() -> Self {
        Self {
            project_key: None,
            project_type: vec![0.0; 18],
            time_features: vec![0.0; 4],
            activity_features: vec![0.0; 3],
            history_features: vec![0.5; 3], // Prior for unknown history
        }
    }
}

impl ContextFeatures {
    /// Create a new feature vector with the given components.
    #[must_use]
    pub fn new(
        project_type: Vec<f32>,
        time_features: Vec<f32>,
        activity_features: Vec<f32>,
        history_features: Vec<f32>,
    ) -> Self {
        Self {
            project_key: None,
            project_type,
            time_features,
            activity_features,
            history_features,
        }
    }

    /// Get the total dimension of the feature vector.
    #[must_use]
    pub fn dim(&self) -> usize {
        self.project_type.len()
            + self.time_features.len()
            + self.activity_features.len()
            + self.history_features.len()
    }

    /// Convert to a flat feature vector.
    #[must_use]
    pub fn as_vec(&self) -> Vec<f32> {
        let mut vec = Vec::with_capacity(self.dim());
        vec.extend(&self.project_type);
        vec.extend(&self.time_features);
        vec.extend(&self.activity_features);
        vec.extend(&self.history_features);
        vec
    }

    /// Compute dot product with weights.
    #[must_use]
    pub fn dot(&self, weights: &[f32]) -> f32 {
        let features = self.as_vec();
        features
            .iter()
            .zip(weights.iter())
            .map(|(f, w)| f * w)
            .sum()
    }
}

/// User history for personalization.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserHistory {
    /// Total number of skill loads in history.
    pub total_skill_loads: u64,
    /// Days since last skill load.
    pub days_since_last_use: Option<u32>,
    /// Average session duration in minutes.
    pub avg_session_minutes: f32,
    /// Per-skill load counts.
    pub skill_load_counts: HashMap<String, u64>,
    /// Per-skill last load timestamps.
    pub skill_last_load: HashMap<String, chrono::DateTime<chrono::Utc>>,
}

impl UserHistory {
    /// Build personalization from the selected store's recorded loads.
    ///
    /// All successful CLI and MCP disclosures write `skill_usage`, including
    /// prerequisites. Reading that ledger avoids a second history file that
    /// misses manual loads, double-counts auto-loads, or leaks between stores.
    pub fn from_database(db: &crate::storage::Database) -> crate::error::Result<Self> {
        let (total_skill_loads, skill_load_counts, skill_last_load) = db.get_skill_usage_stats()?;
        let now = chrono::Utc::now();
        let days_since_last_use = skill_last_load.values().max().map(|last_load| {
            u32::try_from(now.signed_duration_since(*last_load).num_days().max(0))
                .unwrap_or(u32::MAX)
        });
        Ok(Self {
            total_skill_loads,
            days_since_last_use,
            skill_load_counts,
            skill_last_load,
            ..Self::default()
        })
    }

    /// Get the frequency score for a skill (0.0-1.0).
    #[must_use]
    pub fn skill_frequency(&self, skill_id: &str) -> f32 {
        if self.total_skill_loads == 0 {
            return 0.0;
        }
        let count = self.skill_load_counts.get(skill_id).copied().unwrap_or(0);
        (count as f32 / self.total_skill_loads as f32).min(1.0)
    }

    /// Get the recency score for a skill (0.0-1.0, higher = more recent).
    #[must_use]
    pub fn skill_recency(&self, skill_id: &str) -> f32 {
        self.skill_recency_at(skill_id, chrono::Utc::now())
    }

    fn skill_recency_at(&self, skill_id: &str, now: chrono::DateTime<chrono::Utc>) -> f32 {
        let Some(last_load) = self.skill_last_load.get(skill_id) else {
            return 0.0;
        };
        let seconds_ago = now.signed_duration_since(*last_load).num_seconds().max(0) as f64;
        // Seven-day half-life, including fractional days. Clock skew must not
        // grant a score above one or make the ranking non-finite.
        (-seconds_ago / (7.0 * 24.0 * 60.0 * 60.0)).exp2() as f32
    }

    /// Record that a skill was loaded.
    pub fn record_skill_load(&mut self, skill_id: &str) {
        let now = chrono::Utc::now();

        // Update total loads
        self.total_skill_loads += 1;

        // Update per-skill count
        *self
            .skill_load_counts
            .entry(skill_id.to_string())
            .or_insert(0) += 1;

        // Update last load timestamp
        self.skill_last_load.insert(skill_id.to_string(), now);

        // Update days_since_last_use (now 0 since we just loaded something)
        self.days_since_last_use = Some(0);
    }

    /// Load user history from a file.
    ///
    /// Returns default history if file doesn't exist or is invalid.
    #[must_use]
    pub fn load(path: &std::path::Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Save user history to a file.
    ///
    /// Creates parent directories if they don't exist.
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, json)
    }

    /// Get the default path for user history storage.
    #[must_use]
    pub fn default_path() -> std::path::PathBuf {
        let base = dirs::data_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        base.join("ms").join("user_history.json")
    }
}

/// Trait for extracting features from context.
pub trait FeatureExtractor: Send + Sync {
    /// Extract features from the given context and user history.
    fn extract(&self, context: &WorkingContext, history: &UserHistory) -> ContextFeatures;

    /// Extract features from collected context.
    fn extract_from_collected(
        &self,
        context: &CollectedContext,
        history: &UserHistory,
    ) -> ContextFeatures;

    /// Get the expected feature dimension.
    fn dim(&self) -> usize;
}

/// Default feature extractor implementation.
#[derive(Debug, Clone, Default)]
pub struct DefaultFeatureExtractor {
    /// Ordered list of project types for one-hot encoding.
    project_types: Vec<ProjectType>,
}

impl DefaultFeatureExtractor {
    /// Create a new default feature extractor.
    #[must_use]
    pub fn new() -> Self {
        Self {
            project_types: vec![
                ProjectType::Rust,
                ProjectType::Node,
                ProjectType::Python,
                ProjectType::Go,
                ProjectType::Java,
                ProjectType::CSharp,
                ProjectType::Ruby,
                ProjectType::Elixir,
                ProjectType::Php,
                ProjectType::Swift,
                ProjectType::Kotlin,
                ProjectType::Scala,
                ProjectType::Haskell,
                ProjectType::Clojure,
                ProjectType::Cpp,
                ProjectType::C,
                ProjectType::Zig,
                ProjectType::Nim,
            ],
        }
    }

    /// Encode project type as one-hot vector.
    fn encode_project_type(&self, primary: Option<ProjectType>) -> Vec<f32> {
        let mut encoding = vec![0.0; self.project_types.len()];
        if let Some(pt) = primary {
            if let Some(idx) = self.project_types.iter().position(|t| *t == pt) {
                encoding[idx] = 1.0;
            }
        }
        encoding
    }

    /// Extract time-based features using cyclical encoding.
    fn extract_time_features(&self) -> Vec<f32> {
        let now = Local::now();
        let hour = now.hour() as f32;
        let day = now.weekday().num_days_from_monday() as f32;

        vec![
            // Hour cyclical encoding
            (hour * std::f32::consts::TAU / 24.0).sin(),
            (hour * std::f32::consts::TAU / 24.0).cos(),
            // Day of week cyclical encoding
            (day * std::f32::consts::TAU / 7.0).sin(),
            (day * std::f32::consts::TAU / 7.0).cos(),
        ]
    }

    /// Extract activity features from working context.
    fn extract_activity_features(&self, context: &WorkingContext) -> Vec<f32> {
        vec![
            // Files ratio (normalized)
            (context.recent_files.len() as f32 / 20.0).min(1.0),
            // Tools present (normalized)
            (context.detected_tools.len() as f32 / 10.0).min(1.0),
            // Has detected projects
            if context.detected_projects.is_empty() {
                0.0
            } else {
                1.0
            },
        ]
    }

    /// Extract activity features from collected context.
    fn extract_activity_features_collected(&self, context: &CollectedContext) -> Vec<f32> {
        vec![
            // Files ratio (normalized)
            (context.recent_files.len() as f32 / 20.0).min(1.0),
            // Tools present (normalized)
            (context.detected_tools.len() as f32 / 10.0).min(1.0),
            // Has git context
            if context.git_context.is_some() {
                1.0
            } else {
                0.0
            },
        ]
    }

    /// Extract historical features from user history.
    fn extract_history_features(&self, history: &UserHistory) -> Vec<f32> {
        vec![
            // Overall activity level (normalized)
            (history.total_skill_loads as f32 / 100.0).min(1.0),
            // Days since last use (inverse, normalized)
            history
                .days_since_last_use
                .map_or(0.5, |d| 1.0 / (1.0 + d as f32)),
            // Session depth (normalized)
            (history.avg_session_minutes / 60.0).min(1.0),
        ]
    }
}

impl FeatureExtractor for DefaultFeatureExtractor {
    fn extract(&self, context: &WorkingContext, history: &UserHistory) -> ContextFeatures {
        let primary_project = context.primary_project_type();

        ContextFeatures::new(
            self.encode_project_type(primary_project),
            self.extract_time_features(),
            self.extract_activity_features(context),
            self.extract_history_features(history),
        )
    }

    fn extract_from_collected(
        &self,
        context: &CollectedContext,
        history: &UserHistory,
    ) -> ContextFeatures {
        let primary_project = context
            .detected_projects
            .iter()
            .max_by(|a, b| {
                a.confidence
                    .partial_cmp(&b.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|d| d.project_type);

        let mut features = ContextFeatures::new(
            self.encode_project_type(primary_project),
            self.extract_time_features(),
            self.extract_activity_features_collected(context),
            self.extract_history_features(history),
        );
        features.project_key = super::context::project_key(context);
        features
    }

    fn dim(&self) -> usize {
        FEATURE_DIM
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::detector::DetectedProject;
    use std::path::PathBuf;

    fn sample_rust_context() -> WorkingContext {
        WorkingContext::new()
            .with_projects(vec![DetectedProject {
                project_type: ProjectType::Rust,
                confidence: 1.0,
                marker_path: PathBuf::from("Cargo.toml"),
                marker_pattern: "Cargo.toml".to_string(),
            }])
            .with_recent_files(vec!["src/main.rs".to_string(), "src/lib.rs".to_string()])
            .with_tools(["cargo", "rustc"].map(String::from))
    }

    fn index_history_skill(db: &crate::storage::Database, id: &str) {
        let now = chrono::Utc::now().to_rfc3339();
        db.upsert_skill(&crate::storage::sqlite::SkillRecord {
            id: id.into(),
            name: id.into(),
            description: "History fixture".into(),
            version: Some("1.0.0".into()),
            author: None,
            source_path: format!("{id}/SKILL.md"),
            source_layer: "project".into(),
            git_remote: None,
            git_commit: None,
            content_hash: format!("{id}-hash"),
            body: "Use this skill.".into(),
            metadata_json: "{}".into(),
            assets_json: "{}".into(),
            token_count: 4,
            quality_score: 0.8,
            indexed_at: now.clone(),
            modified_at: now,
            is_deprecated: false,
            deprecation_reason: None,
        })
        .unwrap();
    }

    #[test]
    fn test_feature_extraction() {
        let extractor = DefaultFeatureExtractor::new();
        let context = sample_rust_context();
        let history = UserHistory::default();

        let features = extractor.extract(&context, &history);

        assert_eq!(features.dim(), FEATURE_DIM);
        // Rust should be encoded in position 0
        assert!((features.project_type[0] - 1.0).abs() < 0.001);
        // Other project types should be 0
        assert!((features.project_type[1]).abs() < 0.001);
    }

    #[test]
    fn test_feature_vector_conversion() {
        let features = ContextFeatures::default();
        let vec = features.as_vec();

        assert_eq!(vec.len(), FEATURE_DIM);
    }

    #[test]
    fn test_dot_product() {
        let features = ContextFeatures {
            project_key: None,
            project_type: vec![1.0, 0.0],
            time_features: vec![0.5, 0.5],
            activity_features: vec![1.0],
            history_features: vec![0.5],
        };
        let weights = vec![2.0, 1.0, 1.0, 1.0, 1.0, 1.0];

        let dot = features.dot(&weights);
        // 1.0*2.0 + 0.0*1.0 + 0.5*1.0 + 0.5*1.0 + 1.0*1.0 + 0.5*1.0 = 4.5
        assert!((dot - 4.5).abs() < 0.001);
    }

    #[test]
    fn test_user_history_skill_frequency() {
        let mut history = UserHistory::default();
        history.total_skill_loads = 100;
        history
            .skill_load_counts
            .insert("rust-errors".to_string(), 10);

        assert!((history.skill_frequency("rust-errors") - 0.1).abs() < 0.001);
        assert!((history.skill_frequency("unknown")).abs() < 0.001);
    }

    #[test]
    fn database_history_tracks_real_loads_and_isolates_stores() {
        let dir = tempfile::tempdir().unwrap();
        let first = crate::storage::Database::open(dir.path().join("first.db")).unwrap();
        let second = crate::storage::Database::open(dir.path().join("second.db")).unwrap();
        let empty = UserHistory::from_database(&first).unwrap();
        assert_eq!(empty.total_skill_loads, 0);
        assert_eq!(empty.days_since_last_use, None);

        for id in ["frequent", "other"] {
            index_history_skill(&first, id);
        }
        index_history_skill(&second, "isolated");
        for skill_id in ["frequent", "frequent", "other"] {
            first
                .record_skill_usage(skill_id, None, 2, None, None, None)
                .unwrap();
        }
        second
            .record_skill_usage("isolated", None, 2, None, None, None)
            .unwrap();

        let history = UserHistory::from_database(&first).unwrap();
        assert_eq!(history.total_skill_loads, 3);
        assert_eq!(history.skill_load_counts["frequent"], 2);
        assert_eq!(history.skill_load_counts["other"], 1);
        assert_eq!(history.days_since_last_use, Some(0));
        assert_eq!(history.skill_last_load.len(), 2);
        assert!((history.skill_frequency("frequent") - 2.0 / 3.0).abs() < 0.001);
        assert!(!history.skill_load_counts.contains_key("isolated"));

        let other = UserHistory::from_database(&second).unwrap();
        assert_eq!(other.total_skill_loads, 1);
        assert_eq!(other.skill_load_counts.len(), 1);
        assert_eq!(other.skill_load_counts["isolated"], 1);
    }

    #[test]
    fn database_history_recomputes_elapsed_days_and_preserves_unparseable_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::Database::open(dir.path().join("history.db")).unwrap();
        for skill_id in ["older", "recent", "invalid"] {
            index_history_skill(&db, skill_id);
            db.record_skill_usage(skill_id, None, 2, None, None, None)
                .unwrap();
        }
        let now = chrono::Utc::now();
        let older = (now - chrono::Duration::days(14)).to_rfc3339();
        let recent = (now - chrono::Duration::days(3) - chrono::Duration::hours(1)).to_rfc3339();
        db.conn()
            .execute_batch(&format!(
                "UPDATE skill_usage SET used_at = '{older}' WHERE skill_id = 'older';
                 UPDATE skill_usage SET used_at = '{recent}' WHERE skill_id = 'recent';
                 UPDATE skill_usage SET used_at = 'invalid timestamp' WHERE skill_id = 'invalid';"
            ))
            .unwrap();

        let history = UserHistory::from_database(&db).unwrap();
        assert_eq!(history.total_skill_loads, 3);
        assert_eq!(history.days_since_last_use, Some(3));
        assert_eq!(history.skill_load_counts["invalid"], 1);
        assert!(!history.skill_last_load.contains_key("invalid"));
        assert!(history.skill_recency("recent") > history.skill_recency("older"));
    }

    #[test]
    fn recency_uses_a_seven_day_half_life_and_bounds_clock_skew() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-15T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut history = UserHistory::default();
        history
            .skill_last_load
            .insert("week".into(), now - chrono::Duration::days(7));
        history
            .skill_last_load
            .insert("half-day".into(), now - chrono::Duration::hours(12));
        history
            .skill_last_load
            .insert("future".into(), now + chrono::Duration::days(30));

        assert!((history.skill_recency_at("week", now) - 0.5).abs() < 0.0001);
        let half_day = history.skill_recency_at("half-day", now);
        assert!(half_day > 0.95 && half_day < 0.96);
        assert_eq!(history.skill_recency_at("future", now), 1.0);
        assert_eq!(history.skill_recency_at("unknown", now), 0.0);
    }

    #[test]
    fn test_time_features_cyclical() {
        let extractor = DefaultFeatureExtractor::new();
        let time_features = extractor.extract_time_features();

        assert_eq!(time_features.len(), 4);
        // Sin and cos should be in [-1, 1]
        for f in &time_features {
            assert!(*f >= -1.0 && *f <= 1.0);
        }
    }

    #[test]
    fn test_empty_context() {
        let extractor = DefaultFeatureExtractor::new();
        let context = WorkingContext::default();
        let history = UserHistory::default();

        let features = extractor.extract(&context, &history);

        // All project type features should be 0
        assert!(features.project_type.iter().all(|f| *f < 0.001));
    }

    #[test]
    fn test_user_history_record_skill_load() {
        let mut history = UserHistory::default();

        history.record_skill_load("rust-errors");
        assert_eq!(history.total_skill_loads, 1);
        assert_eq!(history.skill_load_counts.get("rust-errors"), Some(&1));
        assert!(history.skill_last_load.contains_key("rust-errors"));
        assert_eq!(history.days_since_last_use, Some(0));

        // Load same skill again
        history.record_skill_load("rust-errors");
        assert_eq!(history.total_skill_loads, 2);
        assert_eq!(history.skill_load_counts.get("rust-errors"), Some(&2));

        // Load different skill
        history.record_skill_load("python-async");
        assert_eq!(history.total_skill_loads, 3);
        assert_eq!(history.skill_load_counts.get("python-async"), Some(&1));
    }

    #[test]
    fn test_user_history_persistence() {
        use std::fs;

        // Create a temp directory for the test
        let temp_dir = std::env::temp_dir().join("ms_test_user_history");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let test_path = temp_dir.join("user_history.json");

        // Create and save a history
        let mut history = UserHistory::default();
        history.record_skill_load("test-skill-1");
        history.record_skill_load("test-skill-2");
        history.record_skill_load("test-skill-1");
        history.save(&test_path).unwrap();

        // Load it back
        let loaded = UserHistory::load(&test_path);
        assert_eq!(loaded.total_skill_loads, 3);
        assert_eq!(loaded.skill_load_counts.get("test-skill-1"), Some(&2));
        assert_eq!(loaded.skill_load_counts.get("test-skill-2"), Some(&1));

        // Cleanup
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_user_history_load_nonexistent() {
        let path = std::path::PathBuf::from("/nonexistent/path/history.json");
        let history = UserHistory::load(&path);

        // Should return default
        assert_eq!(history.total_skill_loads, 0);
        assert!(history.skill_load_counts.is_empty());
    }

    #[test]
    fn test_user_history_frequency_after_loads() {
        let mut history = UserHistory::default();

        // Load skills with different frequencies
        for _ in 0..5 {
            history.record_skill_load("frequent-skill");
        }
        history.record_skill_load("rare-skill");

        // frequent-skill: 5/6 = 0.833
        // rare-skill: 1/6 = 0.167
        assert!(history.skill_frequency("frequent-skill") > 0.8);
        assert!(history.skill_frequency("rare-skill") < 0.2);
    }
}
