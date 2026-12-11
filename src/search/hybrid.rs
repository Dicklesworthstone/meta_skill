//! RRF (Reciprocal Rank Fusion) for hybrid search
//!
//! Combines BM25 full-text search with semantic vector search using
//! Reciprocal Rank Fusion, a simple and effective method for merging
//! ranked lists from different retrieval systems.
//!
//! ## Algorithm
//!
//! RRF score for document d:
//! ```text
//! RRF(d) = Σ weight_i / (k + rank_i(d))
//! ```
//!
//! Where:
//! - k is a smoothing constant (typically 60)
//! - `rank_i(d)` is the 1-indexed position of d in list i
//! - `weight_i` is the importance weight for list i

use std::collections::HashMap;

/// Retrieval contributions to a task-directed suggestion. Exact IDs and aliases
/// express relevance independently of either search backend.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TaskMatch {
    pub lexical: f32,
    pub semantic: f32,
    pub exact: bool,
}

impl TaskMatch {
    pub(crate) fn score(self) -> f32 {
        if self.exact {
            1.0
        } else {
            self.lexical + self.semantic
        }
    }
}

/// Put lexical and vector contributions on the recommender's 0..1 scale
/// while preserving their relative influence for feedback attribution.
pub(crate) fn weight_task_matches(
    matches: &mut HashMap<String, TaskMatch>,
    lexical_weight: f32,
    semantic_weight: f32,
) {
    let mut best = 0.0_f32;
    matches.retain(|_, hit| {
        hit.lexical *= lexical_weight;
        hit.semantic *= semantic_weight;
        let score = hit.score();
        if score.is_finite() && score > 0.0 {
            best = best.max(score);
            true
        } else {
            false
        }
    });
    for hit in matches.values_mut() {
        hit.lexical /= best;
        hit.semantic /= best;
    }
}

/// Reciprocal Rank Fusion configuration
#[derive(Debug, Clone)]
pub struct RrfConfig {
    /// K parameter (smoothing constant, default: 60)
    /// Higher values reduce the impact of rank differences
    pub k: f32,
    /// Weight for BM25 (lexical) results
    pub bm25_weight: f32,
    /// Weight for semantic (vector) results
    pub semantic_weight: f32,
}

impl Default for RrfConfig {
    fn default() -> Self {
        Self {
            k: 60.0,
            bm25_weight: 1.0,
            semantic_weight: 1.0,
        }
    }
}

impl RrfConfig {
    /// Create config with custom k value
    #[must_use]
    pub fn with_k(k: f32) -> Self {
        Self {
            k,
            ..Default::default()
        }
    }

    /// Create config with custom weights
    #[must_use]
    pub fn with_weights(bm25_weight: f32, semantic_weight: f32) -> Self {
        Self {
            bm25_weight,
            semantic_weight,
            ..Default::default()
        }
    }
}

/// A single hybrid search result
#[derive(Debug, Clone)]
pub struct HybridResult {
    /// Skill ID
    pub skill_id: String,
    /// Combined RRF score
    pub score: f32,
    /// BM25 rank (1-indexed, None if not in BM25 results)
    pub bm25_rank: Option<usize>,
    /// Semantic rank (1-indexed, None if not in semantic results)
    pub semantic_rank: Option<usize>,
    /// Original BM25 score (if present)
    pub bm25_score: Option<f32>,
    /// Original semantic score (if present)
    pub semantic_score: Option<f32>,
}

impl HybridResult {
    /// Higher scores rank first, with canonical ID ordering for equal scores.
    pub fn rank_order(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.skill_id.cmp(&other.skill_id))
    }
}

