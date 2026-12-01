//! Micro-slicing engine for `SkillSpec` content.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::skill::{BlockType, SkillBlock, SkillSection, SkillSlice, SkillSpec, SliceType};

/// Index of slices generated for a skill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSliceIndex {
    pub slices: Vec<SkillSlice>,
    pub generated_at: DateTime<Utc>,
}

/// Slice a `SkillSpec` into atomic slices for packing.
pub struct SkillSlicer;

impl SkillSlicer {
    #[must_use]
    pub fn slice(spec: &SkillSpec) -> SkillSliceIndex {
        let mut slices = Vec::new();
        let mut counters: HashMap<&'static str, usize> = HashMap::new();

        for section in &spec.sections {
            slice_section(spec, section, &mut slices, &mut counters);
        }

        SkillSliceIndex {
            slices,
            generated_at: Utc::now(),
        }
    }

    #[must_use]
    pub fn estimate_total_tokens(spec: &SkillSpec) -> usize {
        let mut total = 0;
        for section in &spec.sections {
            for block in &section.blocks {
                total += estimate_tokens(&block.content);
            }
        }
        total
    }
}

fn slice_section(
    spec: &SkillSpec,
    section: &SkillSection,
    slices: &mut Vec<SkillSlice>,
    counters: &mut HashMap<&'static str, usize>,
) {
    let mut first = true;
    for block in &section.blocks {
        if block.content.trim().is_empty() {
            continue;
        }

        let slice_type = classify_block(block);
        // Extract optional ::: if <expr> ::: / ::: requires <ids> ::: directives from block content
        let (content, condition, requires) = extract_block_directives(block.content.trim_end());
        if content.trim().is_empty() {
            continue;
        }
        let id = slice_id(block, slice_type, counters);

        // Calculate token estimate conservatively: includes header cost for the first slice.
        let header_cost = if first && !section.title.trim().is_empty() {
            estimate_tokens(&format!("## {}\n\n", section.title.trim()))
        } else {
            0
        };
        let token_estimate = estimate_tokens(&content) + header_cost;

        let utility_score = utility_score(slice_type);
        let coverage_group = coverage_group(slice_type);
        let mut tags = spec.metadata.tags.clone();
        tags.push(slice_type_tag(slice_type).to_string());

        slices.push(SkillSlice {
            id,
            slice_type,
            token_estimate,
            utility_score,
            coverage_group,
            tags,
            requires,
            condition,
            section_title: Some(section.title.clone()),
            content,
        });

        first = false;
    }
}

/// Recognize backtick and tilde fences, including fences longer than three.
pub(crate) fn code_fence_start(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    let marker = *trimmed.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = trimmed.bytes().take_while(|byte| *byte == marker).count();
    (length >= 3).then_some((marker, length))
}

pub(crate) fn code_fence_end(line: &str, fence: (u8, usize)) -> bool {
    let trimmed = line.trim();
    let length = trimmed.bytes().take_while(|byte| *byte == fence.0).count();
    length >= fence.1 && trimmed[length..].is_empty()
}

