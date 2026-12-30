//! When a model is asked what it does.
//!
//! - **Which of OpenAI's APIs it answers** is asked before anything else is
//!   sent to it ([`before_use`]). If the greeting cannot leave, the actual
//!   request still tries the configured route under its own rules.
//!   What is found stands until the provider's address or key changes, or a
//!   person asks for a check. Where asking failed, the next use asks again.
//! - **Everything else** is asked the first time the model is used, or when
//!   a person switches it on, adds it or makes it a default. It waits until
//!   no turn is running, so a server that answers one request at a time is
//!   not held from a person's. Only what neither a person, the listing nor
//!   an earlier check answers is asked, so it happens once. A question whose
//!   requests failed is asked again at a use half an hour or more later; one
//!   whose replies could not settle it waits for a person to ask.
//! - **A person's Check again** ([`check_model`]) asks everything the
//!   listing leaves open, whatever is held.
//!
//! A model reached through an installed program or a plugin's adapter is
//! never asked: Swage sends it no earlier reasoning, and the program or the
//! adapter settles the rest.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use swage_config::{
    CapabilitySource, Checked, CheckedCapabilities, ModelConnection, ModelEndpointConfig,
    OpenAiApi, Protocol, ProviderAccount, ProviderEndpointConfig, ResolvedConfig, Sourced,
};
use swage_core::ProviderError;
use swage_protocol::client::settings::ModelCheckResponse;
use swage_provider::attribution::{MadeFor, ModelCallPurpose, made_for};
use swage_provider::live_work::{LiveWork, SharedCall};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use super::asking::{
    ApiAnswered, Examination, Miss, Questions, Requests, Subject, Wording, which_api,
};
use super::{CheckFindings, Kept, store_findings};
use crate::error::ApiError;
use crate::model_connection::HeldByConnection;
use crate::provider_keys::ProviderKeys;
use crate::state::AppState;

/// How long after a question's requests failed it is asked again.
const FAILURE_STANDS: chrono::Duration = chrono::Duration::minutes(30);
/// How long a turn goes without asking again which API answers after none
/// did: long enough that one turn's several calls ask once.
const API_FAILURE_STANDS: Duration = Duration::from_secs(60);
/// How long no turn has to have been running before a check starts by
/// itself, and the longest it waits for that.
const QUIET: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(5)
};
const LONGEST_WAIT: Duration = Duration::from_secs(600);
/// The most models one save has asked about. A save that brings more is a
/// person taking a listing over, and each is left to its first use.
const MOST_FROM_ONE_SAVE: usize = 3;

/// The checks of models waiting and under way.
#[derive(Default)]
pub struct ModelChecks {
    /// Set while the gateway serves: nothing is asked by itself before.
    started: AtomicBool,
    stopping: CancellationToken,
    under_way: TaskTracker,
    /// Held by a check that started by itself, so that they run singly.
    by_itself: tokio::sync::Mutex<()>,
    // Two entries may reach one connection but publish to different rows.
    models: HeldByConnection<ProviderChecks>,
}

type ProviderChecks = Arc<Mutex<HashMap<String, HeldModel>>>;

/// What is held of one model on one endpoint while the gateway runs.
#[derive(Clone, Default)]
struct HeldModel {
    /// Held while the model is asked which API it answers.
    asking_api: Arc<tokio::sync::Mutex<()>>,
    /// Held while the model is checked.
    checking: Arc<tokio::sync::Mutex<()>>,
    /// The task owns the check and its callers' work. The catalogue
    /// can join or cancel it only while the task is alive.
    queued: Weak<Queued>,
    checks: Vec<Weak<CheckWork>>,
    api: Option<ApiAttempt>,
}

/// Each check can be stopped by a refusal elsewhere on the account.
/// Only the check sees that refusal. The work of its callers remains
/// independent unless their own shared request meets a refusal.
struct CheckWork {
    own: LiveWork,
    shared: SharedCall,
}

impl HeldModel {
    fn watch(&mut self, target: &Target, caller: &LiveWork) -> Arc<CheckWork> {
        let own = LiveWork::default().for_account(target.connection.account.clone());
        let shared = SharedCall::new(&own);
        shared.include(caller);
        let check = Arc::new(CheckWork { own, shared });
        self.checks.retain(|entry| entry.strong_count() > 0);
        self.checks.push(Arc::downgrade(&check));
        check
    }
}

