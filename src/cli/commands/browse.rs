//! ms browse - Interactive skill browser TUI
//!
//! Provides a full-featured terminal interface for browsing, searching,
//! and previewing skills interactively.

use clap::Args;

use crate::app::AppContext;
use crate::cli::commands::load::{CliPackMode, DepsMode, LoadArgs, load_skill, output_human};
use crate::cli::output::OutputFormat;
use crate::error::{MsError, Result};

#[derive(Args, Debug)]
pub struct BrowseArgs {
    /// Initial search query
    #[arg(long)]
    pub query: Option<String>,

    /// Filter by layer (base, org, project, user)
    #[arg(long)]
    pub layer: Option<String>,

    /// Filter by tags (comma-separated)
    #[arg(long, short = 't')]
    pub tags: Option<String>,

    /// Minimum quality score (0.0-1.0)
    #[arg(long)]
    pub min_quality: Option<f64>,
}

pub fn run(ctx: &AppContext, args: &BrowseArgs) -> Result<()> {
    // Cannot run TUI in robot mode
    if ctx.output_format != OutputFormat::Human {
        return Err(MsError::ValidationFailed(
            "browse command requires interactive terminal (cannot use --robot or --output-format)"
                .to_string(),
        ));
    }

    // Build initial query from args
    let mut initial_query_parts: Vec<String> = Vec::new();

    if let Some(ref query) = args.query {
        initial_query_parts.push(query.clone());
    }

    if let Some(ref layer) = args.layer {
        initial_query_parts.push(format!("layer:{}", layer));
    }

    if let Some(ref tags) = args.tags {
        for tag in tags.split(',') {
            let tag = tag.trim();
            if !tag.is_empty() {
                initial_query_parts.push(format!("tag:{}", tag));
            }
        }
    }

    if let Some(min_quality) = args.min_quality {
        initial_query_parts.push(format!("quality:>{}", min_quality));
    }

    let initial_query = if initial_query_parts.is_empty() {
        None
    } else {
        Some(initial_query_parts.join(" "))
    };

    // Run the TUI and capture any loaded skill
    let result = crate::tui::browse::run_browse_tui_with_query(&ctx.db, initial_query)?;

    // Load the selected catalog entry after restoring the terminal. Use full
    // disclosure for the body, applying the same composition, conditions,
    // prerequisite loading, and usage tracking as an explicit full load.
    if let Some(skill_id) = result {
        let load_args = LoadArgs {
            skill: Some(skill_id.clone()),
            kind: Some(super::load::LoadKind::Skill),
            package_versions: Vec::new(),
            auto: false,
            no_track: false,
            session: None,
            threshold: None,
            max_skills: None,
            confirm: false,
            dry_run: false,
            level: None,
            pack: None,
            mode: CliPackMode::Balanced,
            contract: None,
            contract_id: None,
            max_per_group: Some(2),
            full: true,
            complete: false,
            deps: DepsMode::Auto,
            experiment_id: None,
            variant_id: None,
            for_ntm: false,
        };
        let loaded = load_skill(ctx, &load_args, &skill_id)?;
        output_human(ctx, &loaded, &load_args)?;
    }

    Ok(())
}
