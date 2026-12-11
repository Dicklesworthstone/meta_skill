//! Contextual multi-armed bandit for skill recommendations.
//!
//! This module implements a contextual bandit that learns to recommend skills
//! based on context features (project type, time of day, activity patterns, etc.)
//! using Thompson sampling with linear contextual features.

use std::collections::HashMap;
use std::path::Path;

use rand::rng;
use rand_distr::{Beta, Distribution};
use serde::{Deserialize, Serialize};

use crate::error::{MsError, Result};

use super::context::ProjectRewards;
use super::features::ContextFeatures;
use super::rewards::SkillFeedback;

/// Configuration for the contextual bandit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextualBanditConfig {
    /// Base exploration rate for UCB bonus.
    pub exploration_rate: f32,

    /// Learning rate for gradient descent updates.
    pub learning_rate: f32,

    /// Minimum pulls before relying on learned weights.
    pub cold_start_threshold: u64,

    /// Regularization strength for weight updates.
    pub regularization: f32,

    /// Path for persistence.
    pub persistence_path: Option<std::path::PathBuf>,
}

impl Default for ContextualBanditConfig {
    fn default() -> Self {
        Self {
            exploration_rate: 0.1,
            learning_rate: 0.01,
            cold_start_threshold: 10,
            regularization: 0.001,
            persistence_path: None,
        }
    }
}

/// A contextual arm representing a skill with learned feature weights.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextualArm {
    /// Skill ID this arm represents.
    pub skill_id: String,

    /// Learned weights for context features.
    pub feature_weights: Vec<f32>,

    /// Sparse project-specific evidence, separate from the shared feature model.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_rewards: HashMap<String, ProjectRewards>,

    /// Beta distribution alpha parameter (successes).
    pub alpha: f32,

    /// Beta distribution beta parameter (failures).
    pub beta: f32,

    /// Total number of times this arm was pulled.
    pub pulls: u64,

    /// Total rewards received.
    pub total_reward: f64,

    /// Running average reward.
    pub avg_reward: f64,

    /// Last update timestamp.
    pub last_updated: Option<chrono::DateTime<chrono::Utc>>,
}

impl ContextualArm {
    /// Create a new arm for a skill with the given feature dimension.
    #[must_use]
    pub fn new(skill_id: &str, feature_dim: usize) -> Self {
        Self {
            skill_id: skill_id.to_string(),
            // Initialize weights to small random values
            feature_weights: vec![0.0; feature_dim],
            project_rewards: HashMap::new(),
            alpha: 1.0,
            beta: 1.0,
            pulls: 0,
            total_reward: 0.0,
            avg_reward: 0.5,
            last_updated: None,
        }
    }

    /// Sample from the Thompson posterior for exploration.
    fn thompson_sample(&self) -> f32 {
        let mut rng = rng();
        // Ensure valid Beta parameters
        let alpha = self.alpha.max(0.01);
        let beta_param = self.beta.max(0.01);

        match Beta::new(alpha, beta_param) {
            Ok(dist) => dist.sample(&mut rng),
            Err(_) => 0.5, // Fallback to neutral
        }
    }
}

/// A skill recommendation with score and explanation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recommendation {
    /// Recommended skill ID.
    pub skill_id: String,

    /// Predicted score (0.0-1.0).
    pub score: f32,

    /// Human-readable explanation of why this skill was recommended.
    pub reason: String,

    /// Component scores for transparency.
    pub components: RecommendationComponents,
}

/// Component scores for recommendation explanation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecommendationComponents {
    /// Score from contextual features.
    pub contextual_score: f32,

    /// Score from Thompson sampling.
    pub thompson_score: f32,

    /// Exploration bonus (UCB).
    pub exploration_bonus: f32,

    /// Number of times this skill has been recommended.
    pub pull_count: u64,

    /// Average reward from past interactions.
    pub avg_reward: f64,
}

impl RecommendationComponents {
    fn score(&self) -> f32 {
        (self.contextual_score * 0.7 + self.thompson_score * 0.3 + self.exploration_bonus)
            .clamp(0.0, 1.0)
    }
}

