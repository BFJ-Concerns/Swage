//! Variant selection — the runtime half of the experimentation seam.
//!
//! Where a behaviour could be done more than one way, the alternatives are
//! registered as variants behind a stable surface. A session's first use of
//! a location selects and records its variant; later uses serve that record.
//! Selection honours the configuration seam that already exists
//! (`ExperimentationConfig`: the global kill switch, per-location
//! enablement, forced variants) and records every decision to the audit
//! trail, so any run can be reconstructed — which variant served it and
//! why.
//!
//! Blinding is the contract: the variant id appears in the audit record and
//! nowhere else. No user-facing or model-facing surface may branch on it or
//! display it; forcing a variant through config is the deliberate
//! unblinding step.
//!
//! The first location is context assembly (`context.assembly`). A new
//! session-scoped location is a location-id constant and a
//! `select_session_value` call at the choice point, given the asking turn's
//! configuration and each variant's name with its value. A delegated task draws
//! once at delegation through `select_variant` and `record_selection`.
//! Neither path needs new tables or config shapes.

use uuid::Uuid;

use swage_config::model::ExperimentationConfig;

use crate::state::AppState;

/// The context-assembly choice point: which named assembly composes a turn.
pub const LOCATION_CONTEXT_ASSEMBLY: &str = "context.assembly";

/// The working-norms choice point: which norms text a bare-proxy model's
/// session receives for its family. The authored default serves until
/// alternatives register; every draw is recorded like any location's.
pub const LOCATION_WORKING_NORMS: &str = "context.working_norms";
pub const LOCATION_TASK_PROMPT: &str = "task.prompt";

/// How much of a session's reference material its turns quote whole in
/// context, the rest being read with `material_read`. The authored limits
/// (`crate::material::MaterialQuoting::AUTHORED`) are the first variant.
pub const LOCATION_MATERIAL_QUOTING: &str = "context.material_quoting";

/// Whether a conversation keeps what its requests opened with
/// (`crate::turn::opening`). The first variant keeps it as it was first sent
/// and tells the model of a change after the conversation so far; the other
/// builds it again for each turn, with the change in its place, and so has
/// the provider read the whole conversation again. It is served only once the
/// location is configured ([`only_once_configured`]).
pub const LOCATION_CONTEXT_OPENING: &str = "context.opening";

/// Which tools a session sees whole, independent of how its text is assembled.
pub const LOCATION_TOOL_OFFER: &str = "context.tool_offer";

/// The closing-account request: the text that asks the model for a final
/// account when its last round after tool rounds returns none. The authored
/// default (`swage_agent::closing_account::CLOSING_ACCOUNT_REQUEST`) is the
/// first variant; a second sets `AgentConfig::closing_account_request`.
pub const LOCATION_CLOSING_ACCOUNT_REQUEST: &str = "turn.closing_account_request";

/// How far a model's earlier reasoning is sent back where the model sets
/// nothing of its own: the authored default, its provider's default, is the
/// first variant, and an alternative names a reach in its place. A model's
/// own setting is the person's choice and always wins over a draw.
pub const LOCATION_REASONING_REPLAY_DEFAULT: &str = "turn.reasoning_replay_default";

/// How many of the most recent tool-result images a model that reads images
/// is sent as images, where the configuration sets no count of its own: the
/// authored count (`swage_core::AUTHORED_RECENT_RESULT_IMAGES`) is the first
/// variant, and an alternative names a count in its place. A configured
/// count is the person's choice and always wins over a draw.
pub const LOCATION_RECENT_RESULT_IMAGES: &str = "turn.recent_result_images";

/// Whether a model is asked for short replies where the model sets nothing
/// of its own: the authored default, what is known of the model on its
/// endpoint, is the first variant, and an alternative names an answer in
/// its place. A model's own setting is the person's choice and always wins
/// over a draw.
pub const LOCATION_SHORT_REPLIES_DEFAULT: &str = "turn.short_replies_default";