/// Validate the control syntax of one atomic canonical block.
///
/// A block has at most one conditional scope, covering all of its content.
/// Otherwise its single slice predicate could guard unrelated text or be
/// replaced by a later predicate. Examples inside fenced code remain literal.
pub fn validate_block_directives(raw: &str) -> crate::error::Result<()> {
    use crate::error::MsError;

    let mut active = false;
    let mut seen_condition = false;
    let mut outside_content = false;
    let mut code_fence = None;

    for line in raw.lines() {
        if let Some(fence) = code_fence {
            if code_fence_end(line, fence) {
                code_fence = None;
            }
            continue;
        }
        if let Some(fence) = code_fence_start(line) {
            code_fence = Some(fence);
            outside_content |= !active;
            continue;
        }

        let trimmed = line.trim();
        let directive = trimmed.strip_prefix(":::").map(str::trim);
        let inner = directive.map(|value| value.strip_suffix(":::").unwrap_or(value).trim());
        let command = inner
            .and_then(|value| value.split_whitespace().next())
            .unwrap_or("");
        let is_control = ["if", "endif", "end", "else", "elif"]
            .iter()
            .any(|control| command.eq_ignore_ascii_case(control));

        if is_control {
            let inner = directive
                .and_then(|value| value.strip_suffix(":::"))
                .map(str::trim)
                .ok_or_else(|| {
                    MsError::ValidationFailed("conditional directives must end with ':::'".into())
                })?;
            let operand = inner[command.len()..].trim();

            if command.eq_ignore_ascii_case("if") {
                if command != "if" {
                    return Err(MsError::ValidationFailed(
                        "conditional opening directive must use lowercase 'if'".into(),
                    ));
                }
                if !inner.starts_with("if ") {
                    return Err(MsError::ValidationFailed(
                        "conditional opening directive must separate 'if' and its predicate with a space"
                            .into(),
                    ));
                }
                if active {
                    return Err(MsError::ValidationFailed(
                        "nested conditional scopes are not supported in a canonical block".into(),
                    ));
                }
                if seen_condition {
                    return Err(MsError::ValidationFailed(
                        "multiple conditional scopes require separate canonical blocks".into(),
                    ));
                }
                if outside_content {
                    return Err(MsError::ValidationFailed(
                        "conditional and unconditional content require separate canonical blocks"
                            .into(),
                    ));
                }
                if super::skill::SlicePredicate::parse(operand).is_none() {
                    return Err(MsError::ValidationFailed(format!(
                        "invalid conditional predicate: {operand}"
                    )));
                }
                seen_condition = true;
                active = true;
                continue;
            }

            if command.eq_ignore_ascii_case("endif") || command.eq_ignore_ascii_case("end") {
                if !operand.is_empty() {
                    return Err(MsError::ValidationFailed(
                        "conditional end directive cannot have an operand".into(),
                    ));
                }
                if !active {
                    return Err(MsError::ValidationFailed(
                        "conditional end directive has no matching if directive".into(),
                    ));
                }
                active = false;
                continue;
            }

            return Err(MsError::ValidationFailed(format!(
                "unsupported conditional directive: {command}"
            )));
        }

        // Prerequisite annotations describe the whole slice and may surround
        // its conditional scope without introducing unguarded body content.
        let prerequisite_annotation = directive
            .and_then(|value| value.strip_suffix(":::"))
            .is_some_and(|value| value.trim().starts_with("requires "));
        if !active && !trimmed.is_empty() && !prerequisite_annotation {
            outside_content = true;
        }
    }

    if active {
        return Err(MsError::ValidationFailed(
            "unterminated conditional block (missing '::: endif :::')".into(),
        ));
    }
    if seen_condition && outside_content {
        return Err(MsError::ValidationFailed(
            "conditional and unconditional content require separate canonical blocks".into(),
        ));
    }
    Ok(())
}

/// Extract `::: if <expr> :::` / `::: endif :::` and `::: requires <id1, id2> :::` directives
/// from a block's markdown text, returning `(cleaned_content, condition, requires)`.
pub fn extract_block_directives(
    raw: &str,
) -> (String, Option<super::skill::SlicePredicate>, Vec<String>) {
    let mut condition = None;
    let mut requires = Vec::new();
    let mut kept_lines = Vec::new();
    let mut code_fence = None;

    for line in raw.lines() {
        // Directive-shaped text inside an example is literal code. In
        // particular, it must not replace the condition enclosing the example.
        if let Some(fence) = code_fence {
            if code_fence_end(line, fence) {
                code_fence = None;
            }
            kept_lines.push(line);
            continue;
        }
        if let Some(fence) = code_fence_start(line) {
            code_fence = Some(fence);
            kept_lines.push(line);
            continue;
        }
        let trimmed = line.trim();
        if let Some(inner) = trimmed
            .strip_prefix(":::")
            .and_then(|s| s.strip_suffix(":::"))
            .map(str::trim)
        {
            if inner.eq_ignore_ascii_case("endif") || inner.eq_ignore_ascii_case("end") {
                continue;
            }
            if let Some(expr) = inner.strip_prefix("if ") {
                if let Some(pred) = super::skill::SlicePredicate::parse(expr.trim()) {
                    condition = Some(pred);
                    continue;
                }
            }
            if let Some(reqs) = inner.strip_prefix("requires ") {
                for req in reqs.split([',', ' ']) {
                    let req = req.trim();
                    if !req.is_empty() {
                        requires.push(req.to_string());
                    }
                }
                continue;
            }
        }
        kept_lines.push(line);
    }

    let cleaned = kept_lines.join("\n").trim().to_string();
    (cleaned, condition, requires)
}

