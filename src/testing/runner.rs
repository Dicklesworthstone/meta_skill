//! Test runner for skill tests.
//!
//! Executes test definitions and collects results.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::definition::TestDefinition;
use super::steps::StepExecutor;
use crate::app::AppContext;
use crate::core::resolution::resolve_skill_reference;
use crate::error::{MsError, Result};

/// Options for controlling test execution.
#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    /// Show verbose output during test execution.
    pub verbose: bool,

    /// Stop on first failure.
    pub fail_fast: bool,

    /// Run only this specific test by name.
    pub test_name: Option<String>,

    /// Only run tests with these tags.
    pub include_tags: Vec<String>,

    /// Skip tests with these tags.
    pub exclude_tags: Vec<String>,

    /// Override the shared setup/main timeout. Cleanup has a separate grace
    /// period capped at this duration or five seconds, whichever is shorter.
    pub timeout_override: Option<Duration>,
}

/// Status of a test execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    /// Test passed successfully.
    Passed,
    /// Test failed.
    Failed,
    /// Test was skipped.
    Skipped,
    /// Test timed out.
    Timeout,
}

/// Result of running a single test.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestResult {
    /// Test name.
    pub name: String,

    /// Test status.
    pub status: TestStatus,

    /// Duration in milliseconds.
    pub duration_ms: u64,

    /// Failure messages (if any).
    #[serde(default)]
    pub failures: Vec<String>,
}

/// Report for all tests run against a skill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillTestReport {
    /// Skill ID.
    pub skill_id: String,

    /// Number of tests executed.
    pub tests_run: usize,

    /// Number of tests passed.
    pub passed: usize,

    /// Number of tests failed.
    pub failed: usize,

    /// Number of tests skipped.
    pub skipped: usize,

    /// Total duration in milliseconds.
    pub duration_ms: u64,

    /// Individual test results.
    pub results: Vec<TestResult>,
}

impl SkillTestReport {
    /// Returns true if all tests passed.
    #[must_use]
    pub const fn success(&self) -> bool {
        self.failed == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_serialization() {
        let json = serde_json::to_string(&TestStatus::Passed).unwrap();
        assert_eq!(json, "\"passed\"");
        let json = serde_json::to_string(&TestStatus::Failed).unwrap();
        assert_eq!(json, "\"failed\"");
        let json = serde_json::to_string(&TestStatus::Skipped).unwrap();
        assert_eq!(json, "\"skipped\"");
        let json = serde_json::to_string(&TestStatus::Timeout).unwrap();
        assert_eq!(json, "\"timeout\"");
    }

    #[test]
    fn test_status_deserialization() {
        let s: TestStatus = serde_json::from_str("\"passed\"").unwrap();
        assert_eq!(s, TestStatus::Passed);
        let s: TestStatus = serde_json::from_str("\"failed\"").unwrap();
        assert_eq!(s, TestStatus::Failed);
    }

    #[test]
    fn test_report_success_all_passed() {
        let report = SkillTestReport {
            skill_id: "test-skill".to_string(),
            tests_run: 3,
            passed: 3,
            failed: 0,
            skipped: 0,
            duration_ms: 100,
            results: vec![],
        };
        assert!(report.success());
    }

    #[test]
    fn test_report_success_with_failures() {
        let report = SkillTestReport {
            skill_id: "test-skill".to_string(),
            tests_run: 3,
            passed: 2,
            failed: 1,
            skipped: 0,
            duration_ms: 200,
            results: vec![],
        };
        assert!(!report.success());
    }

    #[test]
    fn test_report_success_with_skipped_only() {
        let report = SkillTestReport {
            skill_id: "test-skill".to_string(),
            tests_run: 2,
            passed: 0,
            failed: 0,
            skipped: 2,
            duration_ms: 0,
            results: vec![],
        };
        assert!(report.success());
    }

    #[test]
    fn test_result_serialization_roundtrip() {
        let result = TestResult {
            name: "my test".to_string(),
            status: TestStatus::Failed,
            duration_ms: 42,
            failures: vec!["exit_code mismatch".to_string()],
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: TestResult = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "my test");
        assert_eq!(parsed.status, TestStatus::Failed);
        assert_eq!(parsed.duration_ms, 42);
        assert_eq!(parsed.failures.len(), 1);
    }

    #[test]
    fn test_options_default() {
        let opts = TestOptions::default();
        assert!(!opts.verbose);
        assert!(!opts.fail_fast);
        assert!(opts.test_name.is_none());
        assert!(opts.include_tags.is_empty());
        assert!(opts.exclude_tags.is_empty());
        assert!(opts.timeout_override.is_none());
    }

    #[test]
    fn test_report_serialization() {
        let report = SkillTestReport {
            skill_id: "my-skill".to_string(),
            tests_run: 1,
            passed: 1,
            failed: 0,
            skipped: 0,
            duration_ms: 50,
            results: vec![TestResult {
                name: "basic".to_string(),
                status: TestStatus::Passed,
                duration_ms: 50,
                failures: vec![],
            }],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"skill_id\":\"my-skill\""));
        assert!(json.contains("\"passed\":1"));
    }