/// The request that shows an agent the questions it left open as it finishes.
/// Drawn when a session first gets one, so a session whose agents leave
/// nothing open holds no selection. The authored text is the first variant.
pub const LOCATION_OPEN_QUESTIONS_REQUEST: &str = "turn.open_questions_request";

/// The memory curator's prompt: the instructions every curation pass runs
/// under. The authored default is the first variant.
pub const LOCATION_MEMORY_CURATOR_PROMPT: &str = "prompts.memory_curator";

/// The succession summariser's instruction: the text the hand-over notes
/// are written under when a session's history outgrows its room or keeps
/// hitting walls. Drawn when a summary is first asked for, never before, so
/// a session that never summarises holds no selection. The authored default
/// is the first variant.
pub const LOCATION_SUCCESSION_SUMMARY_PROMPT: &str = "prompts.succession_summary";

/// The delivered-material frame: the wording around material nobody in the
/// conversation wrote — a delegated agent's result, a platform notice — when
/// it reaches the model. The authored frame is the first variant; a session
/// draws once, and its history rebuild, its agent's immediate results and its
/// result read-backs all serve the drawn frame.
pub const LOCATION_DELIVERED_MATERIAL_FRAME: &str = "prompts.delivered_material_frame";

/// What a model is told in the requests that find out what it does
/// (`crate::settings::model_check`), drawn once for each check. The authored
/// wording is the first variant.
pub const LOCATION_MODEL_CHECK_PROMPT: &str = "prompts.model_check";

/// The registered delivered-material frames, by variant name.
fn delivered_material_frames() -> [(&'static str, swage_core::DeliveredMaterialFrame); 1] {
    [("authored", swage_core::DeliveredMaterialFrame::authored())]
}

/// Select and record the delivered-material frame a session's turn serves,
/// under the turn's own experimentation configuration.
pub async fn select_delivered_material_frame(
    state: &AppState,
    config: &ExperimentationConfig,
    session_id: Uuid,
    turn_id: Option<Uuid>,
) -> Result<swage_core::DeliveredMaterialFrame, VariantSelectionError> {
    select_session_value(
        state,
        config,
        LOCATION_DELIVERED_MATERIAL_FRAME,
        &delivered_material_frames(),
        session_id,
        turn_id,
    )
    .await
}

/// The delivered-material frame a session's turns already serve, read from
/// its recorded choice without drawing. A session with no choice recorded —
/// a delegated child's, which draws none — serves the authored frame, as one
/// whose record cannot be read does.
pub async fn served_delivered_material_frame(
    state: &AppState,
    session_id: Uuid,
) -> swage_core::DeliveredMaterialFrame {
    let frames = delivered_material_frames();
    match recorded_session_variant(
        state.storage.as_ref(),
        LOCATION_DELIVERED_MATERIAL_FRAME,
        session_id,
    )
    .await
    {
        Ok(Some(decision)) => value_of(&frames, &decision.variant),
        Ok(None) | Err(RecordUnavailable) => frames[0].1.clone(),
    }
}

/// Serve a session's value at one location: the value registered under its
/// recorded choice, or under a first-use draw made with `config` — the
/// configuration of the turn that asks, its topic's switches and pins
/// included. `variants` lists each registered name with its value, the
/// authored default first; a choice naming none of them serves the default.
pub async fn select_session_value<T: Clone>(
    state: &AppState,
    config: &ExperimentationConfig,
    location_id: &str,
    variants: &[(&str, T)],
    session_id: Uuid,
    turn_id: Option<Uuid>,
) -> Result<T, VariantSelectionError> {
    let names: Vec<&str> = variants.iter().map(|(name, _)| *name).collect();
    let decision = select_session_variant(
        state,
        config,
        location_id,
        &names,
        names[0],
        session_id,
        turn_id,
    )
    .await?;
    Ok(value_of(variants, &decision.variant))
}

/// Serve one piece of work that belongs to no session its own value at a
/// location, drawn and recorded for it alone. `caused_by` names the session
/// that set it off, where one did. `variants` is as
/// [`select_session_value`]'s; a draw that cannot be recorded is not used.
pub async fn select_value_once<T: Clone>(
    state: &AppState,
    config: &ExperimentationConfig,
    location_id: &str,
    variants: &[(&str, T)],
    caused_by: Option<Uuid>,
) -> Result<T, VariantSelectionError> {
    let names: Vec<&str> = variants.iter().map(|(name, _)| *name).collect();
    let decision = select_variant(config, location_id, &names, names[0], Uuid::new_v4())?;
    if let Err(error) = record_selection(state, location_id, &decision, caused_by, None).await {
        tracing::error!(%error, location_id, "variant record unavailable; serving the default");
        return Ok(variants[0].1.clone());
    }
    Ok(value_of(variants, &decision.variant))
}

/// The variants drawn from at a location whose alternatives would do a person
/// harm by turning up unasked: the first alone until the configuration has
/// an entry for the location.
pub fn only_once_configured<'a, T>(
    config: &ExperimentationConfig,
    location_id: &str,
    variants: &'a [T],
) -> &'a [T] {
    if config.locations.contains_key(location_id) {
        variants
    } else {
        &variants[..1]
    }
}

