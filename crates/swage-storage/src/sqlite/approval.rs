use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use swage_protocol::client::question::{
    QuestionOwner, QuestionPlace, QuestionSubject, RememberedAnswer, RememberedFor, ReplyActionRef,
};

use crate::model::{
    ApprovalRequest, ApprovalState, NewApprovalRequest, NewAuditEvent, StoredRememberedAnswer,
};
use crate::sqlite::SqliteStorage;
use crate::store::ApprovalStore;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Wraps a plain-string parse error so it satisfies `Box<dyn Error + Send + Sync>`.
#[derive(Debug)]
struct ParseError(String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ParseError {}

fn parse_uuid(s: &str) -> rusqlite::Result<Uuid> {
    s.parse::<Uuid>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

pub(super) fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

fn parse_str<T: std::str::FromStr>(s: &str, col: usize) -> rusqlite::Result<T>
where
    T::Err: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
{
    s.parse::<T>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Text,
            Box::new(ParseError(format!("{e}"))),
        )
    })
}

fn parse_json(text: &str, col: usize) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Text,
            Box::new(ParseError(e.to_string())),
        )
    })
}

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

/// The columns every SELECT of an approval row reads, in the order
/// `row_to_approval` takes them.
const APPROVAL_COLUMNS: &str = "id, turn_id, reply_message_id, reply_invocation_id, agent_id, subject, offered, tool_name, \
     tool_arguments, hook_name, prompt, context, state, timeout_at, timeout_policy, \
     decision_reason, created_at, decided_at";

fn parse_typed_json<T: serde::de::DeserializeOwned>(text: &str, col: usize) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Text,
            Box::new(ParseError(e.to_string())),
        )
    })
}

fn to_json_text<T: serde::Serialize>(value: &T) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(ParseError(e.to_string()))))
}

fn row_to_approval(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRequest> {
    let id: String = row.get(0)?;
    let turn_id: Option<String> = row.get(1)?;
    let reply_message_id: Option<String> = row.get(2)?;
    let reply_invocation_id: Option<String> = row.get(3)?;
    let owner = match (turn_id, reply_message_id, reply_invocation_id) {
        (Some(turn_id), None, None) => QuestionOwner::Turn(parse_uuid(&turn_id)?),
        (None, Some(message_id), Some(invocation_id)) => {
            QuestionOwner::ReplyAction(ReplyActionRef {
                invocation_id: parse_uuid(&invocation_id)?,
                message_id: parse_uuid(&message_id)?,
            })
        }
        _ => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(ParseError("a question without exactly one owner".into())),
            ));
        }
    };
    let agent_id: String = row.get(4)?;
    let subject_text: String = row.get(5)?;
    let offered_text: String = row.get(6)?;
    let tool_name: Option<String> = row.get(7)?;
    let tool_arguments_text: Option<String> = row.get(8)?;
    let hook_name: Option<String> = row.get(9)?;
    let prompt: String = row.get(10)?;
    let context_text: Option<String> = row.get(11)?;
    let state_str: String = row.get(12)?;
    let timeout_at_str: Option<String> = row.get(13)?;
    let timeout_policy_str: String = row.get(14)?;
    let decision_reason: Option<String> = row.get(15)?;
    let created_at_str: String = row.get(16)?;
    let decided_at_str: Option<String> = row.get(17)?;

    let tool_arguments = tool_arguments_text
        .as_deref()
        .map(|t| parse_json(t, 8))
        .transpose()?;

    let context = context_text
        .as_deref()
        .map(|t| parse_json(t, 11))
        .transpose()?;

    Ok(ApprovalRequest {
        id: parse_uuid(&id)?,
        owner,
        agent_id,
        subject: parse_typed_json(&subject_text, 5)?,
        offered: parse_typed_json(&offered_text, 6)?,
        tool_name,
        tool_arguments,
        hook_name,
        prompt,
        context,
        state: parse_str(&state_str, 12)?,
        timeout_at: timeout_at_str.as_deref().map(parse_dt).transpose()?,
        timeout_policy: parse_str(&timeout_policy_str, 14)?,
        decision_reason,
        created_at: parse_dt(&created_at_str)?,
        decided_at: decided_at_str.as_deref().map(parse_dt).transpose()?,
    })
}

