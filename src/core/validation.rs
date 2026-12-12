//! Skill validation

use super::skill::SkillSpec;
use crate::error::{MsError, Result};
use crate::quality::ubs::{UbsClient, UbsResult};

/// Validate a skill specification
pub fn validate(spec: &SkillSpec) -> Result<Vec<ValidationWarning>> {
    let mut warnings = vec![];

    if spec.metadata.id.is_empty() {
        return Err(MsError::ValidationFailed("skill ID is required".into()));
    }

    if spec.metadata.name.is_empty() {
        return Err(MsError::ValidationFailed("skill name is required".into()));
    }

    if spec.metadata.description.is_empty() {
        warnings.push(ValidationWarning {
            field: "description".to_string(),
            message: "skill should have a description".to_string(),
        });
    }

    if spec.metadata.tags.is_empty() {
        warnings.push(ValidationWarning {
            field: "tags".to_string(),
            message: "skill should have at least one tag".to_string(),
        });
    }

    validate_conditional_blocks(spec)?;
    Ok(warnings)
}

/// Reject malformed scopes before canonical or overlaid content is disclosed.
pub fn validate_conditional_blocks(spec: &SkillSpec) -> Result<()> {
    for section in &spec.sections {
        for block in &section.blocks {
            super::slicing::validate_block_directives(&block.content).map_err(|error| {
                MsError::ValidationFailed(format!(
                    "skill '{}' block '{}': {error}",
                    spec.metadata.id, block.id
                ))
            })?;
        }
    }
    Ok(())
}

/// Read sidecars within the package boundary, distinguishing missing files from invalid ones.
fn read_package_sidecar(skill_path: &std::path::Path, name: &str) -> Result<Option<String>> {
    let Some(parent) = skill_path.parent() else {
        return Ok(None);
    };
    let path = parent.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    crate::security::path_policy::deny_symlink_escape(&path, parent)?;
    Ok(Some(std::fs::read_to_string(path)?))
}

fn validate_canonical_identities(spec: &crate::core::SkillSpec) -> std::result::Result<(), String> {
    let mut block_ids = std::collections::HashSet::new();
    for section in &spec.sections {
        for block in &section.blocks {
            if block.id.trim().is_empty() || !block_ids.insert(block.id.as_str()) {
                return Err(format!("empty or duplicate spec block ID: {}", block.id));
            }
        }
    }
    Ok(())
}

/// Canonical specs must compile to the supplied markdown; never silently reparse a stale sidecar.
pub(crate) fn read_skill_package(
    skill_path: &std::path::Path,
    markdown: &str,
) -> Result<(
    crate::core::SkillSpec,
    Option<crate::core::SkillEvidenceIndex>,
)> {
    let spec_json = read_package_sidecar(skill_path, "skill.spec.json")?;
    let evidence_json = read_package_sidecar(skill_path, "evidence.json")?;
    parse_skill_package(
        skill_path,
        markdown,
        spec_json.as_deref(),
        evidence_json.as_deref(),
    )
}

/// Load the source of a formatting operation. A package's canonical spec may
/// regenerate stale Markdown. Standalone Markdown must survive a round trip.
pub(crate) fn formatting_source(
    path: &std::path::Path,
    markdown: &str,
) -> Result<(SkillSpec, Option<crate::core::SkillEvidenceIndex>)> {
    let (spec_json, evidence_json) = if path.file_name().is_some_and(|name| name == "SKILL.md") {
        (
            read_package_sidecar(path, "skill.spec.json")?,
            read_package_sidecar(path, "evidence.json")?,
        )
    } else {
        (None, None)
    };
    let rendered = spec_json.is_none().then_some(markdown);
    let (spec, evidence) = decode_skill_package(
        path,
        rendered,
        spec_json.as_deref(),
        evidence_json.as_deref(),
    )?;
    if rendered.is_some() {
        super::spec_lens::SpecLens.verify_roundtrip(&spec)?;
    }
    Ok((spec, evidence))
}

/// Validate a complete package before callers publish any of its files.
pub(crate) fn parse_skill_package(
    skill_path: &std::path::Path,
    markdown: &str,
    spec_json: Option<&str>,
    evidence_json: Option<&str>,
) -> Result<(
    crate::core::SkillSpec,
    Option<crate::core::SkillEvidenceIndex>,
)> {
    decode_skill_package(skill_path, Some(markdown), spec_json, evidence_json)
}