/// A check waiting for a quiet gateway or already asking questions.
/// The record names the sessions known when the check starts. The work
/// a request serves can still grow while that request is being prepared.
struct Queued {
    stop: CancellationToken,
    work: Arc<CheckWork>,
    sessions: Mutex<Vec<Uuid>>,
}

impl Queued {
    fn sessions(&self) -> std::sync::MutexGuard<'_, Vec<Uuid>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ask_for(&self, sessions: Vec<Uuid>) {
        let mut asking = self.sessions();
        for session in sessions {
            if !asking.contains(&session) {
                asking.push(session);
            }
        }
    }
}

#[derive(Clone)]
struct ApiAttempt {
    answer: Result<Option<OpenAiApi>, ProviderError>,
    asked: Instant,
}

impl ApiAttempt {
    fn new(answered: &Result<ApiAnswered, Miss>) -> Self {
        Self {
            answer: match answered {
                Ok(answered) => Ok(Some(answered.api)),
                Err(Miss::Stopped(error)) => Err(error.clone()),
                Err(_) => Ok(None),
            },
            asked: Instant::now(),
        }
    }

    fn still_holds(&self, state: &AppState, target: &Target) -> bool {
        match self.answer {
            Ok(Some(_)) => true,
            _ if self.asked.elapsed() >= API_FAILURE_STANDS => false,
            Ok(None) => true,
            Err(_) => !state
                .provider_standings
                .recovered(&target.connection.account, self.asked),
        }
    }
}

/// A refusal concerns every waiting check on the account that sent the key.
#[derive(Clone)]
pub(crate) struct PendingChecks {
    checks: Arc<ModelChecks>,
    account: ProviderAccount,
}

impl PendingChecks {
    pub(crate) fn new(checks: &Arc<ModelChecks>, account: ProviderAccount) -> Self {
        Self {
            checks: Arc::clone(checks),
            account,
        }
    }

    pub(crate) fn work(&self) -> LiveWork {
        LiveWork::current()
            .unwrap_or_default()
            .for_account(self.account.clone())
    }

    pub(crate) fn failed(&self, work: &LiveWork, error: &ProviderError) {
        if work.refused(error) {
            for entries in self.checks.models.on_account(&self.account) {
                for model in entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .values()
                {
                    for check in model.checks.iter().filter_map(Weak::upgrade) {
                        check.own.refused(error);
                    }
                    if let Some(queued) = model.queued.upgrade() {
                        queued.stop.cancel();
                    }
                }
            }
        }
    }
}

impl ModelChecks {
    /// Let models be asked from here on.
    pub(crate) fn start(&self) {
        self.started.store(true, Ordering::Release);
    }

    /// Stop what is being asked, and ask nothing more.
    pub(crate) fn stop(&self) {
        self.started.store(false, Ordering::Release);
        self.stopping.cancel();
    }

    /// Wait until nothing is waiting or under way.
    pub(crate) async fn drained(&self) {
        self.under_way.close();
        self.under_way.wait().await;
        self.under_way.reopen();
    }

    /// `model` spoken to in the API it was found to answer since its
    /// configuration was read. What is found is held at once, and saved a
    /// moment later.
    fn with_api_found(&self, model: Target, config: &ResolvedConfig) -> Target {
        if !model.endpoint.asks_which_api() || model.known_api().is_some() {
            return model;
        }
        match self.held(&model, |held| {
            held.api
                .as_ref()
                .and_then(|a| a.answer.as_ref().ok().copied().flatten())
        }) {
            Some(api) => model.with_api(api, config),
            None => model,
        }
    }

    fn cancelled(&self, target: &Target) -> bool {
        self.held(target, |held| {
            held.queued
                .upgrade()
                .is_some_and(|queued| queued.stop.is_cancelled())
        })
    }

    fn held<T>(&self, model: &Target, change: impl FnOnce(&mut HeldModel) -> T) -> T {
        let entries = self.models.of(model.connection.clone());
        let mut models = entries.lock().unwrap_or_else(PoisonError::into_inner);
        change(models.entry(model.model.provider_id.clone()).or_default())
    }
}

/// One model on the provider endpoint it is asked at.
#[derive(Clone)]
pub(super) struct Target {
    pub(super) connection: ModelConnection,
    keys: ProviderKeys,
    endpoint: ProviderEndpointConfig,
    model: ModelEndpointConfig,
}