    fn context(root: &std::path::Path) -> AppContext {
        use std::sync::Arc;

        let mut config = crate::config::Config::default();
        // These tests use built-in steps and must not depend on the machine's
        // configured DCG executable or change any process-wide environment.
        config.safety.dcg_bin = root.join("missing-dcg");
        AppContext {
            ms_root: root.to_path_buf(),
            config_path: root.join("config.toml"),
            config,
            db: Arc::new(crate::storage::Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(crate::search::SearchIndex::open_in_memory().unwrap()),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: true,
            output_format: crate::cli::output::OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: false,
        }
    }

    #[test]
    fn final_sleep_times_out_and_cleanup_still_runs() {
        let directory = tempfile::tempdir().unwrap();
        let ctx = context(directory.path());
        let cleanup = directory.path().join("cleanup.txt");
        let test: TestDefinition = serde_yaml::from_str(&format!(
            "name: final sleep\ntimeout: 80ms\nsteps:\n  - sleep: {{duration: 5s}}\ncleanup:\n  - write_file:\n      path: {}\n      content: cleaned up\n",
            serde_json::to_string(&cleanup).unwrap(),
        ))
        .unwrap();
        let start = Instant::now();
        let report = SkillTestRunner::new(&ctx, TestOptions::default())
            .run_test("test-skill", &test)
            .unwrap();
        assert_eq!(report.status, TestStatus::Timeout, "{report:?}");
        assert_eq!(std::fs::read_to_string(cleanup).unwrap(), "cleaned up");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn setup_nested_steps_obey_the_override_and_skip_main_after_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let ctx = context(directory.path());
        let after_setup = directory.path().join("after-setup.txt");
        let main = directory.path().join("main.txt");
        let cleanup = directory.path().join("cleanup.txt");
        let test: TestDefinition = serde_yaml::from_str(&format!(
            "name: setup deadline\ntimeout: 5s\nsetup:\n  - if:\n      condition: {{}}\n      then:\n        - sleep: {{duration: 5s}}\n        - write_file:\n            path: {}\n            content: too late\nsteps:\n  - write_file:\n      path: {}\n      content: must not run\ncleanup:\n  - write_file:\n      path: {}\n      content: cleaned up\n",
            serde_json::to_string(&after_setup).unwrap(),
            serde_json::to_string(&main).unwrap(),
            serde_json::to_string(&cleanup).unwrap(),
        ))
        .unwrap();
        let options = TestOptions {
            timeout_override: Some(Duration::from_millis(80)),
            ..TestOptions::default()
        };
        let start = Instant::now();
        let report = SkillTestRunner::new(&ctx, options)
            .run_test("test-skill", &test)
            .unwrap();
        assert_eq!(report.status, TestStatus::Timeout, "{report:?}");
        assert!(
            report
                .failures
                .iter()
                .any(|failure| failure.starts_with("Setup failed:"))
        );
        assert!(!after_setup.exists());
        assert!(!main.exists());
        assert_eq!(std::fs::read_to_string(cleanup).unwrap(), "cleaned up");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn cleanup_has_one_bounded_grace_period_and_cannot_turn_failure_into_success() {
        let directory = tempfile::tempdir().unwrap();
        let ctx = context(directory.path());
        let late = directory.path().join("late-cleanup.txt");
        let test: TestDefinition = serde_yaml::from_str(&format!(
            "name: cleanup deadline\ntimeout: 80ms\nsteps:\n  - set: {{name: started, value: yes}}\ncleanup:\n  - sleep: {{duration: 5s}}\n  - write_file:\n      path: {}\n      content: must not run\n",
            serde_json::to_string(&late).unwrap(),
        ))
        .unwrap();
        let start = Instant::now();
        let report = SkillTestRunner::new(&ctx, TestOptions::default())
            .run_test("test-skill", &test)
            .unwrap();
        assert_eq!(report.status, TestStatus::Timeout, "{report:?}");
        assert!(
            report
                .failures
                .iter()
                .any(|failure| failure.starts_with("Cleanup failed:"))
        );
        assert!(!late.exists());
        assert!(start.elapsed() < Duration::from_secs(3));

        let test: TestDefinition = serde_yaml::from_str(
            "name: failed cleanup\nsteps:\n  - set: {name: started, value: yes}\ncleanup:\n  - assert: {stdout_contains: never printed}\n",
        )
        .unwrap();
        let report = SkillTestRunner::new(&ctx, TestOptions::default())
            .run_test("test-skill", &test)
            .unwrap();
        assert_eq!(report.status, TestStatus::Failed, "{report:?}");
        assert!(report.failures[0].starts_with("Cleanup failed:"));
    }

    #[test]
    fn invalid_test_timeouts_are_rejected_without_running_steps() {
        let directory = tempfile::tempdir().unwrap();
        let ctx = context(directory.path());
        let test: TestDefinition = serde_yaml::from_str(
            "name: invalid timeout\nsteps:\n  - set: {name: started, value: yes}\n",
        )
        .unwrap();
        for timeout in [Duration::ZERO, Duration::MAX] {
            let options = TestOptions {
                timeout_override: Some(timeout),
                ..TestOptions::default()
            };
            let error = SkillTestRunner::new(&ctx, options)
                .run_test("test-skill", &test)
                .unwrap_err();
            assert!(matches!(error, MsError::ValidationFailed(_)), "{error}");
        }
    }
}

/// Runner for skill tests.
pub struct SkillTestRunner<'a> {
    ctx: &'a AppContext,
    options: TestOptions,
}

impl<'a> SkillTestRunner<'a> {
    /// Create a new test runner.
    #[must_use]
    pub const fn new(ctx: &'a AppContext, options: TestOptions) -> Self {
        Self { ctx, options }
    }