/// Decode the canonical source using the same checks for indexing and compilation.
pub(crate) fn parse_canonical_spec(skill_path: &std::path::Path, raw: &str) -> Result<SkillSpec> {
    let invalid =
        |reason: String| MsError::InvalidSkill(format!("{}: {reason}", skill_path.display()));
    let spec: crate::core::SkillSpec = serde_json::from_str(raw)
        .map_err(|err| invalid(format!("invalid skill.spec.json: {err}")))?;
    if spec.format_version != crate::core::SkillSpec::FORMAT_VERSION {
        return Err(invalid(format!(
            "unsupported skill.spec.json format version {}",
            spec.format_version
        )));
    }
    validate(&spec)?;
    validate_canonical_identities(&spec).map_err(invalid)?;
    Ok(spec)
}

fn decode_skill_package(
    skill_path: &std::path::Path,
    markdown: Option<&str>,
    spec_json: Option<&str>,
    evidence_json: Option<&str>,
) -> Result<(SkillSpec, Option<crate::core::SkillEvidenceIndex>)> {
    let invalid =
        |reason: String| MsError::InvalidSkill(format!("{}: {reason}", skill_path.display()));
    if let Some(error) = markdown.and_then(crate::core::spec_lens::frontmatter_error) {
        return Err(invalid(format!("invalid YAML frontmatter: {error}")));
    }
    let spec = if let Some(raw) = spec_json {
        let spec = parse_canonical_spec(skill_path, raw)?;
        if markdown.is_some_and(|markdown| {
            crate::core::spec_lens::compile_markdown(&spec).trim_end()
                != markdown.replace("\r\n", "\n").trim_end()
        }) {
            return Err(invalid("skill.spec.json does not compile to SKILL.md; use ms edit <path> --import-markdown to adopt Markdown edits or ms fmt <path> to regenerate it from the spec".to_string()));
        }
        spec
    } else {
        let raw = markdown.ok_or_else(|| invalid("missing skill spec and Markdown".into()))?;
        super::spec_lens::parse_markdown(raw).map_err(|err| invalid(err.to_string()))?
    };
    let Some(raw) = evidence_json else {
        return Ok((spec, None));
    };
    let evidence: crate::core::SkillEvidenceIndex = serde_json::from_str(raw)
        .map_err(|err| invalid(format!("invalid evidence.json: {err}")))?;
    validate_package_evidence(&spec, &evidence)
        .map_err(|err| invalid(format!("invalid evidence.json: {err}")))?;
    Ok((spec, Some(evidence)))
}

