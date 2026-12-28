//! The model calls a session caused, read back from the audit record.
//!
//! Every call the gateway asks a provider for is one `completion` event
//! ([`crate::completion_record`]), recorded under the session it was made
//! in and saying what it was for. A person's conversation makes more calls
//! than its replies: summaries when it outgrows its model, a judge's
//! answers, the checks of the runs it started, and the whole of the work
//! it set going in sessions of their own. [`list`] reads them as one list:
//! the calls of a session together with those of every session its work
//! set going (the agents it delegated to, the workers of the workflow runs
//! it dispatched, the memory passes attending it), newest first, each with
//! its model, what it was for, its size, what a prompt cache served of it,
//! what it cost and how it ended. Asked for no session, it lists the calls
//! that belong to none, so those can still be found.
//!
//! A call made outside any session belongs to every stored session
//! that caused it ([`outside_a_session_for_any`]). A schedule check may
//! belong to both the conversation that created it and the one that ran it.
//!
//! The list holds none of what a call was sent or returned, and is read
//! without it: what it shows of a call is recorded beside the call's
//! `completion` event as the call ends, and each entry names that event,
//! where the rest is kept. So a list opens as quickly on calls that were
//! sent a great deal as on calls that were sent little, and nothing else
//! waits on the store while it does.
//!
//! A turn that runs in a program installed on the gateway's machine (Codex,
//! Antigravity, Claude Code) makes model calls the gateway never sees: the
//! program sends its own requests. Each such turn is recorded as it starts
//! ([`record_installed_program_turn`]), and a list covering one says so,
//! with what the program reported of its calls, rather than pass for the
//! whole of what the session caused.

use swage_core::GatewayError;
use swage_core::TokenUsage;
use swage_protocol::hosting::{
    ModelCallCursor, ModelCallListResponse, ModelCallPurpose, ModelCallQuery, ModelCallSession,
    ModelCallTotals, ModelCallView, ProgramTurnCalls,
};
use swage_provider::attribution::MadeFor;
use swage_storage::{
    AuditCursor, INSTALLED_PROGRAM_TURN_EVENT, ModelCallFilter, ModelCallRecord, NewAuditEvent,
    NewModelCall, PromptCacheObservation,
};
use uuid::Uuid;

use crate::state::AppState;

/// The largest page of model calls the gateway serves.
pub const MODEL_CALL_PAGE_LIMIT: usize = 500;
const MODEL_CALL_PAGE_DEFAULT: usize = 100;

/// Microcents in a US dollar, the unit a provider reports a call's cost in.
const MICROCENTS_PER_DOLLAR: f64 = 100_000_000.0;

/// What a call made outside any session is for, named as the work of the
/// sessions in `candidates` that are still stored. Used where a call
/// has a chain of sessions behind it — such as a fresh schedule's gate
/// check — and an intermediate one may have been deleted.
pub(crate) async fn outside_a_session_for_any(
    state: &AppState,
    purpose: ModelCallPurpose,
    candidates: &[Uuid],
) -> MadeFor {
    let mut stored = Vec::new();
    for &session in candidates {
        match state.storage.get_session(session).await {
            Ok(Some(found)) => {
                stored.push(found.id);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %session,
                    %error,
                    "a model call could not check its causing session"
                );
            }
        }
    }
    MadeFor::outside_a_session(purpose, stored)
}

/// Resolving a provider may ask a model about its capabilities before
/// the turn or child that needs it exists. Give those checks the same
/// causes as the work the caller is preparing.
pub(crate) fn checking_for<F: std::future::Future>(
    sessions: impl IntoIterator<Item = Uuid>,
    resolve: F,
) -> impl std::future::Future<Output = F::Output> {
    swage_provider::attribution::made_for(
        MadeFor::outside_a_session(ModelCallPurpose::ModelCheck, sessions),
        resolve,
    )
}

