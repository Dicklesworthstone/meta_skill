//! Meta-skills (composed slice bundles).

pub mod manager;
pub mod parser;
pub mod registry;
pub mod swarm;
pub mod types;

pub use manager::{
    ConditionContext, MetaSkillLoadResult, MetaSkillManager, ResolvedSlice, SkipReason,
    SkippedSlice,
};
pub use parser::MetaSkillParser;
pub(crate) use registry::MetaSkillDiscovery;
pub use registry::{MetaSkillQuery, MetaSkillRegistry, MetaSkillRegistryStats};
pub use types::{
    MetaDisclosureLevel, MetaSkill, MetaSkillDoc, MetaSkillHeader, MetaSkillMetadata,
    MetaSkillSliceRef, PinPolicy, PinStrategy, SliceCondition, SourceSnapshot,
};
