//! Test file specifications and parsing

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{MsError, Result};

/// A complete test definition (YAML spec)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestDefinition {
    /// Test name (required)
    pub name: String,

    /// What this test validates
    #[serde(default)]
    pub description: Option<String>,

    /// Skill ID to test (required)
    #[serde(default)]
    pub skill: Option<String>,

    /// Setup steps (run before test)
    #[serde(default)]
    pub setup: Option<Vec<TestStep>>,

    /// Main test steps (required)
    #[serde(default)]
    pub steps: Vec<TestStep>,

    /// Cleanup steps (run after test, even on failure)
    #[serde(default)]
    pub cleanup: Option<Vec<TestStep>>,

    /// Test timeout
    #[serde(default)]
    #[serde(with = "humantime_serde")]
    pub timeout: Option<Duration>,

    /// Tags for filtering
    #[serde(default)]
    pub tags: Vec<String>,

    /// Conditions to skip the test
    #[serde(default)]
    pub skip_if: Option<Vec<SkipCondition>>,

    /// System requirements
    #[serde(default)]
    pub requires: Option<Vec<Requirement>>,
}

/// Alias for backward compatibility
pub type TestSpec = TestDefinition;

/// A single test step
///
/// Uses untagged serde representation to support YAML format like:
/// ```yaml
/// - load_skill:
///     level: standard
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum TestStep {
    /// Load a skill
    LoadSkill { load_skill: LoadSkillStep },

    /// Search the real skill catalog and record the target's retrieval rank.
    Search { search: SearchStep },

    /// Run a shell command
    Run { run: RunStep },

    /// Assert conditions
    Assert { assert: AssertStep },

    /// Write a file
    WriteFile { write_file: WriteFileStep },

    /// Create a directory
    Mkdir { mkdir: MkdirStep },

    /// Remove a file or directory
    Remove { remove: RemoveStep },

    /// Copy a file
    Copy { copy: CopyStep },

    /// Sleep for a duration
    Sleep { sleep: SleepStep },

    /// Set a variable
    Set { set: SetStep },

    /// Conditional execution
    If {
        #[serde(rename = "if")]
        if_step: IfStep,
    },
}

/// Load a skill step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadSkillStep {
    /// Disclosure level
    #[serde(default = "default_level")]
    pub level: String,

    /// Token budget
    pub budget: Option<usize>,

    /// Project context. Optional `cwd` selects the directory used to evaluate
    /// conditional skill content; relative paths use the test process directory.
    #[serde(default)]
    pub context: HashMap<String, serde_json::Value>,
}

fn default_level() -> String {
    "standard".to_string()
}

/// Search with the same ranking, aliases, filters, and context as `ms search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchStep {
    pub query: String,
    /// Target ID or alias; defaults to the skill whose tests are running.
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default = "default_search_type")]
    pub search_type: String,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub layer: Option<String>,
    #[serde(default)]
    pub min_quality: Option<f32>,
    #[serde(default)]
    pub include_deprecated: bool,
    /// Project directory for context ranking; supports test variables.
    #[serde(default)]
    pub cwd: Option<String>,
}

fn default_search_type() -> String {
    "hybrid".into()
}

const fn default_search_limit() -> usize {
    20
}

impl SearchStep {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.query.trim().is_empty() {
            return Err(MsError::ValidationFailed(
                "search.query must not be empty".into(),
            ));
        }
        if self.limit == 0 {
            return Err(MsError::ValidationFailed(
                "search.limit must be greater than zero".into(),
            ));
        }
        if !matches!(self.search_type.as_str(), "hybrid" | "bm25" | "semantic") {
            return Err(MsError::ValidationFailed(format!(
                "invalid search.search_type '{}'; expected hybrid, bm25, or semantic",
                self.search_type
            )));
        }
        if self
            .target
            .as_ref()
            .is_some_and(|target| target.trim().is_empty())
        {
            return Err(MsError::ValidationFailed(
                "search.target must not be empty".into(),
            ));
        }
        if self.cwd.as_ref().is_some_and(|cwd| cwd.trim().is_empty()) {
            return Err(MsError::ValidationFailed(
                "search.cwd must not be empty".into(),
            ));
        }
        if self
            .min_quality
            .is_some_and(|quality| !quality.is_finite() || !(0.0..=1.0).contains(&quality))
        {
            return Err(MsError::ValidationFailed(
                "search.min_quality must be between 0 and 1".into(),
            ));
        }
        Ok(())
    }
}

