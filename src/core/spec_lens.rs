//! Round-trip spec <-> markdown mapping

use serde_json::Value as JsonValue;

use super::skill::{BlockType, SkillBlock, SkillMetadata, SkillSection, SkillSpec};
use super::slicing::{code_fence_end, code_fence_start};
use crate::error::{MsError, Result};

const PREAMBLE_SECTION_ID: &str = "__preamble";

/// Bidirectional mapping between `SkillSpec` and SKILL.md.
pub struct SpecLens;

impl SpecLens {
    /// Compile a `SkillSpec` to deterministic markdown.
    #[must_use]
    pub fn compile(&self, spec: &SkillSpec) -> String {
        compile_markdown(spec)
    }

    /// Parse markdown into a `SkillSpec`.
    pub fn parse(&self, md: &str) -> Result<SkillSpec> {
        parse_markdown(md)
    }

    /// Verify round-trip stability for a spec.
    pub fn verify_roundtrip(&self, spec: &SkillSpec) -> Result<()> {
        let md = self.compile(spec);
        let parsed = self.parse(&md)?;
        if !spec_equivalent(spec, &parsed)? {
            return Err(MsError::ValidationFailed(
                "round-trip spec mismatch".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct FrontmatterSpec {
    #[serde(flatten)]
    metadata: SkillMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extends: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    replace_rules: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    replace_examples: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    replace_pitfalls: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    replace_checklist: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    includes: Vec<super::skill::SkillInclude>,
}

fn classify_markdown_block(
    section_id: &str,
    section_title: &str,
    content: &str,
    is_fenced_code: bool,
) -> BlockType {
    let sec_id = section_id.to_ascii_lowercase();
    let sec_title = section_title.to_ascii_lowercase();
    let is_command_section = matches!(
        sec_id.as_str(),
        "commands" | "command" | "cli" | "cli-commands" | "quick-commands" | "command-reference"
    ) || sec_title == "commands"
        || sec_title == "cli";

    if is_fenced_code {
        if is_command_section {
            return BlockType::Command;
        }
        return BlockType::Code;
    }

    // Check task list syntax first (`- [ ] `, `- [x] `, `* [ ] `, etc.)
    let has_checkbox = content.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("- [ ] ")
            || trimmed.starts_with("- [x] ")
            || trimmed.starts_with("- [X] ")
            || trimmed.starts_with("* [ ] ")
            || trimmed.starts_with("* [x] ")
            || trimmed.starts_with("* [X] ")
    });
    if has_checkbox
        || sec_id.contains("checklist")
        || sec_title.contains("checklist")
        || matches!(sec_id.as_str(), "verification" | "pre-flight" | "preflight")
    {
        return BlockType::Checklist;
    }

    if sec_id.contains("pitfall")
        || sec_id.contains("antipattern")
        || sec_id.contains("anti-pattern")
        || sec_id.contains("mistake")
        || sec_id.contains("gotcha")
        || sec_id.contains("caveat")
        || sec_title.contains("pitfall")
        || sec_title.contains("anti-pattern")
        || sec_title.contains("mistake")
        || sec_title.contains("gotcha")
    {
        return BlockType::Pitfall;
    }

    if sec_id.contains("rule")
        || sec_id.contains("guideline")
        || sec_id.contains("principle")
        || sec_id.contains("invariant")
        || sec_id.contains("policy")
        || sec_id.contains("policies")
        || sec_id.contains("best-practice")
        || sec_id.contains("constraint")
        || sec_title.contains("rule")
        || sec_title.contains("guideline")
        || sec_title.contains("principle")
        || sec_title.contains("invariant")
        || sec_title.contains("best practice")
    {
        return BlockType::Rule;
    }

    if is_command_section
        || content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .all(|l| l.trim_start().starts_with("$ "))
            && !content.trim().is_empty()
    {
        return BlockType::Command;
    }

    BlockType::Text
}

/// Parse a SKILL.md file into a `SkillSpec`.
/// Why the frontmatter of `content` can't be read, if it can't. `parse_markdown` carries
/// on without it, so a caller that takes files from elsewhere asks here first.
#[must_use]
pub fn frontmatter_error(content: &str) -> Option<String> {
    let mut lines = content.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut yaml = Vec::new();
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        yaml.push(line);
    }
    if !closed {
        return Some("unterminated YAML frontmatter (missing closing '---')".to_string());
    }
    serde_yaml::from_str::<FrontmatterSpec>(&yaml.join("\n"))
        .err()
        .map(|err| err.to_string())
}

pub fn parse_markdown(content: &str) -> Result<SkillSpec> {
    let mut name = String::new();
    let mut description_lines = Vec::new();
    let mut sections: Vec<SkillSection> = Vec::new();
    let mut frontmatter = FrontmatterSpec::default();

    let mut current_section: Option<SkillSection> = None;
    let mut in_description = false;
    let mut in_code_block = false;
    let mut code_fence = None;
    let mut conditional_lines: Vec<String> = Vec::new();
    let mut conditional_fence = None;
    let mut code_lines: Vec<String> = Vec::new();
    let mut paragraph_lines: Vec<String> = Vec::new();
    let mut in_frontmatter = false;
    let mut frontmatter_lines: Vec<String> = Vec::new();
    let mut lines_iter = content.lines().peekable();

    // Check for frontmatter start
    if let Some(first_line) = lines_iter.peek() {
        if first_line.trim() == "---" {
            in_frontmatter = true;
            lines_iter.next(); // Consume first ---
        }
    }

    let flush_paragraph = |section: &mut SkillSection, lines: &mut Vec<String>| {
        if lines.is_empty() {
            return;
        }
        let content = lines.join("\n").trim_end().to_string();
        lines.clear();
        if content.is_empty() {
            return;
        }
        let block_type = classify_markdown_block(&section.id, &section.title, &content, false);
        section.blocks.push(SkillBlock {
            id: format!("{}-block-{}", section.id, section.blocks.len() + 1),
            block_type,
            content,
        });
    };

    for line in lines_iter {
        if in_frontmatter {
            if line.trim() == "---" {
                in_frontmatter = false;
                let yaml = frontmatter_lines.join("\n");
                match serde_yaml::from_str::<FrontmatterSpec>(&yaml) {
                    Ok(fm) => frontmatter = fm,
                    Err(e) => eprintln!("Failed to parse frontmatter: {e}\nYAML:\n{yaml}"),
                }
                continue;
            }
            frontmatter_lines.push(line.to_string());
            continue;
        }

        // Fenced preamble examples are body content, not the H1's description.
        // Enter code mode below before any following directive-shaped lines.
        if !in_code_block && conditional_lines.is_empty() && code_fence_start(line).is_some() {
            in_description = false;
        }

        // A conditional scope is one atomic block. Splitting it at blank
        // lines or code fences would leave later instructions unguarded.
        // Keep nested markdown intact, and treat directives inside code as
        // literal examples rather than as control syntax.
        if !conditional_lines.is_empty() {
            if let Some(fence) = conditional_fence {
                if code_fence_end(line, fence) {
                    conditional_fence = None;
                }
                conditional_lines.push(line.to_string());
                continue;
            }
            if let Some(fence) = code_fence_start(line) {
                conditional_fence = Some(fence);
                conditional_lines.push(line.to_string());
                continue;
            }
            let directive = line
                .trim()
                .strip_prefix(":::")
                .and_then(|rest| rest.strip_suffix(":::"))
                .map(str::trim);
            if directive.is_some_and(|inner| inner == "if" || inner.starts_with("if ")) {
                return Err(MsError::ValidationFailed(
                    "nested conditional blocks are not supported; use separate conditional scopes"
                        .to_string(),
                ));
            }
            conditional_lines.push(line.to_string());
            if directive.is_some_and(|inner| {
                inner.eq_ignore_ascii_case("endif") || inner.eq_ignore_ascii_case("end")
            }) {
                let section = current_section.get_or_insert_with(|| SkillSection {
                    id: PREAMBLE_SECTION_ID.to_string(),
                    title: String::new(),
                    blocks: Vec::new(),
                });
                let content = conditional_lines.join("\n");
                conditional_lines.clear();
                let block_type =
                    classify_markdown_block(&section.id, &section.title, &content, false);
                section.blocks.push(SkillBlock {
                    id: format!("{}-block-{}", section.id, section.blocks.len() + 1),
                    block_type,
                    content,
                });
            }
            continue;
        }

        if !in_code_block {
            if let Some(inner) = line
                .trim()
                .strip_prefix(":::")
                .and_then(|rest| rest.strip_suffix(":::"))
                .map(str::trim)
            {
                if inner == "if" || inner.starts_with("if ") {
                    let expr = inner.strip_prefix("if").unwrap_or("").trim();
                    if super::skill::SlicePredicate::parse(expr).is_none() {
                        return Err(MsError::ValidationFailed(format!(
                            "invalid conditional predicate: {expr}"
                        )));
                    }
                    if let Some(section) = current_section.as_mut() {
                        flush_paragraph(section, &mut paragraph_lines);
                    }
                    in_description = false;
                    conditional_lines.push(line.to_string());
                    continue;
                }
                if inner.eq_ignore_ascii_case("endif") || inner.eq_ignore_ascii_case("end") {
                    return Err(MsError::ValidationFailed(
                        "conditional end directive has no matching if directive".to_string(),
                    ));
                }
            }
        }

        // Consult the code-fence state BEFORE heading detection. A start-of-line
        // `# ` / `## ` that appears inside a fenced code block is code (e.g. a
        // shell comment), not a markdown heading. Without the `!in_code_block`
        // guard these lines hit the heading branches and `continue`, so they
        // never reach the code accumulator below — truncating/emptying the
        // fenced block and mis-splitting sections in the normalized SKILL.md
        // that `ms load --full` and the MCP `load` server serve (issue #134).
        if let Some(title) = line.strip_prefix("# ").filter(|_| !in_code_block) {
            name = title.trim().to_string();
            // The first paragraph may be either the canonical description
            // repeated by `compile_markdown`, or distinct body prose written
            // below the H1. Collect it first and disambiguate after parsing so
            // canonical output remains stable while real preamble content is
            // retained (issue #150).
            in_description = true;
            continue;
        }

        if let Some(title) = line.strip_prefix("## ").filter(|_| !in_code_block) {
            if let Some(section) = current_section.as_mut() {
                flush_paragraph(section, &mut paragraph_lines);
            }
            if let Some(section) = current_section.take() {
                sections.push(section);
            }
            current_section = Some(SkillSection {
                id: slugify(title),
                title: title.trim().to_string(),
                blocks: Vec::new(),
            });
            in_description = false;
            continue;
        }

        if in_description {
            if line.trim().is_empty() {
                if !description_lines.is_empty() {
                    in_description = false;
                }
            } else {
                description_lines.push(line.trim_end().to_string());
            }
            continue;
        }

        if current_section.is_none() && !line.trim().is_empty() {
            current_section = Some(SkillSection {
                id: PREAMBLE_SECTION_ID.to_string(),
                title: String::new(),
                blocks: Vec::new(),
            });
        }

        let Some(section) = current_section.as_mut() else {
            continue;
        };

        if (!in_code_block && code_fence_start(line).is_some())
            || code_fence.is_some_and(|fence| code_fence_end(line, fence))
        {
            if in_code_block {
                code_lines.push(line.to_string());
                let content = code_lines.join("\n");
                code_lines.clear();
                in_code_block = false;
                code_fence = None;
                flush_paragraph(section, &mut paragraph_lines);
                let block_type =
                    classify_markdown_block(&section.id, &section.title, &content, true);
                section.blocks.push(SkillBlock {
                    id: format!("{}-block-{}", section.id, section.blocks.len() + 1),
                    block_type,
                    content,
                });
            } else {
                flush_paragraph(section, &mut paragraph_lines);
                in_code_block = true;
                code_fence = code_fence_start(line);
                code_lines.push(line.to_string());
            }
            continue;
        }

        if in_code_block {
            code_lines.push(line.to_string());
            continue;
        }

        if line.trim().is_empty() {
            flush_paragraph(section, &mut paragraph_lines);
        } else {
            paragraph_lines.push(line.trim_end().to_string());
        }
    }

    if !conditional_lines.is_empty() {
        return Err(MsError::ValidationFailed(
            "unterminated conditional block (missing '::: endif :::')".to_string(),
        ));
    }
    if let Some(section) = current_section.as_mut() {
        flush_paragraph(section, &mut paragraph_lines);
    }
    if in_code_block && !code_lines.is_empty() {
        if let Some(section) = current_section.as_mut() {
            let content = code_lines.join("\n");
            let block_type = classify_markdown_block(&section.id, &section.title, &content, true);
            section.blocks.push(SkillBlock {
                id: format!("{}-block-{}", section.id, section.blocks.len() + 1),
                block_type,
                content,
            });
        }
    }

    if let Some(section) = current_section.take() {
        sections.push(section);
    }

    let mut metadata = frontmatter.metadata;

    // Derive the skill id honoring the Anthropic SKILL.md contract where `name`
    // is the required identity field. Precedence: an explicit frontmatter `id:`,
    // then an H1 `# ` title, then the frontmatter `name:`. A name-only SKILL.md
    // (no `id:`, no H1, body starting with prose or `## `) must still yield a
    // stable slugified id rather than an empty one that `ms index` rejects
    // (issue #141).
    let id = if !metadata.id.is_empty() {
        metadata.id.clone()
    } else if !name.is_empty() {
        slugify(&name)
    } else if !metadata.name.is_empty() {
        slugify(&metadata.name)
    } else {
        String::new()
    };

    let extracted_description = description_lines.join("\n").trim().to_string();

    // Without frontmatter, the first post-H1 paragraph is the description. If
    // frontmatter already supplied a description, an exact repeated paragraph
    // is compiler-generated canonical text; any distinct paragraph is body
    // content and belongs at the front of the heading-less preamble section.
    if metadata.description.is_empty() {
        metadata.description = extracted_description;
    } else if !extracted_description.is_empty()
        && extracted_description.trim() != metadata.description.trim()
    {
        let preamble = if sections
            .first()
            .is_some_and(|section| section.id == PREAMBLE_SECTION_ID)
        {
            &mut sections[0]
        } else {
            sections.insert(
                0,
                SkillSection {
                    id: PREAMBLE_SECTION_ID.to_string(),
                    title: String::new(),
                    blocks: Vec::new(),
                },
            );
            &mut sections[0]
        };
        preamble.blocks.insert(
            0,
            SkillBlock {
                id: String::new(),
                block_type: BlockType::Text,
                content: extracted_description,
            },
        );
        for (index, block) in preamble.blocks.iter_mut().enumerate() {
            block.id = format!("{PREAMBLE_SECTION_ID}-block-{}", index + 1);
        }
    }

    // If name wasn't in frontmatter, use extracted one
    if metadata.name.is_empty() {
        metadata.name = name;
    }

    if metadata.version.is_empty() {
        metadata.version = "0.1.0".to_string();
    }

    metadata.id = id;

    Ok(SkillSpec {
        format_version: SkillSpec::FORMAT_VERSION.to_string(),
        metadata,
        sections,
        extends: frontmatter.extends,
        replace_rules: frontmatter.replace_rules,
        replace_examples: frontmatter.replace_examples,
        replace_pitfalls: frontmatter.replace_pitfalls,
        replace_checklist: frontmatter.replace_checklist,
        includes: frontmatter.includes,
    })
}

/// Compile a `SkillSpec` back to markdown.
#[must_use]
pub fn compile_markdown(spec: &SkillSpec) -> String {
    let mut output = markdown_header(spec);
    render_body(&mut output, spec, |_, _, _| {});
    output
}

/// Adopt a Markdown projection without transferring canonical identities or
/// provenance from an unrelated block. Check the resulting view before any write.
pub(crate) fn import_markdown_edits(before: &SkillSpec, edited: &str) -> Result<SkillSpec> {
    use std::collections::HashSet;
    let edited = edited.replace("\r\n", "\n");
    if let Some(error) = frontmatter_error(&edited) {
        return Err(MsError::ValidationFailed(format!(
            "invalid YAML frontmatter: {error}"
        )));
    }
    let baseline = compile_markdown(before);
    if baseline.trim_end() == edited.trim_end() {
        return Ok(before.clone());
    }
    let projected = parse_markdown(&baseline)?;
    let mut updated = parse_markdown(&edited)?;
    // The loose-file parser supplies defaults (e.g. a version) for fields
    // absent or empty. A compiled package carries its actual metadata here.
    let document = import_document(&edited)?;
    updated.metadata = serde_yaml::from_value::<FrontmatterSpec>(document.0.clone())
        .map_err(|err| MsError::ValidationFailed(format!("invalid canonical frontmatter: {err}")))?
        .metadata;
    if projected.sections.len() != before.sections.len()
        || projected
            .sections
            .iter()
            .zip(&before.sections)
            .any(|(view, original)| view.title != original.title)
    {
        return Err(import_ambiguity("canonical section boundaries"));
    }
    fn titles(spec: &SkillSpec) -> Vec<&str> {
        spec.sections.iter().map(|s| s.title.as_str()).collect()
    }
    let sections = match_import_items(&titles(&projected), &titles(&updated))?;
    let mut section_ids: HashSet<String> = before.sections.iter().map(|s| s.id.clone()).collect();
    let mut block_ids: HashSet<String> = before
        .sections
        .iter()
        .flat_map(|s| s.blocks.iter().map(|b| b.id.clone()))
        .collect();
    for (section, original_index) in updated.sections.iter_mut().zip(sections) {
        let Some(index) = original_index else {
            section.id = fresh_id(&mut section_ids, &section.id);
            for block in &mut section.blocks {
                block.id = fresh_id(&mut block_ids, &block.id);
            }
            continue;
        };
        import_section(
            &before.sections[index],
            &projected.sections[index],
            section,
            &mut block_ids,
        )?;
    }
    let rendered = compile_markdown(&updated);
    if import_document(&rendered)? != document {
        return Err(MsError::ValidationFailed(
            "the canonical spec cannot reproduce the edited SKILL.md without losing content; reconcile its frontmatter and body or edit the structured spec".into(),
        ));
    }
    Ok(updated)
}

fn import_section(
    original: &SkillSection,
    view: &SkillSection,
    edited: &mut SkillSection,
    reserved: &mut std::collections::HashSet<String>,
) -> Result<()> {
    fn paragraphs(s: &SkillSection) -> Vec<&str> {
        s.blocks.iter().map(|b| b.content.as_str()).collect()
    }
    fn unfenced(text: &str) -> Option<&str> {
        text.strip_prefix("```\n")?.strip_suffix("\n```")
    }
    edited.id.clone_from(&original.id);
    let old_text = paragraphs(view);
    let new_text = paragraphs(edited);
    if old_text == new_text {
        // A single canonical block may span several Markdown paragraphs.
        edited.blocks.clone_from(&original.blocks);
        return Ok(());
    }
    if view.blocks.len() != original.blocks.len()
        || !old_text.iter().zip(&original.blocks).all(|(&text, block)| {
            let canonical = block.content.trim_end();
            text == canonical || unfenced(text) == Some(canonical)
        })
    {
        return Err(import_ambiguity("canonical block boundaries"));
    }
    let matches = match_import_items(&old_text, &new_text)?;
    for (block, old_index) in edited.blocks.iter_mut().zip(matches) {
        let Some(i) = old_index else {
            block.id = fresh_id(reserved, &block.id);
            continue;
        };
        let old = &original.blocks[i];
        if block.content == old_text[i] {
            block.clone_from(old);
            continue;
        }
        block.id.clone_from(&old.id);
        block.block_type.clone_from(&old.block_type);
        // Remove only a fence the compiler itself added to this block.
        if old_text[i] != old.content.trim_end()
            && let Some(inner) = unfenced(&block.content)
        {
            block.content = inner.to_owned();
        }
    }
    Ok(())
}

fn import_document(input: &str) -> Result<(serde_yaml::Value, &str)> {
    let (header, body) = input
        .strip_prefix("---\n")
        .and_then(|s| s.split_once("\n---\n"))
        .ok_or_else(|| {
            MsError::ValidationFailed("expected the package's canonical YAML frontmatter".into())
        })?;
    Ok((
        serde_yaml::from_str(header)
            .map_err(|err| MsError::ValidationFailed(format!("invalid frontmatter: {err}")))?,
        body.trim_end(),
    ))
}

fn import_ambiguity(what: &str) -> MsError {
    MsError::ValidationFailed(format!(
        "cannot unambiguously match {what}; use the structured editor to preserve block identities"
    ))
}

/// Match uniquely recognizable items even after moves. Between ordered anchors
/// a single replacement can inherit its old ID. Multiple replacements cannot.
fn match_import_items(old: &[&str], new: &[&str]) -> Result<Vec<Option<usize>>> {
    use std::collections::HashMap;
    if old == new {
        return Ok((0..old.len()).map(Some).collect());
    }
    let mut old_positions = HashMap::new();
    for (i, text) in old.iter().enumerate() {
        old_positions
            .entry(text)
            .and_modify(|pos| *pos = None)
            .or_insert(Some(i));
    }
    let mut used = vec![false; old.len()];
    let mut matched = vec![None; new.len()];
    for (j, text) in new.iter().enumerate() {
        if let Some(pos) = old_positions.get(text) {
            let i = pos.ok_or_else(|| import_ambiguity("repeated content"))?;
            if std::mem::replace(&mut used[i], true) {
                return Err(import_ambiguity("repeated content"));
            }
            matched[j] = Some(i);
        }
    }
    if used.iter().all(|b| *b) || matched.iter().all(Option::is_some) {
        return Ok(matched);
    }
    let anchors = matched
        .iter()
        .enumerate()
        .filter_map(|(j, &i)| i.map(|i| (i, j)))
        .chain(std::iter::once((old.len(), new.len())))
        .collect::<Vec<_>>();
    let (mut start_old, mut start_new) = (0, 0);
    for (i, j) in anchors {
        if i < start_old {
            return Err(import_ambiguity("moves mixed with replacements"));
        }
        if i > start_old && j > start_new {
            if i - start_old != 1 || j - start_new != 1 {
                return Err(import_ambiguity("adjacent replacements"));
            }
            matched[start_new] = Some(start_old);
        }
        (start_old, start_new) = (i + 1, j + 1);
    }
    Ok(matched)
}

pub(super) fn fresh_id(reserved: &mut std::collections::HashSet<String>, base: &str) -> String {
    if reserved.insert(base.to_owned()) {
        return base.to_owned();
    }
    for n in 2.. {
        let id = format!("{base}-{n}");
        if reserved.insert(id.clone()) {
            return id;
        }
    }
    unreachable!()
}

/// Produce archive source maps during rendering, before identical text can be
/// confused with frontmatter, headings, earlier blocks or generated fences.
pub(crate) fn compile_with_lens(
    spec: &SkillSpec,
) -> Result<(String, super::skill::SpecLensMapping)> {
    render_with_lens(markdown_header(spec), spec)
}

pub(crate) fn render_with_lens(
    mut output: String,
    spec: &SkillSpec,
) -> Result<(String, super::skill::SpecLensMapping)> {
    let mut ranges = Vec::new();
    render_body(&mut output, spec, |section, block, range| {
        ranges.push((section, block, range));
    });
    let offset = |value: usize| {
        u32::try_from(value.min(output.len())).map_err(|_| {
            MsError::ValidationFailed("compiled document exceeds the spec lens offset limit".into())
        })
    };
    let mut blocks = Vec::with_capacity(ranges.len());
    for (section, block, range) in ranges {
        let block_type = serde_json::to_value(&block.block_type)?;
        blocks.push(super::skill::BlockLens {
            block_id: block.id.clone(),
            section: section.title.clone(),
            block_type: block_type.as_str().unwrap_or("text").to_owned(),
            byte_range: (offset(range.start)?, offset(range.end)?),
        });
    }
    Ok((
        output,
        super::skill::SpecLensMapping {
            format_version: spec.format_version.clone(),
            blocks,
        },
    ))
}

fn markdown_header(spec: &SkillSpec) -> String {
    let mut output = String::new();

    // Serialize metadata and composition fields to YAML frontmatter
    let frontmatter = FrontmatterSpec {
        metadata: spec.metadata.clone(),
        extends: spec.extends.clone(),
        replace_rules: spec.replace_rules,
        replace_examples: spec.replace_examples,
        replace_pitfalls: spec.replace_pitfalls,
        replace_checklist: spec.replace_checklist,
        includes: spec.includes.clone(),
    };
    if let Ok(yaml) = serde_yaml::to_string(&frontmatter) {
        output.push_str("---\n");
        output.push_str(yaml.trim());
        output.push_str("\n---\n\n");
    }

    output
}

pub(crate) fn markdown_body(spec: &SkillSpec) -> String {
    let mut output = String::new();
    render_body(&mut output, spec, |_, _, _| {});
    output
}

fn render_body<'a>(
    output: &mut String,
    spec: &'a SkillSpec,
    mut record: impl FnMut(&'a SkillSection, &'a SkillBlock, std::ops::Range<usize>),
) {
    output.push_str(&format!("# {}\n\n", spec.metadata.name));

    if !spec.metadata.description.is_empty() {
        output.push_str(spec.metadata.description.trim_end());
        output.push_str("\n\n");
    }

    for section in &spec.sections {
        if section.id != PREAMBLE_SECTION_ID || !section.title.is_empty() {
            output.push_str(&format!("## {}\n\n", section.title));
        }
        for block in &section.blocks {
            let content = block.content.trim_end();
            let first_line = content.lines().next().unwrap_or("");
            let starts_with_directive = first_line
                .trim()
                .strip_prefix(":::")
                .and_then(|rest| rest.strip_suffix(":::"))
                .map(str::trim)
                .is_some_and(|inner| inner.starts_with("if ") || inner.starts_with("requires "));
            let wrap = matches!(block.block_type, BlockType::Code | BlockType::Command)
                && code_fence_start(first_line).is_none()
                && !content.starts_with("$ ")
                && !starts_with_directive;
            if wrap {
                output.push_str("```\n");
            }
            let start = output.len() + content.len() - content.trim_start().len();
            output.push_str(content);
            record(section, block, start..output.len());
            if wrap {
                output.push_str("\n```");
            }
            output.push_str("\n\n");
        }
    }

    output.truncate(output.trim_end().len());
    output.push('\n');
}

pub(crate) fn slugify(input: &str) -> String {
    let lowered = input.trim().to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut last_was_dash = false;

    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }

