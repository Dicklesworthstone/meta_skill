//! Skill data structure

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

fn default_format_version() -> String {
    SkillSpec::FORMAT_VERSION.to_string()
}

/// A skill definition
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    /// Unique skill ID
    pub id: String,
    /// Human-readable name
    pub name: String,
    /// Short description
    pub description: String,
    /// Tags for categorization
    pub tags: Vec<String>,
    /// Version string
    pub version: String,
}

impl Skill {
    /// Create a new skill with the given ID and name
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: String::new(),
            tags: vec![],
            version: "0.1.0".to_string(),
        }
    }
}

/// Structured skill specification for deterministic compilation
/// The source-of-truth for a skill - SKILL.md is a compiled view of this.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSpec {
    /// Spec format version (for migrations)
    #[serde(default = "default_format_version")]
    pub format_version: String,
    /// Skill metadata
    pub metadata: SkillMetadata,
    /// Sections in the skill
    pub sections: Vec<SkillSection>,

    // === INHERITANCE FIELDS ===
    /// Parent skill to inherit from (single inheritance).
    /// When set, this skill inherits all sections from the parent
    /// unless explicitly overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,

    /// If true, replace parent's rules instead of appending.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_rules: bool,

    /// If true, replace parent's examples instead of appending.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_examples: bool,

    /// If true, replace parent's pitfalls instead of appending.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_pitfalls: bool,

    /// If true, replace parent's checklist instead of appending.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_checklist: bool,

    // === COMPOSITION FIELDS ===
    /// Other skills to include/compose into this skill.
    /// Includes are applied after inheritance resolution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub includes: Vec<SkillInclude>,
}

// =============================================================================
// SKILL COMPOSITION (INCLUDES)
// =============================================================================

/// Specification for including content from another skill.
///
/// Unlike inheritance (`extends`), includes allow composing content from
/// multiple skills by merging specific sections or block types into target
/// sections.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInclude {
    /// ID of the skill to include content from.
    pub skill: String,

    /// Stable source spelling used to disambiguate included block IDs.
    /// Defaults to `skill`; portable exports preserve this when resolving an
    /// alias so saved slice selections and prerequisites keep their identities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_namespace: Option<String>,

    /// Target section/block type to merge included content into.
    pub into: IncludeTarget,

    /// Optional prefix to add to included items for clarity.
    /// E.g., "Error: " to prefix all rules from an error handling skill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,

    /// Specific sections to include from the source skill.
    /// If empty, includes all matching sections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<String>>,

    /// Position to insert included content: prepend or append (default).
    #[serde(default)]
    pub position: IncludePosition,
}

/// Target for included content - which section/block type to merge into.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum IncludeTarget {
    /// Merge into rules section/blocks
    Rules,
    /// Merge into examples section/blocks
    Examples,
    /// Merge into pitfalls section/blocks
    Pitfalls,
    /// Merge into checklist section/blocks
    Checklist,
    /// Merge into context/overview section
    Context,
}

impl IncludeTarget {
    /// Get the corresponding BlockType for this target.
    #[must_use]
    pub const fn to_block_type(&self) -> BlockType {
        match self {
            Self::Rules => BlockType::Rule,
            Self::Examples => BlockType::Code,
            Self::Pitfalls => BlockType::Pitfall,
            Self::Checklist => BlockType::Checklist,
            Self::Context => BlockType::Text,
        }
    }
}

/// Position for inserting included content.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IncludePosition {
    /// Insert before existing content
    Prepend,
    /// Insert after existing content (default)
    #[default]
    Append,
}

impl Default for SkillSpec {
    fn default() -> Self {
        Self {
            format_version: Self::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata::default(),
            sections: Vec::new(),
            extends: None,
            replace_rules: false,
            replace_examples: false,
            replace_pitfalls: false,
            replace_checklist: false,
            includes: Vec::new(),
        }
    }
}

/// Skill metadata
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillMetadata {
    /// Unique identifier
    #[serde(default)]
    pub id: String,
    /// Human-readable name
    #[serde(default)]
    pub name: String,
    /// Version
    #[serde(default)]
    pub version: String,
    /// Description. Imported text lists are joined with newlines.
    #[serde(default, deserialize_with = "deserialize_description")]
    pub description: String,
    /// Tags
    #[serde(default)]
    pub tags: Vec<String>,
    /// Required capabilities
    #[serde(default)]
    pub requires: Vec<String>,
    /// Provided capabilities
    #[serde(default)]
    pub provides: Vec<String>,
    /// Supported platforms
    #[serde(default)]
    pub platforms: Vec<String>,
    /// Author. Imported author lists are joined with commas.
    #[serde(default, deserialize_with = "deserialize_author")]
    pub author: Option<String>,
    /// License. Imported license lists retain their order as comma-separated text.
    #[serde(default, deserialize_with = "deserialize_license")]
    pub license: Option<String>,
    /// Context tags for auto-loading relevance matching.
    #[serde(default, skip_serializing_if = "ContextTags::is_empty")]
    pub context: ContextTags,
}

// Normalize descriptive metadata at the shared schema boundary so Markdown,
// JSON specs and imports all produce the same canonical scalar representation.
// Identity and structural fields deliberately keep their original strict types.
fn deserialize_metadata_text<'de, D>(
    deserializer: D,
    field: &str,
    separator: &str,
    optional: bool,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    use serde_json::Value;

    let value = Value::deserialize(deserializer)
        .map_err(|error| D::Error::custom(format!("{field}: {error}")))?;
    match value {
        Value::String(text) => Ok(Some(text)),
        Value::Null if optional => Ok(None),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for (index, item) in items.into_iter().enumerate() {
                match item {
                    Value::String(text) => parts.push(text),
                    _ => {
                        return Err(D::Error::custom(format!(
                            "{field}[{index}]: expected a string"
                        )));
                    }
                }
            }
            Ok(Some(parts.join(separator)))
        }
        _ => Err(D::Error::custom(format!(
            "{field}: expected a string or a sequence of strings"
        ))),
    }
}

fn deserialize_description<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_metadata_text(deserializer, "description", "\n", false)
        .map(Option::unwrap_or_default)
}

fn deserialize_author<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_metadata_text(deserializer, "author", ", ", true)
}

fn deserialize_license<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_metadata_text(deserializer, "license", ", ", true)
}

/// A section in a skill
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSection {
    /// Section ID for block-level overlays
    pub id: String,
    /// Section title
    pub title: String,
    /// Section content blocks
    pub blocks: Vec<SkillBlock>,
}

/// A content block in a section
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillBlock {
    /// Block ID
    pub id: String,
    /// Block type
    pub block_type: BlockType,
    /// Block content
    pub content: String,
}

/// Block type
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "lowercase")]
pub enum BlockType {
    /// Plain text
    #[default]
    Text,
    /// Code example
    Code,
    /// Rule or invariant
    Rule,
    /// Warning or pitfall
    Pitfall,
    /// Command recipe
    Command,
    /// Checklist item
    Checklist,
}

impl SkillSpec {
    /// Current format version
    pub const FORMAT_VERSION: &'static str = "1.0";

    /// Create a new empty spec
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            format_version: Self::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata {
                id: id.into(),
                name: name.into(),
                ..Default::default()
            },
            sections: vec![],
            extends: None,
            replace_rules: false,
            replace_examples: false,
            replace_pitfalls: false,
            replace_checklist: false,
            includes: Vec::new(),
        }
    }

    /// Check if this skill includes other skills
    #[must_use]
    pub fn has_includes(&self) -> bool {
        !self.includes.is_empty()
    }

    /// Check if this skill extends another skill
    #[must_use]
    pub const fn has_parent(&self) -> bool {
        self.extends.is_some()
    }

    /// Get the parent skill ID if this skill extends another
    #[must_use]
    pub fn parent_id(&self) -> Option<&str> {
        self.extends.as_deref()
    }
}

// =============================================================================
// SKILL SOURCE AND LAYERS
// =============================================================================

/// Source information for a skill
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSource {
    /// Path to skill directory or file
    pub path: std::path::PathBuf,
    /// Which layer this skill comes from
    pub layer: SkillLayer,
    /// Git remote URL if applicable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote: Option<String>,
    /// Git commit hash if applicable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    /// Content hash for change detection
    pub content_hash: String,
}

/// Skill layer for priority resolution
#[derive(Debug, Clone, Copy, Hash, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum SkillLayer {
    /// Base/system skills
    Base,
    /// Organization-wide skills
    Org,
    /// Project-specific skills
    Project,
    /// User-specific skills (highest priority)
    User,
}

impl SkillLayer {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Org => "org",
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

impl std::fmt::Display for SkillLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

// =============================================================================
// SKILL ASSETS
// =============================================================================

/// Associated files for a skill
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SkillAssets {
    /// Scripts in scripts/ directory
    #[serde(default)]
    pub scripts: Vec<ScriptFile>,
    /// Reference files in references/ directory
    #[serde(default)]
    pub references: Vec<ReferenceFile>,
    /// Test files in tests/ directory
    #[serde(default)]
    pub tests: Vec<TestFile>,
    /// Versioned companion metadata. Complete disclosure includes the payloads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<CompanionFile>,
}

/// The role of a file within a skill package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionKind {
    Script,
    Reference,
    Test,
    Asset,
}

/// Encoding used to transport the exact bytes of a companion file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetEncoding {
    Utf8,
    Base64,
}