/// Materialize the sections whose conditions and transitive prerequisites hold.
/// Keep source order even when a prerequisite appears later in another section.
pub(crate) fn project_sections(
    sections: &[SkillSection],
    mut applies: impl FnMut(&super::skill::SlicePredicate) -> bool,
) -> Vec<SkillSection> {
    use std::collections::VecDeque;

    let mut by_id = HashMap::new();
    let mut candidates = Vec::new();
    for block in sections.iter().flat_map(|section| &section.blocks) {
        let index = candidates.len();
        if !block.id.is_empty() {
            // Ambiguous IDs in a legacy source cannot satisfy a prerequisite.
            by_id
                .entry(block.id.as_str())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(index));
        }
        let (clean, condition, requires) = extract_block_directives(&block.content);
        let eligible = !clean.is_empty() && condition.as_ref().is_none_or(&mut applies);
        let content = if condition.is_none() && requires.is_empty() {
            block.content.clone()
        } else {
            clean
        };
        candidates.push((content, requires, eligible));
    }

    let mut remaining = vec![0; candidates.len()];
    let mut dependents = vec![Vec::new(); candidates.len()];
    let mut ready = VecDeque::new();
    for (index, (_, requires, eligible)) in candidates.iter().enumerate() {
        if !eligible {
            continue;
        }
        remaining[index] = requires.len();
        if requires.is_empty() {
            ready.push_back(index);
        }
        for id in requires {
            if let Some(Some(provider)) = by_id.get(id.as_str()) {
                dependents[*provider].push(index);
            }
        }
    }

    let mut visible = vec![false; candidates.len()];
    while let Some(provider) = ready.pop_front() {
        visible[provider] = true;
        for &dependent in &dependents[provider] {
            remaining[dependent] -= 1;
            if remaining[dependent] == 0 {
                ready.push_back(dependent);
            }
        }
    }

    let mut projected = Vec::new();
    let mut entries = candidates.into_iter().zip(visible);
    for section in sections {
        let mut blocks = Vec::new();
        for block in &section.blocks {
            let Some(((content, _, _), true)) = entries.next() else {
                continue;
            };
            blocks.push(SkillBlock {
                content,
                ..block.clone()
            });
        }
        if !blocks.is_empty() || section.blocks.is_empty() {
            projected.push(SkillSection {
                id: section.id.clone(),
                title: section.title.clone(),
                blocks,
            });
        }
    }
    projected
}

fn classify_block(block: &SkillBlock) -> SliceType {
    match block.block_type {
        BlockType::Rule => {
            if is_policy_block(block) {
                SliceType::Policy
            } else {
                SliceType::Rule
            }
        }
        BlockType::Command => SliceType::Command,
        BlockType::Code => SliceType::Example,
        BlockType::Checklist => SliceType::Checklist,
        BlockType::Pitfall => SliceType::Pitfall,
        BlockType::Text => SliceType::Overview,
    }
}

fn is_policy_block(block: &SkillBlock) -> bool {
    let id = block.id.to_lowercase();
    id.starts_with("policy") || id.starts_with("invariant")
}

