//! Progressive disclosure levels for skill loading
//!
//! Disclosure reveals skill content incrementally based on need, preventing
//! context bloat while ensuring agents get the guidance they require.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::assets::render_companion;
use super::packing::{
    ConstrainedPacker, MandatoryPredicate, MandatorySlice, PackConstraints, PackError,
};
use super::skill::{
    BlockType, CompanionFile, ReferenceFile, ScriptFile, SkillAssets, SkillMetadata, SkillSection,
    SkillSpec, SliceType,
};
use super::slicing::SkillSlicer;

// =============================================================================
// DISCLOSURE LEVELS
// =============================================================================

/// Disclosure level for skill loading
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum DisclosureLevel {
    /// Level 0: Just name and one-line description (~50-100 tokens)
    Minimal,
    /// Level 1: Name, description, key section headers (~200-500 tokens)
    Overview,
    /// Level 2: Main content with optional examples reduced toward ~1500 tokens.
    /// Instructions and prerequisites stay intact; use packing for a hard limit.
    Standard,
    /// Level 3: Full SKILL.md content (variable, typically 1000-5000 tokens)
    Full,
    /// Level 4: Full content + scripts + references (5000+ tokens)
    Complete,
    /// Auto-select based on context
    #[default]
    Auto,
}

impl DisclosureLevel {
    /// Target token budget for this disclosure level
    #[must_use]
    pub const fn token_budget(&self) -> Option<usize> {
        match self {
            Self::Minimal => Some(100),
            Self::Overview => Some(500),
            Self::Standard => Some(1500),
            Self::Full => None,
            Self::Complete => None,
            Self::Auto => None,
        }
    }

    /// Parse from string (CLI argument)
    #[must_use]
    pub fn from_str_or_level(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "minimal" | "0" => Some(Self::Minimal),
            "overview" | "1" => Some(Self::Overview),
            "standard" | "moderate" | "2" => Some(Self::Standard),
            "full" | "3" => Some(Self::Full),
            "complete" | "4" => Some(Self::Complete),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// Get human-readable name
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Overview => "overview",
            Self::Standard => "standard",
            Self::Full => "full",
            Self::Complete => "complete",
            Self::Auto => "auto",
        }
    }

    /// Numeric level for comparison
    #[must_use]
    pub const fn level_num(&self) -> u8 {
        match self {
            Self::Minimal => 0,
            Self::Overview => 1,
            Self::Standard => 2,
            Self::Full => 3,
            Self::Complete => 4,
            Self::Auto => 2, // Default to standard for comparison
        }
    }
}

// =============================================================================
// DISCLOSURE PLAN
// =============================================================================

/// Plan for disclosing skill content
#[derive(Debug, Clone)]
pub enum DisclosurePlan {
    /// Use a fixed disclosure level
    Level(DisclosureLevel),
    /// Use token packer with a budget
    Pack(TokenBudget),
}

impl Default for DisclosurePlan {
    fn default() -> Self {
        Self::Level(DisclosureLevel::Standard)
    }
}

/// Token budget for packing mode
#[derive(Debug, Clone)]
pub struct TokenBudget {
    /// Maximum tokens to emit
    pub tokens: usize,
    /// Packing mode
    pub mode: PackMode,
    /// Max slices per coverage group
    pub max_per_group: usize,
    /// Optional pack contract
    pub contract: Option<crate::core::skill::PackContract>,
    /// `max_per_group` is a default the caller did not ask for: once the
    /// first selection has spread across groups, the rest of the budget may
    /// take more slices from any group. An explicit cap stays a hard limit.
    pub group_cap_is_soft: bool,
}

impl TokenBudget {
    /// Create a new token budget with defaults
    #[must_use]
    pub const fn new(tokens: usize) -> Self {
        Self {
            tokens,
            mode: PackMode::Balanced,
            max_per_group: 2,
            contract: None,
            group_cap_is_soft: false,
        }
    }

    /// Create with a specific mode
    #[must_use]
    pub const fn with_mode(tokens: usize, mode: PackMode) -> Self {
        Self {
            tokens,
            mode,
            max_per_group: 2,
            contract: None,
            group_cap_is_soft: false,
        }
    }
}

/// Packing mode for token budget optimization
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum PackMode {
    /// Even distribution across slice types
    #[default]
    Balanced,
    /// Prioritize highest-utility slices
    UtilityFirst,
    /// Prioritize coverage (rules, commands first)
    CoverageFirst,
    /// Boost pitfalls and warnings
    PitfallSafe,
}

impl PackMode {
    /// Parse from string (CLI argument)
    #[must_use]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().replace('-', "_").as_str() {
            "balanced" => Some(Self::Balanced),
            "utility_first" | "utility" => Some(Self::UtilityFirst),
            "coverage_first" | "coverage" => Some(Self::CoverageFirst),
            "pitfall_safe" | "pitfall" => Some(Self::PitfallSafe),
            _ => None,
        }
    }
}

// =============================================================================
// DISCLOSED CONTENT
// =============================================================================

/// Content disclosed at a particular level or budget
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisclosedContent {
    /// Frontmatter/metadata (always included)
    pub frontmatter: DisclosedFrontmatter,
    /// Body content (may be truncated or absent)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Scripts (only at Complete level)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<ScriptFile>,
    /// References (only at Complete level)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<ReferenceFile>,
    /// Captured companion file contents (only at Complete level).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<CompanionFile>,
    /// Actual token count of this disclosure
    pub token_estimate: usize,
    /// The disclosure level used
    pub level: DisclosureLevel,
    /// Number of slices included (only for Pack mode)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slices_included: Option<usize>,
    /// Complete rules actually delivered, after predicates and budget selection.
    /// Summaries are not evidence that an agent received the underlying rule.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_rule_ids: Vec<String>,
}

/// Minimal frontmatter for disclosure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisclosedFrontmatter {
    /// Skill ID
    pub id: String,
    /// Skill name
    pub name: String,
    /// Version
    pub version: String,
    /// Description
    pub description: String,
    /// Tags (may be truncated at minimal level)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Dependencies
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

impl From<&SkillMetadata> for DisclosedFrontmatter {
    fn from(meta: &SkillMetadata) -> Self {
        Self {
            id: meta.id.clone(),
            name: meta.name.clone(),
            version: meta.version.clone(),
            description: meta.description.clone(),
            tags: meta.tags.clone(),
            requires: meta.requires.clone(),
        }
    }
}

// =============================================================================
// DISCLOSURE CONTEXT
// =============================================================================