/// A captured package file. SQLite retains metadata; archive snapshots also
/// contain the payload. Paths are always relative to the skill package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionFile {
    pub path: std::path::PathBuf,
    pub kind: CompanionKind,
    pub encoding: AssetEncoding,
    pub size_bytes: u64,
    pub sha256: String,
    pub executable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// A script file associated with a skill
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptFile {
    /// Relative path from skill directory
    pub path: std::path::PathBuf,
    /// Script language (bash, python, etc.)
    pub language: String,
    /// Brief description
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A reference file (examples, templates)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferenceFile {
    /// Relative path from skill directory
    pub path: std::path::PathBuf,
    /// File type
    pub file_type: String,
}

/// A test file for the skill
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestFile {
    /// Relative path from skill directory
    pub path: std::path::PathBuf,
    /// Test framework (if applicable)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
}

// =============================================================================
// TRIGGERS AND REQUIREMENTS
// =============================================================================

/// Trigger condition for skill suggestion
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillTrigger {
    /// Trigger type: "command", "`file_pattern`", "keyword", "context"
    pub trigger_type: String,
    /// Pattern to match
    pub pattern: String,
    /// Priority boost when triggered (0.0 - 1.0)
    #[serde(default)]
    pub boost: f32,
}

/// Environment requirements for a skill
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SkillRequirements {
    /// Supported platforms (empty = any)
    #[serde(default)]
    pub platforms: Vec<Platform>,
    /// Required external tools (git, docker, gh, etc.)
    #[serde(default)]
    pub tools: Vec<ToolRequirement>,
    /// Required environment variables (presence only)
    #[serde(default)]
    pub env: Vec<String>,
    /// Network requirement (offline/online)
    #[serde(default)]
    pub network: NetworkRequirement,
}

/// Platform constraint
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Any,
    Linux,
    Macos,
    Windows,
}

/// Tool requirement specification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRequirement {
    /// Tool name (e.g., "git", "docker")
    pub name: String,
    /// Minimum version
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
    /// Whether the tool is required (vs. optional)
    #[serde(default)]
    pub required: bool,
}

/// Network access requirement
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NetworkRequirement {
    #[default]
    OfflineOk,
    Required,
    PreferOffline,
}

// =============================================================================
// CONTEXT TAGS (AUTO-LOADING)
// =============================================================================

/// Context metadata for skill auto-loading and relevance matching.
///
/// Skills can declare what contexts they're relevant for, enabling
/// automatic suggestion when the user is working in a matching context.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextTags {
    /// Project types this skill is relevant for (e.g., "rust", "node", "python").
    /// Should match `ProjectType` identifiers from the detector module.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_types: Vec<String>,

    /// File glob patterns that indicate relevance (e.g., "*.rs", "Cargo.toml").
    /// When files matching these patterns are open or modified, boost the skill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_patterns: Vec<String>,

    /// Tool/binary names that indicate relevance (e.g., "cargo", "rustc", "npm").
    /// When these tools are detected in the environment, boost the skill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,

    /// Advanced signal patterns for fine-grained relevance matching.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<ContextSignal>,
}

impl ContextTags {
    /// Check if this context has any relevance criteria defined.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.project_types.is_empty()
            && self.file_patterns.is_empty()
            && self.tools.is_empty()
            && self.signals.is_empty()
    }

    /// Check if a project type matches this context.
    #[must_use]
    pub fn matches_project_type(&self, project_type: &str) -> bool {
        if self.project_types.is_empty() {
            return false;
        }
        let pt_lower = project_type.to_lowercase();
        self.project_types
            .iter()
            .any(|t| t.to_lowercase() == pt_lower)
    }

    /// Check if a filename matches any file pattern.
    #[must_use]
    pub fn matches_file(&self, filename: &str) -> bool {
        for pattern in &self.file_patterns {
            if pattern_matches(pattern, filename) {
                return true;
            }
        }
        false
    }

    /// Check if a tool name matches.
    #[must_use]
    pub fn matches_tool(&self, tool: &str) -> bool {
        if self.tools.is_empty() {
            return false;
        }
        let tool_lower = tool.to_lowercase();
        self.tools.iter().any(|t| t.to_lowercase() == tool_lower)
    }
}

/// A contextual signal pattern for relevance matching.
///
/// Signals are advanced patterns that look for specific code constructs
/// or content patterns to determine skill relevance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSignal {
    /// Human-readable name for this signal.
    pub name: String,

    /// Regex pattern to match against file content.
    pub pattern: String,

    /// Weight/contribution of this signal (0.0-1.0).
    /// Higher weights mean stronger relevance indication.
    #[serde(default = "default_signal_weight")]
    pub weight: f32,
}

const fn default_signal_weight() -> f32 {
    0.5
}

impl ContextSignal {
    /// Create a new context signal.
    pub fn new(name: impl Into<String>, pattern: impl Into<String>, weight: f32) -> Self {
        Self {
            name: name.into(),
            pattern: pattern.into(),
            weight: weight.clamp(0.0, 1.0),
        }
    }

    /// Compile the pattern to a regex (returns None if invalid).
    #[must_use]
    pub fn compile_pattern(&self) -> Option<regex::Regex> {
        regex::Regex::new(&self.pattern).ok()
    }
}

/// Match a context glob against the caller's path, including unsaved files.
fn pattern_matches(pattern: &str, filename: &str) -> bool {
    if pattern == filename {
        return true;
    }
    let Ok(glob) = glob::Pattern::new(pattern) else {
        return false;
    };
    let options = glob::MatchOptions {
        // Bare patterns such as "*.rs" also match files in subdirectories.
        // In path-scoped patterns, ** can span directories, while * cannot.
        require_literal_separator: pattern.contains('/'),
        ..glob::MatchOptions::new()
    };
    glob.matches_with(filename, options)
}

/// Evaluate a file condition relative to the project directory. Unlike
/// matching a supplied editor filename, `*.rs` searches one directory and
/// `**/*.rs` may descend. Literal prefixes avoid scanning unrelated trees.
pub(crate) fn project_file_matches(working_dir: &std::path::Path, pattern: &str) -> bool {
    use std::path::{Component, Path, PathBuf};

    const MAX_DEPTH: usize = 32;
    const MAX_ENTRIES: usize = 20_000;

    if pattern.is_empty()
        || pattern.len() > 4096
        || pattern.contains('\0')
        || !std::fs::symlink_metadata(working_dir).is_ok_and(|metadata| metadata.is_dir())
    {
        return false;
    }
    let directories_only = pattern.ends_with(std::path::is_separator);
    let mut root = working_dir.to_path_buf();
    let mut relative = PathBuf::new();
    let mut directory = true;
    for part in Path::new(pattern).components() {
        let name = match part {
            Component::CurDir => continue,
            Component::Normal(name) => name,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        };
        // On Windows a drive prefix embedded mid-path can look like a
        // normal component until it is pushed separately onto a PathBuf.
        if !directory || Path::new(name).file_name() != Some(name) {
            return false;
        }
        if !relative.as_os_str().is_empty() || name.to_string_lossy().contains(['*', '?', '[']) {
            relative.push(name);
            continue;
        }
        // Check each ancestor separately. Checking the final path alone
        // would follow a symlink in a literal prefix such as src/vendor.
        root.push(name);
        let Ok(metadata) = std::fs::symlink_metadata(&root) else {
            return false;
        };
        directory = metadata.is_dir();
        if !directory && !metadata.is_file() {
            return false;
        }
    }
    let Some(suffix) = relative.to_str() else {
        return false;
    };
    if suffix.is_empty() {
        return root != working_dir && (directory || !directories_only);
    }

    // Route directories such as app/[id]/page.tsx are real literal paths.
    // Try that interpretation before treating brackets as character classes,
    // checking each component just as we do for the literal prefix.
    if suffix.contains('[') && !suffix.contains(['*', '?']) {
        let mut literal = root.clone();
        if relative.iter().all(|name| {
            literal.push(name);
            std::fs::symlink_metadata(&literal).is_ok_and(|metadata| {
                metadata.is_dir() || (!directories_only && metadata.is_file())
            })
        }) {
            return true;
        }
    }

    let Ok(matcher) = glob::Pattern::new(suffix) else {
        return false;
    };
    let options = glob::MatchOptions {
        require_literal_separator: true,
        ..glob::MatchOptions::new()
    };
    let max_depth = if suffix.contains("**") {
        MAX_DEPTH
    } else {
        relative.components().count().min(MAX_DEPTH)
    };
    walkdir::WalkDir::new(&root)
        .follow_root_links(false)
        .follow_links(false)
        .min_depth(1)
        .max_depth(max_depth)
        .into_iter()
        .take(MAX_ENTRIES)
        .flatten()
        .any(|entry| {
            let kind = entry.file_type();
            (kind.is_dir() || (!directories_only && kind.is_file()))
                && entry
                    .path()
                    .strip_prefix(&root)
                    .is_ok_and(|path| matcher.matches_path_with(path, options))
        })
}

// =============================================================================
// SKILL SLICES (TOKEN PACKING)
// =============================================================================

/// A sliceable unit of a skill for token-aware packing
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSlice {
    /// Stable slice id (rule-1, example-2)
    pub id: String,
    /// Type of slice
    pub slice_type: SliceType,
    /// Estimated token count
    pub token_estimate: usize,
    /// Utility score (0.0 - 1.0)
    pub utility_score: f32,
    /// Coverage group for optimization
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_group: Option<String>,
    /// Tags for filtering
    #[serde(default)]
    pub tags: Vec<String>,
    /// Dependencies on other slices
    #[serde(default)]
    pub requires: Vec<String>,
    /// Conditional inclusion predicate
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<SlicePredicate>,
    /// Section title for context
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_title: Option<String>,
    /// Markdown content
    pub content: String,
}

