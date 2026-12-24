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
//! A call made outside any session is recorded under the session whose
//! work set it going where one did ([`outside_a_session`]): a workflow
//! run's wake check under the session that dispatched the run, a
//! schedule's check under the conversation the schedule returns to.
//!
//! The list holds none of what a call was sent or returned. Each entry
//! names its `completion` event, where that is kept.

use swage_core::GatewayError;
use swage_protocol::client::runtime_settings::CachedInput;
use swage_protocol::hosting::{
    ModelCallCursor, ModelCallListResponse, ModelCallPurpose, ModelCallQuery, ModelCallSession,
    ModelCallTotals, ModelCallView, PromptCacheVerdict,
};
use swage_provider::attribution::MadeFor;
use swage_storage::{AuditCursor, ModelCallFilter, ModelCallRecord};
use uuid::Uuid;

use crate::state::AppState;

/// The largest page of model calls the gateway serves.
pub const MODEL_CALL_PAGE_LIMIT: usize = 500;
const MODEL_CALL_PAGE_DEFAULT: usize = 100;

/// Microcents in a US dollar, the unit a provider reports a call's cost in.
const MICROCENTS_PER_DOLLAR: f64 = 100_000_000.0;

/// What a call made outside any session is for, named as the work of
/// `session` where that session set it going and is still stored. A
/// session that has since been deleted is not named: its record went with
/// it, and a call recorded under it would be refused.
pub(crate) async fn outside_a_session(
    state: &AppState,
    purpose: ModelCallPurpose,
    session: Option<Uuid>,
) -> MadeFor {
    let stored = match session {
        Some(session) => match state.storage.get_session(session).await {
            Ok(found) => found.map(|found| found.id),
            Err(error) => {
                tracing::warn!(
                    %session,
                    %error,
                    "a model call is recorded under no session: its session could not be read"
                );
                None
            }
        },
        None => None,
    };
    MadeFor::outside_a_session(purpose, stored)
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
    let page = state
        .storage
        .list_model_calls(ModelCallFilter {
            sessions: sessions
                .as_ref()
                .map(|sessions| sessions.iter().map(|session| session.id).collect()),
            before,
            limit,
        })
        .await?;
    let next_cursor = (page.calls.len() == limit)
        .then(|| {
            page.calls.last().map(|call| ModelCallCursor {
                ended_at: call.ended_at,
                id: call.id.clone(),
            })
        })
        .flatten();
    let pricing = state.active_config().runtime.pricing;
    Ok(ModelCallListResponse {
        calls: page
            .calls
            .into_iter()
            .map(|call| view(call, &pricing))
            .collect(),
        sessions: sessions
            .unwrap_or_default()
            .into_iter()
            .map(|session| ModelCallSession {
                id: session.id,
                agent_id: session.agent_id,
                origin: crate::recent_sessions::wire_origin(&session.origin),
            })
            .collect(),
        totals: ModelCallTotals {
            calls: page.totals.calls,
            input_tokens: page.totals.input_tokens,
            output_tokens: page.totals.output_tokens,
            cache_read_tokens: page.totals.cache_read_tokens,
            cache_write_tokens: page.totals.cache_write_tokens,
        },
        next_cursor,
    })
}

fn view(call: ModelCallRecord, pricing: &swage_config::PricingConfig) -> ModelCallView {
    let cost_microcents = cost_microcents(&call, pricing);
    ModelCallView {
        id: call.id,
        ended_at: call.ended_at,
        session_id: call.session_id,
        turn_id: call.turn_id,
        purpose: call.purpose.as_deref().and_then(ModelCallPurpose::named),
        model: call.model,
        outcome: call.outcome,
        input_tokens: call.input_tokens,
        output_tokens: call.output_tokens,
        cache_read_tokens: call.cache_read_tokens,
        cache_write_tokens: call.cache_write_tokens,
        cache_verdict: call.cache_verdict.and_then(|verdict| {
            serde_json::from_value::<PromptCacheVerdict>(serde_json::Value::String(verdict)).ok()
        }),
        cost_microcents,
        duration_ms: call.duration_ms,
    }
}

