//! Versioned persistence for the guided Brenner state machine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{BrennerConfig, WizardCheckpoint, WizardState};
use crate::core::recovery::Checkpoint;
use crate::error::{MsError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedWizard {
    pub format_version: u32,
    pub algorithm_version: String,
    pub checkpoint: WizardCheckpoint,
    pub config: BrennerConfig,
    pub redact: bool,
    pub filter_injections: bool,
    pub initial_name: Option<String>,
    pub uncertainties: Vec<crate::cass::UncertaintyItem>,
    /// Model critiques are tied to an exact input snapshot and remain separate
    /// from the observed evidence used to produce the draft.
    #[serde(default)]
    pub model_reviews: BTreeMap<String, super::GuidedRuleReview>,
    #[serde(default)]
    pub(crate) source_marks: Option<super::GuidedSourceMarks>,
    /// Typed by the calling application; the wizard never interprets CLI settings.
    pub context: serde_json::Value,
}

impl PersistedWizard {
    pub const FORMAT_VERSION: u32 = 1;
    pub const ALGORITHM_VERSION: &'static str = "brenner-guided-v1";

    pub fn save(&self, ms_root: &Path) -> Result<()> {
        self.validate()?;
        let payload = serde_json::to_string(self)?;
        let mut envelope = Checkpoint::new(&self.checkpoint.id, "wizard");
        envelope.created_at = self.checkpoint.created_at;
        envelope.update_progress(phase_name(&self.checkpoint.state), 0.0);
        envelope.set_state("query", &self.checkpoint.query);
        envelope.set_state(
            "wizard_sha256",
            hex::encode(Sha256::digest(payload.as_bytes())),
        );
        envelope.set_state("wizard_snapshot", payload);
        envelope.save(ms_root)
    }

    pub fn load(envelope: &Checkpoint) -> Result<Self> {
        if envelope.operation_type != "wizard" {
            return Err(invalid("checkpoint is not a guided wizard"));
        }
        let payload = envelope.get_state("wizard_snapshot").ok_or_else(|| {
            invalid("legacy wizard checkpoint has no saved state; start a new guided build")
        })?;
        let checksum = envelope
            .get_state("wizard_sha256")
            .ok_or_else(|| invalid("wizard checkpoint has no checksum"))?;
        if checksum != hex::encode(Sha256::digest(payload.as_bytes())) {
            return Err(invalid("wizard checkpoint checksum does not match"));
        }
        let saved: Self = serde_json::from_str(payload)
            .map_err(|error| invalid(&format!("invalid wizard checkpoint: {error}")))?;
        if saved.checkpoint.id != envelope.operation_id
            || phase_name(&saved.checkpoint.state) != envelope.phase
        {
            return Err(invalid(
                "wizard checkpoint identity or phase does not match",
            ));
        }
        saved.validate()?;
        Ok(saved)
    }

    pub fn validate(&self) -> Result<()> {
        if self.format_version != Self::FORMAT_VERSION
            || self.algorithm_version != Self::ALGORITHM_VERSION
        {
            return Err(invalid("unsupported guided checkpoint format or algorithm"));
        }
        if self.checkpoint.id.is_empty()
            || !self.config.output_dir.is_absolute()
            || self.config.max_sessions == 0
            || !self.config.min_quality.is_finite()
            || !(0.0..=1.0).contains(&self.config.min_quality)
            || !self.config.min_confidence.is_finite()
            || !(0.0..=1.0).contains(&self.config.min_confidence)
        {
            return Err(invalid("wizard configuration is incomplete or invalid"));
        }
        for (rule_id, review) in &self.model_reviews {
            if rule_id.trim().is_empty()
                || review.input_sha256.len() != 64
                || !review
                    .input_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                || review.source_instances > 1
                || review.critique.summary.trim().is_empty()
                || !review.critique.critique_confidence.is_finite()
                || !(0.0..=1.0).contains(&review.critique.critique_confidence)
            {
                return Err(invalid("saved model review is incomplete or invalid"));
            }
        }
        match &self.checkpoint.state {
            WizardState::SessionSelection {
                results, selected, ..
            } => {
                if selected.iter().any(|index| *index >= results.len()) {
                    return Err(invalid("wizard selection refers to a missing session"));
                }
            }
            WizardState::MoveExtraction {
                sessions,
                current_session_idx,
                ..
            } => {
                if sessions.is_empty() || *current_session_idx >= sessions.len() {
                    return Err(invalid(
                        "wizard extraction cursor refers to a missing source",
                    ));
                }
            }
            WizardState::ThirdAlternativeGuard {
                moves,
                flagged_indices,
                current_idx,
            } => {
                if flagged_indices.iter().any(|index| *index >= moves.len())
                    || (!flagged_indices.is_empty() && *current_idx >= flagged_indices.len())
                {
                    return Err(invalid("wizard review cursor refers to a missing move"));
                }
            }
            WizardState::Complete {
                output_dir,
                skill_path,
                manifest_path,
                ..
            } => {
                if output_dir != &self.config.output_dir
                    || skill_path != &output_dir.join("SKILL.md")
                    || manifest_path != &output_dir.join("mining-manifest.json")
                {
                    return Err(invalid(
                        "wizard publication paths differ from the saved output directory",
                    ));
                }
            }
            WizardState::Cancelled { .. } => {
                return Err(invalid("cancelled wizard has no recoverable working state"));
            }
            WizardState::SkillFormalization { .. } | WizardState::MaterializationTest { .. } => {}
        }
        Ok(())
    }
}

pub(super) fn phase_name(state: &WizardState) -> &'static str {
    match state {
        WizardState::SessionSelection { .. } => "session_selection",
        WizardState::MoveExtraction { .. } => "move_extraction",
        WizardState::ThirdAlternativeGuard { .. } => "third_alternative_guard",
        WizardState::SkillFormalization { .. } => "skill_formalization",
        WizardState::MaterializationTest { .. } => "materialization_test",
        WizardState::Complete { .. } => "complete",
        WizardState::Cancelled { .. } => "cancelled",
    }
}

