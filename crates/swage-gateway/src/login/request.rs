//! A login an agent asks the person to store, from the asking to the agent
//! carrying on.
//!
//! The agent's call records what it wants and returns at once. The person
//! enters the login in a box of Swage's own, shown in the conversation that
//! asked and in Settings under Logins, and the box sends it straight to the
//! list every login is kept in. The value is in no message, so no model, no
//! linked channel and no record of the conversation has it. The conversation
//! is then told that the login is there, or that the person would not store
//! it, and the agent goes on from that. A request waits through a restart
//! until somebody settles it.

use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::hosting::{CreateSecretRequest, LoginRequest, StoreRequestedLoginRequest};
use swage_storage::{MessageOrigin, NewAuditEvent, NewLoginRequest};

use crate::config_change::ConfigChangeCaller;
use crate::secret::{
    GLOBAL_SCOPE, MANAGED_BACKEND, PERSON_OWNER, SITE_SCOPE, SecretManager, presented_by_swage,
    same_login_name, site_scope_origin,
};
use crate::service::announce_session_updated;
use crate::state::AppState;

const ALREADY_SETTLED: &str =
    "That login has already been stored, or the request for it declined. Nothing was changed.";

/// Ask the person to store a login. Asking again for one that is still waiting
/// in the same conversation is the same request.
pub(crate) async fn ask(
    state: &AppState,
    mut wanted: NewLoginRequest,
) -> Result<LoginRequest, GatewayError> {
    let invalid = |message: String| Err(GatewayError::ValidationError(message));
    wanted.name = wanted.name.trim().to_owned();
    if wanted.name.is_empty() {
        return invalid("the login needs a name".into());
    }
    if let Some(what) = presented_by_swage(&wanted.material_kind) {
        return invalid(format!(
            "a `{}` is {what}, which Swage uses itself and gives to no agent",
            wanted.material_kind
        ));
    }
    wanted.site = match &wanted.site {
        Some(site) => Some(site_scope_origin(Some(site))?),
        None => None,
    };
    let stored = state.storage.list_secrets().await?;
    if let Some(login) = stored
        .iter()
        .find(|login| crate::secret::is_login(login) && same_login_name(&login.name, &wanted.name))
    {
        return invalid(format!(
            "a login called \"{}\" is already stored; the person chooses which agents may use it \
             in Settings, under Logins",
            login.name
        ));
    }
    let waiting = state
        .storage
        .waiting_login_requests(Some(wanted.session_id))
        .await?;
    if let Some(waiting) = waiting
        .into_iter()
        .find(|request| same_login_name(&request.name, &wanted.name))
    {
        return Ok(waiting);
    }
    let request = state.storage.create_login_request(wanted).await?;
    record(state, &request, "asked", None).await?;
    announce_session_updated(&state.broadcast, request.session_id);
    Ok(request)
}

/// Store the login the person entered for a request, for `caller`.
pub(crate) async fn store(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    id: Uuid,
    entered: StoreRequestedLoginRequest,
) -> Result<LoginRequest, GatewayError> {
    let request = waiting(state, id).await?;
    let mut details = entered.details;
    // The person is answering this agent, so the login is one it may use.
    if let Some(agents) = &mut details.agents
        && !agents.contains(&request.agent_id)
    {
        agents.push(request.agent_id.clone());
    }
    let (scope_kind, scope_id) = match entered.site {
        Some(site) => (SITE_SCOPE, Some(site)),
        None => (GLOBAL_SCOPE, None),
    };
    let secrets = SecretManager::for_changes(state, caller);
    let login = secrets
        .create_secret(CreateSecretRequest {
            name: entered.name,
            material_kind: entered.material_kind,
            owner_kind: PERSON_OWNER.into(),
            backend_kind: MANAGED_BACKEND.into(),
            scope_kind: scope_kind.into(),
            scope_id,
            metadata: None,
            value: Some(entered.value),
            external_reference: None,
            details,
        })
        .await?;
    let Some(settled) = state
        .storage
        .settle_login_request(id, Some(login.id))
        .await?
    else {
        // Somebody settled it from another window meanwhile.
        secrets.remove_secret(login.id).await?;
        return Err(GatewayError::ValidationError(ALREADY_SETTLED.into()));
    };
    carry_on(state, &settled, &login.name).await;
    // Another conversation may be waiting for the same login.
    settle_with(state, login.id, &login.name).await?;
    Ok(settled)
}

