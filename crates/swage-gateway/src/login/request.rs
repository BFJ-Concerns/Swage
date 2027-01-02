//! A login an agent asks the person to store, from the asking to the agent
//! carrying on.
//!
//! The agent's call records what it wants and returns at once. The person
//! enters the login in a box of Swage's own, shown in the conversation that
//! asked and in Settings under Logins, and the box sends it straight to the
//! list every login is kept in. The value is in no message, so no model, no
//! linked channel and no record of the conversation has it. The conversation
//! is then told that the login is there, or that the person said no, and the
//! agent goes on from that (`crate::resumption`). A request waits through a
//! restart until somebody settles it.
//!
//! A request is met by a stored login of its name and kind that the asking
//! agent may use, and that can be used where the agent needs it: on the website
//! it named, or by a program. A separate addition that would answer it is
//! refused. The person may have one that fits and leaves the agent out. The
//! agent is not told of it, and the box shows it to the person, who can let the
//! agent use it ([`allow`]) or enter another. One of that name that does not fit
//! is shown there too, since the one they enter then needs another name.
//!
//! An agent that asks again under the same name with the website, the kind or
//! the user name changed is putting its request right. The new request takes the
//! first one's place.

use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::hosting::{
    CreateSecretRequest, LoginRequest, StoreRequestedLoginRequest, WaitingLoginRequest,
};
use swage_storage::{NewAuditEvent, NewLoginRequest, SecretRecord};

use super::{admits, announce_logins_changed};

use crate::config_change::ConfigChangeCaller;
use crate::secret::{
    GLOBAL_SCOPE, MANAGED_BACKEND, PERSON_OWNER, SITE_SCOPE, SecretManager, is_login,
    presented_by_swage, same_login_name, site_scope_origin,
};
use crate::service::announce_session_updated;
use crate::state::AppState;

const ALREADY_SETTLED: &str =
    "That login has already been stored, or the request for it declined. Nothing was changed.";

/// The logins called `name` that an agent could be allowed to use, among those
/// that can be used now. One kept for a provider or a plugin is for no agent.
fn openable<'a>(
    usable: &'a [SecretRecord],
    name: &'a str,
) -> impl Iterator<Item = &'a SecretRecord> {
    usable.iter().filter(move |login| {
        [GLOBAL_SCOPE, SITE_SCOPE].contains(&login.scope_kind.as_str())
            && same_login_name(&login.name, name)
    })
}

/// Whether `login` is what `request` asks for, whoever may use it.
pub(crate) fn fits(login: &SecretRecord, request: &LoginRequest) -> bool {
    request.is_served_by(
        &login.name,
        &login.material_kind,
        (&login.scope_kind, login.scope_id.as_deref()),
    )
}

/// Refuse to ask for a login under the name of one the agent has: the person
/// could store no other under it.
async fn refuse_one_it_has(state: &AppState, wanted: &NewLoginRequest) -> Result<(), GatewayError> {
    let invalid = |message: String| Err(GatewayError::ValidationError(message));
    let usable = state.secret_manager.usable_logins().await?;
    let stored: Vec<_> = openable(&usable, &wanted.name).collect();
    if !stored.is_empty() {
        // One that leaves this agent out is the person's to open to it, and
        // the box they answer in offers that.
        let its_own = stored.iter().find(|login| admits(login, &wanted.agent_id));
        return match its_own {
            Some(login) => invalid(format!(
                "a login called \"{}\" is already stored: a `{}` {}. If that is the one you \
                 need, `list` shows how you may use it, and the person can change its value in \
                 Settings, under Logins, if it no longer works. If you need one for another \
                 account, of another kind, or for somewhere this one cannot be used, `ask` for it \
                 under a different `name`",
                login.name,
                login.material_kind,
                login.scope_id.as_deref().map_or_else(
                    || "for any website or program".to_owned(),
                    |site| format!("for {site} alone")
                ),
            )),
            None => Ok(()),
        };
    }
    if let Some(login) = state.storage.list_secrets().await?.iter().find(|login| {
        is_login(login)
            && same_login_name(&login.name, &wanted.name)
            && admits(login, &wanted.agent_id)
    }) {
        return invalid(format!(
            "a login called \"{}\" is stored but cannot be used as it stands; the person can \
             change that in Settings, under Logins",
            login.name
        ));
    }
    Ok(())
}

