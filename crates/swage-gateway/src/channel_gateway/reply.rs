//! What a chat is sent once the turn behind its message has ended: the reply
//! the agent wrote, or word that none came. A chat shows nothing of the
//! conversation in Swage, so a turn that ends without a reply is told of
//! here or nowhere.

use swage_agent::CutShort;
use swage_storage::{Turn, TurnState};

use crate::state::AppState;

/// How much of a recorded reason a chat is sent. The conversation in Swage
/// keeps the whole of it.
const REASON_LIMIT: usize = 300;

/// Why a turn failed where nothing more is known that means something
/// outside Swage.
const UNEXPLAINED: &str =
    "Something went wrong while the agent was working. The conversation in Swage says more.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    pub text: String,
    /// Whether the text is the agent's answer, rather than word that none
    /// came.
    pub answered: bool,
    /// True only when this notice tells a chat that Swage's own shutdown
    /// interrupted its turn, so `drain_sends` still delivers it after
    /// `turn_shutdown_started` is set.
    pub shutdown_notice: bool,
}

impl Reply {
    fn none_came(why: &str) -> Self {
        Self {
            text: format!("No answer came to your message. {why}"),
            answered: false,
            shutdown_notice: false,
        }
    }

    /// The conversation went, and its turn and any reply with it.
    pub(crate) fn conversation_deleted() -> Self {
        Self::none_came("The conversation was deleted in Swage before the agent answered.")
    }

    /// Read from `turn` alone, so what is sent is never another turn's.
    /// `None` where the agents it handed work to go on after a restart: the
    /// turn that takes up their results answers the message.
    pub(crate) async fn of(state: &AppState, turn: &Turn) -> Option<Self> {
        if turn.resume_delegation {
            return None;
        }
        let written = turn
            .assistant_response
            .as_deref()
            .filter(|text| !text.trim().is_empty());
        Some(match (&turn.state, written) {
            (TurnState::Completed, Some(text)) => Self {
                text: text.to_owned(),
                answered: true,
                shutdown_notice: false,
            },
            (TurnState::Incomplete, Some(text)) => Self {
                text: format!(
                    "{text}\n\n(This answer is unfinished. {})",
                    cut_short(state, turn).await
                ),
                answered: true,
                shutdown_notice: false,
            },
            (TurnState::Incomplete, None) => Self::none_came(cut_short(state, turn).await),
            (TurnState::Completed, None) if state.is_restart_completing_turn(turn.id) => {
                Self::none_came("The agent restarted Swage and wrote nothing before it did.")
            }
            (TurnState::Completed, None) => {
                Self::none_came("The agent finished without writing one.")
            }
            (TurnState::Cancelled, _)
                if turn.failure_message.as_deref()
                    == Some(crate::permission_preset::STOPPED_BY_SWITCH) =>
            {
                Self::none_came(
                    "The agent was stopped because the conversation's permissions were changed in Swage.",
                )
            }
            (TurnState::Cancelled, _) => {
                Self::none_came("The agent was stopped before it finished.")
            }
            (TurnState::Interrupted, _)
                if turn.failure_message.as_deref()
                    == Some(crate::shutdown::TURN_SHUTDOWN_REASON) =>
            {
                Self {
                    shutdown_notice: true,
                    ..Self::none_came(
                        "Swage was shut down before the agent finished. Send your message again once Swage is running.",
                    )
                }
            }
            // Every wait for a person's decision that runs out says so.
            (TurnState::Interrupted, _)
                if turn
                    .failure_message
                    .as_deref()
                    .is_some_and(|reason| reason.contains("timed out")) =>
            {
                Self::none_came("The agent needed a decision made in Swage, and none came in time.")
            }
            (TurnState::Interrupted, _) => {
                Self::none_came("The agent was interrupted before it finished.")
            }
            (TurnState::Refused, _) => Self::none_came(&shortened(
                turn.failure_message
                    .as_deref()
                    .unwrap_or("The model refused this request."),
            )),
            _ => Self::none_came(&failure(turn)),
        })
    }
}