fn slice_id(
    block: &SkillBlock,
    slice_type: SliceType,
    counters: &mut HashMap<&'static str, usize>,
) -> String {
    if !block.id.trim().is_empty() {
        return block.id.clone();
    }
    let prefix = slice_type_tag(slice_type);
    let counter = counters.entry(prefix).or_insert(0);
    *counter += 1;
    format!("{prefix}-{counter}")
}

const fn slice_type_tag(slice_type: SliceType) -> &'static str {
    match slice_type {
        SliceType::Rule => "rule",
        SliceType::Command => "command",
        SliceType::Example => "example",
        SliceType::Checklist => "checklist",
        SliceType::Pitfall => "pitfall",
        SliceType::Overview => "overview",
        SliceType::Reference => "reference",
        SliceType::Policy => "policy",
    }
}

fn coverage_group(slice_type: SliceType) -> Option<String> {
    Some(
        match slice_type {
            SliceType::Rule => "rules",
            SliceType::Command => "commands",
            SliceType::Example => "examples",
            SliceType::Checklist => "checklists",
            SliceType::Pitfall => "pitfalls",
            SliceType::Overview => "overview",
            SliceType::Reference => "reference",
            SliceType::Policy => "policy",
        }
        .to_string(),
    )
}

const fn utility_score(slice_type: SliceType) -> f32 {
    match slice_type {
        SliceType::Policy => 0.95,
        SliceType::Rule => 0.9,
        SliceType::Pitfall => 0.85,
        SliceType::Checklist => 0.75,
        SliceType::Command => 0.7,
        SliceType::Example => 0.65,
        SliceType::Overview => 0.55,
        SliceType::Reference => 0.4,
    }
}