fn value_of<T: Clone>(variants: &[(&str, T)], name: &str) -> T {
    variants
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .unwrap_or(&variants[0])
        .1
        .clone()
}

pub use swage_storage::{SelectionReason, VariantDecision};

/// A forced variant names no candidate registered at its choice point.
#[derive(Debug, thiserror::Error)]
#[error(
    "experimentation location '{location_id}' forced unknown variant '{forced_variant}'; available variants: {available_variants:?}"
)]
pub struct VariantSelectionError {
    pub location_id: String,
    pub forced_variant: String,
    pub available_variants: Vec<String>,
}

/// Select the variant that serves one use of a location.
///
/// `registered` lists the alternatives (the default may be among them);
/// `default` is what serves when experimentation cannot or need not choose.
/// The draw is seeded by `draw_seed` and the location; session-scoped callers
/// use the session id, so a recorded decision is reproducible from the audit
/// trail alone.
pub fn select_variant(
    config: &ExperimentationConfig,
    location_id: &str,
    registered: &[&str],
    default: &str,
    draw_seed: Uuid,
) -> Result<VariantDecision, VariantSelectionError> {
    if !config.is_enabled_for(location_id) {
        return Ok(VariantDecision {
            variant: default.to_owned(),
            reason: SelectionReason::Disabled,
        });
    }

    // The candidate pool is the registered variants plus the default.
    let mut pool: Vec<&str> = Vec::with_capacity(registered.len() + 1);
    if !registered.contains(&default) {
        pool.push(default);
    }
    pool.extend_from_slice(registered);

    if let Some(forced) = config.forced_variant_for(location_id) {
        if !pool.contains(&forced) {
            return Err(VariantSelectionError {
                location_id: location_id.to_owned(),
                forced_variant: forced.to_owned(),
                available_variants: pool.iter().map(|variant| (*variant).to_owned()).collect(),
            });
        }
        return Ok(VariantDecision {
            variant: forced.to_owned(),
            reason: SelectionReason::Forced,
        });
    }

    if pool.len() < 2 {
        return Ok(VariantDecision {
            variant: default.to_owned(),
            reason: SelectionReason::DefaultOnly,
        });
    }

    // Uniform draw from the caller-supplied id and the location together:
    // deterministic given both, unbiased across seeds, and independent
    // between locations, so two locations with pools of one size do not
    // always move together. Allocation strategy (bandits) is a deliberate
    // later replacement for this one line.
    let index = (draw_value(draw_seed, location_id) % pool.len() as u128) as usize;
    Ok(VariantDecision {
        variant: pool[index].to_owned(),
        reason: SelectionReason::Drawn,
    })
}

/// The number a draw at `location_id` takes for `draw_seed`. The SHA-256
/// digest spreads the draw evenly and guards nothing, so it stays SHA-256.
fn draw_value(draw_seed: Uuid, location_id: &str) -> u128 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(draw_seed.as_bytes())
        .chain_update(location_id.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(bytes)
}