/// Run a command step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunStep {
    /// Command to run
    pub cmd: String,

    /// Working directory
    pub cwd: Option<String>,

    /// Environment variables
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Stdin input
    pub stdin: Option<String>,

    /// Command timeout
    #[serde(default)]
    #[serde(with = "humantime_serde")]
    pub timeout: Option<Duration>,
}

/// Assert conditions step
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertStep {
    /// Expected exit code (from previous run)
    pub exit_code: Option<i32>,

    /// stdout should contain this text
    pub stdout_contains: Option<String>,

    /// stdout should not contain this text
    pub stdout_not_contains: Option<String>,

    /// stderr should be empty
    pub stderr_empty: Option<bool>,

    /// File should exist
    pub file_exists: Option<String>,

    /// File should contain text
    pub file_contains: Option<FileContains>,

    /// Skill should be loaded
    pub skill_loaded: Option<bool>,

    /// Disclosed text (including prerequisites and captured companions) must contain this text.
    pub content_contains: Option<String>,

    /// Disclosed text must not contain this text. Requires a successful load.
    pub content_not_contains: Option<String>,

    /// Section headings or their slugs that should be present in the disclosed bodies
    pub sections_present: Option<Vec<String>>,

    /// Tokens used should be less than
    pub tokens_used_lt: Option<usize>,

    /// Retrieval rank should be at most
    pub retrieval_rank_le: Option<usize>,
}

impl AssertStep {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.exit_code.is_none()
            && self.stdout_contains.is_none()
            && self.stdout_not_contains.is_none()
            && self.stderr_empty.is_none()
            && self.file_exists.is_none()
            && self.file_contains.is_none()
            && self.skill_loaded.is_none()
            && self.content_contains.is_none()
            && self.content_not_contains.is_none()
            && self.sections_present.is_none()
            && self.tokens_used_lt.is_none()
            && self.retrieval_rank_le.is_none()
        {
            return Err(MsError::ValidationFailed(
                "assert must include at least one check".into(),
            ));
        }
        if self.retrieval_rank_le == Some(0) {
            return Err(MsError::ValidationFailed(
                "retrieval_rank_le must be at least 1".into(),
            ));
        }
        Ok(())
    }
}

/// File contains assertion
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContains {
    pub path: String,
    pub text: String,
}

/// Type alias for backward compatibility with steps.rs
pub type Assertions = AssertStep;

/// Condition for if-step evaluation (struct-based for combining multiple checks)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Condition {
    /// Platform check (e.g., "linux", "macos", "windows")
    pub platform: Option<String>,
    /// Environment variable must exist
    pub env_exists: Option<String>,
    /// Environment variables must equal specific values
    #[serde(default)]
    pub env_equals: Option<std::collections::HashMap<String, String>>,
}

/// Write a file step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteFileStep {
    pub path: String,
    pub content: String,
}

/// Create directory step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MkdirStep {
    pub path: String,
    #[serde(default)]
    pub parents: bool,
}

/// Remove file/directory step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveStep {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

/// Copy file step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopyStep {
    pub from: String,
    pub to: String,
}

/// Sleep step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SleepStep {
    #[serde(with = "humantime_serde")]
    pub duration: Duration,
}

/// Set variable step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetStep {
    pub name: String,
    pub value: String,
}

/// Conditional execution step
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IfStep {
    pub condition: Condition,
    #[serde(rename = "then")]
    pub then_steps: Vec<TestStep>,
    #[serde(rename = "else", default)]
    pub else_steps: Option<Vec<TestStep>>,
}

