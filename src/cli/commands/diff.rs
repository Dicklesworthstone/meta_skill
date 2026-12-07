//! ms diff - Semantic diff between skills

use std::path::{Path, PathBuf};

use clap::Args;

use crate::app::AppContext;
use crate::cli::commands::resolve_skill_markdown;
use crate::cli::output;
use crate::cli::output::OutputFormat;
use crate::core::SkillSpec;
use crate::core::validation::{parse_canonical_spec, read_skill_package};
use crate::error::{MsError, Result};

#[derive(Args, Debug)]
pub struct DiffArgs {
    /// First skill
    pub skill_a: String,

    /// Second skill or path. Omit to compare the working skill with its archived spec.
    pub skill_b: Option<String>,

    /// Compare skill specifications semantically (the default).
    #[arg(long)]
    pub semantic: bool,

    /// Show only structural differences
    #[arg(long)]
    pub structure_only: bool,

    /// Output format: text, json
    #[arg(long, default_value = "text")]
    pub format: String,
}

fn direct_input(input: &str) -> Option<PathBuf> {
    let path = super::expand_path(input);
    if path.is_file() {
        return Some(path);
    }
    let markdown = path.join("SKILL.md");
    markdown.is_file().then_some(markdown)
}

/// A comparison of two local inputs needs no index, configuration, or archive.
pub fn run_local(format: OutputFormat, args: &DiffArgs) -> Option<Result<()>> {
    let left = direct_input(&args.skill_a)?;
    let right = direct_input(args.skill_b.as_deref()?)?;
    Some(compare_files(format, args, &left, &right))
}

pub fn run(ctx: &AppContext, args: &DiffArgs) -> Result<()> {
    let mut path = resolve_skill_markdown(ctx, &args.skill_a)?;
    if let Some(second) = &args.skill_b {
        let right = resolve_skill_markdown(ctx, second)?;
        return compare_files(ctx.output_format, args, &path, &right);
    }

    // For an indexed ID, find its authoring source even when ID lookup
    // returned the archive's generated Markdown.
    if direct_input(&args.skill_a).is_none()
        && let Some(dir) = path.parent()
        && let Some(id) = dir.file_name().and_then(|name| name.to_str())
        && ctx.git.skill_path(id).as_deref() == Some(dir)
        && let Some((origin, _)) = ctx.db.get_skill_origin(id)?
    {
        path = PathBuf::from(origin);
    }
    let current = read_diff_input(&path)?;
    let id = &current.metadata.id;
    let baseline = ctx.git.read_committed_skill(id)?.ok_or_else(|| {
        MsError::SkillNotFound(format!(
            "no committed baseline for '{id}'; supply a second skill or path"
        ))
    })?;
    report(
        ctx.output_format,
        args,
        format!("HEAD:{id}"),
        path.display().to_string(),
        &baseline,
        &current,
    )
}

fn compare_files(format: OutputFormat, args: &DiffArgs, left: &Path, right: &Path) -> Result<()> {
    report(
        format,
        args,
        left.display().to_string(),
        right.display().to_string(),
        &read_diff_input(left)?,
        &read_diff_input(right)?,
    )
}

