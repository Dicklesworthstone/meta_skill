//! ms setup - Zero-config agent integration
//!
//! Automatically detects installed AI coding agents and configures
//! ms integration for each of them.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{Args, CommandFactory};
use clap_complete::{Shell, generate};
use colored::Colorize;
use serde::Serialize;
use tracing::{debug, info};

use crate::agent_detection::{
    AgentDetectionService, AgentType, DetectedAgent, DetectionSummary, IntegrationStatus,
};
use crate::app::AppContext;
use crate::cli::output::{OutputFormat, emit_json, robot_ok};
use crate::error::{MsError, Result};
#[cfg(test)]
use crate::skill_md::SkillMdGenerator;

/// Setup command arguments.
#[derive(Args, Debug)]
pub struct SetupArgs {
    /// Only detect agents, do not configure
    #[arg(long)]
    pub detect_only: bool,

    /// Show current integration status
    #[arg(long)]
    pub status: bool,

    /// Remove ms integrations
    #[arg(long)]
    pub uninstall: bool,

    /// Overwrite existing configurations
    #[arg(long)]
    pub force: bool,

    /// Show what would be done without doing it
    #[arg(long)]
    pub dry_run: bool,

    /// Generate shell completions only
    #[arg(long)]
    pub completions: bool,

    /// Shell to generate completions for (bash, zsh, fish)
    #[arg(long, value_enum)]
    pub shell: Option<Shell>,

    // Agent-specific flags
    /// Configure Claude Code only
    #[arg(long)]
    pub claude_code: bool,

    /// Configure Codex only
    #[arg(long)]
    pub codex: bool,

    /// Configure Gemini CLI only
    #[arg(long)]
    pub gemini_cli: bool,

    /// Configure Cursor only
    #[arg(long)]
    pub cursor: bool,

    /// Configure Aider only
    #[arg(long)]
    pub aider: bool,
}

impl SetupArgs {
    /// Get the specific agent type if one was requested.
    fn specific_agent(&self) -> Option<AgentType> {
        if self.claude_code {
            Some(AgentType::ClaudeCode)
        } else if self.codex {
            Some(AgentType::Codex)
        } else if self.gemini_cli {
            Some(AgentType::GeminiCli)
        } else if self.cursor {
            Some(AgentType::Cursor)
        } else if self.aider {
            Some(AgentType::Aider)
        } else {
            None
        }
    }
}

/// Type of setup action.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupActionType {
    /// Create SKILL.md in project
    CreateSkillMd,
    /// Configure shell completion hook
    ConfigureShellHook,
    /// Configure MCP server for agent
    ConfigureMcpServer,
    /// Create agent-specific config
    CreateAgentConfig,
    /// Update .ms/ directory
    UpdateProjectMarker,
    /// Generate shell tab completions
    GenerateCompletions,
    /// Install pre-commit hook
    InstallPreCommitHook,
}

/// Status of a setup action.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    /// Action is pending
    Pending,
    /// Would create (dry-run)
    WouldCreate,
    /// Would update (dry-run with existing)
    WouldUpdate,
    /// Successfully created
    Created,
    /// Successfully updated
    Updated,
    /// Skipped (already configured)
    Skipped,
    /// Failed with error
    Failed(String),
}

/// A single setup action.
#[derive(Debug, Clone, Serialize)]
pub struct SetupAction {
    /// Agent this action is for (if applicable)
    pub agent: Option<AgentType>,
    /// Type of action
    pub action_type: SetupActionType,
    /// Target path for the action
    pub target_path: PathBuf,
    /// Status of the action
    pub status: ActionStatus,
    /// Human-readable description
    pub description: String,
}

impl SetupAction {
    fn new(
        action_type: SetupActionType,
        target_path: PathBuf,
        description: impl Into<String>,
    ) -> Self {
        Self {
            agent: None,
            action_type,
            target_path,
            status: ActionStatus::Pending,
            description: description.into(),
        }
    }

    fn with_agent(mut self, agent: AgentType) -> Self {
        self.agent = Some(agent);
        self
    }

    fn with_status(mut self, status: ActionStatus) -> Self {
        self.status = status;
        self
    }
}

/// Complete setup report.
#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    /// Agents that were detected
    pub detected_agents: Vec<DetectedAgent>,
    /// Actions that were taken/planned
    pub actions_taken: Vec<SetupAction>,
    /// Summary statistics
    pub summary: SetupSummary,
    /// Suggested next steps
    pub next_steps: Vec<String>,
}

/// Summary of setup actions.
#[derive(Debug, Clone, Serialize)]
pub struct SetupSummary {
    /// Number of agents configured
    pub agents_configured: usize,
    /// Number of files created
    pub files_created: usize,
    /// Number of files updated
    pub files_updated: usize,
    /// Whether completions were installed
    pub completions_installed: bool,
    /// Whether pre-commit hook was installed
    pub hooks_installed: bool,
    /// Number of errors
    pub errors: usize,
}