/// Column order: id(0), subject(1), session_id(2), topic_id(3),
/// approval_id(4), created_at(5).
fn row_to_remembered_answer(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRememberedAnswer> {
    let id: String = row.get(0)?;
    let subject_text: String = row.get(1)?;
    let session_id: Option<String> = row.get(2)?;
    let topic_id: Option<String> = row.get(3)?;
    let approval_id: Option<String> = row.get(4)?;
    let created_at: String = row.get(5)?;
    let remembered_for = match (session_id, topic_id) {
        (Some(session_id), _) => RememberedFor::Session {
            session_id: parse_uuid(&session_id)?,
        },
        (None, Some(topic_id)) => RememberedFor::Topic {
            topic_id: parse_uuid(&topic_id)?,
        },
        (None, None) => RememberedFor::Everywhere,
    };
    Ok(StoredRememberedAnswer {
        id: parse_uuid(&id)?,
        answer: RememberedAnswer {
            subject: parse_typed_json::<QuestionSubject>(&subject_text, 1)?,
            remembered_for,
        },
        approval_id: approval_id.as_deref().map(parse_uuid).transpose()?,
        created_at: parse_dt(&created_at)?,
    })
}

// ---------------------------------------------------------------------------
// ApprovalStore
// ---------------------------------------------------------------------------

#[async_trait]
impl ApprovalStore for SqliteStorage {
    async fn create_approval(
        &self,
        mut approval: NewApprovalRequest,
    ) -> Result<ApprovalRequest, StorageError> {
        self.mask(&mut approval.prompt);
        if let Some(arguments) = approval.tool_arguments.as_mut() {
            self.mask_json(arguments);
        }
        if let Some(context) = approval.context.as_mut() {
            self.mask_json(context);
        }

        self.with_conn(move |conn| {
            let id = Uuid::new_v4();
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let subject_text = to_json_text(&approval.subject)?;
            let offered_text = to_json_text(&approval.offered)?;
            let state_str = ApprovalState::Pending.to_string();
            let timeout_at_str = approval.timeout_at.map(|at| at.to_rfc3339());
            let timeout_policy_str = approval.timeout_policy.to_string();
            let reply_action = match approval.owner {
                QuestionOwner::Turn(_) => None,
                QuestionOwner::ReplyAction(action) => Some(action),
            };

            // Serialise optional JSON fields to text.
            let tool_arguments_text = approval
                .tool_arguments
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(ParseError(e.to_string())))
                })?;

            let context_text = approval
                .context
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(ParseError(e.to_string())))
                })?;

            conn.execute(
                "INSERT INTO approval_requests
                 (id, turn_id, reply_message_id, reply_invocation_id, agent_id, subject,
                  offered, tool_name, tool_arguments, hook_name, prompt, context, state,
                  timeout_at, timeout_policy, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    id.to_string(),
                    approval.owner.turn_id().map(|id| id.to_string()),
                    reply_action.map(|action| action.message_id.to_string()),
                    reply_action.map(|action| action.invocation_id.to_string()),
                    &approval.agent_id,
                    &subject_text,
                    &offered_text,
                    &approval.tool_name,
                    &tool_arguments_text,
                    &approval.hook_name,
                    &approval.prompt,
                    &context_text,
                    &state_str,
                    &timeout_at_str,
                    &timeout_policy_str,
                    &now_str,
                ],
            )?;

            Ok(ApprovalRequest {
                id,
                owner: approval.owner,
                agent_id: approval.agent_id,
                subject: approval.subject,
                offered: approval.offered,
                tool_name: approval.tool_name,
                tool_arguments: approval.tool_arguments,
                hook_name: approval.hook_name,
                prompt: approval.prompt,
                context: approval.context,
                state: ApprovalState::Pending,
                timeout_at: approval.timeout_at,
                timeout_policy: approval.timeout_policy,
                decision_reason: None,
                created_at: now,
                decided_at: None,
            })
        })
        .await
    }

    async fn get_approval(&self, id: Uuid) -> Result<Option<ApprovalRequest>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {APPROVAL_COLUMNS} FROM approval_requests WHERE id = ?1"),
                params![id.to_string()],
                row_to_approval,
            )
            .optional()
        })
        .await
    }

    async fn refresh_session_question(
        &self,
        session_id: Uuid,
        id: Uuid,
    ) -> Result<crate::model::SessionQuestionResult<()>, StorageError> {
        self.with_conn(|conn| {
            super::session_question::while_pending(conn, session_id, id, |_| Ok(()))
        })
        .await
    }

    async fn list_pending_by_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<ApprovalRequest>, StorageError> {
        let agent_id = agent_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM approval_requests
                 WHERE state = 'pending' AND agent_id = ?1
                 ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map(params![&agent_id], row_to_approval)?;
            rows.collect()
        })
        .await
    }

    async fn list_pending_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ApprovalRequest>, StorageError> {
        let session_id_str = session_id.to_string();
        self.with_conn(move |conn| {
            // Join through the owning turn or reply → thread to scope approvals
            // to this session.
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM approval_requests
                 WHERE state = 'pending'
                   AND (turn_id IN (
                       SELECT t.id FROM turns t
                       INNER JOIN threads th ON th.id = t.thread_id
                       WHERE th.session_id = ?1
                   ) OR reply_message_id IN (
                       SELECT m.id FROM messages m
                       INNER JOIN threads th ON th.id = m.thread_id
                       WHERE th.session_id = ?1
                   ))
                 ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map(params![&session_id_str], row_to_approval)?;
            rows.collect()
        })
        .await
    }

    async fn list_all_pending(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM approval_requests
                 WHERE state = 'pending'
                 ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map([], row_to_approval)?;
            rows.collect()
        })
        .await
    }

    async fn list_approvals(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM approval_requests ORDER BY created_at DESC"
            ))?;
            let rows = stmt.query_map([], row_to_approval)?;
            rows.collect()
        })
        .await
    }

    async fn update_approval_state(
        &self,
        id: Uuid,
        state: ApprovalState,
        reason: Option<&str>,
    ) -> Result<bool, StorageError> {
        let state_str = state.to_string();
        let reason = reason.map(|s| s.to_owned());
        self.with_conn(move |conn| {
            let now_str = Utc::now().to_rfc3339();
            // Only update rows that are still Pending — the WHERE clause on
            // state='pending' implements optimistic concurrency control.
            let rows_changed = conn.execute(
                "UPDATE approval_requests
                 SET state = ?1, decision_reason = ?2, decided_at = ?3
                 WHERE id = ?4 AND state = 'pending'",
                params![&state_str, &reason, &now_str, id.to_string()],
            )?;
            Ok(rows_changed > 0)
        })
        .await
    }

    async fn cleanup_orphaned_approvals(&self) -> Result<u64, StorageError> {
        self.with_conn(|conn| {
            let rows_changed = conn.execute(
                "UPDATE approval_requests
                 SET state = 'expired'
                 WHERE state = 'pending'
                   AND turn_id NOT IN (SELECT id FROM turns)",
                [],
            )?;
            Ok(rows_changed as u64)
        })
        .await
    }

    async fn remember_answer(
        &self,
        answer: RememberedAnswer,
        approval_id: Option<Uuid>,
    ) -> Result<StoredRememberedAnswer, StorageError> {
        self.with_conn(move |conn| {
            let subject_text = to_json_text(&answer.subject)?;
            let (session_id, topic_id) = match answer.remembered_for {
                RememberedFor::Session { session_id } => (Some(session_id.to_string()), None),
                RememberedFor::Topic { topic_id } => (None, Some(topic_id.to_string())),
                RememberedFor::Everywhere => (None, None),
            };
            conn.execute(
                "INSERT OR IGNORE INTO remembered_answers
                 (id, subject, session_id, topic_id, approval_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    Uuid::new_v4().to_string(),
                    &subject_text,
                    &session_id,
                    &topic_id,
                    approval_id.map(|id| id.to_string()),
                    Utc::now().to_rfc3339(),
                ],
            )?;
            conn.query_row(
                "SELECT id, subject, session_id, topic_id, approval_id, created_at
                 FROM remembered_answers
                 WHERE subject = ?1 AND session_id IS ?2 AND topic_id IS ?3",
                params![&subject_text, &session_id, &topic_id],
                row_to_remembered_answer,
            )
        })
        .await
    }

    async fn remembered_answers(
        &self,
        place: QuestionPlace,
    ) -> Result<Vec<StoredRememberedAnswer>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, subject, session_id, topic_id, approval_id, created_at
                 FROM remembered_answers
                 WHERE session_id = ?1
                    OR topic_id = ?2
                    OR (session_id IS NULL AND topic_id IS NULL)
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(
                params![
                    place.session_id.to_string(),
                    place.topic_id.map(|id| id.to_string()),
                ],
                row_to_remembered_answer,
            )?;
            rows.collect()
        })
        .await
    }

    async fn every_remembered_answer(&self) -> Result<Vec<StoredRememberedAnswer>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, subject, session_id, topic_id, approval_id, created_at
                 FROM remembered_answers
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], row_to_remembered_answer)?;
            rows.collect()
        })
        .await
    }

    async fn forget_answer(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            let kept = transaction
                .query_row(
                    "SELECT id, subject, session_id, topic_id, approval_id, created_at
                     FROM remembered_answers WHERE id = ?1",
                    params![id.to_string()],
                    row_to_remembered_answer,
                )
                .optional()?;
            let Some(kept) = kept else {
                return Ok(false);
            };
            transaction.execute(
                "DELETE FROM remembered_answers WHERE id = ?1",
                params![id.to_string()],
            )?;
            crate::sqlite::audit::insert_audit_event(
                &transaction,
                NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: match kept.answer.remembered_for {
                        RememberedFor::Session { session_id } => Some(session_id),
                        RememberedFor::Topic { .. } | RememberedFor::Everywhere => None,
                    },
                    entity_kind: "remembered_answer".to_string(),
                    entity_id: id.to_string(),
                    event_kind: "answer_forgotten".to_string(),
                    summary: "remembered answer forgotten".to_string(),
                    metadata: serde_json::json!({
                        "kind": kept.answer.subject.kind(),
                        "subject": kept.answer.subject,
                        "remembered_for": kept.answer.remembered_for,
                    }),
                },
            )?;
            transaction.commit()?;
            Ok(true)
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Tests (written first — implementation follows above)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use rusqlite::params;
    use uuid::Uuid;

    use crate::model::{ApprovalState, NewApprovalRequest, NewSession, NewTopic};
    use crate::sqlite::SqliteStorage;
    use crate::store::{ApprovalStore, AuditStore, SessionStore, TopicStore};
    use swage_core::ApprovalTimeoutPolicy;
    use swage_protocol::client::question::{
        AnswerScope, LocationAccess, QuestionPlace, QuestionSubject, RememberedAnswer,
        RememberedFor,
    };

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    /// Build a full topic → session → thread → turn chain and return the
    /// storage instance plus the newly created turn's id.
    async fn make_turn(storage: &SqliteStorage) -> Uuid {
        let topic = storage
            .create(NewTopic {
                name: "p".into(),
                slug: "p".into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "test-agent".to_string(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        let thread_id = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'test-agent', ?3, ?3)",
                    params![thread_id.to_string(), session.id.to_string(), &now],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let turn_id = Uuid::new_v4();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO turns (id, thread_id, agent_id, state, created_at)
                     VALUES (?1, ?2, 'test-agent', 'pending', ?3)",
                    params![turn_id.to_string(), thread_id.to_string(), &now],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        turn_id
    }

    fn tool_request(turn_id: Uuid) -> NewApprovalRequest {
        NewApprovalRequest {
            owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
            agent_id: "test-agent".to_string(),
            subject: QuestionSubject::ToolCall {
                tool: "shell".to_string(),
            },
            offered: vec![AnswerScope::Once, AnswerScope::Session],
            tool_name: Some("shell".to_string()),
            tool_arguments: Some(serde_json::json!({"cmd": "rm -rf /tmp/test"})),
            hook_name: None,
            prompt: "Approve shell command?".to_string(),
            context: None,
            timeout_at: Some(Utc::now() + chrono::Duration::seconds(60)),
            timeout_policy: ApprovalTimeoutPolicy::Reject,
        }
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn create_and_get_approval() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        let created = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        assert_eq!(created.owner.turn_id(), Some(turn_id));
        assert_eq!(created.agent_id, "test-agent");
        assert_eq!(created.tool_name.as_deref(), Some("shell"));
        assert_eq!(created.state, ApprovalState::Pending);
        assert!(created.decided_at.is_none());
        assert!(created.decision_reason.is_none());

        let fetched = storage.get_approval(created.id).await.unwrap().unwrap();
        assert_eq!(fetched.id, created.id);
        assert_eq!(fetched.owner.turn_id(), Some(turn_id));
        assert_eq!(fetched.state, ApprovalState::Pending);
        assert_eq!(fetched.subject, created.subject);
        assert_eq!(
            fetched.offered,
            [AnswerScope::Once, AnswerScope::Session],
            "the row keeps the answers the question was raised with"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_approval_returns_none_for_unknown_id() {
        let storage = SqliteStorage::in_memory().unwrap();
        let result = storage.get_approval(Uuid::new_v4()).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_pending_by_agent_filters_correctly() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        // Create two requests for agent-a and one for agent-b.
        let mut req_a = tool_request(turn_id);
        req_a.agent_id = "agent-a".to_string();
        storage.create_approval(req_a.clone()).await.unwrap();
        storage.create_approval(req_a).await.unwrap();

        let mut req_b = tool_request(turn_id);
        req_b.agent_id = "agent-b".to_string();
        storage.create_approval(req_b).await.unwrap();

        let a_pending = storage.list_pending_by_agent("agent-a").await.unwrap();
        assert_eq!(a_pending.len(), 2, "agent-a should have 2 pending requests");

        let b_pending = storage.list_pending_by_agent("agent-b").await.unwrap();
        assert_eq!(b_pending.len(), 1, "agent-b should have 1 pending request");

        let c_pending = storage.list_pending_by_agent("agent-c").await.unwrap();
        assert!(
            c_pending.is_empty(),
            "unknown agent should have no pending requests"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_all_pending_returns_all_pending() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();

        let all = storage.list_all_pending().await.unwrap();
        assert_eq!(all.len(), 2);
        for req in &all {
            assert_eq!(req.state, ApprovalState::Pending);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_approval_state_approves_pending_request() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let req = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();

        let updated = storage
            .update_approval_state(req.id, ApprovalState::Approved, Some("lgtm"))
            .await
            .unwrap();
        assert!(
            updated,
            "should return true when transitioning from Pending"
        );

        let fetched = storage.get_approval(req.id).await.unwrap().unwrap();
        assert_eq!(fetched.state, ApprovalState::Approved);
        assert_eq!(fetched.decision_reason.as_deref(), Some("lgtm"));
        assert!(
            fetched.decided_at.is_some(),
            "decided_at should be set after decision"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_approval_state_returns_false_on_concurrent_decision() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let req = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();

        // First decision succeeds.
        let first = storage
            .update_approval_state(req.id, ApprovalState::Approved, None)
            .await
            .unwrap();
        assert!(first, "first decision should succeed");

        // Second decision on an already-decided request must return false.
        let second = storage
            .update_approval_state(req.id, ApprovalState::Rejected, Some("too late"))
            .await
            .unwrap();
        assert!(
            !second,
            "second decision should return false (already decided)"
        );

        // State must still be Approved — the second attempt must not overwrite.
        let fetched = storage.get_approval(req.id).await.unwrap().unwrap();
        assert_eq!(fetched.state, ApprovalState::Approved);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_all_pending_excludes_decided_requests() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        let req = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap(); // stays Pending

        // Decide the first.
        storage
            .update_approval_state(req.id, ApprovalState::Approved, None)
            .await
            .unwrap();

        let pending = storage.list_all_pending().await.unwrap();
        assert_eq!(
            pending.len(),
            1,
            "decided request should not appear in list_all_pending"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cleanup_orphaned_approvals_marks_expired() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        // Create a pending request.
        let req = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        assert_eq!(req.state, ApprovalState::Pending);

        // Delete the parent turn — the FK cascade removes the row, but we
        // test cleanup_orphaned_approvals against the case where we manually
        // break the link by deleting via raw SQL ignoring FKs, then running cleanup.
        //
        // Instead, create a request with a turn_id that never existed, bypassing
        // the FK temporarily via a raw insert.
        let orphan_id = Uuid::new_v4();
        let ghost_turn_id = Uuid::new_v4(); // not in turns table
        let now = Utc::now().to_rfc3339();
        let far_future = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        storage
            .with_conn(|conn| {
                // Temporarily disable FK enforcement to insert a dangling row.
                conn.execute_batch("PRAGMA foreign_keys=OFF;")?;
                conn.execute(
                    "INSERT INTO approval_requests
                     (id, turn_id, agent_id, subject, offered, prompt, state, timeout_at, timeout_policy, created_at)
                     VALUES (?1,?2,'orphan-agent','{\"kind\":\"unsandboxed\"}','[\"session\"]','?','pending',?3,'reject',?4)",
                    params![orphan_id.to_string(), ghost_turn_id.to_string(), far_future, now],
                )?;
                conn.execute_batch("PRAGMA foreign_keys=ON;")?;
                Ok(())
            })
            .await
            .unwrap();

        // cleanup_orphaned_approvals should mark the dangling row as Expired.
        let count = storage.cleanup_orphaned_approvals().await.unwrap();
        assert_eq!(count, 1, "one orphaned approval should be expired");

        let orphan = storage.get_approval(orphan_id).await.unwrap().unwrap();
        assert_eq!(orphan.state, ApprovalState::Expired);

        // The non-orphaned request should remain Pending.
        let still_pending = storage.get_approval(req.id).await.unwrap().unwrap();
        assert_eq!(still_pending.state, ApprovalState::Pending);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_arguments_round_trip_as_json() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        let args = serde_json::json!({"cmd": "ls", "flags": ["-l", "-a"]});
        let mut req = tool_request(turn_id);
        req.tool_arguments = Some(args.clone());

        let created = storage.create_approval(req).await.unwrap();
        assert_eq!(created.tool_arguments, Some(args.clone()));

        let fetched = storage.get_approval(created.id).await.unwrap().unwrap();
        assert_eq!(fetched.tool_arguments, Some(args));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_keeps_the_hook_that_raised_it() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        let req = NewApprovalRequest {
            hook_name: Some("pre_exec".to_string()),
            context: Some(serde_json::json!({"step": "init"})),
            ..tool_request(turn_id)
        };

        let created = storage.create_approval(req).await.unwrap();
        assert_eq!(created.hook_name.as_deref(), Some("pre_exec"));

        let fetched = storage.get_approval(created.id).await.unwrap().unwrap();
        assert_eq!(fetched.hook_name.as_deref(), Some("pre_exec"));
        assert_eq!(fetched.context, Some(serde_json::json!({"step": "init"})));
    }

    async fn make_session(storage: &SqliteStorage, slug: &str) -> (Uuid, Uuid) {
        let topic = storage
            .create(NewTopic {
                name: slug.into(),
                slug: slug.into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        (topic.id, session.id)
    }

    fn read_of(path: &str) -> QuestionSubject {
        QuestionSubject::Location {
            path: path.to_string(),
            access: LocationAccess::Read,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_remembered_answer_is_read_back_with_what_it_allows_and_where() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
        };
        let answer =
            RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Topic, &place).unwrap();

        let stored = storage.remember_answer(answer.clone(), None).await.unwrap();
        assert_eq!(stored.answer, answer);

        let kept = storage.remembered_answers(place).await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(
            kept[0].answer.remembered_for,
            RememberedFor::Topic { topic_id }
        );
        assert!(kept[0].answer.covers(&read_of("/srv/data/in"), &place));
        assert!(!kept[0].answer.covers(
            &QuestionSubject::Location {
                path: "/srv/data".to_string(),
                access: LocationAccess::Write,
            },
            &place
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remembered_answers_are_listed_only_where_they_apply() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let (other_topic_id, other_session_id) = make_session(&storage, "q").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
        };
        let other = QuestionPlace {
            session_id: other_session_id,
            topic_id: Some(other_topic_id),
        };
        for scope in [
            AnswerScope::Session,
            AnswerScope::Topic,
            AnswerScope::Everywhere,
        ] {
            let path = format!("/srv/{scope:?}");
            storage
                .remember_answer(
                    RememberedAnswer::given(read_of(&path), scope, &place).unwrap(),
                    None,
                )
                .await
                .unwrap();
        }

        assert_eq!(storage.remembered_answers(place).await.unwrap().len(), 3);
        let elsewhere = storage.remembered_answers(other).await.unwrap();
        assert_eq!(elsewhere.len(), 1);
        assert_eq!(
            elsewhere[0].answer.remembered_for,
            RememberedFor::Everywhere
        );
        let without_topic = QuestionPlace {
            session_id: other_session_id,
            topic_id: None,
        };
        assert_eq!(
            storage
                .remembered_answers(without_topic)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remembering_the_same_answer_twice_keeps_one() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
        };
        let answer =
            RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Everywhere, &place).unwrap();

        let first = storage.remember_answer(answer.clone(), None).await.unwrap();
        let second = storage.remember_answer(answer, None).await.unwrap();

        assert_eq!(first.id, second.id);
        assert_eq!(storage.remembered_answers(place).await.unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_answer_goes_with_its_session() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
        };
        storage
            .remember_answer(
                RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Session, &place)
                    .unwrap(),
                None,
            )
            .await
            .unwrap();

        storage.delete_session(session_id).await.unwrap();

        assert!(storage.remembered_answers(place).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_forgotten_answer_no_longer_applies_and_the_forgetting_is_recorded() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
        };
        let stored = storage
            .remember_answer(
                RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Everywhere, &place)
                    .unwrap(),
                None,
            )
            .await
            .unwrap();

        assert!(storage.forget_answer(stored.id).await.unwrap());
        assert!(!storage.forget_answer(stored.id).await.unwrap());

        assert!(storage.remembered_answers(place).await.unwrap().is_empty());
        let events = storage.list_audit_events().await.unwrap();
        let forgotten = events
            .iter()
            .find(|event| event.event_kind == "answer_forgotten")
            .expect("an audit event for the forgotten answer");
        assert_eq!(forgotten.entity_id, stored.id.to_string());
        assert_eq!(forgotten.metadata["remembered_for"]["scope"], "everywhere");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn asking_a_question_is_in_the_audit_trail_while_it_waits() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let approval = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();

        let events = storage.list_audit_events().await.unwrap();
        let asked = events
            .iter()
            .find(|event| event.event_kind == "question_asked")
            .expect("an audit event for the waiting question");
        assert_eq!(asked.entity_id, approval.id.to_string());
        assert!(asked.session_id.is_some());
        assert_eq!(asked.metadata["kind"], "tool_call");
        assert_eq!(asked.metadata["subject"]["tool"], "shell");
        assert_eq!(
            asked.metadata["offered"],
            serde_json::json!(["once", "session"])
        );
        assert_eq!(asked.metadata["tool_arguments"]["cmd"], "rm -rf /tmp/test");
        assert_eq!(asked.metadata["prompt"], "Approve shell command?");
        assert!(asked.metadata["timeout_at"].is_string());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remembering_an_answer_is_in_the_audit_trail() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
        };
        let stored = storage
            .remember_answer(
                RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Session, &place)
                    .unwrap(),
                None,
            )
            .await
            .unwrap();

        let events = storage.list_audit_events().await.unwrap();
        let event = events
            .iter()
            .find(|event| event.event_kind == "answer_remembered")
            .expect("an audit event for the remembered answer");
        assert_eq!(event.entity_id, stored.id.to_string());
        assert_eq!(event.session_id, Some(session_id));
        assert_eq!(event.metadata["kind"], "location");
        assert_eq!(event.metadata["subject"]["access"], "read");
    }
}