fn invalid(message: &str) -> MsError {
    MsError::ValidationFailed(format!("Cannot resume guided build: {message}"))
}

pub(super) struct CheckpointStore {
    pub ms_root: PathBuf,
    pub context: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::super::{
        BrennerWizard, CognitiveMove, CognitiveMoveTag, MoveDecision, MoveEvidence,
        SelectedSession, WizardOutput,
    };
    use super::*;
    use crate::cass::{QualityScorer, Session, SessionMatch, SessionMessage, SessionMetadata};

    fn configured(root: &Path) -> BrennerWizard {
        BrennerWizard::new(
            "query is not an output path",
            BrennerConfig {
                min_quality: 0.25,
                min_confidence: 0.9,
                max_sessions: 2,
                output_dir: root.join("published"),
            },
        )
        .with_initial_name(Some("Reviewed deployment".into()))
        .with_checkpoint_store(
            root.to_path_buf(),
            serde_json::json!({"original":"settings"}),
        )
        .unwrap()
    }

    fn source() -> SelectedSession {
        let session = Session {
            id: "source-id".into(),
            path: "/source/session.jsonl".into(),
            messages: vec![SessionMessage {
                index: 0,
                role: "assistant".into(),
                content: "Completed authentication using ghp_abcdefghijklmnopqrstuvwxyz0123456789."
                    .into(),
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            }],
            metadata: SessionMetadata::default(),
            content_hash: "original-fingerprint".into(),
        };
        SelectedSession {
            match_data: SessionMatch {
                session_id: "source-id".into(),
                path: session.path.clone(),
                score: 0.9,
                snippet: None,
                content_hash: None,
                project: None,
                timestamp: None,
            },
            quality: QualityScorer::with_defaults().score(&session),
            session,
            confirmed: true,
            evidence_hashes: None,
        }
    }