/// Ask the person to store a login. An agent that asks again for one that is
/// still waiting in the same conversation makes the same request, or puts it
/// right.
pub(crate) async fn ask(
    state: &AppState,
    mut wanted: NewLoginRequest,
) -> Result<LoginRequest, GatewayError> {
    let invalid = |message: String| Err(GatewayError::ValidationError(message));
    wanted.name = wanted.name.trim().to_owned();
    if wanted.name.is_empty() {
        return invalid("the login needs a name".into());
    }
    wanted.material_kind = wanted.material_kind.trim().to_owned();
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
    wanted.session_id = crate::resumption::conversation_of(state, wanted.session_id).await?;
    let waiting: Vec<_> = state
        .storage
        .waiting_login_requests(Some(wanted.session_id))
        .await?
        .into_iter()
        .filter(|request| request.agent_id == wanted.agent_id && request.asks_for(&wanted.name))
        .collect();
    if waiting.is_empty() {
        refuse_one_it_has(state, &wanted).await?;
    }
    let mut replaces = None;
    for request in waiting {
        if request.turn_id == wanted.turn_id && !wanted.puts_right(&request) {
            return Ok(request);
        }
        if !crate::resumption::stopped(state, request.session_id, request.turn_id).await? {
            // The same box, which is then this turn's.
            continue;
        }
        // Keep only one box. A stale window must never be able to
        // answer for different work under the old question's id.
        replaces = Some(request.id);
        // Left out, the user name stays as it was, as in a request put right.
        wanted.username = wanted.username.or(request.username);
    }
    wanted.schedule_ids =
        crate::resumption::schedules_of(state, wanted.session_id, wanted.turn_id).await?;
    wanted.schedule_routing =
        crate::resumption::schedule_routing_of(state, wanted.session_id, wanted.turn_id).await?;
    let (request, new) = state.storage.create_login_request(wanted, replaces).await?;
    state
        .storage
        .create_audit_event(NewAuditEvent::login_request(&request, None))
        .await?;
    if !new {
        return Ok(request);
    }
    announce_session_updated(&state.broadcast, request.session_id);
    // The person can have added the login since it was looked for above, and
    // whatever settled the requests it met came too early for this one.
    settle_met(state).await?;
    Ok(request)
}

/// The requests waiting for the person, in one conversation or in all, each
/// with the login of its name they already have: one that fits and leaves out
/// the agent that asked, or else one that does not fit.
pub(crate) async fn list_waiting(
    state: &AppState,
    session_id: Option<Uuid>,
) -> Result<Vec<WaitingLoginRequest>, GatewayError> {
    let requests = state.storage.waiting_login_requests(session_id).await?;
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let usable = state.secret_manager.usable_logins().await?;
    let secrets = SecretManager::for_changes(state, ConfigChangeCaller::OPERATOR_HTTP);
    Ok(requests
        .into_iter()
        .map(|request| {
            let stored = openable(&usable, &request.name).max_by_key(|login| fits(login, &request));
            WaitingLoginRequest {
                already_stored_fits: stored.is_some_and(|login| fits(login, &request)),
                already_stored: stored.map(|login| secrets.shown(login.clone())),
                request,
            }
        })
        .collect())
}

/// Store the login the person entered for a request, for `caller`.
pub(crate) async fn store(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    id: Uuid,
    entered: StoreRequestedLoginRequest,
) -> Result<LoginRequest, GatewayError> {
    let request = waiting(state, id).await?;
    if presented_by_swage(entered.material_kind.trim()).is_some() {
        return Err(GatewayError::ValidationError(
            "Swage uses that kind of credential itself. Choose a login the agent can use.".into(),
        ));
    }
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
        .create_for_request(
            id,
            CreateSecretRequest {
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
            },
        )
        .await?;
    let settled = state.storage.get_login_request(id).await?.ok_or_else(|| {
        GatewayError::ValidationError("The conversation that asked for this login is gone.".into())
    })?;
    announce_logins_changed(state);
    carry_on(state, &settled, &login.name).await;
    // Another conversation may be waiting for the same login.
    settle_others(state).await;
    Ok(settled)
}

/// Let the agent that asked use `login_id`, the login of that name the person
/// already has, for `caller`.
pub(crate) async fn allow(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    id: Uuid,
    login_id: Uuid,
) -> Result<LoginRequest, GatewayError> {
    let request = waiting(state, id).await?;
    let (settled, name) = SecretManager::for_changes(state, caller)
        .grant_for_request(&request, login_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(
                "The request or login has changed. Check it again in Settings under Logins.".into(),
            )
        })?;
    announce_logins_changed(state);
    carry_on(state, &settled, &name).await;
    settle_others(state).await;
    Ok(settled)
}

