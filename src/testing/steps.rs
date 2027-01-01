//! Test step execution
//!
//! Handles execution of individual test steps defined in test YAML files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::app::AppContext;
use crate::cli::commands::load::{LoadArgs, LoadResult, load_skill_in_dir};
use crate::cli::commands::search::{SearchArgs, search_ranked_skills};
use crate::core::assets::render_companion;
use crate::core::disclosure::DisclosureLevel;
use crate::core::resolution::resolve_skill_reference;
use crate::error::{MsError, Result};
use crate::security::SafetyGate;

use super::definition::{
    Assertions, Condition, CopyStep, IfStep, LoadSkillStep, MkdirStep, RemoveStep, RunStep,
    SearchStep, SetStep, SleepStep, TestStep, WriteFileStep,
};

/// Step executor that manages test context and executes steps
pub struct StepExecutor<'a> {
    ctx: &'a AppContext,
    test_ctx: TestContext,
    verbose: bool,
    safety: Option<SafetyGate>,
    skill_id: Option<String>,
    deadline: Option<Instant>,
}

impl<'a> StepExecutor<'a> {
    /// Create a new step executor
    #[must_use]
    pub fn new(ctx: &'a AppContext, verbose: bool) -> Self {
        Self {
            ctx,
            test_ctx: TestContext::default(),
            verbose,
            safety: None,
            skill_id: None,
            deadline: None,
        }
    }

    /// Set the target skill ID for loading and retrieval assertions.
    #[must_use]
    pub fn with_skill_id(mut self, skill_id: String) -> Self {
        self.skill_id = Some(skill_id);
        self
    }

    /// Enable safety gate for command execution.
    ///
    /// When enabled, all `run` steps will be validated through DCG
    /// before execution.
    #[must_use]
    pub fn with_safety(mut self, gate: SafetyGate) -> Self {
        self.safety = Some(gate);
        self
    }

    /// Share one deadline across setup, main steps, and nested conditionals.
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// The runner gives cleanup a separate, bounded grace period.
    pub(super) const fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    /// Execute a single test step
    pub fn execute(&mut self, step: &TestStep) -> Result<()> {
        check_deadline(self.deadline)?;
        match step {
            TestStep::LoadSkill { load_skill } => self.load_skill(load_skill),
            TestStep::Search { search } => self.search(search),
            TestStep::If { if_step } => {
                if self.verbose {
                    println!("[STEP] if condition");
                }
                // Keep the application context, target skill, and safety gate at
                // every nesting level. The standalone dispatcher cannot load.
                for nested in selected_steps(if_step) {
                    self.execute(nested)?;
                }
                Ok(())
            }
            _ => execute_step_until(
                step,
                &mut self.test_ctx,
                self.verbose,
                self.safety.as_ref(),
                self.deadline,
            ),
        }?;
        // Local registry and filesystem operations are synchronous. A final
        // step that finishes after the budget must never become a passing test.
        check_deadline(self.deadline)
    }

    fn load_skill(&mut self, step: &LoadSkillStep) -> Result<()> {
        self.test_ctx.clear_load();
        let skill_id = self.skill_id.as_deref().ok_or_else(|| {
            MsError::ValidationFailed("load_skill requires a target skill".to_string())
        })?;
        let args = test_load_args(step, skill_id)?;
        let working_dir = load_working_dir(step, &self.test_ctx)?;
        if self.verbose {
            println!("[STEP] load_skill id={skill_id} level={}", step.level);
        }

        // Use the same canonical resolution, conditional projection, packing,
        // prerequisite loading, and companion snapshots as `ms load`. Test
        // loads must not record usage or persist resolution-cache entries.
        let result = load_skill_in_dir(self.ctx, &args, skill_id, &working_dir)?;
        let info = loaded_skill_info(&result)?;
        self.test_ctx.tokens_used = result.total_token_count();
        self.test_ctx.loaded_skill = Some(info);
        Ok(())
    }

    fn search(&mut self, step: &SearchStep) -> Result<()> {
        // A failed query or target lookup must never inherit an earlier rank.
        self.test_ctx.clear_retrieval();
        let mut search = step.clone();
        search.query = self.test_ctx.expand(&step.query);
        search.target = step
            .target
            .as_deref()
            .or(self.skill_id.as_deref())
            .map(|target| self.test_ctx.expand(target));
        search.tags = step
            .tags
            .iter()
            .map(|tag| self.test_ctx.expand(tag))
            .collect();
        search.layer = step.layer.as_ref().map(|layer| self.test_ctx.expand(layer));
        search.cwd = step.cwd.as_ref().map(|cwd| self.test_ctx.expand(cwd));
        search.validate()?;

        let target = search.target.as_deref().ok_or_else(|| {
            MsError::ValidationFailed(
                "search requires a target skill; set target or use StepExecutor::with_skill_id"
                    .into(),
            )
        })?;
        let target = resolve_skill_reference(&self.ctx.db, target)?
            .ok_or_else(|| MsError::SkillNotFound(target.to_string()))?
            .skill
            .id;
        let cwd = search
            .cwd
            .as_ref()
            .map(|cwd| -> Result<PathBuf> {
                let path = std::env::current_dir()?.join(cwd);
                if !path.is_dir() {
                    return Err(MsError::ValidationFailed(format!(
                        "search.cwd is not a directory: {}",
                        path.display()
                    )));
                }
                Ok(path)
            })
            .transpose()?;
        let args = SearchArgs {
            query: search.query,
            limit: search.limit,
            tags: (!search.tags.is_empty()).then(|| search.tags.join(",")),
            layer: search.layer,
            min_quality: search.min_quality,
            include_deprecated: search.include_deprecated,
            search_type: search.search_type,
            snippets: false,
            explain: false,
        };
        let results = search_ranked_skills(self.ctx, &args, cwd.as_deref())?;
        self.test_ctx.retrieval_rank = results
            .iter()
            .position(|(id, _)| id == &target)
            .map(|position| position + 1);
        if self.verbose {
            eprintln!(
                "[STEP] search query={:?} target={target} rank={:?}",
                args.query, self.test_ctx.retrieval_rank
            );
        }
        self.test_ctx.last_retrieval = Some(RetrievalObservation {
            query: args.query,
            target,
            results,
        });
        Ok(())
    }