impl Target {
    /// The model `key` of `config`, where it is one that can be asked.
    async fn of(
        config: &ResolvedConfig,
        key: &str,
        keys: ProviderKeys,
    ) -> Result<Option<Self>, ProviderError> {
        let Some(route) =
            swage_config::resolve_provider_route(&config.models, &config.providers, Some(key))
        else {
            return Ok(None);
        };
        if !can_be_asked(&route.endpoint.protocol) {
            return Ok(None);
        }
        let connection = keys.connection(route.endpoint, route.model).await?;
        Ok(Some(Self {
            keys,
            connection,
            endpoint: route.endpoint.clone(),
            model: route.model.clone(),
        }))
    }

    /// The same model as `config` has it now: with its own row's settings,
    /// where it has one, and what its listing says. `None` where the
    /// provider reaches another endpoint there.
    fn as_saved(&self, config: &ResolvedConfig) -> Option<Self> {
        let (provider_id, model_id) = (&self.model.provider_id, &self.model.model_id);
        let endpoint = config.providers.entries.get(provider_id)?;
        if !super::same_target(endpoint, &self.endpoint) {
            return None;
        }
        let model = Self::named(
            config,
            provider_id,
            model_id,
            endpoint,
            &self.connection.account,
        );
        let connection = ModelConnection::of(endpoint, &model, self.connection.account.key.clone());
        Some(Self {
            model,
            connection,
            keys: self.keys.clone(),
            endpoint: endpoint.clone(),
        })
    }

    fn named(
        config: &ResolvedConfig,
        provider_id: &str,
        model_id: &str,
        endpoint: &ProviderEndpointConfig,
        account: &ProviderAccount,
    ) -> ModelEndpointConfig {
        let row = config
            .models
            .every_row()
            .map(|(_, row)| row)
            .filter(|row| row.provider_id == provider_id && row.model_id == model_id)
            // The owner's row before the listing's, where both name it.
            .min_by_key(|row| row.from_listing)
            .cloned()
            .unwrap_or_default();
        let listings = &config.models.listings;
        let (checked, served_api) = findings(config, provider_id, model_id, endpoint, account);
        ModelEndpointConfig {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            listed: listings
                .for_provider(provider_id, endpoint)
                .and_then(|listing| listing.models.get(model_id))
                .map(|model| model.listed.clone())
                .unwrap_or_default(),
            checked,
            served_api,
            ..row
        }
    }

    pub(super) async fn saved(
        config: &ResolvedConfig,
        provider_id: &str,
        model_id: &str,
        keys: ProviderKeys,
    ) -> Result<Option<Self>, ProviderError> {
        let Some(endpoint) = config.providers.entries.get(provider_id) else {
            return Ok(None);
        };
        let identity = ModelEndpointConfig {
            model_id: model_id.to_owned(),
            ..Default::default()
        };
        let connection = keys.connection(endpoint, &identity).await?;
        let model = Self::named(config, provider_id, model_id, endpoint, &connection.account);
        let connection = ModelConnection::of(endpoint, &model, connection.account.key);
        Ok(Some(Self {
            model,
            connection,
            keys,
            endpoint: endpoint.clone(),
        }))
    }

    /// The API the model is known to answer: `None` where it has yet to be
    /// asked, or did not answer.
    fn known_api(&self) -> Option<OpenAiApi> {
        known_api(&self.model)
    }

    fn with_api(mut self, api: OpenAiApi, config: &ResolvedConfig) -> Self {
        self.connection = self.connection.over(Some(api).into());
        self.model.served_api = Some(Sourced {
            value: api,
            source: CapabilitySource::Check,
        });
        // The row may have been projected for the other API before discovery.
        let mut selected = self.endpoint.clone();
        selected.api = Some(api);
        self.model.checked = findings(
            config,
            &self.model.provider_id,
            &self.model.model_id,
            &selected,
            &self.connection.account,
        )
        .0;
        self
    }

    /// The API to ask the other questions over, on an endpoint that speaks
    /// one of OpenAI's.
    fn spoken_to_in(&self) -> Option<OpenAiApi> {
        match self.model.served_over(&self.endpoint.protocol) {
            Protocol::OpenAi => Some(OpenAiApi::ChatCompletions),
            Protocol::OpenAiResponses => Some(OpenAiApi::Responses),
            _ => None,
        }
    }

