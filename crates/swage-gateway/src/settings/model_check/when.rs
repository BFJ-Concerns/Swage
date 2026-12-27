//! When a model is asked what it does.
//!
//! - **Which of OpenAI's APIs it answers** is asked before anything else is
//!   sent to it ([`before_use`]), since no request can be made without it.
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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use swage_config::{
    CapabilitySource, Checked, CheckedCapabilities, ModelEndpointConfig, OpenAiApi, Protocol,
    ProviderEndpointConfig, ResolvedConfig, Sourced, model_listing::ListingEndpoint,
};
use swage_core::ProviderError;
use swage_protocol::client::settings::ModelCheckResponse;
use swage_provider::attribution::{MadeFor, ModelCallPurpose, made_for};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use super::asking::{
    ApiAnswered, Examination, Greeted, Miss, Questions, Subject, Wording, which_api,
};
use super::{CheckFindings, Kept, store_findings};
use crate::error::ApiError;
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
    models: Mutex<HashMap<(String, String), HeldModel>>,
}

/// What is held of one model on one endpoint while the gateway runs.
#[derive(Clone, Default)]
struct HeldModel {
    /// Held while the model is asked which API it answers.
    asking_api: Arc<tokio::sync::Mutex<()>>,
    /// Held while the model is checked.
    checking: Arc<tokio::sync::Mutex<()>>,
    /// A check waiting for a quiet gateway. A failed key cancels it.
    queued: Option<Queued>,
    api: Option<ApiAttempt>,
}

/// A check waiting for a quiet gateway, and the sessions whose work asks for
/// it, which each asker adds to until it begins.
#[derive(Clone, Default)]
struct Queued {
    stop: CancellationToken,
    sessions: Arc<Mutex<Vec<Uuid>>>,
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
    key_generation: u64,
}

impl ApiAttempt {
    fn new(answered: &Result<ApiAnswered, Miss>, key_generation: u64) -> Self {
        Self {
            answer: match answered {
                Ok(answered) => Ok(Some(answered.api)),
                Err(Miss::Key(error)) => Err(error.clone()),
                Err(_) => Ok(None),
            },
            asked: Instant::now(),
            key_generation,
        }
    }

    fn still_holds(&self, state: &AppState) -> bool {
        matches!(self.answer, Ok(Some(_)))
            || (self.asked.elapsed() < API_FAILURE_STANDS
                && self.key_generation == state.provider_key_changes())
    }
}

fn endpoint_id(provider: &str, endpoint: &ProviderEndpointConfig) -> String {
    serde_json::to_string(&(provider, ListingEndpoint::of(endpoint)))
        .expect("a provider's endpoint serialises as JSON")
}

/// The checks sharing an adapter's endpoint and key. A failed key makes
/// every pending greeting on this endpoint redundant, across model rows.
#[derive(Clone)]
pub(crate) struct PendingChecks {
    checks: Arc<ModelChecks>,
    endpoint: String,
}

impl PendingChecks {
    pub(crate) fn new(
        checks: &Arc<ModelChecks>,
        provider: &str,
        endpoint: &ProviderEndpointConfig,
    ) -> Self {
        Self {
            checks: Arc::clone(checks),
            endpoint: endpoint_id(provider, endpoint),
        }
    }