    /// Get a reference to the test context
    #[must_use]
    pub const fn test_context(&self) -> &TestContext {
        &self.test_ctx
    }
}

/// Context for test execution
#[derive(Debug, Default)]
pub struct TestContext {
    /// Variables set during test
    pub variables: HashMap<String, String>,
    /// Last command stdout
    pub last_stdout: String,
    /// Last command stderr
    pub last_stderr: String,
    /// Last command exit code
    pub last_exit_code: Option<i32>,
    /// Loaded skill info
    pub loaded_skill: Option<LoadedSkillInfo>,
    /// Tokens used in last load
    pub tokens_used: usize,
    /// Retrieval rank (if applicable)
    pub retrieval_rank: Option<usize>,
    /// Actual query and ranked catalog results from the last successful search.
    pub last_retrieval: Option<RetrievalObservation>,
}

#[derive(Debug, Clone)]
pub struct RetrievalObservation {
    pub query: String,
    pub target: String,
    pub results: Vec<(String, f32)>,
}

/// Info about a loaded skill
#[derive(Debug, Clone, Default)]
pub struct LoadedSkillInfo {
    pub skill_id: String,
    /// Section headings and their slugs in the disclosed bodies only.
    pub sections: Vec<String>,
    pub content_length: usize,
    /// Disclosed text and captured companions, in prerequisite order.
    pub content: String,
}

impl TestContext {
    fn clear_load(&mut self) {
        self.loaded_skill = None;
        self.tokens_used = 0;
        self.clear_retrieval();
    }

    fn clear_retrieval(&mut self) {
        self.retrieval_rank = None;
        self.last_retrieval = None;
    }

    /// Expand variables in a string (${var} syntax)
    #[must_use]
    pub fn expand(&self, input: &str) -> String {
        let mut result = input.to_string();
        for (name, value) in &self.variables {
            let pattern = format!("${{{name}}}");
            result = result.replace(&pattern, value);
        }
        result
    }
}

/// Execute a single test step
pub fn execute_step(
    step: &TestStep,
    ctx: &mut TestContext,
    verbose: bool,
    safety: Option<&SafetyGate>,
) -> Result<()> {
    execute_step_until(step, ctx, verbose, safety, None)
}

fn check_deadline(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        Err(MsError::Timeout("test step deadline exceeded".into()))
    } else {
        Ok(())
    }
}

fn execute_step_until(
    step: &TestStep,
    ctx: &mut TestContext,
    verbose: bool,
    safety: Option<&SafetyGate>,
    deadline: Option<Instant>,
) -> Result<()> {
    check_deadline(deadline)?;
    match step {
        TestStep::LoadSkill { .. } => {
            ctx.clear_load();
            Err(MsError::ValidationFailed(
                "load_skill requires an application context and target skill; use StepExecutor"
                    .to_string(),
            ))
        }
        TestStep::Search { .. } => {
            ctx.clear_retrieval();
            Err(MsError::ValidationFailed(
                "search requires an application context; use StepExecutor".into(),
            ))
        }
        TestStep::Run { run } => execute_run(run, ctx, verbose, safety, deadline),
        TestStep::Assert { assert } => execute_assert(assert, ctx, verbose),
        TestStep::WriteFile { write_file } => execute_write_file(write_file, ctx, verbose),
        TestStep::Mkdir { mkdir } => execute_mkdir(mkdir, ctx, verbose),
        TestStep::Remove { remove } => execute_remove(remove, ctx, verbose),
        TestStep::Copy { copy } => execute_copy(copy, ctx, verbose),
        TestStep::Sleep { sleep } => execute_sleep(sleep, verbose, deadline),
        TestStep::Set { set } => execute_set(set, ctx, verbose),
        TestStep::If { if_step } => execute_if(if_step, ctx, verbose, safety, deadline),
    }?;
    check_deadline(deadline)
}

fn test_load_args(step: &LoadSkillStep, skill_id: &str) -> Result<LoadArgs> {
    let level = DisclosureLevel::from_str_or_level(&step.level).ok_or_else(|| {
        MsError::ValidationFailed(format!(
            "invalid load_skill level '{}'; expected minimal, overview, standard, full, complete, auto, or 0-4",
            step.level
        ))
    })?;
    Ok(LoadArgs {
        skill: Some(skill_id.to_string()),
        kind: None,
        package_versions: Vec::new(),
        auto: false,
        no_track: true,
        session: None,
        threshold: None,
        max_skills: None,
        confirm: false,
        dry_run: true,
        level: Some(level.name().to_string()),
        pack: step.budget,
        mode: Default::default(),
        contract: None,
        contract_id: None,
        max_per_group: Some(2),
        full: false,
        complete: false,
        deps: Default::default(),
        experiment_id: None,
        variant_id: None,
        for_ntm: false,
    })
}