/// Record that a turn is about to run in `program`, an installed program
/// configured as the provider `provider_id`, whose model calls the gateway
/// will not see. The record is reconstructive: a failed write is logged and
/// the turn runs.
pub(crate) async fn record_installed_program_turn(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    program: &str,
    provider_id: &str,
) {
    crate::completion_record::turn_cost::reply_unrecorded(turn_id);
    let recorded = state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session_id),
            entity_kind: "turn".into(),
            entity_id: turn_id.to_string(),
            event_kind: INSTALLED_PROGRAM_TURN_EVENT.into(),
            summary: format!(
                "The turn runs in {program}, which sends its own requests to its model: the gateway records no model call of it"
            ),
            metadata: serde_json::json!({ "program": program, "provider_id": provider_id }),
        })
        .await;
    if let Err(error) = recorded {
        tracing::warn!(
            %session_id,
            %turn_id,
            %error,
            "a turn in an installed program is not recorded as one: a list of the session's model calls will not say its calls are missing"
        );
    }
}

/// Keep what an installed program told of one model call it made for a
/// turn: in the turn's cost, and in the record of prompt-cache use. The
/// record is reconstructive: a failed write is logged and the turn goes on.
/// A call that was not `finished` can have taken more than the program told.
/// `part` says whether the figures the program gives for its reply take the
/// call in.
pub(crate) async fn record_program_call(
    state: &AppState,
    call: PromptCacheObservation,
    part: crate::completion_record::turn_cost::Part,
    finished: bool,
) {
    if let Some(turn_id) = call.turn_id {
        let usage = swage_core::TokenUsage::reported(call.input_tokens, call.output_tokens)
            .with_cache(
                call.cache_read_tokens,
                call.cache_write_tokens,
                call.cache_write_long_tokens,
            );
        crate::completion_record::turn_cost::program_call(
            turn_id,
            part,
            call.model.clone(),
            usage,
            finished,
        );
    }
    if let Err(error) = state.storage.record_prompt_cache_observation(call).await {
        tracing::warn!(%error, "failed to record what an installed program told of a model call");
    }
}

/// One page of the model calls `query` asks for: those a session caused, or
/// with no session named, those that belong to none.
pub async fn list(
    state: &AppState,
    query: ModelCallQuery,
) -> Result<ModelCallListResponse, GatewayError> {
    let limit = match query.limit {
        Some(limit) => usize::try_from(limit).unwrap_or(usize::MAX),
        None => MODEL_CALL_PAGE_DEFAULT,
    };
    if limit == 0 || limit > MODEL_CALL_PAGE_LIMIT {
        return Err(GatewayError::ValidationError(format!(
            "limit must be between 1 and {MODEL_CALL_PAGE_LIMIT}"
        )));
    }
    let before_id = query
        .before_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    let before = match (query.before, before_id) {
        (Some(created_at), Some(id)) => Some(AuditCursor { created_at, id }),
        (None, None) => None,
        _ => {
            return Err(GatewayError::ValidationError(
                "a cursor is both before and before_id, as the previous page handed them back"
                    .into(),
            ));
        }
    };
    let sessions = match query.session_id {
        Some(session_id) => {
            let sessions = state.storage.list_sessions_set_going_by(session_id).await?;
            if sessions.is_empty() {
                return Err(GatewayError::ConversationNotFound { id: session_id });
            }
            Some(sessions)
        }
        None => None,
    };
    let session_ids: Option<Vec<Uuid>> = sessions
        .as_ref()
        .map(|sessions| sessions.iter().map(|session| session.id).collect());
    let program_turns = state
        .storage
        .list_program_turn_calls(session_ids.clone().unwrap_or_default())
        .await?;
    let page = state
        .storage
        .list_model_calls(ModelCallFilter {
            sessions: session_ids,
            before,
            limit,
        })
        .await?;
    // A call several sessions caused is recorded under one of them, which
    // need not be the session asked about or one its work set going.
    let mut sessions = sessions.unwrap_or_default();
    for owner in page.calls.iter().filter_map(|call| call.session_id) {
        if !sessions.iter().any(|session| session.id == owner)
            && let Some(owner) = state.storage.get_session(owner).await?
        {
            sessions.push(owner);
        }
    }
    let next_cursor = (page.calls.len() == limit)
        .then(|| {
            page.calls.last().map(|call| ModelCallCursor {
                ended_at: call.ended_at,
                id: call.id.clone(),
            })
        })
        .flatten();
    let mut names = crate::workflow::ListedNames::new(state);
    let secrets = state.storage.registered_secret_values().current();
    let mut owners = Vec::with_capacity(sessions.len());
    for session in sessions {
        // A worker is told from the others of its run by the work it does,
        // which its turns say and the session does not.
        let mut workflow_worker = match session.origin {
            swage_storage::SessionOrigin::WorkflowWorker { run_id } => {
                match state.storage.get_session_activity(session.id).await? {
                    Some(activity) => names.worker_of(&activity).await?,
                    None => names.worker(run_id, None).await?,
                }
            }
            _ => None,
        };
        crate::answer_masking::mask_worker(&mut workflow_worker, &secrets);
        owners.push(ModelCallSession {
            id: session.id,
            agent_display_name: names.agent(&session.agent_id, session.topic_id).await?,
            agent_id: session.agent_id,
            origin: crate::recent_sessions::wire_origin(&session.origin),
            workflow_worker,
        });
    }
    let pricing = state.active_config().runtime.pricing;
    Ok(ModelCallListResponse {
        calls: page
            .calls
            .into_iter()
            .map(|call| view(call, &pricing))
            .collect(),
        sessions: owners,
        totals: ModelCallTotals {
            calls: page.totals.calls,
            input_tokens: page.totals.input_tokens,
            output_tokens: page.totals.output_tokens,
            cache_read_tokens: page.totals.cache_read_tokens,
            cache_write_tokens: page.totals.cache_write_tokens,
        },
        program_turns: program_turns
            .into_iter()
            .map(|turns| ProgramTurnCalls {
                program: turns.program,
                provider_id: turns.provider_id,
                turns: turns.turns,
                reported_calls: turns.reported_calls,
                input_tokens: turns.input_tokens,
                output_tokens: turns.output_tokens,
                output_turns: turns.output_turns,
                cache_read_tokens: turns.cache_read_tokens,
                cache_write_tokens: turns.cache_write_tokens,
            })
            .collect(),
        next_cursor,
    })
}

