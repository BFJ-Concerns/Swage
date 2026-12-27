//! What a caller submits for a turn, and how its attachments are admitted,
//! stored, and shown to the model.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: the submitted input's contract — the text and the
//! attachments beside it — admitted against the effective model's provider
//! before anything is persisted, recorded verbatim in the wire
//! representation, and rendered as the model-facing content parts. A turn
//! on the conversation's own model or a requested one admits through
//! `resolve_turn_model_and_attachments`; a workflow call's turn, whose model
//! its admission already settled, admits its attachments through
//! `admit_attachments` alone.

use swage_protocol::plugin::ReplyControlRequest;
use swage_storage::MessageOrigin;

use super::{
    AppState, ContentPart, GatewayError, HandedOn, HandedWork, MessageAttachment, Uuid,
    apply_dispatch_bounds, apply_dispatch_task_bounds, apply_task_definition,
    apply_workflow_call_tools, conversation_model_config, load_agent_config,
    resolve_offered_model_key,
};

/// What a caller submits for one turn: the message text, the content parts
/// sent beside it, and who composed it. Every turn entry point takes this; a
/// `String` converts as a person's own message, so a text-only caller passes
/// its text unchanged, and a platform path names its origin with
/// [`TurnInput::with_origin`] so the recorded row says a person did not type it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnInput {
    /// Correlates this send with its client's optimistic row.
    pub client_id: Option<Uuid>,
    /// Local turn id named by a person's explicit retry.
    pub(crate) retry_of: Option<Uuid>,
    /// The instructions the session's agent works under for this turn, in
    /// place of the ones its definition holds; the rest of the definition
    /// — its tools, its model — stands. Set only by a plugin's turn that
    /// names its own (`swage.runTurn`).
    pub instructions: Option<String>,
    pub text: String,
    pub attachments: Vec<MessageAttachment>,
    pub origin: MessageOrigin,
    /// Where a direct turn's reply goes, kept before the first tool call.
    pub(crate) delivery_targets: Vec<serde_json::Value>,
    /// The asking turn whose Stop still counts until admission.
    pub(crate) resume_from: Option<Uuid>,
    /// What a plugin's reply control asked of the reply it started, for
    /// that plugin's hooks, slots and steps in this turn.
    pub(crate) reply_request: Option<Box<ReplyControlRequest>>,
    /// Selected by the host caller for this reply alone.
    pub(crate) step_failure_plan: Option<crate::turn_graph::steps::StepFailurePlan>,
    /// The turn serves a pass that settles after it, so the turn keeps its
    /// hooks at `turn_end` here and the pass tells them once its ending is
    /// final.
    pub(crate) held_turn_end: Option<crate::turn::HeldTurnEnd>,
    /// The catalogue key a person chose for the conversation with this
    /// message. The turn records it as the conversation's model once it
    /// holds the session, so a Stop reaches the message while the choice
    /// waits, and a choice the catalogue no longer offers by that key
    /// refuses the turn.
    pub(crate) model_choice: Option<String>,
    /// Where the turn's model comes from.
    pub(crate) model_from: crate::turn::ModelFrom,
    /// Skills the person's message named, activated by this turn once its
    /// admission has let the message through.
    pub(crate) skill_names: Vec<String>,
}

impl Default for TurnInput {
    fn default() -> Self {
        Self::text("")
    }
}

impl TurnInput {
    pub fn text(text: impl Into<String>) -> Self {
        Self::with_attachments(text, Vec::new())
    }

    pub fn with_attachments(text: impl Into<String>, attachments: Vec<MessageAttachment>) -> Self {
        Self {
            client_id: None,
            retry_of: None,
            instructions: None,
            text: text.into(),
            attachments,
            origin: MessageOrigin::User,
            delivery_targets: Vec::new(),
            resume_from: None,
            reply_request: None,
            step_failure_plan: None,
            held_turn_end: None,
            model_choice: None,
            model_from: crate::turn::ModelFrom::Session,
            skill_names: Vec::new(),
        }
    }

    /// Activate `skill_names` in the turn that admits this message.
    pub(crate) fn with_skill_names(mut self, skill_names: Vec<String>) -> Self {
        self.skill_names = skill_names;
        self
    }

    pub(crate) fn with_retry_of(mut self, retry_of: Option<Uuid>) -> Self {
        self.retry_of = retry_of;
        self
    }

    pub fn with_client_id(mut self, client_id: Option<Uuid>) -> Self {
        self.client_id = client_id;
        self
    }

