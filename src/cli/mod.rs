//! CLI module - Command-line interface definitions and handlers
//!
//! Uses clap v4 with derive macros for argument parsing.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

pub use output::OutputFormat;

pub mod colors;
pub mod commands;
pub mod formatters;
pub mod output;
pub mod progress;

/// Meta Skill - Mine CASS sessions to generate Claude Code skills
#[derive(Parser, Debug)]
#[command(name = "ms")]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
pub struct Cli {
    /// **Deprecated:** Enable JSON output for machine consumption.
    /// Use --output-format=json or -m instead.
    /// This flag is maintained for backward compatibility with existing integrations.
    #[arg(long, global = true, hide = true)]
    pub robot: bool,

    /// Output format (human, json, jsonl, plain, tsv)
    #[arg(long, short = 'O', global = true, value_enum)]
    pub output_format: Option<OutputFormat>,

    /// Enable machine-readable JSON output (shorthand for --output-format=json).
    /// Ideal for AI agents and scripts that need structured output.
    #[arg(long, short = 'm', global = true)]
    pub machine: bool,

    /// Force plain output (no colors, no Unicode)
    #[arg(long, global = true)]
    pub plain: bool,

    /// Color mode: auto, always, never
    #[arg(long, global = true, value_name = "WHEN")]
    pub color: Option<ColorMode>,

    /// Theme preset: auto, default, minimal, vibrant, monochrome, light
    #[arg(long, global = true)]
    pub theme: Option<String>,

    /// Increase verbosity (-v, -vv, -vvv)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Suppress all output except errors
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Config file path (default: ~/.config/ms/config.toml)
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

/// Color output mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorMode {
    /// Auto-detect based on terminal
    Auto,
    /// Always use colors
    Always,
    /// Never use colors
    Never,
}

impl Cli {
    /// Check whether `MS_ROBOT` (or fallback `ROBOT_MODE`) is enabled in the environment.
    #[must_use]
    pub fn env_robot_enabled() -> bool {
        let is_truthy =
            |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
        if let Ok(v) = std::env::var("MS_ROBOT") {
            return is_truthy(&v);
        }
        std::env::var("ROBOT_MODE").is_ok_and(|v| is_truthy(&v))
    }

    /// Get the effective output format, considering flags and environment variables.
    ///
    /// Priority order:
    /// 1. `--plain` → Plain format
    /// 2. `--output-format` (`-O`) → Explicit format (highest explicit priority)
    /// 3. `--machine` (`-m`) → JSON format (shorthand)
    /// 4. `--robot` or `MS_ROBOT=1` → `MS_ROBOT_FORMAT` (if set) or JSON format
    /// 5. `MS_OUTPUT_FORMAT` → Format from environment
    /// 6. Default → Human format
    #[must_use]
    pub fn output_format(&self) -> OutputFormat {
        // --plain takes precedence
        if self.plain {
            return OutputFormat::Plain;
        }

        // Explicit --output-format takes next priority
        if let Some(fmt) = self.output_format {
            return fmt;
        }

        // --machine is shorthand for JSON
        if self.machine {
            return OutputFormat::Json;
        }

        // --robot (deprecated) or MS_ROBOT=1 maps to MS_ROBOT_FORMAT or JSON
        if self.robot || Self::env_robot_enabled() {
            if let Ok(fmt_str) = std::env::var("MS_ROBOT_FORMAT") {
                if let Some(fmt) = OutputFormat::from_str_loose(&fmt_str) {
                    return fmt;
                }
            }
            return OutputFormat::from_args(true, None);
        }

        // Check MS_OUTPUT_FORMAT env var
        if let Ok(fmt_str) = std::env::var("MS_OUTPUT_FORMAT") {
            if let Some(fmt) = OutputFormat::from_str_loose(&fmt_str) {
                return fmt;
            }
        }

        // Default
        OutputFormat::from_args(false, self.output_format)
    }

    /// Check if plain mode is forced via CLI flags or color mode.
    #[must_use]
    pub fn force_plain(&self) -> bool {
        self.plain || self.color == Some(ColorMode::Never)
    }

    /// Check if rich mode is forced via CLI flags.
    #[must_use]
    pub fn force_rich(&self) -> bool {
        self.color == Some(ColorMode::Always)
    }
}