/// Type of skill slice
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SliceType {
    Rule,
    Command,
    Example,
    Checklist,
    Pitfall,
    Overview,
    Reference,
    /// Policy slices cannot be removed even under tight budgets
    Policy,
}

/// Predicate for conditional slice inclusion
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlicePredicate {
    /// Expression string (e.g., "package:next >= 16.0.0")
    pub expr: String,
    /// Parsed predicate type
    pub predicate_type: PredicateType,
}

/// Types of predicates for conditional inclusion
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PredicateType {
    PackageVersion {
        package: String,
        op: VersionOp,
        version: String,
    },
    EnvVar {
        var: String,
    },
    FileExists {
        pattern: String,
    },
    RustEdition {
        op: VersionOp,
        edition: String,
    },
    ToolVersion {
        tool: String,
        op: VersionOp,
        version: String,
    },
}

/// Version comparison operators
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum VersionOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl VersionOp {
    /// Parse a comparison operator from string (`==`, `=`, `!=`, `<`, `<=`, `>`, `>=`).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "==" | "=" | "eq" => Some(Self::Eq),
            "!=" | "ne" => Some(Self::Ne),
            "<" | "lt" => Some(Self::Lt),
            "<=" | "le" => Some(Self::Le),
            ">" | "gt" => Some(Self::Gt),
            ">=" | "ge" => Some(Self::Ge),
            _ => None,
        }
    }

    /// Compare two version or edition strings.
    #[must_use]
    pub fn compare(self, actual: &str, expected: &str) -> bool {
        let actual_clean = actual.trim().trim_start_matches('v');
        let expected_clean = expected.trim().trim_start_matches('v');
        if let (Ok(a), Ok(b)) = (
            semver::Version::parse(actual_clean),
            semver::Version::parse(expected_clean),
        ) {
            return match self {
                Self::Eq => a == b,
                Self::Ne => a != b,
                Self::Lt => a < b,
                Self::Le => a <= b,
                Self::Gt => a > b,
                Self::Ge => a >= b,
            };
        }
        // Fallback to numeric tuple comparison (e.g., "2024" vs "2021" or "1.2" vs "1.10")
        let parse_parts = |s: &str| -> Vec<u64> {
            s.split(|c: char| !c.is_ascii_digit())
                .filter(|p| !p.is_empty())
                .filter_map(|p| p.parse::<u64>().ok())
                .collect()
        };
        let a_parts = parse_parts(actual_clean);
        let b_parts = parse_parts(expected_clean);
        if !a_parts.is_empty() && !b_parts.is_empty() {
            return match self {
                Self::Eq => a_parts == b_parts,
                Self::Ne => a_parts != b_parts,
                Self::Lt => a_parts < b_parts,
                Self::Le => a_parts <= b_parts,
                Self::Gt => a_parts > b_parts,
                Self::Ge => a_parts >= b_parts,
            };
        }
        match self {
            Self::Eq => actual_clean == expected_clean,
            Self::Ne => actual_clean != expected_clean,
            Self::Lt => actual_clean < expected_clean,
            Self::Le => actual_clean <= expected_clean,
            Self::Gt => actual_clean > expected_clean,
            Self::Ge => actual_clean >= expected_clean,
        }
    }
}

/// An exact package version supplied by the caller for a single disclosure.
/// These are never saved in an indexed skill or shared across MCP requests.
#[derive(Clone, Debug)]
pub struct PackageVersion {
    name: String,
    version: semver::Version,
}

impl std::str::FromStr for PackageVersion {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (name, version) = value.split_once('=').ok_or("expected NAME=VERSION")?;
        let valid_name = |part: &str| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        if !valid_name(name)
            && !name
                .strip_prefix('@')
                .and_then(|scoped| scoped.split_once('/'))
                .is_some_and(|(scope, package)| valid_name(scope) && valid_name(package))
        {
            return Err("expected a package name or @scope/name".into());
        }
        let version = semver::Version::parse(version.strip_prefix('v').unwrap_or(version))
            .map_err(|_| "expected an exact semantic version such as 16.1.0")?;
        Ok(Self {
            name: name.into(),
            version,
        })
    }
}

pub(crate) fn check_package_versions(versions: &[PackageVersion]) -> crate::error::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for package in versions {
        if !seen.insert(&package.name) {
            return Err(crate::error::MsError::ValidationFailed(format!(
                "multiple versions supplied for package '{}'",
                package.name
            )));
        }
    }
    Ok(())
}

impl SlicePredicate {
    pub(crate) fn evaluate_for(
        &self,
        working_dir: &std::path::Path,
        versions: &[PackageVersion],
    ) -> bool {
        if let PredicateType::PackageVersion {
            package,
            op,
            version,
        } = &self.predicate_type
            && let Some(exact) = versions.iter().find(|entry| entry.name == *package)
        {
            // Share partial boundary, prerelease and build-metadata semantics
            // with an exact dependency declaration in a manifest.
            return dependency_range_matches(&format!("={}", exact.version), false, *op, version);
        }
        self.evaluate(working_dir)
    }

    /// Parse a predicate expression such as:
    /// - `env:VAR` or `env:VAR=VAL`
    /// - `file:Cargo.toml` or `exists:src/lib.rs`
    /// - `rust:edition >= 2021` or `rust_edition >= 2024`
    /// - `package:serde >= 1.0.0`
    /// - `tool:git >= 2.30.0` or `tool:cargo`
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let expr = raw.trim().to_string();
        if expr.is_empty() {
            return None;
        }
        if let Some(var) = expr.strip_prefix("env:") {
            let var = var.trim();
            if var.is_empty() {
                return None;
            }
            return Some(Self {
                expr: expr.clone(),
                predicate_type: PredicateType::EnvVar {
                    var: var.to_string(),
                },
            });
        }
        if let Some(pattern) = expr
            .strip_prefix("file:")
            .or_else(|| expr.strip_prefix("exists:"))
        {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return None;
            }
            return Some(Self {
                expr: expr.clone(),
                predicate_type: PredicateType::FileExists {
                    pattern: pattern.to_string(),
                },
            });
        }
        if let Some(rest) = expr
            .strip_prefix("rust:edition")
            .or_else(|| expr.strip_prefix("rust_edition"))
        {
            let (op, edition) = parse_op_and_rhs(rest.trim())?;
            return Some(Self {
                expr: expr.clone(),
                predicate_type: PredicateType::RustEdition { op, edition },
            });
        }
        if let Some(rest) = expr.strip_prefix("package:") {
            let (pkg, op, version) = parse_target_op_rhs(rest.trim())?;
            return Some(Self {
                expr: expr.clone(),
                predicate_type: PredicateType::PackageVersion {
                    package: pkg,
                    op,
                    version,
                },
            });
        }
        if let Some(rest) = expr.strip_prefix("tool:") {
            let rest = rest.trim();
            if let Some((tool, op, version)) = parse_target_op_rhs(rest) {
                return Some(Self {
                    expr: expr.clone(),
                    predicate_type: PredicateType::ToolVersion { tool, op, version },
                });
            }
            if !rest.is_empty() && !rest.contains(char::is_whitespace) {
                return Some(Self {
                    expr: expr.clone(),
                    predicate_type: PredicateType::ToolVersion {
                        tool: rest.to_string(),
                        op: VersionOp::Ge,
                        version: "0.0.0".to_string(),
                    },
                });
            }
        }
        None
    }

    /// Evaluate this predicate against the active environment and working directory.
    #[must_use]
    pub fn evaluate(&self, working_dir: &std::path::Path) -> bool {
        match &self.predicate_type {
            PredicateType::EnvVar { var } => {
                if let Some((key, expected)) = var.split_once('=') {
                    std::env::var(key.trim()).ok().as_deref() == Some(expected.trim())
                } else {
                    std::env::var(var.trim()).is_ok_and(|v| !v.is_empty())
                }
            }
            PredicateType::FileExists { pattern } => project_file_matches(working_dir, pattern),
            PredicateType::RustEdition { op, edition } => CargoPredicateContext::read(working_dir)
                .and_then(|context| context.edition().map(str::to_string))
                .is_some_and(|actual| {
                    actual.parse::<u16>().is_ok()
                        && edition.parse::<u16>().is_ok()
                        && op.compare(&actual, edition)
                }),
            PredicateType::PackageVersion {
                package,
                op,
                version,
            } => {
                // A manifest declares allowed versions, not an installed version.
                // Include guidance only when every allowed version establishes it.
                if let Some(satisfied) = CargoPredicateContext::read(working_dir)
                    .and_then(|context| context.package_matches(package, *op, version))
                {
                    return satisfied;
                }
                npm_package_matches(working_dir, package, *op, version).unwrap_or(false)
            }
            PredicateType::ToolVersion { tool, op, version } => {
                let Some(bin_path) = resolve_tool(tool) else {
                    return false;
                };
                if version == "0.0.0" || version == "*" {
                    return true;
                }
                let Some(output) = run_tool_version(&bin_path) else {
                    return false;
                };
                let stdout = String::from_utf8_lossy(&output.stdout);
                let actual = stdout
                    .split_whitespace()
                    .find(|token| token.chars().any(|c| c.is_ascii_digit()))
                    .unwrap_or(stdout.trim());
                op.compare(actual, version)
            }
        }
    }
}

fn predicate_manifest(working_dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    let directory = std::path::absolute(working_dir).ok()?;
    for parent in directory.ancestors() {
        let manifest = parent.join(name);
        if manifest.try_exists().ok()? {
            return Some(manifest);
        }
        if parent.join(".git").exists() {
            break;
        }
    }
    None
}

struct CargoPredicateContext {
    package: toml::Value,
    workspace: Option<toml::Value>,
}