/// Conditions for skipping tests
///
/// Authored in YAML as a single-key map, e.g. `platform: windows` or
/// `command_missing: foo`. Modelled as an `untagged` enum with struct variants
/// whose field name is the YAML key: serde_yaml 0.9 deserialises externally
/// tagged enums only from the `!tag value` form, so the map form requires this
/// representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SkipCondition {
    /// Skip on specific platform
    Platform { platform: String },
    /// Skip if command not found
    CommandMissing { command_missing: String },
    /// Skip if file doesn't exist
    FileMissing { file_missing: String },
    /// Skip if environment variable not set
    EnvMissing { env_missing: String },
}

/// System requirements
///
/// Authored in YAML as a single-key map, e.g. `command: git` or `env: HOME`.
/// See [`SkipCondition`] for why this is an `untagged` struct-variant enum.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Requirement {
    /// Requires a command to be available
    Command { command: String },
    /// Requires a file to exist
    File { file: String },
    /// Requires an environment variable
    Env { env: String },
    /// Requires a specific platform
    Platform { platform: String },
}

impl TestSpec {
    /// Parse a test spec from YAML
    pub fn from_yaml(content: &str) -> Result<Self> {
        let value: serde_yaml::Value = serde_yaml::from_str(content)
            .map_err(|err| MsError::ValidationFailed(format!("invalid test YAML: {err}")))?;
        if value.as_mapping().is_some_and(|document| {
            document.contains_key(serde_yaml::Value::String("type".into()))
                || document.contains_key(serde_yaml::Value::String("tests".into()))
        }) {
            return Err(MsError::ValidationFailed(
                "unsupported test document format: type/tests suites are not implemented; use non-empty steps with search, load_skill, and assert".into(),
            ));
        }
        let definition: Self = serde_yaml::from_value(value)
            .map_err(|err| MsError::ValidationFailed(format!("invalid test YAML: {err}")))?;
        definition.validate()?;
        Ok(definition)
    }

