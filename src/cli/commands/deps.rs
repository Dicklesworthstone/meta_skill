//! Inspect the prerequisite graph of an indexed skill without loading its content.

use clap::Args;

use crate::app::AppContext;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::dependencies::{
    DependencyGraph, DependencyLoadMode, DependencyResolver, DisclosureLevel,
    ResolvedDependencyPlan,
};
use crate::error::Result;

#[derive(Args, Debug)]
pub struct DepsArgs {
    /// ID or alias of an indexed skill
    pub skill: String,

    /// Include the reachable nodes and the capability responsible for each edge
    #[arg(long)]
    pub graph: bool,

    /// Output format (defaults to the global output format)
    #[arg(long, value_enum)]
    pub format: Option<OutputFormat>,
}

pub(super) struct DependencyInspection {
    root: String,
    graph: DependencyGraph,
    pub plan: ResolvedDependencyPlan,
    warnings: Vec<String>,
}

impl DependencyInspection {
    fn load_order(&self) -> Vec<&str> {
        // An incomplete closure has no executable load order. The graph and
        // diagnostics remain available so callers can identify what needs fixing.
        if self.plan.is_ok() {
            self.plan
                .ordered
                .iter()
                .map(|item| item.skill_id.as_str())
                .collect()
        } else {
            Vec::new()
        }
    }

    pub(super) fn to_json(&self, include_graph: bool) -> serde_json::Value {
        let mut data = serde_json::json!({
            "root": self.root,
            "resolved": self.plan.is_ok(),
            "load_order": self.load_order(),
            "missing": self.plan.missing,
            "cycles": self.plan.cycles,
        });
        if include_graph {
            let mut nodes: Vec<_> = self.graph.nodes().map(|node| &node.skill_id).collect();
            nodes.sort_unstable();
            data["graph"] = serde_json::json!({"nodes": nodes, "edges": self.graph.edges()});
        }
        serde_json::json!({"status": "ok", "data": data, "warnings": self.warnings})
    }
}

/// Resolve prerequisites once for CLI or MCP presentation without loading or tracking.
pub(super) fn inspect(ctx: &AppContext, skill: &str) -> Result<DependencyInspection> {
    let (root, graph, warnings) = super::load::inspect_dependency_graph(ctx, skill)?;
    let plan = DependencyResolver::new(&graph).resolve(
        &root,
        DisclosureLevel::Standard,
        DependencyLoadMode::Auto,
    )?;
    Ok(DependencyInspection {
        root,
        graph,
        plan,
        warnings,
    })
}

pub fn run(ctx: &AppContext, args: &DepsArgs) -> Result<()> {
    let inspection = inspect(ctx, &args.skill)?;
    let format = args.format.unwrap_or(ctx.output_format);
    if format != OutputFormat::Human {
        return emit_json_for_format(&inspection.to_json(args.graph), format);
    }

    if inspection.plan.is_ok() {
        println!("Load order for {}:", inspection.root);
        for (index, id) in inspection.load_order().iter().enumerate() {
            println!("  {}. {id}", index + 1);
        }
    } else {
        println!("Unresolved prerequisites for {}:", inspection.root);
        for missing in &inspection.plan.missing {
            println!(
                "  {} requires missing {}",
                missing.required_by, missing.capability
            );
        }
        for cycle in &inspection.plan.cycles {
            if let Some(first) = cycle.first() {
                println!("  cycle: {} -> {first}", cycle.join(" -> "));
            }
        }
    }
    if args.graph {
        for edge in inspection.graph.edges() {
            println!(
                "  {} requires {} from {}",
                edge.from, edge.capability, edge.to
            );
        }
    }
    for warning in inspection.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(())
}