/// Serve a session's recorded choice, or draw and record its first use.
/// Configuration changes bind only when a session first uses the location.
/// A failed lookup or write serves the default without an unrecorded draw.
pub async fn select_session_variant(
    state: &AppState,
    config: &ExperimentationConfig,
    location_id: &str,
    registered: &[&str],
    default: &str,
    session_id: Uuid,
    turn_id: Option<Uuid>,
) -> Result<VariantDecision, VariantSelectionError> {
    select_stored_session_variant(
        state.storage.as_ref(),
        config,
        location_id,
        registered,
        default,
        session_id,
        turn_id,
    )
    .await
}

pub(crate) async fn select_stored_session_variant(
    storage: &dyn swage_storage::store::Storage,
    config: &ExperimentationConfig,
    location_id: &str,
    registered: &[&str],
    default: &str,
    session_id: Uuid,
    turn_id: Option<Uuid>,
) -> Result<VariantDecision, VariantSelectionError> {
    let fallback = || VariantDecision {
        variant: default.to_owned(),
        reason: SelectionReason::RecordUnavailable,
    };
    match recorded_session_variant(storage, location_id, session_id).await {
        Ok(Some(decision)) => return Ok(decision),
        Ok(None) => {}
        Err(RecordUnavailable) => return Ok(fallback()),
    }
    let decision = select_variant(config, location_id, registered, default, session_id)?;
    let context = SelectionContext {
        session_id: Some(session_id),
        turn_id,
        call_id: None,
    };
    if let Err(error) = record_selection_in(storage, location_id, &decision, context).await {
        tracing::error!(%error, location_id, "session variant record unavailable; serving the default");
        return Ok(fallback());
    }
    Ok(decision)
}

/// A session's recorded choice could not be looked up or read.
struct RecordUnavailable;

/// The choice a session recorded at a location, if it has made one.
async fn recorded_session_variant(
    storage: &dyn swage_storage::store::Storage,
    location_id: &str,
    session_id: Uuid,
) -> Result<Option<VariantDecision>, RecordUnavailable> {
    let events = match storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            session_id: Some(session_id),
            entity_kind: Some("experiment_location".to_owned()),
            entity_id: Some(location_id.to_owned()),
            event_kind: Some("variant_selected".to_owned()),
            limit: 1,
            ..Default::default()
        })
        .await
    {
        Ok(events) => events,
        Err(error) => {
            tracing::error!(%error, location_id, "session variant lookup unavailable; serving the default");
            return Err(RecordUnavailable);
        }
    };
    let Some(event) = events.first() else {
        return Ok(None);
    };
    match (
        event
            .metadata
            .get("variant")
            .and_then(serde_json::Value::as_str),
        serde_json::from_value::<SelectionReason>(event.metadata["reason"].clone()),
    ) {
        (Some(variant), Ok(reason)) => Ok(Some(VariantDecision {
            variant: variant.to_owned(),
            reason,
        })),
        _ => {
            tracing::error!(
                location_id,
                "session variant record unreadable; serving the default"
            );
            Err(RecordUnavailable)
        }
    }
}

/// Record a selection to the audit trail. Every decision is recorded — the
/// disabled and default-only cases included, because "experimentation did
/// not run here" is itself something a later reader needs to know.
///
/// The record is a precondition of using the variant, not a courtesy after
/// it: an unrecorded draw would shape behaviour invisibly, so on recording
/// failure the caller must not use the drawn variant — fall back to the
/// default (and if even that fallback cannot be recorded, proceed with the
/// default: the default is what serves when experimentation cannot run, and
/// its use is reconstructable from the absence of a record).
pub async fn record_selection(
    state: &AppState,
    location_id: &str,
    decision: &VariantDecision,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
) -> Result<(), swage_core::StorageError> {
    record_selection_in(
        state.storage.as_ref(),
        location_id,
        decision,
        SelectionContext {
            session_id,
            turn_id,
            call_id: None,
        },
    )
    .await
}