    /// Validate a finished definition, leaving programmatic construction free
    /// to assemble its steps before parsing or execution reaches this boundary.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(MsError::ValidationFailed(
                "test name must not be empty".into(),
            ));
        }
        if self.steps.is_empty() {
            return Err(MsError::ValidationFailed(format!(
                "test '{}' must contain at least one executable step",
                self.name
            )));
        }
        fn validate_steps(steps: &[TestStep]) -> Result<()> {
            for step in steps {
                match step {
                    TestStep::Search { search } => search.validate()?,
                    TestStep::Assert { assert } => assert.validate()?,
                    TestStep::If { if_step } => {
                        validate_steps(&if_step.then_steps)?;
                        if let Some(steps) = &if_step.else_steps {
                            validate_steps(steps)?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        if let Some(steps) = &self.setup {
            validate_steps(steps)?;
        }
        validate_steps(&self.steps)?;
        if let Some(steps) = &self.cleanup {
            validate_steps(steps)?;
        }
        Ok(())
    }

    /// Load a test spec from a file
    pub fn from_file(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|err| {
            MsError::Io(std::io::Error::new(
                err.kind(),
                format!("read test file {}: {err}", path.display()),
            ))
        })?;
        Self::from_yaml(&content).map_err(|error| {
            MsError::ValidationFailed(format!("invalid test file {}: {error}", path.display()))
        })
    }

    /// Check if this test should be skipped based on conditions
    #[must_use]
    pub fn should_skip(&self) -> Option<String> {
        let conditions = self.skip_if.as_ref()?;
        for condition in conditions {
            match condition {
                SkipCondition::Platform { platform: p } => {
                    let current = std::env::consts::OS;
                    if current == p {
                        return Some(format!("skip on platform: {p}"));
                    }
                }
                SkipCondition::CommandMissing {
                    command_missing: cmd,
                } => {
                    if which::which(cmd).is_err() {
                        return Some(format!("command not found: {cmd}"));
                    }
                }
                SkipCondition::FileMissing { file_missing: f } => {
                    if !std::path::Path::new(f).exists() {
                        return Some(format!("file missing: {f}"));
                    }
                }
                SkipCondition::EnvMissing { env_missing: var } => {
                    if std::env::var(var).is_err() {
                        return Some(format!("env var missing: {var}"));
                    }
                }
            }
        }
        None
    }

    /// Check if requirements are met
    pub fn check_requirements(&self) -> Result<()> {
        let requirements = match &self.requires {
            Some(r) => r,
            None => return Ok(()),
        };
        for req in requirements {
            match req {
                Requirement::Command { command: cmd } => {
                    if which::which(cmd).is_err() {
                        return Err(MsError::ValidationFailed(format!(
                            "required command not found: {cmd}"
                        )));
                    }
                }
                Requirement::File { file: path } => {
                    if !std::path::Path::new(path).exists() {
                        return Err(MsError::ValidationFailed(format!(
                            "required file not found: {path}"
                        )));
                    }
                }
                Requirement::Env { env: var } => {
                    if std::env::var(var).is_err() {
                        return Err(MsError::ValidationFailed(format!(
                            "required env var not set: {var}"
                        )));
                    }
                }
                Requirement::Platform { platform } => {
                    let current = std::env::consts::OS;
                    if current != platform {
                        return Err(MsError::ValidationFailed(format!(
                            "requires platform {platform}, got {current}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Check if test has a specific tag
    #[must_use]
    pub fn has_tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TEST: &str = r#"
name: "Basic load test"
description: "Test that skill loads correctly"
skill: rust-error-handling
timeout: 30s
tags: [smoke, load]

setup:
  - mkdir:
      path: "/tmp/test-workspace"
      parents: true

steps:
  - load_skill:
      level: standard
  - run:
      cmd: "echo hello"
  - assert:
      exit_code: 0
      stdout_contains: "hello"

cleanup:
  - remove:
      path: "/tmp/test-workspace"
      recursive: true
"#;

    #[test]
    fn parse_test_spec() {
        let spec = TestSpec::from_yaml(SAMPLE_TEST).unwrap();
        assert_eq!(spec.name, "Basic load test");
        assert_eq!(spec.skill, Some("rust-error-handling".to_string()));
        assert_eq!(spec.timeout, Some(Duration::from_secs(30)));
        assert!(spec.has_tag("smoke"));
        assert!(spec.has_tag("load"));
        assert!(!spec.has_tag("integration"));
        assert_eq!(spec.setup.as_ref().map(|s| s.len()), Some(1));
        assert_eq!(spec.steps.len(), 3);
        assert_eq!(spec.cleanup.as_ref().map(|c| c.len()), Some(1));
    }

    #[test]
    fn parse_load_skill_step() {
        let yaml = r#"
name: test
skill: test-skill
steps:
  - load_skill:
      level: comprehensive
      budget: 2000
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::LoadSkill { load_skill } => {
                assert_eq!(load_skill.level, "comprehensive");
                assert_eq!(load_skill.budget, Some(2000));
            }
            _ => panic!("expected LoadSkill step"),
        }
    }

    #[test]
    fn search_steps_parse_with_defaults_and_nested_filters() {
        let definition = TestDefinition::from_yaml(
            r#"
name: retrieval
steps:
  - search: {query: error handling}
  - if:
      condition: {}
      then:
        - search:
            query: "${query}"
            target: related-skill
            search_type: bm25
            limit: 7
            tags: [rust, cli]
            layer: project
            min_quality: 0.5
            include_deprecated: true
            cwd: "${project}"
        - assert: {retrieval_rank_le: 3}
"#,
        )
        .unwrap();
        let TestStep::Search { search } = &definition.steps[0] else {
            panic!("expected search step");
        };
        assert_eq!(search.search_type, "hybrid");
        assert_eq!(search.limit, 20);
        assert!(search.target.is_none());
        let TestStep::If { if_step } = &definition.steps[1] else {
            panic!("expected conditional search");
        };
        let TestStep::Search { search } = &if_step.then_steps[0] else {
            panic!("expected nested search step");
        };
        assert_eq!(search.target.as_deref(), Some("related-skill"));
        assert_eq!(search.limit, 7);
        assert_eq!(search.tags, ["rust", "cli"]);
        assert_eq!(search.cwd.as_deref(), Some("${project}"));
    }

    #[test]
    fn unsupported_suites_and_empty_or_misspelled_checks_cannot_pass() {
        for kind in ["retrieval", "packing"] {
            let yaml = format!("name: unsupported\ntype: {kind}\ntests: [{{query: errors}}]\n");
            let error = TestDefinition::from_yaml(&yaml).unwrap_err().to_string();
            assert!(error.contains("type/tests"), "{error}");
            assert!(error.contains("steps"), "{error}");
        }
        for yaml in [
            "name: empty\n",
            "name: empty\nsteps: []\n",
            "name: ' '\nsteps: [{assert: {skill_loaded: false}}]\n",
            "name: typo\nsteps: [{assert: {retrival_rank_le: 2}}]\n",
            "name: empty-assert\nsteps: [{assert: {}}]\n",
            "name: invalid-rank\nsteps: [{assert: {retrieval_rank_le: 0}}]\n",
            "name: invalid-query\nsteps: [{search: {query: ' '}}]\n",
            "name: invalid-limit\nsteps: [{search: {query: error, limit: 0}}]\n",
            "name: invalid-mode\nsteps: [{search: {query: error, search_type: typo}}]\n",
            "name: invalid-quality\nsteps: [{search: {query: error, min_quality: .nan}}]\n",
            "name: invalid-search-key\nsteps: [{search: {query: error, limti: 2}}]\n",
            "name: ambiguous-step\nsteps: [{search: {query: error}, assert: {retrieval_rank_le: 1}}]\n",
            "name: invalid-step-key\nstpes: [{search: {query: error}}]\n",
        ] {
            assert!(TestDefinition::from_yaml(yaml).is_err(), "{yaml}");
        }
    }

    #[test]
    fn only_finished_definitions_require_executable_steps() {
        let mut definition: TestDefinition = serde_yaml::from_str("name: incremental\n").unwrap();
        assert!(definition.steps.is_empty());
        assert!(definition.validate().is_err());
        definition.steps.push(TestStep::Assert {
            assert: AssertStep {
                skill_loaded: Some(false),
                ..Default::default()
            },
        });
        definition.validate().unwrap();
        let encoded = serde_yaml::to_string(&definition).unwrap();
        assert_eq!(TestDefinition::from_yaml(&encoded).unwrap().steps.len(), 1);
    }

    #[test]
    fn parse_run_step() {
        let yaml = r#"
name: test
skill: test-skill
steps:
  - run:
      cmd: "cargo build"
      cwd: "/tmp"
      env:
        RUST_BACKTRACE: "1"
      timeout: 10s
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::Run { run } => {
                assert_eq!(run.cmd, "cargo build");
                assert_eq!(run.cwd, Some("/tmp".to_string()));
                assert_eq!(run.env.get("RUST_BACKTRACE"), Some(&"1".to_string()));
                assert_eq!(run.timeout, Some(Duration::from_secs(10)));
            }
            _ => panic!("expected Run step"),
        }
    }

    #[test]
    fn parse_assert_step() {
        let yaml = r#"
name: test
skill: test-skill
steps:
  - assert:
      exit_code: 0
      stdout_contains: "success"
      file_exists: "/tmp/output.txt"
      content_contains: "required guidance"
      content_not_contains: "excluded example"
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::Assert { assert } => {
                assert_eq!(assert.exit_code, Some(0));
                assert_eq!(assert.stdout_contains, Some("success".to_string()));
                assert_eq!(assert.file_exists, Some("/tmp/output.txt".to_string()));
                assert_eq!(
                    assert.content_contains.as_deref(),
                    Some("required guidance")
                );
                assert_eq!(
                    assert.content_not_contains.as_deref(),
                    Some("excluded example")
                );
            }
            _ => panic!("expected Assert step"),
        }
    }

    #[test]
    fn parse_minimal_spec() {
        let yaml = "name: minimal\nsteps: [{assert: {skill_loaded: false}}]\n";
        let spec = TestSpec::from_yaml(yaml).unwrap();
        assert_eq!(spec.name, "minimal");
        assert!(spec.description.is_none());
        assert!(spec.skill.is_none());
        assert!(spec.setup.is_none());
        assert_eq!(spec.steps.len(), 1);
        assert!(spec.cleanup.is_none());
        assert!(spec.timeout.is_none());
        assert!(spec.tags.is_empty());
        assert!(spec.skip_if.is_none());
        assert!(spec.requires.is_none());
    }

    #[test]
    fn parse_write_file_step() {
        let yaml = r#"
name: test
steps:
  - write_file:
      path: "/tmp/out.txt"
      content: "hello world"
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::WriteFile { write_file } => {
                assert_eq!(write_file.path, "/tmp/out.txt");
                assert_eq!(write_file.content, "hello world");
            }
            _ => panic!("expected WriteFile step"),
        }
    }

    #[test]
    fn parse_set_step() {
        let yaml = r#"
name: test
steps:
  - set:
      name: MY_VAR
      value: some_value
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::Set { set } => {
                assert_eq!(set.name, "MY_VAR");
                assert_eq!(set.value, "some_value");
            }
            _ => panic!("expected Set step"),
        }
    }

    #[test]
    fn parse_copy_step() {
        let yaml = r#"
name: test
steps:
  - copy:
      from: "/tmp/a.txt"
      to: "/tmp/b.txt"
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::Copy { copy } => {
                assert_eq!(copy.from, "/tmp/a.txt");
                assert_eq!(copy.to, "/tmp/b.txt");
            }
            _ => panic!("expected Copy step"),
        }
    }

    #[test]
    fn parse_sleep_step() {
        let yaml = r#"
name: test
steps:
  - sleep:
      duration: 500ms
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::Sleep { sleep } => {
                assert_eq!(sleep.duration, Duration::from_millis(500));
            }
            _ => panic!("expected Sleep step"),
        }
    }

    #[test]
    fn parse_mkdir_step() {
        let yaml = r#"
name: test
steps:
  - mkdir:
      path: "/tmp/testdir"
      parents: true
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::Mkdir { mkdir } => {
                assert_eq!(mkdir.path, "/tmp/testdir");
                assert!(mkdir.parents);
            }
            _ => panic!("expected Mkdir step"),
        }
    }

    #[test]
    fn parse_remove_step() {
        let yaml = r#"
name: test
steps:
  - remove:
      path: "/tmp/testdir"
      recursive: true
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::Remove { remove } => {
                assert_eq!(remove.path, "/tmp/testdir");
                assert!(remove.recursive);
            }
            _ => panic!("expected Remove step"),
        }
    }

    #[test]
    fn parse_if_step() {
        let yaml = r#"
name: test
steps:
  - if:
      condition:
        platform: linux
      then:
        - set:
            name: OS
            value: linux
      else:
        - set:
            name: OS
            value: other
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::If { if_step } => {
                assert_eq!(if_step.condition.platform, Some("linux".to_string()));
                assert_eq!(if_step.then_steps.len(), 1);
                assert!(if_step.else_steps.is_some());
                assert_eq!(if_step.else_steps.as_ref().unwrap().len(), 1);
            }
            _ => panic!("expected If step"),
        }
    }

    #[test]
    fn parse_skip_conditions() {
        let yaml = r#"
name: test
steps: [{assert: {skill_loaded: false}}]
skip_if:
  - platform: windows
  - command_missing: nonexistent-cmd
  - env_missing: NONEXISTENT_VAR
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        let skip_if = spec.skip_if.as_ref().unwrap();
        assert_eq!(skip_if.len(), 3);
        assert!(
            matches!(&skip_if[0], SkipCondition::Platform { platform } if platform == "windows")
        );
        assert!(
            matches!(&skip_if[1], SkipCondition::CommandMissing { command_missing } if command_missing == "nonexistent-cmd")
        );
        assert!(
            matches!(&skip_if[2], SkipCondition::EnvMissing { env_missing } if env_missing == "NONEXISTENT_VAR")
        );
    }

    #[test]
    fn parse_requirements() {
        let yaml = r#"
name: test
steps: [{assert: {skill_loaded: false}}]
requires:
  - command: git
  - env: HOME
  - platform: linux
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        let reqs = spec.requires.as_ref().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(matches!(&reqs[0], Requirement::Command { command } if command == "git"));
        assert!(matches!(&reqs[1], Requirement::Env { env } if env == "HOME"));
        assert!(matches!(&reqs[2], Requirement::Platform { platform } if platform == "linux"));
    }

    #[test]
    fn invalid_yaml_errors() {
        let result = TestSpec::from_yaml("not: [valid: yaml: spec");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("invalid test YAML"));
    }

    #[test]
    fn has_tag_case_insensitive() {
        let yaml =
            "name: test\nsteps: [{assert: {skill_loaded: false}}]\ntags: [Smoke, Integration]\n";
        let spec = TestSpec::from_yaml(yaml).unwrap();
        assert!(spec.has_tag("smoke"));
        assert!(spec.has_tag("SMOKE"));
        assert!(spec.has_tag("Smoke"));
        assert!(spec.has_tag("integration"));
        assert!(!spec.has_tag("unit"));
    }

    #[test]
    fn should_skip_returns_none_without_conditions() {
        let yaml = "name: test\nsteps: [{assert: {skill_loaded: false}}]\n";
        let spec = TestSpec::from_yaml(yaml).unwrap();
        assert!(spec.should_skip().is_none());
    }

    #[test]
    fn should_skip_env_missing() {
        let yaml = r#"
name: test
steps: [{assert: {skill_loaded: false}}]
skip_if:
  - env_missing: MS_TEST_NONEXISTENT_VAR_12345
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        let reason = spec.should_skip();
        assert!(reason.is_some());
        assert!(reason.unwrap().contains("env var missing"));
    }

    #[test]
    fn check_requirements_passes_when_none() {
        let yaml = "name: test\nsteps: [{assert: {skill_loaded: false}}]\n";
        let spec = TestSpec::from_yaml(yaml).unwrap();
        assert!(spec.check_requirements().is_ok());
    }

    #[test]
    fn check_requirements_fails_missing_command() {
        let yaml = r#"
name: test
steps: [{assert: {skill_loaded: false}}]
requires:
  - command: nonexistent_command_xyz_99
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        let result = spec.check_requirements();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("command not found")
        );
    }

    #[test]
    fn load_skill_default_level() {
        let yaml = r#"
name: test
steps:
  - load_skill:
      budget: 500
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::LoadSkill { load_skill } => {
                assert_eq!(load_skill.level, "standard");
                assert_eq!(load_skill.budget, Some(500));
            }
            _ => panic!("expected LoadSkill step"),
        }
    }

    #[test]
    fn parse_multiple_step_types() {
        let yaml = r#"
name: multi-step
steps:
  - set:
      name: dir
      value: /tmp/test
  - mkdir:
      path: /tmp/test
  - run:
      cmd: echo done
  - assert:
      exit_code: 0
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        assert_eq!(spec.steps.len(), 4);
        assert!(matches!(&spec.steps[0], TestStep::Set { .. }));
        assert!(matches!(&spec.steps[1], TestStep::Mkdir { .. }));
        assert!(matches!(&spec.steps[2], TestStep::Run { .. }));
        assert!(matches!(&spec.steps[3], TestStep::Assert { .. }));
    }

    #[test]
    fn parse_condition_env_equals() {
        let yaml = r#"
name: test
steps:
  - if:
      condition:
        env_equals:
          CI: "true"
      then:
        - set:
            name: mode
            value: ci
"#;
        let spec = TestSpec::from_yaml(yaml).unwrap();
        match &spec.steps[0] {
            TestStep::If { if_step } => {
                let env_eq = if_step.condition.env_equals.as_ref().unwrap();
                assert_eq!(env_eq.get("CI"), Some(&"true".to_string()));
            }
            _ => panic!("expected If step"),
        }
    }
}