    /// What is worth asking the model: what its listing leaves open, and,
    /// unless a person asks for all of it, only what neither its own
    /// settings nor an earlier check answers.
    fn questions(&self, all: bool) -> Questions {
        let protocol = self.model.served_over(&self.endpoint.protocol);
        let own = &self.model.capabilities;
        let checked = &self.model.checked;
        let open = |own: Option<bool>, checked: Option<Checked<bool>>| {
            all || (own.is_none()
                && checked.is_none_or(|checked| {
                    checked.failed && chrono::Utc::now() - checked.checked_at > FAILURE_STANDS
                }))
        };
        let reasons =
            self.model.listed.reasons != Some(false) && protocol.supports_reasoning_replay();
        let takes_tools = own.supports_tools.or(self.model.listed.supports_tools);
        Questions {
            accepts_supplied_reasoning: reasons
                && open(
                    own.accepts_supplied_reasoning,
                    checked.accepts_supplied_reasoning,
                ),
            drops_earlier_reasoning: reasons
                && open(own.drops_earlier_reasoning, checked.drops_earlier_reasoning),
            reads_images: protocol.carries_images()
                && self.model.listed.reads_images.is_none()
                && open(own.reads_images, checked.reads_images),
            tools: takes_tools != Some(false)
                && ((takes_tools.is_none() && open(None, checked.supports_tools))
                    || (self.model.listed.several_tool_calls.is_none()
                        && open(own.several_tool_calls, checked.several_tool_calls))),
        }
    }
}

/// A key replaced in place can leave the previous account's API and
/// answers in the running catalogue until the next sweep.
fn findings(
    config: &ResolvedConfig,
    provider_id: &str,
    model_id: &str,
    endpoint: &ProviderEndpointConfig,
    account: &ProviderAccount,
) -> (CheckedCapabilities, Option<Sourced<OpenAiApi>>) {
    let listings = &config.models.listings;
    if listings
        .checks
        .get(provider_id)
        .is_some_and(|held| held.key != account.key)
    {
        (CheckedCapabilities::default(), endpoint.settled_api(None))
    } else {
        listings.found_of(provider_id, endpoint, model_id)
    }
}

/// The API a check found `model` to answer.
fn known_api(model: &ModelEndpointConfig) -> Option<OpenAiApi> {
    model
        .served_api
        .filter(|api| api.source == CapabilitySource::Check)
        .map(|api| api.value)
}

/// Whether Swage itself sends a model on `protocol` its requests.
fn can_be_asked(protocol: &Protocol) -> bool {
    !protocol.runs_installed_program() && *protocol != Protocol::Plugin
}

/// Find out what has to be known of the model `key` of `config` before a
/// request can be made to it, and have the rest found out later. Returns
/// `config` with what was found, where something was.
///
/// The requests belong to the supplied sessions, or to the caller's
/// current attribution if none was supplied.
pub(crate) async fn before_use(
    state: &AppState,
    config: &ResolvedConfig,
    key: &str,
    sessions: Option<Vec<Uuid>>,
) -> Result<Option<Box<ResolvedConfig>>, ProviderError> {
    if !state.model_checks.started.load(Ordering::Acquire) {
        return Ok(None);
    }
    let keys = ProviderKeys::for_call(state);
    let mut revised = keys.without_stale_findings(config, key).await;
    let current = revised.as_deref().unwrap_or(config);
    let target = match Target::of(current, key, keys).await {
        Ok(Some(target)) => target,
        Ok(None) => return Ok(None),
        // Without its key a model cannot be asked anything. Only a request
        // that waits for the answer fails here: any other goes on to the
        // adapter, which says why it sent nothing and has that recorded.
        Err(error) => {
            let waits_for_the_api = swage_config::resolve_provider_route(
                &current.models,
                &current.providers,
                Some(key),
            )
            .is_some_and(|route| {
                route.endpoint.asks_which_api() && known_api(route.model).is_none()
            });
            return if waits_for_the_api {
                Err(error)
            } else {
                Ok(revised)
            };
        }
    };
    let sessions = match sessions {
        Some(sessions) => sessions,
        None => {
            let mut causes = swage_provider::attribution::current_purpose()
                .map(|purpose| purpose.causing_sessions().to_vec())
                .unwrap_or_default();
            if let Some(attribution) = swage_provider::attribution::current_attribution()
                && (causes.is_empty() || causes.first() == Some(&attribution.session_id))
            {
                if causes.is_empty() {
                    causes.push(attribution.session_id);
                }
                // A check has no turn of its own, so a continuation's
                // initiating sessions must travel with it explicitly.
                if let Some(turn) = attribution.turn_id {
                    match crate::work_behind::kept(state, crate::work_behind::TURN, turn).await {
                        Ok(Some(work)) => causes.extend(work.requested()),
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(%turn, %error, "could not read what started a model check")
                        }
                    }
                }
            }
            causes
        }
    };
    // A lookup and the questions it leaves for later serve the same work.
    let work = LiveWork::current().unwrap_or_default();
    if target.endpoint.asks_which_api() && target.known_api().is_none() {
        // A task of its own, so that a turn stopped meanwhile leaves the
        // answer to the next.
        let asked = {
            let (state, config, target) = (state.clone(), current.clone(), target.clone());
            let tracker = state.model_checks.under_way.clone();
            let sessions = sessions.clone();
            let check = state
                .model_checks
                .held(&target, |held| held.watch(&target, &work));
            tracker.spawn(async move {
                check
                    .shared
                    .within(api_for_use(&state, &config, &target, sessions))
                    .await
            })
        };
        let Some(api) = asked.await.ok().transpose()?.flatten() else {
            // Leave discovery for the next use. Queuing the remaining
            // questions now would immediately repeat an unsent greeting.
            return Ok(revised);
        };
        let served = target.clone().with_api(api, current);
        let current = revised.get_or_insert_with(|| Box::new(config.clone()));
        for model in current.models.entries.values_mut() {
            if model.provider_id == target.model.provider_id
                && model.model_id == target.model.model_id
            {
                model.served_api = served.model.served_api;
                model.checked = served.model.checked.clone();
            }
        }
    }
    queue(state, target, sessions, &work);
    Ok(revised)
}

