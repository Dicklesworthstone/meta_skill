use std::collections::HashMap;
use std::path::Path;

use rand::rng;
use serde::{Deserialize, Serialize};

use crate::error::{MsError, Result};

use super::context::{ContextKey, ContextModifier, ProjectRewards, SuggestionContext};
use super::types::{BanditArm, BetaDistribution, Reward, SignalType, SignalWeights};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BanditConfig {
    pub exploration_factor: f64,
    pub observation_decay: f64,
    pub min_observations: u64,
    pub use_context: bool,
    pub persist_frequency: u64,
    pub persistence_path: Option<std::path::PathBuf>,
}

impl Default for BanditConfig {
    fn default() -> Self {
        Self {
            exploration_factor: 0.1,
            observation_decay: 0.99,
            min_observations: 10,
            use_context: true,
            persist_frequency: 10,
            persistence_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalBandit {
    pub arms: HashMap<SignalType, BanditArm>,
    pub prior: BetaDistribution,
    pub context_modifiers: HashMap<ContextKey, ContextModifier>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_rewards: HashMap<String, HashMap<SignalType, ProjectRewards>>,
    pub total_selections: u64,
    pub config: BanditConfig,
}

impl Default for SignalBandit {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalBandit {
    #[must_use]
    pub fn new() -> Self {
        let config = BanditConfig::default();
        let mut arms = HashMap::new();
        for signal in SignalType::all() {
            arms.insert(*signal, BanditArm::new(*signal, config.observation_decay));
        }
        Self {
            arms,
            prior: BetaDistribution::default(),
            context_modifiers: HashMap::new(),
            project_rewards: HashMap::new(),
            total_selections: 0,
            config,
        }
    }

    pub fn select_weights(&mut self, context: &SuggestionContext) -> SignalWeights {
        let mut rng = rng();
        let weights = self.weights_for(context, |arm| {
            let posterior = arm.map_or(self.prior, |arm| BetaDistribution {
                alpha: self.prior.alpha + arm.successes,
                beta: self.prior.beta + arm.failures,
            });
            posterior.sample(&mut rng)
        });
        self.total_selections += 1;
        weights
    }

    #[must_use]
    pub fn estimated_weights(&self, context: &SuggestionContext) -> SignalWeights {
        self.weights_for(context, |arm| arm.map_or(0.5, |arm| arm.estimated_prob))
    }

    fn weights_for(
        &self,
        context: &SuggestionContext,
        mut estimate: impl FnMut(Option<&BanditArm>) -> f64,
    ) -> SignalWeights {
        let keys = context.keys();
        let local = context
            .project_key
            .as_ref()
            .and_then(|key| self.project_rewards.get(key));
        let mut weights = HashMap::new();
        for signal in SignalType::all() {
            let mut value = estimate(self.arms.get(signal));
            if self.config.use_context {
                for key in &keys {
                    if let Some(modifier) = self.context_modifiers.get(key) {
                        value = modifier.apply(*signal, value);
                    }
                }
                if let Some(evidence) = local.and_then(|signals| signals.get(signal)) {
                    value = evidence.estimate(value);
                }
            }
            weights.insert(*signal, value.max(0.0));
        }

        let mut weights = SignalWeights { weights };
        weights.normalize();
        weights
    }

    pub fn update(&mut self, signal: SignalType, reward: Reward, context: &SuggestionContext) {
        self.update_weighted(signal, reward, context, 1.0);
    }

    pub(crate) fn update_weighted(
        &mut self,
        signal: SignalType,
        reward: Reward,
        context: &SuggestionContext,
        weight: f64,
    ) {
        if !weight.is_finite() || weight <= 0.0 {
            return;
        }
        let weight = weight.min(1.0);
        let Some(arm) = self.arms.get_mut(&signal) else {
            return;
        };
        arm.observe_weighted(reward, self.prior, weight);
        arm.last_selected = Some(chrono::Utc::now());

        let observations = arm.observations().max(1.0);
        let total = self.total_selections.max(1) as f64;
        let bonus = (total.ln() / observations).sqrt() * self.config.exploration_factor;
        arm.ucb = (arm.estimated_prob + bonus).clamp(0.0, 1.0);

        if self.config.use_context {
            if let Some(key) = &context.project_key {
                self.project_rewards
                    .entry(key.clone())
                    .or_default()
                    .entry(signal)
                    .or_default()
                    .observe(
                        f64::from(reward == Reward::Success),
                        weight,
                        arm.decay_factor,
                    );
            }
            for key in context.keys() {
                let entry = self
                    .context_modifiers
                    .entry(key)
                    .or_insert_with(|| ContextModifier {
                        probability_bonus: HashMap::new(),
                        weight_multiplier: HashMap::new(),
                        observation_count: 0,
                    });
                entry.observation_count += 1;
                entry.update_weighted(signal, reward, weight);
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::core::recovery::atomic_write(path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let contents = std::fs::read_to_string(path).map_err(MsError::Io)?;
        let mut bandit: Self = serde_json::from_str(&contents)?;

        // Schema evolution: ensure all signal types have an arm
        let decay = bandit.config.observation_decay;
        for signal in SignalType::all() {
            bandit
                .arms
                .entry(*signal)
                .or_insert_with(|| BanditArm::new(*signal, decay));
        }

        Ok(bandit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suggestions::bandit::context::SuggestionContext;
    use crate::suggestions::bandit::types::Reward;

    #[test]
    fn weights_sum_to_one() {
        let mut bandit = SignalBandit::new();
        let context = SuggestionContext::default();
        let weights = bandit.select_weights(&context);
        let sum: f64 = weights.weights.values().sum();
        assert!((sum - 1.0).abs() < 1e-6);
    }

    #[test]
    fn update_increases_estimated_prob() {
        let mut bandit = SignalBandit::new();
        let context = SuggestionContext::default();
        for _ in 0..50 {
            bandit.update(SignalType::Bm25, Reward::Success, &context);
        }
        let arm = bandit.arms.get(&SignalType::Bm25).unwrap();
        assert!(arm.estimated_prob > 0.5);
    }

    #[test]
    fn estimated_weights_are_deterministic() {
        let bandit = SignalBandit::new();
        let context = SuggestionContext::default();
        let weights = bandit.estimated_weights(&context);
        let sum: f64 = weights.weights.values().sum();
        assert!((sum - 1.0).abs() < 1e-6);
    }

    #[test]
    fn signal_weights_learn_opposite_preferences_with_the_same_tech_stack() {
        let mut bandit = SignalBandit::new();
        let legacy: SuggestionContext = serde_json::from_str(r#"{"tech_stack":"rust"}"#).unwrap();
        let first = SuggestionContext {
            project_key: Some("one".into()),
            ..legacy.clone()
        };
        let second = SuggestionContext {
            project_key: Some("two".into()),
            ..legacy.clone()
        };
        let new_project = SuggestionContext {
            project_key: Some("three".into()),
            ..legacy.clone()
        };
        for _ in 0..32 {
            for (ctx, win, lose) in [
                (&first, SignalType::Trigger, SignalType::Embedding),
                (&second, SignalType::Embedding, SignalType::Trigger),
            ] {
                bandit.update_weighted(win, Reward::Success, ctx, 0.5);
                bandit.update_weighted(lose, Reward::Failure, ctx, 0.5);
            }
        }
        let mut restored: SignalBandit =
            serde_json::from_slice(&serde_json::to_vec(&bandit).unwrap()).unwrap();
        for (ctx, win, lose) in [
            (&first, SignalType::Trigger, SignalType::Embedding),
            (&second, SignalType::Embedding, SignalType::Trigger),
        ] {
            for weights in [
                restored.estimated_weights(ctx),
                restored.select_weights(ctx),
            ] {
                assert!(weights.get(win) > weights.get(lose));
            }
        }
        assert_eq!(
            restored.estimated_weights(&new_project).weights,
            restored.estimated_weights(&legacy).weights,
        );
        restored.config.use_context = false;
        assert_eq!(
            restored.estimated_weights(&first).weights,
            restored.estimated_weights(&second).weights,
        );
    }

    #[test]
    fn project_evidence_respects_fractional_attribution_and_decay() {
        let mut bandit = SignalBandit::new();
        let context = SuggestionContext {
            project_key: Some("one".into()),
            ..Default::default()
        };
        let signal = SignalType::Trigger;
        bandit.update_weighted(signal, Reward::Success, &context, 0.25);
        bandit.update_weighted(signal, Reward::Failure, &context, 0.75);
        let expected_success = 0.25 * 0.99_f64.powf(0.75);
        let expected = (4.0 * 0.5 + expected_success) / (4.0 + expected_success + 0.75);
        let local = &bandit.project_rewards["one"][&signal];
        assert!((local.estimate(0.5) - expected).abs() < 1e-12);
    }

    #[test]
    fn contextual_feedback_round_trips_through_json_storage() {
        use crate::suggestions::bandit::context::{ProjectSize, TimeOfDay};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bandit.json");
        let mut bandit = SignalBandit::new();
        let context = SuggestionContext {
            project_key: Some("checkout".into()),
            tech_stack: Some("rust:workspace".to_string()),
            time_of_day: Some(TimeOfDay::Evening),
            project_size: Some(ProjectSize::Medium),
            activity_pattern: Some("test:debug:repeat".to_string()),
        };
        bandit.update(SignalType::ProjectMatch, Reward::Success, &context);
        bandit.save(&path).unwrap();
        let restored = SignalBandit::load(&path).unwrap();
        assert_eq!(restored.context_modifiers.len(), 4);
        for key in context.keys() {
            let modifier = restored.context_modifiers.get(&key).unwrap();
            assert_eq!(modifier.observation_count, 1);
            assert_eq!(modifier.probability_bonus[&SignalType::ProjectMatch], 0.05);
        }
        assert_eq!(
            restored.estimated_weights(&context).weights,
            bandit.estimated_weights(&context).weights
        );
    }
}