impl SetupSummary {
    fn from_actions(actions: &[SetupAction]) -> Self {
        let files_created = actions
            .iter()
            .filter(|a| matches!(a.status, ActionStatus::Created))
            .count();
        let files_updated = actions
            .iter()
            .filter(|a| matches!(a.status, ActionStatus::Updated))
            .count();
        let completions_installed = actions.iter().any(|a| {
            matches!(a.action_type, SetupActionType::GenerateCompletions)
                && matches!(a.status, ActionStatus::Created)
        });
        let hooks_installed = actions.iter().any(|a| {
            matches!(a.action_type, SetupActionType::InstallPreCommitHook)
                && matches!(a.status, ActionStatus::Created)
        });
        let errors = actions
            .iter()
            .filter(|a| matches!(a.status, ActionStatus::Failed(_)))
            .count();
        let agents_configured = actions
            .iter()
            .filter(|a| {
                a.agent.is_some()
                    && matches!(a.status, ActionStatus::Created | ActionStatus::Updated)
            })
            .map(|a| a.agent)
            .collect::<std::collections::HashSet<_>>()
            .len();

        Self {
            agents_configured,
            files_created,
            files_updated,
            completions_installed,
            hooks_installed,
            errors,
        }
    }
}

/// Run the setup command.
pub fn run(ctx: &AppContext, args: &SetupArgs) -> Result<()> {
    let format = ctx.output_format;

    // Handle status check
    if args.status {
        return run_status(format);
    }

    // Handle completions-only mode
    if args.completions {
        return run_completions_only(format, args);
    }

    // Handle uninstall
    if args.uninstall {
        return run_uninstall(format, args);
    }

    // Main setup flow
    run_setup(ctx, format, args)
}

/// Show current integration status.
fn run_status(format: OutputFormat) -> Result<()> {
    info!("Checking agent integration status");

    let service = AgentDetectionService::new();
    let summary = service.summary();
    let agents = service.detect_all();

    if format == OutputFormat::Human {
        println!("{}", "Agent Integration Status".bold());
        println!();

        if !summary.has_agents() {
            println!("No AI coding agents detected.");
            println!();
            println!("Supported agents:");
            for agent in service.supported_agents() {
                println!("  - {}", agent.display_name());
            }
        } else {
            println!(
                "Found {} agent{}:",
                summary.total_detected,
                if summary.total_detected == 1 { "" } else { "s" }
            );
            println!();

            for agent in &agents {
                let status_icon = match agent.integration_status {
                    IntegrationStatus::FullyConfigured => "✓".green(),
                    IntegrationStatus::PartiallyConfigured => "◐".yellow(),
                    IntegrationStatus::Outdated => "!".yellow(),
                    IntegrationStatus::NotConfigured => "○".dimmed(),
                };

                let version_str = agent
                    .version
                    .as_ref()
                    .map(|v| format!(" v{}", v))
                    .unwrap_or_default();

                println!(
                    "  {} {}{} - {:?}",
                    status_icon,
                    agent.agent_type.display_name(),
                    version_str,
                    agent.integration_status
                );
            }

            println!();
            if !summary.all_configured() {
                println!(
                    "{} Run {} to configure all agents",
                    "→".cyan(),
                    "ms setup".bold()
                );
            } else {
                println!("{} All agents fully configured", "✓".green());
            }
        }
    } else {
        let integration_paths: Vec<serde_json::Value> = service
            .get_all_integration_paths()
            .into_iter()
            .map(|(agent, paths)| {
                serde_json::json!({
                    "agent": agent.display_name(),
                    "paths": paths.into_iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                })
            })
            .collect();
        emit_json(&robot_ok(serde_json::json!({
            "agents": agents,
            "summary": summary,
            "integration_paths": integration_paths,
        })))?;
    }

    Ok(())
}

/// Generate shell completions only.
fn run_completions_only(format: OutputFormat, args: &SetupArgs) -> Result<()> {
    info!("Generating shell completions");

    let shell = args.shell.or_else(detect_user_shell);

    let Some(shell) = shell else {
        return Err(MsError::Config(
            "Could not detect shell. Use --shell to specify.".into(),
        ));
    };

    let actions = vec![setup_shell_completions(shell, args.dry_run)?];
    let summary = SetupSummary::from_actions(&actions);

    if format == OutputFormat::Human {
        for action in &actions {
            print_action(action);
        }
        println!();
        if summary.completions_installed {
            println!(
                "{} Shell completions installed for {:?}",
                "✓".green(),
                shell
            );
        }
    } else {
        emit_json(&robot_ok(serde_json::json!({
            "actions": actions,
            "summary": summary,
        })))?;
    }

    Ok(())
}

