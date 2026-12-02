//! Skill quality scoring.

use chrono::{DateTime, Utc};
use fsqlite::compat::RowExt;
use serde::Serialize;

use crate::core::{BlockType, SkillSpec};
use crate::error::Result;
use crate::ms_params as params;
use crate::storage::{ConnectionExt, Database};

#[derive(Debug, Clone)]
pub struct QualityScorer {
    pub weights: QualityWeights,
}

impl QualityScorer {
    #[must_use]
    pub const fn new(weights: QualityWeights) -> Self {
        Self { weights }
    }

    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(QualityWeights::default())
    }

    #[must_use]
    pub fn score_spec(&self, spec: &SkillSpec, context: &QualityContext) -> QualityScore {
        let structure = score_structure(spec);
        let content = score_content(spec);
        let evidence = score_evidence(context.evidence_count);
        let usage_prior = score_usage(context.usage_count);
        let effectiveness = context.effectiveness.breakdown();
        let usage = effectiveness.as_ref().map_or(usage_prior, |observed| {
            usage_prior * (1.0 - observed.weight) + observed.score * observed.weight
        });
        let toolchain = if context.toolchain_match { 1.0 } else { 0.4 };
        let freshness = score_freshness(context.modified_at);

        let overall = weighted_average(&[
            (structure, self.weights.structure_weight),
            (content, self.weights.content_weight),
            (evidence, self.weights.evidence_weight),
            (usage, self.weights.usage_weight),
            (toolchain, self.weights.toolchain_weight),
            (freshness, self.weights.freshness_weight),
        ]);

        let (mut issues, mut suggestions) =
            collect_issues(spec, context, structure, content, evidence, usage_prior);
        if effectiveness
            .as_ref()
            .is_some_and(|observed| observed.weight >= 0.5 && observed.score < 0.5)
        {
            issues.push(QualityIssue::LowEffectiveness);
            suggestions.push(
                "Review unsuccessful uses and negative feedback before recommending this skill"
                    .to_string(),
            );
        }

        QualityScore {
            overall,
            breakdown: QualityBreakdown {
                structure,
                content,
                evidence,
                usage,
                effectiveness,
                toolchain,
                freshness,
            },
            issues,
            suggestions,
        }
    }
}

impl Default for QualityScorer {
    fn default() -> Self {
        Self::with_defaults()
    }
}

#[derive(Debug, Clone)]
pub struct QualityContext {
    pub usage_count: Option<u64>,
    pub evidence_count: Option<u64>,
    pub effectiveness: EffectivenessEvidence,
    pub modified_at: Option<DateTime<Utc>>,
    pub toolchain_match: bool,
}

impl Default for QualityContext {
    fn default() -> Self {
        Self {
            usage_count: None,
            evidence_count: None,
            effectiveness: EffectivenessEvidence::default(),
            modified_at: None,
            toolchain_match: true,
        }
    }
}

