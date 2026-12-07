//! Read-only verification of live CASS source locations. Cached excerpts may
//! have been redacted or synthesized, so their hash is not a transcript hash.

use std::collections::{BTreeMap, HashSet};

use serde::Serialize;

use crate::app::AppContext;
use crate::cass::CassClient;
use crate::cass::client::{EvidencePath, direct_evidence_path};
use crate::cli::output::OutputFormat;
use crate::core::resolution::resolve_skill_reference;
use crate::core::{EvidenceRef, SkillEvidenceIndex};
use crate::error::{MsError, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CitationStatus {
    Reachable,
    MissingSessionId,
    SessionNotFound,
    AmbiguousSession,
    IndexUnavailable,
    SourceUnavailable,
    InvalidRange,
    EmptyRange,
}

impl CitationStatus {
    fn description(self) -> &'static str {
        match self {
            Self::Reachable => "source messages are reachable",
            Self::MissingSessionId => "citation has no session ID",
            Self::SessionNotFound => "session ID was not found in the CASS index",
            Self::AmbiguousSession => "session ID matches several CASS paths",
            Self::IndexUnavailable => "could not complete the CASS index search",
            Self::SourceUnavailable => "could not export the source session",
            Self::InvalidRange => "message range is inverted or outside the session",
            Self::EmptyRange => "source messages contain no text or tool records",
        }
    }
}

#[derive(Serialize)]
struct CitationCheck {
    rule_id: String,
    session_id: String,
    message_range: (u32, u32),
    status: CitationStatus,
}

fn check_sources(index: &SkillEvidenceIndex, client: &CassClient) -> Vec<CitationCheck> {
    let mut checks = Vec::new();
    let mut groups = BTreeMap::<&str, Vec<usize>>::new();
    for (rule, references) in &index.rules {
        for reference in references {
            let status = if reference.session_id.trim().is_empty() {
                CitationStatus::MissingSessionId
            } else if reference.message_range.0 > reference.message_range.1 {
                CitationStatus::InvalidRange
            } else {
                groups
                    .entry(&reference.session_id)
                    .or_default()
                    .push(checks.len());
                CitationStatus::SourceUnavailable
            };
            checks.push(CitationCheck {
                rule_id: rule.clone(),
                session_id: reference.session_id.clone(),
                message_range: reference.message_range,
                status,
            });
        }
    }
    let ids: HashSet<_> = groups
        .keys()
        .copied()
        .filter(|id| !direct_evidence_path(id))
        .collect();
    let resolved = client.find_evidence_paths(&ids);
    let mut paths = BTreeMap::<&str, Vec<usize>>::new();
    for (id, rows) in groups {
        let source = if ids.contains(id) {
            match &resolved {
                Ok(matches) => match matches.get(id) {
                    Some(EvidencePath::Found(path)) => Ok(path.as_str()),
                    Some(EvidencePath::Ambiguous) => Err(CitationStatus::AmbiguousSession),
                    None => Err(CitationStatus::SessionNotFound),
                },
                Err(_) => Err(CitationStatus::IndexUnavailable),
            }
        } else {
            Ok(id)
        };
        match source {
            Ok(path) => paths.entry(path).or_default().extend(rows),
            Err(status) => {
                for row in rows {
                    checks[row].status = status;
                }
            }
        }
    }

    // An ID and an exact path can cite the same export. Keep at most one
    // transcript in memory and share its normalized positions among all rules.
    for (path, rows) in paths {
        if let Ok(session) = client.get_session(path) {
            for row in rows {
                let check = &mut checks[row];
                let (start, end) = check.message_range;
                check.status = match session.messages.get(start as usize..=end as usize) {
                    None => CitationStatus::InvalidRange,
                    Some(messages)
                        if messages.iter().any(|msg| {
                            !msg.content.trim().is_empty()
                                || !msg.tool_calls.is_empty()
                                || !msg.tool_results.is_empty()
                        }) =>
                    {
                        CitationStatus::Reachable
                    }
                    Some(_) => CitationStatus::EmptyRange,
                };
            }
        }
    }
    checks
}

#[derive(Serialize)]
pub(crate) struct EvidenceAudit {
    status: &'static str,
    skill_id: String,
    rule_id: Option<String>,
    warnings: Vec<String>,
    checked: usize,
    reachable: usize,
    failed: usize,
    citations: Vec<CitationCheck>,
}

impl EvidenceAudit {
    pub(crate) fn passed(&self) -> bool {
        self.status == "ok"
    }
}

pub(crate) fn audit(ctx: &AppContext, skill: &str, rule: Option<&str>) -> Result<EvidenceAudit> {
    if skill.trim().is_empty() || rule.is_some_and(|id| id.trim().is_empty()) {
        return Err(MsError::ValidationFailed(
            "skill and supplied rule_id must not be empty".into(),
        ));
    }

    let resolved = resolve_skill_reference(&ctx.db, skill)?
        .ok_or_else(|| MsError::SkillNotFound(skill.to_owned()))?;
    let skill_id = resolved.skill.id;
    let index = match rule {
        Some(rule) => {
            let references: Vec<EvidenceRef> = ctx.db.get_rule_evidence(&skill_id, rule)?;
            SkillEvidenceIndex {
                rules: BTreeMap::from([(rule.to_owned(), references)]),
                ..SkillEvidenceIndex::default()
            }
        }
        None => ctx.db.get_evidence(&skill_id)?,
    };
    let checks = check_sources(&index, &CassClient::from_context(ctx));
    let reachable = checks
        .iter()
        .filter(|check| check.status == CitationStatus::Reachable)
        .count();
    let status = if checks.is_empty() {
        "no_evidence"
    } else if reachable == checks.len() {
        "ok"
    } else {
        "failed"
    };
    Ok(EvidenceAudit {
        status,
        skill_id,
        rule_id: rule.map(str::to_owned),
        warnings: resolved.warnings,
        checked: checks.len(),
        reachable,
        failed: checks.len() - reachable,
        citations: checks,
    })
}

pub(super) fn run(ctx: &AppContext, skill: &str, rule: Option<&str>) -> Result<()> {
    let report = audit(ctx, skill, rule)?;
    if ctx.output_format == OutputFormat::Human {
        for warning in &report.warnings {
            eprintln!("Warning: {warning}");
        }
        if report.citations.is_empty() {
            println!(
                "No CASS citations recorded for this selection in {}.",
                report.skill_id
            );
        } else {
            println!(
                "{}: {}/{} live CASS citations reachable",
                report.skill_id, report.reachable, report.checked
            );
            for check in &report.citations {
                println!(
                    "  {}  {}  messages {}–{}  {}",
                    check.rule_id,
                    check.session_id,
                    check.message_range.0,
                    check.message_range.1,
                    check.status.description()
                );
            }
        }
    } else {
        crate::cli::output::emit_json(&report)?;
    }
    if report.passed() {
        Ok(())
    } else {
        Err(MsError::ReportedValidationFailed(format!(
            "CASS citation verification for {}: {}",
            report.skill_id, report.status
        )))
    }
}