/// Context for determining optimal disclosure level
#[derive(Debug, Clone, Default)]
pub struct DisclosureContext {
    /// Explicitly requested level (overrides all else)
    pub explicit_level: Option<DisclosureLevel>,
    /// Token budget for packing
    pub pack_budget: Option<usize>,
    /// Packing mode
    pub pack_mode: Option<PackMode>,
    /// Max slices per coverage group
    pub max_per_group: Option<usize>,
    /// Remaining tokens in agent context
    pub remaining_tokens: usize,
    /// Usage history for this skill
    pub usage_history: UsageHistory,
    /// Type of request
    pub request_type: RequestType,
}

/// Usage history for a skill
#[derive(Debug, Clone, Default)]
pub struct UsageHistory {
    /// Number of times used successfully
    pub successful_uses: u32,
    /// Number of times used unsuccessfully
    pub failed_uses: u32,
    /// Last used timestamp (Unix epoch seconds)
    pub last_used: Option<u64>,
}

/// Type of skill request
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestType {
    /// Direct request for specific skill
    Direct,
    /// Suggestion based on context
    #[default]
    Suggestion,
    /// Dependency of another skill
    Dependency,
}

// =============================================================================
// DISCLOSURE LOGIC
// =============================================================================

/// Generate content at a specified disclosure plan
pub fn disclose(
    spec: &SkillSpec,
    assets: &SkillAssets,
    plan: &DisclosurePlan,
) -> Result<DisclosedContent, PackError> {
    let working_dir = std::env::current_dir().unwrap_or_else(|_| ".".into());
    disclose_in_dir(spec, assets, plan, &working_dir, None)
}

/// Disclose content against the caller's working directory without changing
/// process state, so simultaneous MCP requests can use different projects.
pub(crate) fn disclose_in_dir(
    spec: &SkillSpec,
    assets: &SkillAssets,
    plan: &DisclosurePlan,
    working_dir: &Path,
    rule_weights: Option<&HashMap<String, f32>>,
) -> Result<DisclosedContent, PackError> {
    disclose_for_project(spec, assets, plan, working_dir, rule_weights, &[])
}

pub(crate) fn disclose_for_project(
    spec: &SkillSpec,
    assets: &SkillAssets,
    plan: &DisclosurePlan,
    working_dir: &Path,
    rule_weights: Option<&HashMap<String, f32>>,
    versions: &[super::skill::PackageVersion],
) -> Result<DisclosedContent, PackError> {
    match plan {
        DisclosurePlan::Level(level) => Ok(disclose_level_for_project(
            spec,
            assets,
            *level,
            working_dir,
            versions,
        )),
        DisclosurePlan::Pack(budget) => {
            disclose_packed(spec, assets, budget, working_dir, rule_weights, versions)
        }
    }
}

/// Generate content at a specified disclosure level
#[must_use]
pub fn disclose_level(
    spec: &SkillSpec,
    assets: &SkillAssets,
    level: DisclosureLevel,
) -> DisclosedContent {
    let working_dir = std::env::current_dir().unwrap_or_else(|_| ".".into());
    disclose_level_in_dir(spec, assets, level, &working_dir)
}

fn disclose_level_in_dir(
    spec: &SkillSpec,
    assets: &SkillAssets,
    level: DisclosureLevel,
    working_dir: &Path,
) -> DisclosedContent {
    disclose_level_for_project(spec, assets, level, working_dir, &[])
}

fn disclose_level_for_project(
    spec: &SkillSpec,
    assets: &SkillAssets,
    level: DisclosureLevel,
    working_dir: &Path,
    versions: &[super::skill::PackageVersion],
) -> DisclosedContent {
    let projected = if level == DisclosureLevel::Minimal {
        Vec::new()
    } else {
        super::slicing::project_sections(&spec.sections, |pred| {
            pred.evaluate_for(working_dir, versions)
        })
    };
    disclose_projected(spec, assets, level, projected)
}

/// The history lookup and rendering must use the same predicate evaluation,
/// even if a file or tool version changes during the request.
pub(crate) fn disclose_projected(
    spec: &SkillSpec,
    assets: &SkillAssets,
    level: DisclosureLevel,
    projected: Vec<SkillSection>,
) -> DisclosedContent {
    match level {
        DisclosureLevel::Minimal => {
            let frontmatter = minimal_frontmatter(&spec.metadata);
            DisclosedContent {
                frontmatter,
                body: None,
                scripts: vec![],
                references: vec![],
                assets: vec![],
                token_estimate: estimate_tokens_frontmatter(&spec.metadata, true),
                level,
                slices_included: None,
                exposed_rule_ids: Vec::new(),
            }
        }
        DisclosureLevel::Overview => {
            let frontmatter = DisclosedFrontmatter::from(&spec.metadata);
            let body = Some(extract_headings(&projected));
            let token_estimate = estimate_tokens_frontmatter(&spec.metadata, false)
                + estimate_tokens_body(body.as_deref());
            DisclosedContent {
                frontmatter,
                body,
                scripts: vec![],
                references: vec![],
                assets: vec![],
                token_estimate,
                level,
                slices_included: None,
                exposed_rule_ids: Vec::new(),
            }
        }
        DisclosureLevel::Standard => {
            let frontmatter = DisclosedFrontmatter::from(&spec.metadata);
            let (rendered, exposed_rule_ids) =
                render_standard_sections(&spec.sections, projected, 1500);
            let body = Some(rendered);
            let token_estimate = estimate_tokens_frontmatter(&spec.metadata, false)
                + estimate_tokens_body(body.as_deref());
            DisclosedContent {
                frontmatter,
                body,
                scripts: vec![],
                references: vec![],
                assets: vec![],
                token_estimate,
                level,
                slices_included: None,
                exposed_rule_ids,
            }
        }
        DisclosureLevel::Full => {
            let frontmatter = DisclosedFrontmatter::from(&spec.metadata);
            let (rendered, exposed_rule_ids) = render_sections(&projected);
            let body = Some(rendered);
            let token_estimate = estimate_tokens_frontmatter(&spec.metadata, false)
                + estimate_tokens_body(body.as_deref());
            DisclosedContent {
                frontmatter,
                body,
                scripts: vec![],
                references: vec![],
                assets: vec![],
                token_estimate,
                level,
                slices_included: None,
                exposed_rule_ids,
            }
        }
        DisclosureLevel::Complete => {
            let frontmatter = DisclosedFrontmatter::from(&spec.metadata);
            let (rendered, exposed_rule_ids) = render_sections(&projected);
            let body = Some(rendered);
            let token_estimate = estimate_tokens_frontmatter(&spec.metadata, false)
                + estimate_tokens_body(body.as_deref())
                + estimate_tokens_assets(assets);
            DisclosedContent {
                frontmatter,
                body,
                scripts: assets.scripts.clone(),
                references: assets.references.clone(),
                assets: assets.files.clone(),
                token_estimate,
                level,
                slices_included: None,
                exposed_rule_ids,
            }
        }
        DisclosureLevel::Auto => {
            // Default to Standard for Auto
            disclose_projected(spec, assets, DisclosureLevel::Standard, projected)
        }
    }
}

