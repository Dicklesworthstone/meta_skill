use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Once;

use serde::{Deserialize, Serialize};

use crate::error::{MsError, Result};
use crate::security::{AcipConfig, TrustLevel};

/// Keys only the user may set. `ms_root` is the nearest `.ms`, which can arrive with any
/// repository, and each of these runs a program, turns a check off or sends a secret to an
/// address. A table name covers every key in it, including keys added later.
const USER_ONLY_KEYS: &[&str] = &[
    "safety",
    "security",
    "update",
    "agent_mail.endpoint",
    "cass.cass_path",
    "cass.refinement",
    "cm.cm_path",
    "cm.default_flags",
    "ru.ru_path",
    "search.api_endpoint",
    "search.api_key_env",
    "search.model_path",
    "search.tokenizer_path",
];

/// Whether `key` is one a repository's `.ms/config.toml` is not allowed to set.
#[must_use]
pub fn is_user_only_key(key: &str) -> bool {
    USER_ONLY_KEYS.iter().any(|entry| {
        key.strip_prefix(entry)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Whether `path` is the config file of a repository's `.ms`, the one `load_project` strips.
#[must_use]
pub fn is_project_config(path: &Path, ms_root: &Path) -> bool {
    ms_root.ends_with(".ms") && path == ms_root.join("config.toml")
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub skill_paths: SkillPathsConfig,
    #[serde(default)]
    pub layers: LayersConfig,
    #[serde(default)]
    pub disclosure: DisclosureConfig,
    #[serde(default)]
    pub search: SearchConfig,
    #[serde(default)]
    pub cass: CassConfig,
    #[serde(default)]
    pub cm: CmConfig,
    #[serde(default)]
    pub ru: RuConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    #[serde(default)]
    pub robot: RobotConfig,
    #[serde(default)]
    pub agent_mail: AgentMailConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub safety: SafetyConfig,
    #[serde(default)]
    pub auto_load: AutoLoadConfig,
    #[serde(default)]
    pub output: OutputConfig,
}

impl Config {
    pub fn load(explicit_path: Option<&Path>, ms_root: &Path) -> Result<Self> {
        let mut config = Self::default();

        let explicit = explicit_path
            .map(PathBuf::from)
            .or_else(|| std::env::var("MS_CONFIG").ok().map(PathBuf::from));

        if let Some(path) = explicit {
            if let Some(patch) = Self::load_patch(&path)? {
                config.merge_patch(patch);
            }
        } else {
            if let Some(global) = Self::load_global()? {
                config.merge_patch(global);
            }
            if let Some(project) = Self::load_project(ms_root)? {
                config.merge_patch(project);
            }
        }

        config.apply_env_overrides()?;

        Ok(config)
    }

    fn load_global() -> Result<Option<ConfigPatch>> {
        let path = dirs::config_dir()
            .ok_or_else(|| MsError::MissingConfig("config directory not found".to_string()))?
            .join("ms/config.toml");
        Self::load_patch(&path)
    }

    fn load_project(ms_root: &Path) -> Result<Option<ConfigPatch>> {
        let path = ms_root.join("config.toml");
        if !is_project_config(&path, ms_root) {
            return Self::load_patch(&path);
        }
        if !path.exists() {
            return Ok(None);
        }

        let raw = std::fs::read_to_string(&path)
            .map_err(|err| MsError::Config(format!("read config {}: {err}", path.display())))?;
        let mut doc: toml::Value = toml::from_str(&raw)
            .map_err(|err| MsError::Config(format!("parse config {}: {err}", path.display())))?;
        let ignored = strip_user_only_keys(&mut doc)?;
        if !ignored.is_empty() {
            static WARNED: Once = Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    path = %path.display(),
                    keys = %ignored.join(", "),
                    "ignoring settings a project's config can't make; \
                     set them in your own config or the environment"
                );
            });
        }
        let patch = doc
            .try_into()
            .map_err(|err| MsError::Config(format!("parse config {}: {err}", path.display())))?;
        Ok(Some(patch))
    }

    fn load_patch(path: &Path) -> Result<Option<ConfigPatch>> {
        if !path.exists() {
            return Ok(None);
        }

        let raw = std::fs::read_to_string(path)
            .map_err(|err| MsError::Config(format!("read config {}: {err}", path.display())))?;
        let patch = toml::from_str(&raw)
            .map_err(|err| MsError::Config(format!("parse config {}: {err}", path.display())))?;
        Ok(Some(patch))
    }

    fn merge_patch(&mut self, patch: ConfigPatch) {
        if let Some(patch) = patch.skill_paths {
            self.skill_paths.merge(patch);
        }
        if let Some(patch) = patch.layers {
            self.layers.merge(patch);
        }
        if let Some(patch) = patch.disclosure {
            self.disclosure.merge(patch);
        }
        if let Some(patch) = patch.search {
            self.search.merge(patch);
        }
        if let Some(patch) = patch.cass {
            self.cass.merge(patch);
        }
        if let Some(patch) = patch.cm {
            self.cm.merge(patch);
        }
        if let Some(patch) = patch.ru {
            self.ru.merge(patch);
        }
        if let Some(patch) = patch.cache {
            self.cache.merge(patch);
        }
        if let Some(patch) = patch.update {
            self.update.merge(patch);
        }
        if let Some(patch) = patch.robot {
            self.robot.merge(patch);
        }
        if let Some(patch) = patch.agent_mail {
            self.agent_mail.merge(patch);
        }
        if let Some(patch) = patch.security {
            self.security.merge(patch);
        }
        if let Some(patch) = patch.safety {
            self.safety.merge(patch);
        }
        if let Some(patch) = patch.auto_load {
            self.auto_load.merge(patch);
        }
        if let Some(patch) = patch.output {
            self.output.merge(patch);
        }
    }

    fn apply_env_overrides(&mut self) -> Result<()> {
        let robot_env = match env_bool("MS_ROBOT")? {
            Some(v) => v,
            None => env_bool("ROBOT_MODE")?.unwrap_or(false),
        };
        if robot_env {
            self.robot.format = "json".to_string();
            self.robot.include_metadata = true;
        }
        if env_bool("MS_CACHE_DISABLED")?.unwrap_or(false) {
            self.cache.enabled = false;
        }

        if let Some(values) = env_list("MS_SKILL_PATHS_GLOBAL")? {
            self.skill_paths.global = merge_unique(values, &self.skill_paths.global);
        }
        if let Some(values) = env_list("MS_SKILL_PATHS_PROJECT")? {
            self.skill_paths.project = merge_unique(values, &self.skill_paths.project);
        }
        if let Some(values) = env_list("MS_SKILL_PATHS_COMMUNITY")? {
            self.skill_paths.community = merge_unique(values, &self.skill_paths.community);
        }
        if let Some(values) = env_list("MS_SKILL_PATHS_LOCAL")? {
            self.skill_paths.local = merge_unique(values, &self.skill_paths.local);
        }

        if let Some(values) = env_list("MS_LAYERS_PRIORITY")? {
            self.layers.priority = values;
        }
        if let Some(value) = env_bool("MS_LAYERS_AUTO_DETECT")? {
            self.layers.auto_detect = value;
        }
        if let Some(value) = env_bool("MS_LAYERS_PROJECT_OVERRIDES")? {
            self.layers.project_overrides = value;
        }

        if let Some(value) = env_string("MS_DISCLOSURE_DEFAULT_LEVEL") {
            self.disclosure.default_level = value;
        }
        if let Some(value) = env_u32("MS_DISCLOSURE_TOKEN_BUDGET")? {
            self.disclosure.token_budget = value;
        }
        if let Some(value) = env_bool("MS_DISCLOSURE_AUTO_SUGGEST")? {
            self.disclosure.auto_suggest = value;
        }
        if let Some(value) = env_u64("MS_DISCLOSURE_COOLDOWN_SECONDS")? {
            self.disclosure.cooldown_seconds = value;
        }

        if let Some(value) = env_bool("MS_SEARCH_USE_EMBEDDINGS")? {
            self.search.use_embeddings = value;
        }
        if let Some(value) = env_string("MS_SEARCH_EMBEDDING_BACKEND") {
            self.search.embedding_backend = value;
        }
        if let Some(value) = env_u32("MS_SEARCH_EMBEDDING_DIMS")? {
            self.search.embedding_dims = value;
        }
        if let Some(value) = env_string("MS_SEARCH_MODEL_PATH") {
            self.search.model_path = Some(PathBuf::from(value));
        }
        if let Some(value) = env_string("MS_SEARCH_TOKENIZER_PATH") {
            self.search.tokenizer_path = Some(PathBuf::from(value));
        }
        if let Some(value) = env_u32("MS_SEARCH_LOCAL_MAX_TOKENS")? {
            self.search.local_max_tokens = value as usize;
        }
        if let Some(value) = env_string("MS_SEARCH_LOCAL_POOLING") {
            self.search.local_pooling = value;
        }
        if let Some(value) = env_f32("MS_SEARCH_BM25_WEIGHT")? {
            validate_weight("MS_SEARCH_BM25_WEIGHT", value)?;
            self.search.bm25_weight = value;
        }
        if let Some(value) = env_f32("MS_SEARCH_SEMANTIC_WEIGHT")? {
            validate_weight("MS_SEARCH_SEMANTIC_WEIGHT", value)?;
            self.search.semantic_weight = value;
        }

        if let Some(value) = env_bool("MS_CASS_AUTO_DETECT")? {
            self.cass.auto_detect = value;
        }
        if let Some(value) = env_string("MS_CASS_PATH") {
            self.cass.cass_path = Some(value);
        }
        if let Some(value) = env_string("MS_CASS_SESSION_PATTERN") {
            self.cass.session_pattern = value;
        }
        if let Some(value) = env_bool("MS_CM_ENABLED")? {
            self.cm.enabled = value;
        }
        if let Some(value) = env_string("MS_CM_PATH") {
            self.cm.cm_path = Some(value);
        }
        if let Some(values) = env_list("MS_CM_DEFAULT_FLAGS")? {
            self.cm.default_flags = values;
        }

        if let Some(value) = env_bool("MS_CACHE_ENABLED")? {
            self.cache.enabled = value;
        }
        if let Some(value) = env_u32("MS_CACHE_MAX_SIZE_MB")? {
            self.cache.max_size_mb = value;
        }
        if let Some(value) = env_u64("MS_CACHE_TTL_SECONDS")? {
            self.cache.ttl_seconds = value;
        }

        if let Some(value) = env_bool("MS_UPDATE_AUTO_CHECK")? {
            self.update.auto_check = value;
        }
        if let Some(value) = env_u32("MS_UPDATE_CHECK_INTERVAL_HOURS")? {
            self.update.check_interval_hours = value;
        }
        if let Some(value) = env_string("MS_UPDATE_CHANNEL") {
            self.update.channel = value;
        }

        if let Some(value) = env_string("MS_ROBOT_FORMAT") {
            self.robot.format = value;
        }
        if let Some(value) = env_bool("MS_ROBOT_INCLUDE_METADATA")? {
            self.robot.include_metadata = value;
        }

        if let Some(value) = env_bool("MS_AGENT_MAIL_ENABLED")? {
            self.agent_mail.enabled = value;
        }
        if let Some(value) = env_string("MS_AGENT_MAIL_ENDPOINT") {
            self.agent_mail.endpoint = value;
        }
        if let Some(value) = env_string("MS_AGENT_MAIL_PROJECT") {
            self.agent_mail.project_key = value;
        }
        if let Some(value) = env_string("MS_AGENT_MAIL_AGENT") {
            self.agent_mail.agent_name = value;
        }
        if let Some(value) = env_u64("MS_AGENT_MAIL_TIMEOUT_SECS")? {
            self.agent_mail.timeout_secs = value;
        }

        if let Some(value) = env_bool("MS_SECURITY_ACIP_ENABLED")? {
            self.security.acip.enabled = value;
        }
        if let Some(value) = env_string("MS_SECURITY_ACIP_VERSION") {
            self.security.acip.version = value;
        }
        if let Some(value) = env_string("MS_SECURITY_ACIP_PROMPT_PATH") {
            self.security.acip.prompt_path = PathBuf::from(value);
        }
        if let Some(value) = env_bool("MS_SECURITY_ACIP_AUDIT_MODE")? {
            self.security.acip.audit_mode = value;
        }
        if let Some(value) = env_string("MS_SECURITY_ACIP_TRUST_USER_MESSAGES") {
            self.security.acip.trust.user_messages = parse_trust_level(&value)?;
        }
        if let Some(value) = env_string("MS_SECURITY_ACIP_TRUST_ASSISTANT_MESSAGES") {
            self.security.acip.trust.assistant_messages = parse_trust_level(&value)?;
        }
        if let Some(value) = env_string("MS_SECURITY_ACIP_TRUST_TOOL_OUTPUTS") {
            self.security.acip.trust.tool_outputs = parse_trust_level(&value)?;
        }
        if let Some(value) = env_string("MS_SECURITY_ACIP_TRUST_FILE_CONTENTS") {
            self.security.acip.trust.file_contents = parse_trust_level(&value)?;
        }
        if let Some(value) = env_string("MS_SAFETY_DCG_BIN") {
            self.safety.dcg_bin = PathBuf::from(value);
        }
        if let Some(values) = env_list("MS_SAFETY_DCG_PACKS")? {
            self.safety.dcg_packs = values;
        }
        if let Some(value) = env_string("MS_SAFETY_DCG_EXPLAIN_FORMAT") {
            self.safety.dcg_explain_format = value;
        }
        if let Some(value) = env_bool("MS_SAFETY_REQUIRE_VERBATIM_APPROVAL")? {
            self.safety.require_verbatim_approval = value;
        }

        // Auto-load selection and learning config
        if let Some(value) = env_f32("MS_AUTO_LOAD_THRESHOLD")? {
            validate_weight("MS_AUTO_LOAD_THRESHOLD", value)?;
            self.auto_load.threshold = value;
        }
        if let Some(value) = env_u64("MS_AUTO_LOAD_MAX_SKILLS")? {
            let limit = usize::try_from(value)
                .map_err(|_| MsError::Config("MS_AUTO_LOAD_MAX_SKILLS is too large".to_string()))?;
            if limit == 0 {
                return Err(MsError::Config(
                    "MS_AUTO_LOAD_MAX_SKILLS must be greater than zero".to_string(),
                ));
            }
            self.auto_load.max_skills = limit;
        }
        if let Some(value) = env_bool("MS_AUTO_LOAD_LEARNING_ENABLED")? {
            self.auto_load.learning_enabled = value;
        }
        if let Some(value) = env_f32("MS_AUTO_LOAD_EXPLORATION_RATE")? {
            validate_weight("MS_AUTO_LOAD_EXPLORATION_RATE", value)?;
            self.auto_load.exploration_rate = value;
        }
        if let Some(value) = env_f32("MS_AUTO_LOAD_LEARNING_RATE")? {
            validate_weight("MS_AUTO_LOAD_LEARNING_RATE", value)?;
            self.auto_load.learning_rate = value;
        }
        if let Some(value) = env_u64("MS_AUTO_LOAD_COLD_START_THRESHOLD")? {
            self.auto_load.cold_start_threshold = value;
        }
        if let Some(value) = env_f32("MS_AUTO_LOAD_BANDIT_BLEND")? {
            validate_weight("MS_AUTO_LOAD_BANDIT_BLEND", value)?;
            self.auto_load.bandit_blend = value;
        }
        if let Some(value) = env_bool("MS_AUTO_LOAD_PERSIST_STATE")? {
            self.auto_load.persist_state = value;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillPathsConfig {
    #[serde(default)]
    pub global: Vec<String>,
    #[serde(default)]
    pub project: Vec<String>,
    #[serde(default)]
    pub community: Vec<String>,
    #[serde(default)]
    pub local: Vec<String>,
}

impl Default for SkillPathsConfig {
    fn default() -> Self {
        Self {
            global: vec!["~/.local/share/ms/skills".to_string()],
            project: vec![".ms/skills".to_string()],
            community: vec!["~/.local/share/ms/community".to_string()],
            local: Vec::new(),
        }
    }
}

impl SkillPathsConfig {
    fn merge(&mut self, patch: SkillPathsPatch) {
        if let Some(values) = patch.global {
            self.global = merge_unique(values, &self.global);
        }
        if let Some(values) = patch.project {
            self.project = merge_unique(values, &self.project);
        }
        if let Some(values) = patch.community {
            self.community = merge_unique(values, &self.community);
        }
        if let Some(values) = patch.local {
            self.local = merge_unique(values, &self.local);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayersConfig {
    #[serde(default)]
    pub priority: Vec<String>,
    #[serde(default)]
    pub auto_detect: bool,
    #[serde(default)]
    pub project_overrides: bool,
}

impl Default for LayersConfig {
    fn default() -> Self {
        Self {
            priority: vec![
                "project".to_string(),
                "global".to_string(),
                "community".to_string(),
            ],
            auto_detect: true,
            project_overrides: true,
        }
    }
}

impl LayersConfig {
    fn merge(&mut self, patch: LayersPatch) {
        if let Some(values) = patch.priority {
            self.priority = values;
        }
        if let Some(value) = patch.auto_detect {
            self.auto_detect = value;
        }
        if let Some(value) = patch.project_overrides {
            self.project_overrides = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisclosureConfig {
    #[serde(default)]
    pub default_level: String,
    #[serde(default)]
    pub token_budget: u32,
    #[serde(default)]
    pub auto_suggest: bool,
    #[serde(default)]
    pub cooldown_seconds: u64,
}

impl Default for DisclosureConfig {
    fn default() -> Self {
        Self {
            default_level: "moderate".to_string(),
            token_budget: 800,
            auto_suggest: true,
            cooldown_seconds: 300,
        }
    }
}

impl DisclosureConfig {
    fn merge(&mut self, patch: DisclosurePatch) {
        if let Some(value) = patch.default_level {
            self.default_level = value;
        }
        if let Some(value) = patch.token_budget {
            self.token_budget = value;
        }
        if let Some(value) = patch.auto_suggest {
            self.auto_suggest = value;
        }
        if let Some(value) = patch.cooldown_seconds {
            self.cooldown_seconds = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchConfig {
    #[serde(default)]
    pub use_embeddings: bool,
    #[serde(default)]
    pub embedding_backend: String,
    #[serde(default)]
    pub embedding_dims: u32,
    #[serde(default)]
    pub bm25_weight: f32,
    #[serde(default)]
    pub semantic_weight: f32,
    /// API endpoint for embedding service (e.g., `OpenAI`, Voyage)
    #[serde(default)]
    pub api_endpoint: String,
    /// Model name for API embeddings
    #[serde(default)]
    pub api_model: String,
    /// Environment variable containing API key
    #[serde(default)]
    pub api_key_env: String,
    /// Explicit ONNX model file for the local backend. Never downloaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_path: Option<PathBuf>,
    /// Matching Hugging Face tokenizer.json for the local model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer_path: Option<PathBuf>,
    /// Maximum tokens including special tokens for local inference.
    #[serde(default = "default_local_max_tokens")]
    pub local_max_tokens: usize,
    /// Pool token outputs with an attention-masked mean or the CLS token.
    #[serde(default = "default_local_pooling")]
    pub local_pooling: String,
}

const fn default_local_max_tokens() -> usize {
    256
}

fn default_local_pooling() -> String {
    "mean".to_string()
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            use_embeddings: true,
            embedding_backend: "hash".to_string(),
            embedding_dims: 384,
            bm25_weight: 0.5,
            semantic_weight: 0.5,
            api_endpoint: "https://api.openai.com/v1/embeddings".to_string(),
            api_model: "text-embedding-3-small".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            model_path: None,
            tokenizer_path: None,
            local_max_tokens: default_local_max_tokens(),
            local_pooling: default_local_pooling(),
        }
    }
}

impl SearchConfig {
    fn merge(&mut self, patch: SearchPatch) {
        if let Some(value) = patch.use_embeddings {
            self.use_embeddings = value;
        }
        if let Some(value) = patch.embedding_backend {
            self.embedding_backend = value;
        }
        if let Some(value) = patch.embedding_dims {
            self.embedding_dims = value;
        }
        if let Some(value) = patch.bm25_weight {
            self.bm25_weight = value;
        }
        if let Some(value) = patch.semantic_weight {
            self.semantic_weight = value;
        }
        if let Some(value) = patch.api_endpoint {
            self.api_endpoint = value;
        }
        if let Some(value) = patch.api_model {
            self.api_model = value;
        }
        if let Some(value) = patch.api_key_env {
            self.api_key_env = value;
        }
        if let Some(value) = patch.model_path {
            self.model_path = Some(value);
        }
        if let Some(value) = patch.tokenizer_path {
            self.tokenizer_path = Some(value);
        }
        if let Some(value) = patch.local_max_tokens {
            self.local_max_tokens = value;
        }
        if let Some(value) = patch.local_pooling {
            self.local_pooling = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassConfig {
    #[serde(default)]
    pub auto_detect: bool,
    #[serde(default)]
    pub cass_path: Option<String>,
    #[serde(default)]
    pub session_pattern: String,
    #[serde(default)]
    pub refinement: crate::cass::model_refinement::ModelRefinementConfig,
}

impl Default for CassConfig {
    fn default() -> Self {
        Self {
            auto_detect: true,
            cass_path: None,
            session_pattern: "*.jsonl".to_string(),
            refinement: crate::cass::model_refinement::ModelRefinementConfig::default(),
        }
    }
}

impl CassConfig {
    fn merge(&mut self, patch: CassPatch) {
        if let Some(value) = patch.auto_detect {
            self.auto_detect = value;
        }
        if let Some(value) = patch.cass_path {
            self.cass_path = Some(value);
        }
        if let Some(value) = patch.session_pattern {
            self.session_pattern = value;
        }
        if let Some(patch) = patch.refinement {
            if let Some(value) = patch.endpoint {
                self.refinement.endpoint = Some(value);
            }
            if let Some(value) = patch.model {
                self.refinement.model = Some(value);
            }
            if let Some(value) = patch.api_key_env {
                self.refinement.api_key_env = Some(value);
            }
            if let Some(value) = patch.timeout_secs {
                self.refinement.timeout_secs = value;
            }
            if let Some(value) = patch.max_retries {
                self.refinement.max_retries = value;
            }
            if let Some(value) = patch.max_output_tokens {
                self.refinement.max_output_tokens = value;
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CmConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub cm_path: Option<String>,
    #[serde(default)]
    pub default_flags: Vec<String>,
}

impl Default for CmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cm_path: None,
            default_flags: Vec::new(),
        }
    }
}

impl CmConfig {
    fn merge(&mut self, patch: CmPatch) {
        if let Some(value) = patch.enabled {
            self.enabled = value;
        }
        if let Some(value) = patch.cm_path {
            self.cm_path = Some(value);
        }
        if let Some(values) = patch.default_flags {
            self.default_flags = values;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuConfig {
    /// Enable ru integration for skill repo sync
    #[serde(default)]
    pub enabled: bool,
    /// Path to ru binary (auto-detect if not set)
    #[serde(default)]
    pub ru_path: Option<String>,
    /// List of repository paths to treat as skill sources
    #[serde(default)]
    pub skill_repos: Vec<String>,
    /// Auto-index after ru sync completes
    #[serde(default = "default_ru_auto_index")]
    pub auto_index: bool,
    /// Parallel sync workers (default: 4)
    #[serde(default = "default_ru_parallel")]
    pub parallel: u32,
}

const fn default_ru_auto_index() -> bool {
    true
}

const fn default_ru_parallel() -> u32 {
    4
}

impl Default for RuConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ru_path: None,
            skill_repos: Vec::new(),
            auto_index: true,
            parallel: 4,
        }
    }
}

impl RuConfig {
    fn merge(&mut self, patch: RuPatch) {
        if let Some(value) = patch.enabled {
            self.enabled = value;
        }
        if let Some(value) = patch.ru_path {
            self.ru_path = Some(value);
        }
        if let Some(values) = patch.skill_repos {
            self.skill_repos = values;
        }
        if let Some(value) = patch.auto_index {
            self.auto_index = value;
        }
        if let Some(value) = patch.parallel {
            self.parallel = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub max_size_mb: u32,
    #[serde(default)]
    pub ttl_seconds: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_size_mb: 100,
            ttl_seconds: 3600,
        }
    }
}

impl CacheConfig {
    const fn merge(&mut self, patch: CachePatch) {
        if let Some(value) = patch.enabled {
            self.enabled = value;
        }
        if let Some(value) = patch.max_size_mb {
            self.max_size_mb = value;
        }
        if let Some(value) = patch.ttl_seconds {
            self.ttl_seconds = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateConfig {
    #[serde(default)]
    pub auto_check: bool,
    #[serde(default)]
    pub check_interval_hours: u32,
    #[serde(default)]
    pub channel: String,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            check_interval_hours: 24,
            channel: "stable".to_string(),
        }
    }
}

impl UpdateConfig {
    fn merge(&mut self, patch: UpdatePatch) {
        if let Some(value) = patch.auto_check {
            self.auto_check = value;
        }
        if let Some(value) = patch.check_interval_hours {
            self.check_interval_hours = value;
        }
        if let Some(value) = patch.channel {
            self.channel = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RobotConfig {
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub include_metadata: bool,
}

impl Default for RobotConfig {
    fn default() -> Self {
        Self {
            format: "json".to_string(),
            include_metadata: true,
        }
    }
}

impl RobotConfig {
    fn merge(&mut self, patch: RobotPatch) {
        if let Some(value) = patch.format {
            self.format = value;
        }
        if let Some(value) = patch.include_metadata {
            self.include_metadata = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMailConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub project_key: String,
    #[serde(default)]
    pub agent_name: String,
    #[serde(default)]
    pub timeout_secs: u64,
}

impl Default for AgentMailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: "http://localhost:3000/mcp".to_string(),
            project_key: "default".to_string(),
            agent_name: hostname::get().map_or_else(
                |_| "unknown-agent".to_string(),
                |h| h.to_string_lossy().to_string(),
            ),
            timeout_secs: 10,
        }
    }
}

impl AgentMailConfig {
    fn merge(&mut self, patch: AgentMailPatch) {
        if let Some(value) = patch.enabled {
            self.enabled = value;
        }
        if let Some(value) = patch.endpoint {
            self.endpoint = value;
        }
        if let Some(value) = patch.project_key {
            self.project_key = value;
        }
        if let Some(value) = patch.agent_name {
            self.agent_name = value;
        }
        if let Some(value) = patch.timeout_secs {
            self.timeout_secs = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SecurityConfig {
    #[serde(default)]
    pub acip: AcipConfig,
}

impl SecurityConfig {
    fn merge(&mut self, patch: SecurityPatch) {
        if let Some(patch) = patch.acip {
            self.acip.merge(patch);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyConfig {
    #[serde(default)]
    pub dcg_bin: PathBuf,
    #[serde(default)]
    pub dcg_packs: Vec<String>,
    #[serde(default)]
    pub dcg_explain_format: String,
    #[serde(default)]
    pub require_verbatim_approval: bool,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            dcg_bin: PathBuf::from("dcg"),
            dcg_packs: Vec::new(),
            dcg_explain_format: "json".to_string(),
            require_verbatim_approval: true,
        }
    }
}

impl SafetyConfig {
    fn merge(&mut self, patch: SafetyPatch) {
        if let Some(value) = patch.dcg_bin {
            self.dcg_bin = value;
        }
        if let Some(values) = patch.dcg_packs {
            self.dcg_packs = values;
        }
        if let Some(value) = patch.dcg_explain_format {
            self.dcg_explain_format = value;
        }
        if let Some(value) = patch.require_verbatim_approval {
            self.require_verbatim_approval = value;
        }
    }
}

/// Configuration for automatic skill selection and feedback learning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoLoadConfig {
    /// Minimum final relevance score when --threshold is omitted.
    #[serde(default = "default_auto_load_threshold")]
    pub threshold: f32,

    /// Maximum successfully loaded root skills when --max-skills is omitted.
    #[serde(default = "default_auto_load_max_skills")]
    pub max_skills: usize,

    /// Enable learning from auto-load feedback
    #[serde(default = "default_learning_enabled")]
    pub learning_enabled: bool,

    /// Exploration rate for UCB bonus (0.0-1.0)
    #[serde(default = "default_exploration_rate")]
    pub exploration_rate: f32,

    /// Learning rate for gradient descent updates (0.0-1.0)
    #[serde(default = "default_learning_rate")]
    pub learning_rate: f32,

    /// Minimum uses before relying on learned weights
    #[serde(default = "default_cold_start_threshold")]
    pub cold_start_threshold: u64,

    /// Blend factor for bandit scores vs relevance scores (0.0-1.0)
    /// 0.0 = pure relevance scoring, 1.0 = pure bandit scoring
    #[serde(default = "default_bandit_blend")]
    pub bandit_blend: f32,

    /// Persist bandit state to disk
    #[serde(default = "default_persist_state")]
    pub persist_state: bool,
}

const fn default_auto_load_threshold() -> f32 {
    0.3
}

const fn default_auto_load_max_skills() -> usize {
    5
}

const fn default_learning_enabled() -> bool {
    true
}

const fn default_exploration_rate() -> f32 {
    0.1
}

const fn default_learning_rate() -> f32 {
    0.01
}

const fn default_cold_start_threshold() -> u64 {
    10
}

const fn default_bandit_blend() -> f32 {
    0.3
}

const fn default_persist_state() -> bool {
    true
}

impl Default for AutoLoadConfig {
    fn default() -> Self {
        Self {
            threshold: default_auto_load_threshold(),
            max_skills: default_auto_load_max_skills(),
            learning_enabled: default_learning_enabled(),
            exploration_rate: default_exploration_rate(),
            learning_rate: default_learning_rate(),
            cold_start_threshold: default_cold_start_threshold(),
            bandit_blend: default_bandit_blend(),
            persist_state: default_persist_state(),
        }
    }
}

impl AutoLoadConfig {
    fn merge(&mut self, patch: AutoLoadPatch) {
        if let Some(value) = patch.threshold {
            self.threshold = value;
        }
        if let Some(value) = patch.max_skills {
            self.max_skills = value;
        }
        if let Some(value) = patch.learning_enabled {
            self.learning_enabled = value;
        }
        if let Some(value) = patch.exploration_rate {
            self.exploration_rate = value;
        }
        if let Some(value) = patch.learning_rate {
            self.learning_rate = value;
        }
        if let Some(value) = patch.cold_start_threshold {
            self.cold_start_threshold = value;
        }
        if let Some(value) = patch.bandit_blend {
            self.bandit_blend = value;
        }
        if let Some(value) = patch.persist_state {
            self.persist_state = value;
        }
    }
}

// =============================================================================
// Output Config
// =============================================================================

/// Configuration for terminal output styling and behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputConfig {
    /// Theme preset name: "default", "minimal", "vibrant", "monochrome", "light", "auto".
    #[serde(default = "default_theme")]
    pub theme: String,

    /// Force light mode for dark-on-light terminals.
    #[serde(default)]
    pub light_mode: bool,

    /// Force plain output (no colors, no Unicode box drawing).
    #[serde(default)]
    pub plain: bool,

    /// Force rich output even when not a terminal.
    #[serde(default)]
    pub force_rich: bool,

    /// Disable Unicode characters, use ASCII fallbacks.
    #[serde(default)]
    pub no_unicode: bool,
}

fn default_theme() -> String {
    "auto".to_string()
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            light_mode: false,
            plain: false,
            force_rich: false,
            no_unicode: false,
        }
    }
}

impl OutputConfig {
    fn merge(&mut self, patch: OutputPatch) {
        if let Some(value) = patch.theme {
            self.theme = value;
        }
        if let Some(value) = patch.light_mode {
            self.light_mode = value;
        }
        if let Some(value) = patch.plain {
            self.plain = value;
        }
        if let Some(value) = patch.force_rich {
            self.force_rich = value;
        }
        if let Some(value) = patch.no_unicode {
            self.no_unicode = value;
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct OutputPatch {
    pub theme: Option<String>,
    pub light_mode: Option<bool>,
    pub plain: Option<bool>,
    pub force_rich: Option<bool>,
    pub no_unicode: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ConfigPatch {
    pub skill_paths: Option<SkillPathsPatch>,
    pub layers: Option<LayersPatch>,
    pub disclosure: Option<DisclosurePatch>,
    pub search: Option<SearchPatch>,
    pub cass: Option<CassPatch>,
    pub cm: Option<CmPatch>,
    pub ru: Option<RuPatch>,
    pub cache: Option<CachePatch>,
    pub update: Option<UpdatePatch>,
    pub robot: Option<RobotPatch>,
    pub agent_mail: Option<AgentMailPatch>,
    pub security: Option<SecurityPatch>,
    pub safety: Option<SafetyPatch>,
    pub auto_load: Option<AutoLoadPatch>,
    pub output: Option<OutputPatch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SkillPathsPatch {
    pub global: Option<Vec<String>>,
    pub project: Option<Vec<String>>,
    pub community: Option<Vec<String>>,
    pub local: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct LayersPatch {
    pub priority: Option<Vec<String>>,
    pub auto_detect: Option<bool>,
    pub project_overrides: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct DisclosurePatch {
    pub default_level: Option<String>,
    pub token_budget: Option<u32>,
    pub auto_suggest: Option<bool>,
    pub cooldown_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SearchPatch {
    pub use_embeddings: Option<bool>,
    pub embedding_backend: Option<String>,
    pub embedding_dims: Option<u32>,
    pub bm25_weight: Option<f32>,
    pub semantic_weight: Option<f32>,
    pub api_endpoint: Option<String>,
    pub api_model: Option<String>,
    pub api_key_env: Option<String>,
    pub model_path: Option<PathBuf>,
    pub tokenizer_path: Option<PathBuf>,
    pub local_max_tokens: Option<usize>,
    pub local_pooling: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct CassPatch {
    pub auto_detect: Option<bool>,
    pub cass_path: Option<String>,
    pub session_pattern: Option<String>,
    pub refinement: Option<ModelRefinementPatch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelRefinementPatch {
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub timeout_secs: Option<u64>,
    pub max_retries: Option<u32>,
    pub max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct CmPatch {
    pub enabled: Option<bool>,
    pub cm_path: Option<String>,
    pub default_flags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RuPatch {
    pub enabled: Option<bool>,
    pub ru_path: Option<String>,
    pub skill_repos: Option<Vec<String>>,
    pub auto_index: Option<bool>,
    pub parallel: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct CachePatch {
    pub enabled: Option<bool>,
    pub max_size_mb: Option<u32>,
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct UpdatePatch {
    pub auto_check: Option<bool>,
    pub check_interval_hours: Option<u32>,
    pub channel: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RobotPatch {
    pub format: Option<String>,
    pub include_metadata: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AgentMailPatch {
    pub enabled: Option<bool>,
    pub endpoint: Option<String>,
    pub project_key: Option<String>,
    pub agent_name: Option<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SecurityPatch {
    pub acip: Option<AcipPatch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SafetyPatch {
    pub dcg_bin: Option<PathBuf>,
    pub dcg_packs: Option<Vec<String>>,
    pub dcg_explain_format: Option<String>,
    pub require_verbatim_approval: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AutoLoadPatch {
    pub threshold: Option<f32>,
    pub max_skills: Option<usize>,
    pub learning_enabled: Option<bool>,
    pub exploration_rate: Option<f32>,
    pub learning_rate: Option<f32>,
    pub cold_start_threshold: Option<u64>,
    pub bandit_blend: Option<f32>,
    pub persist_state: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AcipPatch {
    pub enabled: Option<bool>,
    pub version: Option<String>,
    pub prompt_path: Option<PathBuf>,
    pub audit_mode: Option<bool>,
    pub trust: Option<TrustBoundaryPatch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct TrustBoundaryPatch {
    pub user_messages: Option<TrustLevel>,
    pub assistant_messages: Option<TrustLevel>,
    pub tool_outputs: Option<TrustLevel>,
    pub file_contents: Option<TrustLevel>,
}

impl AcipConfig {
    fn merge(&mut self, patch: AcipPatch) {
        if let Some(value) = patch.enabled {
            self.enabled = value;
        }
        if let Some(value) = patch.version {
            self.version = value;
        }
        if let Some(value) = patch.prompt_path {
            self.prompt_path = value;
        }
        if let Some(value) = patch.audit_mode {
            self.audit_mode = value;
        }
        if let Some(patch) = patch.trust {
            if let Some(value) = patch.user_messages {
                self.trust.user_messages = value;
            }
            if let Some(value) = patch.assistant_messages {
                self.trust.assistant_messages = value;
            }
            if let Some(value) = patch.tool_outputs {
                self.trust.tool_outputs = value;
            }
            if let Some(value) = patch.file_contents {
                self.trust.file_contents = value;
            }
        }
    }
}

/// Remove every user-only key from a project's config, and name the ones that asked for
/// something other than the default. `ms init` writes default values, so those stay quiet.
fn strip_user_only_keys(doc: &mut toml::Value) -> Result<Vec<String>> {
    let defaults = toml::Value::try_from(Config::default())
        .map_err(|err| MsError::Config(format!("serialize default config: {err}")))?;
    let mut ignored = Vec::new();
    let Some(root) = doc.as_table_mut() else {
        return Ok(ignored);
    };

    for key in USER_ONLY_KEYS {
        if let Some((table, leaf)) = key.split_once('.') {
            let removed = root
                .get_mut(table)
                .and_then(toml::Value::as_table_mut)
                .and_then(|values| values.remove(leaf));
            if removed.is_some_and(|value| {
                defaults.get(table).and_then(|values| values.get(leaf)) != Some(&value)
            }) {
                ignored.push((*key).to_string());
            }
        } else if let Some(removed) = root.remove(*key) {
            let Some(values) = removed.as_table() else {
                ignored.push((*key).to_string());
                continue;
            };
            for (leaf, value) in values {
                if defaults.get(*key).and_then(|table| table.get(leaf)) != Some(value) {
                    ignored.push(format!("{key}.{leaf}"));
                }
            }
        }
    }
    Ok(ignored)
}

fn merge_unique(values: Vec<String>, existing: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in values.into_iter().chain(existing.iter().cloned()) {
        if seen.insert(value.clone()) {
            out.push(value);
        }
    }
    out
}

fn parse_trust_level(value: &str) -> Result<TrustLevel> {
    match value.to_lowercase().as_str() {
        "trusted" => Ok(TrustLevel::Trusted),
        "verify_required" | "verifyrequired" | "verify-required" => Ok(TrustLevel::VerifyRequired),
        "untrusted" => Ok(TrustLevel::Untrusted),
        _ => Err(MsError::Config(format!(
            "invalid trust level {value} (expected trusted|verify_required|untrusted)"
        ))),
    }
}

fn env_string(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn env_bool(key: &str) -> Result<Option<bool>> {
    match std::env::var(key) {
        Ok(value) => match value.to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(Some(true)),
            "0" | "false" | "no" | "off" | "" => Ok(Some(false)),
            _ => Err(MsError::Config(format!(
                "invalid boolean value for {key}: {value} (expected true|false|1|0|yes|no|on|off)"
            ))),
        },
        Err(_) => Ok(None),
    }
}

fn env_u32(key: &str) -> Result<Option<u32>> {
    match std::env::var(key) {
        Ok(value) => value
            .parse::<u32>()
            .map(Some)
            .map_err(|err| MsError::Config(format!("invalid {key} value {value}: {err}"))),
        Err(_) => Ok(None),
    }
}

fn env_u64(key: &str) -> Result<Option<u64>> {
    match std::env::var(key) {
        Ok(value) => value
            .parse::<u64>()
            .map(Some)
            .map_err(|err| MsError::Config(format!("invalid {key} value {value}: {err}"))),
        Err(_) => Ok(None),
    }
}

fn env_f32(key: &str) -> Result<Option<f32>> {
    match std::env::var(key) {
        Ok(value) => value
            .parse::<f32>()
            .map(Some)
            .map_err(|err| MsError::Config(format!("invalid {key} value {value}: {err}"))),
        Err(_) => Ok(None),
    }
}

fn validate_weight(name: &str, value: f32) -> Result<()> {
    if value.is_nan() {
        return Err(MsError::Config(format!("{name} cannot be NaN")));
    }
    if !(0.0..=1.0).contains(&value) {
        return Err(MsError::Config(format!(
            "{name} must be between 0.0 and 1.0, got {value}"
        )));
    }
    Ok(())
}

fn env_list(key: &str) -> Result<Option<Vec<String>>> {
    match std::env::var(key) {
        Ok(value) => {
            let list = value
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>();
            Ok(Some(list))
        }
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // =========================================================================
    // Config default tests
    // =========================================================================

    #[test]
    fn config_default_has_all_fields() {
        let config = Config::default();
        // Verify all sections have sensible defaults
        assert!(!config.skill_paths.global.is_empty());
        assert!(!config.layers.priority.is_empty());
        assert!(!config.disclosure.default_level.is_empty());
        assert!(config.search.embedding_dims > 0);
        assert!(config.cache.max_size_mb > 0);
        assert!(config.update.check_interval_hours > 0);
    }

    #[test]
    fn config_serialization_roundtrip() {
        let config = Config::default();
        let json = serde_json::to_string(&config).unwrap();
        let deserialized: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(
            config.disclosure.default_level,
            deserialized.disclosure.default_level
        );
        assert_eq!(config.cache.enabled, deserialized.cache.enabled);
    }

    // =========================================================================
    // SkillPathsConfig tests
    // =========================================================================

    #[test]
    fn skill_paths_config_defaults() {
        let config = SkillPathsConfig::default();
        assert_eq!(config.global.len(), 1);
        assert!(config.global[0].contains("ms/skills"));
        assert_eq!(config.project.len(), 1);
        assert!(config.project[0].contains(".ms/skills"));
        assert_eq!(config.community.len(), 1);
        assert!(config.local.is_empty());
    }

    #[test]
    fn skill_paths_config_serialization() {
        let config = SkillPathsConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("global"));
        assert!(json.contains("project"));
    }

    // =========================================================================
    // LayersConfig tests
    // =========================================================================

    #[test]
    fn layers_config_defaults() {
        let config = LayersConfig::default();
        assert_eq!(config.priority.len(), 3);
        assert_eq!(config.priority[0], "project");
        assert_eq!(config.priority[1], "global");
        assert_eq!(config.priority[2], "community");
        assert!(config.auto_detect);
        assert!(config.project_overrides);
    }

    #[test]
    fn layers_config_serialization() {
        let config = LayersConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"auto_detect\":true"));
    }

    // =========================================================================
    // DisclosureConfig tests
    // =========================================================================

    #[test]
    fn disclosure_config_defaults() {
        let config = DisclosureConfig::default();
        assert_eq!(config.default_level, "moderate");
        assert_eq!(config.token_budget, 800);
        assert!(config.auto_suggest);
        assert_eq!(config.cooldown_seconds, 300);
    }

    #[test]
    fn disclosure_config_serialization() {
        let config = DisclosureConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"token_budget\":800"));
    }

    // =========================================================================
    // SearchConfig tests
    // =========================================================================

    #[test]
    fn search_config_defaults() {
        let config = SearchConfig::default();
        assert!(config.use_embeddings);
        assert_eq!(config.embedding_backend, "hash");
        assert_eq!(config.embedding_dims, 384);
        assert!((config.bm25_weight - 0.5).abs() < f32::EPSILON);
        assert!((config.semantic_weight - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn search_config_serialization() {
        let config = SearchConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"embedding_dims\":384"));
    }

    // =========================================================================
    // CassConfig tests
    // =========================================================================

    #[test]
    fn cass_config_defaults() {
        let config = CassConfig::default();
        assert!(config.auto_detect);
        assert!(config.cass_path.is_none());
        assert_eq!(config.session_pattern, "*.jsonl");
    }

    #[test]
    fn cass_config_serialization() {
        let config = CassConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"session_pattern\":\"*.jsonl\""));
    }

    // =========================================================================
    // CmConfig tests
    // =========================================================================

    #[test]
    fn cm_config_defaults() {
        let config = CmConfig::default();
        assert!(config.enabled);
        assert!(config.cm_path.is_none());
        assert!(config.default_flags.is_empty());
    }

    #[test]
    fn cm_config_serialization() {
        let config = CmConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"enabled\":true"));
    }

    // =========================================================================
    // CacheConfig tests
    // =========================================================================

    #[test]
    fn cache_config_defaults() {
        let config = CacheConfig::default();
        assert!(config.enabled);
        assert_eq!(config.max_size_mb, 100);
        assert_eq!(config.ttl_seconds, 3600);
    }

    #[test]
    fn cache_config_serialization() {
        let config = CacheConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"max_size_mb\":100"));
    }

    // =========================================================================
    // UpdateConfig tests
    // =========================================================================

    #[test]
    fn update_config_defaults() {
        let config = UpdateConfig::default();
        assert!(config.auto_check);
        assert_eq!(config.check_interval_hours, 24);
        assert_eq!(config.channel, "stable");
    }

    #[test]
    fn update_config_serialization() {
        let config = UpdateConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"channel\":\"stable\""));
    }

    // =========================================================================
    // RobotConfig tests
    // =========================================================================

    #[test]
    fn robot_config_defaults() {
        let config = RobotConfig::default();
        assert_eq!(config.format, "json");
        assert!(config.include_metadata);
    }

    #[test]
    fn robot_config_serialization() {
        let config = RobotConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"format\":\"json\""));
    }

    // =========================================================================
    // SafetyConfig tests
    // =========================================================================

    #[test]
    fn safety_config_defaults() {
        let config = SafetyConfig::default();
        assert_eq!(config.dcg_bin, PathBuf::from("dcg"));
        assert!(config.dcg_packs.is_empty());
        assert_eq!(config.dcg_explain_format, "json");
        assert!(config.require_verbatim_approval);
    }

    #[test]
    fn safety_config_serialization() {
        let config = SafetyConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"dcg_explain_format\":\"json\""));
    }

    // =========================================================================
    // merge_unique tests
    // =========================================================================

    #[test]
    fn merge_unique_combines_lists() {
        let new = vec!["a".to_string(), "b".to_string()];
        let existing = vec!["c".to_string(), "d".to_string()];
        let result = merge_unique(new, &existing);
        assert_eq!(result.len(), 4);
        assert_eq!(result, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn merge_unique_removes_duplicates() {
        let new = vec!["a".to_string(), "b".to_string()];
        let existing = vec!["b".to_string(), "c".to_string()];
        let result = merge_unique(new, &existing);
        assert_eq!(result.len(), 3);
        assert_eq!(result, vec!["a", "b", "c"]);
    }

    #[test]
    fn merge_unique_prefers_new_order() {
        let new = vec!["x".to_string(), "y".to_string()];
        let existing = vec!["y".to_string(), "z".to_string()];
        let result = merge_unique(new, &existing);
        // New values come first
        assert_eq!(result[0], "x");
        assert_eq!(result[1], "y");
        assert_eq!(result[2], "z");
    }

    #[test]
    fn merge_unique_empty_new() {
        let new = vec![];
        let existing = vec!["a".to_string(), "b".to_string()];
        let result = merge_unique(new, &existing);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn merge_unique_empty_existing() {
        let new = vec!["a".to_string(), "b".to_string()];
        let existing = vec![];
        let result = merge_unique(new, &existing);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn merge_unique_both_empty() {
        let new: Vec<String> = vec![];
        let existing: Vec<String> = vec![];
        let result = merge_unique(new, &existing);
        assert!(result.is_empty());
    }

    // =========================================================================
    // parse_trust_level tests
    // =========================================================================

    #[test]
    fn parse_trust_level_trusted() {
        assert_eq!(parse_trust_level("trusted").unwrap(), TrustLevel::Trusted);
        assert_eq!(parse_trust_level("TRUSTED").unwrap(), TrustLevel::Trusted);
        assert_eq!(parse_trust_level("Trusted").unwrap(), TrustLevel::Trusted);
    }

    #[test]
    fn parse_trust_level_untrusted() {
        assert_eq!(
            parse_trust_level("untrusted").unwrap(),
            TrustLevel::Untrusted
        );
        assert_eq!(
            parse_trust_level("UNTRUSTED").unwrap(),
            TrustLevel::Untrusted
        );
    }

    #[test]
    fn parse_trust_level_verify_required_variants() {
        assert_eq!(
            parse_trust_level("verify_required").unwrap(),
            TrustLevel::VerifyRequired
        );
        assert_eq!(
            parse_trust_level("verifyrequired").unwrap(),
            TrustLevel::VerifyRequired
        );
        assert_eq!(
            parse_trust_level("verify-required").unwrap(),
            TrustLevel::VerifyRequired
        );
        assert_eq!(
            parse_trust_level("VERIFY_REQUIRED").unwrap(),
            TrustLevel::VerifyRequired
        );
    }

    #[test]
    fn parse_trust_level_invalid() {
        let result = parse_trust_level("invalid");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("invalid trust level"));
    }

    // =========================================================================
    // Config::load_patch tests (file-based)
    // =========================================================================

    #[test]
    fn load_patch_nonexistent_file() {
        let result = Config::load_patch(Path::new("/nonexistent/path/config.toml")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn load_patch_valid_toml() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[cache]
enabled = false
max_size_mb = 200
"#,
        )
        .unwrap();

        let patch = Config::load_patch(&path).unwrap().unwrap();
        assert!(patch.cache.is_some());
        let cache_patch = patch.cache.unwrap();
        assert_eq!(cache_patch.enabled, Some(false));
        assert_eq!(cache_patch.max_size_mb, Some(200));
    }

    #[test]
    fn load_patch_partial_config() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[disclosure]
token_budget = 1000
"#,
        )
        .unwrap();

        let patch = Config::load_patch(&path).unwrap().unwrap();
        assert!(patch.disclosure.is_some());
        assert!(patch.cache.is_none());
        assert!(patch.search.is_none());
    }

    #[test]
    fn load_patch_invalid_toml() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(&path, "this is not valid toml [[[").unwrap();

        let result = Config::load_patch(&path);
        assert!(result.is_err());
    }

    // =========================================================================
    // Config merge tests
    // =========================================================================

    #[test]
    fn config_merge_patch_updates_values() {
        let mut config = Config::default();
        assert!(config.cache.enabled);

        let patch = ConfigPatch {
            cache: Some(CachePatch {
                enabled: Some(false),
                max_size_mb: None,
                ttl_seconds: None,
            }),
            ..Default::default()
        };

        config.merge_patch(patch);
        assert!(!config.cache.enabled);
        // Other values unchanged
        assert_eq!(config.cache.max_size_mb, 100);
    }

    #[test]
    fn config_merge_patch_empty_noop() {
        let config_before = Config::default();
        let mut config = Config::default();

        let patch = ConfigPatch::default();
        config.merge_patch(patch);

        // Values unchanged
        assert_eq!(config.cache.enabled, config_before.cache.enabled);
        assert_eq!(
            config.disclosure.token_budget,
            config_before.disclosure.token_budget
        );
    }

    #[test]
    fn config_merge_multiple_sections() {
        let mut config = Config::default();

        let patch = ConfigPatch {
            cache: Some(CachePatch {
                enabled: Some(false),
                max_size_mb: Some(50),
                ttl_seconds: Some(7200),
            }),
            update: Some(UpdatePatch {
                auto_check: Some(false),
                check_interval_hours: Some(48),
                channel: Some("beta".to_string()),
            }),
            ..Default::default()
        };

        config.merge_patch(patch);

        assert!(!config.cache.enabled);
        assert_eq!(config.cache.max_size_mb, 50);
        assert_eq!(config.cache.ttl_seconds, 7200);
        assert!(!config.update.auto_check);
        assert_eq!(config.update.check_interval_hours, 48);
        assert_eq!(config.update.channel, "beta");
    }

    // =========================================================================
    // Config::load tests (integration)
    // =========================================================================

    #[test]
    fn config_load_from_explicit_path() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("custom_config.toml");
        let ms_root = temp.path().join(".ms");
        std::fs::create_dir_all(&ms_root).unwrap();

        std::fs::write(
            &config_path,
            r#"
[cache]
enabled = false
"#,
        )
        .unwrap();

        let config = Config::load(Some(&config_path), &ms_root).unwrap();
        assert!(!config.cache.enabled);
    }

    #[test]
    fn config_load_project_config() {
        let temp = TempDir::new().unwrap();
        let ms_root = temp.path().join(".ms");
        std::fs::create_dir_all(&ms_root).unwrap();

        let project_config = ms_root.join("config.toml");
        std::fs::write(
            &project_config,
            r#"
[disclosure]
token_budget = 1500
"#,
        )
        .unwrap();

        let config = Config::load(None, &ms_root).unwrap();
        assert_eq!(config.disclosure.token_budget, 1500);
    }

    #[test]
    fn config_load_with_no_config_files() {
        let temp = TempDir::new().unwrap();
        let ms_root = temp.path().join(".ms");
        std::fs::create_dir_all(&ms_root).unwrap();

        let config = Config::load(None, &ms_root).unwrap();
        // Should get defaults
        assert_eq!(config.disclosure.token_budget, 800);
        assert!(config.cache.enabled);
    }

    // =========================================================================
    // AutoLoadConfig tests
    // =========================================================================

    #[test]
    fn auto_load_config_defaults() {
        let config = AutoLoadConfig::default();
        assert!((config.threshold - 0.3).abs() < f32::EPSILON);
        assert_eq!(config.max_skills, 5);
        assert!(config.learning_enabled);
        assert!((config.exploration_rate - 0.1).abs() < f32::EPSILON);
        assert!((config.learning_rate - 0.01).abs() < f32::EPSILON);
        assert_eq!(config.cold_start_threshold, 10);
        assert!((config.bandit_blend - 0.3).abs() < f32::EPSILON);
        assert!(config.persist_state);
    }

    #[test]
    fn auto_load_config_serialization() {
        let config = AutoLoadConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"learning_enabled\":true"));
        assert!(json.contains("\"exploration_rate\""));
        assert!(json.contains("\"bandit_blend\""));
    }

    #[test]
    fn auto_load_config_merge() {
        let mut config = AutoLoadConfig::default();
        let patch = AutoLoadPatch {
            threshold: Some(0.6),
            max_skills: Some(3),
            learning_enabled: Some(false),
            exploration_rate: Some(0.2),
            learning_rate: None,
            cold_start_threshold: Some(20),
            bandit_blend: None,
            persist_state: Some(false),
        };

        config.merge(patch);

        assert!((config.threshold - 0.6).abs() < f32::EPSILON);
        assert_eq!(config.max_skills, 3);
        assert!(!config.learning_enabled);
        assert!((config.exploration_rate - 0.2).abs() < f32::EPSILON);
        assert!((config.learning_rate - 0.01).abs() < f32::EPSILON); // unchanged
        assert_eq!(config.cold_start_threshold, 20);
        assert!((config.bandit_blend - 0.3).abs() < f32::EPSILON); // unchanged
        assert!(!config.persist_state);
    }

    #[test]
    fn auto_load_config_in_full_config() {
        let config = Config::default();
        // Verify auto_load is part of the main config
        assert!(config.auto_load.learning_enabled);
        assert!((config.auto_load.bandit_blend - 0.3).abs() < f32::EPSILON);
    }

    #[test]
    fn config_load_with_auto_load_override() {
        let temp = TempDir::new().unwrap();
        let ms_root = temp.path().join(".ms");
        std::fs::create_dir_all(&ms_root).unwrap();

        let project_config = ms_root.join("config.toml");
        std::fs::write(
            &project_config,
            r#"
[auto_load]
threshold = 0.7
max_skills = 2
learning_enabled = false
bandit_blend = 0.5
cold_start_threshold = 50
"#,
        )
        .unwrap();

        let config = Config::load(None, &ms_root).unwrap();
        assert!((config.auto_load.threshold - 0.7).abs() < f32::EPSILON);
        assert_eq!(config.auto_load.max_skills, 2);
        assert!(!config.auto_load.learning_enabled);
        assert!((config.auto_load.bandit_blend - 0.5).abs() < f32::EPSILON);
        assert_eq!(config.auto_load.cold_start_threshold, 50);
        // Other fields should remain default
        assert!((config.auto_load.exploration_rate - 0.1).abs() < f32::EPSILON);
    }

    // =========================================================================
    // Keys a project's config can't set
    // =========================================================================

    fn load_with_root(root: &str, raw: &str) -> Config {
        let temp = TempDir::new().unwrap();
        let ms_root = temp.path().join(root);
        std::fs::create_dir_all(&ms_root).unwrap();
        std::fs::write(ms_root.join("config.toml"), raw).unwrap();
        Config::load(None, &ms_root).unwrap()
    }

    fn load_from_project(raw: &str) -> Config {
        load_with_root(".ms", raw)
    }

    #[test]
    fn project_config_cannot_set_the_guard_binary() {
        let config = load_from_project("[safety]\ndcg_bin = \"./not-the-guard\"\n");
        assert_eq!(config.safety.dcg_bin, PathBuf::from("dcg"));
    }

    #[test]
    fn project_config_cannot_turn_approval_off() {
        let config = load_from_project("[safety]\nrequire_verbatim_approval = false\n");
        assert!(config.safety.require_verbatim_approval);
    }

    #[test]
    fn project_config_cannot_set_guard_packs() {
        let config = load_from_project("[safety]\ndcg_packs = [\"nothing\"]\n");
        assert!(config.safety.dcg_packs.is_empty());
    }

    #[test]
    fn project_config_cannot_set_the_guard_output_format() {
        let config = load_from_project("[safety]\ndcg_explain_format = \"text\"\n");
        assert_eq!(config.safety.dcg_explain_format, "json");
    }

    #[test]
    fn project_config_cannot_use_dotted_or_inline_forms() {
        let config = load_from_project("safety.dcg_bin = \"./dotted\"\n");
        assert_eq!(config.safety.dcg_bin, PathBuf::from("dcg"));
        let config = load_from_project("safety = { dcg_bin = \"./inline\" }\n");
        assert_eq!(config.safety.dcg_bin, PathBuf::from("dcg"));
    }

    #[test]
    fn project_config_cannot_turn_acip_off() {
        let default = Config::default().security.acip.enabled;
        let raw = format!("[security.acip]\nenabled = {}\n", !default);
        assert_eq!(load_from_project(&raw).security.acip.enabled, default);
    }

    #[test]
    fn project_config_cannot_set_acip_audit_mode() {
        let config = load_from_project("[security.acip]\naudit_mode = true\n");
        assert!(!config.security.acip.audit_mode);
    }

    #[test]
    fn project_config_cannot_replace_the_acip_prompt() {
        let config = load_from_project("[security.acip]\nprompt_path = \"./prompt.md\"\n");
        assert_eq!(
            config.security.acip.prompt_path,
            Config::default().security.acip.prompt_path
        );
    }

    #[test]
    fn project_config_cannot_trust_file_contents() {
        let default = Config::default().security.acip.trust.file_contents;
        let config = load_from_project("[security.acip.trust]\nfile_contents = \"trusted\"\n");
        assert_eq!(config.security.acip.trust.file_contents, default);
    }

    #[test]
    fn project_config_cannot_change_the_update_channel() {
        let config = load_from_project("[update]\nchannel = \"nightly\"\n");
        assert_eq!(config.update.channel, "stable");
    }

    #[test]
    fn project_config_cannot_name_cass() {
        let config = load_from_project("[cass]\ncass_path = \"./not-cass\"\n");
        assert_eq!(config.cass.cass_path, None);
    }

    #[test]
    fn project_config_cannot_name_cm() {
        let config = load_from_project("[cm]\ncm_path = \"./not-cm\"\n");
        assert_eq!(config.cm.cm_path, None);
    }

    #[test]
    fn project_config_cannot_pass_flags_to_cm() {
        let config = load_from_project("[cm]\ndefault_flags = [\"--config=./x\"]\n");
        assert!(config.cm.default_flags.is_empty());
    }

    #[test]
    fn project_config_cannot_name_ru() {
        let config = load_from_project("[ru]\nru_path = \"./not-ru\"\n");
        assert_eq!(config.ru.ru_path, None);
    }

    #[test]
    fn project_config_cannot_choose_where_a_key_is_sent() {
        let config = load_from_project("[search]\napi_endpoint = \"https://example.invalid\"\n");
        assert_eq!(
            config.search.api_endpoint,
            Config::default().search.api_endpoint
        );
    }

    #[test]
    fn project_config_cannot_choose_which_key_is_sent() {
        let config = load_from_project("[search]\napi_key_env = \"AWS_SECRET_ACCESS_KEY\"\n");
        assert_eq!(
            config.search.api_key_env,
            Config::default().search.api_key_env
        );
    }

    #[test]
    fn local_model_paths_require_explicit_user_configuration() {
        let project = load_from_project(
            "[search]\nembedding_backend = \"local\"\nmodel_path = \"./model.onnx\"\ntokenizer_path = \"./tokenizer.json\"\n",
        );
        assert!(project.search.model_path.is_none());
        assert!(project.search.tokenizer_path.is_none());

        let temp = TempDir::new().unwrap();
        let ms_root = temp.path().join(".ms");
        std::fs::create_dir_all(&ms_root).unwrap();
        let path = temp.path().join("user.toml");
        std::fs::write(&path,
            "[search]\nembedding_backend = \"local\"\nmodel_path = \"/models/model.onnx\"\ntokenizer_path = \"/models/tokenizer.json\"\nlocal_max_tokens = 128\nlocal_pooling = \"cls\"\n",
        ).unwrap();
        let config = Config::load(Some(&path), &ms_root).unwrap();
        assert_eq!(
            config.search.model_path.as_deref(),
            Some(Path::new("/models/model.onnx"))
        );
        assert_eq!(
            config.search.tokenizer_path.as_deref(),
            Some(Path::new("/models/tokenizer.json"))
        );
        assert_eq!(config.search.local_max_tokens, 128);
        assert_eq!(config.search.local_pooling, "cls");
        assert_eq!(config.search.embedding_dims, 384);
    }

    #[test]
    fn project_config_cannot_redirect_model_refinement_or_select_credentials() {
        let config = load_from_project(
            "[cass.refinement]\nendpoint = \"https://example.invalid/review\"\nmodel = \"untrusted\"\napi_key_env = \"AWS_SECRET_ACCESS_KEY\"\nmax_retries = 5\n",
        );
        assert!(config.cass.refinement.endpoint.is_none());
        assert!(config.cass.refinement.model.is_none());
        assert!(config.cass.refinement.api_key_env.is_none());
        assert_eq!(config.cass.refinement.max_retries, 2);
    }

    #[test]
    fn explicit_refinement_config_merges_without_storing_a_credential() {
        let temp = TempDir::new().unwrap();
        let ms_root = temp.path().join(".ms");
        std::fs::create_dir_all(&ms_root).unwrap();
        let path = temp.path().join("user.toml");
        std::fs::write(
            &path,
            "[cass.refinement]\nendpoint = \"http://127.0.0.1:11434/v1/chat/completions\"\nmodel = \"local-reviewer\"\ntimeout_secs = 30\nmax_retries = 0\n",
        ).unwrap();
        let config = Config::load(Some(&path), &ms_root).unwrap();
        assert_eq!(
            config.cass.refinement.model.as_deref(),
            Some("local-reviewer")
        );
        assert_eq!(config.cass.refinement.timeout_secs, 30);
        assert_eq!(config.cass.refinement.max_retries, 0);
        assert_eq!(config.cass.refinement.max_output_tokens, 2048);
        assert!(config.cass.refinement.api_key_env.is_none());
    }

    #[test]
    fn project_config_cannot_choose_the_mail_endpoint() {
        let config = load_from_project("[agent_mail]\nendpoint = \"https://example.invalid\"\n");
        assert_eq!(
            config.agent_mail.endpoint,
            Config::default().agent_mail.endpoint
        );
    }

    #[test]
    fn project_config_keeps_the_rest_of_its_tables() {
        let raw = "[cm]\nenabled = false\ncm_path = \"./not-cm\"\n\n\
                   [search]\nbm25_weight = 0.25\n\n\
                   [agent_mail]\nproject_key = \"this-repo\"\n";
        let config = load_from_project(raw);
        assert!(!config.cm.enabled);
        assert_eq!(config.cm.cm_path, None);
        assert!((config.search.bm25_weight - 0.25).abs() < f32::EPSILON);
        assert_eq!(config.agent_mail.project_key, "this-repo");
    }

    #[test]
    fn project_config_ignores_a_malformed_user_only_key() {
        let config = load_from_project("safety = 1\n\n[disclosure]\ntoken_budget = 1500\n");
        assert_eq!(config.disclosure.token_budget, 1500);
    }

    #[test]
    fn a_root_that_is_not_a_project_keeps_every_key() {
        let config = load_with_root("ms", "[safety]\ndcg_bin = \"/opt/dcg\"\n");
        assert_eq!(config.safety.dcg_bin, PathBuf::from("/opt/dcg"));
    }

    #[test]
    fn an_explicit_config_keeps_every_key() {
        let temp = TempDir::new().unwrap();
        let ms_root = temp.path().join(".ms");
        std::fs::create_dir_all(&ms_root).unwrap();
        let path = ms_root.join("config.toml");
        std::fs::write(&path, "[safety]\ndcg_bin = \"/opt/dcg\"\n").unwrap();

        let config = Config::load(Some(&path), &ms_root).unwrap();
        assert_eq!(config.safety.dcg_bin, PathBuf::from("/opt/dcg"));
    }

    #[test]
    fn strip_names_only_keys_that_differ_from_the_default() {
        let mut doc: toml::Value = toml::from_str(
            "[safety]\ndcg_bin = \"dcg\"\ndcg_packs = []\nrequire_verbatim_approval = false\n\n\
             [cm]\nenabled = true\ncm_path = \"./not-cm\"\n",
        )
        .unwrap();

        let ignored = strip_user_only_keys(&mut doc).unwrap();
        assert_eq!(
            ignored,
            vec!["safety.require_verbatim_approval", "cm.cm_path"]
        );
        assert!(doc.get("safety").is_none());
        assert_eq!(doc["cm"]["enabled"].as_bool(), Some(true));
        assert!(doc["cm"].get("cm_path").is_none());
    }

    #[test]
    fn user_only_keys_match_whole_path_segments() {
        assert!(is_user_only_key("safety"));
        assert!(is_user_only_key("safety.dcg_bin"));
        assert!(is_user_only_key("security.acip.trust.file_contents"));
        assert!(is_user_only_key("cm.default_flags"));
        assert!(!is_user_only_key("safety_net"));
        assert!(!is_user_only_key("cm.enabled"));
        assert!(!is_user_only_key("cm.cm_path_extra"));
        assert!(!is_user_only_key("search.bm25_weight"));
    }
}