/// Contextual multi-armed bandit for skill recommendations.
///
/// Uses Thompson sampling with linear contextual features to learn
/// which skills are most useful in different contexts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextualBandit {
    /// Per-skill arms with learned weights.
    arms: HashMap<String, ContextualArm>,

    /// Configuration.
    config: ContextualBanditConfig,

    /// Expected feature dimension.
    feature_dim: usize,

    /// Total recommendations made.
    total_recommendations: u64,

    /// Total updates received.
    total_updates: u64,
}

impl Default for ContextualBandit {
    fn default() -> Self {
        Self::new(ContextualBanditConfig::default(), 28) // Default feature dim
    }
}

impl ContextualBandit {
    /// Create a new contextual bandit.
    #[must_use]
    pub fn new(config: ContextualBanditConfig, feature_dim: usize) -> Self {
        Self {
            arms: HashMap::new(),
            config,
            feature_dim,
            total_recommendations: 0,
            total_updates: 0,
        }
    }

    /// Create a new bandit with default config and given feature dimension.
    #[must_use]
    pub fn with_feature_dim(feature_dim: usize) -> Self {
        Self::new(ContextualBanditConfig::default(), feature_dim)
    }

    /// Get or create an arm for a skill.
    fn get_or_create_arm(&mut self, skill_id: &str) -> &mut ContextualArm {
        if !self.arms.contains_key(skill_id) {
            self.arms.insert(
                skill_id.to_string(),
                ContextualArm::new(skill_id, self.feature_dim),
            );
        }
        self.arms.get_mut(skill_id).unwrap()
    }

    /// Sample a score for a skill given context features.
    ///
    /// Combines contextual prediction with Thompson sampling and exploration bonus.
    pub fn sample(&mut self, skill_id: &str, features: &ContextFeatures) -> f32 {
        self.register_skill(skill_id);
        self.get_components(&self.arms[skill_id], features, true)
            .score()
    }

    /// Get top-k skill recommendations for the given context.
    pub fn recommend(&mut self, features: &ContextFeatures, k: usize) -> Vec<Recommendation> {
        let recommendations = self.rank(features, k, true);
        if !self.arms.is_empty() {
            self.total_recommendations += 1;
        }
        recommendations
    }

    /// Get deterministic top-k recommendations without Thompson sampling or exploration bonus.
    #[must_use]
    pub fn recommend_deterministic(
        &self,
        features: &ContextFeatures,
        k: usize,
    ) -> Vec<Recommendation> {
        self.rank(features, k, false)
    }