fn view(recorded: ModelCallRecord, pricing: &swage_config::PricingConfig) -> ModelCallView {
    let cost_microcents = cost_microcents(&recorded.call, pricing);
    let call = recorded.call;
    ModelCallView {
        id: recorded.id,
        ended_at: recorded.ended_at,
        session_id: recorded.session_id,
        turn_id: call.turn_id,
        purpose: call.purpose.as_deref().and_then(ModelCallPurpose::named),
        model: call.model,
        outcome: call.outcome,
        sent: call.sent,
        input_tokens: call.input_tokens,
        output_tokens: call.output_tokens,
        cache_read_tokens: call.cache_read_tokens,
        cache_write_tokens: call.cache_write_tokens,
        cache_verdict: call.cache_verdict,
        cost_microcents,
        duration_ms: call.duration_ms,
    }
}

/// What a call cost: the provider's own figure where it gave one, otherwise
/// its tokens at the model's configured prices, cached input at its cached
/// rates. Nothing for a call that sent no request. `None` where the provider
/// reported no usage or the model has no price.
pub(crate) fn cost_microcents(
    call: &NewModelCall,
    pricing: &swage_config::PricingConfig,
) -> Option<i64> {
    if !call.sent {
        return Some(0);
    }
    let tokens = |count: Option<u64>| count.and_then(|value| u32::try_from(value).ok());
    let usage = TokenUsage::reported(tokens(call.input_tokens), tokens(call.output_tokens))
        .with_cache(
            tokens(call.cache_read_tokens),
            tokens(call.cache_write_tokens),
            tokens(call.cache_write_long_tokens),
        );
    price(pricing, &call.model, &usage, call.cost_usd)
}