    #[test]
    fn a_later_alias_can_exclude_or_prioritize_the_whole_export() {
        let root = tempfile::tempdir().unwrap();
        let mut wizard =
            configured(root.path()).with_source_marks(super::super::GuidedSourceMarks {
                excluded: ["skip-id".into()].into(),
                exemplary: ["expert-id".into()].into(),
            });
        wizard.config.max_sessions = 2;
        let hit = |id: &str, path: &str| {
            let mut hit = source().match_data;
            hit.session_id = id.into();
            hit.path = path.into();
            hit
        };
        wizard.set_session_results(vec![
            hit("apparently-ordinary", "/ignored"),
            hit("ordinary", "/ordinary"),
            hit("duplicate", "/ordinary"),
            hit("alternate", "/preferred"),
            hit("skip-id", "/ignored"),
            hit("expert-id", "/preferred"),
        ]);
        let WizardState::SessionSelection { results, .. } = wizard.state() else {
            panic!("expected source selection")
        };
        assert_eq!(
            results
                .iter()
                .map(|hit| hit.session_id.as_str())
                .collect::<Vec<_>>(),
            ["expert-id", "ordinary"]
        );
    }

    #[test]
    fn source_marks_filter_aliases_and_keep_selected_paths_after_migration() {
        let root = tempfile::tempdir().unwrap();
        let mut wizard = configured(root.path());
        let ordinary = source().match_data;
        let mut preferred = ordinary.clone();
        preferred.session_id = "preferred-alias".into();
        preferred.path = "/source/preferred.jsonl".into();
        let mut excluded = ordinary.clone();
        excluded.session_id = "positive-search-alias".into();
        excluded.path = "/source/failure.jsonl".into();
        wizard.config.max_sessions = 3;
        wizard.set_session_results(vec![ordinary.clone(), excluded.clone(), preferred.clone()]);
        wizard.toggle_session(0);
        wizard.toggle_session(1);
        let marks = super::super::GuidedSourceMarks {
            exemplary: ["preferred".to_string(), "positive-search-alias".to_string()].into(),
            excluded: ["failure".to_string(), "hydrated-id".to_string()].into(),
        };
        let mut migrated = wizard.with_source_marks(marks);
        let WizardState::SessionSelection {
            results, selected, ..
        } = migrated.state()
        else {
            panic!()
        };
        assert_eq!(
            results.iter().map(|hit| &hit.path).collect::<Vec<_>>(),
            [&preferred.path, &ordinary.path]
        );
        assert_eq!(selected.iter().copied().collect::<Vec<_>>(), [1]);
        assert_eq!(migrated.search_limit(), 5);
        let mut hydrated = source();
        hydrated.session.id = "hydrated-id".into();
        assert!(migrated.confirm_sessions(vec![hydrated]).is_err());
        assert!(matches!(
            migrated.state(),
            WizardState::SessionSelection { .. }
        ));
    }

