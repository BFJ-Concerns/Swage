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
    #[serde(default, with = "served_model")]
    pub model: Option<Box<ModelEndpointConfig>>,
    pub preset: Option<GenerationPresetConfig>,
    pub effort: Option<ResolvedEffort>,
    pub prompt: Option<VariantDecision>,
    /// Where the child's model came from. Absent on a selection made before
    /// the record said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<DelegatedModelSource>,
    /// The configuration whose provider serves `model`: the conversation's
    /// for a child on its conversation's model, else the child's own.
    /// Absent where the record said nothing, which reads as the child's own.
    /// The provider's endpoint itself is not kept here, since its address
    /// can carry credentials; it is read from this configuration when used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_scope: Option<ModelProviderScope>,
}

/// A topic and agent whose resolved configuration names a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProviderScope {
    pub topic_id: uuid::Uuid,
    pub agent_id: String,
}

/// Where a delegated child's model came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegatedModelSource {
    /// A model a person named for the work: the task definition's, or the
    /// child agent's own.
    Named,
    /// The Light work model, for work marked light.
    LightWork,
    /// The model of the conversation that set the work going.
    Conversation,
    /// The Default, for work that belongs to no conversation.
    Default,
}

impl DelegatedSelection {
    pub(crate) fn mask_content(&mut self, secrets: &[String]) -> bool {
        let mut changed = false;
        if let Some(preset) = &mut self.preset {
            for sequence in &mut preset.stop_sequences {
                changed |= mask_record_text(sequence, secrets);
            }
            if let Some(metadata) = &mut preset.metadata {
                changed |= mask_answer(metadata, secrets, &Default::default());
            }
        }
        if let Some(note) = self.effort.as_mut().and_then(|effort| effort.note.as_mut()) {
            changed |= mask_record_text(note, secrets);
        }
        changed
    }
}

/// The model as it was served, what its listing declared included. A row
/// written to the configuration leaves the listing out, since the listing is
/// saved apart; a child's snapshot keeps it, so a later turn of the child is
/// served the model as it was chosen.
mod served_model {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use swage_config::{ListedCapabilities, ModelEndpointConfig};

    #[derive(Serialize)]
    struct Written<'a> {
        #[serde(flatten)]
        row: &'a ModelEndpointConfig,
        #[serde(skip_serializing_if = "nothing_listed")]
        listed: &'a ListedCapabilities,
    }

    // serde hands `skip_serializing_if` the field by reference.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn nothing_listed(listed: &&ListedCapabilities) -> bool {
        listed.is_empty()
    }

    #[derive(Deserialize)]
    struct Read {
        #[serde(flatten)]
        row: ModelEndpointConfig,
        #[serde(default)]
        listed: ListedCapabilities,
    }

    pub(super) fn serialize<S: Serializer>(
        model: &Option<Box<ModelEndpointConfig>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        model
            .as_deref()
            .map(|row| Written {
                row,
                listed: &row.listed,
            })
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Box<ModelEndpointConfig>>, D::Error> {
        Ok(
            Option::<Read>::deserialize(deserializer)?.map(|Read { mut row, listed }| {
                row.listed = listed;
                Box::new(row)
            }),
        )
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

#[cfg(test)]
mod tests {
    use super::*;
    use swage_config::ListedCapabilities;

    #[test]
    fn a_snapshot_keeps_what_the_model_s_listing_declared() {
        let selection = DelegatedSelection {
            provider_scope: None,
            model_source: None,
            model_key: "local/vision".into(),
            model_id: "vision".into(),
            model: Some(Box::new(ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "vision".into(),
                listed: ListedCapabilities {
                    output_limit: Some(4096),
                    supports_tools: Some(false),
                    ..ListedCapabilities::default()
                },
                ..ModelEndpointConfig::default()
            })),
            preset: None,
            effort: None,
            prompt: None,
        };

        let stored = serde_json::to_string(&selection).unwrap();
        let restored: DelegatedSelection = serde_json::from_str(&stored).unwrap();

        assert_eq!(restored, selection);
    }
}