    fn rank(&self, features: &ContextFeatures, k: usize, explore: bool) -> Vec<Recommendation> {
        let mut recommendations: Vec<Recommendation> = self
            .arms
            .iter()
            .map(|(skill_id, arm)| {
                // Ranking and explanations must use the same Thompson draw.
                let components = self.get_components(arm, features, explore);
                let score = components.score();
                let reason = self.explain_score(skill_id, &components);
                Recommendation {
                    skill_id: skill_id.clone(),
                    score,
                    reason,
                    components,
                }
            })
            .collect();

        recommendations.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.skill_id.cmp(&b.skill_id))
        });
        recommendations.truncate(k);
        recommendations
    }

    /// Register a skill so it can be recommended.
    pub fn register_skill(&mut self, skill_id: &str) {
        self.get_or_create_arm(skill_id);
    }

    /// Register multiple skills.
    pub fn register_skills(&mut self, skill_ids: &[String]) {
        for skill_id in skill_ids {
            self.register_skill(skill_id);
        }
    }

    /// Update the bandit with feedback for a skill.
    pub fn update(&mut self, skill_id: &str, features: &ContextFeatures, feedback: &SkillFeedback) {
        let reward = super::rewards::compute_reward(feedback);
        self.update_with_reward(skill_id, features, reward);
    }

    /// Update with a raw reward value.
    pub fn update_with_reward(&mut self, skill_id: &str, features: &ContextFeatures, reward: f32) {
        // Copy config values to avoid borrow conflicts
        let learning_rate = self.config.learning_rate;
        let regularization = self.config.regularization;

        let arm = self.get_or_create_arm(skill_id);

        if let Some(project) = &features.project_key {
            arm.project_rewards
                .entry(project.clone())
                .or_default()
                .observe(f64::from(reward), 1.0, 1.0);
        }

        // Update Beta distribution for Thompson sampling
        arm.alpha += reward;
        arm.beta += 1.0 - reward;

        // Update feature weights via gradient descent
        let feature_vec = features.as_vec();
        let predicted = sigmoid(
            arm.feature_weights
                .iter()
                .zip(feature_vec.iter())
                .map(|(w, f)| w * f)
                .sum::<f32>(),
        );

        let error = reward - predicted;

        // Gradient descent with L2 regularization
        for (w, f) in arm.feature_weights.iter_mut().zip(feature_vec.iter()) {
            let gradient = error * f - regularization * *w;
            *w += learning_rate * gradient;
        }

        // Update statistics
        arm.pulls += 1;
        arm.total_reward += reward as f64;
        arm.avg_reward = arm.total_reward / arm.pulls as f64;
        arm.last_updated = Some(chrono::Utc::now());

        self.total_updates += 1;
    }

    /// Get component scores for a skill.
    fn get_components(
        &self,
        arm: &ContextualArm,
        features: &ContextFeatures,
        explore: bool,
    ) -> RecommendationComponents {
        let shared = sigmoid(features.dot(&arm.feature_weights));
        let contextual_score = features
            .project_key
            .as_ref()
            .and_then(|key| arm.project_rewards.get(key))
            .map_or(shared, |local| local.estimate(f64::from(shared)) as f32);
        let thompson_score = if explore {
            arm.thompson_sample()
        } else {
            arm.avg_reward as f32
        };

        let exploration_bonus = if !explore {
            0.0
        } else if arm.pulls < self.config.cold_start_threshold {
            let factor = 1.0 - (arm.pulls as f32 / self.config.cold_start_threshold as f32);
            self.config.exploration_rate * factor
        } else {
            let t = self.total_recommendations.max(1) as f32;
            let n = arm.pulls.max(1) as f32;
            self.config.exploration_rate * (2.0 * t.ln() / n).sqrt()
        };

        RecommendationComponents {
            contextual_score,
            thompson_score,
            exploration_bonus,
            pull_count: arm.pulls,
            avg_reward: arm.avg_reward,
        }
    }

    /// Generate explanation for a recommendation.
    fn explain_score(&self, skill_id: &str, components: &RecommendationComponents) -> String {
        let arm = match self.arms.get(skill_id) {
            Some(a) => a,
            None => return "Unknown skill".to_string(),
        };

        let mut reasons = Vec::new();

        // Cold start explanation
        if arm.pulls < self.config.cold_start_threshold {
            reasons.push(format!("exploring (only {} past uses)", arm.pulls));
        }

        // Context match
        if components.contextual_score > 0.7 {
            reasons.push("strong context match".to_string());
        } else if components.contextual_score > 0.5 {
            reasons.push("good context match".to_string());
        }

        // Historical performance
        if arm.pulls >= self.config.cold_start_threshold {
            if components.avg_reward > 0.7 {
                reasons.push("historically helpful".to_string());
            } else if components.avg_reward < 0.3 {
                reasons.push("learning from feedback".to_string());
            }
        }

        // Thompson sampling
        if components.thompson_score > 0.8 {
            reasons.push("high exploration potential".to_string());
        }

        if reasons.is_empty() {
            "general recommendation".to_string()
        } else {
            reasons.join(", ")
        }
    }

    /// Save the bandit state to a file.
    pub fn save(&self, path: &Path) -> Result<()> {
        crate::core::recovery::atomic_write(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Load bandit state from a file.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }

        let contents = std::fs::read_to_string(path).map_err(MsError::Io)?;
        let bandit: Self = serde_json::from_str(&contents)?;
        Ok(bandit)
    }

    /// Get statistics about the bandit.
    #[must_use]
    pub fn stats(&self) -> BanditStats {
        let mut total_pulls = 0u64;
        let mut total_reward = 0.0f64;
        let mut cold_start_count = 0usize;

        for arm in self.arms.values() {
            total_pulls += arm.pulls;
            total_reward += arm.total_reward;
            if arm.pulls < self.config.cold_start_threshold {
                cold_start_count += 1;
            }
        }

        BanditStats {
            num_skills: self.arms.len(),
            total_recommendations: self.total_recommendations,
            total_updates: self.total_updates,
            total_pulls,
            avg_reward: if total_pulls > 0 {
                total_reward / total_pulls as f64
            } else {
                0.5
            },
            cold_start_skills: cold_start_count,
        }
    }

    /// Get the number of registered skills.
    #[must_use]
    pub fn num_skills(&self) -> usize {
        self.arms.len()
    }

    /// Check if a skill is registered.
    #[must_use]
    pub fn has_skill(&self, skill_id: &str) -> bool {
        self.arms.contains_key(skill_id)
    }

    /// Get the total number of recommendations made.
    #[must_use]
    pub fn total_recommendations(&self) -> u64 {
        self.total_recommendations
    }

    /// Get the total number of updates received.
    #[must_use]
    pub fn total_updates(&self) -> u64 {
        self.total_updates
    }

    /// Get the number of registered skills (alias for `num_skills`).
    #[must_use]
    pub fn skill_count(&self) -> usize {
        self.arms.len()
    }

    /// Get configuration summary as JSON.
    #[must_use]
    pub fn config_summary(&self) -> serde_json::Value {
        serde_json::json!({
            "exploration_rate": self.config.exploration_rate,
            "learning_rate": self.config.learning_rate,
            "cold_start_threshold": self.config.cold_start_threshold,
            "regularization": self.config.regularization,
            "feature_dim": self.feature_dim,
        })
    }

    /// Get statistics for all skills, sorted by UCB score descending.
    #[must_use]
    pub fn get_all_skill_stats(&self) -> Vec<(String, SkillStats)> {
        let mut stats: Vec<(String, SkillStats)> = self
            .arms
            .iter()
            .map(|(skill_id, arm)| {
                let ucb_score = self.compute_ucb_score(arm);
                (
                    skill_id.clone(),
                    SkillStats {
                        pulls: arm.pulls,
                        avg_reward: arm.avg_reward,
                        ucb_score,
                        alpha: arm.alpha,
                        beta: arm.beta,
                    },
                )
            })
            .collect();

        // Sort by UCB score descending
        stats.sort_by(|a, b| {
            b.1.ucb_score
                .partial_cmp(&a.1.ucb_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        stats
    }

    /// Compute UCB score for an arm.
    fn compute_ucb_score(&self, arm: &ContextualArm) -> f64 {
        let avg = arm.avg_reward;
        let exploration_bonus = if arm.pulls < self.config.cold_start_threshold {
            let factor = 1.0 - (arm.pulls as f64 / self.config.cold_start_threshold as f64);
            self.config.exploration_rate as f64 * factor
        } else {
            let t = self.total_recommendations.max(1) as f64;
            let n = arm.pulls.max(1) as f64;
            self.config.exploration_rate as f64 * (2.0 * t.ln() / n).sqrt()
        };
        avg + exploration_bonus
    }

    /// Set the exploration rate.
    pub fn set_exploration_rate(&mut self, rate: f64) {
        self.config.exploration_rate = rate.clamp(0.0, 1.0) as f32;
    }

    /// Set the learning rate.
    pub fn set_learning_rate(&mut self, rate: f64) {
        self.config.learning_rate = rate.clamp(0.0, 1.0) as f32;
    }
}

/// Statistics about the bandit state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BanditStats {
    /// Number of registered skills.
    pub num_skills: usize,

    /// Total recommendations made.
    pub total_recommendations: u64,

    /// Total feedback updates received.
    pub total_updates: u64,

    /// Total arm pulls.
    pub total_pulls: u64,

    /// Average reward across all arms.
    pub avg_reward: f64,

    /// Number of skills still in cold start phase.
    pub cold_start_skills: usize,
}

/// Per-skill statistics for the recommend command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillStats {
    /// Total times this skill was pulled/recommended.
    pub pulls: u64,

    /// Average reward from interactions.
    pub avg_reward: f64,

    /// Upper confidence bound score.
    pub ucb_score: f64,

    /// Beta distribution alpha (successes + 1).
    pub alpha: f32,

    /// Beta distribution beta (failures + 1).
    pub beta: f32,
}