/// Remove ms integrations.
fn run_uninstall(format: OutputFormat, args: &SetupArgs) -> Result<()> {
    info!("Removing ms integrations");

    let mut actions = Vec::new();

    // Remove SKILL.md if present
    let project_root = std::env::current_dir()?;
    let skill_md = project_root.join("SKILL.md");

    if skill_md.exists() {
        if args.dry_run {
            actions.push(
                SetupAction::new(SetupActionType::CreateSkillMd, skill_md, "Remove SKILL.md")
                    .with_status(ActionStatus::WouldUpdate),
            );
        } else {
            fs::remove_file(&skill_md)?;
            actions.push(
                SetupAction::new(SetupActionType::CreateSkillMd, skill_md, "Removed SKILL.md")
                    .with_status(ActionStatus::Updated),
            );
        }
    }

    // Remove pre-commit hook if present
    let git_hook = project_root.join(".git/hooks/pre-commit");
    if git_hook.exists() {
        let content = fs::read_to_string(&git_hook).unwrap_or_default();
        if content.contains("ms pre-commit") {
            if args.dry_run {
                actions.push(
                    SetupAction::new(
                        SetupActionType::InstallPreCommitHook,
                        git_hook,
                        "Remove ms pre-commit hook",
                    )
                    .with_status(ActionStatus::WouldUpdate),
                );
            } else {
                fs::remove_file(&git_hook)?;
                actions.push(
                    SetupAction::new(
                        SetupActionType::InstallPreCommitHook,
                        git_hook,
                        "Removed ms pre-commit hook",
                    )
                    .with_status(ActionStatus::Updated),
                );
            }
        }
    }

    if format == OutputFormat::Human {
        if actions.is_empty() {
            println!("No ms integrations found to remove.");
        } else {
            for action in &actions {
                print_action(action);
            }
            println!();
            println!("{} ms integrations removed", "✓".green());
        }
    } else {
        emit_json(&robot_ok(serde_json::json!({
            "actions": actions,
            "uninstalled": !actions.is_empty(),
        })))?;
    }

    Ok(())
}

/// Main setup flow.
fn run_setup(_ctx: &AppContext, format: OutputFormat, args: &SetupArgs) -> Result<()> {
    info!("Running ms setup");

    // Detect agents
    let service = AgentDetectionService::new();
    let detected_agents = if let Some(specific) = args.specific_agent() {
        service
            .detect_by_type(specific)
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        service.detect_all()
    };

    let detection_summary = DetectionSummary::from_agents(&detected_agents);

    // Early return for detect-only mode
    if args.detect_only {
        if format == OutputFormat::Human {
            println!("{}", "Detected Agents".bold());
            println!();
            if detected_agents.is_empty() {
                println!("No AI coding agents detected.");
            } else {
                for agent in &detected_agents {
                    let version = agent.version.as_deref().unwrap_or("unknown");
                    println!(
                        "  {} {} (v{}) via {}",
                        "•".cyan(),
                        agent.agent_type.display_name(),
                        version,
                        agent.detected_via
                    );
                }
            }
        } else {
            emit_json(&robot_ok(serde_json::json!({
                "detected_agents": detected_agents,
                "summary": detection_summary,
            })))?;
        }
        return Ok(());
    }

    // Collect setup actions
    let mut actions = Vec::new();
    let project_root = std::env::current_dir()?;

    // 1. Create SKILL.md
    let skill_md_action = setup_skill_md(&project_root, args)?;
    actions.push(skill_md_action);

    // 2. Install shell completions
    if let Some(shell) = detect_user_shell() {
        let completions_action = setup_shell_completions(shell, args.dry_run)?;
        actions.push(completions_action);
    }

    // 3. Install pre-commit hook if in git repo
    if crate::utils::git::is_repo(&project_root) {
        if let Ok(Some(branch)) = crate::utils::git::current_branch() {
            debug!(branch = %branch, "Detected active git branch during setup");
        }
        let hook_action = setup_pre_commit_hook(&project_root, args.dry_run)?;
        actions.push(hook_action);
    }

    // 4. Agent-specific setup
    for agent in &detected_agents {
        if agent.integration_status.needs_configuration() || args.force {
            let agent_actions = setup_agent(agent, &project_root, args)?;
            actions.extend(agent_actions);
        }
    }

    // Build summary
    let summary = SetupSummary::from_actions(&actions);

    // Generate next steps
    let mut next_steps = Vec::new();
    if summary.errors > 0 {
        next_steps.push("Review errors above and fix any issues".to_string());
    }
    if !detected_agents.is_empty() && summary.agents_configured == 0 {
        next_steps.push("Run 'ms setup --force' to reconfigure agents".to_string());
    }
    if summary.completions_installed {
        next_steps.push("Restart your shell to enable completions".to_string());
    }
    if actions
        .iter()
        .any(|a| matches!(a.action_type, SetupActionType::CreateSkillMd))
    {
        next_steps.push("Commit SKILL.md to your repository".to_string());
    }

    // Create report
    let report = SetupReport {
        detected_agents,
        actions_taken: actions,
        summary,
        next_steps,
    };

    let failures: Vec<String> = report
        .actions_taken
        .iter()
        .filter_map(|action| match &action.status {
            ActionStatus::Failed(reason) => Some(reason.clone()),
            _ => None,
        })
        .collect();

    // Output
    if format == OutputFormat::Human {
        print_setup_report(&report, args.dry_run);
    } else if failures.is_empty() {
        emit_json(&robot_ok(report))?;
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(MsError::Config(failures.join("; ")))
    }
}