/// Decline to store a login.
pub(crate) async fn decline(state: &AppState, id: Uuid) -> Result<LoginRequest, GatewayError> {
    waiting(state, id).await?;
    let declined = state
        .storage
        .settle_login_request(id, None)
        .await?
        .ok_or_else(|| GatewayError::ValidationError(ALREADY_SETTLED.into()))?;
    carry_on(state, &declined, &declined.name).await;
    Ok(declined)
}

/// Settle every request still waiting for a login of this name, once the
/// person has stored one, whether in Settings or for one of the requests.
pub(crate) async fn settle_with(
    state: &AppState,
    login_id: Uuid,
    name: &str,
) -> Result<(), GatewayError> {
    for request in state.storage.waiting_login_requests(None).await? {
        if same_login_name(&request.name, name)
            && let Some(settled) = state
                .storage
                .settle_login_request(request.id, Some(login_id))
                .await?
        {
            carry_on(state, &settled, name).await;
        }
    }
    Ok(())
}

async fn waiting(state: &AppState, id: Uuid) -> Result<LoginRequest, GatewayError> {
    let request = state.storage.get_login_request(id).await?.ok_or_else(|| {
        GatewayError::Storage(swage_core::StorageError::NotFound {
            entity: "login request".into(),
            id: id.to_string(),
        })
    })?;
    if request.state != swage_storage::LoginRequestState::Waiting {
        return Err(GatewayError::ValidationError(ALREADY_SETTLED.into()));
    }
    Ok(request)
}

/// Tell the conversation that asked how its request was settled. What the
/// person did stands whether or not this succeeds: asked again, they would
/// find the login already stored.
async fn carry_on(state: &AppState, request: &LoginRequest, name: &str) {
    if let Err(error) = tell(state, request, name).await {
        tracing::warn!(request = %request.id, %error, "a conversation was not told how its request for a login was settled");
    }
}

/// Record how a request was settled and queue the word of it, from which the
/// agent goes on. `name` is what the login was stored as, which the person may
/// have changed.
async fn tell(state: &AppState, request: &LoginRequest, name: &str) -> Result<(), GatewayError> {
    record(state, request, request.state.as_str(), Some(name)).await?;
    announce_session_updated(&state.broadcast, request.session_id);
    let told = if request.secret_id.is_some() {
        format!(
            "The login you asked for as \"{}\" is now stored in Swage as `login:{name}`. `list` in \
             the `login` tool shows how you may use it. Carry on with what you needed it for.",
            request.name
        )
    } else {
        format!(
            "The person chose not to store the login you asked for as \"{}\". Do what you can \
             without it and say what is left undone. Ask for it again only if they bring it up.",
            request.name
        )
    };
    let asked_in = match request.turn_id {
        Some(turn_id) => state.storage.get_turn(turn_id).await?,
        None => None,
    }
    .map(|turn| turn.thread_id);
    let in_thread = |thread_id| {
        crate::thread_selection::resolve_thread_for_session(
            state.storage.as_ref(),
            request.session_id,
            thread_id,
        )
    };
    // A branch abandoned since takes no more turns, so the word of it goes to
    // the main thread.
    let thread = match in_thread(asked_in).await {
        Err(_) if asked_in.is_some() => in_thread(None).await,
        found => found,
    }?;
    let found_holding = state
        .turn_ownership
        .session(request.session_id)
        .holder()
        .await;
    crate::turn_queue::queue_input(
        state,
        request.session_id,
        thread.id,
        crate::turn::TurnInput::text(&told).with_origin(MessageOrigin::Platform),
        found_holding,
    )
    .await?;
    Ok(())
}

async fn record(
    state: &AppState,
    request: &LoginRequest,
    what: &str,
    stored_as: Option<&str>,
) -> Result<(), GatewayError> {
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: format!("login-request-{}", Uuid::new_v4()),
            session_id: Some(request.session_id),
            entity_kind: "login_request".into(),
            entity_id: request.id.to_string(),
            event_kind: format!("login_request_{what}"),
            summary: format!("login request {what}"),
            metadata: serde_json::json!({
                "name": request.name,
                "stored_as": stored_as,
                "purpose": request.purpose,
                "material_kind": request.material_kind,
                "site": request.site,
                "agent_id": request.agent_id,
                "turn_id": request.turn_id,
                "secret_id": request.secret_id,
            }),
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