/// Available commands
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Authenticate with JFP Cloud
    Auth(commands::auth::AuthArgs),

    /// Mine and manage anti-patterns from CASS sessions
    Antipatterns(commands::antipatterns::AntiPatternsArgs),

    /// Initialize ms in current directory or globally
    Init(commands::init::InitArgs),

    /// Import skills from unstructured text documents
    Import(commands::import::ImportArgs),

    /// Compile a canonical JSON skill specification to Markdown
    Compile(commands::compile::CompileArgs),

    /// Index skills from configured paths
    Index(commands::index::IndexArgs),

    /// Search for skills
    Search(commands::search::SearchArgs),

    /// Load a skill with progressive disclosure
    Load(commands::load::LoadArgs),

    /// Inspect prerequisite load order and dependency issues for an indexed skill
    Deps(commands::deps::DepsArgs),

    /// Install a bundle from URL or path (alias for bundle install)
    Install(commands::install::InstallArgs),

    /// Get context-aware skill suggestions
    Suggest(commands::suggest::SuggestArgs),

    /// Show skill details
    Show(commands::show::ShowArgs),

    /// List all indexed skills
    List(commands::list::ListArgs),

    /// Interactively browse and search skills (TUI)
    Browse(commands::browse::BrowseArgs),

    /// Check Agent Mail inbox
    Inbox(commands::inbox::InboxArgs),

    /// Lint skill specifications for issues
    Lint(commands::lint::LintArgs),

    /// Edit a skill (structured round-trip)
    Edit(commands::edit::EditArgs),

    /// Format skill files
    Fmt(commands::fmt::FmtArgs),

    /// Semantic diff between skills
    Diff(commands::diff::DiffArgs),

    /// Find and manage duplicate skills
    Dedup(commands::dedup::DedupArgs),

    /// Manage skill aliases
    Alias(commands::alias::AliasArgs),

    /// Check environment requirements
    Requirements(commands::requirements::RequirementsArgs),

    /// Record and inspect skill feedback
    Feedback(commands::feedback::FeedbackArgs),

    /// Manage favorite skills
    Favorite(commands::favorite::FavoriteArgs),

    /// Hide skills from suggestions
    Hide(commands::hide::HideArgs),

    /// Record implicit success/failure outcomes
    Outcome(commands::outcome::OutcomeArgs),

    /// Calibrate current rule strengths from explicit, receipt-bound outcomes
    Calibrate(commands::calibrate::CalibrateArgs),

    /// Personalize skills to user coding style
    Personalize(commands::personalize::PersonalizeArgs),

    /// Manage skill preferences (favorites/hidden)
    Preferences(commands::preferences::PreferencesArgs),

    /// Manage skill experiments
    Experiment(commands::experiment::ExperimentArgs),

    /// Build skills from CASS sessions
    Build(commands::build::BuildArgs),

    /// Review deferred evidence and publish resolved candidates as new skills
    Uncertainties(commands::uncertainties::UncertaintiesArgs),

    /// Manage skill bundles
    Bundle(commands::bundle::BundleArgs),

    /// Synchronize skills across machines
    Sync(commands::sync::SyncArgs),

    /// Manage sync remotes
    Remote(commands::remote::RemoteArgs),

    /// Show or update machine identity
    Machine(commands::machine::MachineArgs),

    /// Manage meta-skills (composed slice bundles)
    Meta(commands::meta::MetaArgs),

    /// Skill graph analysis (bv integration)
    Graph(commands::graph::GraphArgs),

    /// Cross-project learning and coverage analysis
    CrossProject(commands::cross_project::CrossProjectArgs),

    /// Manage sync conflicts
    Conflicts(commands::conflicts::ConflictsArgs),

    /// Manage pack contracts
    Contract(commands::contract::ContractArgs),

    /// Migrate skills to latest spec format
    Migrate(commands::migrate::MigrateArgs),

    /// Inspect archived skill versions and compare complete packages
    Version(commands::version::VersionArgs),

    /// Check for and apply updates
    Update(commands::update::UpdateArgs),

    /// CM (cass-memory) integration
    Cm(commands::cm::CmArgs),

    /// Suggestion bandit controls
    Bandit(commands::bandit::BanditArgs),

    /// Backup and restore ms state
    Backup(commands::backup::BackupArgs),

    /// Health checks and repairs
    Doctor(commands::doctor::DoctorArgs),

    /// Pre-commit hook: run UBS on staged files
    PreCommit(commands::pre_commit::PreCommitArgs),

    /// Prune tombstoned/outdated data
    Prune(commands::prune::PruneArgs),

    /// Manage configuration
    Config(commands::config::ConfigArgs),

    /// Security and prompt-injection defenses
    Security(commands::security::SecurityArgs),

    /// Setup ms integration for AI coding agents
    Setup(commands::setup::SetupArgs),

    /// Shell integration hooks
    Shell(commands::shell::ShellArgs),

    /// Command safety (DCG) logs and status
    Safety(commands::safety::SafetyArgs),

    /// Validate skill specs
    Validate(commands::validate::ValidateArgs),

    /// Run skill tests
    Test(commands::test::TestArgs),

    /// Simulate a skill in a sandbox
    Simulate(commands::simulate::SimulateArgs),

    /// Compute skill quality scores
    Quality(commands::quality::QualityArgs),

    /// View and tune recommendation engine (stats/history/tune)
    Recommend(commands::recommend::RecommendArgs),

    /// View and manage skill provenance evidence
    Evidence(commands::evidence::EvidenceArgs),

    /// Use curated skill templates
    Template(commands::template::TemplateArgs),

    /// Unhide a previously hidden skill
    Unhide(commands::unhide::UnhideArgs),

    /// Run as MCP (Model Context Protocol) server
    Mcp(commands::mcp::McpArgs),

    /// Test embedding backends
    Embed(commands::embed::EmbedArgs),

    /// Analyze topic coverage across CASS sessions
    Coverage(commands::cross_project::CoverageArgs),

    /// Mark a CASS session as exemplary or anti-pattern for skill mining
    Mark(commands::cross_project::MarkArgs),
}