/// Setup SKILL.md file.
fn setup_skill_md(project_root: &Path, args: &SetupArgs) -> Result<SetupAction> {
    let skill_md_path = project_root.join("SKILL.md");

    // Check if exists and not forcing
    if skill_md_path.exists() && !args.force {
        return Ok(SetupAction::new(
            SetupActionType::CreateSkillMd,
            skill_md_path,
            "SKILL.md already exists",
        )
        .with_status(ActionStatus::Skipped));
    }

    let status = if args.dry_run {
        if skill_md_path.exists() {
            ActionStatus::WouldUpdate
        } else {
            ActionStatus::WouldCreate
        }
    } else {
        let path = crate::skill_md::generate_skill_md_for_project(project_root)?;
        debug!(path = %path.display(), "Generated SKILL.md for project");
        ActionStatus::Created
    };

    Ok(SetupAction::new(
        SetupActionType::CreateSkillMd,
        skill_md_path,
        "Generate SKILL.md for AI agent discovery",
    )
    .with_status(status))
}

/// Setup shell completions.
fn setup_shell_completions(shell: Shell, dry_run: bool) -> Result<SetupAction> {
    let completions_dir = match shell {
        Shell::Bash => dirs::home_dir().map(|h| h.join(".local/share/bash-completion/completions")),
        Shell::Zsh => dirs::home_dir().map(|h| h.join(".zfunc")),
        Shell::Fish => dirs::config_dir().map(|c| c.join("fish/completions")),
        _ => None,
    };

    let Some(dir) = completions_dir else {
        return Ok(SetupAction::new(
            SetupActionType::GenerateCompletions,
            PathBuf::new(),
            format!("No standard completions directory for {:?}", shell),
        )
        .with_status(ActionStatus::Skipped));
    };

    let filename = match shell {
        Shell::Bash => "ms.bash",
        Shell::Zsh => "_ms",
        Shell::Fish => "ms.fish",
        _ => "ms",
    };

    let target_path = dir.join(filename);

    if dry_run {
        return Ok(SetupAction::new(
            SetupActionType::GenerateCompletions,
            target_path,
            format!("Generate {:?} completions", shell),
        )
        .with_status(ActionStatus::WouldCreate));
    }

    // Generate completions
    fs::create_dir_all(&dir)?;
    let mut file = fs::File::create(&target_path)?;
    let mut cmd = crate::cli::Cli::command();
    generate(shell, &mut cmd, "ms", &mut file);

    Ok(SetupAction::new(
        SetupActionType::GenerateCompletions,
        target_path,
        format!("Generated {:?} completions", shell),
    )
    .with_status(ActionStatus::Created))
}

/// Setup pre-commit hook.
fn setup_pre_commit_hook(project_root: &Path, dry_run: bool) -> Result<SetupAction> {
    let git_dir = project_root.join(".git");
    if !git_dir.exists() {
        return Ok(SetupAction::new(
            SetupActionType::InstallPreCommitHook,
            PathBuf::new(),
            "Not a git repository",
        )
        .with_status(ActionStatus::Skipped));
    }

    let hooks_dir = git_dir.join("hooks");
    let pre_commit = hooks_dir.join("pre-commit");

    // Check if hook already exists with our content
    if pre_commit.exists() {
        let content = fs::read_to_string(&pre_commit).unwrap_or_default();
        if content.contains("ms pre-commit") {
            return Ok(SetupAction::new(
                SetupActionType::InstallPreCommitHook,
                pre_commit,
                "ms pre-commit hook already installed",
            )
            .with_status(ActionStatus::Skipped));
        }
    }

    if dry_run {
        return Ok(SetupAction::new(
            SetupActionType::InstallPreCommitHook,
            pre_commit,
            "Install ms pre-commit hook",
        )
        .with_status(ActionStatus::WouldCreate));
    }

    fs::create_dir_all(&hooks_dir)?;

    let hook_content = r#"#!/bin/bash
# ms pre-commit hook - validates skills and runs UBS
exec ms pre-commit "$@"
"#;

    fs::write(&pre_commit, hook_content)?;

    // Make executable on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&pre_commit, fs::Permissions::from_mode(0o755))?;
    }

    Ok(SetupAction::new(
        SetupActionType::InstallPreCommitHook,
        pre_commit,
        "Installed ms pre-commit hook",
    )
    .with_status(ActionStatus::Created))
}

/// Setup agent-specific configuration.
fn setup_agent(
    agent: &DetectedAgent,
    _project_root: &Path,
    args: &SetupArgs,
) -> Result<Vec<SetupAction>> {
    let mut actions = Vec::new();

    debug!(agent = ?agent.agent_type, "Setting up agent");

    // Keep the path that was actually detected (including custom config homes).
    if let Some(config_path) = &agent.config_path {
        actions.push(setup_agent_config(agent.agent_type, config_path, args)?);
        return Ok(actions);
    }

    // Binary-only detection still has a native configuration destination.
    let service = AgentDetectionService::new();
    let detector = service.get_detector(agent.agent_type);

    if let Some(detector) = detector {
        if let Some(config_path) = detector.get_config_path() {
            let action = setup_agent_config(agent.agent_type, &config_path, args)?;
            actions.push(action);
        }
    }

    Ok(actions)
}