/// Pack content within a token budget
fn disclose_packed(
    spec: &SkillSpec,
    _assets: &SkillAssets,
    budget: &TokenBudget,
    working_dir: &Path,
    rule_weights: Option<&HashMap<String, f32>>,
    versions: &[super::skill::PackageVersion],
) -> Result<DisclosedContent, PackError> {
    // Start with frontmatter (always included)
    let frontmatter = DisclosedFrontmatter::from(&spec.metadata);
    let frontmatter_tokens = estimate_tokens_frontmatter(&spec.metadata, false);
    if frontmatter_tokens > budget.tokens {
        return Err(PackError::InsufficientBudget {
            required: frontmatter_tokens,
            available: budget.tokens,
        });
    }
    let slice_budget = budget.tokens - frontmatter_tokens;

    let slice_index = SkillSlicer::slice(spec);
    let eligible_slices: Vec<_> = slice_index
        .slices
        .into_iter()
        .filter(|slice| {
            slice
                .condition
                .as_ref()
                .is_none_or(|pred| pred.evaluate_for(working_dir, versions))
        })
        .map(|mut slice| {
            // Learned utility only changes preference among optional content.
            // Policies, prerequisites, and explicit contracts remain hard constraints.
            if matches!(slice.slice_type, SliceType::Rule | SliceType::Policy)
                && let Some(weight) = rule_weights.and_then(|weights| weights.get(&slice.id))
                && weight.is_finite()
                && *weight >= 0.0
            {
                slice.utility_score = (slice.utility_score * weight).clamp(0.0, 1.0);
            }
            // Reserve each slice's heading and separator independently. This
            // upper bound also holds when the packer changes selection order.
            let overhead = slice
                .section_title
                .as_ref()
                .map_or(2, |title| title.len() + 7);
            slice.token_estimate = (slice.content.trim_end().len() + overhead).div_ceil(4);
            slice
        })
        .collect();
    let mut constraints = PackConstraints::new(slice_budget, budget.max_per_group);
    constraints.contract = budget.contract.clone();
    constraints.fill_past_group_cap = budget.group_cap_is_soft;
    constraints
        .mandatory_slices
        .push(MandatorySlice::ByPredicate(MandatoryPredicate::Always));
    let packer = ConstrainedPacker;
    let packed = packer.pack(&eligible_slices, &constraints, budget.mode)?;

    let body_tokens = packed
        .slices
        .iter()
        .map(|slice| slice.token_estimate)
        .sum::<usize>();
    let body = if packed.slices.is_empty() {
        None
    } else {
        Some(render_packed_body(&packed.slices))
    };

    let level = if body_tokens < 100 {
        DisclosureLevel::Minimal
    } else if body_tokens < 500 {
        DisclosureLevel::Overview
    } else if body_tokens < 1500 {
        DisclosureLevel::Standard
    } else {
        DisclosureLevel::Full
    };

    let slice_count = packed.slices.len();
    let exposed_rule_ids = packed
        .slices
        .iter()
        .filter(|slice| matches!(slice.slice_type, SliceType::Rule | SliceType::Policy))
        .map(|slice| slice.id.clone())
        .collect();
    Ok(DisclosedContent {
        frontmatter,
        body,
        scripts: vec![],
        references: vec![],
        assets: vec![],
        token_estimate: frontmatter_tokens + body_tokens,
        level,
        slices_included: Some(slice_count),
        exposed_rule_ids,
    })
}

fn render_packed_body(slices: &[crate::core::skill::SkillSlice]) -> String {
    let mut out = String::new();
    let mut last_section = None;

    for slice in slices {
        if let Some(title) = &slice.section_title {
            if last_section.as_ref() == Some(title) {
                // Same section, just add spacer
                out.push_str("\n\n");
            } else {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str("## ");
                out.push_str(title);
                out.push_str("\n\n");
                last_section = Some(title.clone());
            }
        } else {
            // No section title (e.g. Overview maybe?), just spacer
            if !out.is_empty() {
                out.push_str("\n\n");
            }
        }
        out.push_str(slice.content.trim_end());
    }
    out
}

/// Determine optimal disclosure level based on context
#[must_use]
pub fn optimal_disclosure(context: &DisclosureContext) -> DisclosurePlan {
    // If explicitly requested, use that level
    if let Some(level) = context.explicit_level {
        return DisclosurePlan::Level(level);
    }

    // If a token budget is specified, use packing
    if let Some(tokens) = context.pack_budget {
        return DisclosurePlan::Pack(TokenBudget {
            tokens,
            mode: context.pack_mode.unwrap_or(PackMode::Balanced),
            max_per_group: context.max_per_group.unwrap_or(2),
            contract: None,
            group_cap_is_soft: context.max_per_group.is_none(),
        });
    }

    // If remaining context budget is low, give minimal
    if context.remaining_tokens < 1000 {
        return DisclosurePlan::Level(DisclosureLevel::Minimal);
    }

    // Successful use can omit optional examples. Restore the complete
    // instructions on a failed attempt, including for an automatic suggestion.
    if context.usage_history.failed_uses > 0 {
        return DisclosurePlan::Level(DisclosureLevel::Full);
    }
    if context.usage_history.successful_uses > 0 {
        return DisclosurePlan::Level(DisclosureLevel::Standard);
    }

    // If this is a direct request for the skill, give full
    if context.request_type == RequestType::Direct {
        return DisclosurePlan::Level(DisclosureLevel::Full);
    }

    // Default to overview for suggestions
    DisclosurePlan::Level(DisclosureLevel::Overview)
}

// =============================================================================
// HELPER FUNCTIONS
// =============================================================================

/// Create minimal frontmatter (id, name, one-line description)
fn minimal_frontmatter(meta: &SkillMetadata) -> DisclosedFrontmatter {
    // Truncate description to first sentence or 80 chars
    let description = meta
        .description
        .split('.')
        .next()
        .unwrap_or(&meta.description)
        .chars()
        .take(80)
        .collect::<String>();

    DisclosedFrontmatter {
        id: meta.id.clone(),
        name: meta.name.clone(),
        version: meta.version.clone(),
        description,
        tags: vec![],     // Omit tags at minimal level
        requires: vec![], // Omit requires at minimal level
    }
}

/// Extract just the headings from sections
fn extract_headings(sections: &[SkillSection]) -> String {
    let mut out = String::new();
    for section in sections {
        out.push_str("## ");
        out.push_str(&section.title);
        out.push('\n');
        if let Some(block) = section.blocks.first() {
            let summary: String = block
                .content
                .trim()
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(100)
                .collect();
            if !summary.is_empty() {
                out.push_str(&summary);
                out.push_str("...\n");
            }
        }
        out.push('\n');
    }
    out
}

