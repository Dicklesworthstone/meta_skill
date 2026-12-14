//! Suggestion output formatter

use console::style;
use serde::Serialize;

use crate::cli::output::{Formattable, OutputFormat};
use crate::core::requirements::SkillRequirementReport;
use crate::meta_skills::swarm::SwarmPlan;

/// Typed identities keep a task kit distinct from an ordinary skill with the same ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionKind {
    Skill,
    MetaSkill,
}

impl SuggestionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::MetaSkill => "meta_skill",
        }
    }
}

/// Percentage breakdown of signal contributions to a suggestion score
#[derive(Debug, Clone, Default, Serialize)]
pub struct ScorePercentageBreakdown {
    /// Share of the score attributable to an explicit task query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_pct: Option<f32>,
    /// Project/context match percentage
    pub context_pct: f32,
    /// Historical usage percentage
    pub history_pct: f32,
    /// Exploration bonus percentage
    pub exploration_pct: f32,
    /// Favorites boost percentage
    pub favorites_pct: f32,
}

impl ScorePercentageBreakdown {
    /// Calculate percentages from raw score components
    pub fn from_components(
        contextual_score: f32,
        thompson_score: f32,
        exploration_bonus: f32,
        personal_boost: f32,
    ) -> Self {
        // The final score is approximately: contextual*0.7 + thompson*0.3 + exploration + personal
        // Normalize to percentages
        let total =
            contextual_score * 0.7 + thompson_score * 0.3 + exploration_bonus + personal_boost;
        if total <= 0.0 {
            return Self::default();
        }

        // Calculate contribution percentages
        let context_raw = contextual_score * 0.7;
        let history_raw = thompson_score * 0.3; // Thompson includes history signal
        let exploration_raw = exploration_bonus;
        let favorites_raw = personal_boost;

        let sum = context_raw + history_raw + exploration_raw + favorites_raw;
        if sum <= 0.0 {
            return Self::default();
        }

        Self {
            query_pct: None,
            context_pct: (context_raw / sum * 100.0).round(),
            history_pct: (history_raw / sum * 100.0).round(),
            exploration_pct: (exploration_raw / sum * 100.0).round(),
            favorites_pct: (favorites_raw / sum * 100.0).round(),
        }
    }

    /// Check if any meaningful breakdown is available
    pub fn has_breakdown(&self) -> bool {
        self.query_pct.is_some_and(|pct| pct > 0.0)
            || self.context_pct > 0.0
            || self.history_pct > 0.0
            || self.exploration_pct > 0.0
            || self.favorites_pct > 0.0
    }
}

/// Cost of a concrete packed disclosure for one suggested root.
#[derive(Debug, Clone, Serialize)]
pub struct SuggestionPack {
    pub pack_budget: usize,
    /// Estimated root and prerequisite tokens combined.
    pub packed_token_estimate: usize,
    /// Number of selected slices in the root skill.
    pub slice_count: usize,
    pub dependencies: Vec<String>,
}

impl std::fmt::Display for SuggestionPack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} of {} tokens, {} root slices, {} prerequisites",
            self.packed_token_estimate,
            self.pack_budget,
            self.slice_count,
            self.dependencies.len()
        )
    }
}

/// A skill suggestion with confidence and explanation
#[derive(Debug, Clone)]
pub struct SuggestionItem {
    pub kind: SuggestionKind,
    /// Skill ID
    pub skill_id: String,
    /// Canonical sources selected by a task kit's conditions and token budget.
    pub source_skill_ids: Vec<String>,
    /// Skill name
    pub name: String,
    /// Short description
    pub description: String,
    /// Confidence score (0.0-1.0)
    pub confidence: f32,
    /// Reason/explanation for the suggestion
    pub reason: Option<String>,
    /// Whether this is a discovery/exploration suggestion
    pub is_discovery: bool,
    /// Tags for the skill
    pub tags: Vec<String>,
    /// Percentage breakdown of score components (for --explain)
    pub breakdown: Option<ScorePercentageBreakdown>,
    /// Hard requirements and their availability in the current environment.
    pub requirements: Option<SkillRequirementReport>,
    pub pack: Option<SuggestionPack>,
}

