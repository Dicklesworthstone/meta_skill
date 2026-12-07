//! Inspect the prerequisite graph of an indexed skill without loading its content.

use clap::Args;

use crate::app::AppContext;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::dependencies::{DependencyLoadMode, DependencyResolver, DisclosureLevel};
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

pub fn run(ctx: &AppContext, args: &DepsArgs) -> Result<()> {
    let (root, graph, warnings) = super::load::inspect_dependency_graph(ctx, &args.skill)?;
    let plan = DependencyResolver::new(&graph).resolve(
        &root,
        DisclosureLevel::Standard,
        DependencyLoadMode::Auto,
    )?;
    // An incomplete closure has no executable load order. The graph and
    // diagnostics remain available so callers can identify what needs fixing.
    let order: Vec<_> = if plan.is_ok() {
        plan.ordered.iter().map(|item| &item.skill_id).collect()
    } else {
        Vec::new()
    };
    let format = args.format.unwrap_or(ctx.output_format);
    if format != OutputFormat::Human {
        let mut data = serde_json::json!({
            "root": root,
            "resolved": plan.is_ok(),
            "load_order": order,
            "missing": plan.missing,
            "cycles": plan.cycles,
        });
        if args.graph {
            let mut nodes: Vec<_> = graph.nodes().map(|node| &node.skill_id).collect();
            nodes.sort_unstable();
            data["graph"] = serde_json::json!({"nodes": nodes, "edges": graph.edges()});
        }
        return emit_json_for_format(
            &serde_json::json!({"status": "ok", "data": data, "warnings": warnings}),
            format,
        );
    }

    if plan.is_ok() {
        println!("Load order for {root}:");
        for (index, id) in order.iter().enumerate() {
            println!("  {}. {id}", index + 1);
        }
    } else {
        println!("Unresolved prerequisites for {root}:");
        for missing in &plan.missing {
            println!(
                "  {} requires missing {}",
                missing.required_by, missing.capability
            );
        }
        for cycle in &plan.cycles {
            if let Some(first) = cycle.first() {
                println!("  cycle: {} -> {first}", cycle.join(" -> "));
            }
        }
    }
    if args.graph {
        for edge in graph.edges() {
            println!(
                "  {} requires {} from {}",
                edge.from, edge.capability, edge.to
            );
        }
    }
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    Ok(())
}