fn load_working_dir(step: &LoadSkillStep, ctx: &TestContext) -> Result<PathBuf> {
    if let Some(key) = step.context.keys().find(|key| key.as_str() != "cwd") {
        return Err(MsError::ValidationFailed(format!(
            "unsupported load_skill context key '{key}'; use cwd for the project directory"
        )));
    }
    let base = std::env::current_dir()?;
    let path = match step.context.get("cwd") {
        Some(value) => {
            let cwd = value
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    MsError::ValidationFailed(
                        "load_skill context.cwd must be a non-empty string".to_string(),
                    )
                })?;
            base.join(ctx.expand(cwd))
        }
        None => base,
    };
    if !path.is_dir() {
        return Err(MsError::ValidationFailed(format!(
            "load_skill context.cwd is not a directory: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn loaded_skill_info(result: &LoadResult) -> Result<LoadedSkillInfo> {
    let mut info = LoadedSkillInfo {
        skill_id: result.skill_id.clone(),
        ..Default::default()
    };
    append_loaded_content(result, &mut info)?;
    info.content_length = info.content.len();
    Ok(info)
}

fn append_loaded_content(result: &LoadResult, info: &mut LoadedSkillInfo) -> Result<()> {
    for dependency in &result.dependencies {
        append_loaded_content(dependency, info)?;
    }
    let disclosed = &result.disclosed;
    info.content.push_str(&format!(
        "# {}\n\n{}\n\n",
        disclosed.frontmatter.name, disclosed.frontmatter.description
    ));
    if let Some(body) = &disclosed.body {
        // Parse emitted Markdown, not the full source: a packed or conditional
        // section that was omitted must not satisfy sections_present. Reuse the
        // canonical parser so headings in fenced examples remain ordinary text.
        // A body has no frontmatter: prefix a heading for parsing so a leading
        // horizontal rule cannot be mistaken for a YAML metadata delimiter.
        let markdown = format!("# Disclosed skill\n\n{body}");
        for section in crate::core::spec_lens::parse_markdown(&markdown)?.sections {
            if !section.title.is_empty() {
                for name in [section.id, section.title] {
                    if !info.sections.contains(&name) {
                        info.sections.push(name);
                    }
                }
            }
        }
        info.content.push_str(body);
        info.content.push_str("\n\n");
    }
    for file in &disclosed.assets {
        info.content.push_str(&render_companion(file));
    }
    Ok(())
}

fn execute_run(
    step: &RunStep,
    ctx: &mut TestContext,
    verbose: bool,
    safety: Option<&SafetyGate>,
    deadline: Option<Instant>,
) -> Result<()> {
    // A failed spawn, safety check, or timeout cannot leave an earlier command's
    // output or success code available to subsequent assertions.
    ctx.last_stdout.clear();
    ctx.last_stderr.clear();
    ctx.last_exit_code = None;
    let timeout = step.timeout.unwrap_or(Duration::from_secs(30));
    if timeout.is_zero() {
        return Err(MsError::ValidationFailed(
            "run.timeout must be greater than zero".into(),
        ));
    }
    let command_deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
        MsError::ValidationFailed("run.timeout exceeds the supported clock range".into())
    })?;
    let deadline = deadline.map_or(command_deadline, |test| test.min(command_deadline));
    check_deadline(Some(deadline))?;
    let cmd = ctx.expand(&step.cmd);
    let cwd = step.cwd.as_ref().map(|c| ctx.expand(c));
    let stdin = step.stdin.as_ref().map(|s| ctx.expand(s));

    if verbose {
        println!("[STEP] run: {cmd}");
        if let Some(ref dir) = cwd {
            println!("[STEP]   cwd: {dir}");
        }
    }

    // Enforce safety gate before execution
    if let Some(gate) = safety {
        gate.enforce_until(&cmd, None, Some(deadline))?;
    }

    let shell = if cfg!(windows) { "cmd" } else { "sh" };
    let shell_arg = if cfg!(windows) { "/C" } else { "-c" };

    let mut command = Command::new(shell);
    command.arg(shell_arg).arg(&cmd);

    if let Some(ref dir) = cwd {
        command.current_dir(dir);
    }

    for (key, value) in &step.env {
        command.env(key, ctx.expand(value));
    }

    let output = crate::utils::process::output_with_input_until(
        &mut command,
        stdin.map(String::into_bytes),
        deadline,
        usize::MAX,
    )
    .map_err(|error| match error {
        MsError::Timeout(_) => MsError::Timeout(format!("command timed out: {cmd}")),
        other => other,
    })?;
    check_deadline(Some(deadline))?;
    ctx.last_stdout = String::from_utf8_lossy(&output.stdout).to_string();
    ctx.last_stderr = String::from_utf8_lossy(&output.stderr).to_string();
    ctx.last_exit_code = output.status.code();

    if verbose {
        if !ctx.last_stdout.is_empty() {
            println!("[STEP]   stdout: {}", ctx.last_stdout.trim());
        }
        if !ctx.last_stderr.is_empty() {
            println!("[STEP]   stderr: {}", ctx.last_stderr.trim());
        }
        println!("[STEP]   exit: {:?}", ctx.last_exit_code);
    }

    Ok(())
}

fn execute_assert(step: &Assertions, ctx: &mut TestContext, verbose: bool) -> Result<()> {
    step.validate()?;
    if verbose {
        println!("[STEP] assert");
    }

    let mut failures = Vec::new();

    // Check exit code
    if let Some(expected) = step.exit_code {
        if ctx.last_exit_code != Some(expected) {
            failures.push(format!(
                "exit_code: expected {}, got {:?}",
                expected, ctx.last_exit_code
            ));
        }
    }

    // Check stdout contains
    if let Some(ref text) = step.stdout_contains {
        if !ctx.last_stdout.contains(text) {
            failures.push(format!("stdout_contains: '{text}' not found in stdout"));
        }
    }

    // Check stdout not contains
    if let Some(ref text) = step.stdout_not_contains {
        if ctx.last_stdout.contains(text) {
            failures.push(format!("stdout_not_contains: '{text}' found in stdout"));
        }
    }

    // Check stderr empty
    if step.stderr_empty == Some(true) && !ctx.last_stderr.trim().is_empty() {
        failures.push(format!(
            "stderr_empty: stderr is not empty: {}",
            ctx.last_stderr.trim()
        ));
    }

    // Check file exists
    if let Some(ref path) = step.file_exists {
        let expanded = ctx.expand(path);
        if !Path::new(&expanded).exists() {
            failures.push(format!("file_exists: {expanded} does not exist"));
        }
    }

    // Check file contains
    if let Some(ref fc) = step.file_contains {
        let path = ctx.expand(&fc.path);
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                if !content.contains(&fc.text) {
                    failures.push(format!(
                        "file_contains: '{}' not found in {}",
                        fc.text, path
                    ));
                }
            }
            Err(err) => {
                failures.push(format!("file_contains: cannot read {path}: {err}"));
            }
        }
    }

    // Check skill loaded
    if let Some(expected) = step.skill_loaded {
        if expected != ctx.loaded_skill.is_some() {
            failures.push(if expected {
                "skill_loaded: no skill was loaded".to_string()
            } else {
                "skill_loaded: a skill was loaded".to_string()
            });
        }
    }

    for (name, expected, should_contain) in [
        ("content_contains", &step.content_contains, true),
        ("content_not_contains", &step.content_not_contains, false),
    ] {
        if let Some(text) = expected {
            if let Some(skill) = &ctx.loaded_skill {
                if skill.content.contains(text) != should_contain {
                    failures.push(format!(
                        "{name}: '{text}' {} in loaded content",
                        if should_contain { "not found" } else { "found" }
                    ));
                }
            } else {
                failures.push(format!("{name}: no skill loaded"));
            }
        }
    }

    // Check sections present
    if let Some(ref expected_sections) = step.sections_present {
        if let Some(ref skill) = ctx.loaded_skill {
            for section in expected_sections {
                if !skill
                    .sections
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(section))
                {
                    failures.push(format!("sections_present: section '{section}' not found"));
                }
            }
        } else {
            failures.push("sections_present: no skill loaded".to_string());
        }
    }

    // Check tokens used
    if let Some(max) = step.tokens_used_lt {
        if ctx.loaded_skill.is_none() {
            failures.push("tokens_used_lt: no skill loaded".to_string());
        } else if ctx.tokens_used >= max {
            failures.push(format!("tokens_used_lt: {} >= {}", ctx.tokens_used, max));
        }
    }

    // Check retrieval rank
    if let Some(max_rank) = step.retrieval_rank_le {
        if let Some(rank) = ctx.retrieval_rank {
            if rank > max_rank {
                failures.push(format!("retrieval_rank_le: {rank} > {max_rank}"));
            }
        } else if let Some(observation) = &ctx.last_retrieval {
            let returned = observation
                .results
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            failures.push(format!(
                "retrieval_rank_le: target '{}' not retrieved for query {:?}; returned [{}]",
                observation.target, observation.query, returned
            ));
        } else {
            failures.push("retrieval_rank_le: no retrieval rank recorded".to_string());
        }
    }

    if failures.is_empty() {
        if verbose {
            println!("[STEP]   all assertions passed");
        }
        Ok(())
    } else {
        if verbose {
            for f in &failures {
                println!("[STEP]   FAIL: {f}");
            }
        }
        Err(MsError::ValidationFailed(failures.join("; ")))
    }
}