/// What a call cost: the provider's own figure where it gave one, otherwise
/// its tokens at the model's configured prices, cached input at its cached
/// rates. `None` where the provider reported no usage or the model has no
/// price.
fn cost_microcents(call: &ModelCallRecord, pricing: &swage_config::PricingConfig) -> Option<i64> {
    if let Some(reported) = call
        .cost_usd
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
    {
        // Rounded to the microcent; a figure too large to hold is no figure.
        let microcents = (reported * MICROCENTS_PER_DOLLAR).round();
        return (microcents <= i64::MAX as f64).then_some(microcents as i64);
    }
    let tokens = |count: Option<u64>| count.map(|count| u32::try_from(count).unwrap_or(u32::MAX));
    let (input, output) = tokens(call.input_tokens).zip(tokens(call.output_tokens))?;
    pricing.compute_cost_with_cache(
        &call.model,
        input,
        output,
        CachedInput {
            read: tokens(call.cache_read_tokens).unwrap_or(0),
            written: tokens(call.cache_write_tokens).unwrap_or(0),
            written_for_longer: tokens(call.cache_write_long_tokens).unwrap_or(0),
        },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{
        AuditStore, NewAuditEvent, NewSession, SessionOrigin, SessionStore, SqliteStorage,
        TopicStore,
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

    async fn record(
        storage: &SqliteStorage,
        id: &str,
        session: Option<Uuid>,
        metadata: serde_json::Value,
    ) {
        storage
            .create_audit_event(NewAuditEvent {
                id: id.into(),
                session_id: session,
                entity_kind: "completion".into(),
                entity_id: id.into(),
                event_kind: "completion".into(),
                summary: format!("completion {id}"),
                metadata,
            })
            .await
            .expect("completion event");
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
            serde_json::json!({
                "model": "priced-model", "purpose": "reply", "outcome": "finished",
                "input_tokens": 100, "output_tokens": 10,
            }),
        )
        .await;
        record(
            &storage,
            "judge",
            Some(conversation),
            serde_json::json!({
                "model": "priced-model", "purpose": "judge", "outcome": "finished",
                "input_tokens": 20, "output_tokens": 2,
            }),
        )
        .await;
        record(
            &storage,
            "delegated-reply",
            Some(delegated),
            serde_json::json!({
                "model": "priced-model", "purpose": "reply", "outcome": "asked for tools",
                "input_tokens": 50, "output_tokens": 5,
            }),
        )
        .await;
        record(
            &storage,
            "memory-reply",
            Some(memory_pass),
            serde_json::json!({ "model": "priced-model", "purpose": "reply", "outcome": "failed" }),
        )
        .await;
        record(
            &storage,
            "strangers",
            Some(stranger),
            serde_json::json!({ "model": "priced-model", "purpose": "reply", "outcome": "finished" }),
        )
        .await;

        let listed = list(&state, of_session(conversation)).await.expect("list");

        let ids: Vec<&str> = listed.calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["memory-reply", "delegated-reply", "judge", "reply"]);
        assert_eq!(listed.calls[2].purpose, Some(ModelCallPurpose::Judge));
        assert_eq!(listed.calls[1].session_id, Some(delegated));
        assert_eq!(listed.calls[1].outcome, "asked for tools");
        assert_eq!(listed.totals.calls, 4);
        assert_eq!(listed.totals.input_tokens, 170);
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
            serde_json::json!({ "model": "m", "purpose": "reply", "outcome": "finished" }),
        )
        .await;
        record(
            &storage,
            "schedule-check",
            None,
            serde_json::json!({ "model": "m", "purpose": "schedule_check", "outcome": "finished" }),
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
            serde_json::json!({
                "model": "priced-model", "outcome": "finished",
                "input_tokens": 1_000_000, "output_tokens": 0, "cost_usd": 0.5,
            }),
        )
        .await;
        record(
            &storage,
            "cached",
            Some(conversation),
            serde_json::json!({
                "model": "priced-model", "outcome": "finished",
                "input_tokens": 1_000_000, "output_tokens": 500_000,
                "prompt_cache": { "verdict": "served", "read_tokens": 900_000, "written_tokens": 0 },
            }),
        )
        .await;
        record(
            &storage,
            "unpriced",
            Some(conversation),
            serde_json::json!({
                "model": "no-price", "outcome": "finished",
                "input_tokens": 10, "output_tokens": 1,
            }),
        )
        .await;
        record(
            &storage,
            "unreported",
            Some(conversation),
            serde_json::json!({ "model": "priced-model", "outcome": "failed" }),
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
                serde_json::json!({ "model": "m", "outcome": "finished" }),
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

    /// A call made outside any session names the session that caused it
    /// only while that session is stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_outside_a_session_names_only_a_session_that_is_stored() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let purpose = ModelCallPurpose::WorkflowWakeCheck;

        assert_eq!(
            outside_a_session(&state, purpose, Some(conversation)).await,
            MadeFor::outside_a_session(purpose, Some(conversation))
        );
        assert_eq!(
            outside_a_session(&state, purpose, Some(Uuid::new_v4())).await,
            MadeFor::outside_a_session(purpose, None)
        );
        assert_eq!(
            outside_a_session(&state, purpose, None).await,
            MadeFor::outside_a_session(purpose, None)
        );
    }
}
