//! Environment and skill requirement checks

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::core::skill::{
    SkillMetadata, SkillSpec, ToolVersionProbe, is_plain_tool_name, probe_tool_version,
    resolve_tool,
};
use crate::core::slicing::extract_block_directives;
use crate::error::Result;

/// Result of a single requirement check
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequirementCheck {
    pub name: String,
    pub category: String,
    pub required: bool,
    pub satisfied: bool,
    pub message: Option<String>,
}

/// Report of all requirement checks for a specific skill
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRequirementReport {
    pub skill_id: String,
    pub skill_name: String,
    pub satisfied: bool,
    pub checks: Vec<RequirementCheck>,
}

impl SkillRequirementReport {
    /// Explain only unmet hard requirements; context hints are not prerequisites.
    pub fn summary(&self) -> String {
        self.checks
            .iter()
            .filter(|check| check.required && !check.satisfied)
            .map(|check| check.message.clone().unwrap_or_else(|| check.name.clone()))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Check metadata without executing programs named by a skill or probing the network.
/// Tool presence results are shared across all candidates in a recommendation request.
#[derive(Default)]
pub(crate) struct MetadataRequirementChecker {
    tools: HashMap<String, (bool, String)>,
}

impl MetadataRequirementChecker {
    pub(crate) fn check(
        &mut self,
        metadata: &SkillMetadata,
        available: &HashSet<String>,
    ) -> SkillRequirementReport {
        self.check_with_known(metadata, available, available)
    }

    fn check_with_known(
        &mut self,
        metadata: &SkillMetadata,
        available: &HashSet<String>,
        known: &HashSet<String>,
    ) -> SkillRequirementReport {
        let checks = metadata_requirement_checks(metadata, available, known, |name| {
            self.tools
                .entry(name.to_string())
                .or_insert_with(|| check_binary_presence(name))
                .clone()
        });
        requirement_report(metadata, checks)
    }
}

/// Environment declarations do not name skill dependency edges.
pub(crate) fn is_environment_requirement(requirement: &str) -> bool {
    ["bin:", "tool:", "env:", "network:"]
        .iter()
        .any(|prefix| requirement.trim().starts_with(prefix))
}

/// Assess the complete catalog, withdrawing unusable providers until stable.
/// This prevents a skill with a missing tool (or a hidden/deprecated provider)
/// from making a downstream capability appear available for automatic loading.
pub(crate) fn check_catalog_requirements(
    skills: &[SkillMetadata],
    excluded: &HashSet<String>,
    known_names: &HashSet<String>,
) -> HashMap<String, SkillRequirementReport> {
    let names_for = |allowed: &HashSet<&str>| -> HashSet<String> {
        skills
            .iter()
            .filter(|skill| allowed.contains(skill.id.as_str()))
            .flat_map(|skill| {
                std::iter::once(skill.id.clone()).chain(skill.provides.iter().cloned())
            })
            .collect()
    };
    let all_ids: HashSet<_> = skills.iter().map(|skill| skill.id.as_str()).collect();
    // Keep names from raw records even if resolution replaces their metadata or
    // fails. An unavailable catalog name must never become a binary fallback.
    let mut known = known_names.clone();
    known.extend(names_for(&all_ids));
    let mut usable: HashSet<_> = all_ids
        .into_iter()
        .filter(|id| !excluded.contains(*id))
        .collect();
    let mut checker = MetadataRequirementChecker::default();

    loop {
        let available = names_for(&usable);
        let unusable: Vec<_> = skills
            .iter()
            .filter(|skill| usable.contains(skill.id.as_str()))
            .filter(|skill| {
                !checker
                    .check_with_known(skill, &available, &known)
                    .satisfied
            })
            .map(|skill| skill.id.as_str())
            .collect();
        if unusable.is_empty() {
            return skills
                .iter()
                .filter(|skill| !excluded.contains(&skill.id))
                .map(|skill| {
                    (
                        skill.id.clone(),
                        checker.check_with_known(skill, &available, &known),
                    )
                })
                .collect();
        }
        for id in unusable {
            usable.remove(id);
        }
    }
}

fn requirement_report(
    metadata: &SkillMetadata,
    checks: Vec<RequirementCheck>,
) -> SkillRequirementReport {
    SkillRequirementReport {
        skill_id: metadata.id.clone(),
        skill_name: metadata.name.clone(),
        satisfied: checks
            .iter()
            .filter(|check| check.required)
            .all(|check| check.satisfied),
        checks,
    }
}

fn metadata_requirement_checks(
    metadata: &SkillMetadata,
    available: &HashSet<String>,
    known: &HashSet<String>,
    mut check_tool: impl FnMut(&str) -> (bool, String),
) -> Vec<RequirementCheck> {
    let mut checks = Vec::new();
    for requirement in &metadata.requires {
        let requirement = requirement.trim();
        if requirement.is_empty() {
            continue;
        }
        let (name, category, satisfied, message) = if let Some(tool) = requirement
            .strip_prefix("bin:")
            .or_else(|| requirement.strip_prefix("tool:"))
        {
            let tool = tool.trim();
            let (satisfied, message) = check_tool(tool);
            (format!("tool:{tool}"), "tool", satisfied, message)
        } else if let Some(var) = requirement.strip_prefix("env:") {
            let var = var.trim();
            let satisfied = std::env::var_os(var).is_some_and(|value| !value.is_empty());
            (
                format!("env:{var}"),
                "env",
                satisfied,
                format!(
                    "Environment variable {var} is {}set",
                    if satisfied { "" } else { "not " }
                ),
            )
        } else if let Some(network) = requirement.strip_prefix("network:") {
            // The caller has no measured network state. Unknown availability
            // must not be mistaken for a missing skill/capability or for offline.
            let recognized = matches!(network.trim(), "required" | "prefer_offline" | "offline_ok");
            (
                requirement.to_string(),
                "network",
                recognized,
                if recognized {
                    "Network availability is unknown (not probed)".to_string()
                } else {
                    format!("Unknown network requirement '{requirement}'")
                },
            )
        } else if available.contains(requirement) {
            (
                requirement.to_string(),
                "skill_or_capability",
                true,
                format!("Skill or capability '{requirement}' is available"),
            )
        } else {
            let (tool_present, tool_message) = if known.contains(requirement) {
                (false, String::new())
            } else {
                check_tool(requirement)
            };
            (
                requirement.to_string(),
                if tool_present {
                    "tool"
                } else {
                    "skill_or_capability"
                },
                tool_present,
                if tool_present {
                    tool_message
                } else {
                    format!("Required skill, capability, or binary '{requirement}' is unavailable")
                },
            )
        };
        checks.push(RequirementCheck {
            name,
            category: category.to_string(),
            required: true,
            satisfied,
            message: Some(message),
        });
    }
    if !metadata.platforms.is_empty() {
        let current = std::env::consts::OS;
        checks.push(RequirementCheck {
            name: format!("platform:{}", metadata.platforms.join(",")),
            category: "platform".to_string(),
            required: true,
            satisfied: metadata
                .platforms
                .iter()
                .any(|platform| platform_matches(platform, current)),
            message: Some(format!(
                "Required platform [{}]; current OS is '{current}'",
                metadata.platforms.join(", ")
            )),
        });
    }
    checks
}

fn platform_matches(required: &str, current: &str) -> bool {
    let required = required.trim().to_ascii_lowercase();
    match required.as_str() {
        "any" | "*" => true,
        "darwin" | "macos" => current == "macos",
        "win32" | "windows" => current == "windows",
        _ => required == current,
    }
}

fn check_binary_presence(bin: &str) -> (bool, String) {
    if !is_plain_tool_name(bin) {
        return (false, format!("'{bin}' is not a plain tool name"));
    }
    match resolve_tool(bin) {
        Some(path) => (true, format!("Found at {}", path.display())),
        None => (false, format!("'{bin}' not found on PATH")),
    }
}

/// Check if core system tool requirements are met
pub fn check_requirements() -> Result<Vec<RequirementCheck>> {
    let tools = [
        ("Git Version Control", "git", true),
        ("CASS (Context Aware Semantic Search)", "cass", false),
        ("Beads Issue Tracker", "bd", false),
        ("Ripgrep", "rg", false),
        ("Tar Archiver", "tar", true),
    ];

    let mut results = Vec::with_capacity(tools.len());
    for (name, bin, required) in tools {
        let (satisfied, message) = check_binary(bin);
        results.push(RequirementCheck {
            name: name.to_string(),
            category: "system_tool".to_string(),
            required,
            satisfied,
            message: Some(message),
        });
    }
    Ok(results)
}

/// Check requirements declared by a specific `SkillSpec` against available skills/capabilities
/// and the current runtime environment.
#[must_use]
pub fn check_skill_requirements(
    spec: &SkillSpec,
    available_skills_and_capabilities: &HashSet<String>,
) -> SkillRequirementReport {
    let working_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    check_skill_requirements_in_dir(spec, available_skills_and_capabilities, &working_dir)
}

/// Evaluate optional block conditions in the caller's project without changing
/// the process working directory, including in a long-lived MCP server.
#[must_use]
pub fn check_skill_requirements_in_dir(
    spec: &SkillSpec,
    available_skills_and_capabilities: &HashSet<String>,
    working_dir: &std::path::Path,
) -> SkillRequirementReport {
    let mut checks = metadata_requirement_checks(
        &spec.metadata,
        available_skills_and_capabilities,
        available_skills_and_capabilities,
        check_binary,
    );

    // 2. Check parent skill if `extends` is set
    if let Some(parent) = &spec.extends {
        let satisfied = available_skills_and_capabilities.contains(parent);
        checks.push(RequirementCheck {
            name: format!("extends:{parent}"),
            category: "inheritance".to_string(),
            required: true,
            satisfied,
            message: Some(if satisfied {
                format!("Parent skill '{parent}' is indexed")
            } else {
                format!("Parent skill '{parent}' is missing from index")
            }),
        });
    }

    // 3. Check included skills if `includes` is non-empty
    for include in &spec.includes {
        let satisfied = available_skills_and_capabilities.contains(&include.skill);
        checks.push(RequirementCheck {
            name: format!("includes:{}", include.skill),
            category: "composition".to_string(),
            required: true,
            satisfied,
            message: Some(if satisfied {
                format!("Included skill '{}' is indexed", include.skill)
            } else {
                format!("Included skill '{}' is missing from index", include.skill)
            }),
        });
    }

    // 4. Check context tools and build typed SkillRequirements / SkillTrigger descriptors
    let network_req = if spec
        .metadata
        .requires
        .iter()
        .any(|r| r == "network:required")
    {
        crate::core::skill::NetworkRequirement::Required
    } else if spec
        .metadata
        .requires
        .iter()
        .any(|r| r == "network:prefer_offline")
    {
        crate::core::skill::NetworkRequirement::PreferOffline
    } else {
        crate::core::skill::NetworkRequirement::OfflineOk
    };
    let mut typed_reqs = crate::core::skill::SkillRequirements {
        platforms: Vec::new(),
        tools: Vec::new(),
        env: Vec::new(),
        network: network_req,
    };
    for tool in &spec.metadata.context.tools {
        typed_reqs.tools.push(crate::core::skill::ToolRequirement {
            name: tool.clone(),
            min_version: None,
            required: false,
        });
    }
    for req_tool in &typed_reqs.tools {
        let (satisfied, msg) = check_binary(&req_tool.name);
        checks.push(RequirementCheck {
            name: format!("context_tool:{}", req_tool.name),
            category: "context_tool".to_string(),
            required: req_tool.required,
            satisfied,
            message: Some(msg),
        });
    }

    let _triggers: Vec<crate::core::skill::SkillTrigger> = spec
        .metadata
        .context
        .file_patterns
        .iter()
        .map(|pat| crate::core::skill::SkillTrigger {
            trigger_type: "file_pattern".to_string(),
            pattern: pat.clone(),
            boost: 0.25,
        })
        .collect();

    // 6. Check conditional block predicates (optional context conditions)
    for section in &spec.sections {
        for block in &section.blocks {
            let (_, condition, _) = extract_block_directives(&block.content);
            if let Some(pred) = condition {
                let satisfied = pred.evaluate(working_dir);
                checks.push(RequirementCheck {
                    name: format!("condition:{}", pred.expr),
                    category: "block_condition".to_string(),
                    required: false,
                    satisfied,
                    message: Some(format!(
                        "Block '{}' condition '{}' evaluated to {satisfied}",
                        block.id, pred.expr
                    )),
                });
            }
        }
    }

    requirement_report(&spec.metadata, checks)
}

fn check_binary(bin: &str) -> (bool, String) {
    if !is_plain_tool_name(bin) {
        return (false, format!("'{bin}' is not a plain tool name"));
    }
    match resolve_tool(bin) {
        Some(path) => {
            let msg = match probe_tool_version(&path) {
                ToolVersionProbe::Output(o) if o.status.success() => {
                    let v = String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if v.is_empty() {
                        format!("Found at {}", path.display())
                    } else {
                        format!("Found at {} ({v})", path.display())
                    }
                }
                ToolVersionProbe::SafetyUnavailable => {
                    format!(
                        "Found at {} (version not checked: dcg unavailable)",
                        path.display()
                    )
                }
                ToolVersionProbe::Output(_) | ToolVersionProbe::Unavailable => {
                    format!("Found at {}", path.display())
                }
            };
            (true, msg)
        }
        None => (false, format!("'{bin}' not found on PATH")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::SkillMetadata;

    #[test]
    fn test_check_skill_requirements_evaluates_deps_and_tools() {
        let mut spec = SkillSpec::new("my-skill", "My Skill");
        spec.metadata = SkillMetadata {
            id: "my-skill".to_string(),
            name: "My Skill".to_string(),
            requires: vec!["base-skill".to_string(), "missing-skill".to_string()],
            ..Default::default()
        };
        let mut available = HashSet::new();
        available.insert("base-skill".to_string());

        let report = check_skill_requirements(&spec, &available);
        assert!(!report.satisfied);
        assert_eq!(report.checks.len(), 2);
        assert!(report.checks[0].satisfied);
        assert!(!report.checks[1].satisfied);
    }

    fn metadata(id: &str, requires: &[&str], provides: &[&str]) -> SkillMetadata {
        SkillMetadata {
            id: id.to_string(),
            name: id.to_string(),
            requires: requires.iter().map(|value| (*value).to_string()).collect(),
            provides: provides.iter().map(|value| (*value).to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn catalog_requirements_propagate_unavailable_providers_transitively() {
        let skills = vec![
            metadata("task", &["middle-capability"], &[]),
            metadata("middle", &["base-capability"], &["middle-capability"]),
            metadata(
                "base",
                &["bin:meta-skill-missing-required-tool-7b2de71a"],
                &["base-capability"],
            ),
            metadata("independent", &[], &[]),
        ];
        let reports = check_catalog_requirements(&skills, &HashSet::new(), &HashSet::new());
        assert!(!reports["base"].satisfied);
        assert!(!reports["middle"].satisfied);
        assert!(!reports["task"].satisfied);
        assert!(reports["independent"].satisfied);
        assert!(reports["task"].summary().contains("middle-capability"));
    }

    #[test]
    fn catalog_requirements_accept_an_available_alternative_provider() {
        let skills = vec![
            metadata("task", &["shared-capability"], &[]),
            metadata("excluded", &[], &["shared-capability"]),
            metadata("available", &[], &["shared-capability"]),
        ];
        let mut excluded = HashSet::from(["excluded".to_string()]);
        let reports = check_catalog_requirements(&skills, &excluded, &HashSet::new());
        assert!(reports["task"].satisfied);
        assert!(!reports.contains_key("excluded"));
        excluded.insert("available".to_string());
        let reports = check_catalog_requirements(&skills, &excluded, &HashSet::new());
        assert!(!reports["task"].satisfied);
    }

    #[test]
    fn an_excluded_skill_cannot_be_replaced_by_a_same_named_binary() {
        let skills = vec![metadata("task", &["git"], &[]), metadata("git", &[], &[])];
        let reports = check_catalog_requirements(
            &skills,
            &HashSet::from(["git".to_string()]),
            &HashSet::new(),
        );
        assert!(!reports["task"].satisfied);
        assert_eq!(reports["task"].checks[0].category, "skill_or_capability");
    }

    #[test]
    fn raw_catalog_names_cannot_become_binary_fallbacks_after_resolution() {
        let skills = vec![metadata("task", &["git"], &[])];
        let reports = check_catalog_requirements(
            &skills,
            &HashSet::new(),
            &HashSet::from(["git".to_string()]),
        );
        assert!(!reports["task"].satisfied);
        assert_eq!(reports["task"].checks[0].category, "skill_or_capability");
    }

    #[test]
    fn network_declarations_and_context_tools_do_not_create_missing_capabilities() {
        let mut skill = metadata(
            "network",
            &["network:required", "network:prefer_offline"],
            &[],
        );
        skill
            .context
            .tools
            .push("meta-skill-optional-missing-tool-7b2de71a".to_string());
        let report = MetadataRequirementChecker::default().check(&skill, &HashSet::new());
        assert!(report.satisfied);
        assert_eq!(report.checks.len(), 2);
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.category == "network")
        );
        assert!(
            report.checks[0]
                .message
                .as_deref()
                .unwrap()
                .contains("unknown")
        );
        assert!(is_environment_requirement(" tool:git "));
        assert!(is_environment_requirement("env:ACCESS_KEY"));
        assert!(!is_environment_requirement("git-workflow"));
    }

    #[test]
    fn platform_matching_normalizes_aliases_without_accepting_unknown_platforms() {
        for (required, current) in [
            ("Darwin", "macos"),
            (" macOS ", "macos"),
            ("win32", "windows"),
            ("WINDOWS", "windows"),
            ("Linux", "linux"),
            ("any", "linux"),
            ("*", "macos"),
        ] {
            assert!(
                platform_matches(required, current),
                "{required} should match {current}"
            );
        }
        assert!(!platform_matches("darwin", "linux"));
        assert!(!platform_matches("unknown", "linux"));
    }

    #[test]
    fn explicit_tool_requirements_cannot_be_satisfied_by_a_skill_named_like_the_tool() {
        let skill = metadata("task", &["bin:../planted", "tool:../planted"], &[]);
        let available =
            HashSet::from(["bin:../planted".to_string(), "tool:../planted".to_string()]);
        let report = MetadataRequirementChecker::default().check(&skill, &available);
        assert!(!report.satisfied);
        assert!(report.checks.iter().all(|check| !check.satisfied));
        assert!(report.summary().contains("not a plain tool name"));
    }
}