    /// Run tests for all skills.
    pub fn run_all(&self) -> Result<Vec<SkillTestReport>> {
        let skills = self.discover_skills_with_tests()?;
        let mut reports = Vec::new();

        for skill_id in skills {
            let report = self.run_for_skill(&skill_id)?;
            let failed = report.failed > 0;
            reports.push(report);

            if self.options.fail_fast && failed {
                break;
            }
        }

        Ok(reports)
    }

    /// Run tests for a specific skill.
    pub fn run_for_skill(&self, skill_ref: &str) -> Result<SkillTestReport> {
        let start = Instant::now();
        let resolved = resolve_skill_reference(&self.ctx.db, skill_ref)?
            .ok_or_else(|| MsError::SkillNotFound(skill_ref.to_string()))?;
        let skill_id = resolved.skill.id.as_str();
        let tests = self.discover_tests(skill_id)?;

        let mut results = Vec::new();
        let mut passed = 0;
        let mut failed = 0;
        let mut skipped = 0;

        for test in tests {
            // Filter by test name if specified
            if let Some(ref name) = self.options.test_name {
                if test.name != *name {
                    continue;
                }
            }

            // Filter by tags
            if !self.should_run_test(&test) {
                skipped += 1;
                results.push(TestResult {
                    name: test.name.clone(),
                    status: TestStatus::Skipped,
                    duration_ms: 0,
                    failures: vec!["Skipped by tag filter".to_string()],
                });
                continue;
            }

            // Check skip conditions
            if let Some(reason) = test.should_skip() {
                skipped += 1;
                results.push(TestResult {
                    name: test.name.clone(),
                    status: TestStatus::Skipped,
                    duration_ms: 0,
                    failures: vec![format!("Skipped by skip_if condition: {reason}")],
                });
                continue;
            }

            // Check requirements
            if let Err(missing) = test.check_requirements() {
                skipped += 1;
                results.push(TestResult {
                    name: test.name.clone(),
                    status: TestStatus::Skipped,
                    duration_ms: 0,
                    failures: vec![format!("Missing requirement: {missing}")],
                });
                continue;
            }

            // Run the test
            let result = self.run_test(skill_id, &test)?;

            match result.status {
                TestStatus::Passed => passed += 1,
                TestStatus::Failed | TestStatus::Timeout => failed += 1,
                TestStatus::Skipped => skipped += 1,
            }

            let test_failed =
                result.status == TestStatus::Failed || result.status == TestStatus::Timeout;
            results.push(result);

            if self.options.fail_fast && test_failed {
                break;
            }
        }

        let duration = start.elapsed();

        Ok(SkillTestReport {
            skill_id: skill_id.to_string(),
            tests_run: results.len(),
            passed,
            failed,
            skipped,
            duration_ms: duration.as_millis() as u64,
            results,
        })
    }