fn render_sections(projected: &[SkillSection]) -> (String, Vec<String>) {
    (
        render_projected_sections(projected),
        projected_rule_ids(projected),
    )
}

fn projected_rule_ids(sections: &[SkillSection]) -> Vec<String> {
    sections
        .iter()
        .flat_map(|section| &section.blocks)
        .filter(|block| block.block_type == BlockType::Rule && !block.content.trim().is_empty())
        .map(|block| block.id.clone())
        .collect()
}

fn render_projected_sections(sections: &[SkillSection]) -> String {
    let mut out = String::new();
    for section in sections {
        out.push_str("## ");
        out.push_str(&section.title);
        out.push_str("\n\n");
        for block in &section.blocks {
            out.push_str(block.content.trim());
            out.push_str("\n\n");
        }
    }
    out
}

/// Keep main instructions intact and omit only whole optional examples.
///
/// Standard's target is deliberately soft: losing a later rule, warning, or
/// prerequisite to a long introduction is worse than exceeding the target.
/// Explicit token budgets go through the constrained packer instead.
fn render_standard_sections(
    sections: &[SkillSection],
    mut projected: Vec<SkillSection>,
    target_tokens: usize,
) -> (String, Vec<String>) {
    const OMITTED_EXAMPLE: &str = "[... example omitted; use --level full ...]";

    let exposed_rule_ids = projected_rule_ids(&projected);
    let full_body = render_projected_sections(&projected);
    let target_bytes = target_tokens.saturating_mul(4);
    if full_body.len() <= target_bytes {
        return (full_body, exposed_rule_ids);
    }

    // Projection strips directives after checking their dependency closure.
    // Consult the original blocks so any example required by visible content
    // also remains whole, including transitive example prerequisites.
    let visible_ids: HashSet<_> = projected
        .iter()
        .flat_map(|section| &section.blocks)
        .map(|block| block.id.as_str())
        .collect();
    let prerequisites: HashSet<String> = sections
        .iter()
        .flat_map(|section| &section.blocks)
        .filter(|block| visible_ids.contains(block.id.as_str()))
        .flat_map(|block| super::slicing::extract_block_directives(&block.content).2)
        .collect();
    drop(visible_ids);
    let optional_example = |block: &super::skill::SkillBlock| {
        block.block_type == BlockType::Code && !prerequisites.contains(&block.id)
    };

    // Reserve all main content, headings, separators, and omission markers
    // before considering any example. Selection never cuts a code fence or
    // a UTF-8 sequence, and an early example cannot displace later guidance.
    let mut used_bytes = full_body.len();
    for block in projected.iter().flat_map(|section| &section.blocks) {
        if optional_example(block) {
            used_bytes = used_bytes - block.content.trim().len() + OMITTED_EXAMPLE.len();
        }
    }
    for block in projected.iter_mut().flat_map(|section| &mut section.blocks) {
        if !optional_example(block) {
            continue;
        }
        let with_example = used_bytes - OMITTED_EXAMPLE.len() + block.content.trim().len();
        if with_example <= target_bytes || with_example <= used_bytes {
            used_bytes = with_example;
        } else {
            block.content = OMITTED_EXAMPLE.to_string();
        }
    }

    (render_projected_sections(&projected), exposed_rule_ids)
}

/// Estimate tokens for frontmatter
fn estimate_tokens_frontmatter(meta: &SkillMetadata, minimal: bool) -> usize {
    // Rough estimate: id + name + version + description
    let base = meta.id.len() + meta.name.len() + meta.version.len() + meta.description.len();
    let extras = if minimal {
        0
    } else {
        meta.tags
            .iter()
            .map(std::string::String::len)
            .sum::<usize>()
            + meta
                .requires
                .iter()
                .map(std::string::String::len)
                .sum::<usize>()
    };
    // Rough: 4 chars per token
    (base + extras) / 4 + 20 // +20 for formatting overhead
}

/// Estimate tokens for body content
fn estimate_tokens_body(body: Option<&str>) -> usize {
    body.map_or(0, |b| b.len() / 4)
}