/// Decline to give an agent the login it asked for.
pub(crate) async fn decline(state: &AppState, id: Uuid) -> Result<LoginRequest, GatewayError> {
    waiting(state, id).await?;
    let declined = state
        .storage
        .settle_login_request(id, None, None)
        .await?
        .ok_or_else(|| GatewayError::ValidationError(ALREADY_SETTLED.into()))?;
    carry_on(state, &declined, &declined.name).await;
    Ok(declined)
}

/// Settle every request that a stored login now meets: one that fits and that
/// the agent that asked may use. Called whenever a login has been stored,
/// opened to an agent or made usable again.
async fn settle_met(state: &AppState) -> Result<(), GatewayError> {
    let requests = state.storage.waiting_login_requests(None).await?;
    if requests.is_empty() {
        return Ok(());
    }
    let usable = state.secret_manager.usable_logins().await?;
    for request in requests {
        if let Some(login) = usable
            .iter()
            .find(|login| fits(login, &request) && admits(login, &request.agent_id))
            && let Some(settled) = state
                .storage
                .settle_login_request(request.id, Some(login), None)
                .await?
        {
            carry_on(state, &settled, &login.name).await;
        }
    }
    Ok(())
}

/// [`settle_met`] once a login has been stored or opened to an agent, which
/// stands whatever comes of the others: they are looked for again every so
/// often ([`recover`]).
pub(crate) async fn settle_others(state: &AppState) {
    if let Err(error) = settle_met(state).await {
        tracing::warn!(%error, "the other requests a login meets could not be settled yet");
    }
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

/// Called at startup and periodically. A failed write or a caller going
/// away leaves the answer pending. Enqueuing is idempotent by request id.
pub(crate) async fn recover(state: &AppState) -> Result<(), GatewayError> {
    for (request, name) in state.storage.pending_login_answers().await? {
        carry_on(state, &request, &name).await;
    }
    settle_met(state).await
}

/// The answer itself stands even when delivery needs another attempt.
async fn carry_on(state: &AppState, request: &LoginRequest, name: &str) {
    if let Err(error) = tell(state, request, name).await {
        tracing::warn!(request = %request.id, %error, "a conversation was not told how its request for a login was settled");
    }
}

/// Queue the word of how a request was settled, from which the
/// agent goes on. `name` is what the login was stored as, which the person may
/// have changed.
async fn tell(state: &AppState, request: &LoginRequest, name: &str) -> Result<(), GatewayError> {
    announce_session_updated(&state.broadcast, request.session_id);
    let conversation = state.storage.get_session(request.session_id).await?;
    // A helper's request is taken up by the agent that gave it its work.
    let own = conversation.is_none_or(|session| session.agent_id == request.agent_id);
    let (asked_as, agent) = (&request.name, &request.agent_id);
    let told = match (
        request.state == swage_storage::LoginRequestState::Stored,
        own,
    ) {
        (true, true) => format!(
            "The login you asked for as \"{asked_as}\" is now stored in Swage as `login:{name}`. \
             `list` in the `login` tool shows how you may use it. Carry on with what you needed it \
             for."
        ),
        (true, false) => format!(
            "The login that the agent `{agent}`, working for this conversation, asked for as \
             \"{asked_as}\" is now stored in Swage as `login:{name}`, and that agent may use it. \
             Carry on with what it was needed for."
        ),
        (false, true) => format!(
            "The person chose not to give you the login you asked for as \"{asked_as}\". Do what \
             you can without it and say what is left undone. Ask for it again only if they bring \
             it up."
        ),
        (false, false) => format!(
            "The person chose not to give the agent `{agent}`, working for this conversation, the \
             login it asked for as \"{asked_as}\". Do what you can without it and say what is \
             left undone. Ask for it again only if they bring it up."
        ),
    };
    let schedules = state.storage.login_request_schedules(request.id).await?;
    let schedule_routing = state
        .storage
        .login_request_schedule_routing(request.id)
        .await?;
    crate::resumption::take_up(
        state,
        request.session_id,
        crate::resumption::Answered {
            kind: "login_request",
            id: request.id,
            asked_in: request.turn_id,
            schedules: &schedules,
            schedule_routing: schedule_routing.as_deref(),
            asked_at: Vec::new(),
            answered_from: None,
            word: &told,
            shown: None,
        },
    )
    .await?;
    state.storage.finish_login_answer(request.id).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