    /// Make `model_choice` the conversation's model as this message's turn
    /// starts.
    pub(crate) fn with_model_choice(mut self, model_choice: Option<String>) -> Self {
        self.model_choice = model_choice;
        self
    }

    /// Take this turn's model from `model_from`.
    pub(crate) fn with_model_from(mut self, model_from: crate::turn::ModelFrom) -> Self {
        self.model_from = model_from;
        self
    }

    /// Run this turn under `instructions` in place of the agent
    /// definition's own.
    pub fn with_instructions(mut self, instructions: Option<String>) -> Self {
        self.instructions = instructions;
        self
    }

    /// Hand a plugin's reply-control request to the plugin's own hooks,
    /// slots and steps in the turn.
    pub(crate) fn with_reply_request(mut self, request: ReplyControlRequest) -> Self {
        self.reply_request = Some(Box::new(request));
        self
    }

    /// Keep this turn's hooks at `turn_end` in `held`, for the pass it
    /// serves to tell ([`crate::turn::HeldTurnEnd::tell`]) in place of the
    /// turn.
    pub(crate) fn with_turn_end_held(mut self, held: crate::turn::HeldTurnEnd) -> Self {
        self.held_turn_end = Some(held);
        self
    }

    /// Name the platform path that composed this input — a schedule's brief,
    /// a workflow's prompt — so the stored message and every open view carry
    /// the fact. A person's own message keeps the default.
    pub fn with_origin(mut self, origin: MessageOrigin) -> Self {
        self.origin = origin;
        self
    }
}

