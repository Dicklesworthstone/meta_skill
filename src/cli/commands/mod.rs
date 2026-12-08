//! CLI command implementations
//!
//! Each subcommand has its own module with:
//! - Args struct for command-line arguments
//! - `run()` function to execute the command

use std::collections::HashSet;
use std::path::PathBuf;

use walkdir::WalkDir;

use crate::app::AppContext;
use crate::cli::Commands;
use crate::error::Result;

pub mod alias;
pub mod antipatterns;
pub mod auth;
pub mod backup;
pub mod bandit;
pub mod browse;
pub mod build;
pub mod bundle;
pub mod calibrate;
pub mod cm;
pub mod compile;
pub mod config;
pub mod conflicts;
pub mod contract;
pub mod cross_project;
pub mod dedup;
pub mod deps;
pub mod diff;
pub mod doctor;
pub mod edit;
pub mod embed;
pub mod evidence;
pub mod experiment;
pub mod favorite;
pub mod feedback;
pub mod fmt;
pub mod graph;
pub mod hide;
pub mod import;
pub mod inbox;
pub mod index;
pub mod init;
pub mod install;
pub mod lint;
pub mod list;
pub mod load;
pub mod machine;
pub mod mcp;
pub mod meta;
pub mod migrate;
pub mod outcome;
pub mod personalize;
pub mod pre_commit;
pub mod preferences;
pub mod prune;
pub mod quality;
pub mod recommend;
pub mod remote;
pub mod requirements;
pub mod safety;
pub mod search;
pub mod security;
pub mod setup;
pub mod shell;
pub mod show;
pub mod simulate;
pub mod suggest;
pub mod sync;
pub mod template;
pub mod test;
pub mod uncertainties;
pub mod unhide;
pub mod update;
pub mod validate;
pub mod version;

/// Dispatch a command to its handler
pub fn run(ctx: &AppContext, command: &Commands) -> Result<()> {
    match command {
        Commands::Auth(args) => auth::run(ctx, args),
        Commands::Antipatterns(args) => antipatterns::run(ctx, args),
        Commands::Init(args) => init::run(ctx, args),
        Commands::Compile(args) => compile::run(ctx.output_format, args),
        Commands::Import(args) => import::run(ctx, args),
        Commands::Index(args) => index::run(ctx, args),
        Commands::Search(args) => search::run(ctx, args),
        Commands::Deps(args) => deps::run(ctx, args),
        Commands::Load(args) => load::run(ctx, args),
        Commands::Install(args) => install::run(ctx, args),
        Commands::Suggest(args) => suggest::run(ctx, args),
        Commands::Show(args) => show::run(ctx, args),
        Commands::List(args) => list::run(ctx, args),
        Commands::Inbox(args) => inbox::run(ctx, args),
        Commands::Lint(args) => lint::run(ctx, args),
        Commands::Edit(args) => edit::run(ctx, args),
        Commands::Fmt(args) => fmt::run(ctx, args),
        Commands::Diff(args) => diff::run(ctx, args),
        Commands::Dedup(args) => dedup::run(ctx, args),
        Commands::Alias(args) => alias::run(ctx, args),
        Commands::Requirements(args) => requirements::run(ctx, args),
        Commands::Favorite(args) => favorite::run(ctx, args),
        Commands::Feedback(args) => feedback::run(ctx, args),
        Commands::Hide(args) => hide::run(ctx, args),
        Commands::Outcome(args) => outcome::run(ctx, args),
        Commands::Calibrate(args) => calibrate::run(ctx, args),
        Commands::Personalize(args) => personalize::run(ctx, args),
        Commands::Preferences(args) => preferences::run(ctx, args),
        Commands::Experiment(args) => experiment::run(ctx, args),
        Commands::Build(args) => build::run(ctx, args),
        Commands::Uncertainties(args) => uncertainties::run(ctx, args),
        Commands::Bundle(args) => bundle::run(ctx, args),
        Commands::Sync(args) => sync::run(ctx, args),
        Commands::Remote(args) => remote::run(ctx, args),
        Commands::Machine(args) => machine::run(ctx, args),
        Commands::Meta(args) => meta::run(ctx, args),
        Commands::Graph(args) => graph::run(ctx, args),
        Commands::CrossProject(args) => cross_project::run(ctx, args),
        Commands::Conflicts(args) => conflicts::run(ctx, args),
        Commands::Contract(args) => contract::run(ctx, args),
        Commands::Migrate(args) => migrate::run(ctx, args),
        Commands::Version(args) => version::run(ctx, args),
        Commands::Cm(args) => cm::run(ctx, args),
        Commands::Update(args) => update::run(ctx, args),
        Commands::Bandit(args) => bandit::run(ctx, args),
        Commands::Backup(args) => backup::run(ctx, args),
        Commands::Browse(args) => browse::run(ctx, args),
        Commands::Doctor(args) => doctor::run(ctx, args),
        Commands::PreCommit(args) => pre_commit::run(ctx, args),
        Commands::Prune(args) => prune::run(ctx, args),
        Commands::Config(args) => config::run(ctx, args),
        Commands::Security(args) => security::run(ctx, args),
        Commands::Setup(args) => setup::run(ctx, args),
        Commands::Shell(args) => shell::run(ctx, args),
        Commands::Safety(args) => safety::run(ctx, args),
        Commands::Validate(args) => validate::run(ctx, args),
        Commands::Test(args) => test::run(ctx, args),
        Commands::Unhide(args) => unhide::run(ctx, args),
        Commands::Simulate(args) => simulate::run(ctx, args),
        Commands::Quality(args) => quality::run(ctx, args),
        Commands::Recommend(args) => recommend::run(ctx, args),
        Commands::Evidence(args) => evidence::run(ctx, args),
        Commands::Mcp(args) => mcp::run(ctx, args),
        Commands::Template(args) => template::run(ctx, args),
        Commands::Embed(args) => embed::run(ctx, args),
        Commands::Coverage(args) => cross_project::run_coverage(ctx, args),
        Commands::Mark(args) => cross_project::run_mark(ctx, args),
    }
}

