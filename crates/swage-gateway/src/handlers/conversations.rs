//! Conversations, which the product also calls sessions: creating, listing,
//! reading and deleting them (`/api/conversations`, `/api/sessions`,
//! `/api/topics/{id}/sessions`), and their branches and threads
//! (`/api/conversations/{id}/branches`, `/api/threads`).

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use swage_protocol::client::conversation::{
    ConversationCompaction, ConversationDetail, ConversationEffortResponse,
    ConversationModelResponse, ConversationSearchQuery, MessageView, SetConversationEffortRequest,
    SetConversationModelRequest, ThreadQuery,
};
use swage_protocol::client::permission::{PermissionPresetResponse, SwitchPermissionPresetRequest};

use crate::{
    answer_masking::{
        mask_conversation_branch, mask_conversation_branches, mask_conversation_created,
        mask_conversation_detail, mask_conversation_list, mask_recent_sessions, mask_thread_detail,
        typed_response,
    },
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    service::{
        ConversationResponse, ConversationService, CreateConversationBranchRequest,
        MessageProvenance,
    },
    state::AppState,
};

pub use swage_protocol::client::conversation::{
    ConversationListResponse, CreateConversationRequest, RecentSessionsQuery,
};

/// The service that opens a conversation for `caller`. One an agent opens
/// keeps the work it was opened in ([`crate::work_behind`]) and starts under
/// no freer a permission preset than that work runs under.
async fn service_opening_for(
    state: &AppState,
    caller: &RouteCaller,
) -> Result<ConversationService, ApiError> {
    let work = crate::work_behind::of_caller(state, caller).await?;
    let limit = crate::permission_preset::narrowest(
        crate::permission_preset::limit_of(state, &work).await?,
        caller.agent().and_then(|agent| agent.came_with()),
    );
    Ok(
        ConversationService::new(state.storage.clone(), state.topic_store.clone())
            .with_broadcast(state.broadcast.clone())
            .with_config(state.active_config(), state.config_root.clone())
            .opened_in(work)
            .held_to(limit),
    )
}

/// `POST /api/conversations` — create a new conversation.
///
/// Returns 201 Created with the new conversation's metadata.
///
/// One an agent opens keeps the work it was opened in
/// ([`crate::work_behind`]).
pub async fn create_conversation(
    State(state): State<AppState>,
    caller: RouteCaller,
    payload: Option<Json<CreateConversationRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let svc = service_opening_for(&state, &caller).await?;
    let mut request = payload.map(|Json(request)| request).unwrap_or_default();
    crate::permission_preset::admit_start(&state, &caller, &mut request).await?;
    let chosen = (request.permission_preset, request.ask_before_changes);
    let mut resp: ConversationResponse = svc.create_conversation_from_request(request).await?;
    crate::permission_preset::finish_start(&state, &caller, chosen, &mut resp).await?;
    Ok((
        StatusCode::CREATED,
        typed_response(state.storage.as_ref(), resp, mask_conversation_created),
    ))
}

/// `GET /api/conversations` — list all conversations.
///
/// Returns 200 with `{ conversations: [...] }`.
pub async fn list_conversations(State(state): State<AppState>) -> Result<Response, ApiError> {
    let config = state.active_config();
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .with_config(config, state.config_root.clone());
    let conversations = svc.list_conversations().await?;
    Ok(typed_response(
        state.storage.as_ref(),
        ConversationListResponse { conversations },
        mask_conversation_list,
    ))
}

/// `GET /api/sessions` — the recent-sessions list across every scope.
///
/// Returns 200 with `{ entries: [...] }`, newest activity first, automated
/// sessions grouped beneath their source.
pub async fn list_recent_sessions(
    State(state): State<AppState>,
    Query(query): Query<RecentSessionsQuery>,
) -> Result<Response, ApiError> {
    let response = crate::recent_sessions::list_recent_sessions(
        &state,
        swage_storage::SessionListing {
            topic_id: query.topic_id,
            archived: query.archived,
            include_archived: false,
        },
    )
    .await?;
    Ok(typed_response(
        state.storage.as_ref(),
        response,
        mask_recent_sessions,
    ))
}