    #[test]
    fn pause_and_resume_preserve_moves_review_queue_options_and_output_identity() {
        let root = tempfile::tempdir().unwrap();
        let mut wizard = configured(root.path());
        let id = wizard.checkpoint().id.clone();
        wizard.confirm_sessions(vec![source()]).unwrap();
        wizard.save_checkpoint().unwrap();
        let raw =
            std::fs::read_to_string(root.path().join("checkpoints").join(format!("{id}.json")))
                .unwrap();
        assert!(!raw.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
        let reviewed = CognitiveMove {
            id: "reviewed-rule".into(),
            tag: CognitiveMoveTag::InnerTruth,
            description: "Publish only validated packages.".into(),
            evidence: MoveEvidence {
                source_hash: None,
                session_id: "source-id".into(),
                message_indices: vec![0],
                excerpt: "Validate before publishing.".into(),
                notes: None,
            },
            confidence: 0.7,
            reviewed: false,
            decision: None,
        };
        wizard.add_move(reviewed.clone());
        wizard.add_move(CognitiveMove {
            id: "deferred-rule".into(),
            description: "Apply this workflow to other package registries.".into(),
            ..reviewed
        });
        wizard.finish_extraction().unwrap();
        wizard.review_move(MoveDecision::Accept).unwrap();
        assert!(wizard.next_flagged_move());
        wizard.review_move(MoveDecision::NeedsEvidence).unwrap();
        let paused = wizard.pause("test pause").unwrap();
        assert!(
            matches!(paused, WizardOutput::Cancelled { checkpoint_id:Some(ref saved), .. } if saved == &id)
        );
        assert!(matches!(
            wizard.state(),
            WizardState::ThirdAlternativeGuard { .. }
        ));

        let envelope = Checkpoint::load(root.path(), &id).unwrap().unwrap();
        let saved = PersistedWizard::load(&envelope).unwrap();
        assert_eq!(saved.config.min_confidence, 0.9);
        assert_eq!(saved.config.output_dir, root.path().join("published"));
        assert_eq!(saved.context["original"], "settings");
        assert_eq!(saved.uncertainties.len(), 1);
        assert_eq!(saved.uncertainties[0].pattern_candidate.id, "deferred-rule");
        let mut resumed = BrennerWizard::resume_saved(saved, root.path().to_path_buf()).unwrap();
        assert_eq!(resumed.checkpoint().id, id);
        assert_eq!(resumed.uncertainty_queue().unwrap().list(None).len(), 1);
        resumed.finish_guard().unwrap();
        let result = resumed.complete_configured().unwrap();
        match result {
            WizardOutput::Success {
                skill_path,
                calibration_path,
                draft,
                ..
            } => {
                assert_eq!(skill_path, root.path().join("published/SKILL.md"));
                assert_eq!(
                    calibration_path,
                    root.path().join("published/calibration.md")
                );
                assert_eq!(draft.name, "Reviewed deployment");
                assert_eq!(
                    draft
                        .rules
                        .iter()
                        .map(|rule| rule.id.as_str())
                        .collect::<Vec<_>>(),
                    ["reviewed-rule"]
                );
                assert_eq!(
                    draft.calibration,
                    ["Needs more evidence: Apply this workflow to other package registries."]
                );
            }
            other => panic!("expected successful draft: {other:?}"),
        }
        let completed =
            PersistedWizard::load(&Checkpoint::load(root.path(), &id).unwrap().unwrap()).unwrap();
        assert!(matches!(
            completed.checkpoint.state,
            WizardState::Complete { .. }
        ));
    }

    #[test]
    fn corrupted_or_legacy_guided_checkpoints_do_not_restart() {
        let root = tempfile::tempdir().unwrap();
        let wizard = configured(root.path());
        let mut envelope = Checkpoint::load(root.path(), &wizard.checkpoint().id)
            .unwrap()
            .unwrap();
        let damaged = envelope
            .get_state("wizard_snapshot")
            .unwrap()
            .replace("original", "tampered");
        envelope.set_state("wizard_snapshot", damaged);
        assert!(
            PersistedWizard::load(&envelope)
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
        let legacy = Checkpoint::new("legacy-wizard", "wizard");
        assert!(
            PersistedWizard::load(&legacy)
                .unwrap_err()
                .to_string()
                .contains("no saved state")
        );
        let original = Checkpoint::load(root.path(), &wizard.checkpoint().id)
            .unwrap()
            .unwrap();
        let mut future = PersistedWizard::load(&original).unwrap();
        future.format_version += 1;
        assert!(future.save(root.path()).is_err());
        assert!(
            PersistedWizard::load(
                &Checkpoint::load(root.path(), &wizard.checkpoint().id)
                    .unwrap()
                    .unwrap()
            )
            .is_ok()
        );
    }

    #[test]
    fn malformed_cursors_cannot_replace_a_valid_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let wizard = configured(root.path());
        let envelope = Checkpoint::load(root.path(), &wizard.checkpoint().id)
            .unwrap()
            .unwrap();
        let mut saved = PersistedWizard::load(&envelope).unwrap();
        saved.checkpoint.state = WizardState::MoveExtraction {
            sessions: Vec::new(),
            moves: Vec::new(),
            current_session_idx: 4,
        };
        assert!(saved.save(root.path()).is_err());
        let retained = PersistedWizard::load(
            &Checkpoint::load(root.path(), &wizard.checkpoint().id)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            retained.checkpoint.state,
            WizardState::SessionSelection { .. }
        ));
    }
}