    out.trim_matches('-').to_string()
}

fn spec_equivalent(left: &SkillSpec, right: &SkillSpec) -> Result<bool> {
    let left_json = serde_json::to_value(left)
        .map_err(|err| MsError::ValidationFailed(format!("serialize spec: {err}")))?;
    let right_json = serde_json::to_value(right)
        .map_err(|err| MsError::ValidationFailed(format!("serialize spec: {err}")))?;
    Ok(json_equivalent(&left_json, &right_json))
}

fn json_equivalent(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Array(a), JsonValue::Array(b)) => a == b,
        (JsonValue::Object(a), JsonValue::Object(b)) => a == b,
        _ => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlockType, PREAMBLE_SECTION_ID, SpecLens, compile_markdown, frontmatter_error,
        parse_markdown,
    };

    #[test]
    fn markdown_import_preserves_code_storage_and_unmodified_compound_blocks() {
        let mut spec = parse_markdown(
            "# Example\n\nGuide.\n\n## Verify\n\ncargo test\n\n## References\n\nRead more.",
        )
        .unwrap();
        spec.sections[0].blocks[0].block_type = BlockType::Command;
        spec.sections[0].blocks[0].id = "run-tests".into();
        spec.sections[1].blocks[0].content = "One paragraph.\n\nAnother paragraph.".into();
        let edited = compile_markdown(&spec).replace("cargo test", "cargo test --locked");
        let imported = super::import_markdown_edits(&spec, &edited).unwrap();
        let block = &imported.sections[0].blocks[0];
        assert_eq!(block.content, "cargo test --locked");
        assert_eq!(block.block_type, BlockType::Command);
        assert_eq!(block.id, "run-tests");
        assert_eq!(imported.sections[1].blocks.len(), 1);
        assert_eq!(compile_markdown(&imported), edited);
    }

    #[test]
    fn markdown_import_rejects_ambiguous_replacements_and_unrepresentable_fields() {
        let spec = parse_markdown("# Example\n\nGuide.\n\n## Rules\n\nFirst.\n\nSecond.").unwrap();
        let base = compile_markdown(&spec);
        let edited = base.replace("First.", "One.").replace("Second.", "Two.");
        assert!(
            super::import_markdown_edits(&spec, &edited)
                .unwrap_err()
                .to_string()
                .contains("adjacent replacements")
        );
        let unknown = base.replacen("---\n", "---\nteam-specific: preserve-me\n", 1);
        assert!(
            super::import_markdown_edits(&spec, &unknown)
                .unwrap_err()
                .to_string()
                .contains("losing content")
        );
    }

    #[test]
    fn source_map_points_to_each_emitted_block_despite_repeated_unicode_text() {
        let mut spec =
            parse_markdown("# Résumé\n\nRepeated café.\n\n## Rules\n\nRepeated café.\n").unwrap();
        let section = &mut spec.sections[0];
        let mut duplicate = section.blocks[0].clone();
        duplicate.id = "second".into();
        duplicate.block_type = BlockType::Code;
        duplicate.content = "  Repeated café.  ".into();
        section.blocks.push(duplicate);
        let mut empty = section.blocks[0].clone();
        empty.id = "empty".into();
        empty.content = " \n".into();
        section.blocks.push(empty);
        let (compiled, mapping) = super::compile_with_lens(&spec).unwrap();
        assert_eq!(compiled, compile_markdown(&spec));
        let body_start = compiled.find("## Rules\n").unwrap();
        let ranges: Vec<_> = mapping
            .blocks
            .iter()
            .map(|block| {
                let (start, end) = block.byte_range;
                start as usize..end as usize
            })
            .collect();
        assert_eq!(ranges.len(), 3);
        assert!(ranges[0].start > body_start);
        assert!(ranges[1].start > ranges[0].end);
        assert_eq!(&compiled[ranges[0].clone()], "Repeated café.");
        assert_eq!(&compiled[ranges[1].clone()], "Repeated café.");
        assert!(ranges[2].is_empty() && ranges[2].end <= compiled.len());
        assert_eq!(mapping.blocks[1].block_id, "second");
        assert_eq!(mapping.blocks[1].block_type, "code");
    }

    #[test]
    fn conditional_scopes_preserve_paragraphs_code_and_inner_headings() {
        let md = "# Scoped Skill\n\nDescription.\n\n## Rules\n\nAlways before.\n\n\
            ::: if file:enabled.flag :::\nGATED_FIRST\n\nGATED_SECOND\n\n\
            ```sh\necho GATED_CODE\n```\n\n## Gated subsection\nGATED_LAST\n\
            ::: endif :::\n\nAlways after.\n";
        let spec = parse_markdown(md).unwrap();
        assert_eq!(spec.sections.len(), 1);
        assert_eq!(spec.sections[0].blocks.len(), 3);
        let slices = crate::core::slicing::SkillSlicer::slice(&spec).slices;
        assert_eq!(slices.len(), 3);
        assert!(slices[0].condition.is_none());
        assert!(slices[2].condition.is_none());
        let guarded = &slices[1];
        assert!(guarded.condition.is_some());
        for expected in ["GATED_FIRST", "GATED_SECOND", "GATED_CODE", "GATED_LAST"] {
            assert!(
                guarded.content.contains(expected),
                "{expected} escaped its scope"
            );
        }
        assert!(!guarded.content.contains("::: if"));
        assert!(!guarded.content.contains("::: endif"));
        let dir = tempfile::tempdir().unwrap();
        assert!(!guarded.condition.as_ref().unwrap().evaluate(dir.path()));
        std::fs::write(dir.path().join("enabled.flag"), "").unwrap();
        assert!(guarded.condition.as_ref().unwrap().evaluate(dir.path()));
        let compiled = compile_markdown(&spec);
        let reparsed = parse_markdown(&compiled).unwrap();
        assert_eq!(compile_markdown(&reparsed), compiled);
    }

    #[test]
    fn command_conditions_roundtrip_with_compact_or_indented_directives() {
        for opening in [
            "::: if file:enabled.flag :::",
            "  ::: if file:enabled.flag :::",
            ":::if file:enabled.flag:::",
        ] {
            let md = format!(
                "# Command Skill\n\nDescription.\n\n## Commands\n\n\
                 {opening}\necho guarded\n:::endif:::\n"
            );
            let spec = parse_markdown(&md).unwrap();
            let compiled = compile_markdown(&spec);
            let reparsed = parse_markdown(&compiled).unwrap();
            let slices = crate::core::slicing::SkillSlicer::slice(&reparsed).slices;
            assert_eq!(slices.len(), 1);
            assert_eq!(
                slices[0].condition.as_ref().unwrap().expr,
                "file:enabled.flag"
            );
            assert_eq!(slices[0].content, "echo guarded");
            assert_eq!(compile_markdown(&reparsed), compiled);
        }
    }

    #[test]
    fn conditional_preamble_is_not_unconditional_metadata() {
        let spec = parse_markdown(
            "# Conditional Intro\n\n::: if file:enabled.flag :::\n\
             GATED_INTRO\n\nGATED_DETAILS\n::: endif :::\n",
        )
        .unwrap();
        assert!(!spec.metadata.description.contains("GATED"));
        let slices = crate::core::slicing::SkillSlicer::slice(&spec).slices;
        assert_eq!(slices.len(), 1);
        assert!(slices[0].condition.is_some());
        assert!(slices[0].content.contains("GATED_DETAILS"));
    }

    #[test]
    fn malformed_conditional_scopes_fail_closed() {
        for body in [
            "::: if file:x :::\nUnterminated.",
            "::: if :::\nNo predicate.\n::: endif :::",
            "::: endif :::\nNo opener.",
            "::: if unknown:x :::\nInvalid predicate.\n::: endif :::",
            "::: if file:x :::\n::: if file:y :::\nNested.\n::: endif :::\n::: endif :::",
        ] {
            let md = format!("# Invalid Skill\n\nDescription.\n\n## Rules\n\n{body}\n");
            assert!(parse_markdown(&md).is_err(), "{body}");
        }
    }

    #[test]
    fn fenced_preamble_directives_are_literal_examples() {
        let md = "# Example\n\n````markdown\n::: if file:missing.flag :::\n\
            LITERAL_EXAMPLE\n::: endif :::\n````\n\n## Rules\n\nAlways.\n";
        let spec = parse_markdown(md).unwrap();
        assert!(spec.metadata.description.is_empty());
        let slices = crate::core::slicing::SkillSlicer::slice(&spec).slices;
        assert_eq!(slices.len(), 2);
        assert!(slices[0].condition.is_none());
        assert!(slices[0].content.contains("::: if file:missing.flag :::"));
        assert!(slices[0].content.contains("LITERAL_EXAMPLE"));
        let compiled = compile_markdown(&spec);
        assert_eq!(
            compile_markdown(&parse_markdown(&compiled).unwrap()),
            compiled
        );
    }

    #[test]
    fn directive_examples_inside_fences_remain_literal() {
        for fence in ["````", "~~~~"] {
            let md = format!(
                "# Fence Skill\n\nDescription.\n\n## Commands\n\n\
                 ::: if file:enabled.flag :::\n{fence}markdown\n\
                 ::: if file:example-only.flag :::\n```sh\n\
                 echo literal\n```\n::: endif :::\n{fence}\n::: endif :::\n"
            );
            let spec = parse_markdown(&md).unwrap();
            let slices = crate::core::slicing::SkillSlicer::slice(&spec).slices;
            assert_eq!(slices.len(), 1);
            assert_eq!(
                slices[0].condition.as_ref().unwrap().expr,
                "file:enabled.flag"
            );
            assert!(
                slices[0]
                    .content
                    .contains("::: if file:example-only.flag :::")
            );
            assert!(slices[0].content.contains("::: endif :::"));
            let compiled = compile_markdown(&spec);
            assert_eq!(
                compile_markdown(&parse_markdown(&compiled).unwrap()),
                compiled
            );
        }
    }

    #[test]
    fn fenced_hash_comments_are_not_parsed_as_headings() {
        // A `## Demo` section whose bash fence contains start-of-line `#`/`##`
        // comment lines must round-trip with the code block INTACT: the comment
        // lines must be preserved inside a single code block, NOT swallowed as
        // headings that truncate the block or mis-split the document (issue #134).
        let md = "# Real Skill\n\nA description.\n\n## Demo\n\n```bash\n# not a heading\n## also not a heading\necho hi\n```\n";
        let parsed = parse_markdown(md).expect("parse");

        // The H1-derived name must survive (not overwritten by `# not a heading`).
        assert_eq!(parsed.metadata.name, "Real Skill");

        // Exactly one section, titled from the real `## Demo` heading — the
        // `## also not a heading` fence line must NOT open a second section.
        assert_eq!(
            parsed.sections.len(),
            1,
            "expected exactly one section, got: {:?}",
            parsed
                .sections
                .iter()
                .map(|s| s.title.clone())
                .collect::<Vec<_>>()
        );
        let section = &parsed.sections[0];
        assert_eq!(section.title, "Demo");

        // The section must contain a single code block that preserves all three
        // fenced lines (both `#` comments and the command), fences included.
        let code_blocks: Vec<&_> = section
            .blocks
            .iter()
            .filter(|b| b.block_type == BlockType::Code)
            .collect();
        assert_eq!(
            code_blocks.len(),
            1,
            "expected exactly one code block, got {}",
            code_blocks.len()
        );
        let code = &code_blocks[0].content;
        assert!(
            code.contains("# not a heading"),
            "code block lost the `#` comment line: {code:?}"
        );
        assert!(
            code.contains("## also not a heading"),
            "code block lost the `##` comment line: {code:?}"
        );
        assert!(
            code.contains("echo hi"),
            "code block lost the command line: {code:?}"
        );

        // End-to-end: recompiling must still contain the comment lines (the
        // normalized copy served by `ms load --full` is not garbled).
        let compiled = compile_markdown(&parsed);
        assert!(compiled.contains("# not a heading"), "compiled: {compiled}");
        assert!(
            compiled.contains("## also not a heading"),
            "compiled: {compiled}"
        );
    }

    #[test]
    fn roundtrip_simple_markdown() {
        let md = "# Sample Skill\n\nA short description.\n\n## Usage\n\nDo the thing.\n\n```bash\nls -la\n```\n";
        let parsed = parse_markdown(md).expect("parse");
        let compiled = compile_markdown(&parsed);

        let expected = "---\nid: sample-skill\nname: Sample Skill\nversion: 0.1.0\ndescription: A short description.\ntags: []\nrequires: []\nprovides: []\nplatforms: []\nauthor: null\nlicense: null\n---\n\n# Sample Skill\n\nA short description.\n\n## Usage\n\nDo the thing.\n\n```bash\nls -la\n```\n";

        assert_eq!(compiled, expected);
    }
    #[test]
    fn parse_frontmatter_tags() {
        let md = "---\nid: tagged-skill\nname: Tagged Skill\nversion: 0.1.0\ndescription: A test skill\ntags: [rust, backend]\nrequires: []\nprovides: []\nplatforms: []\n---\n\n# Tagged Skill\n\nDescription.\n";
        let parsed = parse_markdown(md).expect("parse");
        assert_eq!(parsed.metadata.name, "Tagged Skill");
        assert_eq!(parsed.metadata.tags, vec!["rust", "backend"]);
    }

    #[test]
    fn descriptive_frontmatter_lists_normalize_and_roundtrip() {
        let md = r#"---
id: shared-recipes
name: Shared Recipes
description:
  - "Find a recipe: choose its inputs."
  - Verify its result.
author: [kshitijk4poor, alt-glitch, purzbeats]
license: [MIT, Apache-2.0]
platforms: [linux, macos]
---

# Shared Recipes

## Usage

Follow the selected recipe.
"#;
        assert!(frontmatter_error(md).is_none());
        let parsed = parse_markdown(md).expect("parse descriptive lists");
        assert_eq!(parsed.metadata.id, "shared-recipes");
        assert_eq!(
            parsed.metadata.description,
            "Find a recipe: choose its inputs.\nVerify its result."
        );
        assert_eq!(
            parsed.metadata.author.as_deref(),
            Some("kshitijk4poor, alt-glitch, purzbeats")
        );
        assert_eq!(parsed.metadata.license.as_deref(), Some("MIT, Apache-2.0"));
        assert_eq!(parsed.metadata.platforms, vec!["linux", "macos"]);
        SpecLens
            .verify_roundtrip(&parsed)
            .expect("canonical roundtrip");
        let compiled = compile_markdown(&parsed);
        let reopened = parse_markdown(&compiled).expect("reopen compiled skill");
        assert_eq!(
            serde_json::to_value(&reopened).unwrap(),
            serde_json::to_value(&parsed).unwrap()
        );
        assert_eq!(compile_markdown(&reopened), compiled);
    }

    #[test]
    fn invalid_descriptive_frontmatter_identifies_the_field_and_item() {
        for field in ["author", "license", "description"] {
            for value in [
                "[valid, 42]",
                "[valid, true]",
                "[valid, null]",
                "[valid, [nested]]",
            ] {
                let md = format!("---\nname: Invalid Metadata\n{field}: {value}\n---\n");
                let error = frontmatter_error(&md).expect("reject a nontext list item");
                assert!(error.contains(&format!("{field}[1]")), "{error}");
            }
            let md = format!("---\nname: Invalid Metadata\n{field}: {{name: someone}}\n---\n");
            let error = frontmatter_error(&md).expect("reject a metadata object");
            assert!(error.contains(field), "{error}");
        }
        for field in ["id", "name", "version"] {
            let md = format!("---\n{field}: [first, second]\n---\n");
            assert!(frontmatter_error(&md).is_some());
        }
    }

    #[test]
    fn frontmatter_description_does_not_discard_distinct_h1_preamble() {
        let md = "---\nname: Preamble Skill\ndescription: Short catalog summary\n---\n\n# Preamble Skill\n\nThis intro carries unique token preamblecanary.\n\nA second intro paragraph must survive too.\n\n## Notes\n\nSection content.\n";
        let parsed = parse_markdown(md).expect("parse");

        assert_eq!(parsed.metadata.description, "Short catalog summary");
        let preamble = parsed
            .sections
            .first()
            .expect("heading-less preamble section");
        assert_eq!(preamble.id, PREAMBLE_SECTION_ID);
        assert!(preamble.title.is_empty());
        assert_eq!(preamble.blocks.len(), 2);
        assert!(preamble.blocks[0].content.contains("preamblecanary"));
        assert!(
            preamble.blocks[1]
                .content
                .contains("second intro paragraph")
        );

        let compiled = compile_markdown(&parsed);
        assert!(compiled.contains("preamblecanary"));
        assert!(compiled.contains("A second intro paragraph must survive too."));
        assert!(!compiled.contains("## \n"));

        let reparsed = parse_markdown(&compiled).expect("reparse canonical markdown");
        assert_eq!(
            reparsed.sections[0].blocks.len(),
            2,
            "the canonical metadata description must not reappear as a body block"
        );
        assert!(
            reparsed.sections[0].blocks[0]
                .content
                .contains("preamblecanary")
        );
    }

    #[test]
    fn name_only_frontmatter_derives_id_from_name() {
        // A SKILL.md that follows the Anthropic contract — a `name:` in the
        // frontmatter but no explicit `id:` and no `# ` H1, with a body that
        // begins with prose and a `## ` section — must derive a stable
        // slugified id from `name` rather than yielding an empty id that
        // `ms index` rejects (issue #141).
        let md = "---\nname: My Cool Skill\ndescription: Does cool things\n---\n\nThis skill does cool things without an H1.\n\n## Usage\n\nRun it.\n";
        let parsed = parse_markdown(md).expect("parse");
        assert_eq!(
            parsed.metadata.id, "my-cool-skill",
            "id should be slugified from the frontmatter name"
        );
        assert_eq!(parsed.metadata.name, "My Cool Skill");
        // The description from frontmatter is preserved.
        assert_eq!(parsed.metadata.description, "Does cool things");
        // The `## Usage` section is still parsed (body prose did not swallow it).
        assert!(parsed.sections.iter().any(|s| s.title == "Usage"));
        assert!(
            parsed.sections[0].blocks[0]
                .content
                .contains("without an H1"),
            "body prose before the first H2 must not be discarded"
        );
    }

    #[test]
    fn explicit_id_wins_over_name_derivation() {
        // When an explicit `id:` is present it must take precedence over any
        // name-derived slug.
        let md = "---\nid: custom-id\nname: A Different Name\n---\n\nBody text.\n\n## Section\n\nContent.\n";
        let parsed = parse_markdown(md).expect("parse");
        assert_eq!(parsed.metadata.id, "custom-id");
    }

    #[test]
    fn classifies_semantic_block_types_and_roundtrips_composition_frontmatter() {
        let md = r#"---
id: child-skill
name: Child Skill
version: 0.2.0
description: Extends base and includes helpers
extends: base-skill
replace_rules: true
includes:
  - skill: helper-skill
    id_namespace: legacy-helper
    into: rules
    prefix: "[Helper] "
---

# Child Skill

Extends base and includes helpers

## Overview

General context prose.

## Rules

- Always validate inputs
- Never ignore errors

## Pitfalls

- Swallowing errors silently

## Checklist

- [ ] Run unit tests
- [x] Verify clippy

## Commands

```bash
cargo test
```

## Examples

```rust
let x = 42;
```
"#;
        let parsed = parse_markdown(md).expect("parse");
        assert_eq!(parsed.extends.as_deref(), Some("base-skill"));
        assert!(parsed.replace_rules);
        assert!(!parsed.replace_examples);
        assert_eq!(parsed.includes.len(), 1);
        assert_eq!(parsed.includes[0].skill, "helper-skill");
        assert_eq!(
            parsed.includes[0].id_namespace.as_deref(),
            Some("legacy-helper")
        );

        let by_id = |id: &str| {
            parsed
                .sections
                .iter()
                .find(|s| s.id == id)
                .expect("section")
                .blocks[0]
                .block_type
                .clone()
        };
        assert_eq!(by_id("overview"), BlockType::Text);
        assert_eq!(by_id("rules"), BlockType::Rule);
        assert_eq!(by_id("pitfalls"), BlockType::Pitfall);
        assert_eq!(by_id("checklist"), BlockType::Checklist);
        assert_eq!(by_id("commands"), BlockType::Command);
        assert_eq!(by_id("examples"), BlockType::Code);

        let compiled = compile_markdown(&parsed);
        let reparsed = parse_markdown(&compiled).expect("reparse");
        assert_eq!(reparsed.extends.as_deref(), Some("base-skill"));
        assert!(reparsed.replace_rules);
        assert_eq!(reparsed.includes.len(), 1);
        assert_eq!(reparsed.includes[0].skill, "helper-skill");
        assert_eq!(
            reparsed.includes[0].id_namespace.as_deref(),
            Some("legacy-helper")
        );
    }
}