/// `GET /api/conversations/:id` — get a conversation with full message history.
///
/// Returns 200 with the conversation detail, or 404 if not found.
pub async fn get_conversation(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let config = state.active_config();
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .with_config(config, state.config_root.clone());
    // A message goes from its view's socket to the arrivals and from there to
    // the store, so they are read in that order: one on its way as this
    // begins is met in at least one of the three.
    let view = state.view_holds.view_of(id);
    let arriving = state.arrivals.of(id);
    let (detail, provenance) = svc.conversation_with_provenance(id).await?;
    let mut detail = ConversationDetail {
        view,
        arriving,
        ..detail
    };
    let summarised;
    (detail.compactions, summarised) =
        compactions(&state, detail.root_thread_id, &detail.messages, &provenance).await?;
    let mut response = typed_response(state.storage.as_ref(), detail, mask_conversation_detail);
    response.extensions_mut().insert(provenance);
    response.extensions_mut().insert(summarised);
    Ok(response)
}

/// Which messages the compactions of an answer summarised.
#[derive(Clone, Default)]
pub(crate) struct SummarisedMessages {
    /// By compaction, in the answer's order. A message is in several where
    /// its calls were summarised apart.
    pub each: Vec<HashSet<Uuid>>,
    /// The messages whose own text was summarised. One that is only among
    /// `each` for its calls still has a text no summary covers.
    pub texts: HashSet<Uuid>,
    /// The messages with calls that were summarised.
    pub calls: HashSet<Uuid>,
}

/// The texts written each time the thread was compacted. A later read of
/// them can also see a turn that hadn't begun when the transcript was read.
async fn compactions(
    state: &AppState,
    thread_id: Uuid,
    messages: &[MessageView],
    provenance: &MessageProvenance,
) -> Result<(Vec<ConversationCompaction>, SummarisedMessages), ApiError> {
    let failed = |error| ApiError::from(swage_core::GatewayError::Storage(error));
    let stretches = if messages.is_empty() {
        Vec::new()
    } else {
        state
            .storage
            .conversation_stretches(thread_id)
            .await
            .map_err(failed)?
    };
    let last_of: HashMap<_, _> = messages
        .iter()
        .filter_map(|message| Some((message.turn_id?, message.id)))
        .collect();
    // A worker's work can be taken up again in a turn that is stopped before
    // it writes a message. What it summed up follows the turn before it.
    let turns = if stretches.iter().all(|s| last_of.contains_key(&s.turn_id)) {
        Vec::new()
    } else {
        state
            .storage
            .list_turn_ids_in_written_order(thread_id)
            .await
            .map_err(failed)?
    };
    let follows = |turn_id: Uuid| {
        let at = turns.iter().position(|&id| id == turn_id)?;
        turns[..at]
            .iter()
            .rev()
            .find_map(|id| last_of.get(id))
            .copied()
    };
    let mut summarised = SummarisedMessages::default();
    let mut texts = Vec::new();
    for stretch in stretches {
        let after_message_id = if last_of.contains_key(&stretch.turn_id) {
            None
        } else if let Some(message) = follows(stretch.turn_id) {
            Some(message)
        } else {
            continue;
        };
        let holding = |record: &Uuid| provenance.holding(*record);
        summarised
            .each
            .push(stretch.covered.iter().map(holding).collect());
        for record in &stretch.covered {
            let message = holding(record);
            if message == *record {
                summarised.texts.insert(message);
            } else {
                summarised.calls.insert(message);
            }
        }
        texts.push(ConversationCompaction {
            sequence: stretch.sequence,
            turn_id: stretch.turn_id,
            after_message_id,
            round: stretch.round,
            reason: stretch.reason,
            summary: stretch.summary,
            account: stretch.account,
        });
    }
    Ok((texts, summarised))
}