/// Context information for suggestions
#[derive(Debug, Clone, Default, Serialize)]
pub struct SuggestionContext {
    /// Current working directory
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Active file supplied by the caller for file-pattern matching
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_file: Option<String>,
    /// Current git branch
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Recent files touched
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_files: Vec<String>,
    /// Context fingerprint
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<u64>,
}

/// A suggested skill that was auto-loaded via `--load`
#[derive(Debug, Clone, Serialize)]
pub struct LoadedSuggestionSkill {
    pub kind: SuggestionKind,
    /// Skill ID
    pub skill_id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub source_skill_ids: Vec<String>,
    /// Task kits attribute feedback to the sources whose content was delivered.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_receipts: Vec<crate::cli::commands::load::MetaSourceUsageReceipt>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub source_rule_exposures:
        std::collections::BTreeMap<String, Vec<crate::suggestions::rules::RuleExposure>>,
    /// Skill name
    pub name: String,
    /// Estimated token count of disclosed content
    pub token_count: usize,
    /// Prerequisite IDs satisfied, including content already emitted for another root.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependencies_loaded: Vec<String>,
    /// Durable receipt for feedback on this exact automatic load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_id: Option<String>,
    /// Named agent session, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Complete rule identities delivered with this load receipt.
    pub rule_exposures: Vec<crate::suggestions::rules::RuleExposure>,
    /// Disclosed skill content
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// Formatted suggestion output
#[derive(Debug, Clone)]
pub struct SuggestionOutput {
    /// Main suggestions (exploitation)
    pub suggestions: Vec<SuggestionItem>,
    /// Discovery suggestions (exploration)
    pub discovery_suggestions: Vec<SuggestionItem>,
    /// Context information
    pub context: SuggestionContext,
    /// Skills auto-loaded via `--load`
    pub loaded_skills: Vec<LoadedSuggestionSkill>,
    /// Read-only complementary content assignments for an agent team.
    pub swarm_plan: Option<SwarmPlan>,
}

/// Serializable suggestion for JSON output
#[derive(Debug, Clone, Serialize)]
struct SuggestionJson {
    kind: SuggestionKind,
    skill_id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    source_skill_ids: Vec<String>,
    name: String,
    description: String,
    confidence: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    is_discovery: bool,
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    breakdown: Option<ScorePercentageBreakdown>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requirements: Option<SkillRequirementReport>,
    #[serde(flatten)]
    pack: Option<SuggestionPack>,
}

/// Serializable suggestion response for JSON output
#[derive(Debug, Clone, Serialize)]
struct SuggestionResponseJson {
    status: String,
    context: SuggestionContext,
    suggestions: Vec<SuggestionJson>,
    discovery_suggestions: Vec<SuggestionJson>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    loaded_skills: Vec<LoadedSuggestionSkill>,
    #[serde(skip_serializing_if = "Option::is_none")]
    swarm_plan: Option<SwarmPlan>,
}

impl SuggestionOutput {
    /// Create a new empty suggestion output
    pub fn new() -> Self {
        Self {
            suggestions: Vec::new(),
            discovery_suggestions: Vec::new(),
            context: SuggestionContext::default(),
            loaded_skills: Vec::new(),
            swarm_plan: None,
        }
    }

    /// Add a suggestion
    pub fn add_suggestion(&mut self, item: SuggestionItem) {
        if item.is_discovery {
            self.discovery_suggestions.push(item);
        } else {
            self.suggestions.push(item);
        }
    }

    /// Set context information
    #[must_use]
    pub fn with_context(mut self, context: SuggestionContext) -> Self {
        self.context = context;
        self
    }

    /// Set context fingerprint
    #[must_use]
    pub fn with_fingerprint(mut self, fingerprint: u64) -> Self {
        self.context.fingerprint = Some(fingerprint);
        self
    }