/// Sigmoid activation function.
fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_features() -> ContextFeatures {
        ContextFeatures {
            project_key: None,
            project_type: vec![1.0, 0.0, 0.0], // Rust
            time_features: vec![0.5, 0.5, 0.0, 1.0],
            activity_features: vec![0.3, 0.2, 1.0],
            history_features: vec![0.5, 0.8, 0.4],
        }
    }

    #[test]
    fn project_feedback_changes_ranking_with_identical_feature_vectors() {
        let shared = sample_features();
        let first = ContextFeatures {
            project_key: Some("one".into()),
            ..shared.clone()
        };
        let second = ContextFeatures {
            project_key: Some("two".into()),
            ..shared.clone()
        };
        assert_eq!(first.as_vec(), second.as_vec());
        let mut bandit = ContextualBandit::with_feature_dim(shared.dim());
        bandit.register_skills(&["api".into(), "db".into()]);
        // Existing models without any project data must remain usable.
        let legacy = serde_json::to_string(&bandit).unwrap();
        assert!(!legacy.contains("project_rewards"));
        bandit = serde_json::from_str(&legacy).unwrap();
        for _ in 0..32 {
            for (features, helpful, unhelpful) in [(&first, "api", "db"), (&second, "db", "api")] {
                bandit.update(helpful, features, &SkillFeedback::helpful());
                bandit.update(unhelpful, features, &SkillFeedback::not_helpful(None));
            }
        }
        let mut restored: ContextualBandit =
            serde_json::from_slice(&serde_json::to_vec(&bandit).unwrap()).unwrap();
        for (features, preferred) in [(&first, "api"), (&second, "db")] {
            let ranked = restored.recommend_deterministic(features, 2);
            assert_eq!(ranked[0].skill_id, preferred);
            assert!(ranked[0].score > ranked[1].score);
            let sampled = restored.recommend(features, 2);
            assert_eq!(sampled[0].skill_id, preferred);
            assert_eq!(sampled[0].score, sampled[0].components.score());
        }
        let new_project = ContextFeatures {
            project_key: Some("three".into()),
            ..shared.clone()
        };
        assert_eq!(
            restored.recommend_deterministic(&new_project, 1)[0].score,
            restored.recommend_deterministic(&shared, 1)[0].score,
        );
    }

    #[test]
    fn test_contextual_bandit_new() {
        let bandit = ContextualBandit::with_feature_dim(10);
        assert_eq!(bandit.num_skills(), 0);
        assert_eq!(bandit.feature_dim, 10);
    }

    #[test]
    fn test_register_skill() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("rust-errors");

        assert!(bandit.has_skill("rust-errors"));
        assert_eq!(bandit.num_skills(), 1);
    }

    #[test]
    fn test_sample_cold_start() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("rust-errors");

        let features = ContextFeatures {
            project_key: None,
            project_type: vec![1.0, 0.0],
            time_features: vec![0.5, 0.5],
            activity_features: vec![0.3, 0.2, 1.0],
            history_features: vec![0.5],
        };

        // Cold start should have exploration bonus
        let score = bandit.sample("rust-errors", &features);
        assert!(score >= 0.0 && score <= 1.0);
    }

    #[test]
    fn test_update_increases_pulls() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("rust-errors");

        let features = sample_features();

        assert_eq!(bandit.arms.get("rust-errors").unwrap().pulls, 0);

        bandit.update("rust-errors", &features, &SkillFeedback::ExplicitHelpful);

        assert_eq!(bandit.arms.get("rust-errors").unwrap().pulls, 1);
    }

    #[test]
    fn test_positive_feedback_increases_alpha() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("rust-errors");

        let features = sample_features();
        let initial_alpha = bandit.arms.get("rust-errors").unwrap().alpha;

        bandit.update("rust-errors", &features, &SkillFeedback::ExplicitHelpful);

        let updated_alpha = bandit.arms.get("rust-errors").unwrap().alpha;
        assert!(updated_alpha > initial_alpha);
    }

    #[test]
    fn test_negative_feedback_increases_beta() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("rust-errors");

        let features = sample_features();
        let initial_beta = bandit.arms.get("rust-errors").unwrap().beta;

        bandit.update(
            "rust-errors",
            &features,
            &SkillFeedback::ExplicitNotHelpful { reason: None },
        );

        let updated_beta = bandit.arms.get("rust-errors").unwrap().beta;
        assert!(updated_beta > initial_beta);
    }

    #[test]
    fn test_recommend_empty_bandit() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        let features = sample_features();

        let recommendations = bandit.recommend(&features, 5);
        assert!(recommendations.is_empty());
    }

    #[test]
    fn test_recommend_returns_top_k() {
        let mut bandit = ContextualBandit::with_feature_dim(10);

        bandit.register_skill("skill-a");
        bandit.register_skill("skill-b");
        bandit.register_skill("skill-c");

        let features = sample_features();
        let recommendations = bandit.recommend(&features, 2);

        assert_eq!(recommendations.len(), 2);
        // Should be sorted by score descending
        assert!(recommendations[0].score >= recommendations[1].score);
    }

    #[test]
    fn test_learning_improves_predictions() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("good-skill");
        bandit.register_skill("bad-skill");

        let features = sample_features();

        // Train: good-skill gets positive feedback, bad-skill gets negative
        for _ in 0..20 {
            bandit.update("good-skill", &features, &SkillFeedback::ExplicitHelpful);
            bandit.update(
                "bad-skill",
                &features,
                &SkillFeedback::ExplicitNotHelpful { reason: None },
            );
        }

        // After learning, good-skill should have higher avg_reward
        let good_reward = bandit.arms.get("good-skill").unwrap().avg_reward;
        let bad_reward = bandit.arms.get("bad-skill").unwrap().avg_reward;

        assert!(good_reward > bad_reward);
    }

    #[test]
    fn test_stats() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("skill-a");
        bandit.register_skill("skill-b");

        let features = sample_features();
        bandit.update("skill-a", &features, &SkillFeedback::ExplicitHelpful);

        let stats = bandit.stats();
        assert_eq!(stats.num_skills, 2);
        assert_eq!(stats.total_updates, 1);
        assert_eq!(stats.cold_start_skills, 2); // Both still in cold start
    }

    #[test]
    fn test_explanation_cold_start() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("new-skill");

        let features = sample_features();
        let recommendations = bandit.recommend(&features, 1);

        assert!(!recommendations.is_empty());
        assert!(recommendations[0].reason.contains("exploring"));
    }

    #[test]
    fn test_sigmoid() {
        assert!((sigmoid(0.0) - 0.5).abs() < 0.001);
        assert!(sigmoid(10.0) > 0.99);
        assert!(sigmoid(-10.0) < 0.01);
    }

    #[test]
    fn test_persistence_roundtrip() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("bandit.json");

        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("skill-a");
        bandit.update(
            "skill-a",
            &sample_features(),
            &SkillFeedback::ExplicitHelpful,
        );

        bandit.save(&path).unwrap();

        let loaded = ContextualBandit::load(&path).unwrap();
        assert_eq!(loaded.num_skills(), 1);
        assert!(loaded.has_skill("skill-a"));
        assert_eq!(loaded.arms.get("skill-a").unwrap().pulls, 1);
    }

    /// Integration test demonstrating learning over time with auto-load feedback.
    ///
    /// This test simulates the auto-load feedback loop:
    /// 1. Skills are auto-loaded based on context
    /// 2. User provides implicit feedback (LoadedOnly, or explicit feedback)
    /// 3. Bandit learns which skills work well in which contexts
    /// 4. Future recommendations are improved based on learning
    #[test]
    fn test_auto_load_learning_integration() {
        let mut bandit = ContextualBandit::with_feature_dim(10);

        // Register skills that might be auto-loaded
        bandit.register_skill("rust-errors");
        bandit.register_skill("rust-testing");
        bandit.register_skill("python-errors");
        bandit.register_skill("python-testing");

        // Rust project context features
        let rust_features = ContextFeatures {
            project_key: None,
            project_type: vec![1.0, 0.0, 0.0], // Rust
            time_features: vec![0.5, 0.5, 0.0, 1.0],
            activity_features: vec![0.3, 0.2, 1.0],
            history_features: vec![0.5, 0.8, 0.4],
        };

        // Python project context features
        let python_features = ContextFeatures {
            project_key: None,
            project_type: vec![0.0, 0.0, 1.0], // Python
            time_features: vec![0.5, 0.5, 0.0, 1.0],
            activity_features: vec![0.3, 0.2, 1.0],
            history_features: vec![0.5, 0.8, 0.4],
        };

        // Simulate auto-load sessions over time
        // Session 1-5: Rust project, user finds rust-errors helpful, ignores python-*
        for _ in 0..5 {
            // Auto-load records initial LoadedOnly signal
            bandit.update("rust-errors", &rust_features, &SkillFeedback::LoadedOnly);
            bandit.update("rust-testing", &rust_features, &SkillFeedback::LoadedOnly);

            // User provides explicit positive feedback for rust-errors
            bandit.update(
                "rust-errors",
                &rust_features,
                &SkillFeedback::ExplicitHelpful,
            );

            // User provides usage duration feedback for rust-testing (3 mins = moderate use)
            bandit.update(
                "rust-testing",
                &rust_features,
                &SkillFeedback::UsedDuration { minutes: 3 },
            );
        }

        // Session 6-10: Python project, user finds python-errors helpful
        for _ in 0..5 {
            bandit.update(
                "python-errors",
                &python_features,
                &SkillFeedback::LoadedOnly,
            );
            bandit.update(
                "python-errors",
                &python_features,
                &SkillFeedback::ExplicitHelpful,
            );
        }

        // Verify learning: In Rust context, rust-errors should rank higher
        let rust_recs = bandit.recommend(&rust_features, 4);
        assert!(!rust_recs.is_empty());

        // Find the rust-errors recommendation
        let rust_errors_rec = rust_recs.iter().find(|r| r.skill_id == "rust-errors");
        let python_errors_rec = rust_recs.iter().find(|r| r.skill_id == "python-errors");

        // Rust-errors should reflect stronger LEARNING in Rust context. We assert
        // on the deterministic `contextual_score` component, NOT the combined
        // `score`: the combined score deliberately mixes in a Thompson-sampled
        // exploration draw (30% weight) from a global RNG, and both arms received
        // identical positive feedback so their Thompson posteriors overlap heavily
        // — comparing the noisy combined scores is inherently flaky (it flips
        // depending on the RNG draw). The contextual component is what actually
        // encodes the learned context fit and is reproducible.
        if let (Some(rust_rec), Some(python_rec)) = (rust_errors_rec, python_errors_rec) {
            assert!(
                rust_rec.components.contextual_score >= python_rec.components.contextual_score,
                "Expected rust-errors contextual_score ({}) >= python-errors contextual_score ({}) in Rust context",
                rust_rec.components.contextual_score,
                python_rec.components.contextual_score
            );
        }

        // Verify learning: In Python context, python-errors should rank well.
        // Again assert on the deterministic contextual component to avoid Thompson
        // sampling flakiness.
        let python_recs = bandit.recommend(&python_features, 4);
        let python_errors_in_py = python_recs.iter().find(|r| r.skill_id == "python-errors");

        if let Some(rec) = python_errors_in_py {
            // Should have a reasonable learned score after positive feedback.
            assert!(
                rec.components.contextual_score > 0.4,
                "Expected python-errors contextual_score > 0.4 after positive feedback, got {}",
                rec.components.contextual_score
            );
        }

        // Verify statistics reflect the learning
        let stats = bandit.stats();
        assert_eq!(stats.num_skills, 4);
        assert!(stats.total_updates > 0);

        // Skills should no longer all be in cold start after training
        assert!(
            stats.cold_start_skills < 4,
            "Expected some skills to exit cold start after training"
        );
    }

    /// Test that implicit feedback (LoadedOnly) provides weak signal for learning.
    #[test]
    fn test_implicit_feedback_signal() {
        let mut bandit = ContextualBandit::with_feature_dim(10);
        bandit.register_skill("skill-a");

        let features = sample_features();

        // Record multiple LoadedOnly signals (implicit positive)
        for _ in 0..10 {
            bandit.update("skill-a", &features, &SkillFeedback::LoadedOnly);
        }

        let arm = bandit.arms.get("skill-a").unwrap();

        // LoadedOnly gives 0.3 reward, so avg should be around 0.3
        assert!(
            (arm.avg_reward - 0.3).abs() < 0.05,
            "Expected avg_reward ~0.3 for LoadedOnly feedback, got {}",
            arm.avg_reward
        );

        // Alpha should increase (successes)
        assert!(arm.alpha > 1.0, "Expected alpha > 1.0 after updates");
    }
}
