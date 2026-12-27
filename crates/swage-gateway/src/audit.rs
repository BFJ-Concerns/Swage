use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::{
    client::context::AssemblyReport,
    hosting::{
        AssemblyHistoryEntry, AuditEventCursor, AuditEventListResponse, AuditEventView,
        ConfigurationHistoryEvent, OperatorHistoryResponse, OperatorUsageQuery,
        OperatorUsageResponse, RunKind, RunUsage, UsageAggregate, VariantSelectionHistoryEvent,
    },
};

use crate::state::AppState;

const OPERATOR_HISTORY_SNAPSHOTS_PER_TOPIC: usize = 100;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OperatorSearchQuery {
    pub q: Option<String>,
    pub kind: Option<String>,
    pub session_id: Option<Uuid>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OperatorSearchResponse {
    pub results: Vec<OperatorSearchResult>,
}

/// The audit surface's query: filters by the session an event was in or was
/// done from, by entity and kind, a
/// `before` cursor from the previous page, and a page size.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuditEventQuery {
    pub session_id: Option<Uuid>,
    pub entity_kind: Option<String>,
    pub entity_id: Option<String>,
    pub event_kind: Option<String>,
    /// With `before_id`: the cursor the previous page handed back.
    pub before: Option<DateTime<Utc>>,
    pub before_id: Option<String>,
    pub limit: Option<usize>,
}

/// The largest page the audit surface serves.
pub const AUDIT_PAGE_LIMIT: usize = 500;
const AUDIT_PAGE_DEFAULT: usize = 100;

/// One page of the audit record under the query's filters, newest first,
/// with the cursor for the next page when the record continues.
pub async fn list_audit_events(
    state: &AppState,
    query: AuditEventQuery,
) -> Result<AuditEventListResponse, GatewayError> {
    let limit = query.limit.unwrap_or(AUDIT_PAGE_DEFAULT);
    if limit == 0 || limit > AUDIT_PAGE_LIMIT {
        return Err(GatewayError::ValidationError(format!(
            "limit must be between 1 and {AUDIT_PAGE_LIMIT}"
        )));
    }
    let blank_is_none = |value: Option<String>| {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let before = match (query.before, blank_is_none(query.before_id)) {
        (Some(created_at), Some(id)) => Some(swage_storage::AuditCursor { created_at, id }),
        (None, None) => None,
        _ => {
            return Err(GatewayError::ValidationError(
                "a cursor is both before and before_id, as the previous page handed them back"
                    .into(),
            ));
        }
    };
    let events = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            involving_session: query.session_id,
            entity_kind: blank_is_none(query.entity_kind),
            entity_id: blank_is_none(query.entity_id),
            event_kind: blank_is_none(query.event_kind),
            before,
            limit,
            ..Default::default()
        })
        .await?;
    let next_cursor = (events.len() == limit)
        .then(|| {
            events.last().map(|event| AuditEventCursor {
                created_at: event.created_at,
                id: event.id.clone(),
            })
        })
        .flatten();
    Ok(AuditEventListResponse {
        events: events.into_iter().map(audit_event_view).collect(),
        next_cursor,
    })
}