/// What a draw was made for, as its record keeps it: the conversation and
/// turn it serves, or the single call drawn for outside one.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SelectionContext {
    pub(crate) session_id: Option<Uuid>,
    pub(crate) turn_id: Option<Uuid>,
    pub(crate) call_id: Option<Uuid>,
}

pub(crate) async fn record_selection_in(
    storage: &dyn swage_storage::store::Storage,
    location_id: &str,
    decision: &VariantDecision,
    context: SelectionContext,
) -> Result<(), swage_core::StorageError> {
    let SelectionContext {
        session_id,
        turn_id,
        call_id,
    } = context;
    storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id,
            entity_kind: "experiment_location".to_owned(),
            entity_id: location_id.to_owned(),
            event_kind: "variant_selected".to_owned(),
            // A choice, which need not be what serves: a plugin chosen here
            // can be switched off, and [`record_not_served`] then says so.
            summary: format!(
                "location '{location_id}' chose variant '{}'",
                decision.variant
            ),
            metadata: serde_json::json!({
                "variant": decision.variant,
                "reason": decision.reason,
                "turn_id": turn_id,
                "call_id": call_id,
            }),
        })
        .await
        .map(|_| ())
}

/// The event that says a location's chosen variant did not serve.
pub(crate) const NOT_SERVED: &str = "variant_not_served";
/// The event that says a chosen variant serves again after it could not.
pub(crate) const SERVED_AGAIN: &str = "variant_served_again";

/// Record that the variant chosen at a location did not serve, why, and
/// what served in its place where something did. The choice's own record
/// stands, since the variant serves again once it can.
pub(crate) async fn record_not_served(
    storage: &dyn swage_storage::store::Storage,
    location_id: &str,
    variant: &str,
    served_by: Option<&str>,
    reason: &str,
    context: SelectionContext,
) -> Result<(), swage_core::StorageError> {
    let served = served_by.map_or_else(
        || "nothing served in its place".to_owned(),
        |served_by| format!("served by {served_by}"),
    );
    storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: context.session_id,
            entity_kind: "experiment_location".to_owned(),
            entity_id: location_id.to_owned(),
            event_kind: NOT_SERVED.to_owned(),
            summary: format!(
                "location '{location_id}' {served}: chosen variant '{variant}' did not serve ({reason})"
            ),
            metadata: serde_json::json!({
                "variant": variant,
                "served_by": served_by,
                "reason": reason,
                "turn_id": context.turn_id,
                "call_id": context.call_id,
            }),
        })
        .await
        .map(|_| ())
}