async fn cut_short(state: &AppState, turn: &Turn) -> &'static str {
    let account = match state.storage.list_messages_by_thread(turn.thread_id).await {
        Ok(messages) => messages
            .iter()
            .filter(|message| {
                message.turn_id == Some(turn.id)
                    && message.origin == swage_storage::MessageOrigin::Platform
            })
            .find_map(|message| CutShort::from_account(&message.content)),
        Err(error) => {
            tracing::warn!(turn_id = %turn.id, %error, "could not read why a reply was cut short");
            None
        }
    };
    match account {
        Some(CutShort::ByLength) => "It reached the most the model may write at once.",
        Some(CutShort::ByContentFilter) => "The content filter of the model's provider stopped it.",
        None => "It stopped early.",
    }
}

/// Why a turn failed. A reason written for the person is passed on; one that
/// tells of the program's or a provider's insides is put in plain words.
fn failure(turn: &Turn) -> String {
    let Some(recorded) = turn.failure_message.as_deref() else {
        return UNEXPLAINED.into();
    };
    if let Some(failure) = &turn.provider_failure {
        if failure.key_failure {
            return "Swage could not use the key it has for the model.".into();
        }
        if failure.stopped_by_plugin {
            return "A plugin in Swage stopped the model call. The conversation in Swage says more.".into();
        }
    }
    if turn.provider_failure.is_some() || crate::turn::is_provider_failure(recorded) {
        return "The model could not be reached, or gave no usable answer. The conversation in Swage says more.".into();
    }
    if let Some(reason) = crate::turn::inbound_refusal_reason(recorded) {
        return format!("It was not let through: {}", shortened(reason));
    }
    match recorded.strip_prefix(VALIDATION_LABEL) {
        Some(reason) => shortened(reason),
        None => UNEXPLAINED.into(),
    }
}

/// The label a refused request's reason is recorded under.
const VALIDATION_LABEL: &str = "validation error: ";

fn shortened(reason: &str) -> String {
    let reason = reason.trim();
    match reason.char_indices().nth(REASON_LIMIT) {
        Some((end, _)) => format!("{}…", reason[..end].trim_end()),
        None => reason.to_owned(),
    }
}

/// Keep the notice on the thread the reply came from, even if the person
/// has since opened a different one. Never include a webhook URL here.
pub(super) async fn announce_uncertain(
    state: &AppState,
    session_id: uuid::Uuid,
    turn_id: uuid::Uuid,
    target: &super::DeliveryTarget,
    failure: &super::DeliveryFailure,
) -> Result<(), swage_core::GatewayError> {
    let Some(turn) = state.storage.get_turn(turn_id).await? else {
        return Ok(());
    };
    let destination = match target {
        super::DeliveryTarget::Channel {
            integration: super::ExternalChannelIntegration::Telegram,
            conversation,
            ..
        } => format!("Telegram chat {conversation}"),
        super::DeliveryTarget::Webhook { .. } => "the web address".into(),
        _ => "the destination".into(),
    };
    let content = match failure.confirmed_parts {
        0 => format!(
            "The reply to {destination} may have arrived. Swage received no confirmation, so sending it again could leave two copies."
        ),
        count => {
            let received = if count == 1 {
                "the first part".to_owned()
            } else {
                format!("the first {count} parts")
            };
            let next = if failure.unanswered {
                "The next part may also have arrived."
            } else {
                "The next part was not delivered."
            };
            format!(
                "{destination} received {received} of the reply. {next} Check the chat before sending it again."
            )
        }
    };
    crate::service::append_platform_message(
        state,
        crate::service::PlatformMessage {
            session_id,
            thread_id: turn.thread_id,
            turn_id: Some(turn_id),
            agent_id: turn.agent_id,
            origin: swage_storage::MessageOrigin::Platform,
            content,
        },
    )
    .await?;
    Ok(())
}