/// Which API the model answers, asked once however many callers want it.
async fn api_for_use(
    state: &AppState,
    config: &ResolvedConfig,
    target: &Target,
    sessions: Vec<Uuid>,
) -> Result<Option<OpenAiApi>, ProviderError> {
    let checks = &state.model_checks;
    let asking = checks.held(target, |held| Arc::clone(&held.asking_api));
    let _asking = asking.lock().await;
    // Found by an earlier run, or since the caller read its configuration.
    let saved = target.as_saved(&state.active_config());
    if let Some(api) = saved.as_ref().and_then(Target::known_api) {
        return Ok(Some(api));
    }
    if let Some(attempt) = checks.held(target, |held| held.api.clone())
        && attempt.still_holds(state, target)
    {
        return attempt.answer;
    }
    let sent = Requests::default();
    let answered = tokio::select! {
        () = checks.stopping.cancelled() => return Ok(None),
        answered = made_for(
            MadeFor::outside_a_session(ModelCallPurpose::ModelCheck, sessions.iter().copied()),
            async {
                let wording = Wording::chosen(state, config, sessions.first().copied()).await?;
                which_api(state, &target.keys, config, &target.endpoint, &target.model, wording, &sent).await
            },
        ) => answered,
    };
    // A request that never left says nothing about either API.
    if let Err(miss) = &answered
        && let Some(refusal) = miss.held_back()
    {
        // A key failure applies to both calls. A wrapper decision or
        // connection failure belongs to the greeting alone.
        return if refusal.is_key_failure() {
            Err(refusal)
        } else {
            Ok(None)
        };
    }
    let attempt = ApiAttempt::new(&answered);
    checks.held(target, |held| held.api = Some(attempt.clone()));
    let failed_before = saved
        .and_then(|saved| saved.model.checked.api)
        .is_some_and(|checked| checked.failed);
    if answered.is_err() && failed_before {
        return attempt.answer;
    }
    // Kept by a task of its own: a caller may hold the configuration while
    // it waits for the answer.
    let (state, target) = (state.clone(), target.clone());
    let tracker = state.model_checks.under_way.clone();
    tracker.spawn(async move { keep(&state, &target, None, api_finding(&answered)).await });
    attempt.answer
}

fn api_finding(answered: &Result<ApiAnswered, Miss>) -> CheckedCapabilities {
    CheckedCapabilities {
        api: Some(Checked {
            answer: answered.as_ref().ok().map(|answered| answered.api),
            failed: answered.is_err(),
            checked_at: chrono::Utc::now(),
        }),
        ..CheckedCapabilities::default()
    }
}

/// Keep `found`. A finding that cannot be kept costs asking again and stops
/// nothing, so a check no person waits on only logs it.
async fn keep(
    state: &AppState,
    target: &Target,
    upstream: Option<&str>,
    found: CheckedCapabilities,
) {
    if let Err(error) = keep_for(state, target, upstream, found).await {
        tracing::warn!(
            provider = target.model.provider_id,
            model = target.model.model_id,
            error = %error,
            "could not keep what a check of a model found"
        );
    }
}

async fn keep_for(
    state: &AppState,
    target: &Target,
    upstream: Option<&str>,
    found: CheckedCapabilities,
) -> Result<Kept, ApiError> {
    store_findings(
        state,
        CheckFindings {
            provider_id: &target.model.provider_id,
            connection: &target.connection,
            upstream,
            found,
        },
    )
    .await
}