/// Estimate tokens for assets
fn estimate_tokens_assets(assets: &SkillAssets) -> usize {
    // Scripts: file paths + language info
    let scripts = assets
        .scripts
        .iter()
        .map(|s| s.path.to_string_lossy().len() + s.language.len() + 20)
        .sum::<usize>();
    // References: file paths
    let refs = assets
        .references
        .iter()
        .map(|r| r.path.to_string_lossy().len() + r.file_type.len() + 10)
        .sum::<usize>();
    let payload_bytes = if assets.files.is_empty() {
        0
    } else {
        let json_bytes = serde_json::json!(&assets.files).to_string().len();
        let human_bytes = assets
            .files
            .iter()
            .map(|file| render_companion(file).len())
            .sum::<usize>();
        json_bytes.max(human_bytes)
    };
    (scripts + refs + payload_bytes).div_ceil(4)
}

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::{BlockType, PackContract, SkillBlock};

    fn policy_spec() -> SkillSpec {
        let mut spec = SkillSpec::new("safe", "Safe");
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![SkillBlock {
                id: "policy-secrets".into(),
                block_type: BlockType::Rule,
                content: "Never leak secrets.".into(),
            }],
        });
        spec
    }

    #[test]
    fn rule_exposure_matches_complete_projected_content_only() {
        let directory = tempfile::tempdir().unwrap();
        let mut spec = policy_spec();
        spec.sections[0].blocks.extend([
            SkillBlock {
                id: "rule-scoped".into(),
                block_type: BlockType::Rule,
                content: "::: if file:enabled.flag :::\nSCOPED_RULE\n::: endif :::".into(),
            },
            SkillBlock {
                id: "rule-dependent".into(),
                block_type: BlockType::Rule,
                content: "::: requires rule-scoped :::\nDEPENDENT_RULE".into(),
            },
            SkillBlock {
                id: "rule-unavailable".into(),
                block_type: BlockType::Rule,
                content: "::: requires absent-rule :::\nUNAVAILABLE_RULE".into(),
            },
        ]);
        let assets = SkillAssets::default();
        for enabled in [false, true] {
            if enabled {
                std::fs::write(directory.path().join("enabled.flag"), "").unwrap();
            }
            for level in [DisclosureLevel::Minimal, DisclosureLevel::Overview] {
                let summary = disclose_level_in_dir(&spec, &assets, level, directory.path());
                assert!(summary.exposed_rule_ids.is_empty(), "{level:?}");
            }
            for plan in [
                DisclosurePlan::Level(DisclosureLevel::Standard),
                DisclosurePlan::Level(DisclosureLevel::Full),
                DisclosurePlan::Level(DisclosureLevel::Complete),
                DisclosurePlan::Pack(TokenBudget {
                    max_per_group: usize::MAX,
                    ..TokenBudget::new(2000)
                }),
            ] {
                let disclosed =
                    disclose_in_dir(&spec, &assets, &plan, directory.path(), None).unwrap();
                let body = disclosed.body.as_deref().unwrap();
                let ids: HashSet<_> = disclosed
                    .exposed_rule_ids
                    .iter()
                    .map(String::as_str)
                    .collect();
                assert!(ids.contains("policy-secrets"), "{plan:?}");
                assert_eq!(ids.contains("rule-scoped"), enabled, "{plan:?}");
                assert_eq!(ids.contains("rule-dependent"), enabled, "{plan:?}");
                assert!(!ids.contains("rule-unavailable"), "{plan:?}");
                assert_eq!(body.contains("SCOPED_RULE"), enabled);
                assert_eq!(body.contains("DEPENDENT_RULE"), enabled);
                assert!(!body.contains("UNAVAILABLE_RULE"));
            }
        }
    }

    #[test]
    fn learned_rule_preferences_change_selection_without_dropping_required_content() {
        let directory = tempfile::tempdir().unwrap();
        let mut spec = policy_spec();
        spec.sections[0].blocks[0].content =
            "::: requires safety-setup :::\nNever leak secrets.".into();
        spec.sections[0].blocks.extend([
            SkillBlock {
                id: "safety-setup".into(),
                block_type: BlockType::Code,
                content: "```text\nProtect credentials.\n```".into(),
            },
            SkillBlock {
                id: "rule-alpha".into(),
                block_type: BlockType::Rule,
                content: "Choose the alpha workflow. ".repeat(8),
            },
            SkillBlock {
                id: "rule-omega".into(),
                block_type: BlockType::Rule,
                content: "Choose the omega workflow. ".repeat(8),
            },
        ]);
        // The two alternatives have equal cost; the budget admits exactly one
        // in addition to the policy and its prerequisite example.
        let costs: HashMap<_, _> = SkillSlicer::slice(&spec)
            .slices
            .into_iter()
            .map(|slice| {
                let overhead = slice
                    .section_title
                    .as_ref()
                    .map_or(2, |title| title.len() + 7);
                (
                    slice.id,
                    (slice.content.trim_end().len() + overhead).div_ceil(4),
                )
            })
            .collect();
        let mut budget = TokenBudget::new(
            estimate_tokens_frontmatter(&spec.metadata, false)
                + costs["policy-secrets"]
                + costs["safety-setup"]
                + costs["rule-alpha"],
        );
        budget.mode = PackMode::UtilityFirst;
        let weights = HashMap::from([
            ("policy-secrets".into(), 0.0),
            ("rule-alpha".into(), 0.5),
            ("rule-omega".into(), 1.5),
        ]);
        let assets = SkillAssets::default();
        let disclosed = disclose_in_dir(
            &spec,
            &assets,
            &DisclosurePlan::Pack(budget.clone()),
            directory.path(),
            Some(&weights),
        )
        .unwrap();
        let body = disclosed.body.as_deref().unwrap();
        assert!(body.contains("Never leak secrets.") && body.contains("Protect credentials."));
        assert!(body.contains("omega workflow") && !body.contains("alpha workflow"));
        assert_eq!(disclosed.exposed_rule_ids.len(), 2);
        assert!(
            disclosed
                .exposed_rule_ids
                .iter()
                .any(|id| id == "rule-omega")
        );
        assert!(
            !disclosed
                .exposed_rule_ids
                .iter()
                .any(|id| id == "safety-setup")
        );
        assert!(disclosed.token_estimate <= budget.tokens);

        budget.contract = Some(PackContract {
            id: "required-alpha".into(),
            description: "Explicitly require the lower-ranked rule".into(),
            required_groups: vec![],
            mandatory_slices: vec!["rule-alpha".into()],
            max_per_group: None,
            group_weights: None,
            tag_weights: None,
        });
        let required = disclose_in_dir(
            &spec,
            &assets,
            &DisclosurePlan::Pack(budget),
            directory.path(),
            Some(&weights),
        )
        .unwrap();
        assert!(
            required
                .exposed_rule_ids
                .iter()
                .any(|id| id == "rule-alpha")
        );
        assert!(
            !required
                .exposed_rule_ids
                .iter()
                .any(|id| id == "rule-omega")
        );
    }

    #[test]
    fn complete_disclosure_carries_payloads_and_counts_encoded_contents() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("SKILL.md"), "# Package\n").unwrap();
        std::fs::create_dir(dir.path().join("scripts")).unwrap();
        std::fs::create_dir(dir.path().join("assets")).unwrap();
        let script = "echo \"quotes and \\\\ backslashes\"\n".repeat(100);
        std::fs::write(dir.path().join("scripts/check.sh"), &script).unwrap();
        std::fs::write(dir.path().join("assets/data.bin"), [0, 255, 10, 128]).unwrap();
        let snapshot = super::super::assets::discover(&dir.path().join("SKILL.md")).unwrap();
        let assets = snapshot.with_contents();
        let spec = policy_spec();
        let complete = disclose_level(&spec, &assets, DisclosureLevel::Complete);
        assert_eq!(complete.assets, snapshot.files);
        assert_eq!(complete.scripts.len(), 1);
        let full = disclose_level(&spec, &assets, DisclosureLevel::Full);
        let encoded_bytes = serde_json::json!(&complete.assets).to_string().len();
        let rendered_bytes = complete
            .assets
            .iter()
            .map(|file| render_companion(file).len())
            .sum::<usize>();
        assert!(
            complete.token_estimate
                >= full.token_estimate + encoded_bytes.max(rendered_bytes).div_ceil(4)
        );
        assert!(
            complete
                .assets
                .iter()
                .any(|file| file.content.as_deref() == Some(script.as_str()))
        );

        for level in [
            DisclosureLevel::Minimal,
            DisclosureLevel::Overview,
            DisclosureLevel::Standard,
            DisclosureLevel::Full,
        ] {
            let disclosed = disclose_level(&spec, &assets, level);
            assert!(disclosed.assets.is_empty());
            assert!(disclosed.scripts.is_empty());
            assert!(disclosed.references.is_empty());
        }
        let packed = disclose(
            &spec,
            &assets,
            &DisclosurePlan::Pack(TokenBudget::new(1000)),
        )
        .unwrap();
        assert!(packed.assets.is_empty());
        assert!(packed.token_estimate <= 1000);
    }

    #[test]
    fn explicit_working_directory_controls_level_and_packed_disclosure() {
        let enabled = tempfile::tempdir().unwrap();
        let disabled = tempfile::tempdir().unwrap();
        std::fs::write(enabled.path().join("enabled.flag"), "").unwrap();
        let spec = crate::core::spec_lens::parse_markdown(
            "# Scoped Skill\n\nDescription.\n\n## Rules\n\n\
             ::: if file:enabled.flag :::\nPROJECT_ONLY_CONTENT\n::: endif :::\n",
        )
        .unwrap();
        let assets = SkillAssets::default();
        for plan in [
            DisclosurePlan::Level(DisclosureLevel::Overview),
            DisclosurePlan::Level(DisclosureLevel::Standard),
            DisclosurePlan::Level(DisclosureLevel::Full),
            DisclosurePlan::Level(DisclosureLevel::Complete),
            DisclosurePlan::Level(DisclosureLevel::Auto),
            DisclosurePlan::Pack(TokenBudget::new(2000)),
        ] {
            let visible = disclose_in_dir(&spec, &assets, &plan, enabled.path(), None).unwrap();
            let hidden = disclose_in_dir(&spec, &assets, &plan, disabled.path(), None).unwrap();
            assert!(
                visible
                    .body
                    .as_deref()
                    .unwrap_or("")
                    .contains("PROJECT_ONLY_CONTENT"),
                "{plan:?}"
            );
            assert!(
                !hidden
                    .body
                    .as_deref()
                    .unwrap_or("")
                    .contains("PROJECT_ONLY_CONTENT"),
                "{plan:?}"
            );
        }
    }

    #[test]
    fn prerequisite_closure_is_required_at_every_unpacked_disclosure_level() {
        use crate::core::skill::{BlockType, SkillBlock};
        let dir = tempfile::tempdir().unwrap();
        let block = |id: &str, content: &str| SkillBlock {
            id: id.into(),
            block_type: BlockType::Text,
            content: content.into(),
        };
        let section = |title: &str, blocks| SkillSection {
            id: title.to_lowercase(),
            title: title.into(),
            blocks,
        };
        let mut spec = SkillSpec::new("example", "Example");
        spec.sections = vec![
            section(
                "Dependent",
                vec![block("leaf", "::: requires middle :::\nUSE_PROVIDER")],
            ),
            section(
                "Intermediate",
                vec![block("middle", "::: requires base :::\nUSE_BASE")],
            ),
            section(
                "Provider",
                vec![block(
                    "base",
                    "::: if file:enabled :::\nBASE\n::: endif :::",
                )],
            ),
            section("Available", vec![block("always", "ALWAYS")]),
            section(
                "Broken",
                vec![block("missing", "::: requires absent :::\nBROKEN")],
            ),
            section(
                "Cycle",
                vec![
                    block("left", "::: requires right :::\nCYCLE_LEFT"),
                    block("right", "::: requires left :::\nCYCLE_RIGHT"),
                ],
            ),
        ];
        for enabled in [false, true] {
            if enabled {
                std::fs::write(dir.path().join("enabled"), "").unwrap();
            }
            for level in [
                DisclosureLevel::Overview,
                DisclosureLevel::Standard,
                DisclosureLevel::Full,
                DisclosureLevel::Complete,
            ] {
                let view = disclose_level_in_dir(&spec, &SkillAssets::default(), level, dir.path());
                let body = view.body.unwrap();
                assert_eq!(body.contains("USE_PROVIDER"), enabled, "{level:?}: {body}");
                assert_eq!(body.contains("## Provider"), enabled);
                assert!(body.contains("ALWAYS"));
                assert!(!body.contains("BROKEN") && !body.contains("CYCLE"));
                assert!(!body.contains("::: requires"));
            }
        }
    }

    #[test]
    fn conditional_scope_is_filtered_at_every_disclosure_level() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("enabled.flag");
        let md = "# Scoped Skill\n\nDescription.\n\n## Conditional Rules\n\n\
             ::: if file:enabled.flag :::\nGATED_FIRST\n\nGATED_SECOND\n\n\
             ```sh\necho GATED_CODE\n```\n::: endif :::\n\n\
             ## Always\n\nALWAYS_VISIBLE\n";
        let spec = crate::core::spec_lens::parse_markdown(md).unwrap();
        let assets = SkillAssets::default();
        for level in [
            DisclosureLevel::Overview,
            DisclosureLevel::Standard,
            DisclosureLevel::Full,
            DisclosureLevel::Complete,
        ] {
            let disclosed = disclose_level_in_dir(&spec, &assets, level, dir.path());
            let body = disclosed.body.unwrap();
            assert!(body.contains("ALWAYS_VISIBLE"), "{level:?}: {body}");
            assert!(!body.contains("GATED_"), "{level:?}: {body}");
            assert!(!body.contains("Conditional Rules"), "{level:?}: {body}");
            assert!(!body.contains("::: if"), "{level:?}: {body}");
        }
        let packed = disclose_in_dir(
            &spec,
            &assets,
            &DisclosurePlan::Pack(TokenBudget::new(2000)),
            dir.path(),
            None,
        )
        .unwrap();
        assert!(!packed.body.unwrap().contains("GATED_"));
        std::fs::write(gate, "").unwrap();
        let full = disclose_level_in_dir(&spec, &assets, DisclosureLevel::Full, dir.path());
        let body = full.body.unwrap();
        for expected in [
            "GATED_FIRST",
            "GATED_SECOND",
            "GATED_CODE",
            "ALWAYS_VISIBLE",
        ] {
            assert!(body.contains(expected), "{body}");
        }
        let overview = disclose_level_in_dir(&spec, &assets, DisclosureLevel::Overview, dir.path());
        assert!(overview.body.unwrap().contains("GATED_FIRST"));
        let packed = disclose_in_dir(
            &spec,
            &assets,
            &DisclosurePlan::Pack(TokenBudget::new(2000)),
            dir.path(),
            None,
        )
        .unwrap();
        let body = packed.body.unwrap();
        assert!(body.contains("GATED_SECOND"));
        assert!(body.contains("GATED_CODE"));
    }

    #[test]
    fn test_pack_rejects_insufficient_frontmatter_budget() {
        let spec = policy_spec();
        let required = estimate_tokens_frontmatter(&spec.metadata, false);
        let result = disclose(
            &spec,
            &SkillAssets::default(),
            &DisclosurePlan::Pack(TokenBudget::new(required - 1)),
        );
        assert!(matches!(result, Err(PackError::InsufficientBudget { .. })));
    }

    #[test]
    fn test_pack_small_budget_keeps_required_policy() {
        let spec = policy_spec();
        let frontmatter = estimate_tokens_frontmatter(&spec.metadata, false);
        let budget = frontmatter + 20;
        let disclosed = disclose(
            &spec,
            &SkillAssets::default(),
            &DisclosurePlan::Pack(TokenBudget::new(budget)),
        )
        .unwrap();
        assert!(disclosed.body.unwrap().contains("Never leak secrets."));
        assert_eq!(disclosed.slices_included, Some(1));
        assert!(disclosed.token_estimate <= budget);
        assert!(
            disclose(
                &spec,
                &SkillAssets::default(),
                &DisclosurePlan::Pack(TokenBudget::new(frontmatter)),
            )
            .is_err(),
            "a mandatory policy cannot silently disappear"
        );
    }

    #[test]
    fn test_pack_propagates_missing_contract_slice() {
        let spec = policy_spec();
        let mut budget = TokenBudget::new(1000);
        budget.contract = Some(PackContract {
            id: "require-missing".into(),
            description: "Must include an unavailable prerequisite".into(),
            required_groups: vec![],
            mandatory_slices: vec!["missing".into()],
            max_per_group: None,
            group_weights: None,
            tag_weights: None,
        });
        let result = disclose(
            &spec,
            &SkillAssets::default(),
            &DisclosurePlan::Pack(budget),
        );
        assert!(matches!(
            result,
            Err(PackError::MissingMandatorySlice { .. })
        ));
    }

    #[test]
    fn test_pack_accounts_for_heading_when_first_block_is_omitted() {
        let mut spec = policy_spec();
        spec.sections[0].title = "A long mandatory policy heading ".repeat(8);
        spec.sections[0].blocks.insert(
            0,
            SkillBlock {
                id: "large-introduction".into(),
                block_type: BlockType::Text,
                content: "Optional introduction. ".repeat(200),
            },
        );
        let frontmatter = estimate_tokens_frontmatter(&spec.metadata, false);
        assert!(
            disclose(
                &spec,
                &SkillAssets::default(),
                &DisclosurePlan::Pack(TokenBudget::new(frontmatter + 20)),
            )
            .is_err(),
            "the policy's heading must fit even when an earlier block does not"
        );
        let budget = frontmatter + 100;
        let disclosed = disclose(
            &spec,
            &SkillAssets::default(),
            &DisclosurePlan::Pack(TokenBudget::new(budget)),
        )
        .unwrap();
        let body = disclosed.body.unwrap();
        assert!(body.contains("Never leak secrets."));
        assert!(!body.contains("Optional introduction."));
        assert!(frontmatter + body.len().div_ceil(4) <= budget);
        assert!(disclosed.token_estimate <= budget);
    }

    #[test]
    fn test_disclosure_level_from_str() {
        assert_eq!(
            DisclosureLevel::from_str_or_level("minimal"),
            Some(DisclosureLevel::Minimal)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("0"),
            Some(DisclosureLevel::Minimal)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("overview"),
            Some(DisclosureLevel::Overview)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("1"),
            Some(DisclosureLevel::Overview)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("standard"),
            Some(DisclosureLevel::Standard)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("2"),
            Some(DisclosureLevel::Standard)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("full"),
            Some(DisclosureLevel::Full)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("3"),
            Some(DisclosureLevel::Full)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("complete"),
            Some(DisclosureLevel::Complete)
        );
        assert_eq!(
            DisclosureLevel::from_str_or_level("4"),
            Some(DisclosureLevel::Complete)
        );
        assert_eq!(DisclosureLevel::from_str_or_level("invalid"), None);
    }

    #[test]
    fn test_disclosure_level_token_budget() {
        assert_eq!(DisclosureLevel::Minimal.token_budget(), Some(100));
        assert_eq!(DisclosureLevel::Overview.token_budget(), Some(500));
        assert_eq!(DisclosureLevel::Standard.token_budget(), Some(1500));
        assert_eq!(DisclosureLevel::Full.token_budget(), None);
        assert_eq!(DisclosureLevel::Complete.token_budget(), None);
    }

    #[test]
    fn test_pack_mode_from_str() {
        assert_eq!(PackMode::from_str("balanced"), Some(PackMode::Balanced));
        assert_eq!(
            PackMode::from_str("utility_first"),
            Some(PackMode::UtilityFirst)
        );
        assert_eq!(
            PackMode::from_str("utility-first"),
            Some(PackMode::UtilityFirst)
        );
        assert_eq!(
            PackMode::from_str("coverage_first"),
            Some(PackMode::CoverageFirst)
        );
        assert_eq!(
            PackMode::from_str("pitfall_safe"),
            Some(PackMode::PitfallSafe)
        );
        assert_eq!(PackMode::from_str("invalid"), None);
    }

    #[test]
    fn test_optimal_disclosure_explicit() -> Result<(), String> {
        let ctx = DisclosureContext {
            explicit_level: Some(DisclosureLevel::Full),
            ..Default::default()
        };
        match optimal_disclosure(&ctx) {
            DisclosurePlan::Level(level) => {
                assert_eq!(level, DisclosureLevel::Full);
                Ok(())
            }
            other => Err(format!("Expected Level plan, got {:?}", other)),
        }
    }

    #[test]
    fn test_optimal_disclosure_pack_budget() -> Result<(), String> {
        let ctx = DisclosureContext {
            pack_budget: Some(800),
            pack_mode: Some(PackMode::UtilityFirst),
            ..Default::default()
        };
        match optimal_disclosure(&ctx) {
            DisclosurePlan::Pack(budget) => {
                assert_eq!(budget.tokens, 800);
                assert_eq!(budget.mode, PackMode::UtilityFirst);
                Ok(())
            }
            other => Err(format!("Expected Pack plan, got {:?}", other)),
        }
    }

    #[test]
    fn test_optimal_disclosure_low_tokens() -> Result<(), String> {
        let ctx = DisclosureContext {
            remaining_tokens: 500,
            ..Default::default()
        };
        match optimal_disclosure(&ctx) {
            DisclosurePlan::Level(level) => {
                assert_eq!(level, DisclosureLevel::Minimal);
                Ok(())
            }
            other => Err(format!("Expected Level plan, got {:?}", other)),
        }
    }

    #[test]
    fn test_optimal_disclosure_direct_request() -> Result<(), String> {
        let ctx = DisclosureContext {
            request_type: RequestType::Direct,
            remaining_tokens: 10000,
            ..Default::default()
        };
        match optimal_disclosure(&ctx) {
            DisclosurePlan::Level(level) => {
                assert_eq!(level, DisclosureLevel::Full);
                Ok(())
            }
            other => Err(format!("Expected Level plan, got {:?}", other)),
        }
    }

    #[test]
    fn standard_disclosure_preserves_late_instructions_and_whole_examples() {
        let dir = tempfile::tempdir().unwrap();
        let markdown = format!(
            "# Safe Workflow\n\nDescription.\n\n## Examples\n\n~~~~rust\n{}\n~~~~\n\n\
             ```rust\nlet concise_example = true;\n```\n\n\
             ## Critical Rules\n\nNever overwrite unreviewed changes.\n\n\
             ## Pitfalls\n\nDo not trust an unverified result.\n\n\
             ## Checklist\n\n- [ ] Validate before publishing.\n\n\
             ## Commands\n\n```sh\ncargo check\n```\n",
            "// LARGE_EXAMPLE: 確認してください\n".repeat(400)
        );
        let spec = crate::core::spec_lens::parse_markdown(&markdown).unwrap();
        let disclosed = disclose_in_dir(
            &spec,
            &SkillAssets::default(),
            &DisclosurePlan::Level(DisclosureLevel::Standard),
            dir.path(),
            None,
        )
        .unwrap();
        let body = disclosed.body.unwrap();
        for instruction in [
            "Never overwrite unreviewed changes.",
            "Do not trust an unverified result.",
            "- [ ] Validate before publishing.",
            "```sh\ncargo check\n```",
        ] {
            assert!(
                body.contains(instruction),
                "lost instruction: {instruction}"
            );
        }
        assert!(body.contains("```rust\nlet concise_example = true;\n```"));
        assert!(!body.contains("LARGE_EXAMPLE"));
        assert!(!body.contains("~~~~"));
        assert!(body.contains("example omitted; use --level full"));
        assert_eq!(
            body.lines().filter(|line| line.starts_with("```")).count(),
            4
        );
        assert_eq!(
            disclosed.token_estimate,
            estimate_tokens_frontmatter(&spec.metadata, false) + body.len() / 4
        );
        assert!(disclosed.token_estimate <= 1500);
    }

    #[test]
    fn standard_disclosure_preserves_main_content_above_its_soft_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = policy_spec();
        spec.sections.insert(
            0,
            SkillSection {
                id: "context".into(),
                title: "Context".into(),
                blocks: vec![SkillBlock {
                    id: "long-main-content".into(),
                    block_type: BlockType::Text,
                    content: "Context needed to apply this workflow. ".repeat(300),
                }],
            },
        );
        let assets = SkillAssets::default();
        let standard = disclose_level_in_dir(&spec, &assets, DisclosureLevel::Standard, dir.path());
        let full = disclose_level_in_dir(&spec, &assets, DisclosureLevel::Full, dir.path());
        assert!(
            standard
                .body
                .as_deref()
                .unwrap()
                .contains("Never leak secrets.")
        );
        assert_eq!(standard.body, full.body);
        assert_eq!(standard.token_estimate, full.token_estimate);
        assert!(standard.token_estimate > 1500);
    }

    #[test]
    fn standard_disclosure_retains_transitive_example_prerequisites() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = policy_spec();
        spec.sections[0].blocks[0].content =
            "::: requires setup-example :::\nNever leak secrets.".into();
        spec.sections.push(SkillSection {
            id: "examples".into(),
            title: "Examples".into(),
            blocks: vec![
                SkillBlock {
                    id: "setup-example".into(),
                    block_type: BlockType::Code,
                    content: format!(
                        "::: requires base-example :::\n```rust\n{}\n```",
                        "// REQUIRED_SETUP\n".repeat(400)
                    ),
                },
                SkillBlock {
                    id: "base-example".into(),
                    block_type: BlockType::Code,
                    content: "```rust\nlet required_base = true;\n```".into(),
                },
                SkillBlock {
                    id: "optional-example".into(),
                    block_type: BlockType::Code,
                    content: format!("```rust\n{}\n```", "// OPTIONAL\n".repeat(400)),
                },
            ],
        });
        let disclosed = disclose_level_in_dir(
            &spec,
            &SkillAssets::default(),
            DisclosureLevel::Standard,
            dir.path(),
        );
        let body = disclosed.body.unwrap();
        assert!(body.contains("Never leak secrets."));
        assert!(body.contains(&"// REQUIRED_SETUP\n".repeat(400)));
        assert!(body.contains("let required_base = true;"));
        assert!(!body.contains("OPTIONAL"));
        assert!(!body.contains("::: requires"));
        assert!(disclosed.token_estimate > 1500);
    }

    #[test]
    fn standard_disclosure_filters_conditions_before_reducing_examples() {
        let enabled = tempfile::tempdir().unwrap();
        let disabled = tempfile::tempdir().unwrap();
        std::fs::write(enabled.path().join("enabled.flag"), "").unwrap();
        let markdown = format!(
            "# Scoped Workflow\n\nDescription.\n\n## Examples\n\n```rust\n{}\n```\n\n\
             ## Conditional Rules\n\n::: if file:enabled.flag :::\n\
             GATED_INSTRUCTION\n::: endif :::\n\n\
             ## Rules\n\nALWAYS_VISIBLE\n",
            "// LONG_OPTIONAL_EXAMPLE\n".repeat(400)
        );
        let spec = crate::core::spec_lens::parse_markdown(&markdown).unwrap();
        for (working_dir, expected) in [(enabled.path(), true), (disabled.path(), false)] {
            let disclosed = disclose_in_dir(
                &spec,
                &SkillAssets::default(),
                &DisclosurePlan::Level(DisclosureLevel::Standard),
                working_dir,
                None,
            )
            .unwrap();
            let body = disclosed.body.unwrap();
            assert_eq!(body.contains("GATED_INSTRUCTION"), expected);
            assert_eq!(body.contains("Conditional Rules"), expected);
            assert!(body.contains("ALWAYS_VISIBLE"));
            assert!(!body.contains("LONG_OPTIONAL_EXAMPLE"));
            assert!(!body.contains("::: if"));
        }
    }

    #[test]
    fn standard_disclosure_leaves_short_rendering_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let spec = crate::core::spec_lens::parse_markdown(
            "# Short Skill\n\nDescription.\n\n## Rules\n\nKeep this rule.\n\n\
             ## Examples\n\n```rust\nlet sample = \"🙂\";\n```\n",
        )
        .unwrap();
        let assets = SkillAssets::default();
        let standard = disclose_level_in_dir(&spec, &assets, DisclosureLevel::Standard, dir.path());
        let full = disclose_level_in_dir(&spec, &assets, DisclosureLevel::Full, dir.path());
        assert_eq!(standard.body, full.body);
        assert_eq!(standard.token_estimate, full.token_estimate);
    }

    #[test]
    fn test_minimal_frontmatter() {
        let meta = SkillMetadata {
            id: "test-skill".to_string(),
            name: "Test Skill".to_string(),
            version: "1.0.0".to_string(),
            description: "This is a test skill. It has multiple sentences.".to_string(),
            tags: vec!["tag1".to_string(), "tag2".to_string()],
            ..Default::default()
        };
        let fm = minimal_frontmatter(&meta);
        assert_eq!(fm.id, "test-skill");
        assert_eq!(fm.name, "Test Skill");
        assert!(fm.description.len() <= 80);
        assert!(fm.tags.is_empty()); // Tags omitted at minimal
    }
}