/// Fuse BM25 and semantic results using Reciprocal Rank Fusion
///
/// Both input lists are expected to be sorted by score (descending).
/// The output is sorted by combined RRF score (descending).
///
/// # Arguments
///
/// * `bm25_results` - BM25 results as (`skill_id`, score) pairs
/// * `semantic_results` - Semantic results as (`skill_id`, score) pairs
/// * `config` - RRF configuration parameters
///
/// # Returns
///
/// Combined results sorted by RRF score
#[must_use]
pub fn fuse_results(
    bm25_results: &[(String, f32)],
    semantic_results: &[(String, f32)],
    config: &RrfConfig,
) -> Vec<HybridResult> {
    let mut scores: HashMap<String, HybridResult> = HashMap::new();

    // Process BM25 results
    for (rank, (skill_id, score)) in bm25_results.iter().enumerate() {
        let rank_1_indexed = rank + 1;
        let rrf_contribution = config.bm25_weight / (config.k + rank_1_indexed as f32);

        scores
            .entry(skill_id.clone())
            .and_modify(|r| {
                r.score += rrf_contribution;
                r.bm25_rank = Some(rank_1_indexed);
                r.bm25_score = Some(*score);
            })
            .or_insert(HybridResult {
                skill_id: skill_id.clone(),
                score: rrf_contribution,
                bm25_rank: Some(rank_1_indexed),
                semantic_rank: None,
                bm25_score: Some(*score),
                semantic_score: None,
            });
    }

    // Process semantic results
    for (rank, (skill_id, score)) in semantic_results.iter().enumerate() {
        let rank_1_indexed = rank + 1;
        let rrf_contribution = config.semantic_weight / (config.k + rank_1_indexed as f32);

        scores
            .entry(skill_id.clone())
            .and_modify(|r| {
                r.score += rrf_contribution;
                r.semantic_rank = Some(rank_1_indexed);
                r.semantic_score = Some(*score);
            })
            .or_insert(HybridResult {
                skill_id: skill_id.clone(),
                score: rrf_contribution,
                bm25_rank: None,
                semantic_rank: Some(rank_1_indexed),
                bm25_score: None,
                semantic_score: Some(*score),
            });
    }

    // A channel with weight zero may still explain an overlapping result,
    // but it cannot nominate a skill for a later context boost on its own.
    let mut results: Vec<HybridResult> = scores
        .into_values()
        .filter(|hit| hit.score.is_finite() && hit.score > 0.0)
        .collect();
    results.sort_by(HybridResult::rank_order);

    results
}

/// Keep only vector candidates that carry relevance evidence before fusion.
///
/// RRF scores by rank alone, so every candidate it sees gains a positive
/// contribution however weak its similarity. Two rules keep noise out:
///
/// - a candidate with similarity <= 0 (or NaN) is unrelated by definition;
/// - when the embedder is lexical (`lexical_vectors`, e.g. the feature-hash
///   embedder), its similarity only restates token overlap plus hash
///   collisions, so it may re-rank documents the lexical search already
///   matched but never introduce new ones.
///
/// Semantic embedders keep surfacing semantic-only matches with positive
/// similarity.
#[must_use]
pub fn admit_semantic_candidates(
    bm25_results: &[(String, f32)],
    semantic_results: Vec<(String, f32)>,
    lexical_vectors: bool,
) -> Vec<(String, f32)> {
    let lexical = lexical_vectors.then(|| {
        bm25_results
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<std::collections::HashSet<_>>()
    });
    semantic_results
        .into_iter()
        .filter(|(id, similarity)| {
            similarity.is_finite()
                && *similarity > 0.0
                && lexical.as_ref().is_none_or(|ids| ids.contains(id.as_str()))
        })
        .collect()
}

/// Simple fusion returning only (`skill_id`, score) pairs
#[must_use]
pub fn fuse_simple(
    bm25_results: &[(String, f32)],
    semantic_results: &[(String, f32)],
    config: &RrfConfig,
) -> Vec<(String, f32)> {
    fuse_results(bm25_results, semantic_results, config)
        .into_iter()
        .map(|r| (r.skill_id, r.score))
        .collect()
}