fn execute_write_file(step: &WriteFileStep, ctx: &mut TestContext, verbose: bool) -> Result<()> {
    let path = ctx.expand(&step.path);
    let content = ctx.expand(&step.content);

    if verbose {
        println!("[STEP] write_file: {} ({} bytes)", path, content.len());
    }

    // Create parent directories if needed
    if let Some(parent) = Path::new(&path).parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            MsError::Io(std::io::Error::new(
                err.kind(),
                format!("create parent dirs for {path}: {err}"),
            ))
        })?;
    }

    std::fs::write(&path, &content).map_err(|err| {
        MsError::Io(std::io::Error::new(
            err.kind(),
            format!("write {path}: {err}"),
        ))
    })?;

    Ok(())
}

fn execute_mkdir(step: &MkdirStep, ctx: &mut TestContext, verbose: bool) -> Result<()> {
    let path = ctx.expand(&step.path);

    if verbose {
        println!("[STEP] mkdir: {} (parents={})", path, step.parents);
    }

    if step.parents {
        std::fs::create_dir_all(&path)
    } else {
        std::fs::create_dir(&path)
    }
    .map_err(|err| {
        MsError::Io(std::io::Error::new(
            err.kind(),
            format!("mkdir {path}: {err}"),
        ))
    })?;

    Ok(())
}

fn execute_remove(step: &RemoveStep, ctx: &mut TestContext, verbose: bool) -> Result<()> {
    let path = ctx.expand(&step.path);

    if verbose {
        println!("[STEP] remove: {} (recursive={})", path, step.recursive);
    }

    let p = Path::new(&path);
    if !p.exists() {
        return Ok(()); // Nothing to remove
    }

    if p.is_dir() {
        if step.recursive {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_dir(&path)
        }
    } else {
        std::fs::remove_file(&path)
    }
    .map_err(|err| {
        MsError::Io(std::io::Error::new(
            err.kind(),
            format!("remove {path}: {err}"),
        ))
    })?;

    Ok(())
}

