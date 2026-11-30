use std::collections::HashMap;
use std::path::{Path, PathBuf};

use glob::Pattern;
use serde::{Deserialize, Serialize};

use crate::error::{MsError, Result};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[derive(Default)]
pub enum ConflictStrategy {
    PreferLocal,
    PreferRemote,
    #[default]
    PreferNewest,
    KeepBoth,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteType {
    FileSystem,
    Git,
    Ru,
    JfpCloud,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum RemoteAuth {
    SshKey {
        key_path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        public_key: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passphrase_env: Option<String>,
    },
    Token {
        token_env: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
    },
}

impl RemoteType {
    pub fn from_str(value: &str) -> Result<Self> {
        match value {
            "filesystem" | "fs" => Ok(Self::FileSystem),
            "git" => Ok(Self::Git),
            "ru" | "repo-updater" | "repo_updater" => Ok(Self::Ru),
            "jfp-cloud" | "jfp_cloud" | "jfp" | "cloud" => Ok(Self::JfpCloud),
            _ => Err(MsError::Config(format!(
                "unknown remote type: {value} (use filesystem|git|ru|jfp-cloud)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[derive(Default)]
pub enum SyncDirection {
    PullOnly,
    PushOnly,
    #[default]
    Bidirectional,
}

impl SyncDirection {
    pub fn from_str(value: &str) -> Result<Self> {
        match value {
            "pull-only" | "pull" => Ok(Self::PullOnly),
            "push-only" | "push" => Ok(Self::PushOnly),
            "bidirectional" | "bi" | "both" => Ok(Self::Bidirectional),
            _ => Err(MsError::Config(format!(
                "unknown sync direction: {value} (use pull-only|push-only|bidirectional)"
            ))),
        }
    }

    #[must_use]
    pub const fn allows_pull(self) -> bool {
        matches!(self, Self::PullOnly | Self::Bidirectional)
    }

    #[must_use]
    pub const fn allows_push(self) -> bool {
        matches!(self, Self::PushOnly | Self::Bidirectional)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MachineConfig {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSettings {
    #[serde(default)]
    pub default_conflict_strategy: ConflictStrategy,
    #[serde(default)]
    pub auto_sync_on_change: bool,
    #[serde(default)]
    pub auto_sync_interval_minutes: u32,
    #[serde(default)]
    pub sync_on_startup: bool,
    #[serde(default = "default_sync_skills")]
    pub sync_skills: bool,
    #[serde(default)]
    pub sync_bundles: bool,
}

const fn default_sync_skills() -> bool {
    true
}

impl Default for SyncSettings {
    fn default() -> Self {
        Self {
            default_conflict_strategy: ConflictStrategy::default(),
            auto_sync_on_change: false,
            auto_sync_interval_minutes: 0,
            sync_on_startup: false,
            sync_skills: true,
            sync_bundles: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub remote_type: RemoteType,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<RemoteAuth>,
    #[serde(default = "default_remote_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub direction: SyncDirection,
    #[serde(default)]
    pub auto_sync: bool,
    /// Skill-ID glob patterns to exclude. Exclusions take precedence over inclusions.
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    /// Skill-ID glob allowlist. An empty list includes every skill.
    #[serde(default)]
    pub include_patterns: Vec<String>,
}

/// A remote's selection, compiled before any transport or archive writes.
pub(super) struct SkillFilter {
    include: Vec<Pattern>,
    exclude: Vec<Pattern>,
}

impl SkillFilter {
    pub(super) fn matches(&self, skill_id: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|pattern| pattern.matches(skill_id)))
            && !self.exclude.iter().any(|pattern| pattern.matches(skill_id))
    }
}

const fn default_remote_enabled() -> bool {
    true
}

impl RemoteConfig {
    pub fn new(name: impl Into<String>, remote_type: RemoteType, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            remote_type,
            url: url.into(),
            branch: None,
            auth: None,
            enabled: true,
            direction: SyncDirection::default(),
            auto_sync: false,
            exclude_patterns: Vec::new(),
            include_patterns: Vec::new(),
        }
    }

    pub fn validate_skill_patterns(&self) -> Result<()> {
        self.skill_filter().map(|_| ())
    }

    pub(super) fn skill_filter(&self) -> Result<SkillFilter> {
        let compile = |field: &str, patterns: &[String]| -> Result<Vec<Pattern>> {
            patterns
                .iter()
                .map(|pattern| {
                    if pattern.trim().is_empty() {
                        return Err(MsError::Config(format!(
                            "remote {} {field} must not contain an empty skill-ID pattern",
                            self.name
                        )));
                    }
                    Pattern::new(pattern).map_err(|error| {
                        MsError::Config(format!(
                            "remote {} has invalid {field} pattern {pattern:?}: {error}",
                            self.name
                        ))
                    })
                })
                .collect()
        };
        let filter = SkillFilter {
            include: compile("include_patterns", &self.include_patterns)?,
            exclude: compile("exclude_patterns", &self.exclude_patterns)?,
        };
        if self.remote_type == RemoteType::Ru
            && (!self.include_patterns.is_empty() || !self.exclude_patterns.is_empty())
        {
            return Err(MsError::Config(format!(
                "remote {} uses ru, which synchronizes whole repositories and does not support \
                 skill-ID include_patterns or exclude_patterns; use a filesystem, git, or \
                 jfp-cloud remote for selective skill sync",
                self.name
            )));
        }
        Ok(filter)
    }
}

pub fn validate_remote_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(MsError::Config("remote name must be non-empty".to_string()));
    }
    if trimmed.contains("..") || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(MsError::Config(
            "remote name must not contain path separators or '..'".to_string(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SyncConfig {
    #[serde(default)]
    pub machine: MachineConfig,
    #[serde(default)]
    pub sync: SyncSettings,
    #[serde(default)]
    pub remotes: Vec<RemoteConfig>,
    #[serde(default)]
    pub conflict_strategies: HashMap<String, ConflictStrategy>,
}

impl SyncConfig {
    pub fn path() -> Result<PathBuf> {
        let base = dirs::config_dir()
            .ok_or_else(|| MsError::MissingConfig("config directory not found".to_string()))?;
        Ok(base.join("ms").join("sync.toml"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let contents = std::fs::read_to_string(path).map_err(|err| {
            MsError::Config(format!("read sync config {}: {err}", path.display()))
        })?;
        let config: Self = toml::from_str(&contents).map_err(|err| {
            MsError::Config(format!("parse sync config {}: {err}", path.display()))
        })?;
        config.validate_skill_patterns()?;
        Ok(config)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.validate_skill_patterns()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| MsError::Config(format!("create sync config dir: {err}")))?;
        }
        let rendered = toml::to_string_pretty(self)
            .map_err(|err| MsError::Config(format!("render sync config: {err}")))?;
        std::fs::write(path, rendered).map_err(|err| {
            MsError::Config(format!("write sync config {}: {err}", path.display()))
        })?;
        Ok(())
    }

    pub fn validate_skill_patterns(&self) -> Result<()> {
        for remote in &self.remotes {
            remote.validate_skill_patterns()?;
        }
        Ok(())
    }

    pub fn upsert_remote(&mut self, remote: RemoteConfig) {
        if let Some(existing) = self.remotes.iter_mut().find(|r| r.name == remote.name) {
            *existing = remote;
        } else {
            self.remotes.push(remote);
        }
    }

    pub fn remove_remote(&mut self, name: &str) -> bool {
        let before = self.remotes.len();
        self.remotes.retain(|r| r.name != name);
        before != self.remotes.len()
    }

    #[must_use]
    pub fn remote(&self, name: &str) -> Option<&RemoteConfig> {
        self.remotes.iter().find(|r| r.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_sync_config_has_sections() {
        let config = SyncConfig::default();
        assert!(config.remotes.is_empty());
        assert!(matches!(
            config.sync.default_conflict_strategy,
            ConflictStrategy::PreferNewest
        ));
        assert!(config.sync.sync_skills);
    }

    #[test]
    fn remote_roundtrip() {
        let mut config = SyncConfig::default();
        config.upsert_remote(RemoteConfig {
            name: "origin".to_string(),
            remote_type: RemoteType::FileSystem,
            url: "/tmp/skills".to_string(),
            branch: None,
            auth: None,
            enabled: true,
            direction: SyncDirection::PullOnly,
            auto_sync: false,
            exclude_patterns: vec!["draft-*".to_string()],
            include_patterns: vec![],
        });

        let rendered = toml::to_string_pretty(&config).unwrap();
        let parsed: SyncConfig = toml::from_str(&rendered).unwrap();
        assert_eq!(parsed.remotes.len(), 1);
        assert_eq!(parsed.remotes[0].name, "origin");
        assert_eq!(parsed.remotes[0].direction, SyncDirection::PullOnly);
    }

    #[test]
    fn skill_filter_includes_all_by_default_and_exclusions_win() {
        let mut remote = RemoteConfig::new("shared", RemoteType::FileSystem, "/tmp/skills");
        assert!(remote.skill_filter().unwrap().matches("anything"));
        remote.include_patterns = vec!["rust-*".to_string(), "python-?".to_string()];
        remote.exclude_patterns = vec!["*-private".to_string()];
        let filter = remote.skill_filter().unwrap();
        assert!(filter.matches("rust-errors"));
        assert!(filter.matches("python-a"));
        assert!(!filter.matches("python-long"));
        assert!(!filter.matches("rust-private"));
        assert!(!filter.matches("unrelated"));
        assert!(!filter.matches("Rust-errors"));
    }

    #[test]
    fn skill_filter_validates_every_pattern_before_saving() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config/sync.toml");
        let mut config = SyncConfig::default();
        let mut remote = RemoteConfig::new("shared", RemoteType::Git, "example");
        remote.exclude_patterns = vec!["private-*".to_string(), "[".to_string()];
        config.upsert_remote(remote.clone());
        let error = config.save_to(&path).unwrap_err().to_string();
        assert!(error.contains("shared") && error.contains("exclude_patterns"));
        assert!(!path.parent().unwrap().exists());
        remote.exclude_patterns.clear();
        remote.include_patterns = vec!["  ".to_string()];
        assert!(remote.validate_skill_patterns().is_err());
    }

    #[test]
    fn skill_filter_rejects_unsupported_ru_selection() {
        let mut remote = RemoteConfig::new("repositories", RemoteType::Ru, "");
        assert!(remote.validate_skill_patterns().is_ok());
        remote.exclude_patterns = vec!["private-*".to_string()];
        let error = remote.validate_skill_patterns().unwrap_err().to_string();
        assert!(error.contains("whole repositories") && error.contains("selective skill sync"));
    }

    #[test]
    fn validate_remote_name_accepts_simple() {
        assert!(validate_remote_name("origin").is_ok());
        assert!(validate_remote_name("backup-1").is_ok());
    }

    #[test]
    fn validate_remote_name_rejects_empty_or_paths() {
        assert!(validate_remote_name("").is_err());
        assert!(validate_remote_name("  ").is_err());
        assert!(validate_remote_name("../origin").is_err());
        assert!(validate_remote_name("org/remote").is_err());
        assert!(validate_remote_name(r"org\remote").is_err());
    }
}
