use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::types::SignalType;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub enum ContextKey {
    TechStack(String),
    TimeOfDay(TimeOfDay),
    ProjectSize(ProjectSize),
    ActivityPattern(String),
}

// SignalBandit persists these values as JSON object keys. Externally tagged
// enum serialization only works for standalone values, not map keys, and made
// the first real contextual feedback impossible to save.
impl Serialize for ContextKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let key = match self {
            Self::TechStack(value) => format!("tech_stack:{value}"),
            Self::ActivityPattern(value) => format!("activity_pattern:{value}"),
            Self::TimeOfDay(value) => format!(
                "time_of_day:{}",
                match value {
                    TimeOfDay::Morning => "morning",
                    TimeOfDay::Afternoon => "afternoon",
                    TimeOfDay::Evening => "evening",
                    TimeOfDay::Night => "night",
                }
            ),
            Self::ProjectSize(value) => format!(
                "project_size:{}",
                match value {
                    ProjectSize::Small => "small",
                    ProjectSize::Medium => "medium",
                    ProjectSize::Large => "large",
                    ProjectSize::Massive => "massive",
                }
            ),
        };
        serializer.serialize_str(&key)
    }
}

impl<'de> Deserialize<'de> for ContextKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let key = String::deserialize(deserializer)?;
        let parsed = match key.split_once(':') {
            Some(("tech_stack", value)) => Some(Self::TechStack(value.to_string())),
            Some(("activity_pattern", value)) => Some(Self::ActivityPattern(value.to_string())),
            Some(("time_of_day", "morning")) => Some(Self::TimeOfDay(TimeOfDay::Morning)),
            Some(("time_of_day", "afternoon")) => Some(Self::TimeOfDay(TimeOfDay::Afternoon)),
            Some(("time_of_day", "evening")) => Some(Self::TimeOfDay(TimeOfDay::Evening)),
            Some(("time_of_day", "night")) => Some(Self::TimeOfDay(TimeOfDay::Night)),
            Some(("project_size", "small")) => Some(Self::ProjectSize(ProjectSize::Small)),
            Some(("project_size", "medium")) => Some(Self::ProjectSize(ProjectSize::Medium)),
            Some(("project_size", "large")) => Some(Self::ProjectSize(ProjectSize::Large)),
            Some(("project_size", "massive")) => Some(Self::ProjectSize(ProjectSize::Massive)),
            _ => None,
        };
        parsed.ok_or_else(|| serde::de::Error::custom(format!("invalid bandit context key: {key}")))
    }
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeOfDay {
    Morning,
    Afternoon,
    Evening,
    Night,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSize {
    Small,
    Medium,
    Large,
    Massive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextModifier {
    pub probability_bonus: HashMap<SignalType, f64>,
    pub weight_multiplier: HashMap<SignalType, f64>,
    pub observation_count: u64,
}

impl ContextModifier {
    #[must_use]
    pub fn apply(&self, signal: SignalType, base: f64) -> f64 {
        let mut adjusted = base;
        if let Some(multiplier) = self.weight_multiplier.get(&signal) {
            adjusted *= *multiplier;
        }
        if let Some(bonus) = self.probability_bonus.get(&signal) {
            adjusted += *bonus;
        }
        adjusted.max(0.0)
    }

    pub fn update(&mut self, signal: SignalType, reward: crate::suggestions::bandit::Reward) {
        self.update_weighted(signal, reward, 1.0);
    }

    pub(crate) fn update_weighted(
        &mut self,
        signal: SignalType,
        reward: crate::suggestions::bandit::Reward,
        weight: f64,
    ) {
        if !weight.is_finite() || weight <= 0.0 {
            return;
        }
        // Learning rate for context updates
        let learning_rate = 0.05 * weight.min(1.0);

        let bonus = self.probability_bonus.entry(signal).or_insert(0.0);

        match reward {
            crate::suggestions::bandit::Reward::Success => {
                *bonus += learning_rate;
            }
            crate::suggestions::bandit::Reward::Failure => {
                *bonus -= learning_rate;
            }
        }

        // Clamp bonus to prevent extreme skewing (-0.5 to 0.5)
        *bonus = bonus.clamp(-0.5, 0.5);
    }
}

/// Context used by the bandit to adjust weights.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SuggestionContext {
    pub tech_stack: Option<String>,
    pub time_of_day: Option<TimeOfDay>,
    pub project_size: Option<ProjectSize>,
    pub activity_pattern: Option<String>,
}

impl SuggestionContext {
    #[must_use]
    pub fn from_collected(
        collected: &crate::context::CollectedContext,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        use chrono::Timelike;
        let hour = now.hour();
        let time_of_day = Some(match hour {
            6..12 => TimeOfDay::Morning,
            12..18 => TimeOfDay::Afternoon,
            18..22 => TimeOfDay::Evening,
            _ => TimeOfDay::Night,
        });
        let file_count = collected.recent_files.len();
        let project_size = Some(match file_count {
            0..10 => ProjectSize::Small,
            10..50 => ProjectSize::Medium,
            50..200 => ProjectSize::Large,
            _ => ProjectSize::Massive,
        });
        let tech_stack = collected
            .detected_projects
            .first()
            .map(|p| p.project_type.id().to_string());
        Self {
            tech_stack,
            time_of_day,
            project_size,
            activity_pattern: None,
        }
    }

    #[must_use]
    pub fn keys(&self) -> Vec<ContextKey> {
        let mut keys = Vec::new();
        if let Some(stack) = &self.tech_stack {
            keys.push(ContextKey::TechStack(stack.clone()));
        }
        if let Some(time) = self.time_of_day {
            keys.push(ContextKey::TimeOfDay(time));
        }
        if let Some(size) = self.project_size {
            keys.push(ContextKey::ProjectSize(size));
        }
        if let Some(pattern) = &self.activity_pattern {
            keys.push(ContextKey::ActivityPattern(pattern.clone()));
        }
        keys
    }
}