impl CargoPredicateContext {
    fn read(working_dir: &std::path::Path) -> Option<Self> {
        fn read_manifest(path: &std::path::Path) -> Option<toml::Value> {
            toml::from_str(&std::fs::read_to_string(path).ok()?).ok()
        }

        let path = predicate_manifest(working_dir, "Cargo.toml")?;
        let package = read_manifest(&path)?;
        let directory = path.parent()?;
        let workspace = if package.get("workspace").is_some() {
            Some(package.clone())
        } else if let Some(explicit) = package
            .get("package")
            .and_then(|value| value.get("workspace"))
            .and_then(toml::Value::as_str)
        {
            read_manifest(&directory.join(explicit).join("Cargo.toml"))
                .filter(|manifest| manifest.get("workspace").is_some())
        } else {
            let mut workspace = None;
            for ancestor in directory.ancestors() {
                if ancestor != directory {
                    let candidate = ancestor.join("Cargo.toml");
                    if candidate.exists() {
                        // An invalid manifest is a boundary, not permission to
                        // borrow values from a more distant workspace.
                        let Some(manifest) = read_manifest(&candidate) else {
                            break;
                        };
                        if manifest.get("workspace").is_some() {
                            workspace = Some(manifest);
                            break;
                        }
                    }
                }
                if ancestor.join(".git").exists() {
                    break;
                }
            }
            workspace
        };
        Some(Self { package, workspace })
    }

    fn edition(&self) -> Option<&str> {
        // A virtual workspace has no single active package edition. Inheritance
        // requires edition.workspace = true, even in a workspace root package.
        let package = self.package.get("package")?;
        match package.get("edition") {
            Some(value) if value.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                self.workspace
                    .as_ref()?
                    .get("workspace")?
                    .get("package")?
                    .get("edition")?
                    .as_str()
            }
            Some(value) => value.as_str(),
            None => Some("2015"),
        }
    }

    fn inherited_dependency<'a>(
        &'a self,
        key: &str,
        value: &'a toml::Value,
    ) -> Option<&'a toml::Value> {
        match value.get("workspace") {
            Some(inherited) if inherited.as_bool() == Some(true) => {
                // Cargo forbids overriding an inherited version or source.
                if [
                    "version", "package", "path", "git", "registry", "branch", "tag", "rev",
                ]
                .iter()
                .any(|field| value.get(field).is_some())
                {
                    return None;
                }
                self.workspace
                    .as_ref()?
                    .get("workspace")?
                    .get("dependencies")?
                    .get(key)
            }
            Some(_) => None,
            None => Some(value),
        }
    }

    fn package_matches(&self, package: &str, op: VersionOp, version: &str) -> Option<bool> {
        let mut found = false;
        let mut unconditional = false;
        let mut satisfied = true;
        let targets = self
            .package
            .get("target")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|targets| targets.values());
        for (scope, manifest) in std::iter::once(&self.package).chain(targets).enumerate() {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                let Some(dependencies) = manifest.get(section).and_then(toml::Value::as_table)
                else {
                    continue;
                };
                for (key, declaration) in dependencies {
                    let resolved = self.inherited_dependency(key, declaration);
                    let actual_name = resolved
                        .and_then(|value| value.get("package"))
                        .or_else(|| declaration.get("package"))
                        .and_then(toml::Value::as_str);
                    if key != package && actual_name != Some(package) {
                        continue;
                    }
                    found = true;
                    unconditional |= scope == 0;
                    // Every declaration must establish the predicate, including
                    // aliases and dev/build/target dependency versions.
                    satisfied &= resolved
                        .and_then(|value| {
                            value
                                .as_str()
                                .or_else(|| value.get("version").and_then(toml::Value::as_str))
                        })
                        .is_some_and(|requirement| {
                            dependency_range_matches(requirement, false, op, version)
                        });
                }
            }
        }
        // Without a known compilation target, target-only declarations cannot
        // establish availability. Target alternatives can still disprove a
        // guarantee made by a general dependency.
        found.then_some(unconditional && satisfied)
    }
}

fn npm_package_matches(
    working_dir: &std::path::Path,
    package: &str,
    op: VersionOp,
    version: &str,
) -> Option<bool> {
    let path = predicate_manifest(working_dir, "package.json")?;
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let mut found = false;
    let mut satisfied = true;
    for section in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        if let Some(declaration) = manifest.get(section).and_then(|value| value.get(package)) {
            found = true;
            satisfied &= declaration.as_str().is_some_and(|requirement| {
                dependency_range_matches(requirement, true, op, version)
            });
        }
    }
    found.then_some(satisfied)
}

/// Inclusive/exclusive bounds containing every version a requirement permits.
/// Implication over this superset can omit uncertain guidance, never admit it.
/// Semver itself verifies a witness, so an impossible declaration proves nothing.
#[derive(Default)]
struct DependencyVersionInterval {
    lower: Option<(semver::Version, bool)>,
    upper: Option<(semver::Version, bool)>,
}

impl DependencyVersionInterval {
    fn constrain_lower(&mut self, version: semver::Version, inclusive: bool) {
        if self.lower.as_ref().is_none_or(|(bound, includes)| {
            version > *bound || (version == *bound && !inclusive && *includes)
        }) {
            self.lower = Some((version, inclusive));
        }
    }

    fn constrain_upper(&mut self, version: semver::Version, inclusive: bool) {
        if self.upper.as_ref().is_none_or(|(bound, includes)| {
            version < *bound || (version == *bound && !inclusive && *includes)
        }) {
            self.upper = Some((version, inclusive));
        }
    }

    fn is_empty(&self) -> bool {
        match (&self.lower, &self.upper) {
            (Some((lower, lower_inclusive)), Some((upper, upper_inclusive))) => {
                lower > upper || (lower == upper && !(*lower_inclusive && *upper_inclusive))
            }
            _ => false,
        }
    }

    fn for_requirement(requirement: &semver::VersionReq) -> Option<Self> {
        use semver::Op;

        let mut interval = Self::default();
        let prereleases = requirement
            .comparators
            .iter()
            .any(|comparator| !comparator.pre.is_empty());
        for comparator in &requirement.comparators {
            let mut base = semver::Version::new(
                comparator.major,
                comparator.minor.unwrap_or(0),
                comparator.patch.unwrap_or(0),
            );
            base.pre = comparator.pre.clone();
            let next_major = || {
                comparator
                    .major
                    .checked_add(1)
                    .map(|major| semver::Version::new(major, 0, 0))
            };
            let next_minor = || {
                comparator
                    .minor?
                    .checked_add(1)
                    .map(|minor| semver::Version::new(comparator.major, minor, 0))
            };
            let next_prefix = || {
                if comparator.minor.is_some() {
                    next_minor()
                } else {
                    next_major()
                }
            };
            match comparator.op {
                Op::Exact | Op::Wildcard if comparator.patch.is_some() => {
                    interval.constrain_lower(base.clone(), true);
                    interval.constrain_upper(base, true);
                }
                Op::Exact | Op::Wildcard => {
                    interval.constrain_lower(base, true);
                    interval.constrain_upper(next_prefix()?, false);
                }
                Op::Greater if comparator.patch.is_none() => {
                    let mut lower = next_prefix()?;
                    if prereleases {
                        lower.pre = semver::Prerelease::new("0").ok()?;
                    }
                    interval.constrain_lower(lower, true);
                }
                Op::Greater => interval.constrain_lower(base, false),
                Op::GreaterEq => interval.constrain_lower(base, true),
                Op::Less => interval.constrain_upper(base, false),
                Op::LessEq if comparator.patch.is_none() => {
                    interval.constrain_upper(next_prefix()?, false);
                }
                Op::LessEq => interval.constrain_upper(base, true),
                Op::Tilde => {
                    interval.constrain_lower(base, true);
                    interval.constrain_upper(next_prefix()?, false);
                }
                Op::Caret => {
                    // Partial caret comparators can admit a prerelease at
                    // their numeric lower bound when another comparator opts in.
                    if prereleases && comparator.patch.is_none() {
                        base.pre = semver::Prerelease::new("0").ok()?;
                    }
                    interval.constrain_lower(base, true);
                    let upper = if comparator.major > 0 || comparator.minor.is_none() {
                        next_major()?
                    } else if comparator.minor != Some(0) || comparator.patch.is_none() {
                        next_minor()?
                    } else {
                        semver::Version::new(0, 0, comparator.patch?.checked_add(1)?)
                    };
                    interval.constrain_upper(upper, false);
                }
                _ => return None,
            }
        }
        Some(interval)
    }

    fn has_witness(&self, requirement: &semver::VersionReq) -> bool {
        let mut candidate = self.lower.as_ref().map_or_else(
            || semver::Version::new(0, 0, 0),
            |(version, _)| version.clone(),
        );
        if requirement.matches(&candidate) {
            return true;
        }
        if !candidate.pre.is_empty() {
            candidate.pre = semver::Prerelease::EMPTY;
        } else if let Some(patch) = candidate.patch.checked_add(1) {
            candidate.patch = patch;
        }
        if requirement.matches(&candidate) {
            return true;
        }
        requirement.comparators.iter().any(|comparator| {
            if comparator.pre.is_empty() {
                return false;
            }
            let mut version = semver::Version::new(
                comparator.major,
                comparator.minor.unwrap_or(0),
                comparator.patch.unwrap_or(0),
            );
            version.pre = comparator.pre.clone();
            if requirement.matches(&version) {
                return true;
            }
            // Appending .0 is the immediate successor within prereleases.
            version.pre = match semver::Prerelease::new(&format!("{}.0", comparator.pre)) {
                Ok(value) => value,
                Err(_) => return false,
            };
            requirement.matches(&version)
        })
    }