pub(crate) fn discover_skill_markdowns(ctx: &AppContext) -> Result<Vec<PathBuf>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for root in skill_roots(ctx) {
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(root).follow_links(true) {
            let entry = entry
                .map_err(|err| crate::error::MsError::Config(format!("walk skill paths: {err}")))?;
            if !entry.file_type().is_file() {
                continue;
            }
            if entry.file_name() == "SKILL.md" {
                let path = entry.path().to_path_buf();
                if seen.insert(path.clone()) {
                    out.push(path);
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn resolve_skill_markdown(ctx: &AppContext, input: &str) -> Result<PathBuf> {
    let direct = expand_path(input);
    if direct.exists() {
        if direct.is_file() {
            return Ok(direct);
        }
        let candidate = direct.join("SKILL.md");
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    for root in skill_roots(ctx) {
        let candidate = root.join(input);
        if candidate.is_file() {
            return Ok(candidate);
        }
        let skill_md = candidate.join("SKILL.md");
        if skill_md.exists() {
            return Ok(skill_md);
        }
    }

    // Fall back to indexed skills: resolve the input as a canonical id (or a
    // unique human-facing name) and serve the compiled SKILL.md from the Git
    // archive. Without this, `ms quality <id>` rejected every id that `ms list`
    // and `ms show` accept unless the skill also lived on a configured
    // filesystem root (issue #172).
    let record = ctx.db.get_skill(input).ok().flatten().or_else(|| {
        let mut by_name = ctx.db.get_skills_by_name(input).ok()?;
        if by_name.len() == 1 {
            Some(by_name.remove(0))
        } else {
            None
        }
    });
    if let Some(record) = record {
        if let Some(dir) = ctx.git.skill_path(&record.id) {
            let skill_md = dir.join("SKILL.md");
            if skill_md.is_file() {
                return Ok(skill_md);
            }
        }
    }

    Err(crate::error::MsError::SkillNotFound(format!(
        "skill not found: {input}"
    )))
}

fn skill_roots(ctx: &AppContext) -> Vec<PathBuf> {
    let paths = ctx
        .config
        .skill_paths
        .global
        .iter()
        .chain(ctx.config.skill_paths.project.iter())
        .chain(ctx.config.skill_paths.community.iter())
        .chain(ctx.config.skill_paths.local.iter());
    paths.map(|path| expand_path(path)).collect()
}

fn expand_path(input: &str) -> PathBuf {
    if let Some(stripped) = input.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    }
    if input == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(input)
}