/// Record that a chosen variant serves a session again.
pub(crate) async fn record_served_again(
    storage: &dyn swage_storage::store::Storage,
    location_id: &str,
    variant: &str,
    session_id: Uuid,
) -> Result<(), swage_core::StorageError> {
    storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session_id),
            entity_kind: "experiment_location".to_owned(),
            entity_id: location_id.to_owned(),
            event_kind: SERVED_AGAIN.to_owned(),
            summary: format!("location '{location_id}' served by chosen variant '{variant}' again"),
            metadata: serde_json::json!({ "variant": variant }),
        })
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_config::model::ExperimentLocationConfig;

    fn config_with_location(
        enabled: bool,
        location_enabled: bool,
        forced: Option<&str>,
    ) -> ExperimentationConfig {
        let mut config = ExperimentationConfig {
            enabled,
            ..Default::default()
        };
        config.locations.insert(
            LOCATION_CONTEXT_ASSEMBLY.to_owned(),
            ExperimentLocationConfig {
                enabled: location_enabled,
                forced_variant: forced.map(str::to_owned),
            },
        );
        config
    }

    #[test]
    fn kill_switch_always_yields_the_default() {
        let config = config_with_location(false, true, Some("candidate"));
        let decision = select_variant(
            &config,
            LOCATION_CONTEXT_ASSEMBLY,
            &["candidate"],
            "default",
            Uuid::new_v4(),
        )
        .expect("disabled selection should succeed");
        assert_eq!(decision.variant, "default");
        assert_eq!(decision.reason, SelectionReason::Disabled);
    }

    #[test]
    fn per_location_disable_beats_registration() {
        let config = config_with_location(true, false, None);
        let decision = select_variant(
            &config,
            LOCATION_CONTEXT_ASSEMBLY,
            &["candidate"],
            "default",
            Uuid::new_v4(),
        )
        .expect("disabled selection should succeed");
        assert_eq!(decision.reason, SelectionReason::Disabled);
    }

    #[test]
    fn unknown_forced_variant_names_location_rejection_and_available_pool() {
        let config = config_with_location(true, true, Some("typo"));
        let error = select_variant(
            &config,
            LOCATION_CONTEXT_ASSEMBLY,
            &["candidate", "other"],
            "default",
            Uuid::new_v4(),
        )
        .expect_err("unknown force must fail");

        assert_eq!(
            error.to_string(),
            "experimentation location 'context.assembly' forced unknown variant 'typo'; available variants: [\"default\", \"candidate\", \"other\"]"
        );
    }

    #[test]
    fn forced_variant_pins_the_choice() {
        let config = config_with_location(true, true, Some("candidate"));
        let decision = select_variant(
            &config,
            LOCATION_CONTEXT_ASSEMBLY,
            &["candidate", "other"],
            "default",
            Uuid::new_v4(),
        )
        .expect("registered force should succeed");
        assert_eq!(decision.variant, "candidate");
        assert_eq!(decision.reason, SelectionReason::Forced);
    }

    #[test]
    fn no_alternatives_means_default_only_not_a_draw() {
        let config = ExperimentationConfig::default();
        let decision = select_variant(
            &config,
            LOCATION_CONTEXT_ASSEMBLY,
            &[],
            "default",
            Uuid::new_v4(),
        )
        .expect("default-only selection should succeed");
        assert_eq!(decision.variant, "default");
        assert_eq!(decision.reason, SelectionReason::DefaultOnly);
    }

    #[test]
    fn draw_is_reproducible_from_its_seed() {
        let config = ExperimentationConfig::default();
        let seed = Uuid::new_v4();

        let first = select_variant(
            &config,
            LOCATION_CONTEXT_ASSEMBLY,
            &["a", "b", "c"],
            "default",
            seed,
        )
        .expect("draw should succeed");
        let second = select_variant(
            &config,
            LOCATION_CONTEXT_ASSEMBLY,
            &["a", "b", "c"],
            "default",
            seed,
        )
        .expect("draw should succeed");
        assert_eq!(
            first.variant, second.variant,
            "the same seed must reproduce the same decision"
        );
        assert_eq!(first.reason, SelectionReason::Drawn);
    }

    #[test]
    fn draw_covers_the_whole_pool_across_seeds() {
        let config = ExperimentationConfig::default();
        let mut seen = std::collections::BTreeSet::new();
        for i in 0..64u128 {
            let seed = Uuid::from_u128(i);
            let decision = select_variant(
                &config,
                LOCATION_CONTEXT_ASSEMBLY,
                &["a", "b"],
                "default",
                seed,
            )
            .expect("draw should succeed");
            seen.insert(decision.variant);
        }
        assert!(
            seen.contains("default") && seen.contains("a") && seen.contains("b"),
            "every pool member should be reachable: {seen:?}"
        );
    }

    #[test]
    fn locations_with_pools_of_one_size_draw_independently() {
        let config = ExperimentationConfig::default();
        let draw = |location: &str, seed: Uuid| {
            select_variant(&config, location, &["a"], "default", seed)
                .expect("draw should succeed")
                .variant
        };
        let differing = (0..64u128)
            .map(Uuid::from_u128)
            .filter(|seed| {
                draw(LOCATION_CONTEXT_ASSEMBLY, *seed) != draw(LOCATION_WORKING_NORMS, *seed)
            })
            .count();
        assert!(
            differing > 0,
            "one session's draws at two locations always agreed"
        );
    }
}