impl QualityContext {
    /// Read the same persisted observations for explicit scoring and reindexing.
    ///
    /// Document freshness and the current toolchain remain caller-supplied. An
    /// unobserved load is neither a success nor a failure. Detailed outcome
    /// events are an audit log and are not counted again as independent uses.
    pub fn from_database(db: &Database, skill_id: &str) -> Result<Self> {
        let uses: Vec<(Option<i64>, i64)> = db.conn().query_map_collect(
            "SELECT success_signal, COUNT(*) FROM skill_usage WHERE skill_id = ? GROUP BY success_signal",
            params![skill_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )?;
        let mut usage_count = 0_u64;
        let mut effectiveness = EffectivenessEvidence::default();
        for (outcome, count) in uses {
            let count = u64::try_from(count).unwrap_or(0);
            usage_count = usage_count.saturating_add(count);
            match outcome {
                Some(1) => effectiveness.successful_uses = count,
                Some(0) => effectiveness.failed_uses = count,
                _ => {}
            }
        }

        let feedback: Vec<(String, Option<i64>, i64)> = db.conn().query_map_collect(
            "SELECT feedback_type, rating, COUNT(*) FROM skill_feedback WHERE skill_id = ? GROUP BY feedback_type, rating",
            params![skill_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )?;
        for (kind, rating, count) in feedback {
            // A positive/negative row can also carry a rating. Its declared
            // feedback type wins, just as it does when training the bandit.
            let value = match (kind.as_str(), rating) {
                ("positive", _) => 1.0,
                ("negative", _) => 0.0,
                ("rating", Some(stars @ 1..=5)) => (stars - 1) as f64 / 4.0,
                _ => continue,
            };
            let count = u64::try_from(count).unwrap_or(0);
            effectiveness.feedback_count = effectiveness.feedback_count.saturating_add(count);
            effectiveness.feedback_score_sum += value * count as f64;
        }

        Ok(Self {
            usage_count: Some(usage_count),
            // Edits retain empty evidence rows for invalidated rules. Only
            // actual provenance supports a quality increase.
            evidence_count: Some(db.get_evidence(skill_id)?.coverage.rules_with_evidence as u64),
            effectiveness,
            ..Self::default()
        })
    }
}

/// Observations that can distinguish popularity from actual usefulness.
#[derive(Debug, Clone, Default)]
pub struct EffectivenessEvidence {
    pub successful_uses: u64,
    pub failed_uses: u64,
    pub feedback_count: u64,
    pub feedback_score_sum: f64,
}

impl EffectivenessEvidence {
    fn breakdown(&self) -> Option<EffectivenessBreakdown> {
        let observed_uses = self.successful_uses.saturating_add(self.failed_uses);
        let outcome_weight = observation_weight(observed_uses);
        let success_rate =
            (observed_uses > 0).then(|| self.successful_uses as f64 / observed_uses as f64);
        let feedback_score = (self.feedback_count > 0 && self.feedback_score_sum.is_finite())
            .then(|| (self.feedback_score_sum / self.feedback_count as f64).clamp(0.0, 1.0));
        let feedback_weight = if feedback_score.is_some() {
            observation_weight(self.feedback_count)
        } else {
            0.0
        };
        let total_weight = outcome_weight + feedback_weight;
        if total_weight == 0.0 {
            return None;
        }

        // Feedback can describe the same use as an outcome. Combine their
        // supported channel means, but never add their observation counts to
        // increase confidence. One contradictory rating also cannot outweigh
        // a long, consistently observed outcome history.
        let score = (success_rate.unwrap_or(0.0) * outcome_weight
            + feedback_score.unwrap_or(0.0) * feedback_weight)
            / total_weight;
        Some(EffectivenessBreakdown {
            score: score as f32,
            weight: outcome_weight.max(feedback_weight) as f32,
            observed_uses,
            success_rate: success_rate.map(|rate| rate as f32),
            feedback_count: self.feedback_count,
            feedback_score: feedback_score.map(|score| score as f32),
        })
    }
}

/// Strength of observed usefulness relative to the existing usage prior.
/// Five observations give the observations half of the usage component's weight.
fn observation_weight(count: u64) -> f64 {
    let count = count as f64;
    count / (count + 5.0)
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectivenessBreakdown {
    pub score: f32,
    pub weight: f32,
    pub observed_uses: u64,
    pub success_rate: Option<f32>,
    pub feedback_count: u64,
    pub feedback_score: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct QualityWeights {
    pub structure_weight: f32,
    pub content_weight: f32,
    pub evidence_weight: f32,
    pub usage_weight: f32,
    pub toolchain_weight: f32,
    pub freshness_weight: f32,
}

impl Default for QualityWeights {
    fn default() -> Self {
        Self {
            structure_weight: 0.15,
            content_weight: 0.25,
            evidence_weight: 0.20,
            usage_weight: 0.20,
            toolchain_weight: 0.10,
            freshness_weight: 0.10,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QualityScore {
    pub overall: f32,
    pub breakdown: QualityBreakdown,
    pub issues: Vec<QualityIssue>,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct QualityBreakdown {
    pub structure: f32,
    pub content: f32,
    pub evidence: f32,
    pub usage: f32,
    pub effectiveness: Option<EffectivenessBreakdown>,
    pub toolchain: f32,
    pub freshness: f32,
}

#[derive(Debug, Clone)]
pub enum QualityIssue {
    MissingSection(String),
    ShortContent(String, usize),
    NoExamples,
    LowEvidence(u64),
    LowUsage(u64),
    LowEffectiveness,
    NoTags,
}

fn score_structure(spec: &SkillSpec) -> f32 {
    let sections = spec.sections.len();
    match sections {
        0 => 0.1,
        1 => 0.4,
        2 => 0.7,
        _ => 1.0,
    }
}

fn score_content(spec: &SkillSpec) -> f32 {
    let mut chars = 0usize;
    let mut code_blocks = 0;
    for section in &spec.sections {
        for block in &section.blocks {
            chars += block.content.len();
            if block.block_type == BlockType::Code {
                code_blocks += 1;
            }
        }
    }

    let base: f32 = if chars > 2000 {
        1.0
    } else if chars > 1000 {
        0.8
    } else if chars > 400 {
        0.6
    } else if chars > 200 {
        0.4
    } else {
        0.2
    };

    let bonus: f32 = if code_blocks > 0 { 0.1 } else { 0.0 };
    (base + bonus).min(1.0)
}

fn score_evidence(count: Option<u64>) -> f32 {
    match count.unwrap_or(0) {
        0 => 0.2,
        1 | 2 => 0.5,
        3 | 4 => 0.7,
        _ => 1.0,
    }
}

fn score_usage(count: Option<u64>) -> f32 {
    match count.unwrap_or(0) {
        0 => 0.1,
        1 | 2 => 0.3,
        3..=5 => 0.5,
        6..=10 => 0.8,
        _ => 1.0,
    }
}

fn score_freshness(modified_at: Option<DateTime<Utc>>) -> f32 {
    let Some(modified_at) = modified_at else {
        return 0.5;
    };
    let age = Utc::now()
        .signed_duration_since(modified_at)
        .num_days()
        .max(0) as u64;
    match age {
        0..=30 => 1.0,
        31..=90 => 0.7,
        91..=180 => 0.5,
        _ => 0.3,
    }
}

fn weighted_average(values: &[(f32, f32)]) -> f32 {
    let mut total = 0.0;
    let mut weight_sum = 0.0;
    for (value, weight) in values {
        total += value * weight;
        weight_sum += weight;
    }
    if weight_sum == 0.0 {
        0.0
    } else {
        total / weight_sum
    }
}

fn collect_issues(
    spec: &SkillSpec,
    context: &QualityContext,
    structure: f32,
    content: f32,
    evidence: f32,
    usage: f32,
) -> (Vec<QualityIssue>, Vec<String>) {
    let mut issues = Vec::new();
    let mut suggestions = Vec::new();

    if spec.sections.is_empty() || structure < 0.5 {
        issues.push(QualityIssue::MissingSection("overview".to_string()));
        suggestions.push("Add a brief overview section".to_string());
    }

    if content < 0.4 {
        issues.push(QualityIssue::ShortContent(
            "overall".to_string(),
            spec.sections.len(),
        ));
        suggestions.push("Expand core sections with more detail".to_string());
    }

    let has_examples = spec.sections.iter().any(|section| {
        section.title.to_lowercase().contains("example")
            || section
                .blocks
                .iter()
                .any(|b| b.block_type == BlockType::Code)
    });
    if !has_examples {
        issues.push(QualityIssue::NoExamples);
        suggestions.push("Add at least one code example".to_string());
    }

    if evidence < 0.5 {
        let count = context.evidence_count.unwrap_or(0);
        issues.push(QualityIssue::LowEvidence(count));
        suggestions.push("Add provenance/evidence links".to_string());
    }

    if usage < 0.3 {
        let count = context.usage_count.unwrap_or(0);
        issues.push(QualityIssue::LowUsage(count));
    }

    if spec.metadata.tags.is_empty() {
        issues.push(QualityIssue::NoTags);
        suggestions.push("Add tags for discoverability".to_string());
    }

    (issues, suggestions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{SkillBlock, SkillMetadata, SkillSection};

    fn minimal_spec() -> SkillSpec {
        SkillSpec {
            format_version: SkillSpec::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata {
                id: "test".to_string(),
                name: "Test".to_string(),
                ..Default::default()
            },
            sections: vec![SkillSection {
                id: "overview".to_string(),
                title: "Overview".to_string(),
                blocks: vec![SkillBlock {
                    id: "b1".to_string(),
                    block_type: BlockType::Text,
                    content: "Short".to_string(),
                }],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn scores_in_range() {
        let scorer = QualityScorer::with_defaults();
        let score = scorer.score_spec(&minimal_spec(), &QualityContext::default());
        assert!(score.overall >= 0.0 && score.overall <= 1.0);
    }

    #[test]
    fn observed_failures_lower_quality_without_mistaking_unknown_uses_for_failures() {
        let scorer = QualityScorer::with_defaults();
        let mut context = QualityContext {
            usage_count: Some(20),
            ..QualityContext::default()
        };
        let unknown = scorer.score_spec(&minimal_spec(), &context);
        assert!(unknown.breakdown.effectiveness.is_none());
        assert!((unknown.breakdown.usage - 1.0).abs() < f32::EPSILON);

        context.effectiveness.successful_uses = 20;
        let successful = scorer.score_spec(&minimal_spec(), &context);
        context.effectiveness.successful_uses = 0;
        context.effectiveness.failed_uses = 20;
        let unsuccessful = scorer.score_spec(&minimal_spec(), &context);

        assert!(successful.overall - unsuccessful.overall > 0.15);
        assert!(unsuccessful.breakdown.usage < 0.21);
        assert!(
            unsuccessful
                .issues
                .iter()
                .any(|issue| matches!(issue, QualityIssue::LowEffectiveness))
        );
        assert!(
            !unsuccessful
                .issues
                .iter()
                .any(|issue| matches!(issue, QualityIssue::LowUsage(_)))
        );
    }

    #[test]
    fn overlapping_feedback_does_not_double_observation_strength() {
        let mut evidence = EffectivenessEvidence {
            failed_uses: 5,
            ..EffectivenessEvidence::default()
        };
        let outcomes_only = evidence.breakdown().unwrap();
        evidence.feedback_count = 5;
        let with_same_feedback = evidence.breakdown().unwrap();
        assert!((outcomes_only.weight - 0.5).abs() < f32::EPSILON);
        assert!((outcomes_only.weight - with_same_feedback.weight).abs() < f32::EPSILON);
        assert!((outcomes_only.score - with_same_feedback.score).abs() < f32::EPSILON);

        evidence.feedback_score_sum = 5.0;
        let conflicting = evidence.breakdown().unwrap();
        assert!((conflicting.score - 0.5).abs() < f32::EPSILON);
        assert!((conflicting.weight - outcomes_only.weight).abs() < f32::EPSILON);
    }

    #[test]
    fn isolated_feedback_is_tempered_by_observed_support() {
        let scorer = QualityScorer::with_defaults();
        let mut context = QualityContext {
            usage_count: Some(20),
            effectiveness: EffectivenessEvidence {
                feedback_count: 1,
                ..EffectivenessEvidence::default()
            },
            ..QualityContext::default()
        };
        let single_negative = scorer.score_spec(&minimal_spec(), &context);
        assert!(single_negative.breakdown.usage > 0.8);
        context.effectiveness.feedback_count = 20;
        let repeated_negative = scorer.score_spec(&minimal_spec(), &context);
        assert!(repeated_negative.overall < single_negative.overall);

        context.effectiveness.successful_uses = 100;
        context.effectiveness.feedback_count = 1;
        let conflicting = scorer.score_spec(&minimal_spec(), &context);
        assert!(conflicting.breakdown.effectiveness.unwrap().score > 0.8);
    }

    #[test]
    fn database_evidence_counts_each_usage_and_feedback_row_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("quality.db")).unwrap();
        let empty = QualityContext::from_database(&db, "observed").unwrap();
        let scorer = QualityScorer::with_defaults();
        assert!(
            (scorer.score_spec(&minimal_spec(), &empty).overall
                - scorer
                    .score_spec(&minimal_spec(), &QualityContext::default())
                    .overall)
                .abs()
                < f32::EPSILON
        );
        let now = Utc::now().to_rfc3339();
        db.upsert_skill(&crate::storage::SkillRecord {
            id: "observed".to_string(),
            name: "Observed".to_string(),
            description: String::new(),
            version: None,
            author: None,
            source_path: String::new(),
            source_layer: "project".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: "hash".to_string(),
            body: String::new(),
            metadata_json: "{}".to_string(),
            assets_json: "[]".to_string(),
            token_count: 0,
            quality_score: 0.5,
            indexed_at: now.clone(),
            modified_at: now,
            is_deprecated: false,
            deprecation_reason: None,
        })
        .unwrap();
        db.record_skill_usage("observed", None, 2, None, None, None)
            .unwrap();
        db.record_skill_outcome("observed", true).unwrap();
        db.record_skill_outcome("observed", true).unwrap();
        db.record_skill_usage("observed", None, 2, None, None, None)
            .unwrap();
        db.record_skill_outcome("observed", false).unwrap();
        db.record_skill_usage("observed", None, 2, None, None, None)
            .unwrap();

        let feedback = db
            .record_skill_feedback("observed", "negative", Some(5), None)
            .unwrap();
        db.store_skill_feedback(&feedback).unwrap();
        db.record_skill_feedback("observed", "rating", Some(3), None)
            .unwrap();
        db.record_skill_feedback("observed", "positive", Some(1), None)
            .unwrap();
        db.record_skill_feedback("observed", "rating", Some(6), None)
            .unwrap();
        db.record_skill_feedback("observed", "unknown", None, None)
            .unwrap();
        db.upsert_evidence(
            "observed",
            "invalidated-rule",
            &[],
            &crate::core::EvidenceCoverage {
                total_rules: 1,
                rules_with_evidence: 1,
                avg_confidence: 1.0,
            },
        )
        .unwrap();

        let context = QualityContext::from_database(&db, "observed").unwrap();
        assert_eq!(context.usage_count, Some(3));
        assert_eq!(context.evidence_count, Some(0));
        assert_eq!(context.effectiveness.successful_uses, 1);
        assert_eq!(context.effectiveness.failed_uses, 1);
        assert_eq!(context.effectiveness.feedback_count, 3);
        let observed = context.effectiveness.breakdown().unwrap();
        assert_eq!(observed.observed_uses, 2);
        assert!((observed.feedback_score.unwrap() - 0.5).abs() < f32::EPSILON);
        assert!((observed.weight - 0.375).abs() < f32::EPSILON);
    }
}