impl From<String> for TurnInput {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl From<&str> for TurnInput {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

/// The content parts a stored message carries, parsed against the wire
/// contract. Storage keeps attachments as opaque JSON; a value outside the
/// contract is a corrupt record and is refused loudly here, never dropped.
pub(crate) fn message_attachments(
    stored: &[serde_json::Value],
) -> Result<Vec<MessageAttachment>, GatewayError> {
    stored
        .iter()
        .map(|value| {
            serde_json::from_value(value.clone()).map_err(|error| {
                GatewayError::Storage(swage_core::StorageError::Corruption {
                    message: format!("message attachment outside the wire contract: {error}"),
                })
            })
        })
        .collect()
}

/// The attachment values as storage records them: the wire representation
/// verbatim, so the stored row and the client contract never disagree.
pub(crate) fn attachment_records(attachments: &[MessageAttachment]) -> Vec<serde_json::Value> {
    attachments
        .iter()
        .map(|attachment| serde_json::to_value(attachment).expect("attachments serialise"))
        .collect()
}

/// The model-facing content parts for a submitted message: the text first,
/// then one part per attachment in submission order.
pub(crate) fn content_parts(text: String, attachments: &[MessageAttachment]) -> Vec<ContentPart> {
    let mut parts = Vec::with_capacity(1 + attachments.len());
    parts.push(ContentPart::Text { text });
    parts.extend(attachments.iter().map(|attachment| match attachment {
        MessageAttachment::ImageUrl { url } => ContentPart::ImageUrl { url: url.clone() },
    }));
    parts
}

/// Why an attachment was refused, with the scheme when the operator's rule refused it.
#[derive(Debug)]
pub(crate) struct AttachmentRefusal {
    reason: String,
    refused_scheme: Option<String>,
}

impl From<AttachmentRefusal> for GatewayError {
    fn from(refusal: AttachmentRefusal) -> Self {
        Self::ValidationError(refusal.reason)
    }
}

/// Admit each image reference against the operator's policy before checking
/// whether the selected provider can consume it. Nothing is persisted yet.
pub(crate) fn check_attachment_support(
    capabilities: &crate::capabilities::WorkflowCapabilities,
    policy: &swage_config::AttachmentsConfig,
    attachments: &[MessageAttachment],
) -> Result<(), AttachmentRefusal> {
    // Every reference meets the scheme policy before any meets the provider,
    // so a refused scheme is the refusal given, and audited, wherever it sits.
    for MessageAttachment::ImageUrl { url } in attachments {
        let scheme = url.split_once(':').map(|(scheme, _)| scheme);
        if !scheme.is_some_and(|scheme| {
            policy
                .accepted_schemes
                .iter()
                .any(|accepted| accepted.eq_ignore_ascii_case(scheme))
        }) {
            let scheme = scheme.unwrap_or("<missing>").to_owned();
            return Err(AttachmentRefusal {
                reason: format!(
                    "image reference scheme `{scheme}` is not accepted; accepted schemes: {}",
                    policy.accepted_schemes.join(", ")
                ),
                refused_scheme: Some(scheme),
            });
        }
    }
    for MessageAttachment::ImageUrl { url } in attachments {
        let reason = if !capabilities.vision() {
            Some("the selected model does not read images")
        } else if !capabilities.accepts_image_reference(url) {
            Some(
                "the selected provider cannot resolve this image reference: attach the image inline as a base64 data URL",
            )
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(AttachmentRefusal {
                reason: reason.into(),
                refused_scheme: None,
            });
        }
    }
    Ok(())
}

/// The user messages a drained queue recorded for `turn_id` that still wait
/// for the turn to admit them, in the order they were recorded. Empty for a
/// turn whose input was recorded at admission, as a direct message is.
pub(crate) async fn input_awaiting_admission(
    state: &AppState,
    thread_id: Uuid,
    turn_id: Uuid,
) -> Result<Vec<swage_storage::Message>, GatewayError> {
    Ok(state
        .storage
        .list_messages_by_thread(thread_id)
        .await?
        .into_iter()
        .filter(|message| {
            message.turn_id == Some(turn_id)
                && message.role == swage_core::Role::User
                && message.history == swage_storage::MessageHistory::TranscriptOnly
        })
        .collect())
}

/// Resolve the conversation's configuration for admission and execution.
/// Both callers apply the file hierarchy, agent definition and dispatch bounds
/// before deciding whether the selected provider can consume the input.
pub(crate) async fn resolve_turn_admission_config(
    state: &AppState,
    scope: &swage_core::ScopeLocation,
    session: &swage_storage::Session,
    instructions: Option<&str>,
) -> Result<(swage_config::ResolvedConfig, bool), GatewayError> {
    let person = &HandedWork::BY_THE_PERSON;
    let (config, task_defines_output_retries, _) =
        resolve_turn_config_within(state, scope, session, instructions, person).await?;
    Ok((config, task_defines_output_retries))
}

/// The configuration [`resolve_turn_admission_config`] resolves, for a turn
/// doing `work`: held to its limits, with what the turn's own account keeps
/// of them.
pub(crate) async fn resolve_turn_config_within(
    state: &AppState,
    scope: &swage_core::ScopeLocation,
    session: &swage_storage::Session,
    instructions: Option<&str>,
    work: &HandedWork,
) -> Result<(swage_config::ResolvedConfig, bool, Option<HandedOn>), GatewayError> {
    let topic_id = session.topic_id;
    let session_id = session.id;
    // The session's topic and agent layers overlaid on the running
    // configuration, with its durable agent definition on top. A present but
    // invalid scope file fails admission before any user message is written.
    let config = load_agent_config(state, scope, &session.agent_id, topic_id, instructions).await?;

    // A worker session carries the full lineage of dispatching contexts in
    // its session record: the worker's grants are the intersection of its own
    // and every inherited bound, re-resolved on every turn so nested dispatch
    // cannot expand authority and suspension cannot freeze it.
    // As with the definition overlay above, resolution failure here fails
    // the turn: falling open would run the worker wider than its dispatcher.
    let bounds = &session.dispatch_bounds;
    let config = apply_dispatch_bounds(
        state,
        scope,
        topic_id,
        config,
        &bounds.agent_ids,
        &format!("worker session {session_id}"),
    )
    .await?;
    let config = apply_dispatch_task_bounds(
        state,
        config,
        &bounds.task_definition_ids,
        &format!("worker session {session_id}"),
    )
    .await?;
    let config = apply_workflow_call_tools(config, bounds.tools.as_deref(), &state.tool_names());

    // Resolve the selected task afresh for each execution. If its definition
    // cannot be read, the worker cannot run under that task's authority.
    // A session holding its own choice of model runs on that; the task's
    // model is then not the turn's, and is left unread.
    let holds_its_model = super::inherited_selection(session).is_some()
        || session
            .selected_model_id
            .as_deref()
            .is_some_and(|model| !model.trim().is_empty());
    let (config, task_defines_output_retries) = match bounds.task_definition_id.as_deref() {
        Some(task_id) => {
            let mut definition =
                crate::service::resolve_task_definition(state.storage.as_ref(), task_id).await?;
            if holds_its_model {
                definition.model_id = None;
            }
            let defines_output_retries = definition.output_max_retries.is_some();
            (
                apply_task_definition(config, &definition, &state.tool_names())?,
                defines_output_retries,
            )
        }
        None => (config, false),
    };

    // The turn runs as its session does: the scope's default it started
    // with, or what the person switched it to. A turn an agent started is
    // held to that agent's limits as well.
    let mut config = config;
    let choice = crate::permission_preset::settle(
        state.storage.as_ref(),
        session,
        config.permission_choice(),
    )
    .await?;
    config.set_permission_choice(choice);
    let handed_on = work.take_up(state, Some(session), &mut config).await?;

    Ok((config, task_defines_output_retries, handed_on))
}

/// Resolve the request's effective model and admit its attachments against
/// that model's provider protocol. `requested_model` is a catalogue key the
/// request was admitted with, resolved by that key alone; a name a caller
/// sent is resolved to its key first ([`super::resolve_requested_turn_model`]).
pub(crate) async fn resolve_turn_model_and_attachments(
    state: &AppState,
    config: swage_config::ResolvedConfig,
    requested_model: Option<&str>,
    session: &swage_storage::Session,
    attachments: &[MessageAttachment],
) -> Result<(swage_config::ResolvedConfig, &'static str, Option<String>), GatewayError> {
    let mut config = config;
    let (source, selected_model_id) = match requested_model {
        Some(requested) => {
            let key = resolve_offered_model_key(&config, requested)?;
            config.models.default.clone_from(&key);
            ("request", Some(key))
        }
        None => {
            super::restore_session_model(state, &mut config, session).await?;
            config = conversation_model_config(config, session, super::ModelUse::Message)?;
            let selected = session
                .selected_model_id
                .clone()
                .filter(|key| !key.trim().is_empty())
                .or_else(|| {
                    super::inherited_selection(session).map(|selection| selection.model_key.clone())
                });
            let source = if selected.is_some() {
                "conversation"
            } else {
                "configured_default"
            };
            (source, selected)
        }
    };
    admit_attachments(state, &config, session.id, attachments).await?;
    Ok((config, source, selected_model_id))
}

/// Refuse `attachments` the turn's provider or the attachment policy does
/// not accept, recording a refused image reference in the audit trail.
pub(crate) async fn admit_attachments(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    session_id: Uuid,
    attachments: &[MessageAttachment],
) -> Result<(), GatewayError> {
    let workflow_capabilities = crate::capabilities::WorkflowCapabilities::for_config(config);
    if let Err(refusal) = check_attachment_support(
        &workflow_capabilities,
        &config.runtime.attachments,
        attachments,
    ) {
        if let Some(scheme) = &refusal.refused_scheme
            && let Err(error) = state
                .storage
                .create_audit_event(swage_storage::NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: Some(session_id),
                    entity_kind: "session".into(),
                    entity_id: session_id.to_string(),
                    event_kind: "image_reference_refused".into(),
                    summary: refusal.reason.clone(),
                    metadata: serde_json::json!({ "reason": refusal.reason, "scheme": scheme }),
                })
                .await
        {
            tracing::error!(%session_id, %error, "image reference refused but recording the refusal in the audit trail failed");
        }
        return Err(refusal.into());
    }
    Ok(())
}

/// Reconstruct the person's submission before inbound rewrites, anchored
/// at its first message. Queued rows form one request in their stored order.
pub(crate) async fn submitted_request(
    storage: &dyn swage_storage::Storage,
    turn: &swage_storage::Turn,
) -> Result<Option<(Uuid, TurnInput)>, GatewayError> {
    let mut messages = storage.list_messages_by_thread(turn.thread_id).await?;
    messages.retain(|message| {
        message.turn_id == Some(turn.id)
            && message.role == swage_core::Role::User
            && message.origin == MessageOrigin::User
            && !message.delivered
            && message.history == swage_storage::MessageHistory::Replay
    });
    messages.sort_by_key(|message| message.position);
    let Some(first) = messages.first() else {
        return Ok(None);
    };
    let anchor = first.id;
    let mut submitted = turn
        .inbound_audit
        .as_ref()
        .into_iter()
        .flat_map(|audit| &audit.submitted_inputs);
    let mut texts = Vec::new();
    let mut attachments = Vec::new();
    for message in messages {
        texts.push(
            submitted
                .next()
                .cloned()
                .flatten()
                .unwrap_or(message.content),
        );
        attachments.extend(message_attachments(&message.attachments)?);
    }
    Ok(Some((
        anchor,
        TurnInput::with_attachments(texts.join("\n\n"), attachments),
    )))
}

/// A retry can displace only the same request on the same thread. A change
/// of text or attachments is a new request even if a client sent a stale id.
pub(super) async fn retry_source(
    storage: &dyn swage_storage::Storage,
    thread_id: Uuid,
    attempt: Uuid,
    text: &str,
    attachments: &[MessageAttachment],
) -> Result<Option<Uuid>, GatewayError> {
    let Some(turn) = storage.get_turn(attempt).await? else {
        return Ok(None);
    };
    if turn.thread_id != thread_id || turn.state != swage_storage::TurnState::Failed {
        return Ok(None);
    }
    let Some((_, input)) = submitted_request(storage, &turn).await? else {
        return Ok(None);
    };
    if text != input.text || attachments != input.attachments {
        return Ok(None);
    }
    Ok(Some(original_request_id(&turn)))
}

/// Every attempt at a request, including a copy on a branch, refers to
/// the execution that first received it.
pub(super) fn original_request_id(turn: &swage_storage::Turn) -> Uuid {
    turn.inbound_audit
        .as_ref()
        .and_then(|audit| audit.retry_of)
        .or(turn.branch_source_turn_id)
        .unwrap_or(turn.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::WorkflowCapabilities;

    #[test]
    fn image_scheme_defaults_refuse_before_provider_checks_and_preserve_accepted_references() {
        let capabilities = WorkflowCapabilities::for_protocol(swage_config::Protocol::OpenAi);
        let policy = swage_config::AttachmentsConfig::default();
        for url in [
            "https://example.test/a.png",
            "data:image/png;base64,cG5n",
            "HTTPS://example.test/a.png",
        ] {
            let attachments = [MessageAttachment::ImageUrl { url: url.into() }];
            check_attachment_support(&capabilities, &policy, &attachments).unwrap();
            assert_eq!(
                content_parts("look".into(), &attachments)[1],
                ContentPart::ImageUrl { url: url.into() }
            );
        }
        for (url, scheme) in [
            ("http://example.test/a.png", "http"),
            ("file:///private/image", "file"),
            ("ftp://example.test/a.png", "ftp"),
            ("relative/image.png", "<missing>"),
            ("", "<missing>"),
            (" https://example.test/a.png", " https"),
        ] {
            // A text-only provider would also refuse; policy gets first say.
            let refusal = check_attachment_support(
                &WorkflowCapabilities::default(),
                &policy,
                &[MessageAttachment::ImageUrl { url: url.into() }],
            )
            .unwrap_err();
            assert_eq!(refusal.refused_scheme.as_deref(), Some(scheme));
            assert!(
                refusal.reason.contains(scheme) && refusal.reason.contains("https, data"),
                "{}",
                refusal.reason
            );
        }
    }

    #[test]
    fn a_refused_scheme_after_an_unservable_image_is_the_refusal() {
        let refusal = check_attachment_support(
            &WorkflowCapabilities::default(),
            &swage_config::AttachmentsConfig::default(),
            &[
                MessageAttachment::ImageUrl {
                    url: "https://example.test/a.png".into(),
                },
                MessageAttachment::ImageUrl {
                    url: "file:///private/image".into(),
                },
            ],
        )
        .unwrap_err();
        assert_eq!(refusal.refused_scheme.as_deref(), Some("file"));
    }

    #[test]
    fn image_scheme_override_changes_admission_without_relaxing_provider_restrictions() {
        let capabilities = WorkflowCapabilities::for_protocol(swage_config::Protocol::OpenAi);
        let policy = swage_config::AttachmentsConfig {
            accepted_schemes: vec!["HTTP".into()],
        };
        let http = [MessageAttachment::ImageUrl {
            url: "http://example.test/a.png".into(),
        }];
        check_attachment_support(&capabilities, &policy, &http).unwrap();
        assert!(
            check_attachment_support(
                &capabilities,
                &policy,
                &[MessageAttachment::ImageUrl {
                    url: "https://example.test/a.png".into()
                }]
            )
            .is_err()
        );
        let google = WorkflowCapabilities::for_protocol(swage_config::Protocol::Google);
        let refusal = check_attachment_support(&google, &policy, &http).unwrap_err();
        assert!(refusal.refused_scheme.is_none());
        assert!(refusal.reason.contains("cannot resolve"));
        let refusal =
            check_attachment_support(&WorkflowCapabilities::default(), &policy, &http).unwrap_err();
        assert!(refusal.reason.contains("does not read images"));
    }
}

#[cfg(test)]
mod image_admission_tests;