    /// Discover all skills that have tests.
    fn discover_skills_with_tests(&self) -> Result<Vec<String>> {
        let mut skills = Vec::new();

        // Look in the skills archive for directories with tests/
        let archive_root = self.ctx.git.root();
        let skills_dir = archive_root.join("skills");

        if skills_dir.exists() {
            self.scan_for_tests(&skills_dir, &mut skills)?;
        }

        Ok(skills)
    }

    fn scan_for_tests(&self, dir: &PathBuf, skills: &mut Vec<String>) -> Result<()> {
        if !dir.is_dir() {
            return Ok(());
        }

        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                // Check if this directory has a tests/ subdirectory
                let tests_dir = path.join("tests");
                if tests_dir.exists() && tests_dir.is_dir() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        skills.push(name.to_string());
                    }
                }
                // Recurse into nested directories (skip tests/ itself)
                if path.file_name().and_then(|n| n.to_str()) != Some("tests") {
                    self.scan_for_tests(&path, skills)?;
                }
            }
        }

        Ok(())
    }

    /// Discover tests for a skill.
    fn discover_tests(&self, skill_id: &str) -> Result<Vec<TestDefinition>> {
        let skill_path = self
            .ctx
            .git
            .skill_path(skill_id)
            .ok_or_else(|| MsError::SkillNotFound(format!("Skill not found: {skill_id}")))?;

        let tests_dir = skill_path.join("tests");
        if !tests_dir.exists() {
            return Ok(Vec::new());
        }

        let mut tests = Vec::new();

        for entry in std::fs::read_dir(&tests_dir)? {
            let entry = entry?;
            let path = entry.path();

            if path
                .extension()
                .is_some_and(|ext| ext == "yaml" || ext == "yml")
            {
                let test = TestDefinition::from_file(&path)?;
                tests.push(test);
            }
        }

        Ok(tests)
    }

    /// Check if a test should be run based on tag filters.
    fn should_run_test(&self, test: &TestDefinition) -> bool {
        // If include tags specified, test must have at least one
        if !self.options.include_tags.is_empty() {
            let has_include = self.options.include_tags.iter().any(|t| test.has_tag(t));
            if !has_include {
                return false;
            }
        }

        // If exclude tags specified, test must not have any
        if !self.options.exclude_tags.is_empty() {
            let has_exclude = self.options.exclude_tags.iter().any(|t| test.has_tag(t));
            if has_exclude {
                return false;
            }
        }

        true
    }

    /// Run a single test.
    fn run_test(&self, skill_id: &str, test: &TestDefinition) -> Result<TestResult> {
        test.validate()?;
        let start = Instant::now();
        let timeout = self
            .options
            .timeout_override
            .or(test.timeout)
            .unwrap_or(Duration::from_secs(60));
        if timeout.is_zero() {
            return Err(MsError::ValidationFailed(
                "test timeout must be greater than zero".into(),
            ));
        }
        let deadline = start.checked_add(timeout).ok_or_else(|| {
            MsError::ValidationFailed("test timeout exceeds the supported clock range".into())
        })?;

        if self.options.verbose {
            eprintln!("[TEST] Running: {}", test.name);
        }

        // `run:` steps go to a shell. The gate fails closed, so with no dcg a step is refused
        // and the test fails with the reason.
        let gate = match crate::security::SafetyGate::from_context_until(self.ctx, Some(deadline)) {
            Ok(gate) => gate,
            Err(error) => {
                // No test work has started, so no cleanup is needed. Keep a
                // timed-out probe in the report instead of aborting the suite.
                return Ok(TestResult {
                    name: test.name.clone(),
                    status: if matches!(error, MsError::Timeout(_)) {
                        TestStatus::Timeout
                    } else {
                        TestStatus::Failed
                    },
                    duration_ms: start.elapsed().as_millis() as u64,
                    failures: vec![format!("Safety initialization failed: {error}")],
                });
            }
        };
        let mut executor = StepExecutor::new(self.ctx, self.options.verbose)
            .with_skill_id(skill_id.to_string())
            .with_safety(gate)
            .with_deadline(deadline);
        let mut failures = Vec::new();
        let mut timed_out = false;

        // Run setup steps
        if let Some(ref setup) = test.setup {
            for step in setup {
                if let Err(e) = executor.execute(step) {
                    timed_out |= matches!(e, MsError::Timeout(_));
                    failures.push(format!("Setup failed: {e}"));
                    if timed_out {
                        break;
                    }
                }
            }
        }

        // Run test steps (if setup succeeded)
        if failures.is_empty() {
            for step in &test.steps {
                if let Err(e) = executor.execute(step) {
                    timed_out |= matches!(e, MsError::Timeout(_));
                    failures.push(e.to_string());
                    if timed_out || self.options.fail_fast {
                        break;
                    }
                }
            }
        }

        // Cleanup still runs after a setup/main failure or timeout, but cannot
        // keep the test alive indefinitely. All cleanup steps share one grace
        // period; they do not each receive a fresh command timeout.
        if let Some(ref cleanup) = test.cleanup {
            let cleanup_budget = timeout.min(Duration::from_secs(5));
            executor.set_deadline(Instant::now() + cleanup_budget);
            for step in cleanup {
                if let Err(e) = executor.execute(step) {
                    let cleanup_timed_out = matches!(e, MsError::Timeout(_));
                    timed_out |= cleanup_timed_out;
                    if self.options.verbose {
                        eprintln!("[CLEANUP] Warning: {e}");
                    }
                    failures.push(format!("Cleanup failed: {e}"));
                    if cleanup_timed_out {
                        break;
                    }
                }
            }
        }

        let duration = start.elapsed();
        if self.options.verbose {
            let tctx = executor.test_context();
            eprintln!(
                "[TEST] Completed {}: tokens_used={}, vars={}, last_exit={:?}",
                test.name,
                tctx.tokens_used,
                tctx.variables.len(),
                tctx.last_exit_code
            );
        }
        let status = if timed_out {
            TestStatus::Timeout
        } else if failures.is_empty() {
            TestStatus::Passed
        } else {
            TestStatus::Failed
        };

        Ok(TestResult {
            name: test.name.clone(),
            status,
            duration_ms: duration.as_millis() as u64,
            failures,
        })
    }
}