/// Setup agent configuration file.
fn setup_agent_config(
    agent_type: AgentType,
    config_path: &Path,
    args: &SetupArgs,
) -> Result<SetupAction> {
    let action = SetupAction::new(
        SetupActionType::ConfigureMcpServer,
        config_path.to_path_buf(),
        format!("Configure MCP server for {}", agent_type.display_name()),
    )
    .with_agent(agent_type);

    let existed = config_path.try_exists()?;
    let is_json = config_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    if !is_json && agent_type != AgentType::Codex {
        return Ok(action.with_status(ActionStatus::Skipped));
    }
    let rendered = if agent_type == AgentType::Codex {
        prepare_codex_config(config_path, existed, args.force)
    } else {
        prepare_json_config(config_path, existed, args.force)
    };
    let content = match rendered {
        Ok(Some(content)) => content,
        Ok(None) => {
            return Ok(SetupAction {
                description: format!(
                    "Keep existing ms MCP entry for {} (use --force to replace)",
                    agent_type.display_name()
                ),
                ..action
            }
            .with_status(ActionStatus::Skipped));
        }
        Err(reason) => return Ok(action.with_status(ActionStatus::Failed(reason))),
    };

    let status = if args.dry_run {
        if existed {
            ActionStatus::WouldUpdate
        } else {
            ActionStatus::WouldCreate
        }
    } else {
        write_agent_config(config_path, &content, existed)?;
        if existed {
            ActionStatus::Updated
        } else {
            ActionStatus::Created
        }
    };

    Ok(action.with_status(status))
}

fn prepare_json_config(
    config_path: &Path,
    existed: bool,
    force: bool,
) -> std::result::Result<Option<String>, String> {
    let mut root = if existed {
        read_agent_config(config_path)?
    } else {
        serde_json::json!({})
    };
    let servers = root
        .as_object_mut()
        .expect("validated configuration object")
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .expect("validated MCP server object");
    if servers.contains_key("ms") && !force {
        return Ok(None);
    }
    servers.insert(
        "ms".to_string(),
        serde_json::json!({ "command": "ms", "args": ["mcp", "serve"] }),
    );
    serde_json::to_string_pretty(&root)
        .map(|content| Some(format!("{content}\n")))
        .map_err(|err| format!("serialize {}: {err}", config_path.display()))
}

/// Codex uses TOML, with a snake_case `mcp_servers` table. Edit its syntax tree
/// so adding a server retains comments, model settings, profiles and other servers.
fn prepare_codex_config(
    config_path: &Path,
    existed: bool,
    force: bool,
) -> std::result::Result<Option<String>, String> {
    let raw = if existed {
        fs::read_to_string(config_path)
            .map_err(|err| format!("cannot read {}: {err}", config_path.display()))?
    } else {
        String::new()
    };
    let mut document = raw.parse::<toml_edit::DocumentMut>().map_err(|err| {
        // Do not include the source snippet: agent configuration can hold secrets.
        format!(
            "{} is not valid TOML: {}",
            config_path.display(),
            err.message()
        )
    })?;
    if !document.contains_key("mcp_servers") {
        let mut servers = toml_edit::Table::new();
        servers.set_implicit(true);
        document.insert("mcp_servers", toml_edit::Item::Table(servers));
    }
    let servers = document.get_mut("mcp_servers").expect("inserted table");
    let table = servers.as_table_like().ok_or_else(|| {
        format!(
            "mcp_servers in {} is not a TOML table",
            config_path.display()
        )
    })?;
    if table.contains_key("ms") && !force {
        return Ok(None);
    }
    let mut server = toml_edit::Table::new();
    server.insert("command", toml_edit::value("ms"));
    let mut command_args = toml_edit::Array::new();
    command_args.push("mcp");
    command_args.push("serve");
    server.insert("args", toml_edit::value(command_args));
    if let Some(inline) = servers.as_inline_table_mut() {
        inline.insert(
            "ms",
            toml_edit::Value::InlineTable(server.into_inline_table()),
        );
    } else {
        servers
            .as_table_mut()
            .expect("validated non-inline table")
            .insert("ms", toml_edit::Item::Table(server));
    }
    Ok(Some(document.to_string()))
}

/// Replace a complete, validated document atomically. Preserve an existing
/// config's permissions and symlink destination; new files remain private.
fn write_agent_config(config_path: &Path, content: &str, existed: bool) -> Result<()> {
    let target = if existed {
        config_path.canonicalize()?
    } else {
        std::path::absolute(config_path)?
    };
    let parent = target
        .parent()
        .ok_or_else(|| MsError::Config("agent config needs a parent directory".into()))?;
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    if existed {
        staged
            .as_file()
            .set_permissions(fs::metadata(&target)?.permissions())?;
    }
    staged.write_all(content.as_bytes())?;
    staged.as_file().sync_all()?;
    staged
        .persist(&target)
        .map_err(|err| MsError::Io(err.error))?;
    Ok(())
}

