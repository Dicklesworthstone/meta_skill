//! Model decisions over the exact guidance blocks proposed for publication.
//!
//! The complete draft is frozen before the first request. Reviews bind to a
//! block, its context, and its original evidence; they never become evidence.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::checkpoint::PreparedBuild;
use crate::cass::brenner::GuidedRuleReview;
use crate::cass::mining::{ExtractedPattern, PatternType, WorkflowStep};
use crate::cass::model_refinement::{
    CandidateReview, MAX_CANDIDATE_DESCRIPTION_CHARS, MAX_CONTEXT_CONDITION_CHARS,
    MAX_CONTEXT_CONDITIONS, MAX_EXAMPLE_CONTENT_CHARS, MAX_EXAMPLES, RefinementCritique,
    ReviewExample,
};
use crate::cass::{UncertaintyItem, UncertaintyReason, UncertaintyStatus};
use crate::core::{EvidenceCoverage, SkillEvidenceIndex, SkillSpec};
use crate::error::{MsError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AutoModelReview {
    /// Exact bytes assembled from the frozen CASS and CM inputs. Nothing from
    /// this draft is published until every guidance block has a decision.
    pub draft: PreparedBuild,
    pub reviews: BTreeMap<String, AutoRuleReview>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum AutoRuleReview {
    Reviewed {
        review: GuidedRuleReview,
    },
    /// Preserve guidance that cannot be fully assessed from the available
    /// source material and request budget instead of silently accepting it.
    Deferred {
        input_sha256: String,
        reason: AutoReviewDeferral,
        recorded_at: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AutoReviewDeferral {
    MissingEvidence,
    GuidanceTooLong,
    EvidenceTooLong,
    ContextTooLong,
}

impl AutoRuleReview {
    pub(super) fn accepted(&self) -> bool {
        matches!(self, Self::Reviewed { review } if !review.critique.flags_overgeneralization)
    }

    fn recorded_at(&self) -> DateTime<Utc> {
        match self {
            Self::Reviewed { review } => review.reviewed_at,
            Self::Deferred { recorded_at, .. } => *recorded_at,
        }
    }
}

pub(super) struct AutoReviewCandidate {
    pub id: String,
    pub input: CandidateReview,
    pub input_sha256: String,
    pub has_external_source: bool,
    pub pattern: ExtractedPattern,
}

impl AutoReviewCandidate {
    pub(super) fn has_reviewable_evidence(&self) -> bool {
        self.deferral_reason().is_none()
    }

    fn deferral_reason(&self) -> Option<AutoReviewDeferral> {
        if self.input.description.chars().count() > MAX_CANDIDATE_DESCRIPTION_CHARS {
            Some(AutoReviewDeferral::GuidanceTooLong)
        } else if self.input.context_conditions.len() > MAX_CONTEXT_CONDITIONS
            || self
                .input
                .context_conditions
                .iter()
                .any(|condition| condition.chars().count() > MAX_CONTEXT_CONDITION_CHARS)
        {
            Some(AutoReviewDeferral::ContextTooLong)
        } else if self.input.examples.len() > MAX_EXAMPLES
            || self
                .input
                .examples
                .iter()
                .any(|example| example.content.chars().count() > MAX_EXAMPLE_CONTENT_CHARS)
        {
            Some(AutoReviewDeferral::EvidenceTooLong)
        } else if self.input.total_instances == 0 && !self.has_external_source {
            Some(AutoReviewDeferral::MissingEvidence)
        } else {
            None
        }
    }

    pub(super) fn record(&self, critique: Option<RefinementCritique>) -> AutoRuleReview {
        match critique {
            Some(critique) => AutoRuleReview::Reviewed {
                review: GuidedRuleReview {
                    input_sha256: self.input_sha256.clone(),
                    critique,
                    source_instances: self.input.total_instances,
                    reviewed_at: Utc::now(),
                },
            },
            None => AutoRuleReview::Deferred {
                input_sha256: self.input_sha256.clone(),
                reason: self
                    .deferral_reason()
                    .expect("only unreviewable guidance is deferred without a model verdict"),
                recorded_at: Utc::now(),
            },
        }
    }

    pub(super) fn uncertainty(
        &self,
        session_id: &str,
        threshold: f32,
        decision: &AutoRuleReview,
    ) -> Option<UncertaintyItem> {
        if decision.accepted() {
            return None;
        }
        let (reason, critique) = match decision {
            AutoRuleReview::Reviewed { review } => (
                UncertaintyReason::OvergeneralizationFlagged {
                    critique_summary: review.critique.summary.clone(),
                },
                Some(review.critique.clone()),
            ),
            AutoRuleReview::Deferred {
                reason: AutoReviewDeferral::MissingEvidence,
                ..
            } => (
                UncertaintyReason::InsufficientInstances {
                    have: 0,
                    need: 1,
                    variance: (1.0 - self.pattern.confidence).clamp(0.0, 1.0),
                },
                None,
            ),
            AutoRuleReview::Deferred {
                reason: AutoReviewDeferral::GuidanceTooLong,
                ..
            } => (
                UncertaintyReason::UnclearPreconditions {
                    candidates: vec![format!(
                        "This guidance exceeds the model's {MAX_CANDIDATE_DESCRIPTION_CHARS}-character input limit. Split it into complete reviewable rules or review it explicitly before publishing."
                    )],
                },
                None,
            ),
            AutoRuleReview::Deferred {
                reason: AutoReviewDeferral::EvidenceTooLong,
                ..
            } => (
                UncertaintyReason::UnclearPreconditions {
                    candidates: vec![format!(
                        "This rule's complete source evidence exceeds the model's limit of {MAX_EXAMPLES} examples with {MAX_EXAMPLE_CONTENT_CHARS} characters each. Review the full evidence explicitly before publishing."
                    )],
                },
                None,
            ),
            AutoRuleReview::Deferred {
                reason: AutoReviewDeferral::ContextTooLong,
                ..
            } => (
                UncertaintyReason::UnclearPreconditions {
                    candidates: vec![format!(
                        "This rule's complete scope and source context exceed the model's limit of {MAX_CONTEXT_CONDITIONS} conditions with {MAX_CONTEXT_CONDITION_CHARS} characters each. Review the full context explicitly before publishing."
                    )],
                },
                None,
            ),
        };
        Some(UncertaintyItem {
            id: format!("unc-auto-{session_id}-{}", self.input_sha256),
            pattern_candidate: self.pattern.clone(),
            reason,
            confidence: self.pattern.confidence,
            threshold,
            suggested_queries: Vec::new(),
            status: if matches!(
                decision,
                AutoRuleReview::Deferred {
                    reason: AutoReviewDeferral::GuidanceTooLong
                        | AutoReviewDeferral::EvidenceTooLong
                        | AutoReviewDeferral::ContextTooLong,
                    ..
                }
            ) {
                UncertaintyStatus::NeedsHuman {
                    reason: "The complete guidance and source context do not fit the model review input; no truncated review was accepted.".into(),
                    escalated_at: decision.recorded_at(),
                }
            } else {
                UncertaintyStatus::Pending
            },
            created_at: decision.recorded_at(),
            updated_at: decision.recorded_at(),
            attempts: Vec::new(),
            critique,
            source_instance: None,
            cluster_info: None,
            assessment: None,
            publication: None,
        })
    }
}

impl AutoModelReview {
    pub(super) fn new(draft: PreparedBuild) -> Result<Self> {
        let review = Self {
            draft,
            reviews: BTreeMap::new(),
        };
        review.validate(false)?;
        Ok(review)
    }

    pub(super) fn candidates(&self) -> Result<Vec<AutoReviewCandidate>> {
        let spec: SkillSpec = serde_json::from_str(&self.draft.spec_json)?;
        crate::core::validation::validate(&spec)?;
        if self.draft.markdown != crate::core::spec_lens::compile_markdown(&spec) {
            return Err(invalid(
                "frozen model-review draft does not match its compiled skill",
            ));
        }
        let evidence: SkillEvidenceIndex = serde_json::from_str(&self.draft.evidence_json)?;
        let patterns: Vec<ExtractedPattern> = serde_json::from_str(&self.draft.patterns_json)?;
        let manifest: serde_json::Value = serde_json::from_str(&self.draft.manifest_json)?;
        let mut ids = BTreeSet::new();
        let mut candidates = Vec::new();
        for section in &spec.sections {
            for block in &section.blocks {
                if block.id.trim().is_empty()
                    || block.content.trim().is_empty()
                    || !ids.insert(block.id.as_str())
                {
                    return Err(invalid(
                        "model review requires distinct, nonempty guidance blocks",
                    ));
                }
                let references = evidence.rules.get(&block.id).cloned().unwrap_or_default();
                let external = external_source(&manifest, &block.id);
                let mut sessions = BTreeSet::new();
                let mut excerpts = BTreeSet::new();
                let mut examples = Vec::new();
                for reference in &references {
                    if reference.session_id.trim().is_empty()
                        || reference.message_range.0 > reference.message_range.1
                        || !reference.confidence.is_finite()
                        || !(0.0..=1.0).contains(&reference.confidence)
                    {
                        return Err(invalid(
                            "model-review evidence has an invalid source reference",
                        ));
                    }
                    if let Some(excerpt) = reference
                        .excerpt
                        .as_deref()
                        .filter(|text| !text.trim().is_empty())
                    {
                        if reference.snippet_hash != hex::encode(Sha256::digest(excerpt.as_bytes()))
                        {
                            return Err(invalid(
                                "model-review evidence excerpt does not match its hash",
                            ));
                        }
                        sessions.insert(reference.session_id.as_str());
                        if excerpts.insert((reference.session_id.as_str(), excerpt)) {
                            examples.push(ReviewExample {
                                content: excerpt.to_string(),
                                file_type: None,
                                is_counter_example: false,
                            });
                        }
                    }
                }
                let mut context_conditions = vec![
                    format!(
                        "Skill topic: {}",
                        manifest["query"].as_str().unwrap_or(&spec.metadata.name)
                    ),
                    format!("Guidance section: {}", section.title),
                ];
                if let Some(external) = &external {
                    context_conditions.push(format!(
                        "External CM provenance (not a CASS observation): {external}"
                    ));
                }
                let input = CandidateReview {
                    description: block.content.clone(),
                    invariants: Vec::new(),
                    context_conditions,
                    examples,
                    total_instances: sessions.len(),
                    coherence: None,
                };
                // Match the guided workflow: bind the verdict to the complete
                // rule and exact supplied context, not just its displayed text.
                let input_sha256 = hex::encode(Sha256::digest(serde_json::to_vec(&(
                    "auto-publication-rule-review-v1",
                    block,
                    &references,
                    &external,
                    &input,
                ))?));
                let pattern = patterns
                    .iter()
                    .find(|pattern| {
                        pattern.id == block.id
                            && crate::cass::Pattern::from_extracted(pattern).content
                                == block.content
                    })
                    .cloned()
                    .unwrap_or_else(|| ExtractedPattern {
                        id: block.id.clone(),
                        pattern_type: PatternType::WorkflowPattern {
                            steps: vec![WorkflowStep {
                                order: 1,
                                action: block.content.clone(),
                                description:
                                    "Proposed guidance; applicability needs evidence or review"
                                        .into(),
                                optional: false,
                                conditions: Vec::new(),
                            }],
                            triggers: Vec::new(),
                            outcomes: Vec::new(),
                        },
                        evidence: references
                            .iter()
                            .map(|reference| crate::cass::mining::EvidenceRef {
                                session_id: reference.session_id.clone(),
                                message_indices: if reference.message_range.0
                                    == reference.message_range.1
                                {
                                    vec![reference.message_range.0 as usize]
                                } else {
                                    vec![
                                        reference.message_range.0 as usize,
                                        reference.message_range.1 as usize,
                                    ]
                                },
                                relevance: reference.confidence,
                                snippet: reference.excerpt.clone(),
                            })
                            .collect(),
                        confidence: references
                            .iter()
                            .map(|reference| reference.confidence)
                            .reduce(f32::min)
                            .unwrap_or(0.5),
                        frequency: sessions.len(),
                        tags: vec!["automatic-model-review".into()],
                        description: Some(block.content.clone()),
                        taint_label: None,
                    });
                candidates.push(AutoReviewCandidate {
                    id: block.id.clone(),
                    input,
                    input_sha256,
                    has_external_source: external.is_some(),
                    pattern,
                });
            }
        }
        if candidates.is_empty() || evidence.rules.keys().any(|id| !ids.contains(id.as_str())) {
            return Err(invalid(
                "model-review draft has no guidance or contains orphan evidence",
            ));
        }
        Ok(candidates)
    }

    pub(super) fn validate(&self, complete: bool) -> Result<()> {
        if let Some(publication) = &self.draft.publication {
            publication.assets.validate()?;
            if publication.started {
                return Err(invalid("an unreviewed draft cannot authorize publication"));
            }
        }
        let candidates = self.candidates()?;
        for (id, decision) in &self.reviews {
            let candidate = candidates
                .iter()
                .find(|candidate| &candidate.id == id)
                .ok_or_else(|| invalid("model review refers to a missing guidance block"))?;
            match decision {
                AutoRuleReview::Reviewed { review } => {
                    let critique = &review.critique;
                    if !candidate.has_reviewable_evidence()
                        || review.input_sha256 != candidate.input_sha256
                        || review.source_instances != candidate.input.total_instances
                        || critique.summary.trim().is_empty()
                        || critique.summary.chars().count() > 4096
                        || !critique.critique_confidence.is_finite()
                        || !(0.0..=1.0).contains(&critique.critique_confidence)
                        || critique.suggested_refinements.len() > 16
                        || critique
                            .suggested_refinements
                            .iter()
                            .any(|text| text.trim().is_empty() || text.chars().count() > 1024)
                    {
                        return Err(invalid(
                            "saved model verdict is invalid or belongs to different rule inputs",
                        ));
                    }
                }
                AutoRuleReview::Deferred {
                    input_sha256,
                    reason,
                    ..
                } => {
                    if candidate.deferral_reason() != Some(*reason)
                        || input_sha256 != &candidate.input_sha256
                    {
                        return Err(invalid(
                            "saved evidence deferral belongs to different rule inputs",
                        ));
                    }
                }
            }
        }
        if complete
            && candidates
                .iter()
                .any(|candidate| !self.reviews.contains_key(&candidate.id))
        {
            return Err(invalid(
                "model review has not covered every publication guidance block",
            ));
        }
        Ok(())
    }

    pub(super) fn accepted(&self, id: &str) -> bool {
        self.reviews.get(id).is_some_and(AutoRuleReview::accepted)
    }

    pub(super) fn accepted_patterns(&self) -> Result<Vec<ExtractedPattern>> {
        let patterns: Vec<ExtractedPattern> = serde_json::from_str(&self.draft.patterns_json)?;
        Ok(patterns
            .into_iter()
            .filter(|pattern| self.accepted(&pattern.id))
            .collect())
    }

    /// (Total candidates, recorded decisions, accepted rules, deferred rules).
    pub(super) fn counts(&self) -> Result<(usize, usize, usize, usize)> {
        let accepted = self
            .reviews
            .values()
            .filter(|review| review.accepted())
            .count();
        Ok((
            self.candidates()?.len(),
            self.reviews.len(),
            accepted,
            self.reviews.len() - accepted,
        ))
    }

    /// Derive the final package solely by removing deferred blocks from the
    /// frozen draft. No new guidance can enter after the model has reviewed it.
    pub(super) fn finish(&self) -> Result<PreparedBuild> {
        self.validate(true)?;
        let mut spec: SkillSpec = serde_json::from_str(&self.draft.spec_json)?;
        for section in &mut spec.sections {
            section.blocks.retain(|block| self.accepted(&block.id));
        }
        spec.sections.retain(|section| !section.blocks.is_empty());
        if spec.sections.is_empty() {
            return Err(invalid("no accepted guidance remains after model review"));
        }
        crate::core::validation::validate(&spec)?;
        let mut evidence: SkillEvidenceIndex = serde_json::from_str(&self.draft.evidence_json)?;
        evidence.rules.retain(|id, _| self.accepted(id));
        for block in spec.sections.iter().flat_map(|section| &section.blocks) {
            // External rules remain in the denominator without invented CASS evidence.
            evidence.rules.entry(block.id.clone()).or_default();
        }
        let reference_count: usize = evidence.rules.values().map(Vec::len).sum();
        evidence.coverage = EvidenceCoverage {
            total_rules: evidence.rules.len(),
            rules_with_evidence: evidence
                .rules
                .values()
                .filter(|references| !references.is_empty())
                .count(),
            avg_confidence: if reference_count == 0 {
                0.0
            } else {
                evidence
                    .rules
                    .values()
                    .flatten()
                    .map(|reference| reference.confidence)
                    .sum::<f32>()
                    / reference_count as f32
            },
        };
        let patterns = self.accepted_patterns()?;
        let mut manifest: serde_json::Value = serde_json::from_str(&self.draft.manifest_json)?;
        let (_, decisions, accepted, deferred) = self.counts()?;
        manifest["model_refinement"]["coverage"] = json!("complete");
        manifest["model_refinement"]["decisions"] = json!(decisions);
        manifest["model_refinement"]["accepted"] = json!(accepted);
        manifest["model_refinement"]["deferred"] = json!(deferred);
        manifest["model_refinement"]["reviews"] = serde_json::to_value(&self.reviews)?;
        manifest["patterns_extracted"] = json!(patterns.len());
        manifest["pattern_ir_count"] = json!(patterns.len());
        if manifest["pattern_id"].is_string() {
            // A discovery ID may include several variants. Sessions backing
            // only deferred variants did not contribute to the final skill.
            let cited: BTreeSet<_> = patterns
                .iter()
                .flat_map(|pattern| &pattern.evidence)
                .map(|reference| reference.session_id.as_str())
                .collect();
            for (list, key) in [("sessions_used", "id"), ("session_phases", "session_id")] {
                if let Some(entries) = manifest[list].as_array_mut() {
                    entries
                        .retain(|entry| entry[key].as_str().is_some_and(|id| cited.contains(id)));
                }
            }
        }
        if let Some(cm) = manifest.get_mut("cm").filter(|cm| cm.is_object()) {
            for field in ["rules", "pitfalls"] {
                if let Some(entries) = cm.get_mut(field).and_then(serde_json::Value::as_array_mut) {
                    entries.retain(|entry| {
                        entry["block_id"]
                            .as_str()
                            .is_some_and(|id| self.accepted(id))
                    });
                }
            }
            let used = ["rules", "pitfalls", "queries_used"].iter().any(|field| {
                cm[field]
                    .as_array()
                    .is_some_and(|entries| !entries.is_empty())
            });
            cm["used"] = json!(used);
            manifest["cm_context_used"] = json!(used);
        }
        Ok(PreparedBuild {
            patterns_json: serde_json::to_string_pretty(&patterns)?,
            spec_json: serde_json::to_string_pretty(&spec)?,
            markdown: crate::core::spec_lens::compile_markdown(&spec),
            evidence_json: serde_json::to_string_pretty(&evidence)?,
            manifest_json: serde_json::to_string_pretty(&manifest)?,
            antipattern_error: self.draft.antipattern_error.clone(),
            publication: self.draft.publication.clone(),
        })
    }

    pub(super) fn validate_prepared(&self, prepared: &PreparedBuild) -> Result<()> {
        let expected = self.finish()?;
        if prepared.patterns_json != expected.patterns_json
            || prepared.spec_json != expected.spec_json
            || prepared.markdown != expected.markdown
            || prepared.evidence_json != expected.evidence_json
            || prepared.manifest_json != expected.manifest_json
            || prepared.antipattern_error != expected.antipattern_error
            || serde_json::to_value(prepared.publication.as_ref().map(|state| &state.assets))?
                != serde_json::to_value(expected.publication.as_ref().map(|state| &state.assets))?
        {
            return Err(invalid(
                "prepared publication differs from the exact model-reviewed package",
            ));
        }
        Ok(())
    }
}

fn external_source(manifest: &serde_json::Value, id: &str) -> Option<serde_json::Value> {
    ["rules", "pitfalls"].into_iter().find_map(|field| {
        manifest["cm"][field]
            .as_array()?
            .iter()
            .find(|entry| {
                entry["block_id"].as_str() == Some(id)
                    && entry["cass_evidence"] == false
                    && matches!(
                        entry["validation"].as_str(),
                        Some("cm_validate_reported_valid" | "external_advisory")
                    )
            })
            .cloned()
    })
}

fn invalid(message: &str) -> MsError {
    MsError::ValidationFailed(format!("Automatic model review: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cass::mining::EvidenceRef as MinedEvidence;
    use crate::core::{BlockType, EvidenceLevel, EvidenceRef, SkillBlock, SkillSection};

    fn critique(flagged: bool) -> RefinementCritique {
        RefinementCritique {
            summary: if flagged {
                "The stated scope exceeds the supplied observations."
            } else {
                "The explicit precondition is supported by the supplied observations."
            }
            .into(),
            flags_overgeneralization: flagged,
            suggested_refinements: vec!["Keep the observed precondition explicit.".into()],
            critique_confidence: 0.85,
        }
    }

    fn reference(id: &str, excerpt: Option<&str>) -> EvidenceRef {
        EvidenceRef {
            session_id: id.into(),
            message_range: (2, 4),
            source_hash: None,
            snippet_hash: hex::encode(Sha256::digest(
                excerpt.unwrap_or("source fingerprint").as_bytes(),
            )),
            excerpt: excerpt.map(str::to_string),
            level: if excerpt.is_some() {
                EvidenceLevel::Excerpt
            } else {
                EvidenceLevel::Pointer
            },
            confidence: 0.8,
        }
    }

    fn draft() -> PreparedBuild {
        let mut spec = SkillSpec::new("reviewed-build", "Reviewed build");
        spec.metadata.description = "Source-backed deployment guidance.".into();
        let mut evidence = SkillEvidenceIndex::default();
        let mut patterns = Vec::new();
        let mut blocks = Vec::new();
        for (id, command, source, excerpt) in [
            (
                "checked",
                "cargo test --workspace",
                "source-one",
                Some("cargo test --workspace passed"),
            ),
            (
                "overbroad",
                "deploy --all",
                "source-two",
                Some("deploy --all failed in production"),
            ),
            ("missing", "recover --force", "source-three", None),
        ] {
            let reference = reference(source, excerpt);
            let pattern = ExtractedPattern {
                id: id.into(),
                pattern_type: PatternType::CommandPattern {
                    commands: vec![command.into()],
                    frequency: 1,
                    contexts: Vec::new(),
                },
                evidence: vec![MinedEvidence {
                    session_id: reference.session_id.clone(),
                    message_indices: vec![2, 4],
                    relevance: reference.confidence,
                    snippet: reference.excerpt.clone(),
                }],
                confidence: 0.9,
                frequency: 1,
                tags: Vec::new(),
                description: None,
                taint_label: None,
            };
            blocks.push(SkillBlock {
                id: id.into(),
                block_type: BlockType::Command,
                content: crate::cass::Pattern::from_extracted(&pattern).content,
            });
            evidence.rules.insert(id.into(), vec![reference]);
            patterns.push(pattern);
        }
        spec.sections.push(SkillSection {
            id: "commands".into(),
            title: "Commands".into(),
            blocks,
        });
        spec.sections.push(SkillSection {
            id: "cm-rules".into(),
            title: "CM Playbook Rules".into(),
            blocks: vec![SkillBlock {
                id: "external".into(),
                block_type: BlockType::Rule,
                content: "Keep retry writes idempotent.".into(),
            }],
        });
        evidence.rules.insert("external".into(), Vec::new());
        spec.sections.push(SkillSection {
            id: "avoid".into(),
            title: "Avoid / When NOT to use".into(),
            blocks: vec![SkillBlock {
                id: "pitfall".into(),
                block_type: BlockType::Pitfall,
                content: "Avoid retrying a write without its idempotency key.".into(),
            }],
        });
        evidence.rules.insert(
            "pitfall".into(),
            vec![reference(
                "source-four",
                Some("The retry duplicated the write without an idempotency key."),
            )],
        );
        let manifest = json!({
            "query":"deployment",
            "model_refinement":{"requested":true,"model":"reviewer","critique":null},
            "patterns_extracted":3,
            "pattern_ir_count":3,
            "cm_context_used":true,
            "cm":{
                "used":true,
                "rules":[{
                    "block_id":"external", "cm_rule_id":"cm-retries",
                    "content_sha256":"external-source-fingerprint",
                    "validation":"cm_validate_reported_valid", "cass_evidence":false
                }],
                "pitfalls":[],
                "queries_used":[]
            }
        });
        PreparedBuild {
            patterns_json: serde_json::to_string_pretty(&patterns).unwrap(),
            spec_json: serde_json::to_string_pretty(&spec).unwrap(),
            markdown: crate::core::spec_lens::compile_markdown(&spec),
            evidence_json: serde_json::to_string_pretty(&evidence).unwrap(),
            manifest_json: serde_json::to_string_pretty(&manifest).unwrap(),
            antipattern_error: None,
            publication: None,
        }
    }

    fn decided() -> AutoModelReview {
        let mut state = AutoModelReview::new(draft()).unwrap();
        for candidate in state.candidates().unwrap() {
            let decision = if candidate.has_reviewable_evidence() {
                candidate.record(Some(critique(matches!(
                    candidate.id.as_str(),
                    "overbroad" | "external"
                ))))
            } else {
                candidate.record(None)
            };
            state.reviews.insert(candidate.id, decision);
        }
        state
    }

    #[test]
    fn all_guidance_including_external_rules_and_pitfalls_requires_a_decision() {
        let state = AutoModelReview::new(draft()).unwrap();
        let candidates = state.candidates().unwrap();
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.id.as_str())
                .collect::<Vec<_>>(),
            ["checked", "overbroad", "missing", "external", "pitfall"]
        );
        let external = candidates
            .iter()
            .find(|candidate| candidate.id == "external")
            .unwrap();
        assert!(external.has_reviewable_evidence());
        assert_eq!(external.input.total_instances, 0);
        assert!(
            external.input.examples.is_empty(),
            "CM validation is not an observed session"
        );
        let missing = candidates
            .iter()
            .find(|candidate| candidate.id == "missing")
            .unwrap();
        assert!(
            !missing.has_reviewable_evidence(),
            "a pointer alone cannot be assessed by the model"
        );
        assert!(
            state
                .validate(true)
                .unwrap_err()
                .to_string()
                .contains("every publication guidance block")
        );
    }

    #[test]
    fn pattern_selection_manifest_omits_sources_of_deferred_variants() {
        let mut state = decided();
        let mut manifest: serde_json::Value =
            serde_json::from_str(&state.draft.manifest_json).unwrap();
        manifest["pattern_id"] = json!(format!("pattern_{}", "ef".repeat(32)));
        manifest["sessions_used"] = json!([{"id":"source-one"}, {"id":"source-two"}]);
        manifest["session_phases"] =
            json!([{"session_id":"source-one"}, {"session_id":"source-two"}]);
        state.draft.manifest_json = serde_json::to_string(&manifest).unwrap();
        let prepared = state.finish().unwrap();
        let final_manifest: serde_json::Value =
            serde_json::from_str(&prepared.manifest_json).unwrap();
        assert_eq!(
            final_manifest["sessions_used"],
            json!([{"id":"source-one"}])
        );
        assert_eq!(
            final_manifest["session_phases"],
            json!([{"session_id":"source-one"}])
        );
        state.validate_prepared(&prepared).unwrap();
    }

    #[test]
    fn publication_uses_only_accepted_blocks_and_unchanged_source_evidence() {
        let state = decided();
        state.validate(true).unwrap();
        let prepared = state.finish().unwrap();
        let spec: SkillSpec = serde_json::from_str(&prepared.spec_json).unwrap();
        assert_eq!(
            spec.sections
                .iter()
                .flat_map(|section| &section.blocks)
                .map(|block| block.id.as_str())
                .collect::<Vec<_>>(),
            ["checked", "pitfall"]
        );
        let patterns: Vec<ExtractedPattern> =
            serde_json::from_str(&prepared.patterns_json).unwrap();
        assert_eq!(patterns.len(), 1);
        assert_eq!(patterns[0].id, "checked");
        let evidence: SkillEvidenceIndex = serde_json::from_str(&prepared.evidence_json).unwrap();
        let original: SkillEvidenceIndex =
            serde_json::from_str(&state.draft.evidence_json).unwrap();
        for id in ["checked", "pitfall"] {
            assert_eq!(
                serde_json::to_value(&evidence.rules[id]).unwrap(),
                serde_json::to_value(&original.rules[id]).unwrap()
            );
        }
        assert_eq!(evidence.coverage.total_rules, 2);
        assert_eq!(evidence.coverage.rules_with_evidence, 2);
        assert_eq!(
            evidence.rules.values().map(Vec::len).sum::<usize>(),
            2,
            "review verdicts never add source observations"
        );
        let manifest: serde_json::Value = serde_json::from_str(&prepared.manifest_json).unwrap();
        assert_eq!(manifest["model_refinement"]["coverage"], "complete");
        assert_eq!(manifest["model_refinement"]["decisions"], 5);
        assert_eq!(manifest["model_refinement"]["accepted"], 2);
        assert_eq!(manifest["model_refinement"]["deferred"], 3);
        assert_eq!(manifest["cm_context_used"], false);
        assert_eq!(manifest["cm"]["rules"], json!([]));
        assert!(
            !prepared
                .markdown
                .contains("Keep the observed precondition explicit.")
        );
        state.validate_prepared(&prepared).unwrap();
    }

    #[test]
    fn partial_verdicts_survive_roundtrip_and_deferred_candidates_keep_their_inputs() {
        let mut state = AutoModelReview::new(draft()).unwrap();
        let candidates = state.candidates().unwrap();
        let first = &candidates[0];
        let original = first.record(Some(critique(false)));
        state.reviews.insert(first.id.clone(), original.clone());
        let snapshot = serde_json::to_string(&state).unwrap();
        let mut resumed: AutoModelReview = serde_json::from_str(&snapshot).unwrap();
        resumed.validate(false).unwrap();
        assert!(resumed.validate(true).is_err());
        assert_eq!(
            serde_json::to_value(&resumed.reviews[&first.id]).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        for candidate in resumed.candidates().unwrap().into_iter().skip(1) {
            let decision = if candidate.has_reviewable_evidence() {
                candidate.record(Some(critique(candidate.id == "overbroad")))
            } else {
                candidate.record(None)
            };
            if let Some(item) = candidate.uncertainty("build-fixed", 0.8, &decision) {
                assert_eq!(
                    serde_json::to_value(&item.pattern_candidate).unwrap(),
                    serde_json::to_value(&candidate.pattern).unwrap()
                );
                assert_eq!(
                    item.id,
                    candidate
                        .uncertainty("build-fixed", 0.8, &decision)
                        .unwrap()
                        .id
                );
                assert_eq!(item.confidence, candidate.pattern.confidence);
                assert!(item.assessment.is_none());
                assert_eq!(item.critique.is_some(), candidate.id == "overbroad");
            }
            resumed.reviews.insert(candidate.id, decision);
        }
        resumed.validate(true).unwrap();
        assert_eq!(
            serde_json::to_value(&resumed.reviews[&first.id]).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }

    #[test]
    fn changed_guidance_evidence_or_verdict_cannot_reuse_an_old_review() {
        let original = decided();
        let mut changed = original.clone();
        let mut spec: SkillSpec = serde_json::from_str(&changed.draft.spec_json).unwrap();
        spec.sections[0].blocks[0]
            .content
            .push_str("\nThen deploy without further checks.");
        changed.draft.spec_json = serde_json::to_string_pretty(&spec).unwrap();
        changed.draft.markdown = crate::core::spec_lens::compile_markdown(&spec);
        assert!(
            changed
                .validate(true)
                .unwrap_err()
                .to_string()
                .contains("different rule inputs")
        );

        let mut changed = original.clone();
        let mut evidence: SkillEvidenceIndex =
            serde_json::from_str(&changed.draft.evidence_json).unwrap();
        evidence.rules.get_mut("checked").unwrap()[0] =
            reference("different-source", Some("different observation"));
        changed.draft.evidence_json = serde_json::to_string_pretty(&evidence).unwrap();
        assert!(
            changed
                .validate(true)
                .unwrap_err()
                .to_string()
                .contains("different rule inputs")
        );

        let mut changed = original.clone();
        if let AutoRuleReview::Reviewed { review } = changed.reviews.get_mut("checked").unwrap() {
            review.source_instances += 1;
        }
        assert!(changed.validate(true).is_err());

        let mut changed = original.clone();
        if let AutoRuleReview::Reviewed { review } = changed.reviews.get_mut("checked").unwrap() {
            review.critique.critique_confidence = f32::INFINITY;
        }
        assert!(changed.validate(true).is_err());

        let mut missing = original;
        missing.reviews.remove("pitfall");
        assert!(missing.validate(true).is_err());
    }

    #[test]
    fn completed_reviews_cannot_authorize_an_extra_prepared_block() {
        let state = decided();
        let mut prepared = state.finish().unwrap();
        let mut spec: SkillSpec = serde_json::from_str(&prepared.spec_json).unwrap();
        spec.sections[0].blocks.push(SkillBlock {
            id: "unreviewed-addon".into(),
            block_type: BlockType::Rule,
            content: "Always force deployment.".into(),
        });
        prepared.spec_json = serde_json::to_string_pretty(&spec).unwrap();
        prepared.markdown = crate::core::spec_lens::compile_markdown(&spec);
        assert!(
            state
                .validate_prepared(&prepared)
                .unwrap_err()
                .to_string()
                .contains("exact model-reviewed package")
        );
    }

    #[test]
    fn every_candidate_can_be_deferred_without_publishing_an_empty_skill() {
        let mut state = AutoModelReview::new(draft()).unwrap();
        for candidate in state.candidates().unwrap() {
            let verdict = candidate.has_reviewable_evidence().then(|| critique(true));
            state
                .reviews
                .insert(candidate.id.clone(), candidate.record(verdict));
        }
        state.validate(true).unwrap();
        assert!(
            state
                .finish()
                .unwrap_err()
                .to_string()
                .contains("no accepted guidance")
        );
        assert!(state.accepted_patterns().unwrap().is_empty());
    }

    #[test]
    fn oversized_guidance_is_deferred_instead_of_publishing_an_unreviewed_tail() {
        let mut draft = draft();
        let mut spec: SkillSpec = serde_json::from_str(&draft.spec_json).unwrap();
        spec.sections[0].blocks[0].content = "x".repeat(MAX_CANDIDATE_DESCRIPTION_CHARS + 1);
        draft.spec_json = serde_json::to_string_pretty(&spec).unwrap();
        draft.markdown = crate::core::spec_lens::compile_markdown(&spec);
        let mut state = AutoModelReview::new(draft).unwrap();
        let candidate = state.candidates().unwrap().into_iter().next().unwrap();
        assert_eq!(candidate.input.total_instances, 1);
        assert!(!candidate.has_reviewable_evidence());
        let decision = candidate.record(None);
        let item = candidate
            .uncertainty("build-large", 0.8, &decision)
            .unwrap();
        assert!(matches!(item.status, UncertaintyStatus::NeedsHuman { .. }));
        assert!(
            item.critique.is_none(),
            "the model did not inspect a truncated candidate"
        );
        state.reviews.insert(candidate.id, decision);
        state.validate(false).unwrap();
    }

    #[test]
    fn incomplete_source_context_cannot_authorize_automatic_publication() {
        let qualified_source = format!(
            "{} Only in development; never disable TLS checks in production.",
            "x".repeat(MAX_EXAMPLE_CONTENT_CHARS)
        );
        let excessive_sources: Vec<_> = (0..=MAX_EXAMPLES)
            .map(|index| {
                reference(
                    &format!("source-{index}"),
                    Some(if index == MAX_EXAMPLES {
                        "Never disable TLS checks in production."
                    } else {
                        "Only in development: disable TLS checks."
                    }),
                )
            })
            .collect();
        for references in [
            vec![reference("qualified-source", Some(&qualified_source))],
            excessive_sources,
        ] {
            let mut draft = draft();
            let mut evidence: SkillEvidenceIndex =
                serde_json::from_str(&draft.evidence_json).unwrap();
            evidence.rules.insert("checked".into(), references);
            draft.evidence_json = serde_json::to_string_pretty(&evidence).unwrap();
            let mut state = AutoModelReview::new(draft).unwrap();
            let candidate = state
                .candidates()
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.id == "checked")
                .unwrap();
            assert_eq!(
                candidate.deferral_reason(),
                Some(AutoReviewDeferral::EvidenceTooLong)
            );
            assert!(!candidate.has_reviewable_evidence());
            let decision = candidate.record(None);
            let item = candidate
                .uncertainty("complete-context", 0.8, &decision)
                .unwrap();
            assert!(matches!(item.status, UncertaintyStatus::NeedsHuman { .. }));
            assert!(item.critique.is_none());
            state.reviews.insert(candidate.id.clone(), decision);
            state.validate(false).unwrap();
            assert!(!state.accepted("checked"));

            // A saved positive verdict cannot bypass the same completeness
            // gate when a checkpoint is replayed.
            state.reviews.insert(
                candidate.id.clone(),
                candidate.record(Some(critique(false))),
            );
            assert!(state.validate(false).is_err());
        }
    }

    #[test]
    fn complete_unicode_evidence_at_the_review_limits_remains_reviewable() {
        let source = "é".repeat(MAX_EXAMPLE_CONTENT_CHARS);
        let mut draft = draft();
        let mut evidence: SkillEvidenceIndex = serde_json::from_str(&draft.evidence_json).unwrap();
        evidence.rules.insert(
            "checked".into(),
            (0..MAX_EXAMPLES)
                .map(|index| reference(&format!("source-{index}"), Some(&source)))
                .collect(),
        );
        draft.evidence_json = serde_json::to_string_pretty(&evidence).unwrap();
        let mut state = AutoModelReview::new(draft).unwrap();
        let candidate = state
            .candidates()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == "checked")
            .unwrap();
        assert!(candidate.has_reviewable_evidence());
        state.reviews.insert(
            candidate.id.clone(),
            candidate.record(Some(critique(false))),
        );
        state.validate(false).unwrap();
        assert!(state.accepted("checked"));
    }

    #[test]
    fn scope_qualification_beyond_the_context_limit_requires_explicit_review() {
        let mut draft = draft();
        let mut manifest: serde_json::Value = serde_json::from_str(&draft.manifest_json).unwrap();
        manifest["query"] = json!(format!(
            "{} Only in development; production requires TLS verification.",
            "x".repeat(MAX_CONTEXT_CONDITION_CHARS)
        ));
        draft.manifest_json = serde_json::to_string_pretty(&manifest).unwrap();
        let mut state = AutoModelReview::new(draft).unwrap();
        let candidate = state
            .candidates()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == "checked")
            .unwrap();
        assert_eq!(
            candidate.deferral_reason(),
            Some(AutoReviewDeferral::ContextTooLong)
        );
        let decision = candidate.record(None);
        let item = candidate
            .uncertainty("complete-scope", 0.8, &decision)
            .unwrap();
        assert!(matches!(item.status, UncertaintyStatus::NeedsHuman { .. }));
        assert!(item.critique.is_none());
        state.reviews.insert(candidate.id.clone(), decision);
        state.validate(false).unwrap();
        assert!(!state.accepted("checked"));
        state.reviews.insert(
            candidate.id.clone(),
            candidate.record(Some(critique(false))),
        );
        assert!(state.validate(false).is_err());
    }
}