/// Fuse results with limit
#[must_use]
pub fn fuse_with_limit(
    bm25_results: &[(String, f32)],
    semantic_results: &[(String, f32)],
    config: &RrfConfig,
    limit: usize,
) -> Vec<HybridResult> {
    let mut results = fuse_results(bm25_results, semantic_results, config);
    results.truncate(limit);
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_rank_preserves_weighted_evidence_and_skips_unusable_hits() {
        let hit = |lexical, semantic| TaskMatch {
            lexical,
            semantic,
            exact: false,
        };
        let mut matches = HashMap::from([
            ("mixed".into(), hit(1.0, 2.0)),
            ("lexical".into(), hit(2.0, 0.0)),
            ("invalid".into(), hit(f32::INFINITY, 0.0)),
            ("none".into(), hit(0.0, 0.0)),
        ]);
        weight_task_matches(&mut matches, 2.0, 3.0);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches["mixed"].score(), 1.0);
        assert_eq!(matches["mixed"].lexical, 0.25);
        assert_eq!(matches["mixed"].semantic, 0.75);
        assert_eq!(matches["lexical"].score(), 0.5);
        let mut exact = HashMap::from([(
            "alias".into(),
            TaskMatch {
                exact: true,
                ..Default::default()
            },
        )]);
        weight_task_matches(&mut exact, 0.0, 0.0);
        assert_eq!(exact["alias"].score(), 1.0);
    }

    fn ids(results: &[(String, f32)]) -> Vec<&str> {
        results.iter().map(|(id, _)| id.as_str()).collect()
    }

    #[test]
    fn non_positive_similarity_never_reaches_fusion() {
        let semantic = vec![
            ("a".to_string(), 0.4),
            ("b".to_string(), 0.0),
            ("c".to_string(), -0.2),
            ("d".to_string(), f32::NAN),
            ("e".to_string(), f32::INFINITY),
        ];
        let admitted = admit_semantic_candidates(&[], semantic, false);
        assert_eq!(ids(&admitted), ["a"]);
    }

    #[test]
    fn zero_weight_channels_cannot_supply_unrelated_hits() {
        let lexical = vec![("a".to_string(), 3.0), ("both".to_string(), 2.0)];
        let semantic = vec![("b".to_string(), 0.9), ("both".to_string(), 0.5)];
        let fuse = |lex, sem| fuse_simple(&lexical, &semantic, &RrfConfig::with_weights(lex, sem));
        assert_eq!(ids(&fuse(1.0, 0.0)), ["a", "both"]);
        assert_eq!(ids(&fuse(0.0, 1.0)), ["b", "both"]);
        assert!(fuse(0.0, 0.0).is_empty());
    }

    #[test]
    fn lexical_vectors_only_rerank_lexical_matches() {
        let bm25 = vec![("rust".to_string(), 2.0), ("async".to_string(), 1.0)];
        let semantic = vec![
            ("git".to_string(), 0.3),
            ("async".to_string(), 0.2),
            ("rust".to_string(), 0.1),
        ];
        let admitted = admit_semantic_candidates(&bm25, semantic.clone(), true);
        assert_eq!(ids(&admitted), ["async", "rust"]);
        // A semantic embedder may still surface a semantic-only match.
        let admitted = admit_semantic_candidates(&bm25, semantic, false);
        assert_eq!(ids(&admitted), ["git", "async", "rust"]);
    }

    #[test]
    fn unrelated_query_with_lexical_vectors_fuses_to_nothing() {
        let semantic = vec![("python-basics".to_string(), 0.05)];
        let admitted = admit_semantic_candidates(&[], semantic, true);
        assert!(fuse_simple(&[], &admitted, &RrfConfig::default()).is_empty());
    }

    #[test]
    fn tied_fused_scores_are_ordered_by_id() {
        let lexical = vec![("z".to_string(), 2.0), ("a".to_string(), 1.0)];
        let semantic = vec![("a".to_string(), 0.8), ("z".to_string(), 0.6)];
        let hits = fuse_simple(&lexical, &semantic, &RrfConfig::default());
        assert_eq!(hits[0].1, hits[1].1);
        assert_eq!(ids(&hits), ["a", "z"]);
    }

    #[test]
    fn test_rrf_config_default() {
        let config = RrfConfig::default();
        assert_eq!(config.k, 60.0);
        assert_eq!(config.bm25_weight, 1.0);
        assert_eq!(config.semantic_weight, 1.0);
    }

    #[test]
    fn test_empty_inputs() {
        let config = RrfConfig::default();
        let results = fuse_results(&[], &[], &config);
        assert!(results.is_empty());
    }

    #[test]
    fn test_bm25_only() {
        let config = RrfConfig::default();
        let bm25 = vec![("skill-1".to_string(), 5.0), ("skill-2".to_string(), 3.0)];

        let results = fuse_results(&bm25, &[], &config);

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].skill_id, "skill-1");
        assert_eq!(results[1].skill_id, "skill-2");
        assert!(results[0].bm25_rank.is_some());
        assert!(results[0].semantic_rank.is_none());
    }

    #[test]
    fn test_semantic_only() {
        let config = RrfConfig::default();
        let semantic = vec![("skill-a".to_string(), 0.9), ("skill-b".to_string(), 0.7)];

        let results = fuse_results(&[], &semantic, &config);

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].skill_id, "skill-a");
        assert!(results[0].bm25_rank.is_none());
        assert!(results[0].semantic_rank.is_some());
    }

    #[test]
    fn test_fusion_overlapping() {
        let config = RrfConfig::default();

        // Both systems rank the same skills
        let bm25 = vec![("skill-1".to_string(), 5.0), ("skill-2".to_string(), 3.0)];
        let semantic = vec![("skill-2".to_string(), 0.9), ("skill-1".to_string(), 0.8)];

        let results = fuse_results(&bm25, &semantic, &config);

        assert_eq!(results.len(), 2);

        // Both skills should have both ranks
        for result in &results {
            assert!(result.bm25_rank.is_some());
            assert!(result.semantic_rank.is_some());
        }
    }

    #[test]
    fn test_fusion_boosts_agreement() {
        let config = RrfConfig::default();

        // skill-1 is #1 in both lists, should be ranked highest
        let bm25 = vec![
            ("skill-1".to_string(), 5.0),
            ("skill-2".to_string(), 3.0),
            ("skill-3".to_string(), 2.0),
        ];
        let semantic = vec![
            ("skill-1".to_string(), 0.95),
            ("skill-3".to_string(), 0.8),
            ("skill-4".to_string(), 0.7),
        ];

        let results = fuse_results(&bm25, &semantic, &config);

        // skill-1 should be first (ranked #1 in both)
        assert_eq!(results[0].skill_id, "skill-1");

        // skill-1 should have both ranks = 1
        assert_eq!(results[0].bm25_rank, Some(1));
        assert_eq!(results[0].semantic_rank, Some(1));
    }

    #[test]
    fn test_rrf_score_calculation() {
        let config = RrfConfig::with_k(60.0);

        let bm25 = vec![("skill-1".to_string(), 5.0)];
        let semantic = vec![("skill-1".to_string(), 0.9)];

        let results = fuse_results(&bm25, &semantic, &config);

        // RRF score = 1/(60+1) + 1/(60+1) = 2/61 ≈ 0.0328
        let expected_score = 2.0 / 61.0;
        assert!((results[0].score - expected_score).abs() < 0.001);
    }

    #[test]
    fn test_weighted_fusion() {
        // Give more weight to BM25
        let config = RrfConfig::with_weights(2.0, 1.0);

        let bm25 = vec![("bm25-winner".to_string(), 5.0)];
        let semantic = vec![("semantic-winner".to_string(), 0.9)];

        let results = fuse_results(&bm25, &semantic, &config);

        // BM25 result should win because of higher weight
        assert_eq!(results[0].skill_id, "bm25-winner");
    }

    #[test]
    fn test_fuse_simple() {
        let config = RrfConfig::default();
        let bm25 = vec![("skill-1".to_string(), 5.0)];
        let semantic = vec![("skill-2".to_string(), 0.9)];

        let results = fuse_simple(&bm25, &semantic, &config);

        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|(id, _)| id == "skill-1"));
        assert!(results.iter().any(|(id, _)| id == "skill-2"));
    }

    #[test]
    fn test_fuse_with_limit() {
        let config = RrfConfig::default();
        let bm25 = vec![
            ("s1".to_string(), 5.0),
            ("s2".to_string(), 4.0),
            ("s3".to_string(), 3.0),
        ];
        let semantic = vec![
            ("s4".to_string(), 0.9),
            ("s5".to_string(), 0.8),
            ("s6".to_string(), 0.7),
        ];

        let results = fuse_with_limit(&bm25, &semantic, &config, 3);
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_preserves_original_scores() {
        let config = RrfConfig::default();
        let bm25 = vec![("skill-1".to_string(), 5.5)];
        let semantic = vec![("skill-1".to_string(), 0.88)];

        let results = fuse_results(&bm25, &semantic, &config);

        assert_eq!(results[0].bm25_score, Some(5.5));
        assert_eq!(results[0].semantic_score, Some(0.88));
    }
}