    /// Attach auto-loaded skills
    #[must_use]
    pub fn with_loaded_skills(mut self, loaded_skills: Vec<LoadedSuggestionSkill>) -> Self {
        self.loaded_skills = loaded_skills;
        self
    }

    fn to_suggestion_json(item: &SuggestionItem) -> SuggestionJson {
        SuggestionJson {
            kind: item.kind,
            skill_id: item.skill_id.clone(),
            source_skill_ids: item.source_skill_ids.clone(),
            name: item.name.clone(),
            description: item.description.clone(),
            confidence: item.confidence,
            reason: item.reason.clone(),
            is_discovery: item.is_discovery,
            tags: item.tags.clone(),
            breakdown: item.breakdown.clone(),
            requirements: item.requirements.clone(),
            pack: item.pack.clone(),
        }
    }

    fn to_json_response(&self) -> SuggestionResponseJson {
        SuggestionResponseJson {
            status: "ok".to_string(),
            context: self.context.clone(),
            suggestions: self
                .suggestions
                .iter()
                .map(Self::to_suggestion_json)
                .collect(),
            discovery_suggestions: self
                .discovery_suggestions
                .iter()
                .map(Self::to_suggestion_json)
                .collect(),
            loaded_skills: self.loaded_skills.clone(),
            swarm_plan: self.swarm_plan.clone(),
        }
    }