fn estimate_tokens(content: &str) -> usize {
    let chars = content.chars().count();
    let estimate = chars.div_ceil(4);
    estimate.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::{SkillMetadata, SkillSection};

    #[test]
    fn test_rejects_ambiguous_or_malformed_canonical_scopes() {
        for (content, diagnostic) in [
            (
                "::: if file:absent.flag :::\nHIDDEN\n::: endif :::\n::: if file:present.flag :::\nVISIBLE\n::: endif :::",
                "multiple conditional scopes",
            ),
            (
                "::: if file:outer.flag :::\n::: if file:inner.flag :::\nHIDDEN\n::: endif :::\n::: endif :::",
                "nested conditional scopes",
            ),
            (
                "::: if unsupported:flag :::\nHIDDEN\n::: endif :::",
                "invalid conditional predicate",
            ),
            (
                "::: if file:absent.flag :::\nHIDDEN",
                "unterminated conditional block",
            ),
            ("HIDDEN\n::: endif :::", "no matching if directive"),
            (
                "UNGUARDED\n::: if file:absent.flag :::\nHIDDEN\n::: endif :::",
                "conditional and unconditional content",
            ),
            (
                "::: if file:absent.flag :::\nHIDDEN\n::: endif :::\nUNGUARDED",
                "conditional and unconditional content",
            ),
            (
                "::: if file:absent.flag\nHIDDEN\n::: endif :::",
                "must end with",
            ),
            (
                "::: if\tfile:absent.flag :::\nHIDDEN\n::: endif :::",
                "with a space",
            ),
            (
                "::: IF file:absent.flag :::\nHIDDEN\n::: endif :::",
                "lowercase",
            ),
            (
                "::: if file:absent.flag :::\nHIDDEN\n::: else :::\nOTHER\n::: endif :::",
                "unsupported conditional directive",
            ),
        ] {
            let error = validate_block_directives(content).unwrap_err();
            assert!(
                error.to_string().contains(diagnostic),
                "wrong diagnostic for {content:?}: {error}"
            );
        }
    }

    #[test]
    fn test_canonical_scope_validation_keeps_fenced_directives_literal() {
        for fence in ["~~~", "\x60\x60\x60\x60"] {
            let literal = format!(
                "{fence}markdown\n::: if unsupported:flag :::\n\
                 ::: if file:other.flag :::\n::: else :::\n::: endif :::\n\
                 ::: requires example-only :::\n{fence}"
            );
            validate_block_directives(&literal).unwrap();
            let (content, condition, requires) = extract_block_directives(&literal);
            assert_eq!(content, literal);
            assert!(condition.is_none());
            assert!(requires.is_empty());

            let guarded = format!(
                "::: requires baseline :::\n::: if file:enabled.flag :::\n\
                 {literal}\n::: endif :::\n::: requires followup :::"
            );
            validate_block_directives(&guarded).unwrap();
            let (content, condition, requires) = extract_block_directives(&guarded);
            assert_eq!(content, literal);
            assert_eq!(condition.unwrap().expr, "file:enabled.flag");
            assert_eq!(requires, ["baseline", "followup"]);
        }
    }

    #[test]
    fn test_slice_captures_section_title() {
        let spec = SkillSpec {
            format_version: SkillSpec::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata {
                id: "test".to_string(),
                name: "Test".to_string(),
                version: "0.1.0".to_string(),
                ..Default::default()
            },
            sections: vec![SkillSection {
                id: "s1".to_string(),
                title: "Intro".to_string(),
                blocks: vec![SkillBlock {
                    id: "rule-1".to_string(),
                    block_type: BlockType::Rule,
                    content: "Always sanitize input.".to_string(),
                }],
            }],
            ..Default::default()
        };

        let index = SkillSlicer::slice(&spec);
        assert_eq!(index.slices.len(), 1);
        assert_eq!(index.slices[0].section_title, Some("Intro".to_string()));
        // Content should NOT contain header anymore
        assert_eq!(index.slices[0].content, "Always sanitize input.");
    }

    #[test]
    fn test_policy_detection() {
        let spec = SkillSpec {
            format_version: SkillSpec::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata {
                id: "test".to_string(),
                name: "Test".to_string(),
                version: "0.1.0".to_string(),
                ..Default::default()
            },
            sections: vec![SkillSection {
                id: "s1".to_string(),
                title: "Safety".to_string(),
                blocks: vec![SkillBlock {
                    id: "policy-1".to_string(),
                    block_type: BlockType::Rule,
                    content: "Never run destructive commands.".to_string(),
                }],
            }],
            ..Default::default()
        };

        let index = SkillSlicer::slice(&spec);
        assert_eq!(index.slices[0].slice_type, SliceType::Policy);
    }

    #[test]
    fn test_token_estimate_nonzero() {
        let estimate = estimate_tokens("abcd");
        assert_eq!(estimate, 1);
        let estimate = estimate_tokens("abcdefgh");
        assert_eq!(estimate, 2);
    }

    #[test]
    fn test_conditional_block_predicate_and_requires_slicing() {
        let spec = SkillSpec {
            format_version: SkillSpec::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata {
                id: "test".to_string(),
                name: "Test".to_string(),
                version: "0.1.0".to_string(),
                ..Default::default()
            },
            sections: vec![SkillSection {
                id: "rules".to_string(),
                title: "Rules".to_string(),
                blocks: vec![SkillBlock {
                    id: "rules-1".to_string(),
                    block_type: BlockType::Rule,
                    content: "::: if file:Cargo.toml :::\n::: requires rules-0 :::\nUse Rust 2024 edition.\n::: endif :::".to_string(),
                }],
            }],
            ..Default::default()
        };

        let index = SkillSlicer::slice(&spec);
        assert_eq!(index.slices.len(), 1);
        let slice = &index.slices[0];
        assert_eq!(slice.content, "Use Rust 2024 edition.");
        assert_eq!(slice.requires, vec!["rules-0".to_string()]);
        let cond = slice.condition.as_ref().expect("condition parsed");
        assert_eq!(cond.expr, "file:Cargo.toml");

        let temp = tempfile::tempdir().unwrap();
        assert!(!cond.evaluate(temp.path()));
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nedition = \"2024\"\n",
        )
        .unwrap();
        assert!(cond.evaluate(temp.path()));
    }
}