/// Have what is still open about a model found out once no turn is running.
fn queue(state: &AppState, target: Target, sessions: Vec<Uuid>, work: &LiveWork) {
    let checks = &state.model_checks;
    if !checks.started.load(Ordering::Acquire) {
        return;
    }
    // Findings are kept for the saved provider, so nothing is asked of one
    // only a project's configuration names: it would be asked at every use.
    let config = state.active_config();
    let Some(target) = target.as_saved(&config) else {
        return;
    };
    let target = checks.with_api_found(target, &config);
    let api_open = target.endpoint.asks_which_api() && target.known_api().is_none();
    let to_ask = if api_open {
        // Neither API having answered a moment ago, no question would be.
        !checks.held(&target, |held| {
            held.api
                .as_ref()
                .is_some_and(|attempt| attempt.still_holds(state, &target))
        })
    } else {
        target.questions(false).any()
    };
    if !to_ask {
        return;
    }
    let Some(queued) = checks.held(&target, |held| {
        if let Some(waiting) = held.queued.upgrade() {
            waiting.work.shared.include(work);
            waiting.ask_for(sessions);
            return None;
        }
        let queued = Arc::new(Queued {
            stop: CancellationToken::new(),
            work: held.watch(&target, work),
            sessions: Mutex::default(),
        });
        queued.ask_for(sessions);
        held.queued = Arc::downgrade(&queued);
        Some(queued)
    }) else {
        return;
    };
    let state = state.clone();
    let tracker = checks.under_way.clone();
    tracker.spawn(async move {
        let checks = Arc::clone(&state.model_checks);
        let checked = async {
            let wait = async {
                let guard = checks.by_itself.lock().await;
                when_quiet(&state).await;
                guard
            };
            let _singly = queued.stop.run_until_cancelled(wait).await?;
            let sessions = queued.sessions().clone();
            let checked = queued
                .work
                .shared
                .within(check(&state, &target, false, sessions.clone()))
                .await;
            if let Ok(Outcome::KeyReplaced(now)) = checked {
                // Another check of the model may already wait on the new
                // key, so this one joins the queue there.
                let (state, work) = (state.clone(), queued.work.shared.callers());
                return Some(Ok(Some((state, *now, sessions, work))));
            }
            Some(checked.map(|_| None))
        };
        let outcome = tokio::select! {
            () = checks.stopping.cancelled() => None,
            outcome = checked => outcome,
        };
        drop(queued);
        match outcome {
            Some(Ok(Some((state, now, sessions, work)))) => queue(&state, now, sessions, &work),
            Some(Err(error)) => tracing::warn!(
                provider = target.model.provider_id,
                model = target.model.model_id,
                error = %error,
                "could not keep what a check of a model found"
            ),
            Some(Ok(None)) | None => {}
        }
    });
}

async fn when_quiet(state: &AppState) {
    let waited = Instant::now();
    let mut quiet_since = Instant::now();
    while waited.elapsed() < LONGEST_WAIT {
        if state.runs_a_turn().await {
            quiet_since = Instant::now();
        } else if quiet_since.elapsed() >= QUIET {
            break;
        }
        tokio::time::sleep(Duration::from_millis(if cfg!(test) { 10 } else { 500 })).await;
    }
}

/// Have checked, for the work of `sessions` where an agent saved, each model
/// the save switched on, added, or made the default or the model for light
/// work, where it is a few of them.
pub(crate) async fn queue_newly_chosen(
    state: &AppState,
    before: &ResolvedConfig,
    after: &ResolvedConfig,
    sessions: &[Uuid],
) {
    let was_offered = |key: &str| {
        before
            .models
            .entries
            .get(key)
            .is_some_and(|row| !row.from_listing)
    };
    let mut chosen: Vec<&str> = after
        .models
        .entries
        .iter()
        .filter(|(key, row)| !row.from_listing && !was_offered(key))
        .map(|(key, _)| key.as_str())
        .collect();
    if chosen.len() > MOST_FROM_ONE_SAVE {
        chosen.clear();
    }
    let defaults = [
        // A default Swage chose for itself is asked at its first use.
        (!after.models.default_is_automatic())
            .then_some((&before.models.default, &after.models.default)),
        Some((&before.models.light, &after.models.light)),
    ];
    for (before, after) in defaults.into_iter().flatten() {
        if before != after && !chosen.contains(&after.as_str()) {
            chosen.push(after);
        }
    }
    if !state.model_checks.started.load(Ordering::Acquire) {
        return;
    }
    let work = LiveWork::current().unwrap_or_default();
    for key in chosen {
        match Target::of(after, key, ProviderKeys::for_call(state)).await {
            Ok(Some(target)) => queue(state, target, sessions.to_vec(), &work),
            Ok(None) => {}
            Err(error) => tracing::warn!(%key,%error,"could not read the key for a model check"),
        }
    }
}

