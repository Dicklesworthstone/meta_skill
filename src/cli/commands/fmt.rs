//! ms fmt - Format skill files

use clap::Args;
use itertools::Itertools;

use crate::app::AppContext;
use crate::cli::commands::{discover_skill_markdowns, resolve_skill_markdown};
use crate::cli::output::{OutputFormat, emit_json};
use crate::core::spec_lens::compile_markdown;
use crate::core::validation::formatting_source;
use crate::error::Result;

#[derive(Args, Debug)]
pub struct FmtArgs {
    /// Skills to format (default: all)
    pub skills: Vec<String>,

    /// Check formatting without modifying
    #[arg(long)]
    pub check: bool,

    /// Show diff instead of modifying
    #[arg(long)]
    pub diff: bool,
}

pub fn run(_ctx: &AppContext, _args: &FmtArgs) -> Result<()> {
    let ctx = _ctx;
    let args = _args;

    let targets = if args.skills.is_empty() {
        discover_skill_markdowns(ctx)?
    } else {
        args.skills
            .iter()
            .map(|skill| resolve_skill_markdown(ctx, skill))
            .collect::<Result<Vec<_>>>()?
    };

    let mut dirty = Vec::new();
    let total_files = targets.len();

    let _lock = (!args.diff && !args.check)
        .then(|| crate::storage::GlobalLock::acquire(&ctx.ms_root))
        .transpose()?;
    for path in targets {
        let raw = std::fs::read_to_string(&path).map_err(|err| {
            crate::error::MsError::Config(format!("read {}: {err}", path.display()))
        })?;
        let (spec, evidence) = formatting_source(&std::path::absolute(&path)?, &raw)?;
        let formatted = compile_markdown(&spec);

        if raw != formatted {
            dirty.push(path.clone());
        }

        if args.diff {
            let diff = simple_diff(&raw, &formatted);
            if ctx.output_format == OutputFormat::Human {
                println!("--- {}", path.display());
                println!("+++ formatted");
                print!("{diff}");
            }
            continue;
        }

        if args.check {
            continue;
        }

        if raw != formatted
            && !super::edit::publish_indexed_skill(ctx, &path, &spec, evidence.as_ref())?
        {
            crate::core::recovery::write_source_files(&[(
                std::path::absolute(&path)?,
                formatted.as_bytes(),
            )])?;
        }
    }

    if args.check && !dirty.is_empty() {
        return Err(crate::error::MsError::ValidationFailed(format!(
            "{} files need formatting",
            dirty.len()
        )));
    }

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::json!({
            "status": "ok",
            "total_files": total_files,
            "modified_or_dirty": dirty.len(),
            "check": args.check,
            "diff": args.diff,
            "files": dirty.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        }));
    }

    Ok(())
}

fn simple_diff(old: &str, new: &str) -> String {
    let mut out = String::new();
    for pair in old.lines().zip_longest(new.lines()) {
        match pair {
            itertools::EitherOrBoth::Both(left, right) if left == right => {}
            itertools::EitherOrBoth::Both(left, right) => {
                out.push('-');
                out.push_str(left);
                out.push('\n');
                out.push('+');
                out.push_str(right);
                out.push('\n');
            }
            itertools::EitherOrBoth::Left(left) => {
                out.push('-');
                out.push_str(left);
                out.push('\n');
            }
            itertools::EitherOrBoth::Right(right) => {
                out.push('+');
                out.push_str(right);
                out.push('\n');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    #[test]
    fn formatter_regenerates_markdown_from_canonical_block_types_and_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SKILL.md");
        let mut spec = SkillSpec::new("demo", "Demo");
        spec.sections.push(SkillSection {
            id: "stable-section".into(),
            title: "Example".into(),
            blocks: vec![SkillBlock {
                id: "canonical-command".into(),
                block_type: BlockType::Command,
                content: "cargo check".into(),
            }],
        });
        let sidecar = dir.path().join("skill.spec.json");
        std::fs::write(&sidecar, serde_json::to_vec(&spec).unwrap()).unwrap();
        let (input, _) = formatting_source(&path, "# Stale rendering\n").unwrap();
        assert_eq!(input.sections[0].blocks[0].id, "canonical-command");
        assert_eq!(compile_markdown(&input), compile_markdown(&spec));
        std::fs::write(sidecar, b"{}").unwrap();
        assert!(formatting_source(&path, "# Stale rendering\n").is_err());
    }
}