fn execute_copy(step: &CopyStep, ctx: &mut TestContext, verbose: bool) -> Result<()> {
    let from = ctx.expand(&step.from);
    let to = ctx.expand(&step.to);

    if verbose {
        println!("[STEP] copy: {from} -> {to}");
    }

    // Create parent directories if needed
    if let Some(parent) = Path::new(&to).parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            MsError::Io(std::io::Error::new(
                err.kind(),
                format!("create parent dirs for {to}: {err}"),
            ))
        })?;
    }

    std::fs::copy(&from, &to).map_err(|err| {
        MsError::Io(std::io::Error::new(
            err.kind(),
            format!("copy {from} -> {to}: {err}"),
        ))
    })?;

    Ok(())
}

fn execute_sleep(step: &SleepStep, verbose: bool, deadline: Option<Instant>) -> Result<()> {
    if verbose {
        println!("[STEP] sleep: {:?}", step.duration);
    }

    let duration = deadline.map_or(step.duration, |deadline| {
        step.duration
            .min(deadline.saturating_duration_since(Instant::now()))
    });
    std::thread::sleep(duration);
    check_deadline(deadline)
}

fn execute_set(step: &SetStep, ctx: &mut TestContext, verbose: bool) -> Result<()> {
    let value = ctx.expand(&step.value);

    if verbose {
        println!("[STEP] set: {}={}", step.name, value);
    }

    ctx.variables.insert(step.name.clone(), value);
    Ok(())
}

fn execute_if(
    step: &IfStep,
    ctx: &mut TestContext,
    verbose: bool,
    safety: Option<&SafetyGate>,
    deadline: Option<Instant>,
) -> Result<()> {
    if verbose {
        println!("[STEP] if condition");
    }

    for s in selected_steps(step) {
        execute_step_until(s, ctx, verbose, safety, deadline)?;
    }

    Ok(())
}

fn selected_steps(step: &IfStep) -> &[TestStep] {
    if evaluate_condition(&step.condition) {
        &step.then_steps
    } else {
        step.else_steps.as_deref().unwrap_or(&[])
    }
}