/// Check the saved provider's model again because the work of `sessions`, or
/// where there are none a person, asks: everything its listing leaves open is
/// asked, whatever was found before. The check goes on where the caller
/// stops waiting for it.
pub async fn check_model(
    state: &AppState,
    provider_id: &str,
    model_id: &str,
    sessions: Vec<Uuid>,
) -> Result<ModelCheckResponse, ApiError> {
    let config = state.active_config();
    let endpoint = config
        .providers
        .entries
        .get(provider_id)
        .ok_or_else(|| ApiError::not_found_str("provider", provider_id))?;
    if model_id.trim().is_empty() {
        return Err(ApiError::validation(
            "name the model to check by its provider's own id".to_owned(),
        ));
    }
    if !can_be_asked(&endpoint.protocol) {
        return Err(ApiError::validation(
            "there is nothing to check: this provider's models are reached through a program or \
             a plugin, which decides what they are sent"
                .to_owned(),
        ));
    }
    let target = match Target::saved(
        &config,
        provider_id,
        model_id,
        ProviderKeys::for_call(state),
    )
    .await
    {
        Ok(Some(target)) => target,
        Ok(None) => return Err(ApiError::not_found_str("provider", provider_id)),
        Err(error) => {
            let mut words = error.to_string();
            crate::answer_masking::mask_answer_text(state.storage.as_ref(), &mut words).await;
            return Ok(ModelCheckResponse {
                failed: Some(words),
                through: None,
                requests: 0,
                failures: Vec::new(),
            });
        }
    };
    let state = state.clone();
    let tracker = state.model_checks.under_way.clone();
    let work = LiveWork::current().unwrap_or_default();
    let watch = |state: &AppState, target: &Target, work: &LiveWork| {
        state
            .model_checks
            .held(target, |held| held.watch(target, work))
    };
    let mut requested = watch(&state, &target, &work);
    let mut target = target;
    tracker
        .spawn(async move {
            let stopping = state.model_checks.stopping.clone();
            let checked = async {
                loop {
                    match requested
                        .shared
                        .within(check(&state, &target, true, sessions.clone()))
                        .await?
                    {
                        Outcome::Answered(response) => return Ok(response),
                        Outcome::KeyReplaced(now) => {
                            target = *now;
                            requested = watch(&state, &target, &work);
                        }
                    }
                }
            };
            tokio::select! {
                () = stopping.cancelled() => {
                    Err(ApiError::conflict("Swage is stopping, so the model was not checked".to_owned()))
                }
                checked = checked => checked,
            }
        })
        .await
        .map_err(|error| ApiError::internal(format!("the check ended early: {error}")))?
}

/// What became of a check whose turn to ask had come.
enum Outcome {
    Answered(ModelCheckResponse),
    /// The key it was to ask with was replaced while it waited, so it asked
    /// nothing. This is the same model with the key in force.
    KeyReplaced(Box<Target>),
}