    pub(crate) fn failed(&self, error: &ProviderError) {
        if error.is_key_failure() {
            let models = self
                .checks
                .models
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for ((endpoint, _), model) in models.iter() {
                if *endpoint == self.endpoint
                    && let Some(queued) = &model.queued
                {
                    queued.stop.cancel();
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
    fn with_api_found(&self, model: Target) -> Target {
        if !model.endpoint.asks_which_api() || model.known_api().is_some() {
            return model;
        }
        match self.held(&model, |held| {
            held.api
                .as_ref()
                .and_then(|a| a.answer.as_ref().ok().copied().flatten())
        }) {
            Some(api) => model.with_api(api),
            None => model,
        }
    }

    fn cancelled(&self, target: &Target) -> bool {
        self.held(target, |held| {
            held.queued
                .as_ref()
                .is_some_and(|queued| queued.stop.is_cancelled())
        })
    }

    fn held<T>(&self, model: &Target, change: impl FnOnce(&mut HeldModel) -> T) -> T {
        let mut models = self.models.lock().unwrap_or_else(PoisonError::into_inner);
        change(models.entry(model.held_as()).or_default())
    }
}

/// One model on the provider endpoint it is asked at.
#[derive(Clone)]
struct Target {
    endpoint: ProviderEndpointConfig,
    model: ModelEndpointConfig,
}

impl Target {
    /// The model `key` of `config`, where it is one that can be asked.
    fn of(config: &ResolvedConfig, key: &str) -> Option<Self> {
        let route =
            swage_config::resolve_provider_route(&config.models, &config.providers, Some(key))?;
        can_be_asked(&route.endpoint.protocol).then(|| Self {
            endpoint: route.endpoint.clone(),
            model: route.model.clone(),
        })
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
        Some(Self::named(config, provider_id, model_id, endpoint))
    }

    fn named(
        config: &ResolvedConfig,
        provider_id: &str,
        model_id: &str,
        endpoint: &ProviderEndpointConfig,
    ) -> Self {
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
        let (checked, served_api) = listings.found_of(provider_id, endpoint, model_id);
        Self {
            endpoint: endpoint.clone(),
            model: ModelEndpointConfig {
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
            },
        }
    }

    fn held_as(&self) -> (String, String) {
        (
            endpoint_id(&self.model.provider_id, &self.endpoint),
            self.model.model_id.clone(),
        )
    }

    /// The API the model is known to answer: `None` where it has yet to be
    /// asked, or did not answer.
    fn known_api(&self) -> Option<OpenAiApi> {
        self.model
            .served_api
            .filter(|api| api.source == CapabilitySource::Check)
            .map(|api| api.value)
    }

    fn with_api(mut self, api: OpenAiApi) -> Self {
        serve_over(&mut self.model, api);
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

fn serve_over(model: &mut ModelEndpointConfig, api: OpenAiApi) {
    model.served_api = Some(Sourced {
        value: api,
        source: CapabilitySource::Check,
    });
    model.checked = std::mem::take(&mut model.checked).holding_over(Some(api));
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
    let Some(target) = Target::of(config, key) else {
        return Ok(None);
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
    let served = if target.endpoint.asks_which_api() && target.known_api().is_none() {
        // A task of its own, so that a turn stopped meanwhile leaves the
        // answer to the next.
        let asked = {
            let (state, config, target) = (state.clone(), config.clone(), target.clone());
            let tracker = state.model_checks.under_way.clone();
            let sessions = sessions.clone();
            tracker.spawn(async move { api_for_use(&state, &config, &target, sessions).await })
        };
        asked.await.ok().transpose()?.flatten().map(|api| {
            let mut config = config.clone();
            for model in config.models.entries.values_mut() {
                if model.provider_id == target.model.provider_id
                    && model.model_id == target.model.model_id
                {
                    serve_over(model, api);
                }
            }
            Box::new(config)
        })
    } else {
        None
    };
    queue(state, target, sessions);
    Ok(served)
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
    if let Some(attempt) = checks.held(target, |held| held.api.clone())
        && attempt.still_holds(state)
    {
        return attempt.answer;
    }
    // Found by an earlier run, or since the caller read its configuration.
    let saved = target.as_saved(&state.active_config());
    if let Some(api) = saved.as_ref().and_then(Target::known_api) {
        return Ok(Some(api));
    }
    let generation = state.provider_key_changes();
    let sent = AtomicU32::new(0);
    let answered = tokio::select! {
        () = checks.stopping.cancelled() => return Ok(None),
        answered = made_for(
            MadeFor::outside_a_session(ModelCallPurpose::ModelCheck, sessions.iter().copied()),
            async {
                let wording = Wording::chosen(state, config, sessions.first().copied()).await?;
                which_api(state, config, &target.endpoint, &target.model, wording, &sent).await
            },
        ) => answered,
    };
    let attempt = ApiAttempt::new(&answered, generation);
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
            checked_on: &target.endpoint,
            model_id: &target.model.model_id,
            upstream,
            found,
        },
    )
    .await
}

/// Have what is still open about a model found out once no turn is running.
fn queue(state: &AppState, target: Target, sessions: Vec<Uuid>) {
    let checks = &state.model_checks;
    if !checks.started.load(Ordering::Acquire) {
        return;
    }
    // Findings are kept for the saved provider, so nothing is asked of one
    // only a project's configuration names: it would be asked at every use.
    let Some(target) = target.as_saved(&state.active_config()) else {
        return;
    };
    let target = checks.with_api_found(target);
    let api_open = target.endpoint.asks_which_api() && target.known_api().is_none();
    let to_ask = if api_open {
        // Neither API having answered a moment ago, no question would be.
        !checks.held(&target, |held| {
            held.api.as_ref().is_some_and(|a| a.still_holds(state))
        })
    } else {
        target.questions(false).any()
    };
    if !to_ask {
        return;
    }
    let Some(queued) = checks.held(&target, |held| {
        if let Some(waiting) = &held.queued {
            waiting.ask_for(sessions);
            return None;
        }
        let queued = Queued::default();
        queued.ask_for(sessions);
        held.queued = Some(queued.clone());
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
            Some(check(&state, &target, false, sessions).await)
        };
        let outcome = tokio::select! {
            () = checks.stopping.cancelled() => None,
            outcome = checked => outcome,
        };
        checks.held(&target, |held| held.queued = None);
        if let Some(Err(error)) = outcome {
            tracing::warn!(
                provider = target.model.provider_id,
                model = target.model.model_id,
                error = %error,
                "could not keep what a check of a model found"
            );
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
pub(crate) fn queue_newly_chosen(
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
    for target in chosen.into_iter().filter_map(|key| Target::of(after, key)) {
        queue(state, target, sessions.to_vec());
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
    let target = Target::named(&config, provider_id, model_id, endpoint);
    let state = state.clone();
    let tracker = state.model_checks.under_way.clone();
    tracker
        .spawn(async move {
            let stopping = state.model_checks.stopping.clone();
            tokio::select! {
                () = stopping.cancelled() => {
                    Err(ApiError::conflict("Swage is stopping, so the model was not checked".to_owned()))
                }
                checked = check(&state, &target, true, sessions) => checked,
            }
        })
        .await
        .map_err(|error| ApiError::internal(format!("the check ended early: {error}")))?
}

/// Ask what is open about `target`, or with `all` everything a request can
/// tell, and keep what is found.
async fn check(
    state: &AppState,
    target: &Target,
    all: bool,
    sessions: Vec<Uuid>,
) -> Result<ModelCheckResponse, ApiError> {
    let checks = &state.model_checks;
    let checking = checks.held(target, |held| Arc::clone(&held.checking));
    let _checking = checking.lock().await;
    if !all && checks.cancelled(target) {
        return Ok(ModelCheckResponse {
            failed: None,
            through: None,
            requests: 0,
        });
    }
    let config = state.active_config();
    let Some(target) = target.as_saved(&config) else {
        return Ok(ModelCheckResponse {
            failed: Some("the provider changed before its model was checked".to_owned()),
            through: None,
            requests: 0,
        });
    };
    let sent = AtomicU32::new(0);
    let examined = made_for(
        MadeFor::outside_a_session(ModelCallPurpose::ModelCheck, sessions.iter().copied()),
        async {
            let wording = Wording::chosen(state, &config, sessions.first().copied()).await?;
            Box::pin(examine(state, &config, &target, all, wording, &sent)).await
        },
    )
    .await;
    let requests = sent.load(Ordering::Relaxed);
    let (failed, through) = match examined {
        Ok(Examined {
            target,
            upstream,
            found,
        }) => {
            if keep_for(state, &target, upstream.as_deref(), found).await? == Kept::Superseded {
                (
                    Some("the provider changed during the check. Check the model again".into()),
                    None,
                )
            } else {
                (None, upstream)
            }
        }
        Err(miss) => {
            let questions = target.questions(all);
            let found = CheckedCapabilities {
                asked_over: target.spoken_to_in(),
                ..questions.all_failed()
            };
            if questions.any() {
                keep_for(state, &target, None, found).await?;
            }
            let mut words = miss.words();
            crate::answer_masking::mask_answer_text(state.storage.as_ref(), &mut words).await;
            (Some(words), None)
        }
    };
    Ok(ModelCheckResponse {
        failed,
        through,
        requests,
    })
}

struct Examined {
    target: Target,
    upstream: Option<String>,
    found: CheckedCapabilities,
}

async fn examine(
    state: &AppState,
    config: &ResolvedConfig,
    target: &Target,
    all: bool,
    wording: Wording,
    sent: &AtomicU32,
) -> Result<Examined, Miss> {
    let checks = &state.model_checks;
    let mut target = if all {
        target.clone()
    } else {
        checks.with_api_found(target.clone())
    };
    let mut greeted = None;
    if target.endpoint.asks_which_api() && (all || target.known_api().is_none()) {
        let asking = checks.held(&target, |held| Arc::clone(&held.asking_api));
        let _asking = asking.lock().await;
        if !all
            && let Some(attempt) = checks.held(&target, |held| held.api.clone())
            && attempt.still_holds(state)
            && let Err(error) = attempt.answer
        {
            return Err(Miss::Key(error));
        }
        let generation = state.provider_key_changes();
        let answered = which_api(
            state,
            config,
            &target.endpoint,
            &target.model,
            wording,
            sent,
        )
        .await;
        checks.held(&target, |held| {
            held.api = Some(ApiAttempt::new(&answered, generation))
        });
        keep(state, &target, None, api_finding(&answered)).await;
        let answered = answered?;
        target = target.with_api(answered.api);
        greeted = Some(answered.greeted);
    }
    let questions = target.questions(all);
    let over = target.spoken_to_in();
    let subject = Subject::new(
        state,
        config,
        &target.endpoint,
        &target.model,
        over,
        wording,
        sent,
    );
    if !questions.any() {
        return Ok(Examined {
            target,
            upstream: greeted.and_then(|greeted: Greeted| greeted.upstream),
            found: CheckedCapabilities::default(),
        });
    }
    let greeted = match greeted {
        Some(greeted) => greeted,
        None => subject.greet().await?,
    };
    let upstream = greeted.upstream.clone();
    let found = Examination::new(subject, greeted)
        .await?
        .answer(questions)
        .await?;
    Ok(Examined {
        target,
        upstream,
        found: CheckedCapabilities {
            asked_over: over,
            ..found
        },
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::settings::model_check) struct Asked(Target);

    pub(in crate::settings::model_check) fn target(config: &ResolvedConfig, key: &str) -> Asked {
        Asked(Target::of(config, key).unwrap())
    }

    pub(in crate::settings::model_check) async fn api_for_use(
        state: &AppState,
        config: &ResolvedConfig,
        asked: &Asked,
    ) -> Result<Option<OpenAiApi>, ProviderError> {
        super::api_for_use(state, config, &asked.0, Vec::new()).await
    }
}