fn report(
    format: OutputFormat,
    args: &DiffArgs,
    skill_a: String,
    skill_b: String,
    spec_a: &SkillSpec,
    spec_b: &SkillSpec,
) -> Result<()> {
    let diffs = diff_specs(spec_a, spec_b, args.structure_only)?;
    let same = diffs.is_empty();

    if format != OutputFormat::Human
        || matches!(args.format.as_str(), "json" | "tsv" | "formatted")
    {
        let payload = DiffReport {
            skill_a,
            skill_b,
            same,
            differences: diffs,
        };
        if args.format == "tsv" {
            output::emit_tsv(&["type", "difference"], &payload.differences, |d| {
                vec!["diff".to_string(), d.clone()]
            });
            return Ok(());
        }
        if args.format == "formatted" {
            return output::emit_formatted(
                &payload,
                format,
                |r| r.differences.join("\n"),
                |r| r.differences.join("\n"),
                |r| r.differences.join("\t"),
            );
        }
        return output::emit_json(&payload);
    }

    if same {
        let _ = crate::cli::colors::MsStyles::info_symbol();
        println!("No differences.");
    } else {
        let support = crate::cli::colors::ColorSupport::None;
        for diff in diffs {
            let formatted = if diff.contains("only in A") {
                crate::cli::colors::styled(
                    &diff,
                    |s| crate::cli::colors::MsStyles::diff_remove(s),
                    support,
                )
            } else if diff.contains("only in B") {
                crate::cli::colors::styled(
                    &diff,
                    |s| crate::cli::colors::MsStyles::diff_add(s),
                    support,
                )
            } else {
                crate::cli::colors::styled(
                    &diff,
                    |s| crate::cli::colors::MsStyles::diff_change(s),
                    support,
                )
            };
            println!("- {formatted}");
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct DiffReport {
    skill_a: String,
    skill_b: String,
    same: bool,
    differences: Vec<String>,
}

fn read_diff_input(path: &Path) -> Result<SkillSpec> {
    let markdown = std::fs::read_to_string(path)?;
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        return parse_canonical_spec(path, &markdown);
    }
    if path.file_name().is_some_and(|name| name == "SKILL.md") {
        return Ok(read_skill_package(path, &markdown)?.0);
    }
    crate::core::spec_lens::parse_markdown(&markdown)
}

fn diff_specs(a: &SkillSpec, b: &SkillSpec, structure_only: bool) -> Result<Vec<String>> {
    // Compare the serialized spec so new metadata, composition options and block
    // identities cannot silently fall outside the semantic diff.
    let mut diffs = Vec::new();
    compare_values(
        "",
        &serde_json::to_value(a)?,
        &serde_json::to_value(b)?,
        structure_only,
        &mut diffs,
    );
    Ok(diffs)
}

fn compare_values(
    path: &str,
    a: &serde_json::Value,
    b: &serde_json::Value,
    structure_only: bool,
    diffs: &mut Vec<String>,
) {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(left), Value::Object(right)) => {
            let keys: std::collections::BTreeSet<_> = left.keys().chain(right.keys()).collect();
            for key in keys {
                if structure_only
                    && key == "content"
                    && path.starts_with("sections[")
                    && path.contains("].blocks[")
                {
                    continue;
                }
                let field = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (left.get(key), right.get(key)) {
                    (Some(x), Some(y)) => compare_values(&field, x, y, structure_only, diffs),
                    (Some(_), None) => diffs.push(format!("{field} only in A")),
                    (None, Some(_)) => diffs.push(format!("{field} only in B")),
                    (None, None) => unreachable!(),
                }
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            if left.len() != right.len() {
                diffs.push(format!("{path}.count: {} != {}", left.len(), right.len()));
            }
            for (index, (x, y)) in left.iter().zip(right).enumerate() {
                compare_values(&format!("{path}[{index}]"), x, y, structure_only, diffs);
            }
        }
        _ if a != b => diffs.push(format!("{path} differs")),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::spec_lens::compile_markdown;
    use crate::core::{BlockType, SkillBlock, SkillSection};

    #[test]
    fn equal_markdown_can_have_different_canonical_block_identities() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SKILL.md");
        let mut a = SkillSpec::new("demo", "Demo");
        a.sections.push(SkillSection {
            id: "custom-section".into(),
            title: "Notes".into(),
            blocks: vec![SkillBlock {
                id: "stable-block".into(),
                block_type: BlockType::Rule,
                content: "Preserve this identity.".into(),
            }],
        });
        let mut b = a.clone();
        b.sections[0].blocks[0].id = "different-block".into();
        assert_eq!(compile_markdown(&a), compile_markdown(&b));
        std::fs::write(&path, compile_markdown(&a)).unwrap();
        std::fs::write(
            dir.path().join("skill.spec.json"),
            serde_json::to_vec(&a).unwrap(),
        )
        .unwrap();
        let original = read_diff_input(&path).unwrap();
        assert_eq!(
            diff_specs(&original, &b, true).unwrap(),
            ["sections[0].blocks[0].id differs"]
        );
        b = a;
        b.sections[0].blocks[0].content.push('!');
        assert!(diff_specs(&original, &b, true).unwrap().is_empty());
        assert_eq!(
            diff_specs(&original, &b, false).unwrap(),
            ["sections[0].blocks[0].content differs"]
        );
        std::fs::write(&path, compile_markdown(&b)).unwrap();
        assert!(read_diff_input(&path).is_err());
    }
}