/// `GET /api/conversations/:id/permission-preset` — the preset the
/// conversation runs under.
pub async fn get_permission_preset(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<PermissionPresetResponse>, ApiError> {
    Ok(Json(crate::permission_preset::read(&state, id).await?))
}

/// `PUT /api/conversations/:id/permission-preset` — switch the preset, or
/// answer with the confirmation the switch waits on.
pub async fn switch_permission_preset(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<SwitchPermissionPresetRequest>,
) -> Result<Json<PermissionPresetResponse>, ApiError> {
    Ok(Json(
        crate::permission_preset::switch(&state, &caller, id, request).await?,
    ))
}

/// `GET /api/conversations/:id/effort` — the effort the conversation's next
/// turn asks for.
pub async fn get_conversation_effort(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<ConversationEffortResponse>, ApiError> {
    Ok(Json(crate::conversation_effort::read(&state, id).await?))
}

/// `PUT /api/conversations/:id/effort` — set the effort the conversation's
/// turns ask for from its next turn on, or `null` for each turn's model
/// default.
pub async fn set_conversation_effort(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<SetConversationEffortRequest>,
) -> Result<Json<ConversationEffortResponse>, ApiError> {
    Ok(Json(
        crate::conversation_effort::set(&state, id, request, caller.config_change()).await?,
    ))
}

/// `PUT /api/conversations/:id/model` — make a model the conversation's
/// from its next turn, as the composer's choice does when a message is
/// sent; a running turn keeps the model it began on.
pub async fn set_conversation_model(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<SetConversationModelRequest>,
) -> Result<Json<ConversationModelResponse>, ApiError> {
    let (_, after) =
        crate::conversation_model::select(&state, id, request.model.trim(), caller).await?;
    let model = after.model;
    Ok(Json(ConversationModelResponse { model }))
}

/// `GET /api/topics/:topic_id/sessions` — list sessions for a topic.
///
/// Returns 200 with `{ conversations: [...] }`, or 404 if the topic is not found.
pub async fn list_topic_sessions(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone());
    let conversations = svc.list_sessions_by_topic(topic_id).await?;
    Ok(typed_response(
        state.storage.as_ref(),
        ConversationListResponse { conversations },
        mask_conversation_list,
    ))
}

/// `POST /api/topics/:topic_id/sessions` — create a session in a topic.
///
/// Returns 201 Created with the new session's metadata, or 404 if the topic is not found.
///
/// One an agent opens keeps the work it was opened in
/// ([`crate::work_behind`]).
pub async fn create_topic_session(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(topic_id): Path<Uuid>,
    payload: Option<Json<CreateConversationRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let svc = service_opening_for(&state, &caller).await?;
    let mut request = payload.map(|Json(request)| request).unwrap_or_default();
    crate::permission_preset::admit_start(&state, &caller, &mut request).await?;
    let chosen = (request.permission_preset, request.ask_before_changes);
    let mut resp = svc
        .create_session_in_topic_from_request(topic_id, request)
        .await?;
    crate::permission_preset::finish_start(&state, &caller, chosen, &mut resp).await?;
    Ok((
        StatusCode::CREATED,
        typed_response(state.storage.as_ref(), resp, mask_conversation_created),
    ))
}

/// `DELETE /api/conversations/:id` — delete a conversation.
///
/// Answers with what the deletion did besides removing the conversation:
/// whether work in it was stopped, which schedules went with it, and what
/// became of the folders Swage made for it. 404 if not found, or 409 where
/// an agent asks to delete the conversation it is running in.
pub async fn delete_conversation(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<swage_protocol::client::conversation::ConversationDeletionResponse>, ApiError> {
    if caller.is_session(id) {
        return Err(ApiError::conflict(
            "This is the conversation you are running in, and it cannot be deleted while it \
             runs. The person can delete it themselves."
                .into(),
        ));
    }
    crate::stand_in::to_its_end(async move {
        Ok(Json(
            crate::removal::delete_conversation(&state, id, &caller).await?,
        ))
    })
    .await
}

/// `POST /api/conversations/:id/branches` — create a branch thread.
pub async fn create_conversation_branch(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(session_id): Path<Uuid>,
    Json(req): Json<CreateConversationBranchRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .with_broadcast(state.broadcast.clone())
        .with_turn_ownership(state.turn_ownership.clone())
        .made_by(caller.acting());
    let resp = svc.create_branch(session_id, req).await?;
    Ok((
        StatusCode::CREATED,
        typed_response(state.storage.as_ref(), resp, mask_conversation_branch),
    ))
}

/// `GET /api/conversations/:id/branches` — list branches in a conversation.
pub async fn list_conversation_branches(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone());
    let resp = svc.list_branches(session_id).await?;
    Ok(typed_response(
        state.storage.as_ref(),
        resp,
        mask_conversation_branches,
    ))
}

/// `POST /api/threads/:id/abandon` — set a branch aside; it takes no further
/// turns and keeps its history and lineage.
pub async fn abandon_thread(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(thread_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .with_broadcast(state.broadcast.clone())
        .made_by(caller.acting());
    let resp = svc.abandon_thread(thread_id).await?;
    Ok(typed_response(
        state.storage.as_ref(),
        resp,
        mask_thread_detail,
    ))
}

pub async fn search_conversations(
    State(state): State<AppState>,
    Query(query): Query<ConversationSearchQuery>,
) -> Result<Response, ApiError> {
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone());
    let (page, hits) = svc.search_conversations(query).await?;
    let mut response = typed_response(
        state.storage.as_ref(),
        page,
        crate::answer_masking::mask_conversation_search,
    );
    response.extensions_mut().insert(hits);
    Ok(response)
}

/// `GET /api/threads/:id` — fetch a single thread with messages and lineage.
pub async fn get_thread_detail(
    State(state): State<AppState>,
    Query(query): Query<ThreadQuery>,
    Path(thread_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let svc = ConversationService::new(state.storage.clone(), state.topic_store.clone());
    let focus = match (query.around_message_id, query.around_call_id, query.text) {
        (_, None, None) => None,
        (Some(_), Some(call), Some(text)) => Some((call, text)),
        _ => return Err(ApiError::validation(
            "Opening a tool result requires around_message_id, around_call_id and text together."
                .into(),
        )),
    };
    let registry = state.storage.registered_secret_values();
    loop {
        // A new value may cross either the branch preview or the focused
        // passage. Retry the complete read, including the decision to match.
        let secrets = registry.current();
        let (mut resp, provenance) = svc.thread_with_provenance(thread_id).await?;
        #[cfg(test)]
        let _ = REGISTER_DURING_READ.try_with(|value| registry.replace(vec![value.clone()]));
        let mut summarised = SummarisedMessages::default();
        if let Some(id) = query.around_message_id {
            let index = resp
                .messages
                .iter()
                .position(|message| message.id == id)
                .ok_or_else(|| ApiError::not_found("message", id))?;
            if let Some((call, text)) = &focus {
                let result = ConversationService::focus_result(
                    &mut resp.messages[index],
                    call,
                    text,
                    secrets.clone(),
                );
                if registry.current() != secrets {
                    continue;
                }
                result?;
            }
            const NEIGHBOURS: usize = 3;
            resp.messages.truncate(index + NEIGHBOURS + 1);
            resp.messages.drain(..index.saturating_sub(NEIGHBOURS));
        } else {
            (resp.compactions, summarised) =
                compactions(&state, thread_id, &resp.messages, &provenance).await?;
        }
        let mut response = typed_response(state.storage.as_ref(), resp, mask_thread_detail);
        response.extensions_mut().insert(provenance);
        response.extensions_mut().insert(summarised);
        if registry.current() == secrets {
            return Ok(response);
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static REGISTER_DURING_READ: String;
}

#[cfg(test)]
mod tests;