    fn format_human(&self) -> String {
        let mut out = String::new();

        if self.suggestions.is_empty()
            && self.discovery_suggestions.is_empty()
            && self.swarm_plan.is_none()
        {
            out.push_str(&format!(
                "{} No suggestions available for current context.\n\n",
                style("!").yellow()
            ));
            out.push_str("Try:\n");
            out.push_str("  - Working in a project directory with recognizable files\n");
            out.push_str("  - Using --discover to explore novel skills\n");
            return out;
        }

        // Main suggestions
        if !self.suggestions.is_empty() {
            out.push_str(&format!("{}\n\n", style("Suggested skills:").bold()));

            for (i, suggestion) in self.suggestions.iter().enumerate() {
                out.push_str(&format!(
                    "{}. {} ",
                    style(i + 1).dim(),
                    style(&suggestion.name).green().bold()
                ));

                // Confidence
                let conf_pct = suggestion.confidence * 100.0;
                let conf_str = format!("({:.0}%)", conf_pct);
                let conf_styled = if conf_pct >= 80.0 {
                    style(conf_str).green()
                } else if conf_pct >= 50.0 {
                    style(conf_str).yellow()
                } else {
                    style(conf_str).dim()
                };
                out.push_str(&format!("{}\n", conf_styled));

                if suggestion.kind == SuggestionKind::MetaSkill {
                    out.push_str(&format!(
                        "   Task kit {} · {} sources\n",
                        suggestion.skill_id,
                        suggestion.source_skill_ids.len()
                    ));
                }
                out.push_str(&format!(
                    "   Load: ms load '{}' --kind {}\n",
                    suggestion.skill_id.replace('\'', "'\\''"),
                    if suggestion.kind == SuggestionKind::MetaSkill {
                        "meta-skill"
                    } else {
                        "skill"
                    }
                ));

                // Description
                if let Some(pack) = &suggestion.pack {
                    out.push_str(&format!("   {pack}\n"));
                }

                if !suggestion.description.is_empty() {
                    out.push_str(&format!("   {}\n", suggestion.description));
                }

                // Reason
                if let Some(ref reason) = suggestion.reason {
                    out.push_str(&format!("   {}\n", style(reason).dim()));
                }

                // Percentage breakdown (when --explain is used)
                if let Some(ref breakdown) = suggestion.breakdown {
                    if breakdown.has_breakdown() {
                        if let Some(pct) = breakdown.query_pct {
                            out.push_str(&format!(
                                "   {} Task query match\n",
                                style(format!("[{pct:.0}%]")).cyan()
                            ));
                        }
                        // Format: "  - [80%] Context match"
                        if breakdown.context_pct > 0.0 {
                            out.push_str(&format!(
                                "   {} Context/project match\n",
                                style(format!("[{:.0}%]", breakdown.context_pct)).cyan()
                            ));
                        }
                        if breakdown.history_pct > 0.0 {
                            out.push_str(&format!(
                                "   {} Historical usage patterns\n",
                                style(format!("[{:.0}%]", breakdown.history_pct)).cyan()
                            ));
                        }
                        if breakdown.exploration_pct > 0.0 {
                            out.push_str(&format!(
                                "   {} Exploration bonus\n",
                                style(format!("[{:.0}%]", breakdown.exploration_pct)).cyan()
                            ));
                        }
                        if breakdown.favorites_pct > 0.0 {
                            out.push_str(&format!(
                                "   {} Favorites boost\n",
                                style(format!("[{:.0}%]", breakdown.favorites_pct)).magenta()
                            ));
                        }
                    }
                }

                // Tags
                if !suggestion.tags.is_empty() {
                    let tags_str = suggestion
                        .tags
                        .iter()
                        .map(|t| format!("#{t}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    out.push_str(&format!("   {}\n", style(tags_str).dim()));
                }

                out.push('\n');
            }
        }

        // Discovery suggestions
        if !self.discovery_suggestions.is_empty() {
            out.push_str(&format!(
                "{}\n\n",
                style("Discover something new:").cyan().bold()
            ));

            for (i, suggestion) in self.discovery_suggestions.iter().enumerate() {
                out.push_str(&format!(
                    "{}. {} {}\n",
                    style(i + 1).dim(),
                    style(&suggestion.name).cyan(),
                    style("[explore]").dim()
                ));

                if let Some(pack) = &suggestion.pack {
                    out.push_str(&format!("   {pack}\n"));
                }

                if !suggestion.description.is_empty() {
                    out.push_str(&format!("   {}\n", suggestion.description));
                }

                out.push('\n');
            }
        }

        if !self.loaded_skills.is_empty() {
            out.push_str(&format!(
                "{}\n\n",
                style("Auto-loaded skills:").green().bold()
            ));
            for loaded in &self.loaded_skills {
                out.push_str(&format!(
                    "# {} ({} tokens)\n",
                    style(&loaded.name).bold(),
                    loaded.token_count
                ));
                if let Some(ref content) = loaded.content {
                    out.push_str(content);
                    if !content.ends_with('\n') {
                        out.push('\n');
                    }
                }
                out.push('\n');
            }
        }

        if let Some(plan) = &self.swarm_plan {
            out.push_str(&format!(
                "Swarm plan: {} agents, {} tokens per agent, {}\n{} total tokens; {} unique slices; {} repeated slices\n\n",
                plan.agent_count, plan.budget_per_agent, plan.objective.name(),
                plan.total_tokens, plan.unique_slice_count, plan.duplicated_slice_count,
            ));
            for agent in &plan.agents {
                out.push_str(&format!(
                    "Agent {} — {} ({} tokens)\n{}\n\n",
                    agent.agent_id,
                    agent.role.name(),
                    agent.token_estimate,
                    agent.rationale,
                ));
                out.push_str(&agent.content);
                out.push('\n');
            }
            for omission in &plan.uncovered {
                out.push_str(&format!(
                    "Uncovered {}{}: {}\n",
                    omission.skill_id,
                    omission
                        .slice_id
                        .as_ref()
                        .map_or_else(String::new, |id| format!(":{id}")),
                    omission.reason,
                ));
            }
            for warning in &plan.warnings {
                out.push_str(&format!("Warning: {warning}\n"));
            }
        }

        out
    }

    /// Receipt and provenance fields without a second copy of the instruction body.
    fn loaded_metadata(loaded: &LoadedSuggestionSkill) -> serde_json::Value {
        let mut metadata = serde_json::json!(loaded);
        if let Some(fields) = metadata.as_object_mut() {
            fields.remove("content");
        }
        metadata
    }

    /// Recommendations use `SCORE<TAB>SKILL_NAME`; explicit loads deliver their
    /// Markdown and source receipts, just as an explicit swarm plan delivers content.
    fn format_plain(&self) -> String {
        if let Some(plan) = &self.swarm_plan {
            return plan
                .agents
                .iter()
                .map(|agent| {
                    format!(
                        "# Agent {} ({}, {} tokens)\n\n{}",
                        agent.agent_id,
                        agent.role.name(),
                        agent.token_estimate,
                        agent.content
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        let mut lines = Vec::new();

        for s in &self.suggestions {
            lines.push(format!("{:.2}\t{}", s.confidence, s.name));
        }
        for s in &self.discovery_suggestions {
            lines.push(format!("{:.2}\t{}", s.confidence, s.name));
        }

        let mut output = lines.join("\n");
        for loaded in &self.loaded_skills {
            if !output.is_empty() {
                output.push_str("\n\n");
            }
            output.push_str(&format!(
                "# {} ({}, {} tokens)\nLoad metadata: {}\n\n{}",
                loaded.name,
                loaded.kind.as_str(),
                loaded.token_count,
                Self::loaded_metadata(loaded),
                loaded.content.as_deref().unwrap_or(""),
            ));
        }
        output
    }

    fn format_tsv(&self) -> String {
        if let Some(plan) = &self.swarm_plan {
            let mut output = String::from("agent_id\trole\ttoken_estimate\tslice_ids\tcontent\n");
            for agent in &plan.agents {
                output.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\n",
                    agent.agent_id,
                    agent.role.name(),
                    agent.token_estimate,
                    serde_json::to_string(&agent.slice_ids).unwrap_or_default(),
                    serde_json::to_string(&agent.content).unwrap_or_default(),
                ));
            }
            return output;
        }
        if !self.loaded_skills.is_empty() {
            // Keep every record on one physical line, including arbitrary tabs,
            // CRLFs and quotation marks in names, instructions and provenance.
            // The loaded record retains the complete JSON load payload split
            // into its content and metadata, with no fabricated kit receipt.
            let mut output =
                String::from("record_type\tkind\tskill_id_json\tcontent_json\tmetadata_json\n");
            for suggestion in self
                .suggestions
                .iter()
                .chain(self.discovery_suggestions.iter())
            {
                output.push_str(&format!(
                    "suggestion\t{}\t{}\tnull\t{}\n",
                    suggestion.kind.as_str(),
                    serde_json::json!(suggestion.skill_id),
                    serde_json::json!(Self::to_suggestion_json(suggestion)),
                ));
            }
            for loaded in &self.loaded_skills {
                output.push_str(&format!(
                    "loaded_skill\t{}\t{}\t{}\t{}\n",
                    loaded.kind.as_str(),
                    serde_json::json!(loaded.skill_id),
                    serde_json::json!(loaded.content),
                    Self::loaded_metadata(loaded),
                ));
            }
            return output;
        }
        let mut out = String::from("skill_id\tname\tconfidence\tis_discovery\treason\tkind\n");

        for s in &self.suggestions {
            let reason = s.reason.as_deref().unwrap_or("");
            out.push_str(&format!(
                "{}\t{}\t{:.4}\tfalse\t{}\t{}\n",
                s.skill_id,
                s.name,
                s.confidence,
                reason,
                s.kind.as_str()
            ));
        }
        for s in &self.discovery_suggestions {
            let reason = s.reason.as_deref().unwrap_or("");
            out.push_str(&format!(
                "{}\t{}\t{:.4}\ttrue\t{}\t{}\n",
                s.skill_id,
                s.name,
                s.confidence,
                reason,
                s.kind.as_str()
            ));
        }

        out
    }

    fn format_jsonl(&self) -> String {
        let mut all: Vec<_> = self
            .suggestions
            .iter()
            .chain(self.discovery_suggestions.iter())
            .filter_map(|s| serde_json::to_string(&Self::to_suggestion_json(s)).ok())
            .collect();

        for loaded in &self.loaded_skills {
            all.push(
                serde_json::json!({"type": "loaded_skill", "loaded_skill": loaded}).to_string(),
            );
        }
        if let Some(plan) = &self.swarm_plan {
            all.push(serde_json::json!({"type": "swarm_plan", "swarm_plan": plan}).to_string());
        }

        all.join("\n")
    }
}

impl Default for SuggestionOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl Formattable for SuggestionOutput {
    fn format(&self, fmt: OutputFormat) -> String {
        match fmt {
            OutputFormat::Human => self.format_human(),
            OutputFormat::Json => {
                serde_json::to_string_pretty(&self.to_json_response()).unwrap_or_default()
            }
            OutputFormat::Jsonl => self.format_jsonl(),
            OutputFormat::Plain => self.format_plain(),
            OutputFormat::Tsv => self.format_tsv(),
            OutputFormat::Toon => {
                let json_response = self.to_json_response();
                let json = serde_json::to_value(&json_response).unwrap_or_default();
                toon_rust::encode(json, None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_suggestion() -> SuggestionItem {
        SuggestionItem {
            kind: SuggestionKind::Skill,
            skill_id: "git-commit".to_string(),
            source_skill_ids: Vec::new(),
            name: "Git Commit".to_string(),
            description: "Best practices for git commits".to_string(),
            confidence: 0.85,
            reason: Some("Recent git activity detected".to_string()),
            is_discovery: false,
            tags: vec!["git".to_string(), "vcs".to_string()],
            breakdown: None,
            requirements: None,
            pack: None,
        }
    }

    #[test]
    fn suggestion_output_empty_human() {
        let output = SuggestionOutput::new();
        let formatted = output.format(OutputFormat::Human);

        assert!(formatted.contains("No suggestions"));
    }

    #[test]
    fn suggestion_output_json_valid() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(test_suggestion());

        let formatted = output.format(OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&formatted).unwrap();

        assert_eq!(parsed["status"], "ok");
        assert!(parsed["suggestions"].is_array());
        assert_eq!(parsed["suggestions"][0]["skill_id"], "git-commit");
    }

    #[test]
    fn suggestion_output_plain_score_name() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(test_suggestion());

        let formatted = output.format(OutputFormat::Plain);

        // bd-olwb spec: SCORE<TAB>SKILL_NAME
        assert!(formatted.contains("0.85"));
        assert!(formatted.contains("Git Commit"));
        assert!(formatted.contains('\t'));

        // Verify format: "0.85\tGit Commit"
        let parts: Vec<&str> = formatted.trim().split('\t').collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], "0.85");
        assert_eq!(parts[1], "Git Commit");
    }

    #[test]
    fn suggestion_output_tsv_has_header() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(test_suggestion());

        let formatted = output.format(OutputFormat::Tsv);
        let lines: Vec<&str> = formatted.lines().collect();

        assert!(lines[0].contains("skill_id\t"));
        assert!(lines[1].contains("git-commit"));
    }

    #[test]
    fn suggestion_output_jsonl_one_per_line() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(test_suggestion());

        let mut discovery = test_suggestion();
        discovery.skill_id = "rust-basics".to_string();
        discovery.is_discovery = true;
        output.add_suggestion(discovery);

        let formatted = output.format(OutputFormat::Jsonl);
        let lines: Vec<&str> = formatted.lines().collect();

        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn suggestion_output_with_context() {
        let mut output = SuggestionOutput::new();
        output.add_suggestion(test_suggestion());

        let context = SuggestionContext {
            cwd: Some("/home/user/project".to_string()),
            active_file: None,
            git_branch: Some("main".to_string()),
            recent_files: vec!["src/main.rs".to_string()],
            fingerprint: Some(12345),
        };

        let output = output.with_context(context);
        let formatted = output.format(OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&formatted).unwrap();

        assert_eq!(parsed["context"]["cwd"], "/home/user/project");
        assert_eq!(parsed["context"]["git_branch"], "main");
        assert_eq!(parsed["context"]["fingerprint"], 12345);
    }
}
