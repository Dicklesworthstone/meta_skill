//! Skill simulation sandbox.
//!
//! Executes runnable elements from skills in an isolated temp workspace and
//! emits a structured report.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use walkdir::WalkDir;

use crate::app::AppContext;
use crate::core::assets::AssetSnapshot;
use crate::core::resolution::{DbSkillRepository, SkillRepository, resolve_full};
use crate::core::skill::{BlockType, CompanionFile, SkillSpec};
use crate::error::{MsError, Result};
use crate::security::SafetyGate;
use crate::storage::git::GitArchive;
use crate::storage::sqlite::SkillRecord;
#[cfg(test)]
use crate::utils::process::capture_bounded;
use crate::utils::process::output_until;

#[derive(Debug, Clone)]
pub struct SimulationConfig {
    pub allow_network: bool,
    pub allow_external_fs: bool,
    pub command_timeout: Duration,
    pub total_timeout: Duration,
    pub max_output_bytes: usize,
    pub blocked_commands: Vec<String>,
}

impl Default for SimulationConfig {
    fn default() -> Self {
        Self {
            allow_network: false,
            allow_external_fs: false,
            command_timeout: Duration::from_secs(30),
            total_timeout: Duration::from_secs(300),
            max_output_bytes: 16 * 1024,
            blocked_commands: vec![
                "rm -rf".to_string(),
                "mkfs".to_string(),
                "dd if=".to_string(),
                "sudo".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimulationResult {
    Success,
    PartialSuccess { passed: usize, failed: usize },
    Failure { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ElementStatus {
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementResult {
    pub element: String,
    pub status: ElementStatus,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulationIssue {
    pub severity: IssueSeverity,
    pub element: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSystemChanges {
    pub created: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulationReport {
    pub skill_id: String,
    pub skill_name: String,
    pub started_at: String,
    pub duration_ms: u64,
    pub result: SimulationResult,
    pub element_results: Vec<ElementResult>,
    pub fs_changes: FileSystemChanges,
    pub issues: Vec<SimulationIssue>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
enum SimElement {
    Command {
        command: String,
        source: String,
    },
    CodeSnippet {
        language: String,
        code: String,
        source: String,
    },
    Unsupported {
        language: Option<String>,
        source: String,
    },
}

pub struct SimulationEngine<'a> {
    ctx: &'a AppContext,
    safety: SafetyGate,
}

impl<'a> SimulationEngine<'a> {
    #[must_use]
    pub fn new(ctx: &'a AppContext) -> Self {
        Self {
            ctx,
            safety: SafetyGate::from_context(ctx),
        }
    }

    pub fn simulate(
        &self,
        skill_ref: &str,
        fixtures: Option<&Path>,
        config: SimulationConfig,
    ) -> Result<SimulationReport> {
        let skill = resolve_skill(self.ctx, skill_ref)?;
        let repository = DbSkillRepository::with_archive(&self.ctx.db, &self.ctx.git);
        let spec = repository
            .get(&skill.id)?
            .ok_or_else(|| MsError::SkillNotFound(skill.id.clone()))?;
        let resolved = resolve_full(&spec, &repository)?;

        let mut sandbox = SimulationSandbox::new(config.clone())?;
        if let Some(fixtures_path) = fixtures {
            sandbox.setup_fixtures(fixtures_path)?;
        }
        let assets = composed_assets(&spec, &repository, &self.ctx.git)?;
        sandbox.setup_assets(&assets)?;

        let started = chrono::Utc::now().to_rfc3339();
        let start_clock = Instant::now();
        sandbox.deadline = start_clock.checked_add(config.total_timeout);
        let mut warnings: Vec<String> = resolved
            .warnings
            .iter()
            .map(|warning| format!("composition: {warning:?}"))
            .collect();
        let mut issues = Vec::new();
        let elements = extract_elements(&resolved.spec, sandbox.workspace.path())?;
        if elements.is_empty() {
            warnings.push("no simulatable elements found".to_string());
        }

        let mut results = Vec::new();
        let mut passed = 0usize;
        let mut failed = 0usize;
        let mut timed_out = false;

        for element in elements {
            let remaining = config.total_timeout.saturating_sub(start_clock.elapsed());
            if remaining.is_zero() {
                timed_out = true;
                issues.push(SimulationIssue {
                    severity: IssueSeverity::Error,
                    element: "overall".to_string(),
                    description: "simulation timeout exceeded".to_string(),
                    suggestion: Some("reduce number of elements or increase timeout".to_string()),
                });
                break;
            }

            // A command can use only the time left in the whole simulation.
            sandbox.config.command_timeout = config.command_timeout.min(remaining);
            let element_start = Instant::now();
            let label = match &element {
                SimElement::Command { source, .. } => format!("Command from {source}"),
                SimElement::CodeSnippet {
                    language, source, ..
                } => {
                    format!("Code ({language}) from {source}")
                }
                SimElement::Unsupported { language, source } => {
                    format!(
                        "Code ({}) from {source}",
                        language.as_deref().unwrap_or("unknown")
                    )
                }
            };
            let execution = match element {
                SimElement::Command { command, source } => {
                    self.run_command(&mut sandbox, &command, &source)
                }
                SimElement::CodeSnippet {
                    language,
                    code,
                    source,
                } => self.run_code(&mut sandbox, &language, &code, &source),
                SimElement::Unsupported { .. } => Ok(ElementResult {
                    element: label.clone(),
                    status: ElementStatus::Skipped,
                    duration_ms: 0,
                    stdout: None,
                    stderr: None,
                    exit_code: None,
                    note: Some("unsupported language".to_string()),
                }),
            };
            // Keep earlier results and a usable transcript when a command is
            // refused, unavailable, or times out.
            let result = execution.unwrap_or_else(|error| ElementResult {
                element: label,
                status: ElementStatus::Failed,
                duration_ms: element_start.elapsed().as_millis() as u64,
                stdout: None,
                stderr: Some(error.to_string()),
                exit_code: None,
                note: None,
            });

            match result.status {
                ElementStatus::Passed => passed += 1,
                ElementStatus::Failed => {
                    failed += 1;
                    if let Some(desc) = result.stderr.clone() {
                        issues.push(SimulationIssue {
                            severity: IssueSeverity::Error,
                            element: result.element.clone(),
                            description: desc,
                            suggestion: None,
                        });
                    }
                }
                ElementStatus::Skipped => {
                    warnings.push(format!("skipped {}", result.element));
                }
            }
            results.push(result);
        }

        let fs_changes = sandbox.fs_changes()?;
        let elapsed = start_clock.elapsed();
        let duration_ms = elapsed.as_millis() as u64;
        if !timed_out && elapsed >= config.total_timeout {
            timed_out = true;
            issues.push(SimulationIssue {
                severity: IssueSeverity::Error,
                element: "overall".to_string(),
                description: "simulation timeout exceeded".to_string(),
                suggestion: Some("reduce number of elements or increase timeout".to_string()),
            });
        }
        let result = if timed_out {
            SimulationResult::Failure {
                reason: "simulation timeout exceeded".to_string(),
            }
        } else if failed == 0 && passed > 0 {
            SimulationResult::Success
        } else if failed == 0 {
            SimulationResult::Failure {
                reason: "no runnable elements completed".to_string(),
            }
        } else if passed > 0 {
            SimulationResult::PartialSuccess { passed, failed }
        } else {
            SimulationResult::Failure {
                reason: "all elements failed".to_string(),
            }
        };

        Ok(SimulationReport {
            skill_id: skill.id.clone(),
            skill_name: skill.name,
            started_at: started,
            duration_ms,
            result,
            element_results: results,
            fs_changes,
            issues,
            warnings,
        })
    }

    fn run_command(
        &self,
        sandbox: &mut SimulationSandbox,
        command: &str,
        source: &str,
    ) -> Result<ElementResult> {
        sandbox.guard_command(command)?;
        self.safety.enforce(command, None)?;

        let start = Instant::now();
        let result = sandbox.execute_command(command, None)?;
        let duration_ms = start.elapsed().as_millis() as u64;
        let status = if result.exit_code == 0 {
            ElementStatus::Passed
        } else {
            ElementStatus::Failed
        };

        Ok(ElementResult {
            element: format!("Command: {command} ({source})"),
            status,
            duration_ms,
            stdout: Some(result.stdout),
            stderr: Some(result.stderr),
            exit_code: Some(result.exit_code),
            note: None,
        })
    }

    fn run_code(
        &self,
        sandbox: &mut SimulationSandbox,
        language: &str,
        code: &str,
        source: &str,
    ) -> Result<ElementResult> {
        let (cmd, path) = sandbox.prepare_code(language, code)?;
        sandbox.guard_command(&cmd)?;
        self.safety.enforce(&cmd, None)?;

        let start = Instant::now();
        let result =
            sandbox.execute_command(&cmd, Some(path.parent().unwrap_or(Path::new("."))))?;
        let duration_ms = start.elapsed().as_millis() as u64;
        let status = if result.exit_code == 0 {
            ElementStatus::Passed
        } else {
            ElementStatus::Failed
        };

        Ok(ElementResult {
            element: format!("Code ({language}) from {source}"),
            status,
            duration_ms,
            stdout: Some(result.stdout),
            stderr: Some(result.stderr),
            exit_code: Some(result.exit_code),
            note: None,
        })
    }
}

fn resolve_skill(ctx: &AppContext, skill_ref: &str) -> Result<SkillRecord> {
    if let Some(skill) = ctx.db.get_skill(skill_ref)? {
        return Ok(skill);
    }
    if let Some(alias) = ctx.db.resolve_alias(skill_ref)? {
        if let Some(skill) = ctx.db.get_skill(&alias.canonical_id)? {
            return Ok(skill);
        }
    }
    Err(MsError::SkillNotFound(format!(
        "skill not found: {skill_ref}"
    )))
}

/// Include the archived companions of every source in the resolved composition.
/// A shared path is safe only when both sources captured the same complete file.
fn composed_assets(
    root: &SkillSpec,
    repository: &impl SkillRepository,
    archive: &GitArchive,
) -> Result<AssetSnapshot> {
    let mut sources = vec![root.clone()];
    let mut visited = HashSet::new();
    let mut files: BTreeMap<String, (String, CompanionFile)> = BTreeMap::new();
    while let Some(spec) = sources.pop() {
        if !visited.insert(spec.metadata.id.clone()) {
            continue;
        }
        if let Some(snapshot) = archive.read_committed_assets(&spec.metadata.id)? {
            for file in snapshot.files {
                // Archive snapshots validate UTF-8 paths before returning.
                let path = file.path.to_string_lossy().into_owned();
                if let Some((source, existing)) = files.get(&path) {
                    if existing != &file {
                        return Err(MsError::ValidationFailed(format!(
                            "companion {path} conflicts between skills {source} and {}",
                            spec.metadata.id
                        )));
                    }
                } else {
                    files.insert(path, (spec.metadata.id.clone(), file));
                }
            }
        }
        if let Some(parent) = &spec.extends {
            sources.push(
                repository
                    .get(parent)?
                    .ok_or_else(|| MsError::SkillNotFound(parent.clone()))?,
            );
        }
        for include in &spec.includes {
            // Missing includes are optional in canonical composition and are
            // already represented in the resolver's warnings.
            if let Some(included) = repository.get(&include.skill)? {
                sources.push(included);
            }
        }
    }

    let snapshot = AssetSnapshot {
        format_version: AssetSnapshot::FORMAT_VERSION,
        files: files.into_values().map(|(_, file)| file).collect(),
    };
    // Enforce the same path, size, and count bounds on the combined package.
    snapshot.validate()?;
    Ok(snapshot)
}

fn extract_elements(spec: &SkillSpec, working_dir: &Path) -> Result<Vec<SimElement>> {
    let mut elements = Vec::new();
    for section in &spec.sections {
        for block in &section.blocks {
            if !matches!(block.block_type, BlockType::Code | BlockType::Command) {
                continue;
            }
            let (content, condition, _) =
                crate::core::slicing::extract_block_directives(&block.content);
            if condition
                .as_ref()
                .is_some_and(|predicate| !predicate.evaluate(working_dir))
            {
                continue;
            }
            let mut blocks = parse_code_blocks(&content)?;
            if blocks.is_empty() && !content.trim().is_empty() {
                let language = (block.block_type == BlockType::Command).then(|| "sh".to_string());
                blocks.push((language, content));
            }
            for (language, body) in blocks {
                if body.trim().is_empty() {
                    continue;
                }
                let source = format!("{} [{}]", section.title, block.id);
                match language.as_deref().map(str::to_lowercase) {
                    Some(language) if is_shell_lang(&language) => {
                        // A fence is one script. Splitting lines changes the
                        // meaning of variables, loops, heredocs, and pipelines.
                        let command = body;
                        if command.lines().any(|line| {
                            let line = line.trim();
                            !line.is_empty() && !line.starts_with('#')
                        }) {
                            elements.push(SimElement::Command { command, source });
                        }
                    }
                    Some(language) if is_supported_code_lang(&language) => {
                        elements.push(SimElement::CodeSnippet {
                            language,
                            code: body,
                            source,
                        });
                    }
                    language => elements.push(SimElement::Unsupported { language, source }),
                }
            }
        }
    }
    Ok(elements)
}

fn is_shell_lang(lang: &str) -> bool {
    matches!(lang, "bash" | "sh" | "shell")
}

fn is_supported_code_lang(lang: &str) -> bool {
    matches!(lang, "python" | "py" | "javascript" | "js" | "rust" | "rs")
}

/// Extract complete fenced snippets while leaving surrounding explanatory text
/// out of executable code. Share fence recognition with canonical disclosure.
fn parse_code_blocks(content: &str) -> Result<Vec<(Option<String>, String)>> {
    let mut blocks = Vec::new();
    let mut active = None;
    let mut language = None;
    let mut body = Vec::new();
    for line in content.lines() {
        if let Some(fence) = active {
            if crate::core::slicing::code_fence_end(line, fence) {
                blocks.push((language.take(), body.join("\n")));
                body.clear();
                active = None;
            } else {
                body.push(line);
            }
        } else if let Some(fence) = crate::core::slicing::code_fence_start(line) {
            language = line.trim_start()[fence.1..]
                .split_whitespace()
                .next()
                .map(str::to_string);
            active = Some(fence);
        }
    }
    if active.is_some() {
        return Err(MsError::ValidationFailed(
            "cannot simulate an unterminated code fence".to_string(),
        ));
    }
    Ok(blocks)
}

struct SimulationSandbox {
    workspace: TempDir,
    env: HashMap<String, String>,
    initial_state: FileSystemState,
    config: SimulationConfig,
    deadline: Option<Instant>,
}

impl SimulationSandbox {
    fn new(config: SimulationConfig) -> Result<Self> {
        let workspace = TempDir::new()
            .map_err(|err| MsError::Config(format!("create temp workspace: {err}")))?;
        let mut sandbox = Self {
            workspace,
            env: HashMap::new(),
            initial_state: FileSystemState::empty(),
            config,
            deadline: None,
        };
        sandbox.initial_state = sandbox.capture_fs_state()?;
        Ok(sandbox)
    }

    fn setup_fixtures(&mut self, fixtures: &Path) -> Result<()> {
        if !fixtures.exists() {
            return Err(MsError::NotFound(format!(
                "fixtures not found: {}",
                fixtures.display()
            )));
        }
        copy_dir_recursive(fixtures, self.workspace.path())?;
        self.initial_state = self.capture_fs_state()?;
        Ok(())
    }

    fn setup_assets(&mut self, assets: &AssetSnapshot) -> Result<()> {
        let files = assets.decoded_files()?;
        // Fixtures may supply project inputs, but must not replace the package
        // being tested with a different script or reference.
        for (relative, _) in &files {
            if self.workspace.path().join(relative).exists() {
                return Err(MsError::ValidationFailed(format!(
                    "fixture conflicts with packaged companion {}",
                    relative.display()
                )));
            }
        }
        for ((relative, bytes), metadata) in files.into_iter().zip(&assets.files) {
            let path = self.workspace.path().join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if metadata.executable { 0o755 } else { 0o644 };
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = metadata;
        }
        self.initial_state = self.capture_fs_state()?;
        Ok(())
    }

    fn guard_command(&self, command: &str) -> Result<()> {
        for blocked in &self.config.blocked_commands {
            if command.contains(blocked) {
                return Err(MsError::DestructiveBlocked(format!(
                    "blocked command in simulation: {blocked}"
                )));
            }
        }
        if !self.config.allow_network {
            let network_commands = ["curl", "wget", "ssh", "scp"];
            if network_commands.iter().any(|cmd| command.contains(cmd)) {
                return Err(MsError::DestructiveBlocked(
                    "network commands blocked (use --allow-network to enable)".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn prepare_code(&self, language: &str, code: &str) -> Result<(String, PathBuf)> {
        let ext = extension_for_language(language);
        // Only generated ASCII names enter the shell command. Running relative
        // to the workspace also handles temp paths with spaces or metacharacters.
        // The underscore-only stem is a valid Rust crate name.
        let stem = format!("snippet_{}", uuid::Uuid::new_v4().simple());
        let filename = format!("{stem}.{ext}");
        let path = self.workspace.path().join(&filename);
        std::fs::write(&path, code).map_err(|err| {
            MsError::Config(format!("write code snippet {}: {err}", path.display()))
        })?;

        let cmd = match language {
            "python" | "py" => format!("python3 {filename}"),
            "javascript" | "js" => format!("node {filename}"),
            "bash" | "sh" | "shell" => format!("bash {filename}"),
            "rust" | "rs" => {
                let executable = format!("{stem}{}", std::env::consts::EXE_SUFFIX);
                let invocation = if cfg!(windows) {
                    format!(".\\{executable}")
                } else {
                    format!("./{executable}")
                };
                // One guarded subprocess keeps compilation, execution and pipe
                // draining inside the same timeout and output bounds. `&&`
                // preserves compiler failures and never runs a failed build.
                format!("rustc {filename} -o {executable} && {invocation}")
            }
            _ => {
                return Err(MsError::NotImplemented(format!(
                    "language not supported: {language}"
                )));
            }
        };

        Ok((cmd, path))
    }

    fn execute_command(&mut self, cmd: &str, cwd: Option<&Path>) -> Result<CommandResult> {
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        let shell_arg = if cfg!(windows) { "/C" } else { "-c" };
        let working_dir = cwd.map_or_else(
            || self.workspace.path().to_path_buf(),
            std::path::Path::to_path_buf,
        );

        let mut command = Command::new(shell);
        command.arg(shell_arg).arg(cmd);
        command.current_dir(&working_dir);
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());

        for (key, value) in &self.env {
            command.env(key, value);
        }

        // Safety evaluation happens before this method and may consume the
        // remaining total budget. Never start a command after that deadline.
        let timeout = self
            .deadline
            .map_or(self.config.command_timeout, |deadline| {
                self.config
                    .command_timeout
                    .min(deadline.saturating_duration_since(Instant::now()))
            });
        if timeout.is_zero() {
            return Err(MsError::Timeout(
                "simulation timeout exceeded before command execution".to_string(),
            ));
        }
        let output = execute_with_timeout(&mut command, timeout, self.config.max_output_bytes)?;
        let stdout = truncate_output(&output.stdout, self.config.max_output_bytes);
        let stderr = truncate_output(&output.stderr, self.config.max_output_bytes);

        Ok(CommandResult {
            exit_code: output.status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }

    fn fs_changes(&self) -> Result<FileSystemChanges> {
        let current = self.capture_fs_state()?;
        Ok(self.initial_state.diff(&current))
    }

    fn capture_fs_state(&self) -> Result<FileSystemState> {
        let mut state = FileSystemState::empty();
        for entry in WalkDir::new(self.workspace.path())
            .follow_links(false)
            .into_iter()
            .filter_map(std::result::Result::ok)
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let rel = path
                .strip_prefix(self.workspace.path())
                .unwrap_or(path)
                .to_string_lossy()
                .to_string();
            let content = std::fs::read(path).unwrap_or_default();
            let hash = hash_content(&content);
            state.files.insert(rel, FileInfo { hash });
        }
        Ok(state)
    }
}

struct CommandResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

#[derive(Debug, Clone)]
struct FileSystemState {
    files: HashMap<String, FileInfo>,
}

impl FileSystemState {
    fn empty() -> Self {
        Self {
            files: HashMap::new(),
        }
    }

    fn diff(&self, other: &Self) -> FileSystemChanges {
        let mut created = Vec::new();
        let mut modified = Vec::new();
        let mut deleted = Vec::new();

        for (path, info) in &other.files {
            match self.files.get(path) {
                None => created.push(path.clone()),
                Some(old) if old.hash != info.hash => modified.push(path.clone()),
                _ => {}
            }
        }

        for path in self.files.keys() {
            if !other.files.contains_key(path) {
                deleted.push(path.clone());
            }
        }

        FileSystemChanges {
            created,
            modified,
            deleted,
        }
    }
}

#[derive(Debug, Clone)]
struct FileInfo {
    hash: String,
}

fn extension_for_language(lang: &str) -> &'static str {
    match lang {
        "rust" | "rs" => "rs",
        "python" | "py" => "py",
        "javascript" | "js" => "js",
        "bash" | "sh" | "shell" => "sh",
        _ => "txt",
    }
}

fn execute_with_timeout(
    command: &mut Command,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<std::process::Output> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| MsError::Config("command timeout is too large".into()))?;
    output_until(command, deadline, max_output_bytes).map_err(|error| match error {
        MsError::Timeout(_) => {
            MsError::Timeout(format!("command timed out after {}ms", timeout.as_millis()))
        }
        other => other,
    })
}

fn truncate_output(bytes: &[u8], max: usize) -> String {
    let text = String::from_utf8_lossy(bytes).to_string();
    if text.len() > max {
        let mut end = max;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...[truncated]", &text[..end])
    } else {
        text
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)
        .map_err(|err| MsError::Config(format!("create fixtures dir {}: {err}", dst.display())))?;
    for entry in std::fs::read_dir(src)
        .map_err(|err| MsError::Config(format!("read fixtures dir: {err}")))?
    {
        let entry = entry.map_err(|err| MsError::Config(format!("read fixtures entry: {err}")))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() || (!file_type.is_dir() && !file_type.is_file()) {
            return Err(MsError::ValidationFailed(format!(
                "fixture must be a regular file or directory: {}",
                src_path.display()
            )));
        }
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path).map_err(|err| {
                MsError::Config(format!("copy fixture {}: {err}", src_path.display()))
            })?;
        }
    }
    Ok(())
}

fn hash_content(content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    let digest = hasher.finalize();
    hex::encode(digest)[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::{SkillBlock, SkillSection};

    fn runnable_spec(block_type: BlockType, content: &str) -> SkillSpec {
        let mut spec = SkillSpec::new("test", "Test");
        spec.sections.push(SkillSection {
            id: "setup".to_string(),
            title: "Setup".to_string(),
            blocks: vec![SkillBlock {
                id: "setup-block-1".to_string(),
                block_type,
                content: content.to_string(),
            }],
        });
        spec
    }

    #[test]
    fn parse_code_block_keeps_language_and_body() {
        let blocks = parse_code_blocks("```bash\nls -la\n```").unwrap();
        assert_eq!(
            blocks,
            vec![(Some("bash".to_string()), "ls -la".to_string())]
        );
    }

    #[test]
    fn extract_elements_from_shell_block() {
        let spec = runnable_spec(
            BlockType::Code,
            "```bash\n# comment\nvalue=ready\nfor item in one two; do\n  printf '%s:%s\\n' \"$value\" \"$item\"\ndone\ncat <<'EOF'\n$ keep me\nEOF\n```",
        );
        let dir = TempDir::new().unwrap();
        let elements = extract_elements(&spec, dir.path()).unwrap();
        assert_eq!(elements.len(), 1);
        match &elements[0] {
            SimElement::Command { command, .. } => {
                assert!(command.starts_with("# comment\nvalue=ready\nfor item"));
                assert!(command.contains("\ndone\ncat <<'EOF'\n$ keep me\nEOF"));
                assert!(command.contains("\"$value\" \"$item\""));
            }
            _ => panic!("expected one complete script"),
        }
    }

    #[test]
    fn typed_commands_keep_separate_fences_and_respect_fixture_conditions() {
        let spec = runnable_spec(
            BlockType::Command,
            "::: if file:enabled.flag :::\n````sh\nprintf '```literal```'\n````\n\nObserved context: this is prose.\n\n~~~bash\nprintf second\n~~~\n::: endif :::",
        );
        let dir = TempDir::new().unwrap();
        assert!(extract_elements(&spec, dir.path()).unwrap().is_empty());
        std::fs::write(dir.path().join("enabled.flag"), "").unwrap();
        let elements = extract_elements(&spec, dir.path()).unwrap();
        assert_eq!(elements.len(), 2);
        match &elements[0] {
            SimElement::Command { command, .. } => {
                assert_eq!(command, "printf '```literal```'");
            }
            _ => panic!("expected first fenced command"),
        }
        match &elements[1] {
            SimElement::Command { command, .. } => assert_eq!(command, "printf second"),
            _ => panic!("expected second fenced command"),
        }
    }

    #[test]
    fn malformed_fences_are_rejected_before_execution() {
        let spec = runnable_spec(BlockType::Command, "```sh\nprintf must-not-run");
        let dir = TempDir::new().unwrap();
        assert!(extract_elements(&spec, dir.path()).is_err());
    }

    fn execute_snippet(
        sandbox: &mut SimulationSandbox,
        language: &str,
        code: &str,
    ) -> Result<CommandResult> {
        let (command, path) = sandbox.prepare_code(language, code)?;
        sandbox.guard_command(&command)?;
        sandbox.execute_command(&command, path.parent())
    }

    #[test]
    fn rust_snippets_execute_in_the_workspace_and_preserve_both_streams() {
        let mut sandbox = SimulationSandbox::new(SimulationConfig::default()).unwrap();
        sandbox.workspace = tempfile::Builder::new()
            .prefix("rust simulation's $workspace ")
            .tempdir()
            .unwrap();
        std::fs::write(
            sandbox.workspace.path().join("fixture.txt"),
            "fixture input",
        )
        .unwrap();
        let result = execute_snippet(
            &mut sandbox,
            "rust",
            r#"fn main() {
                let unused_variable = 1;
                assert_eq!(std::fs::read_to_string("fixture.txt").unwrap(), "fixture input");
                std::fs::write("runtime-result.txt", "executed").unwrap();
                println!("RUST_RUNTIME_STDOUT");
                eprintln!("RUST_RUNTIME_STDERR");
            }"#,
        )
        .unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        assert_eq!(result.stdout.trim(), "RUST_RUNTIME_STDOUT");
        assert!(
            result.stderr.contains("unused_variable"),
            "{}",
            result.stderr
        );
        assert!(
            result.stderr.contains("RUST_RUNTIME_STDERR"),
            "{}",
            result.stderr
        );
        assert_eq!(
            std::fs::read_to_string(sandbox.workspace.path().join("runtime-result.txt")).unwrap(),
            "executed"
        );
        assert!(
            sandbox
                .fs_changes()
                .unwrap()
                .created
                .contains(&"runtime-result.txt".into())
        );
    }

    #[test]
    fn rust_snippets_fail_on_runtime_panics_and_do_not_run_failed_builds() {
        let mut sandbox = SimulationSandbox::new(SimulationConfig::default()).unwrap();
        let runtime = execute_snippet(
            &mut sandbox,
            "rs",
            r#"fn main() {
                println!("REACHED_RUNTIME_ASSERTION");
                panic!("RUST_RUNTIME_FAILURE");
            }"#,
        )
        .unwrap();
        assert_ne!(
            runtime.exit_code, 0,
            "a compiled panic must fail simulation"
        );
        assert!(runtime.stdout.contains("REACHED_RUNTIME_ASSERTION"));
        assert!(runtime.stderr.contains("RUST_RUNTIME_FAILURE"));

        let compiler = execute_snippet(
            &mut sandbox,
            "rust",
            r#"fn main() {
                std::fs::write("failed-build-ran.txt", "incorrect").unwrap();
                nonexistent_simulation_function();
            }"#,
        )
        .unwrap();
        assert_ne!(compiler.exit_code, 0);
        assert!(compiler.stderr.contains("nonexistent_simulation_function"));
        assert!(
            !sandbox
                .workspace
                .path()
                .join("failed-build-ran.txt")
                .exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rust_snippets_keep_the_compiled_program_inside_the_simulation_deadline() {
        use std::os::unix::fs::PermissionsExt;

        let mut sandbox = SimulationSandbox::new(SimulationConfig::default()).unwrap();
        let tools = sandbox.workspace.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        let compiler = tools.join("rustc");
        // A deterministic compiler fixture avoids depending on rustc speed.
        // Its output enters a nonterminating runtime phase, so compilation
        // success alone cannot satisfy this test or restart the total budget.
        std::fs::write(
            &compiler,
            "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    -o) output=\"$2\"; shift 2;;\n    *) shift;;\n  esac\ndone\ncat > \"$output\" <<'EOF'\n#!/bin/sh\nprintf running > runtime-started\nwhile :; do sleep 1; done\nEOF\nchmod +x \"$output\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o755)).unwrap();
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&inherited)))
                .unwrap();
        sandbox
            .env
            .insert("PATH".into(), path.to_string_lossy().into());
        let start = Instant::now();
        sandbox.deadline = Some(start + Duration::from_secs(2));
        let error = execute_snippet(&mut sandbox, "rust", "fn main() {}")
            .err()
            .expect("the compiled program must remain subject to the total deadline");
        assert!(matches!(error, MsError::Timeout(_)), "{error}");
        assert!(sandbox.workspace.path().join("runtime-started").exists());
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn captured_output_is_bounded_while_the_pipe_is_drained() {
        let mut input = std::io::Cursor::new(vec![b'x'; 100_000]);
        let bytes = capture_bounded(&mut input, 8).unwrap();
        assert_eq!(input.position(), 100_000);
        assert_eq!(bytes.len(), 9);
        assert_eq!(truncate_output(&bytes, 8), "xxxxxxxx...[truncated]");
    }

    #[test]
    fn fixtures_cannot_replace_a_committed_companion() {
        let package = TempDir::new().unwrap();
        std::fs::create_dir(package.path().join("scripts")).unwrap();
        std::fs::write(package.path().join("SKILL.md"), "# Package\n").unwrap();
        std::fs::write(package.path().join("scripts/check.sh"), "printf original").unwrap();
        let snapshot = crate::core::assets::discover(&package.path().join("SKILL.md")).unwrap();
        let mut sandbox = SimulationSandbox::new(SimulationConfig::default()).unwrap();
        sandbox.setup_fixtures(package.path()).unwrap();
        let error = sandbox.setup_assets(&snapshot).unwrap_err().to_string();
        assert!(error.contains("fixture conflicts with packaged companion"));
    }

    #[cfg(unix)]
    #[test]
    fn background_pipe_holders_cannot_escape_the_command_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5 & exit 0"]);
        command.stdin(Stdio::null());
        let start = Instant::now();
        let error =
            execute_with_timeout(&mut command, Duration::from_millis(80), 1024).unwrap_err();
        assert!(matches!(error, MsError::Timeout(_)), "{error}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn successful_commands_do_not_leave_background_writers_running() {
        let dir = TempDir::new().unwrap();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "(sleep 1; printf escaped > late-marker) >/dev/null 2>&1 & exit 0",
        ]);
        command.current_dir(dir.path()).stdin(Stdio::null());
        let output = execute_with_timeout(&mut command, Duration::from_secs(3), 1024).unwrap();
        assert!(output.status.success());
        std::thread::sleep(Duration::from_millis(1200));
        assert!(
            !dir.path().join("late-marker").exists(),
            "the completed command left a background writer in the workspace"
        );
    }

    #[cfg(unix)]
    #[test]
    fn noisy_commands_finish_with_bounded_stdout_and_complete_stderr() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%0100000d' 0; printf diagnosis >&2"]);
        command.stdin(Stdio::null());
        let output = execute_with_timeout(&mut command, Duration::from_secs(5), 16).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 17);
        assert_eq!(output.stderr.as_slice(), b"diagnosis");
    }

    #[cfg(unix)]
    #[test]
    fn fixture_symlinks_do_not_copy_external_files() {
        let fixtures = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let secret = outside.path().join("private.txt");
        std::fs::write(&secret, "must not be copied").unwrap();
        std::os::unix::fs::symlink(&secret, fixtures.path().join("escaped.txt")).unwrap();
        let mut sandbox = SimulationSandbox::new(SimulationConfig::default()).unwrap();
        assert!(sandbox.setup_fixtures(fixtures.path()).is_err());
        assert!(!sandbox.workspace.path().join("escaped.txt").exists());
    }
}