pub(crate) fn price(
    pricing: &swage_config::PricingConfig,
    model: &str,
    usage: &TokenUsage,
    cost_usd: Option<f64>,
) -> Option<i64> {
    if let Some(reported) = cost_usd.filter(|cost| cost.is_finite() && *cost >= 0.0) {
        let microcents = (reported * MICROCENTS_PER_DOLLAR).round();
        return (microcents < i64::MAX as f64).then_some(microcents as i64);
    }
    pricing.reported_cost(model, usage)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_protocol::hosting::PromptCacheVerdict;
    use swage_storage::{
        AuditStore, NewSession, SessionOrigin, SessionStore, SqliteStorage, TopicStore,
    };

    use super::*;

    async fn state() -> (AppState, Arc<SqliteStorage>, Uuid) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.pricing.models.insert(
            "priced-model".into(),
            swage_config::ModelPricing {
                input_price_per_mtok: 1_000_000,
                output_price_per_mtok: 2_000_000,
                cache_read_price_per_mtok: Some(100_000),
                ..Default::default()
            },
        );
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = storage.general_scope().await.expect("general scope").id;
        (state, storage, topic)
    }

    async fn open(storage: &SqliteStorage, topic_id: Uuid, origin: SessionOrigin) -> Uuid {
        storage
            .create_session(NewSession {
                origin,
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .expect("session")
            .id
    }

    /// A call as the recorder keeps it beside its `completion` event.
    fn call(model: &str, purpose: Option<&str>, outcome: &str) -> NewModelCall {
        NewModelCall {
            purpose: purpose.map(str::to_owned),
            ..swage_storage::fixtures::new_model_call(model, outcome)
        }
    }

    /// The same call, with the tokens its provider reported.
    fn sized(input: u64, output: u64, call: NewModelCall) -> NewModelCall {
        NewModelCall {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..call
        }
    }

    async fn record(storage: &SqliteStorage, id: &str, session: Option<Uuid>, call: NewModelCall) {
        storage
            .record_model_call(
                NewAuditEvent {
                    id: id.into(),
                    session_id: session,
                    entity_kind: "completion".into(),
                    entity_id: id.into(),
                    event_kind: "completion".into(),
                    summary: format!("completion {id}"),
                    metadata: serde_json::json!({}),
                },
                call,
                None,
                Vec::new(),
            )
            .await
            .expect("model call");
    }

    fn of_session(session_id: Uuid) -> ModelCallQuery {
        ModelCallQuery {
            session_id: Some(session_id),
            ..Default::default()
        }
    }

    /// A session's list holds its own calls and those of the sessions its
    /// work set going, each saying what it was for and whose session made
    /// it, and none of another conversation's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_lists_its_own_calls_and_those_of_the_work_it_set_going() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let delegated = open(
            &storage,
            topic,
            SessionOrigin::Delegation {
                parent_session_id: conversation,
            },
        )
        .await;
        let memory_pass = open(
            &storage,
            topic,
            SessionOrigin::MemoryCuration {
                attended_session_id: Some(conversation),
            },
        )
        .await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        record(
            &storage,
            "reply",
            Some(conversation),
            sized(100, 10, call("priced-model", Some("reply"), "finished")),
        )
        .await;
        record(
            &storage,
            "judge",
            Some(conversation),
            sized(20, 2, call("priced-model", Some("judge"), "finished")),
        )
        .await;
        record(
            &storage,
            "delegated-reply",
            Some(delegated),
            sized(
                50,
                5,
                call("priced-model", Some("reply"), "asked for tools"),
            ),
        )
        .await;
        record(
            &storage,
            "memory-reply",
            Some(memory_pass),
            call("priced-model", Some("reply"), "failed"),
        )
        .await;
        record(
            &storage,
            "strangers",
            Some(stranger),
            call("priced-model", Some("reply"), "finished"),
        )
        .await;

        let listed = list(&state, of_session(conversation)).await.expect("list");

        let ids: Vec<&str> = listed.calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["memory-reply", "delegated-reply", "judge", "reply"]);
        assert_eq!(listed.calls[2].purpose, Some(ModelCallPurpose::Judge));
        assert_eq!(listed.calls[1].session_id, Some(delegated));
        assert_eq!(listed.calls[1].outcome, "asked for tools");
        assert_eq!(listed.totals.calls, 4);
        assert_eq!(listed.totals.input_tokens, Some(170));
        assert_eq!(listed.totals.cache_read_tokens, None);
        assert_eq!(listed.totals.cache_write_tokens, None);
        assert_eq!(listed.next_cursor, None);

        assert_eq!(listed.sessions[0].id, conversation);
        let set_going: Vec<Uuid> = listed.sessions[1..]
            .iter()
            .map(|session| session.id)
            .collect();
        assert!(set_going.contains(&delegated) && set_going.contains(&memory_pass));
        assert_eq!(set_going.len(), 2);
        let delegated_session = listed
            .sessions
            .iter()
            .find(|session| session.id == delegated)
            .expect("the delegated session is named");
        assert_eq!(
            delegated_session.origin,
            swage_protocol::client::conversation::SessionOrigin::Delegation {
                parent_session_id: conversation
            }
        );

        // From the delegated session, only its own work is listed.
        let below = list(&state, of_session(delegated)).await.expect("list");
        let ids: Vec<&str> = below.calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["delegated-reply"]);
    }

    /// A call made for no session is found by asking for the calls of none,
    /// and is in no session's list.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_belongs_to_no_session_is_listed_with_the_calls_of_none() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        record(
            &storage,
            "reply",
            Some(conversation),
            call("m", Some("reply"), "finished"),
        )
        .await;
        record(
            &storage,
            "schedule-check",
            None,
            call("m", Some("schedule_check"), "finished"),
        )
        .await;

        let of_none = list(&state, ModelCallQuery::default()).await.expect("list");

        assert_eq!(of_none.calls.len(), 1);
        assert_eq!(of_none.calls[0].id, "schedule-check");
        assert_eq!(of_none.calls[0].session_id, None);
        assert_eq!(
            of_none.calls[0].purpose,
            Some(ModelCallPurpose::ScheduleCheck)
        );
        assert_eq!(of_none.totals.input_tokens, None);
        assert_eq!(of_none.totals.output_tokens, None);
        assert_eq!(of_none.totals.cache_read_tokens, None);
        assert_eq!(of_none.totals.cache_write_tokens, None);
        assert!(of_none.sessions.is_empty());
    }

    /// A call's cost is the provider's own figure where it gave one, and
    /// otherwise its tokens at the model's prices with what the cache
    /// served priced as cached; a model with no price has no cost.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_is_costed_from_the_providers_figure_or_the_models_prices() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        record(
            &storage,
            "reported",
            Some(conversation),
            NewModelCall {
                cost_usd: Some(0.5),
                ..sized(1_000_000, 0, call("priced-model", None, "finished"))
            },
        )
        .await;
        record(
            &storage,
            "cached",
            Some(conversation),
            NewModelCall {
                cache_read_tokens: Some(900_000),
                cache_write_tokens: Some(0),
                cache_verdict: Some(PromptCacheVerdict::Served),
                ..sized(1_000_000, 500_000, call("priced-model", None, "finished"))
            },
        )
        .await;
        record(
            &storage,
            "unpriced",
            Some(conversation),
            sized(10, 1, call("no-price", None, "finished")),
        )
        .await;
        record(
            &storage,
            "unreported",
            Some(conversation),
            call("priced-model", None, "failed"),
        )
        .await;

        record(
            &storage,
            "unknown-cache",
            Some(conversation),
            sized(1_000_000, 0, call("priced-model", None, "finished")),
        )
        .await;
        let listed = list(&state, of_session(conversation)).await.expect("list");
        let cost = |id: &str| {
            listed
                .calls
                .iter()
                .find(|call| call.id == id)
                .expect("the call is listed")
                .cost_microcents
        };

        assert_eq!(cost("unknown-cache"), None);
        assert_eq!(cost("reported"), Some(50_000_000));
        // 100_000 uncached at 1_000_000, 900_000 read at 100_000, and
        // 500_000 out at 2_000_000 a million.
        assert_eq!(cost("cached"), Some(100_000 + 90_000 + 1_000_000));
        assert_eq!(cost("unpriced"), None);
        assert_eq!(cost("unreported"), None);
        let cached = listed
            .calls
            .iter()
            .find(|call| call.id == "cached")
            .expect("the call is listed");
        assert_eq!(cached.cache_read_tokens, Some(900_000));
        assert_eq!(cached.cache_verdict, Some(PromptCacheVerdict::Served));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_list_is_read_in_pages_and_a_session_that_is_not_stored_has_none() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        for id in ["first", "second", "third"] {
            record(
                &storage,
                id,
                Some(conversation),
                call("m", None, "finished"),
            )
            .await;
        }

        let newest = list(
            &state,
            ModelCallQuery {
                limit: Some(2),
                ..of_session(conversation)
            },
        )
        .await
        .expect("list");
        let ids: Vec<&str> = newest.calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["third", "second"]);
        assert_eq!(newest.totals.calls, 3);
        let cursor = newest.next_cursor.expect("the list goes on");

        let older = list(
            &state,
            ModelCallQuery {
                limit: Some(2),
                before: Some(cursor.ended_at),
                before_id: Some(cursor.id),
                ..of_session(conversation)
            },
        )
        .await
        .expect("list");
        let ids: Vec<&str> = older.calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["first"]);
        assert_eq!(older.next_cursor, None);

        assert!(matches!(
            list(&state, of_session(Uuid::new_v4())).await,
            Err(GatewayError::ConversationNotFound { .. })
        ));
        for refused in [
            ModelCallQuery {
                limit: Some(0),
                ..Default::default()
            },
            ModelCallQuery {
                before_id: Some("half-a-cursor".into()),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                list(&state, refused).await,
                Err(GatewayError::ValidationError(_))
            ));
        }
    }

    /// A turn that ran in an installed program made calls the gateway never
    /// saw. The list of a session that set such a turn going says so, with
    /// what the program reported, and lists none of them as calls.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_in_an_installed_program_is_named_with_what_the_program_reported() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let delegated = open(
            &storage,
            topic,
            SessionOrigin::Delegation {
                parent_session_id: conversation,
            },
        )
        .await;
        let turn = Uuid::new_v4();
        record_installed_program_turn(&state, delegated, turn, "Codex", "codex-plan").await;
        for cache_read in [Some(700), None] {
            storage
                .record_prompt_cache_observation(PromptCacheObservation {
                    call_id: Uuid::new_v4(),
                    observed_at: chrono::Utc::now(),
                    provider_id: "codex-plan".into(),
                    model: "program-model".into(),
                    session_id: Some(delegated),
                    turn_id: Some(turn),
                    input_tokens: Some(1000),
                    cache_read_tokens: cache_read,
                    cache_write_tokens: None,
                    cache_write_long_tokens: None,
                    output_tokens: Some(50),
                    verdict: PromptCacheVerdict::Unreported,
                    changed_at: None,
                    wait_ms: None,
                    expected_tokens: None,
                    stated_lifetime_seconds: None,
                })
                .await
                .expect("observation");
        }

        let listed = list(&state, of_session(conversation)).await.expect("list");

        assert!(listed.calls.is_empty());
        assert_eq!(listed.totals.calls, 0);
        assert_eq!(
            listed.program_turns,
            [ProgramTurnCalls {
                program: Some("Codex".into()),
                provider_id: Some("codex-plan".into()),
                turns: 1,
                reported_calls: 2,
                input_tokens: Some(2000),
                output_tokens: None,
                output_turns: 0,
                cache_read_tokens: Some(700),
                cache_write_tokens: None,
            }]
        );
        let events = storage
            .list_audit_events_by_session(delegated)
            .await
            .expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].entity_kind, "turn");
        assert_eq!(events[0].entity_id, turn.to_string());
        assert!(events[0].summary.contains("Codex"));

        // A session whose turns the gateway called for names no program.
        let other = open(&storage, topic, SessionOrigin::Direct).await;
        let of_other = list(&state, of_session(other)).await.expect("list");
        assert!(of_other.program_turns.is_empty());
        let of_none = list(&state, ModelCallQuery::default()).await.expect("list");
        assert!(of_none.program_turns.is_empty());
    }

    /// A call made outside any session names the session that caused it
    /// only while that session is stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_outside_a_session_names_only_a_session_that_is_stored() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let creator = open(&storage, topic, SessionOrigin::Direct).await;
        let check = outside_a_session_for_any(
            &state,
            ModelCallPurpose::ScheduleCheck,
            &[conversation, Uuid::new_v4(), creator, conversation],
        )
        .await;
        assert_eq!(check.causing_sessions(), &[conversation, creator]);
        let purpose = ModelCallPurpose::WorkflowWakeCheck;

        assert_eq!(
            outside_a_session_for_any(&state, purpose, &[conversation]).await,
            MadeFor::outside_a_session(purpose, Some(conversation))
        );
        assert_eq!(
            outside_a_session_for_any(&state, purpose, &[Uuid::new_v4()]).await,
            MadeFor::outside_a_session(purpose, None)
        );
        assert_eq!(
            outside_a_session_for_any(&state, purpose, &[]).await,
            MadeFor::outside_a_session(purpose, None)
        );
        assert_eq!(
            outside_a_session_for_any(&state, purpose, &[Uuid::new_v4(), conversation]).await,
            MadeFor::outside_a_session(purpose, Some(conversation)),
            "falls back to the first ancestor session still stored"
        );
    }
}