fn validate_package_evidence(
    spec: &crate::core::SkillSpec,
    evidence: &crate::core::SkillEvidenceIndex,
) -> std::result::Result<(), String> {
    use sha2::{Digest, Sha256};
    validate_canonical_identities(spec)?;
    let block_ids: std::collections::HashSet<_> = spec
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .map(|block| block.id.as_str())
        .collect();
    let mut confidence_sum = 0.0_f32;
    let mut ref_count = 0usize;
    for (rule_id, refs) in &evidence.rules {
        if !block_ids.contains(rule_id.as_str()) {
            return Err(format!("evidence refers to missing spec block {rule_id}"));
        }
        for reference in refs {
            if reference.session_id.trim().is_empty()
                || reference.message_range.0 > reference.message_range.1
                || reference.source_hash.as_deref().is_some_and(|hash| {
                    hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                || !reference.confidence.is_finite()
                || !(0.0..=1.0).contains(&reference.confidence)
            {
                return Err(format!("invalid source reference for block {rule_id}"));
            }
            if let Some(excerpt) = &reference.excerpt {
                if !hex::encode(Sha256::digest(excerpt.as_bytes()))
                    .eq_ignore_ascii_case(&reference.snippet_hash)
                {
                    return Err(format!("excerpt hash mismatch for block {rule_id}"));
                }
            } else if reference.level != crate::core::EvidenceLevel::Pointer {
                return Err(format!("missing excerpt for block {rule_id}"));
            }
            confidence_sum += reference.confidence;
            ref_count += 1;
        }
    }
    let supported = evidence
        .rules
        .values()
        .filter(|refs| !refs.is_empty())
        .count();
    let average = if ref_count == 0 {
        0.0
    } else {
        confidence_sum / ref_count as f32
    };
    if evidence.coverage.total_rules < evidence.rules.len()
        || evidence.coverage.total_rules > block_ids.len()
        || evidence.coverage.rules_with_evidence != supported
        || !evidence.coverage.avg_confidence.is_finite()
        || (evidence.coverage.avg_confidence - average).abs() > 0.000_01
    {
        return Err("coverage statistics do not match source references".to_string());
    }
    Ok(())
}

/// Validate skill code blocks with UBS.
pub fn validate_with_ubs(spec: &SkillSpec, ubs: &UbsClient) -> Result<UbsResult> {
    let code_blocks = extract_code_blocks(spec);
    if code_blocks.is_empty() {
        return Ok(UbsResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            findings: Vec::new(),
        });
    }

    let temp_root = std::env::temp_dir().join(format!("ms-ubs-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_root).map_err(|err| {
        MsError::Config(format!(
            "create ubs temp dir {}: {err}",
            temp_root.display()
        ))
    })?;

    let mut paths = Vec::new();
    for (idx, block) in code_blocks.into_iter().enumerate() {
        let ext = extension_for_language(block.language.as_deref());
        let filename = format!("block_{idx}.{ext}");
        let path = temp_root.join(filename);
        std::fs::write(&path, block.content).map_err(|err| {
            MsError::Config(format!("write ubs temp file {}: {err}", path.display()))
        })?;
        paths.push(path);
    }

    let result = ubs.check_files(&paths);
    let _ = std::fs::remove_dir_all(&temp_root);
    result
}

/// A validation warning (not an error)
#[derive(Debug)]
pub struct ValidationWarning {
    pub field: String,
    pub message: String,
}

struct CodeBlock {
    language: Option<String>,
    content: String,
}

fn extract_code_blocks(spec: &SkillSpec) -> Vec<CodeBlock> {
    let mut blocks = Vec::new();
    for section in &spec.sections {
        for block in &section.blocks {
            if block.block_type != crate::core::skill::BlockType::Code {
                continue;
            }
            let (lang, content) = parse_code_block(&block.content);
            if !content.trim().is_empty() {
                blocks.push(CodeBlock {
                    language: lang,
                    content,
                });
            }
        }
    }
    blocks
}

fn parse_code_block(content: &str) -> (Option<String>, String) {
    let mut lines = content.lines();
    let first = lines.next().unwrap_or("");
    if first.trim_start().starts_with("```") {
        let lang = first.trim_start().trim_start_matches("```").trim();
        let mut body: Vec<&str> = lines.collect();
        if let Some(last) = body.last() {
            if last.trim() == "```" {
                body.pop();
            }
        }
        let text = body.join("\n");
        let language = if lang.is_empty() {
            None
        } else {
            Some(lang.to_string())
        };
        return (language, text);
    }

    (None, content.to_string())
}

fn extension_for_language(language: Option<&str>) -> &'static str {
    match language.unwrap_or("").to_lowercase().as_str() {
        "rust" | "rs" => "rs",
        "go" => "go",
        "python" | "py" => "py",
        "javascript" | "js" => "js",
        "typescript" | "ts" => "ts",
        "bash" | "sh" | "shell" => "sh",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        _ => "txt",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::{BlockType, SkillBlock, SkillSection};
    use crate::core::slicing::SkillSlicer;
    use crate::core::spec_lens::{compile_markdown, parse_markdown};

    #[test]
    fn canonical_scoped_blocks_survive_json_and_markdown_roundtrips() {
        let mut spec = SkillSpec::new("scoped", "Scoped");
        spec.metadata.description = "Canonical conditional guidance".into();
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: [
                ("plain", "ALWAYS"),
                (
                    "first",
                    "::: if file:first.flag :::\nFIRST\n\nSECOND_PARAGRAPH\n::: endif :::",
                ),
                (
                    "second",
                    "::: if file:second.flag :::\nSECOND\n::: endif :::",
                ),
                (
                    "literal",
                    "~~~markdown\n::: if unknown:example :::\nLITERAL\n::: endif :::\n~~~",
                ),
            ]
            .into_iter()
            .map(|(id, content)| SkillBlock {
                id: id.into(),
                block_type: BlockType::Rule,
                content: content.into(),
            })
            .collect(),
        });
        let canonical: SkillSpec =
            serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
        validate(&canonical).unwrap();
        let reparsed = parse_markdown(&compile_markdown(&canonical)).unwrap();
        validate(&reparsed).unwrap();

        for candidate in [&canonical, &reparsed] {
            let slices = SkillSlicer::slice(candidate).slices;
            let conditions: Vec<_> = slices
                .iter()
                .filter_map(|slice| {
                    slice
                        .condition
                        .as_ref()
                        .map(|condition| condition.expr.as_str())
                })
                .collect();
            assert_eq!(conditions, ["file:first.flag", "file:second.flag"]);
            assert!(slices.iter().any(|slice| {
                slice.condition.is_none() && slice.content.contains("unknown:example")
            }));
            assert!(slices.iter().any(|slice| {
                slice.condition.is_some() && slice.content.contains("SECOND_PARAGRAPH")
            }));
        }
    }
}