    fn implies(&self, op: VersionOp, expected: &semver::Version) -> bool {
        let lower = |strict: bool| {
            self.lower.as_ref().is_some_and(|(version, inclusive)| {
                version > expected || (version == expected && (!strict || !inclusive))
            })
        };
        let upper = |strict: bool| {
            self.upper.as_ref().is_some_and(|(version, inclusive)| {
                version < expected || (version == expected && (!strict || !inclusive))
            })
        };
        match op {
            VersionOp::Eq => lower(false) && upper(false),
            VersionOp::Ne => lower(true) || upper(true),
            VersionOp::Lt => upper(true),
            VersionOp::Le => upper(false),
            VersionOp::Gt => lower(true),
            VersionOp::Ge => lower(false),
        }
    }
}

/// Convert npm whitespace conjunctions, ||, hyphen ranges and implicit exact or
/// partial versions into Cargo-semver comparator sets. Dist-tags, URLs and other
/// non-version sources remain unknown instead of yielding digit tuples.
fn npm_version_requirements(input: &str) -> Option<Vec<semver::VersionReq>> {
    let mut requirements = Vec::new();
    for alternative in input.split("||") {
        let tokens: Vec<_> = alternative.split_whitespace().collect();
        if tokens.is_empty() {
            return None;
        }
        if tokens.len() == 3 && tokens[1] == "-" {
            let lower = semver::Comparator::parse(&format!(
                ">={}",
                tokens[0].strip_prefix('v').unwrap_or(tokens[0])
            ))
            .ok()?;
            let upper = semver::Comparator::parse(&format!(
                "<={}",
                tokens[2].strip_prefix('v').unwrap_or(tokens[2])
            ))
            .ok()?;
            requirements.push(semver::VersionReq {
                comparators: vec![lower, upper],
            });
            continue;
        }
        let mut comparators = Vec::new();
        let mut tokens = tokens.into_iter();
        while let Some(token) = tokens.next() {
            if matches!(token, "*" | "x" | "X") {
                continue;
            }
            let (operator, value) = if matches!(token, "<" | "<=" | ">" | ">=" | "=" | "~" | "^") {
                (token, tokens.next()?)
            } else {
                let boundary = token
                    .find(|character: char| !matches!(character, '<' | '>' | '=' | '~' | '^'))
                    .unwrap_or(token.len());
                token.split_at(boundary)
            };
            let operator = if operator.is_empty() { "=" } else { operator };
            let value = value.strip_prefix('v').unwrap_or(value);
            if !value.starts_with(|character: char| character.is_ascii_digit()) {
                return None;
            }
            let comparator = semver::Comparator::parse(&format!("{operator}{value}")).ok()?;
            if comparator.op == semver::Op::Greater && comparator.patch.is_none() {
                // npm expands >1 and >1.2 to the next stable major or minor.
                let (major, minor) = match comparator.minor {
                    Some(minor) => (comparator.major, minor.checked_add(1)?),
                    None => (comparator.major.checked_add(1)?, 0),
                };
                comparators.push(semver::Comparator::parse(&format!(">={major}.{minor}.0")).ok()?);
            }
            if comparator.op == semver::Op::Caret && comparator.patch.is_none() {
                // npm expands partial carets to a stable lower bound; Cargo
                // can admit a prerelease here when another comparator opts in.
                comparators.push(
                    semver::Comparator::parse(&format!(
                        ">={}.{}.0",
                        comparator.major,
                        comparator.minor.unwrap_or(0)
                    ))
                    .ok()?,
                );
            }
            comparators.push(comparator);
        }
        requirements.push(semver::VersionReq { comparators });
    }
    Some(requirements)
}

fn dependency_range_matches(input: &str, npm: bool, op: VersionOp, expected: &str) -> bool {
    let expected = expected.trim().strip_prefix('v').unwrap_or(expected.trim());
    // A predicate boundary of 16 or 1.2 means 16.0.0 or 1.2.0, not another range.
    if expected
        .split(['-', '+'])
        .next()
        .is_some_and(|numeric| numeric.contains(['*', 'x', 'X']))
    {
        return false;
    }
    let Ok(boundary) = semver::Comparator::parse(&format!("={expected}")) else {
        return false;
    };
    let mut expected = semver::Version::new(
        boundary.major,
        boundary.minor.unwrap_or(0),
        boundary.patch.unwrap_or(0),
    );
    expected.pre = boundary.pre;
    let requirements = if npm {
        npm_version_requirements(input)
    } else {
        semver::VersionReq::parse(input)
            .ok()
            .map(|requirement| vec![requirement])
    };
    let Some(requirements) = requirements else {
        return false;
    };
    let mut nonempty = false;
    for requirement in requirements {
        let Some(interval) = DependencyVersionInterval::for_requirement(&requirement) else {
            return false;
        };
        if interval.is_empty() {
            continue;
        }
        // An unproven alternative cannot be discarded from an OR: doing so
        // could turn an uncertain range into a false positive.
        if !interval.has_witness(&requirement) || !interval.implies(op, &expected) {
            return false;
        }
        nonempty = true;
    }
    nonempty
}

/// Whether `name` is a plain program name. Skills arrive through imports, bundles and
/// remotes, so a name one gives must not be able to pick a path or read as an option.
#[must_use]
pub fn is_plain_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

/// Find a tool a skill names, looking only in the absolute `PATH` entries.
///
/// That way `.`, an empty entry or a relative one cannot serve it from the working directory.
/// On Windows only an `.exe` counts, because `Command` runs `.bat` and `.cmd` files through a
/// shell.
#[must_use]
pub fn resolve_tool(name: &str) -> Option<std::path::PathBuf> {
    if !is_plain_tool_name(name) {
        return None;
    }
    let file_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&file_name))
        .find(|path| is_executable_file(path))
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// Outcome of probing `<tool> --version` through the safety gate.
#[derive(Debug)]
pub enum ToolVersionProbe {
    /// Command executed and returned process output.
    Output(std::process::Output),
    /// Safety gate (`dcg`) was unavailable, so the probe was not executed.
    SafetyUnavailable,
    /// Command was blocked by policy or failed to execute.
    Unavailable,
}

/// Probe `<tool> --version` for a tool from [`resolve_tool`], distinguishing
/// missing `dcg` from policy refusals (meta_skill-eri5).
#[must_use]
pub fn probe_tool_version(tool: &std::path::Path) -> ToolVersionProbe {
    let command = format!("{} --version", tool.display());
    let allowed =
        crate::security::SafetyGate::from_env().and_then(|gate| gate.enforce(&command, None));
    if let Err(err) = allowed {
        let msg = err.to_string();
        if msg.contains("safety system unavailable") || msg.contains("dcg unavailable") {
            tracing::warn!("not running {command}: command safety unavailable (dcg not found)");
            return ToolVersionProbe::SafetyUnavailable;
        }
        tracing::warn!("not running {command}: {err}");
        return ToolVersionProbe::Unavailable;
    }
    match std::process::Command::new(tool).arg("--version").output() {
        Ok(out) => ToolVersionProbe::Output(out),
        Err(_) => ToolVersionProbe::Unavailable,
    }
}

/// Run `<tool> --version` for a tool from [`resolve_tool`], if the safety gate allows it.
/// With no gate to ask, nothing runs and the caller sees no version.
#[must_use]
pub fn run_tool_version(tool: &std::path::Path) -> Option<std::process::Output> {
    match probe_tool_version(tool) {
        ToolVersionProbe::Output(out) => Some(out),
        ToolVersionProbe::SafetyUnavailable | ToolVersionProbe::Unavailable => None,
    }
}

fn parse_op_and_rhs(input: &str) -> Option<(VersionOp, String)> {
    for op_str in ["==", "!=", "<=", ">=", "<", ">", "="] {
        if let Some(rest) = input.strip_prefix(op_str) {
            let op = VersionOp::parse(op_str)?;
            let rhs = rest.trim().trim_matches(['"', '\'']).to_string();
            if !rhs.is_empty() {
                return Some((op, rhs));
            }
        }
    }
    None
}

fn parse_target_op_rhs(input: &str) -> Option<(String, VersionOp, String)> {
    for op_str in ["==", "!=", "<=", ">=", "<", ">", "="] {
        if let Some((lhs, rhs)) = input.split_once(op_str) {
            let target = lhs.trim().to_string();
            let op = VersionOp::parse(op_str)?;
            let version = rhs.trim().trim_matches(['"', '\'']).to_string();
            if !target.is_empty() && !version.is_empty() {
                return Some((target, op, version));
            }
        }
    }
    None
}

// =============================================================================
// EVIDENCE AND PROVENANCE
// =============================================================================

/// Rule-level evidence index for provenance and auditing.
/// Uses `BTreeMap` for deterministic serialization (consistent JSON output).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SkillEvidenceIndex {
    /// Map of rule ID to evidence references
    pub rules: std::collections::BTreeMap<String, Vec<EvidenceRef>>,
    /// Coverage statistics
    pub coverage: EvidenceCoverage,
}

/// Reference to evidence supporting a rule
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceRef {
    /// CASS session ID
    pub session_id: String,
    /// Message range within session
    pub message_range: (u32, u32),
    /// Hash of the snippet
    pub snippet_hash: String,
    /// SHA-256 of the cited, safety-filtered CASS messages. Separate from
    /// the snippet, which can be abbreviated or synthesized. Older evidence
    /// can be located but has no recorded source content to compare against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<String>,
    /// Optional excerpt (may be redacted)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    /// Detail level of evidence
    pub level: EvidenceLevel,
    /// Confidence score (0.0 - 1.0)
    pub confidence: f32,
}