fn evaluate_condition(condition: &Condition) -> bool {
    // Platform check
    if let Some(ref platform) = condition.platform {
        if platform != std::env::consts::OS {
            return false;
        }
    }

    // Env exists check
    if let Some(ref var) = condition.env_exists {
        if std::env::var(var).is_err() {
            return false;
        }
    }

    // Env equals check
    if let Some(ref vars) = condition.env_equals {
        for (key, expected) in vars {
            match std::env::var(key) {
                Ok(actual) if actual == *expected => {}
                _ => return false,
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_context_expand() {
        let mut ctx = TestContext::default();
        ctx.variables
            .insert("name".to_string(), "world".to_string());
        ctx.variables.insert("path".to_string(), "/tmp".to_string());

        assert_eq!(ctx.expand("hello ${name}"), "hello world");
        assert_eq!(ctx.expand("${path}/file.txt"), "/tmp/file.txt");
        assert_eq!(ctx.expand("no vars"), "no vars");
    }

    #[test]
    fn test_execute_set() {
        let mut ctx = TestContext::default();
        let step = SetStep {
            name: "foo".to_string(),
            value: "bar".to_string(),
        };
        execute_set(&step, &mut ctx, false).unwrap();
        assert_eq!(ctx.variables.get("foo"), Some(&"bar".to_string()));
    }

    #[test]
    fn test_execute_run_echo() {
        let mut ctx = TestContext::default();
        let step = RunStep {
            cmd: "echo hello".to_string(),
            cwd: None,
            env: HashMap::new(),
            stdin: None,
            timeout: None,
        };
        execute_run(&step, &mut ctx, false, None, None).unwrap();
        assert!(ctx.last_stdout.contains("hello"));
        assert_eq!(ctx.last_exit_code, Some(0));
    }

    #[test]
    fn test_execute_assert_exit_code() {
        let mut ctx = TestContext::default();
        ctx.last_exit_code = Some(0);

        let step = Assertions {
            exit_code: Some(0),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        let step = Assertions {
            exit_code: Some(1),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());
    }

    #[test]
    fn test_execute_assert_stdout() {
        let mut ctx = TestContext::default();
        ctx.last_stdout = "hello world".to_string();

        let step = Assertions {
            stdout_contains: Some("world".to_string()),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        let step = Assertions {
            stdout_not_contains: Some("error".to_string()),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        let step = Assertions {
            stdout_contains: Some("missing".to_string()),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());
    }

    #[test]
    fn test_execute_assert_stdout_not_contains_fails() {
        let mut ctx = TestContext::default();
        ctx.last_stdout = "error occurred".to_string();

        let step = Assertions {
            stdout_not_contains: Some("error".to_string()),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());
    }

    #[test]
    fn test_execute_assert_stderr_empty() {
        let mut ctx = TestContext::default();
        ctx.last_stderr = String::new();

        let step = Assertions {
            stderr_empty: Some(true),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        ctx.last_stderr = "some error".to_string();
        assert!(execute_assert(&step, &mut ctx, false).is_err());
    }

    #[test]
    fn test_execute_assert_skill_loaded() {
        let mut ctx = TestContext::default();

        // No skill loaded yet
        let step = Assertions {
            skill_loaded: Some(true),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());

        // Now load a skill
        ctx.loaded_skill = Some(LoadedSkillInfo {
            skill_id: "test".to_string(),
            sections: vec!["overview".to_string()],
            content_length: 100,
            ..Default::default()
        });
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        let not_loaded = Assertions {
            skill_loaded: Some(false),
            ..Default::default()
        };
        assert!(execute_assert(&not_loaded, &mut ctx, false).is_err());
        ctx.clear_load();
        assert!(execute_assert(&not_loaded, &mut ctx, false).is_ok());
    }

    #[test]
    fn test_execute_assert_sections_present() {
        let mut ctx = TestContext::default();
        ctx.loaded_skill = Some(LoadedSkillInfo {
            skill_id: "test".to_string(),
            sections: vec!["overview".to_string(), "examples".to_string()],
            content_length: 100,
            ..Default::default()
        });

        let step = Assertions {
            sections_present: Some(vec!["overview".to_string()]),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        let step = Assertions {
            sections_present: Some(vec!["nonexistent".to_string()]),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());
    }

    #[test]
    fn test_execute_assert_tokens_used_lt() {
        let mut ctx = TestContext::default();
        ctx.loaded_skill = Some(LoadedSkillInfo::default());
        ctx.tokens_used = 500;

        let step = Assertions {
            tokens_used_lt: Some(1000),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        let step = Assertions {
            tokens_used_lt: Some(500),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());

        let step = Assertions {
            tokens_used_lt: Some(100),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());
    }

    #[test]
    fn test_execute_assert_multiple_failures() {
        let mut ctx = TestContext::default();
        ctx.last_exit_code = Some(1);
        ctx.last_stdout = "hello".to_string();

        let step = Assertions {
            exit_code: Some(0),
            stdout_contains: Some("missing".to_string()),
            ..Default::default()
        };
        let err = execute_assert(&step, &mut ctx, false).unwrap_err();
        let msg = err.to_string();
        // Both failures should be reported
        assert!(msg.contains("exit_code"));
        assert!(msg.contains("stdout_contains"));
    }

    #[test]
    fn test_evaluate_condition_empty() {
        // Empty condition (all None) should evaluate to true
        let cond = Condition::default();
        assert!(evaluate_condition(&cond));
    }

    #[test]
    fn test_evaluate_condition_platform() {
        let cond = Condition {
            platform: Some(std::env::consts::OS.to_string()),
            ..Default::default()
        };
        assert!(evaluate_condition(&cond));

        let cond = Condition {
            platform: Some("nonexistent_os".to_string()),
            ..Default::default()
        };
        assert!(!evaluate_condition(&cond));
    }

    #[test]
    fn test_evaluate_condition_env_exists() {
        // PATH is set on every supported platform; HOME is absent on Windows
        // (where the equivalent is USERPROFILE).
        let cond = Condition {
            env_exists: Some("PATH".to_string()),
            ..Default::default()
        };
        assert!(evaluate_condition(&cond));

        let cond = Condition {
            env_exists: Some("MS_NONEXISTENT_TEST_VAR_99".to_string()),
            ..Default::default()
        };
        assert!(!evaluate_condition(&cond));
    }

    #[test]
    fn test_context_expand_multiple_vars() {
        let mut ctx = TestContext::default();
        ctx.variables
            .insert("first".to_string(), "hello".to_string());
        ctx.variables
            .insert("second".to_string(), "world".to_string());

        assert_eq!(ctx.expand("${first} ${second}!"), "hello world!");
    }

    #[test]
    fn test_context_expand_unknown_var_unchanged() {
        let ctx = TestContext::default();
        assert_eq!(ctx.expand("${unknown}"), "${unknown}");
    }

    #[test]
    fn test_context_default() {
        let ctx = TestContext::default();
        assert!(ctx.variables.is_empty());
        assert!(ctx.last_stdout.is_empty());
        assert!(ctx.last_stderr.is_empty());
        assert!(ctx.last_exit_code.is_none());
        assert!(ctx.loaded_skill.is_none());
        assert_eq!(ctx.tokens_used, 0);
        assert!(ctx.retrieval_rank.is_none());
    }

    #[test]
    fn test_execute_set_with_expansion() {
        let mut ctx = TestContext::default();
        ctx.variables.insert("base".to_string(), "/tmp".to_string());

        let step = SetStep {
            name: "full_path".to_string(),
            value: "${base}/file.txt".to_string(),
        };
        execute_set(&step, &mut ctx, false).unwrap();
        assert_eq!(
            ctx.variables.get("full_path"),
            Some(&"/tmp/file.txt".to_string())
        );
    }

    #[test]
    fn test_execute_run_failing_command() {
        let mut ctx = TestContext::default();
        let step = RunStep {
            cmd: "false".to_string(),
            cwd: None,
            env: HashMap::new(),
            stdin: None,
            timeout: None,
        };
        execute_run(&step, &mut ctx, false, None, None).unwrap();
        assert_ne!(ctx.last_exit_code, Some(0));
    }

    #[test]
    fn test_execute_run_with_env() {
        let mut ctx = TestContext::default();
        let mut env = HashMap::new();
        env.insert("MS_TEST_MARKER".to_string(), "test_value_42".to_string());
        // execute_run shells out via `sh -c` on Unix and `cmd /C` on Windows;
        // each expands environment variables with its own syntax.
        let cmd = if cfg!(windows) {
            "echo %MS_TEST_MARKER%"
        } else {
            "echo $MS_TEST_MARKER"
        };
        let step = RunStep {
            cmd: cmd.to_string(),
            cwd: None,
            env,
            stdin: None,
            timeout: None,
        };
        execute_run(&step, &mut ctx, false, None, None).unwrap();
        assert!(ctx.last_stdout.contains("test_value_42"));
    }

    #[test]
    fn nested_steps_share_one_deadline_and_stop_after_a_timed_out_sleep() {
        let mut ctx = TestContext::default();
        let step = TestStep::If {
            if_step: IfStep {
                condition: Condition::default(),
                then_steps: vec![
                    TestStep::Sleep {
                        sleep: SleepStep {
                            duration: Duration::from_millis(10),
                        },
                    },
                    TestStep::If {
                        if_step: IfStep {
                            condition: Condition::default(),
                            then_steps: vec![
                                TestStep::Sleep {
                                    sleep: SleepStep {
                                        duration: Duration::from_secs(5),
                                    },
                                },
                                TestStep::Set {
                                    set: SetStep {
                                        name: "after_timeout".into(),
                                        value: "must not run".into(),
                                    },
                                },
                            ],
                            else_steps: None,
                        },
                    },
                ],
                else_steps: None,
            },
        };
        let start = Instant::now();
        let error = execute_step_until(
            &step,
            &mut ctx,
            false,
            None,
            Some(start + Duration::from_millis(80)),
        )
        .unwrap_err();
        assert!(matches!(error, MsError::Timeout(_)), "{error}");
        assert!(!ctx.variables.contains_key("after_timeout"));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn command_uses_the_earlier_deadline_and_never_reuses_previous_output() {
        for step_budget in [Duration::from_millis(80), Duration::from_secs(5)] {
            let mut ctx = TestContext {
                last_stdout: "earlier success".into(),
                last_stderr: "earlier diagnostics".into(),
                last_exit_code: Some(0),
                ..Default::default()
            };
            let step = RunStep {
                cmd: "sleep 5 & wait".into(),
                cwd: None,
                env: HashMap::new(),
                stdin: None,
                timeout: Some(step_budget),
            };
            let test_budget = if step_budget < Duration::from_secs(1) {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(80)
            };
            let start = Instant::now();
            let error =
                execute_run(&step, &mut ctx, false, None, Some(start + test_budget)).unwrap_err();
            assert!(matches!(error, MsError::Timeout(_)), "{error}");
            assert!(ctx.last_stdout.is_empty());
            assert!(ctx.last_stderr.is_empty());
            assert!(ctx.last_exit_code.is_none());
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_input_and_nonzero_exit_remain_available_to_assertions() {
        let mut ctx = TestContext::default();
        let step = RunStep {
            cmd: "cat; printf diagnostic >&2; exit 7".into(),
            cwd: None,
            env: HashMap::new(),
            stdin: Some("provided input".into()),
            timeout: None,
        };
        execute_run(&step, &mut ctx, false, None, None).unwrap();
        assert_eq!(ctx.last_stdout, "provided input");
        assert_eq!(ctx.last_stderr, "diagnostic");
        assert_eq!(ctx.last_exit_code, Some(7));
    }

    #[test]
    fn invalid_command_timeouts_are_errors_before_execution() {
        for timeout in [Duration::ZERO, Duration::MAX] {
            let mut ctx = TestContext::default();
            let step = RunStep {
                cmd: "must never start".into(),
                cwd: None,
                env: HashMap::new(),
                stdin: None,
                timeout: Some(timeout),
            };
            let error = execute_run(&step, &mut ctx, false, None, None).unwrap_err();
            assert!(matches!(error, MsError::ValidationFailed(_)), "{error}");
        }
    }

    #[test]
    fn test_execute_assert_retrieval_rank() {
        let mut ctx = TestContext::default();
        ctx.retrieval_rank = Some(3);

        let step = Assertions {
            retrieval_rank_le: Some(5),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_ok());

        let step = Assertions {
            retrieval_rank_le: Some(2),
            ..Default::default()
        };
        assert!(execute_assert(&step, &mut ctx, false).is_err());
    }

    #[test]
    fn missing_retrieval_reports_the_actual_query_target_and_results() {
        let mut ctx = TestContext {
            last_retrieval: Some(RetrievalObservation {
                query: "transaction rollback".into(),
                target: "wanted-skill".into(),
                results: vec![("other-skill".into(), 0.7)],
            }),
            ..Default::default()
        };
        let assertion = Assertions {
            retrieval_rank_le: Some(2),
            ..Default::default()
        };
        let error = execute_assert(&assertion, &mut ctx, false)
            .unwrap_err()
            .to_string();
        for detail in [
            "not retrieved",
            "transaction rollback",
            "wanted-skill",
            "other-skill",
        ] {
            assert!(error.contains(detail), "{error}");
        }
        assert!(execute_assert(&Assertions::default(), &mut ctx, false).is_err());
    }

    #[test]
    fn standalone_nested_search_clears_previous_observations() {
        let mut ctx = TestContext {
            retrieval_rank: Some(1),
            last_retrieval: Some(RetrievalObservation {
                query: "previous query".into(),
                target: "previous-target".into(),
                results: vec![("previous-target".into(), 1.0)],
            }),
            ..Default::default()
        };
        let step = TestStep::If {
            if_step: IfStep {
                condition: Condition::default(),
                then_steps: vec![TestStep::Search {
                    search: serde_yaml::from_str("query: new query").unwrap(),
                }],
                else_steps: None,
            },
        };
        let error = execute_step(&step, &mut ctx, false, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires an application context")
        );
        assert!(ctx.retrieval_rank.is_none());
        assert!(ctx.last_retrieval.is_none());
    }

    fn load_step(level: &str, budget: Option<usize>) -> LoadSkillStep {
        LoadSkillStep {
            level: level.to_string(),
            budget,
            context: HashMap::new(),
        }
    }

    #[test]
    fn load_arguments_validate_levels_and_preserve_real_packing() {
        let args = test_load_args(&load_step("4", Some(300)), "shortcut").unwrap();
        assert_eq!(args.skill.as_deref(), Some("shortcut"));
        assert_eq!(args.level.as_deref(), Some("complete"));
        assert_eq!(args.pack, Some(300));
        assert!(args.no_track);
        assert!(args.dry_run);
        assert!(!args.auto);
        assert!(args.experiment_id.is_none());
        assert!(args.variant_id.is_none());
        assert!(test_load_args(&load_step("standrad", Some(300)), "skill").is_err());
    }

    #[test]
    fn load_context_uses_expanded_directory_without_changing_process_state() {
        let directory = tempfile::tempdir().unwrap();
        let original = std::env::current_dir().unwrap();
        let mut ctx = TestContext::default();
        ctx.variables.insert(
            "project".to_string(),
            directory.path().to_string_lossy().into_owned(),
        );
        let mut step = load_step("full", None);
        step.context
            .insert("cwd".into(), serde_json::json!("${project}"));
        assert_eq!(load_working_dir(&step, &ctx).unwrap(), directory.path());
        assert_eq!(std::env::current_dir().unwrap(), original);

        step.context.insert("cwd".into(), serde_json::json!(42));
        assert!(load_working_dir(&step, &ctx).is_err());
        step.context.clear();
        step.context
            .insert("project_type".into(), serde_json::json!("rust"));
        assert!(load_working_dir(&step, &ctx).is_err());
    }

    #[test]
    fn standalone_nested_load_fails_and_clears_previous_result() {
        let mut ctx = TestContext {
            loaded_skill: Some(LoadedSkillInfo::default()),
            tokens_used: 700,
            retrieval_rank: Some(1),
            ..Default::default()
        };
        let step = TestStep::If {
            if_step: IfStep {
                condition: Condition {
                    platform: Some("never-a-platform".to_string()),
                    ..Default::default()
                },
                then_steps: vec![],
                else_steps: Some(vec![TestStep::If {
                    if_step: IfStep {
                        condition: Condition::default(),
                        then_steps: vec![TestStep::LoadSkill {
                            load_skill: load_step("full", None),
                        }],
                        else_steps: None,
                    },
                }]),
            },
        };
        let err = execute_step(&step, &mut ctx, false, None).unwrap_err();
        assert!(err.to_string().contains("requires an application context"));
        assert!(ctx.loaded_skill.is_none());
        assert_eq!(ctx.tokens_used, 0);
        assert!(ctx.retrieval_rank.is_none());
    }

    #[test]
    fn assertions_require_actual_load_and_retrieval_measurements() {
        let mut ctx = TestContext::default();
        let assertions = Assertions {
            content_not_contains: Some("not present".into()),
            tokens_used_lt: Some(1000),
            retrieval_rank_le: Some(1),
            ..Default::default()
        };
        let error = execute_assert(&assertions, &mut ctx, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("content_not_contains: no skill loaded"));
        assert!(error.contains("tokens_used_lt: no skill loaded"));
        assert!(error.contains("retrieval_rank_le: no retrieval rank recorded"));

        ctx.loaded_skill = Some(LoadedSkillInfo {
            content: "actual canonical guidance".into(),
            ..Default::default()
        });
        ctx.last_stdout = "unrelated command output".into();
        let assertions = Assertions {
            content_contains: Some("canonical guidance".into()),
            content_not_contains: Some("unrelated command output".into()),
            ..Default::default()
        };
        assert!(execute_assert(&assertions, &mut ctx, false).is_ok());
        let assertions = Assertions {
            content_contains: Some("unrelated command output".into()),
            content_not_contains: Some("canonical guidance".into()),
            ..Default::default()
        };
        assert!(execute_assert(&assertions, &mut ctx, false).is_err());
    }

    #[test]
    fn loaded_sections_and_content_follow_disclosure_including_dependencies() {
        use crate::core::disclosure::disclose_level;
        use crate::core::skill::{BlockType, SkillAssets, SkillBlock, SkillSection, SkillSpec};

        let mut spec = SkillSpec::new("sample", "Sample");
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![SkillBlock {
                id: "example".into(),
                block_type: BlockType::Code,
                content: "```text\n## Not a real section\n```".into(),
            }],
        });
        let mut result = LoadResult {
            skill_id: "sample".into(),
            name: "Sample".into(),
            disclosed: disclose_level(&spec, &SkillAssets::default(), DisclosureLevel::Minimal),
            dependencies_loaded: vec![],
            dependencies: vec![],
            slices_included: None,
            inheritance_chain: vec![],
            included_from: vec![],
            warnings: vec![],
            usage_id: None,
            session_id: None,
            rule_exposures: Vec::new(),
        };
        let minimal = loaded_skill_info(&result).unwrap();
        assert!(minimal.sections.is_empty());
        assert!(!minimal.content.contains("Not a real section"));

        result.disclosed = disclose_level(&spec, &SkillAssets::default(), DisclosureLevel::Full);
        let full = loaded_skill_info(&result).unwrap();
        assert!(full.sections.contains(&"rules".to_string()));
        assert!(full.sections.contains(&"Rules".to_string()));
        assert!(!full.sections.contains(&"not-a-real-section".to_string()));
        assert!(full.content.contains("## Not a real section"));
        assert_eq!(full.content_length, full.content.len());

        let mut horizontal_rule = result.clone();
        horizontal_rule.disclosed.body = Some("---\n\n## Rules\n\nStill disclosed".into());
        let with_rule = loaded_skill_info(&horizontal_rule).unwrap();
        assert!(with_rule.sections.contains(&"rules".to_string()));
        assert!(with_rule.content.contains("---\n\n## Rules"));

        let mut dependency = result.clone();
        dependency.skill_id = "prerequisite".into();
        dependency.disclosed.body = Some("## Prerequisite\n\nDependency guidance".into());
        result.dependencies.push(dependency);
        let combined = loaded_skill_info(&result).unwrap();
        assert_eq!(combined.skill_id, "sample");
        assert!(combined.sections.contains(&"prerequisite".to_string()));
        assert!(
            combined.content.find("Dependency guidance").unwrap()
                < combined.content.find("## Not a real section").unwrap()
        );
    }
}