/// Read an agent's JSON config, refusing any file `ms` could not write back intact. The
/// file belongs to the agent, so a parse failure must never read as an empty config.
fn read_agent_config(config_path: &Path) -> std::result::Result<serde_json::Value, String> {
    let path = config_path.display();
    let raw =
        fs::read_to_string(config_path).map_err(|err| format!("cannot read {path}: {err}"))?;
    let root: serde_json::Value =
        serde_json::from_str(&raw).map_err(|err| format!("{path} is not valid JSON: {err}"))?;
    if !root.is_object() {
        return Err(format!("{path} is not a JSON object"));
    }
    if root.get("mcpServers").is_some_and(|s| !s.is_object()) {
        return Err(format!("mcpServers in {path} is not a JSON object"));
    }
    Ok(root)
}

/// Detect the user's shell.
fn detect_user_shell() -> Option<Shell> {
    std::env::var("SHELL").ok().and_then(|s| {
        if s.contains("bash") {
            Some(Shell::Bash)
        } else if s.contains("zsh") {
            Some(Shell::Zsh)
        } else if s.contains("fish") {
            Some(Shell::Fish)
        } else {
            None
        }
    })
}

/// Print a setup action in human format.
fn print_action(action: &SetupAction) {
    let icon = match &action.status {
        ActionStatus::Created => "✓".green(),
        ActionStatus::Updated => "↺".blue(),
        ActionStatus::WouldCreate => "○".yellow(),
        ActionStatus::WouldUpdate => "○".yellow(),
        ActionStatus::Skipped => "-".dimmed(),
        ActionStatus::Failed(_) => "✗".red(),
        ActionStatus::Pending => "?".dimmed(),
    };

    let agent_str = action
        .agent
        .map(|a| format!("[{}] ", a.display_name()))
        .unwrap_or_default();

    println!("  {} {}{}", icon, agent_str, action.description);

    if let ActionStatus::Failed(err) = &action.status {
        println!("    {}", err.red());
    }

    if !action.target_path.as_os_str().is_empty() {
        println!(
            "    → {}",
            action.target_path.display().to_string().dimmed()
        );
    }
}