/// Level of detail for evidence
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EvidenceLevel {
    /// Hash + message range only
    Pointer,
    /// Minimal redacted excerpt
    Excerpt,
    /// Full context available via CASS
    Expanded,
}

/// Evidence coverage statistics
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvidenceCoverage {
    /// Total number of rules
    pub total_rules: usize,
    /// Rules with at least one evidence reference
    pub rules_with_evidence: usize,
    /// Average confidence across all evidence
    pub avg_confidence: f32,
}

// =============================================================================
// SKILL PACK (RUNTIME CACHE)
// =============================================================================

/// Precompiled runtime cache for low-latency load/suggest
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillPack {
    /// Skill ID
    pub skill_id: String,
    /// Path to pack file
    pub pack_path: std::path::PathBuf,
    /// Hash of the spec
    pub spec_hash: String,
    /// Hash of the slices
    pub slices_hash: String,
    /// Hash of the embeddings
    pub embedding_hash: String,
}

/// Pack contracts define minimal guidance guarantees for specific tasks
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackContract {
    /// Contract ID (e.g., "`DebugContract`")
    pub id: String,
    /// Description of what this contract guarantees
    pub description: String,
    /// Required coverage groups
    pub required_groups: Vec<String>,
    /// Mandatory slice IDs
    pub mandatory_slices: Vec<String>,
    /// Optional max slices per coverage group
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_group: Option<usize>,
    /// Optional weighting by coverage group (lowercase keys)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_weights: Option<HashMap<String, f32>>,
    /// Optional weighting by tag (lowercase keys)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_weights: Option<HashMap<String, f32>>,
}

// =============================================================================
// SPEC LENS (MARKDOWN MAPPING)
// =============================================================================

/// Mapping from compiled markdown back to spec blocks.
/// Note: Named `SpecLensMapping` to avoid collision with the `SpecLens`
/// converter type in `spec_lens.rs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecLensMapping {
    /// Format version
    pub format_version: String,
    /// Block mappings
    pub blocks: Vec<BlockLens>,
}