fn audit_event_view(event: swage_storage::AuditEvent) -> AuditEventView {
    AuditEventView {
        id: event.id,
        session_id: event.session_id,
        entity_kind: event.entity_kind,
        entity_id: event.entity_id,
        event_kind: event.event_kind,
        summary: event.summary,
        metadata: event.metadata,
        created_at: event.created_at,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OperatorSearchResult {
    pub kind: String,
    pub id: String,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub title: String,
    pub excerpt: Option<String>,
    pub occurred_at: DateTime<Utc>,
}

pub async fn operator_history(state: &AppState) -> Result<OperatorHistoryResponse, GatewayError> {
    let config_events = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            event_kind: Some("configuration_change".into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?;
    let variant_events = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            event_kind: Some("variant_selected".into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?;
    let mut configuration_changes = Vec::with_capacity(config_events.len());
    let mut variant_selections = Vec::with_capacity(variant_events.len());

    for event in config_events {
        configuration_changes.push(ConfigurationHistoryEvent {
            resource_kind: event.entity_kind,
            resource_id: event.entity_id,
            action: metadata_string(&event.metadata, "action")?,
            source: metadata_string(&event.metadata, "source")?,
            session_id: event.session_id,
            prior_state: metadata_value(&event.metadata, "prior_state")?,
            new_state: metadata_value(&event.metadata, "new_state")?,
            changes: serde_json::from_value(metadata_value(&event.metadata, "changes")?).map_err(
                |error| {
                    GatewayError::ConfigError(format!(
                        "audit event {} has unreadable changes: {error}",
                        event.id
                    ))
                },
            )?,
            id: event.id,
            recorded_at: event.created_at,
        });
    }

    for event in variant_events {
        let turn_id = event
            .metadata
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|error| {
                GatewayError::ConfigError(format!(
                    "audit event {} has an invalid turn_id: {error}",
                    event.id
                ))
            })?;
        variant_selections.push(VariantSelectionHistoryEvent {
            id: event.id,
            location_id: event.entity_id,
            variant: metadata_string(&event.metadata, "variant")?,
            reason: metadata_string(&event.metadata, "reason")?,
            turn_id,
            session_id: event.session_id,
            recorded_at: event.created_at,
        });
    }

    configuration_changes.sort_by_key(|entry| std::cmp::Reverse(entry.recorded_at));
    variant_selections.sort_by_key(|entry| std::cmp::Reverse(entry.recorded_at));

    let mut assembly_reports = Vec::new();
    for topic in state.topic_store.list_scopes().await? {
        for snapshot in state
            .storage
            .list_snapshots_by_topic(topic.id, OPERATOR_HISTORY_SNAPSHOTS_PER_TOPIC)
            .await?
        {
            let report: AssemblyReport =
                serde_json::from_str(&snapshot.report_json).map_err(|error| {
                    GatewayError::ConfigError(format!(
                        "context snapshot for turn {} is invalid: {error}",
                        snapshot.turn_id
                    ))
                })?;
            assembly_reports.push(AssemblyHistoryEntry {
                turn_id: snapshot.turn_id,
                session_id: snapshot.session_id,
                topic_id: snapshot.topic_id,
                recorded_at: snapshot.created_at,
                assembly_name: report.assembly_name,
            });
        }
    }
    assembly_reports.sort_by_key(|entry| std::cmp::Reverse(entry.recorded_at));

    Ok(OperatorHistoryResponse {
        configuration_changes,
        variant_selections,
        assembly_reports,
    })
}

fn metadata_string(metadata: &serde_json::Value, field: &str) -> Result<String, GatewayError> {
    metadata
        .get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| GatewayError::ConfigError(format!("audit event is missing {field}")))
}

fn metadata_value(
    metadata: &serde_json::Value,
    field: &str,
) -> Result<serde_json::Value, GatewayError> {
    metadata
        .get(field)
        .cloned()
        .ok_or_else(|| GatewayError::ConfigError(format!("audit event is missing {field}")))
}

pub async fn operator_search(
    state: &AppState,
    query: OperatorSearchQuery,
) -> Result<OperatorSearchResponse, GatewayError> {
    let search_text = query.q.as_ref().map(|value| value.to_lowercase());
    let kind_filter = query.kind.as_deref();
    let session_filter = query.session_id;
    let limit = query.limit.unwrap_or(50);

    let topics = state.topic_store.list_scopes().await?;
    let general_scope_id = state.topic_store.general_scope().await?.id;
    let topic_names: HashMap<Uuid, String> = topics
        .iter()
        .map(|topic| (topic.id, topic.name.clone()))
        .collect();
    let mut sessions = Vec::new();
    for topic in &topics {
        sessions.extend(state.storage.list_by_topic(topic.id).await?);
    }
    let session_topics: HashMap<Uuid, Uuid> = sessions
        .iter()
        .map(|session| (session.id, session.topic_id))
        .collect();

    let mut results = Vec::new();

    if matches_kind(kind_filter, "session") {
        for session in &sessions {
            if !matches_session(session_filter, session.id) {
                continue;
            }
            let title = topic_names
                .get(&session.topic_id)
                .map(|name| format!("session in {name}"))
                .unwrap_or_else(|| "session".to_string());
            let excerpt = session.metadata.as_ref().map(|value| value.to_string());
            if matches_query(
                &search_text,
                &[&session.id.to_string(), &session.agent_id, &title],
                excerpt.as_deref(),
            ) {
                results.push(OperatorSearchResult {
                    kind: "session".into(),
                    id: session.id.to_string(),
                    session_id: Some(session.id),
                    topic_id: Some(session.topic_id),
                    title,
                    excerpt,
                    occurred_at: session.updated_at,
                });
            }
        }
    }

    if matches_kind(kind_filter, "message") {
        for session in &sessions {
            if !matches_session(session_filter, session.id) {
                continue;
            }
            for thread in state.storage.list_by_session(session.id).await? {
                for message in state.storage.list_messages_by_thread(thread.id).await? {
                    if matches_query(
                        &search_text,
                        &[
                            &message.id.to_string(),
                            &message.role.to_string(),
                            &message.agent_id,
                        ],
                        Some(&message.content),
                    ) {
                        results.push(OperatorSearchResult {
                            kind: "message".into(),
                            id: message.id.to_string(),
                            session_id: Some(session.id),
                            topic_id: Some(session.topic_id),
                            title: format!("{} message", message.role),
                            excerpt: Some(message.content),
                            occurred_at: message.created_at,
                        });
                    }
                }
            }
        }
    }

    if matches_kind(kind_filter, "approval") {
        for approval in state.storage.list_approvals().await? {
            let session_id = approval.session_id;
            let topic_id = match session_id {
                Some(id) => state.storage.get_session(id).await?.map(|s| s.topic_id),
                None => None,
            };
            if !matches_optional_session(session_filter, session_id) {
                continue;
            }
            let title = approval.prompt.clone();
            let excerpt = Some(format!(
                "{} {}",
                approval.state,
                approval
                    .tool_name
                    .unwrap_or_else(|| approval.subject.kind().to_string())
            ));
            if matches_query(
                &search_text,
                &[
                    &approval.id.to_string(),
                    &approval.agent_id,
                    &approval.state.to_string(),
                ],
                Some(&title),
            ) || matches_query(&search_text, &[], excerpt.as_deref())
            {
                results.push(OperatorSearchResult {
                    kind: "approval".into(),
                    id: approval.id.to_string(),
                    session_id,
                    topic_id,
                    title,
                    excerpt,
                    occurred_at: approval.decided_at.unwrap_or(approval.created_at),
                });
            }
        }
    }

    if matches_kind(kind_filter, "schedule_run") {
        for schedule in state.storage.list_schedules().await? {
            for run in state.storage.list_schedule_runs(schedule.id).await? {
                // Fresh-policy runs record their own session; continuation
                // runs fall back to the schedule's target session.
                let run_session = run.session_id.or(match &schedule.session_policy {
                    swage_storage::SessionPolicy::Continuation { session_id } => Some(*session_id),
                    swage_storage::SessionPolicy::Fresh { .. } => None,
                });
                if let Some(filter) = session_filter
                    && run_session != Some(filter)
                {
                    continue;
                }
                let excerpt = run
                    .error_message
                    .clone()
                    .or_else(|| run.output_text.clone())
                    .or_else(|| Some(run.state.to_string()));
                if matches_query(
                    &search_text,
                    &[
                        &run.id.to_string(),
                        &run.state.to_string(),
                        &schedule.expression,
                    ],
                    Some(&schedule.message),
                ) || matches_query(&search_text, &[], excerpt.as_deref())
                {
                    results.push(OperatorSearchResult {
                        kind: "schedule_run".into(),
                        id: run.id.to_string(),
                        session_id: run_session,
                        topic_id: run_session
                            .and_then(|session_id| session_topics.get(&session_id).copied())
                            .filter(|id| *id != general_scope_id),
                        title: schedule.message.clone(),
                        excerpt,
                        occurred_at: run
                            .completed_at
                            .or(run.started_at)
                            .unwrap_or(run.created_at),
                    });
                }
            }
        }
    }

    if matches_kind(kind_filter, "delivery") {
        for delivery in state.storage.list_delivery_records().await? {
            if !matches_optional_session(session_filter, delivery.session_id) {
                continue;
            }
            let excerpt = Some(delivery.content.clone());
            let target = delivery.target.to_string();
            if matches_query(
                &search_text,
                &[&delivery.id.to_string(), &target],
                excerpt.as_deref(),
            ) {
                results.push(OperatorSearchResult {
                    kind: "delivery".into(),
                    id: delivery.id.to_string(),
                    session_id: delivery.session_id,
                    topic_id: delivery
                        .session_id
                        .and_then(|session_id| session_topics.get(&session_id).copied()),
                    title: "delivery record".into(),
                    excerpt,
                    occurred_at: delivery.delivered_at,
                });
            }
        }
    }

    if matches_kind(kind_filter, "audit_event") {
        let events = match session_filter {
            Some(session_id) => {
                state
                    .storage
                    .list_audit_events_by_session(session_id)
                    .await?
            }
            None => state.storage.list_audit_events().await?,
        };
        for event in events {
            if matches_query(
                &search_text,
                &[&event.id, &event.entity_kind, &event.event_kind],
                Some(&format!("{} {}", event.summary, event.metadata)),
            ) {
                results.push(OperatorSearchResult {
                    kind: "audit_event".into(),
                    id: event.id,
                    session_id: event.session_id,
                    topic_id: event
                        .session_id
                        .and_then(|id| session_topics.get(&id).copied()),
                    title: event.summary,
                    excerpt: Some(event.metadata.to_string()),
                    occurred_at: event.created_at,
                });
            }
        }
    }

    results.sort_by_key(|result| std::cmp::Reverse(result.occurred_at));
    results.truncate(limit);
    Ok(OperatorSearchResponse { results })
}

pub async fn operator_usage(
    state: &AppState,
    query: OperatorUsageQuery,
) -> Result<OperatorUsageResponse, GatewayError> {
    let run = if let (Some(kind), Some(id)) = (query.run_kind, query.run_id) {
        let turn_id = match kind {
            RunKind::UserTurn | RunKind::DelegatedTurn => Some(id),
            RunKind::ScheduleRun => state
                .storage
                .get_schedule_run(id)
                .await?
                .and_then(|run| run.turn_id),
        };
        if let Some(turn_id) = turn_id
            && let Some(turn) = state.storage.get_turn(turn_id).await?
        {
            Some(RunUsage {
                kind,
                id: id.to_string(),
                session_id: state
                    .storage
                    .get(turn.thread_id)
                    .await?
                    .map(|thread| thread.session_id),
                input_tokens: turn.input_tokens,
                output_tokens: turn.output_tokens,
                cost_microcents: turn.cost_microcents,
                known_cost_microcents: turn.known_cost_microcents,
            })
        } else {
            None
        }
    } else {
        None
    };

    let session = match query.session_id {
        Some(session_id) => Some(session_usage(state, session_id).await?),
        None => None,
    };

    let schedule = match query.schedule_id {
        Some(schedule_id) => Some(schedule_usage(state, schedule_id).await?),
        None => None,
    };

    Ok(OperatorUsageResponse {
        run,
        session,
        schedule,
    })
}

fn empty_usage(scope: &str, id: Uuid) -> UsageAggregate {
    UsageAggregate {
        scope: scope.into(),
        id: id.to_string(),
        run_count: 0,
        input_tokens: Some(0),
        output_tokens: Some(0),
        cost_microcents: Some(0),
        known_input_tokens: None,
        known_output_tokens: None,
        known_cost_microcents: None,
    }
}

/// Count a run of `turn`, or one whose turn has been deleted, which leaves
/// every total unknown.
fn include_turn(aggregate: &mut UsageAggregate, turn: Option<&swage_storage::Turn>) {
    aggregate.run_count += 1;
    let count = |total: &mut Option<i64>,
                 known: &mut Option<i64>,
                 whole: Option<i64>,
                 part: Option<i64>| {
        *total = total
            .zip(whole)
            .and_then(|(total, more)| total.checked_add(more));
        if let Some(part) = part {
            *known = Some(known.unwrap_or(0).saturating_add(part));
        }
    };
    let input = turn.and_then(|turn| turn.input_tokens);
    let output = turn.and_then(|turn| turn.output_tokens);
    count(
        &mut aggregate.input_tokens,
        &mut aggregate.known_input_tokens,
        input,
        input,
    );
    count(
        &mut aggregate.output_tokens,
        &mut aggregate.known_output_tokens,
        output,
        output,
    );
    count(
        &mut aggregate.cost_microcents,
        &mut aggregate.known_cost_microcents,
        turn.and_then(|turn| turn.cost_microcents),
        turn.and_then(|turn| turn.known_cost_microcents.or(turn.cost_microcents)),
    );
}

async fn session_usage(state: &AppState, session_id: Uuid) -> Result<UsageAggregate, GatewayError> {
    let mut aggregate = empty_usage("session", session_id);
    for thread in state.storage.list_by_session(session_id).await? {
        for turn in state.storage.list_turns_by_thread(thread.id).await? {
            // A fork copies the turn's cost for inspection, but sent no
            // new request. Count the execution only in its original thread.
            if turn.branch_source_turn_id.is_none() {
                include_turn(&mut aggregate, Some(&turn));
            }
        }
    }
    Ok(aggregate)
}

async fn schedule_usage(
    state: &AppState,
    schedule_id: Uuid,
) -> Result<UsageAggregate, GatewayError> {
    let mut aggregate = empty_usage("schedule", schedule_id);
    for run in state.storage.list_schedule_runs(schedule_id).await? {
        if let Some(turn_id) = run.turn_id {
            let turn = state.storage.get_turn(turn_id).await?;
            include_turn(&mut aggregate, turn.as_ref());
        }
    }
    Ok(aggregate)
}

fn matches_kind(filter: Option<&str>, kind: &str) -> bool {
    match filter {
        None => true,
        Some(value) => value == kind,
    }
}

fn matches_session(filter: Option<Uuid>, session_id: Uuid) -> bool {
    filter.is_none() || filter == Some(session_id)
}

fn matches_optional_session(filter: Option<Uuid>, session_id: Option<Uuid>) -> bool {
    match filter {
        None => true,
        Some(value) => session_id == Some(value),
    }
}

fn matches_query(search_text: &Option<String>, fields: &[&str], excerpt: Option<&str>) -> bool {
    match search_text {
        None => true,
        Some(query) => {
            fields
                .iter()
                .any(|field| field.to_lowercase().contains(query))
                || excerpt
                    .map(|value| value.to_lowercase().contains(query))
                    .unwrap_or(false)
        }
    }
}