/// Print the complete setup report.
fn print_setup_report(report: &SetupReport, dry_run: bool) {
    if dry_run {
        println!("{}", "Setup (dry run)".bold());
    } else {
        println!("{}", "Setup".bold());
    }
    println!();

    // Detected agents
    println!("{}:", "Detected Agents".bold());
    if report.detected_agents.is_empty() {
        println!("  No AI coding agents detected");
    } else {
        for agent in &report.detected_agents {
            let version = agent.version.as_deref().unwrap_or("unknown");
            let status_icon = match agent.integration_status {
                IntegrationStatus::FullyConfigured => "✓".green(),
                IntegrationStatus::PartiallyConfigured => "◐".yellow(),
                IntegrationStatus::Outdated => "!".yellow(),
                IntegrationStatus::NotConfigured => "○".dimmed(),
            };
            println!(
                "  {} {} v{} ({:?})",
                status_icon,
                agent.agent_type.display_name(),
                version,
                agent.integration_status
            );
        }
    }
    println!();

    // Actions
    println!("{}:", "Actions".bold());
    if report.actions_taken.is_empty() {
        println!("  No actions to perform");
    } else {
        for action in &report.actions_taken {
            print_action(action);
        }
    }
    println!();

    // Summary
    let s = &report.summary;
    println!(
        "{}: {} created, {} updated, {} skipped, {} errors",
        "Summary".bold(),
        s.files_created,
        s.files_updated,
        report
            .actions_taken
            .iter()
            .filter(|a| matches!(a.status, ActionStatus::Skipped))
            .count(),
        s.errors
    );

    // Next steps
    if !report.next_steps.is_empty() {
        println!();
        println!("{}:", "Next Steps".bold());
        for step in &report.next_steps {
            println!("  → {}", step);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_skill_md_generator_contains_version() {
        let generator = SkillMdGenerator::new();
        let content = generator.generate();
        assert!(content.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn test_skill_md_generator_structure() {
        let generator = SkillMdGenerator::new();
        let content = generator.generate();
        assert!(content.starts_with("# ms"));
        assert!(content.contains("## Capabilities"));
        assert!(content.contains("## MCP Server"));
    }

    #[test]
    fn test_detect_user_shell() {
        // This test depends on environment
        let _ = detect_user_shell();
    }

    fn setup_args() -> SetupArgs {
        SetupArgs {
            detect_only: false,
            status: false,
            uninstall: false,
            force: false,
            dry_run: false,
            completions: false,
            shell: None,
            claude_code: false,
            codex: false,
            gemini_cli: false,
            cursor: false,
            aider: false,
        }
    }

    #[test]
    fn setup_codex_preserves_native_configuration_and_is_idempotent() {
        let temp = TempDir::new().unwrap();
        let config = temp.path().join("config.toml");
        let original = "# keep my model settings\nmodel = 'example'\n\n\
            [profiles.review]\nmodel_reasoning_effort = 'high'\n\n\
            [mcp_servers.docs]\nurl = 'https://example.com/mcp' # keep this comment\n";
        fs::write(&config, original).unwrap();
        let action = setup_agent_config(AgentType::Codex, &config, &setup_args()).unwrap();
        assert!(matches!(action.status, ActionStatus::Updated));
        let updated = fs::read_to_string(&config).unwrap();
        assert!(
            updated.starts_with(original),
            "unrelated TOML must be preserved"
        );
        let value: toml::Value = toml::from_str(&updated).unwrap();
        assert_eq!(value["mcp_servers"]["ms"]["command"].as_str(), Some("ms"));
        assert_eq!(
            value["mcp_servers"]["ms"]["args"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            value["profiles"]["review"]["model_reasoning_effort"].as_str(),
            Some("high")
        );

        let again = setup_agent_config(AgentType::Codex, &config, &setup_args()).unwrap();
        assert!(matches!(again.status, ActionStatus::Skipped));
        assert_eq!(fs::read_to_string(&config).unwrap(), updated);
        let dry_run = setup_agent_config(
            AgentType::Codex,
            &config,
            &SetupArgs {
                dry_run: true,
                ..setup_args()
            },
        )
        .unwrap();
        assert!(matches!(dry_run.status, ActionStatus::Skipped));
        assert_eq!(fs::read_to_string(&config).unwrap(), updated);
    }

    #[test]
    fn setup_codex_supports_inline_tables_and_force_replaces_only_ms() {
        let temp = TempDir::new().unwrap();
        let config = temp.path().join("config.toml");
        let original = "# inline configuration\nmodel = 'example'\n\
            mcp_servers = { docs = { url = 'https://example.com/mcp' }, ms = { command = 'old', args = [] } }\n";
        fs::write(&config, original).unwrap();
        let skipped = setup_agent_config(AgentType::Codex, &config, &setup_args()).unwrap();
        assert!(matches!(skipped.status, ActionStatus::Skipped));
        assert_eq!(fs::read_to_string(&config).unwrap(), original);

        let action = setup_agent_config(
            AgentType::Codex,
            &config,
            &SetupArgs {
                force: true,
                ..setup_args()
            },
        )
        .unwrap();
        assert!(matches!(action.status, ActionStatus::Updated));
        let updated = fs::read_to_string(&config).unwrap();
        assert!(updated.contains("# inline configuration"));
        let value: toml::Value = toml::from_str(&updated).unwrap();
        assert_eq!(value["model"].as_str(), Some("example"));
        assert_eq!(
            value["mcp_servers"]["docs"]["url"].as_str(),
            Some("https://example.com/mcp")
        );
        assert_eq!(value["mcp_servers"]["ms"]["command"].as_str(), Some("ms"));
        assert_eq!(value["mcp_servers"]["ms"]["args"][1].as_str(), Some("serve"));
    }

    #[test]
    fn setup_native_configs_fail_without_mutation_even_with_force() {
        let temp = TempDir::new().unwrap();
        for (agent, filename, invalid) in [
            (
                AgentType::Codex,
                "config.toml",
                "[mcp_servers.ms\ncommand = 'secret'\n",
            ),
            (
                AgentType::Codex,
                "config.toml",
                "mcp_servers = ['not a table']\n",
            ),
            (AgentType::ClaudeCode, "config.json", "{not json"),
            (AgentType::ClaudeCode, "config.json", "[]"),
            (
                AgentType::GeminiCli,
                "settings.json",
                r#"{"mcpServers": []}"#,
            ),
        ] {
            let config = temp.path().join(filename);
            fs::write(&config, invalid).unwrap();
            for dry_run in [false, true] {
                let action = setup_agent_config(
                    agent,
                    &config,
                    &SetupArgs {
                        force: true,
                        dry_run,
                        ..setup_args()
                    },
                )
                .unwrap();
                assert!(matches!(action.status, ActionStatus::Failed(_)));
                assert_eq!(fs::read_to_string(&config).unwrap(), invalid);
            }
        }
    }

    #[test]
    fn setup_native_agents_creates_consumable_configs_at_detected_paths() {
        let temp = TempDir::new().unwrap();
        let service = AgentDetectionService::with_home(temp.path());
        for agent_type in [
            AgentType::ClaudeCode,
            AgentType::Codex,
            AgentType::GeminiCli,
            AgentType::Cursor,
        ] {
            let config = service
                .get_detector(agent_type)
                .unwrap()
                .get_config_path()
                .unwrap();
            let agent = DetectedAgent::new(
                agent_type,
                crate::agent_detection::DetectionMethod::Binary,
            )
            .with_config_path(config.clone());
            let dry_actions = setup_agent(
                &agent,
                temp.path(),
                &SetupArgs {
                    dry_run: true,
                    ..setup_args()
                },
            )
            .unwrap();
            assert!(matches!(dry_actions[0].status, ActionStatus::WouldCreate));
            assert!(!config.exists());
            let actions = setup_agent(&agent, temp.path(), &setup_args()).unwrap();
            assert!(matches!(actions[0].status, ActionStatus::Created));
            let detected = service.detect_by_type(agent_type).unwrap();
            assert_eq!(detected.config_path.as_deref(), Some(config.as_path()));
            assert_eq!(
                detected.integration_status,
                IntegrationStatus::FullyConfigured
            );
        }
        assert!(!temp.path().join(".codex/config.json").exists());
        assert!(!temp.path().join(".claude/config.json").exists());
        assert!(!temp.path().join(".gemini/config.json").exists());
        assert!(!temp.path().join(".cursor/settings.json").exists());
    }

    #[test]
    fn setup_json_preserves_unrelated_settings_and_existing_servers() {
        let temp = TempDir::new().unwrap();
        let config = temp.path().join("settings.json");
        let original = serde_json::json!({
            "security": { "auth": { "selectedType": "oauth-personal" } },
            "mcpServers": { "docs": { "url": "https://example.com/mcp" } }
        });
        fs::write(&config, original.to_string()).unwrap();
        let action = setup_agent_config(AgentType::GeminiCli, &config, &setup_args()).unwrap();
        assert!(matches!(action.status, ActionStatus::Updated));
        let updated = fs::read_to_string(&config).unwrap();
        let value: serde_json::Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(value["security"], original["security"]);
        assert_eq!(value["mcpServers"]["docs"], original["mcpServers"]["docs"]);
        assert_eq!(
            value["mcpServers"]["ms"]["args"],
            serde_json::json!(["mcp", "serve"])
        );
        let again = setup_agent_config(AgentType::GeminiCli, &config, &setup_args()).unwrap();
        assert!(matches!(again.status, ActionStatus::Skipped));
        assert_eq!(fs::read_to_string(&config).unwrap(), updated);
    }

    #[cfg(unix)]
    #[test]
    fn setup_native_config_preserves_permissions_and_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("real-config.toml");
        let link = temp.path().join("config.toml");
        fs::write(&target, "model = 'example'\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &link).unwrap();
        setup_agent_config(AgentType::Codex, &link, &setup_args()).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let value: toml::Value = toml::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(value["mcp_servers"]["ms"]["command"].as_str(), Some("ms"));
    }

    #[test]
    fn test_setup_action_builder() {
        let action = SetupAction::new(
            SetupActionType::CreateSkillMd,
            PathBuf::from("/test/SKILL.md"),
            "Test action",
        )
        .with_agent(AgentType::ClaudeCode)
        .with_status(ActionStatus::Created);

        assert_eq!(action.agent, Some(AgentType::ClaudeCode));
        assert!(matches!(action.status, ActionStatus::Created));
    }

    #[test]
    fn test_setup_summary_from_actions() {
        let actions = vec![
            SetupAction::new(SetupActionType::CreateSkillMd, PathBuf::new(), "test")
                .with_status(ActionStatus::Created),
            SetupAction::new(SetupActionType::GenerateCompletions, PathBuf::new(), "test")
                .with_status(ActionStatus::Created),
            SetupAction::new(
                SetupActionType::InstallPreCommitHook,
                PathBuf::new(),
                "test",
            )
            .with_status(ActionStatus::Skipped),
        ];

        let summary = SetupSummary::from_actions(&actions);
        assert_eq!(summary.files_created, 2);
        assert!(summary.completions_installed);
        assert!(!summary.hooks_installed);
        assert_eq!(summary.errors, 0);
    }

    #[test]
    fn test_setup_pre_commit_hook_dry_run() {
        let temp = TempDir::new().unwrap();
        let git_dir = temp.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();

        let action = setup_pre_commit_hook(temp.path(), true).unwrap();
        assert!(matches!(action.status, ActionStatus::WouldCreate));
    }

    #[test]
    fn test_setup_pre_commit_hook_no_git() {
        let temp = TempDir::new().unwrap();
        // No .git directory

        let action = setup_pre_commit_hook(temp.path(), false).unwrap();
        assert!(matches!(action.status, ActionStatus::Skipped));
    }

    #[test]
    fn test_setup_skill_md_already_exists() {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join("SKILL.md"), "existing content").unwrap();

        let args = SetupArgs {
            detect_only: false,
            status: false,
            uninstall: false,
            force: false,
            dry_run: false,
            completions: false,
            shell: None,
            claude_code: false,
            codex: false,
            gemini_cli: false,
            cursor: false,
            aider: false,
        };

        let action = setup_skill_md(temp.path(), &args).unwrap();
        assert!(matches!(action.status, ActionStatus::Skipped));
    }

    #[test]
    fn test_setup_skill_md_force() {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join("SKILL.md"), "existing content").unwrap();

        let args = SetupArgs {
            detect_only: false,
            status: false,
            uninstall: false,
            force: true,
            dry_run: false,
            completions: false,
            shell: None,
            claude_code: false,
            codex: false,
            gemini_cli: false,
            cursor: false,
            aider: false,
        };

        let action = setup_skill_md(temp.path(), &args).unwrap();
        assert!(matches!(action.status, ActionStatus::Created));
    }

    #[test]
    fn test_specific_agent_selection() {
        let args = SetupArgs {
            detect_only: false,
            status: false,
            uninstall: false,
            force: false,
            dry_run: false,
            completions: false,
            shell: None,
            claude_code: true,
            codex: false,
            gemini_cli: false,
            cursor: false,
            aider: false,
        };

        assert_eq!(args.specific_agent(), Some(AgentType::ClaudeCode));
    }
}
