//! Pages of the browser the person uses themselves (`/api/browser-pages`):
//! taking one, seeing it, acting on it and handing it back.
//!
//! What a page shows and what is typed on it pass through here and stay
//! nowhere: no answer is kept by a cache, and an input goes in a request's
//! body, never in an address.

use std::time::Instant;

use axum::extract::{Query, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use swage_protocol::client::browser_page::{
    BrowserPageInputRequest, BrowserPageInputResponse, BrowserPageListResponse, BrowserPageSummary,
    BrowserPageViewQuery, CloseBrowserPageRequest, CloseBrowserPageResponse,
    OpenBrowserPageRequest,
};
use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::question::QuestionSubject;
use tracing::warn;
use uuid::Uuid;

use crate::browser::BrowserHost;
use crate::browser::person::{
    ClosedPage, Ending, PersonPageError, Taken, record_closed, record_taken,
};
use crate::error::{ApiError, Json, Path};
use crate::stand_in::to_its_end;
use crate::state::AppState;

impl From<PersonPageError> for ApiError {
    fn from(error: PersonPageError) -> Self {
        let code = match &error {
            PersonPageError::Closed | PersonPageError::BrowserStopped => ErrorCode::NotFound,
            PersonPageError::NothingOpen | PersonPageError::Refused(_) => {
                ErrorCode::ValidationError
            }
            PersonPageError::AgentBusy => ErrorCode::Conflict,
            PersonPageError::NotStarted(_) => ErrorCode::RuntimeError,
        };
        ApiError::new(code, error.to_string())
    }
}

async fn browser(state: &AppState) -> Result<std::sync::Arc<BrowserHost>, ApiError> {
    state
        .browser_runtime
        .host()
        .await
        .ok_or_else(|| ApiError::conflict("Swage is stopping.".into()))
}

/// `GET /api/browser-pages` — the pages the person has open.
pub async fn list_browser_pages(
    State(state): State<AppState>,
) -> Result<Json<BrowserPageListResponse>, ApiError> {
    Ok(Json(BrowserPageListResponse {
        pages: browser(&state).await?.person_pages().await,
    }))
}

/// `POST /api/browser-pages` — show the person a page.
pub async fn open_browser_page(
    State(state): State<AppState>,
    Json(request): Json<OpenBrowserPageRequest>,
) -> Result<Json<BrowserPageSummary>, ApiError> {
    if let Some(session_id) = request.session_id {
        state
            .storage
            .get_session(session_id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .ok_or_else(|| ApiError::not_found("session", session_id))?;
    }
    // A page taken for a client that has gone away is still the person's to
    // come back to, so it is taken whole.
    to_its_end(async move {
        let (page, taken) = browser(&state)
            .await?
            .show_to_person(request.session_id, request.address.as_deref())
            .await?;
        if taken == Taken::Now {
            record_taken(state.storage.as_ref(), &page).await;
        }
        Ok(Json(page.summary()))
    })
    .await
}

/// `GET /api/browser-pages/{id}/view` — what a page shows, once that is not
/// what the caller has.
pub async fn view_browser_page(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(query): Query<BrowserPageViewQuery>,
) -> Result<Response, ApiError> {
    let page = browser(&state).await?.person_page(id).await?;
    let view = tokio::select! {
        view = page.view(query.seen.as_deref()) => view?,
        // Shutdown waits for the requests it is answering.
        () = state.shutdown_signal.cancelled() => {
            return Err(PersonPageError::BrowserStopped.into());
        }
    };
    let mut response = Json(view).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `POST /api/browser-pages/{id}/input` — what the person does on a page,
/// answered with how far it got.
pub async fn use_browser_page(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<BrowserPageInputRequest>,
) -> Result<Json<BrowserPageInputResponse>, ApiError> {
    let page = browser(&state).await?.person_page(id).await?;
    // A client going away cannot take back an input Chromium has.
    // Finish accounting for what was typed and which buttons are down.
    to_its_end(async move { Ok(Json(page.act(request.inputs, request.window).await?)) }).await
}

/// `POST /api/browser-pages/{id}/close` — the person is done with a page. An
/// agent that asked them to use it hears whether they did what it asked.
pub async fn close_browser_page(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<CloseBrowserPageRequest>,
) -> Result<Json<CloseBrowserPageResponse>, ApiError> {
    to_its_end(async move {
        let browser = browser(&state).await?;
        let _settling = browser.settling_page(id, &state.browser_runtime).await?;
        let closed = browser.close_person_page(id, request.finished).await?;
        settle_closed(&state, &closed).await;
        if closed.ending == Ending::NotReturned {
            return Err(ApiError::new(ErrorCode::NotFound, NOT_RETURNED));
        }
        Ok(Json(CloseBrowserPageResponse {
            agent_pictures_withheld: closed.agent_pictures_withheld,
        }))
    })
    .await
}

/// Said to the person who handed a page back and lost it.
const NOT_RETURNED: &str = "The page stopped answering, so it closed and did not go back to the \
     agent. You marked the step as finished. Where you signed in, the website may \
     still be signed in.";

/// Close the pages the person left open and has not looked at for a while.
/// An agent waiting for one hears that the step was not taken.
pub async fn close_unseen_pages(state: &AppState, now: Instant) {
    let Some(browser) = state.browser_runtime.host().await else {
        return;
    };
    for closed in browser.close_unseen_pages(now).await {
        settle_closed(state, &closed).await;
    }
    // A browser that stopped can no longer return its pages. A view may
    // already have noticed that, or the person may never have opened one.
    if state
        .approval_channels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
    {
        return;
    }
    let pending = pending_sign_ins(state).await;
    // Look up the current host after the questions. Settings may have
    // replaced the whole browser while the sweep was running.
    let Some(browser) = state.browser_runtime.host().await else {
        return;
    };
    for (session_id, question) in pending {
        let present = match sign_in_page(&question) {
            // Check for a concurrent close after observing the empty slot.
            Some(id) => {
                browser.has_sign_in_page(session_id, id).await
                    || state.browser_runtime.is_settling(id)
            }
            None => false,
        };
        if !present
            && let Err(error) = crate::approval_scope::leave_unanswered(
                state,
                &question,
                "the browser stopped before the page was handed back",
            )
            .await
        {
            warn!(%error, "the agent could not be told that the browser stopped");
        }
    }
}

/// Record a closed page and tell the agent that waits for it. The page is
/// back where the agent finds it before the agent goes on.
async fn settle_closed(state: &AppState, closed: &ClosedPage) {
    record_closed(state.storage.as_ref(), closed).await;
    if let Some(session_id) = closed.session_id {
        answer_the_agent(state, session_id, closed.page_id, closed.ending).await;
    }
}

/// Answer the question in which `session_id`'s agent asked the person to use
/// its page, where one is waiting. The page is closed whatever comes of this,
/// so a question that cannot be answered here is left on the conversation,
/// where the person can still answer it.
async fn answer_the_agent(state: &AppState, session_id: Uuid, page_id: Uuid, ending: Ending) {
    for (asker, question) in pending_sign_ins(state).await {
        if asker != session_id || sign_in_page(&question) != Some(page_id) {
            continue;
        }
        if let Err(error) = crate::approval_scope::end_sign_in(state, &question, ending).await {
            warn!(%error, "the agent could not be told that the person is done with its page");
        }
    }
}

/// Reply controls keep the tool's context under their own plugin details.
fn sign_in_page(question: &swage_storage::ApprovalRequest) -> Option<Uuid> {
    let context = question.context.as_ref()?;
    let detail = context.get("tool_question").unwrap_or(context);
    detail.get("browser_page_id")?.as_str()?.parse().ok()
}

async fn pending_sign_ins(state: &AppState) -> Vec<(Uuid, swage_storage::ApprovalRequest)> {
    match state.storage.list_all_pending().await {
        Ok(pending) => pending
            .into_iter()
            .filter_map(|question| match question.subject {
                QuestionSubject::SignIn { session_id, .. } => Some((session_id, question)),
                _ => None,
            })
            .collect(),
        Err(error) => {
            warn!(%error, "the waiting questions could not be read");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests;