/// Ask what is open about `target`, or with `all` everything a request can
/// tell, and keep what is found.
async fn check(
    state: &AppState,
    target: &Target,
    all: bool,
    sessions: Vec<Uuid>,
) -> Result<Outcome, ApiError> {
    let checks = &state.model_checks;
    let checking = checks.held(target, |held| Arc::clone(&held.checking));
    let _checking = checking.lock().await;
    let unasked = |failed: Option<String>| {
        Outcome::Answered(ModelCheckResponse {
            failed,
            through: None,
            requests: 0,
            failures: Vec::new(),
        })
    };
    if !all && checks.cancelled(target) {
        return Ok(unasked(None));
    }
    let config = state.active_config();
    // The check may have waited minutes, and a key is replaced or revoked
    // so that it is not sent again. Once asking, it keeps to one key.
    match Target::saved(
        &config,
        &target.model.provider_id,
        &target.model.model_id,
        ProviderKeys::for_call(state),
    )
    .await
    {
        Ok(Some(now))
            if now.connection.account != target.connection.account
                && now.connection.account.server == target.connection.account.server =>
        {
            return Ok(Outcome::KeyReplaced(Box::new(now)));
        }
        Ok(_) => {}
        Err(error) => {
            let mut words = error.to_string();
            crate::answer_masking::mask_answer_text(state.storage.as_ref(), &mut words).await;
            return Ok(unasked(Some(words)));
        }
    }
    let Some(target) = target.as_saved(&config) else {
        return Ok(unasked(Some(
            "the provider changed before its model was checked".to_owned(),
        )));
    };
    let sent = Requests::default();
    let target = if all {
        target
    } else {
        checks.with_api_found(target, &config)
    };
    let mut examined = Examined::new(target, all);
    let result = made_for(
        MadeFor::outside_a_session(ModelCallPurpose::ModelCheck, sessions.iter().copied()),
        async {
            let wording = Wording::chosen(state, &config, sessions.first().copied()).await?;
            Box::pin(examine(state, &config, &mut examined, all, wording, &sent)).await
        },
    )
    .await;
    let mut made = sent.made();
    for words in &mut made.failures {
        crate::answer_masking::mask_answer_text(state.storage.as_ref(), words).await;
    }
    let Examined {
        target,
        upstream,
        found,
        ..
    } = examined;
    let kept = keep_for(state, &target, upstream.as_deref(), found).await?;
    let mut failed = match (kept, result) {
        (Kept::Superseded, _) => {
            Some("the provider changed during the check. Check the model again".into())
        }
        (_, Err(miss)) => Some(miss.words()),
        (Kept::KeyUnread(why), Ok(())) => Some(format!(
            "the provider's API key could not be read when the check finished, so what it found \
             was not kept. {why}"
        )),
        (Kept::Changed | Kept::Unchanged, Ok(())) => None,
    };
    if let Some(words) = &mut failed {
        crate::answer_masking::mask_answer_text(state.storage.as_ref(), words).await;
    }
    Ok(Outcome::Answered(ModelCheckResponse {
        failed,
        through: upstream,
        requests: made.sent,
        failures: made.failures,
    }))
}

/// Keep the answers beside the connection they came from even if the
/// next request fails. Unasked questions stay open.
struct Examined {
    target: Target,
    upstream: Option<String>,
    questions: Questions,
    found: CheckedCapabilities,
}

impl Examined {
    fn new(target: Target, all: bool) -> Self {
        let questions = target.questions(all);

        Self {
            target,
            questions,
            upstream: None,
            found: CheckedCapabilities::default(),
        }
    }
}

async fn examine(
    state: &AppState,
    config: &ResolvedConfig,
    examined: &mut Examined,
    all: bool,
    wording: Wording,
    sent: &Requests,
) -> Result<(), Miss> {
    let checks = &state.model_checks;
    let target = &examined.target;
    let mut greeted = None;
    if target.endpoint.asks_which_api() && (all || target.known_api().is_none()) {
        let asking = checks.held(target, |held| Arc::clone(&held.asking_api));
        let _asking = asking.lock().await;
        let previous = checks.held(target, |held| held.api.clone());
        let api = if !all
            && let Some(attempt) = previous.filter(|attempt| attempt.still_holds(state, target))
        {
            let Some(api) = attempt.answer.map_err(Miss::Stopped)? else {
                return Ok(());
            };
            api
        } else {
            let answered = which_api(
                state,
                &target.keys,
                config,
                &target.endpoint,
                &target.model,
                wording,
                sent,
            )
            .await;
            if !matches!(&answered, Err(miss) if miss.held_back().is_some()) {
                checks.held(target, |held| held.api = Some(ApiAttempt::new(&answered)));
                keep(state, target, None, api_finding(&answered)).await;
            }
            let answered = answered?;
            greeted = Some(answered.greeted);
            answered.api
        };
        *examined = Examined::new(target.clone().with_api(api, config), all);
    }
    let target = &examined.target;
    if !examined.questions.any() {
        examined.upstream = greeted.and_then(|greeted| greeted.upstream);
        return Ok(());
    }
    let subject = Subject::new(
        state,
        &target.keys,
        config,
        &target.endpoint,
        &target.model,
        target.spoken_to_in(),
        wording,
        sent,
    );
    let greeted = match greeted {
        Some(greeted) => greeted,
        None => subject.greet().await?,
    };
    examined.upstream = greeted.upstream.clone();
    let result = Examination::new(subject, greeted)
        .await?
        .answer(examined.questions, &mut examined.found)
        .await;
    if !examined.found.is_empty() {
        examined.found.asked_over = target.spoken_to_in();
    }
    result
}