/// Mapping for a single block
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockLens {
    /// Block ID in the spec
    pub block_id: String,
    /// Section name
    pub section: String,
    /// Block type
    pub block_type: String,
    /// Byte range in compiled markdown
    pub byte_range: (u32, u32),
}

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_predicates_compare_allowed_ranges_not_version_digits() {
        use VersionOp::{Eq, Ge, Gt, Le, Lt, Ne};

        for (input, npm, op, boundary, expected) in [
            ("<16.0.0", true, Ge, "16.0.0", false),
            ("<16.0.0", true, Lt, "16.0.0", true),
            ("<16.0.0", true, Ne, "16.0.0", true),
            ("<=16", true, Le, "16.0.0", false),
            ("<=16", true, Lt, "17", true),
            (">16", true, Ge, "17", true),
            (">16.0.0", true, Gt, "16", true),
            (">=16 <17", true, Ge, "16", true),
            (">=16 <17", true, Lt, "17", true),
            (">=16 <17", true, Eq, "16", false),
            (">=16 <17", true, Ne, "16", false),
            ("^15 || ^16", true, Ge, "16", false),
            ("^15 || ^16", true, Lt, "17", true),
            ("^16 || ^17", true, Ge, "16", true),
            ("16 - 17", true, Lt, "18", true),
            ("16 - 17", true, Le, "17.0.0", false),
            ("16.1.0 - 16.2.0", true, Le, "16.2.0", true),
            ("16.2.x", true, Lt, "16.3", true),
            ("16.2", true, Lt, "16.3", true),
            ("16.2.0", true, Eq, "16.2.0", true),
            ("=v16.2.0+build.7", true, Eq, "16.2.0", true),
            ("^0.2.3", true, Lt, "0.3", true),
            ("^0.0.3", true, Lt, "0.0.4", true),
            ("~1.2", true, Lt, "1.3", true),
            ("~1", true, Lt, "2", true),
            ("1.2.3", false, Eq, "1.2.3", false),
            ("1.2.3", false, Ge, "1.2.3", true),
            ("1.2.3", false, Lt, "2", true),
            ("=1.2.3", false, Eq, "1.2.3", true),
            ("0.0", false, Lt, "0.1", true),
            (">=1.2, <2", false, Ge, "1.2", true),
            ("1.0.0-alpha", true, Ge, "1.0.0", false),
            ("^1.0.0-alpha", true, Ge, "1.0.0", false),
            ("^1.0.0-alpha", true, Ge, "1.0.0-alpha", true),
            (">1.2, >=1.3.0-alpha", false, Ge, "1.3.0", false),
            ("^1, >=1.0.0-alpha", false, Ge, "1.0.0", false),
            ("^1, >=1.0.0", false, Ge, "1.0.0", true),
            ("^1 >=1.0.0-alpha", true, Ge, "1.0.0", true),
            ("^1 >=1.0.0-alpha <1.0.0", true, Lt, "1.0.0", false),
            (">1.2 >=1.3.0-alpha", true, Ge, "1.3.0", true),
            (">1.2 >=1.3.0-alpha <1.3.0", true, Lt, "1.3.0", false),
            (">=2 <1 || 3.0.0", true, Eq, "3.0.0", true),
            (">=2, <1", false, Ne, "1", false),
            ("*", true, Ge, "16", false),
            ("latest", true, Ne, "16", false),
            ("next-16.0.0", true, Ge, "16", false),
            ("file:../16.0.0", true, Ge, "16", false),
            ("https://example.invalid/v16.0.0", true, Ne, "16", false),
            ("^16 || invalid", true, Ge, "16", false),
            ("> =16", true, Ge, "16", false),
            ("16", true, Eq, "16.*", false),
            ("", true, Ne, "16", false),
        ] {
            assert_eq!(
                dependency_range_matches(input, npm, op, boundary),
                expected,
                "{input:?} (npm={npm}) {op:?} {boundary}"
            );
        }
    }

    #[test]
    fn admitted_cargo_predicates_have_no_semver_counterexamples() {
        let requirements = [
            "*",
            "1",
            "1.2",
            "1.2.3",
            "0",
            "0.0",
            "^0.0.3",
            "~1.2",
            "=1",
            "=1.2",
            "=1.2.3",
            "1.*",
            "1.2.*",
            ">1",
            ">1.2",
            ">1.2.3",
            ">=1",
            ">=1.2",
            "<=1",
            "<=1.2",
            "<2",
            "<1.2.3",
            ">=1, <2",
            ">1.2, >=1.3.0-alpha",
            "^1, >=1.0.0-alpha",
            "~1.2, >=1.2.1-alpha",
            "^1.2.3-alpha",
            ">1.2.3-alpha, <1.2.3-beta",
            "=1.2.3-alpha",
        ];
        let mut versions = Vec::new();
        for major in 0..=3 {
            for minor in 0..=3 {
                for patch in 0..=4 {
                    for pre in ["", "0", "alpha", "alpha.0", "beta", "rc.1"] {
                        let mut version = semver::Version::new(major, minor, patch);
                        version.pre = semver::Prerelease::new(pre).unwrap();
                        versions.push(version);
                    }
                }
            }
        }
        for input in requirements {
            let requirement = semver::VersionReq::parse(input).unwrap();
            let allowed: Vec<_> = versions
                .iter()
                .filter(|version| requirement.matches(version))
                .collect();
            for boundary in [
                "0.0.3",
                "1.0.0",
                "1.2.0",
                "1.2.3-alpha",
                "1.2.3",
                "1.3.0",
                "2.0.0",
            ] {
                for op in [
                    VersionOp::Eq,
                    VersionOp::Ne,
                    VersionOp::Lt,
                    VersionOp::Le,
                    VersionOp::Gt,
                    VersionOp::Ge,
                ] {
                    if dependency_range_matches(input, false, op, boundary) {
                        for version in &allowed {
                            assert!(
                                op.compare(&version.to_string(), boundary),
                                "{input} admitted {op:?} {boundary}, but permits {version}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn exact_package_context_is_scoped_and_uses_semver_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let versions: Vec<PackageVersion> = ["next=16.1.0+local", "@org/ui=v3.0.0-rc.1"]
            .iter()
            .map(|value| value.parse().unwrap())
            .collect();
        check_package_versions(&versions).unwrap();
        let check = |expr: &str| {
            SlicePredicate::parse(expr)
                .unwrap()
                .evaluate_for(dir.path(), &versions)
        };
        assert!(check("package:next == 16.1"));
        assert!(!check("package:next < 16"));
        assert!(check("package:@org/ui < 3.0.0"));
        assert!(!check("package:@org/ui >= 3"));
        assert!(!check("package:absent != 0"));
        assert!(
            !SlicePredicate::parse("package:next >= 16")
                .unwrap()
                .evaluate(dir.path())
        );
        assert!(check_package_versions(&[versions[0].clone(), versions[0].clone()]).is_err());
        for invalid in [
            "next",
            "next=^16",
            "=1.0.0",
            "next=1.0",
            "@scope/=3.2.1",
            "a/b=2.0.0",
        ] {
            assert!(invalid.parse::<PackageVersion>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn cargo_predicates_resolve_explicit_workspace_inheritance_and_aliases() {
        let root = tempfile::tempdir().unwrap();
        let member = root.path().join("crates/member");
        let source = member.join("src/nested");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = ['crates/*']\n[workspace.package]\nedition = '2024'\n\
             [workspace.dependencies]\nserde = '1.0.200'\n\
             json_alias = { package = 'serde_json', version = '1.0.140' }\n\
             cc = '1.2'\nundeclared = '9'\n",
        )
        .unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = 'member'\nversion = '0.1.0'\nedition.workspace = true\n\
             [dependencies]\nserde.workspace = true\n\
             [dev-dependencies]\njson_alias.workspace = true\n\
             [build-dependencies]\ncc.workspace = true\n",
        )
        .unwrap();
        let evaluate =
            |expression: &str| SlicePredicate::parse(expression).unwrap().evaluate(&source);
        for expression in [
            "rust:edition == 2024",
            "package:serde >= 1.0.200",
            "package:serde < 2",
            "package:json_alias >= 1",
            "package:serde_json < 2",
            "package:cc >= 1.2",
        ] {
            assert!(evaluate(expression), "{expression}");
        }
        for expression in [
            "package:undeclared >= 1",
            "package:missing != 1",
            "package:serde == 1.0.200",
        ] {
            assert!(!evaluate(expression), "{expression}");
        }
        // A workspace default is not inheritance. A dependency override uses
        // the member's declaration and an omitted edition retains Cargo's default.
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = 'member'\nversion = '0.1.0'\n[dependencies]\nserde = '<1'\n",
        )
        .unwrap();
        assert!(evaluate("rust:edition == 2015"));
        assert!(!evaluate("rust:edition >= 2024"));
        assert!(evaluate("package:serde < 1"));
        assert!(!evaluate("package:serde >= 1"));
        assert!(!evaluate("package:serde_json >= 1"));
    }

    #[test]
    fn cargo_predicates_respect_workspace_and_manifest_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("shared");
        let member = root.path().join("member");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nmembers = ['../member']\n[workspace.package]\nedition = '2024'\n\
             [workspace.dependencies]\nserde = '1'\n",
        )
        .unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = 'member'\nversion = '0.1.0'\nworkspace = '../shared'\n\
             edition.workspace = true\n[dependencies]\nserde.workspace = true\n",
        )
        .unwrap();
        let edition = SlicePredicate::parse("rust:edition >= 2024").unwrap();
        let serde = SlicePredicate::parse("package:serde >= 1").unwrap();
        assert!(edition.evaluate(&member));
        assert!(serde.evaluate(&member));
        assert!(
            !edition.evaluate(&workspace),
            "virtual roots have no single edition"
        );
        assert!(
            !serde.evaluate(&workspace),
            "workspace declarations are not dependencies"
        );

        std::fs::write(member.join("src/Cargo.toml"), "not a valid manifest =").unwrap();
        assert!(!edition.evaluate(&member.join("src")));
        assert!(!serde.evaluate(&member.join("src")));
        // A nearer standalone workspace must not inherit from the outer one.
        std::fs::write(
            member.join("src/Cargo.toml"),
            "[package]\nname = 'nested'\nversion = '0.1.0'\nedition.workspace = true\n\
             [workspace]\n[dependencies]\nserde.workspace = true\n",
        )
        .unwrap();
        assert!(!edition.evaluate(&member.join("src")));
        assert!(!serde.evaluate(&member.join("src")));
    }

    #[test]
    fn dependency_predicates_do_not_ignore_conflicting_or_unknown_sources() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = 'conflicting'\nversion = '0.1.0'\n[dependencies]\n\
             common = { package = 'shared', version = '2' }\n\
             local = { path = '../local' }\n\
             platform = '2'\n\
             [dev-dependencies]\nold = { package = 'shared', version = '1' }\n\
             [target.'cfg(windows)'.dependencies]\nplatform = '1'\nonly_windows = '3'\n",
        )
        .unwrap();
        let evaluate = |expression: &str| {
            SlicePredicate::parse(expression)
                .unwrap()
                .evaluate(root.path())
        };
        assert!(evaluate("package:common >= 2"));
        assert!(!evaluate("package:shared >= 2"));
        assert!(!evaluate("package:local != 1"));
        assert!(!evaluate("package:platform >= 2"));
        assert!(!evaluate("package:only_windows >= 3"));
        std::fs::write(
            root.path().join("package.json"),
            r#"{"dependencies":{"next":"<16"},"devDependencies":{"next":"^16"},"optionalDependencies":{"optional":"^2"}}"#,
        ).unwrap();
        assert!(!evaluate("package:next >= 16"));
        assert!(!evaluate("package:next < 16"));
        assert!(evaluate("package:optional >= 2"));
    }

    #[test]
    fn test_plain_tool_names() {
        for name in ["git", "rustc", "gcc-14", "g++", "python3.12", "fd_find"] {
            assert!(is_plain_tool_name(name), "{name} should pass");
        }
        for name in [
            "",
            ".",
            "..",
            "./x",
            "../x",
            "/usr/bin/git",
            "a/b",
            "a\\b",
            "-x",
            "--version",
            ".hidden",
            "git status",
            "git;id",
            "$(id)",
            "`id`",
            "a|b",
            "é",
        ] {
            assert!(!is_plain_tool_name(name), "{name:?} should fail");
        }
    }

    #[test]
    fn test_skill_new() {
        let skill = Skill::new("test-id", "Test Skill");
        assert_eq!(skill.id, "test-id");
        assert_eq!(skill.name, "Test Skill");
    }

    #[test]
    fn test_skill_spec_new() {
        let spec = SkillSpec::new("test-id", "Test Skill");
        assert_eq!(spec.metadata.id, "test-id");
        assert_eq!(spec.metadata.name, "Test Skill");
    }

    #[test]
    fn descriptive_metadata_lists_have_a_canonical_scalar_form() {
        let metadata: SkillMetadata = serde_json::from_value(serde_json::json!({
            "description": ["Find a recipe.", "Verify its result."],
            "author": ["kshitijk4poor", "alt-glitch", "purzbeats"],
            "license": ["MIT", "Apache-2.0"],
        }))
        .unwrap();
        assert_eq!(metadata.description, "Find a recipe.\nVerify its result.");
        assert_eq!(
            metadata.author.as_deref(),
            Some("kshitijk4poor, alt-glitch, purzbeats")
        );
        assert_eq!(metadata.license.as_deref(), Some("MIT, Apache-2.0"));
        let canonical = serde_json::to_value(&metadata).unwrap();
        assert!(canonical["description"].is_string());
        assert!(canonical["author"].is_string());
        assert!(canonical["license"].is_string());
        let reopened: SkillMetadata = serde_json::from_value(canonical.clone()).unwrap();
        assert_eq!(serde_json::to_value(reopened).unwrap(), canonical);
    }

    #[test]
    fn descriptive_metadata_preserves_scalar_text_and_optional_defaults() {
        let metadata: SkillMetadata = serde_json::from_value(serde_json::json!({
            "description": "  Exact prose.\nAnother line.  ",
            "author": "  Zoë, Ph.D.  ",
            "license": "MIT OR Apache-2.0",
        }))
        .unwrap();
        assert_eq!(metadata.description, "  Exact prose.\nAnother line.  ");
        assert_eq!(metadata.author.as_deref(), Some("  Zoë, Ph.D.  "));
        assert_eq!(metadata.license.as_deref(), Some("MIT OR Apache-2.0"));

        let absent: SkillMetadata = serde_json::from_str("{}").unwrap();
        assert!(absent.description.is_empty());
        assert!(absent.author.is_none());
        assert!(absent.license.is_none());
        let nulls: SkillMetadata =
            serde_json::from_str(r#"{"author":null,"license":null}"#).unwrap();
        assert!(nulls.author.is_none());
        assert!(nulls.license.is_none());
        let empty: SkillMetadata =
            serde_json::from_str(r#"{"description":[],"author":[],"license":[]}"#).unwrap();
        assert!(empty.description.is_empty());
        assert_eq!(empty.author.as_deref(), Some(""));
        assert_eq!(empty.license.as_deref(), Some(""));
    }

    #[test]
    fn descriptive_metadata_rejects_nontext_values_with_field_context() {
        use serde_json::json;

        for field in ["description", "author", "license"] {
            for value in [json!(42), json!(true), json!({"name": "someone"})] {
                let mut metadata = json!({});
                metadata[field] = value;
                let error = serde_json::from_value::<SkillMetadata>(metadata)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(field), "{error}");
            }
            for item in [json!(42), json!(false), json!(null), json!({}), json!([])] {
                let mut metadata = json!({});
                metadata[field] = json!(["valid text", item]);
                let error = serde_json::from_value::<SkillMetadata>(metadata)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(&format!("{field}[1]")), "{error}");
            }
        }
        assert!(
            serde_json::from_str::<SkillMetadata>(r#"{"description":null}"#)
                .unwrap_err()
                .to_string()
                .contains("description")
        );
        for field in ["id", "name", "version"] {
            let mut metadata = json!({});
            metadata[field] = json!(["first", "second"]);
            assert!(serde_json::from_value::<SkillMetadata>(metadata).is_err());
        }
    }

    #[test]
    fn test_skill_layer_ordering() {
        assert!(SkillLayer::Base < SkillLayer::Org);
        assert!(SkillLayer::Org < SkillLayer::Project);
        assert!(SkillLayer::Project < SkillLayer::User);
    }

    #[test]
    fn test_slice_type_serialization() {
        let slice_type = SliceType::Policy;
        let json = serde_json::to_string(&slice_type).unwrap();
        assert_eq!(json, "\"policy\"");
    }

    #[test]
    fn test_version_op_variants() {
        let ops = [
            VersionOp::Eq,
            VersionOp::Ne,
            VersionOp::Lt,
            VersionOp::Le,
            VersionOp::Gt,
            VersionOp::Ge,
        ];
        for op in ops {
            let json = serde_json::to_string(&op).unwrap();
            let parsed: VersionOp = serde_json::from_str(&json).unwrap();
            assert_eq!(op, parsed);
        }
    }

    // Context tags tests

    #[test]
    fn test_context_tags_empty() {
        let ctx = ContextTags::default();
        assert!(ctx.is_empty());
    }

    #[test]
    fn test_context_tags_not_empty() {
        let ctx = ContextTags {
            project_types: vec!["rust".to_string()],
            ..Default::default()
        };
        assert!(!ctx.is_empty());
    }

    #[test]
    fn test_context_tags_matches_project_type() {
        let ctx = ContextTags {
            project_types: vec!["rust".to_string(), "python".to_string()],
            ..Default::default()
        };
        assert!(ctx.matches_project_type("rust"));
        assert!(ctx.matches_project_type("RUST")); // Case insensitive
        assert!(ctx.matches_project_type("Python"));
        assert!(!ctx.matches_project_type("node"));
    }

    #[test]
    fn test_context_tags_matches_file() {
        let ctx = ContextTags {
            file_patterns: vec!["*.rs".to_string(), "Cargo.toml".to_string()],
            ..Default::default()
        };
        assert!(ctx.matches_file("main.rs"));
        assert!(ctx.matches_file("lib.rs"));
        assert!(ctx.matches_file("Cargo.toml"));
        assert!(!ctx.matches_file("package.json"));
    }

    #[test]
    fn test_context_tags_matches_tool() {
        let ctx = ContextTags {
            tools: vec!["cargo".to_string(), "rustc".to_string()],
            ..Default::default()
        };
        assert!(ctx.matches_tool("cargo"));
        assert!(ctx.matches_tool("CARGO")); // Case insensitive
        assert!(ctx.matches_tool("rustc"));
        assert!(!ctx.matches_tool("npm"));
    }

    #[test]
    fn test_context_signal_new() {
        let signal = ContextSignal::new("error_handling", "use.*thiserror", 0.8);
        assert_eq!(signal.name, "error_handling");
        assert_eq!(signal.pattern, "use.*thiserror");
        assert!((signal.weight - 0.8).abs() < 0.001);
    }

    #[test]
    fn test_context_signal_weight_clamped() {
        let signal = ContextSignal::new("test", "pattern", 1.5);
        assert!((signal.weight - 1.0).abs() < 0.001);

        let signal = ContextSignal::new("test", "pattern", -0.5);
        assert!(signal.weight.abs() < 0.001);
    }

    #[test]
    fn test_context_signal_compile_pattern() {
        let signal = ContextSignal::new("test", r"Result<.*,.*>", 0.5);
        let regex = signal.compile_pattern();
        assert!(regex.is_some());
        let regex = regex.unwrap();
        assert!(regex.is_match("fn foo() -> Result<i32, Error>"));
    }

    #[test]
    fn test_context_signal_invalid_pattern() {
        let signal = ContextSignal::new("test", "[invalid", 0.5);
        let regex = signal.compile_pattern();
        assert!(regex.is_none());
    }

    #[test]
    fn test_context_tags_serialization() {
        let ctx = ContextTags {
            project_types: vec!["rust".to_string()],
            file_patterns: vec!["*.rs".to_string()],
            tools: vec!["cargo".to_string()],
            signals: vec![ContextSignal::new("test", "pattern", 0.5)],
        };
        let json = serde_json::to_string(&ctx).unwrap();
        let parsed: ContextTags = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.project_types, ctx.project_types);
        assert_eq!(parsed.file_patterns, ctx.file_patterns);
        assert_eq!(parsed.tools, ctx.tools);
        assert_eq!(parsed.signals.len(), 1);
    }

    #[test]
    fn test_skill_metadata_with_context() {
        let yaml = r#"
id: rust-errors
name: Rust Error Handling
version: "1.0.0"
context:
  project_types:
    - rust
  file_patterns:
    - "*.rs"
  tools:
    - cargo
  signals:
    - name: thiserror_usage
      pattern: "use.*thiserror"
      weight: 0.8
"#;
        let metadata: SkillMetadata = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(metadata.id, "rust-errors");
        assert!(!metadata.context.is_empty());
        assert!(metadata.context.matches_project_type("rust"));
        assert!(metadata.context.matches_file("main.rs"));
        assert!(metadata.context.matches_tool("cargo"));
        assert_eq!(metadata.context.signals.len(), 1);
    }

    #[test]
    fn test_skill_metadata_empty_context_not_serialized() {
        let metadata = SkillMetadata {
            id: "test".to_string(),
            name: "Test".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_string(&metadata).unwrap();
        // Empty context should not be in the JSON
        assert!(!json.contains("context"));
    }

    #[test]
    fn project_globs_follow_explicit_path_components() {
        let temp = tempfile::tempdir().unwrap();
        // The working directory itself is a literal, not part of the glob.
        let root = temp.path().join("app[1]");
        std::fs::create_dir_all(root.join("src/ui/widgets")).unwrap();
        std::fs::create_dir_all(root.join("app/[id]")).unwrap();
        for file in [
            "Cargo.toml",
            "app/[id]/page.tsx",
            "src/index.js",
            "src/ui/widgets/item2.ts",
            "src/ui/λ.rs",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        for pattern in [
            "Cargo.toml",
            "app/[id]/page.tsx",
            "app/[[]id[]]/page.tsx",
            "src/ui/widgets/item[1-3].ts",
            "Cargo.*",
            "./src",
            "src/ui/",
            "src/ui/λ.rs",
            "src/**/*.ts",
            "src/**/*.js",
            "**/Cargo.toml",
            "s?c/[au]i/*/item[1-3].ts",
            "*/ui/**/?.rs",
        ] {
            assert!(project_file_matches(&root, pattern), "{pattern}");
        }
        for pattern in [
            "",
            ".",
            "src/*.ts",
            "*.ts",
            "src/*/*.ts",
            "src/**/item[4-6].ts",
            "src/ui/**/*.js",
            "src/[bad",
            "app/[id]/missing.tsx",
            "app/[id]/page.tsx/",
            "Cargo.toml/",
            "Cargo.*/",
            "Cargo.toml/*",
        ] {
            assert!(!project_file_matches(&root, pattern), "{pattern}");
        }
    }

    #[test]
    fn project_globs_stay_inside_the_project_and_bound_recursive_search() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let outside = temp.path().join("outside.ts");
        std::fs::write(&outside, "").unwrap();
        let deep = format!("{}deep.ts", "inner/".repeat(40));
        std::fs::create_dir_all(root.join(&deep).parent().unwrap()).unwrap();
        std::fs::write(root.join(&deep), "").unwrap();
        for pattern in [
            outside.to_str().unwrap(),
            "../outside.ts",
            "inner/../../*.ts",
            "**/../outside.ts",
            "**/*.ts",
        ] {
            assert!(!project_file_matches(&root, pattern), "{pattern}");
        }
        // A known literal path needs no discovery and remains usable.
        assert!(project_file_matches(&root, &deep));
    }

    #[cfg(unix)]
    #[test]
    fn project_globs_do_not_follow_links_or_accept_link_targets() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let outside = temp.path().join("other");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("private.ts"), "").unwrap();
        symlink(&outside, root.join("src/vendor")).unwrap();
        symlink(&outside, root.join("src/[id]")).unwrap();
        symlink(outside.join("private.ts"), root.join("linked.ts")).unwrap();
        symlink(&root, root.join("src/loop")).unwrap();
        for pattern in [
            "linked.ts",
            "*.ts",
            "src/vendor",
            "src/vendor/private.ts",
            "src/[id]/private.ts",
            "src/vendor/**/*.ts",
            "src/*/*.ts",
            "**/*.ts",
            "src/loop",
        ] {
            assert!(!project_file_matches(&root, pattern), "{pattern}");
        }
        assert!(!project_file_matches(
            &root.join("src/vendor"),
            "private.ts"
        ));
    }

    #[test]
    fn file_and_exists_predicates_use_the_project_glob_matcher() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src/nested")).unwrap();
        std::fs::write(root.path().join("src/nested/app.ts"), "").unwrap();
        for prefix in ["file", "exists"] {
            let check = |pattern: &str| {
                SlicePredicate::parse(&format!("{prefix}:{pattern}"))
                    .unwrap()
                    .evaluate(root.path())
            };
            assert!(check("src/**/*.ts"));
            assert!(!check("src/*.ts"));
            assert!(!check("../**/*.ts"));
        }
    }

    #[test]
    fn test_pattern_matches_glob() {
        // Prefix glob
        assert!(pattern_matches("*.rs", "main.rs"));
        assert!(pattern_matches("*.rs", "lib.rs"));
        assert!(!pattern_matches("*.rs", "package.json"));

        // Suffix glob
        assert!(pattern_matches("Cargo*", "Cargo.toml"));
        assert!(pattern_matches("Cargo*", "Cargo.lock"));
        assert!(!pattern_matches("Cargo*", "package.json"));

        // Double star glob
        assert!(pattern_matches("**/*.rs", "src/main.rs"));
        assert!(pattern_matches("src/**", "src/lib.rs"));

        // Path-scoped globs distinguish direct children from descendants.
        assert!(pattern_matches("ui/*.tsx", "ui/button.tsx"));
        assert!(!pattern_matches("ui/*.tsx", "ui/components/button.tsx"));
        assert!(pattern_matches("ui/**/*.tsx", "ui/components/button.tsx"));
        assert!(pattern_matches("*.tsx", "ui/components/button.tsx"));

        // Exact match
        assert!(pattern_matches("Cargo.toml", "Cargo.toml"));
        assert!(!pattern_matches("Cargo.toml", "cargo.toml"));
    }
}
