use serde::{Deserialize, Serialize};
use swage_config::{GenerationPresetConfig, ModelEndpointConfig};
use swage_core::{
    ResolvedEffort,
    secret_masking::{mask_answer, mask_record_text},
};

/// The creation-time model, generation settings and prompt variant of a
/// delegated child. A named child keeps this selection across turns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DelegatedSelection {
    pub model_key: String,
    pub model_id: String,
    // Boxed: a whole model entry, carried by every session record.
    pub model: Option<Box<ModelEndpointConfig>>,
    pub preset: Option<GenerationPresetConfig>,
    pub effort: Option<ResolvedEffort>,
    pub prompt: Option<VariantDecision>,
}

impl DelegatedSelection {
    pub(crate) fn mask_content(&mut self, secrets: &[String]) {
        if let Some(preset) = &mut self.preset {
            for sequence in &mut preset.stop_sequences {
                mask_record_text(sequence, secrets);
            }
            if let Some(metadata) = &mut preset.metadata {
                mask_answer(metadata, secrets, &Default::default());
            }
        }
        if let Some(note) = self.effort.as_mut().and_then(|effort| effort.note.as_mut()) {
            mask_record_text(note, secrets);
        }
    }
}

/// The outcome of one variant selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariantDecision {
    pub variant: String,
    pub reason: SelectionReason,
}

/// Why a variant serves. The reasons describe the decision in the audit trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionReason {
    /// Experimentation is off (globally or for this location); the default serves.
    Disabled,
    /// The draw could not be recorded, so the default serves.
    RecordUnavailable,
    /// The operator pinned this variant for the location.
    Forced,
    /// Drawn from the registered variants.
    Drawn,
    /// Nothing to choose between; no alternative variants are registered.
    DefaultOnly,
}
