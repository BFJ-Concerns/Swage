use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use swage_protocol::client::question::{
    AlsoOpens, AnswerScope, QuestionPlace, QuestionSubject, RememberedAnswer, RememberedFor,
};

use crate::model::{
    ActingAgent, ApprovalRequest, ApprovalState, NewApprovalRequest, NewAuditEvent,
    StoredRememberedAnswer, UnsettledChange, UnsettledChangesEdit,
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
const APPROVAL_COLUMNS: &str = "id, owner, agent_id, subject, offered, tool_name, \
     tool_arguments, hook_name, prompt, context, state, timeout_at, timeout_policy, \
     decision_reason, created_at, decided_at, session_id, used_at, place, allowed_for, \
     alternatives, alternative";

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
    let owner: String = row.get(1)?;
    let agent_id: String = row.get(2)?;
    let subject_text: String = row.get(3)?;
    let offered_text: String = row.get(4)?;
    let tool_name: Option<String> = row.get(5)?;
    let tool_arguments_text: Option<String> = row.get(6)?;
    let hook_name: Option<String> = row.get(7)?;
    let prompt: String = row.get(8)?;
    let context_text: Option<String> = row.get(9)?;
    let state_str: String = row.get(10)?;
    let timeout_at_str: Option<String> = row.get(11)?;
    let timeout_policy_str: String = row.get(12)?;
    let decision_reason: Option<String> = row.get(13)?;
    let created_at_str: String = row.get(14)?;
    let decided_at_str: Option<String> = row.get(15)?;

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
        owner: parse_typed_json(&owner, 1)?,
        session_id: row
            .get::<_, Option<String>>(16)?
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        agent_id,
        subject: parse_typed_json(&subject_text, 3)?,
        offered: parse_typed_json(&offered_text, 4)?,
        alternatives: parse_typed_json(&row.get::<_, String>(20)?, 20)?,
        alternative: row.get(21)?,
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
        used_at: row
            .get::<_, Option<String>>(17)?
            .as_deref()
            .map(parse_dt)
            .transpose()?,
        place: row
            .get::<_, Option<String>>(18)?
            .as_deref()
            .map(|place| parse_typed_json(place, 18))
            .transpose()?,
        allowed_for: row
            .get::<_, Option<String>>(19)?
            .map(|scope| parse_typed_json(&serde_json::Value::String(scope).to_string(), 19))
            .transpose()?,
    })
}

/// The columns of a remembered answer, in the order
/// [`row_to_remembered_answer`] reads them.
const REMEMBERED_ANSWER_COLUMNS: &str = "id, subject, leaves_out, approval_id, created_at, \
     session_id, topic_id, schedule_id, task_id, agent_id";

/// Column order: [`REMEMBERED_ANSWER_COLUMNS`].
fn row_to_remembered_answer(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRememberedAnswer> {
    let id: String = row.get(0)?;
    let subject_text: String = row.get(1)?;
    let leaves_out_text: String = row.get(2)?;
    let approval_id: Option<String> = row.get(3)?;
    let created_at: String = row.get(4)?;
    let mut named = [None, None, None, None, None];
    for (index, name) in named.iter_mut().enumerate() {
        *name = row.get::<_, Option<String>>(5 + index)?;
    }
    // The table's CHECK leaves at most one of them set.
    let remembered_for = match named {
        [Some(id), ..] => RememberedFor::Session {
            session_id: parse_uuid(&id)?,
        },
        [_, Some(id), ..] => RememberedFor::Topic {
            topic_id: parse_uuid(&id)?,
        },
        [_, _, Some(id), ..] => RememberedFor::Schedule {
            schedule_id: parse_uuid(&id)?,
        },
        [_, _, _, Some(task_id), _] => RememberedFor::Task { task_id },
        [_, _, _, _, Some(agent_id)] => RememberedFor::Agent { agent_id },
        [None, None, None, None, None] => RememberedFor::Everywhere,
    };
    Ok(StoredRememberedAnswer {
        id: parse_uuid(&id)?,
        answer: RememberedAnswer {
            subject: parse_typed_json::<QuestionSubject>(&subject_text, 1)?,
            remembered_for,
            leaves_out: parse_typed_json::<Vec<Uuid>>(&leaves_out_text, 2)?,
        },
        approval_id: approval_id.as_deref().map(parse_uuid).transpose()?,
        created_at: parse_dt(&created_at)?,
    })
}

// ---------------------------------------------------------------------------
// ApprovalStore
// ---------------------------------------------------------------------------

fn store_remembered_answer(
    conn: &rusqlite::Connection,
    answer: RememberedAnswer,
    approval_id: Option<Uuid>,
) -> rusqlite::Result<StoredRememberedAnswer> {
    let subject_text = to_json_text(&answer.subject)?;
    let [session_id, topic_id, schedule_id, task_id, agent_id] =
        remembered_for_columns(&answer.remembered_for);
    // The identity of an answer includes the work it leaves out, as the
    // text this writes: the same lineage always serialises the same way.
    let leaves_out_text = to_json_text(&answer.leaves_out)?;
    conn.execute(
        "INSERT OR IGNORE INTO remembered_answers
         (id, subject, session_id, topic_id, schedule_id, task_id, agent_id,
          leaves_out, approval_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            Uuid::new_v4().to_string(),
            &subject_text,
            &session_id,
            &topic_id,
            &schedule_id,
            &task_id,
            &agent_id,
            &leaves_out_text,
            approval_id.map(|id| id.to_string()),
            Utc::now().to_rfc3339(),
        ],
    )?;
    conn.query_row(
        &format!(
            "SELECT {REMEMBERED_ANSWER_COLUMNS}
             FROM remembered_answers
             WHERE subject = ?1 AND session_id IS ?2 AND topic_id IS ?3
               AND schedule_id IS ?4 AND task_id IS ?5 AND agent_id IS ?6
               AND leaves_out = ?7"
        ),
        params![
            &subject_text,
            &session_id,
            &topic_id,
            &schedule_id,
            &task_id,
            &agent_id,
            &leaves_out_text
        ],
        row_to_remembered_answer,
    )
}

/// `session_id`, `topic_id`, `schedule_id`, `task_id` and `agent_id` of an
/// answer remembered for `remembered_for`.
fn remembered_for_columns(remembered_for: &RememberedFor) -> [Option<String>; 5] {
    let mut columns = [None, None, None, None, None];
    match remembered_for {
        RememberedFor::Session { session_id } => columns[0] = Some(session_id.to_string()),
        RememberedFor::Topic { topic_id } => columns[1] = Some(topic_id.to_string()),
        RememberedFor::Schedule { schedule_id } => columns[2] = Some(schedule_id.to_string()),
        RememberedFor::Task { task_id } => columns[3] = Some(task_id.clone()),
        RememberedFor::Agent { agent_id } => columns[4] = Some(agent_id.clone()),
        RememberedFor::Everywhere => {}
    }
    columns
}

/// Whether the work a question was asked for will find `answer` when it is
/// taken up again, so that there is no single use left to keep for it. The
/// session a question belongs to need not be the one that asked: a worker
/// asks in its parent's, and its successor has a session of its own. A
/// schedule that runs in a conversation is that schedule's only while it runs.
fn reaches_the_work_again(answer: &RememberedAnswer) -> bool {
    !matches!(
        answer.remembered_for,
        RememberedFor::Session { .. } | RememberedFor::Schedule { .. }
    )
}

/// When a yes that is remembered for longer counts as used, given as the next
/// parameter: at once, but where its question said that it opens something
/// beside its subject. That is opened to this one call, which still has to
/// take it up.
const USED_WHERE_REMEMBERED: &str = "CASE WHEN json_extract(context, '$.also_opens') IS NULL THEN";

/// Canonical JSON string with object keys sorted, for hashing unmasked call
/// arguments without depending on JSON object key order.
fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            let mut out = String::from("{");
            for (index, (k, v)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(v));
            }
            out.push('}');
            out
        }
        serde_json::Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn json_contains_redacted(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains(swage_core::REDACTED_SECRET),
        serde_json::Value::Array(items) => items.iter().any(json_contains_redacted),
        serde_json::Value::Object(map) => map.iter().any(|(key, val)| {
            key.contains(swage_core::REDACTED_SECRET) || json_contains_redacted(val)
        }),
        _ => false,
    }
}

/// SHA-384 hex digest of the canonical unmasked `(tool_name, tool_arguments)`,
/// computed before secret values are redacted so two calls differing only in
/// which stored secret they hold never compare equal.
fn call_digest(tool: Option<&str>, arguments: Option<&serde_json::Value>) -> Option<String> {
    use sha2::{Digest, Sha384};
    let (Some(tool), Some(arguments)) = (tool, arguments) else {
        return None;
    };
    let mut hasher = Sha384::new();
    hasher.update(tool.as_bytes());
    hasher.update(b"\0");
    hasher.update(canonical_json(arguments).as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

/// Update the original `tool_calls` row that raised `approval_id` when a
/// waiting question settles, so both the live view and a reopened conversation
/// (including a helper's) show what became of it.
pub(super) fn sync_tool_call_status(
    conn: &rusqlite::Connection,
    approval_id: Uuid,
    new_status: &str,
) -> rusqlite::Result<()> {
    let linked: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT turn_id, json_extract(place, '$.turn_id'), json_extract(context, '$.tool_call_id')
             FROM approval_requests WHERE id = ?1",
            params![approval_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((turn_id, place_turn_id, tool_call_id)) = linked else {
        return Ok(());
    };
    let (Some(turn_id), Some(call_id)) = (turn_id.or(place_turn_id), tool_call_id) else {
        return Ok(());
    };
    conn.execute(
        "UPDATE tool_calls SET status = ?1
         WHERE turn_id = ?2 AND call_id = ?3 AND status IN ('waiting', 'rejected', 'expired')",
        params![new_status, turn_id, call_id],
    )?;
    Ok(())
}

/// Verify inside the active transaction that a question tied to a schedule's
/// work still describes that schedule's current instructions, script and check.
fn schedule_matches_in_tx(
    conn: &rusqlite::Connection,
    approval_id: Uuid,
) -> rusqlite::Result<bool> {
    let info: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT json_extract(place, '$.schedule_id'),
                    json_extract(subject, '$.schedule_id'),
                    json_extract(context, '$.schedule_work')
             FROM approval_requests WHERE id = ?1",
            params![approval_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((place_sched, subject_sched, work_json)) = info else {
        return Ok(true);
    };
    let Some(schedule_id_str) = place_sched.or(subject_sched) else {
        return Ok(true);
    };
    let Some(work_json) = work_json else {
        return Ok(true);
    };
    let schedule_id = parse_uuid(&schedule_id_str)?;
    let expected: serde_json::Value = parse_json(&work_json, 2)?;
    let Some(schedule) = super::schedule::get_schedule_in(conn, schedule_id)? else {
        return Ok(false);
    };
    Ok(crate::model::schedule_work_digest(&schedule) == expected)
}

/// Whether two remembered subjects name the same underlying target, matching
/// stored logins by id so renaming a login never hides an unused yes from
/// Forget.
fn same_remembered_target(a: &QuestionSubject, b: &QuestionSubject) -> bool {
    use swage_protocol::client::resource::ResourceItem;
    match (a, b) {
        (
            QuestionSubject::Resource { resource: ra },
            QuestionSubject::Resource { resource: rb },
        ) => match (&ra.item, &rb.item) {
            (
                ResourceItem::Login { id: Some(id_a), .. },
                ResourceItem::Login { id: Some(id_b), .. },
            ) => ra.machine == rb.machine && id_a == id_b,
            // Forget the same permission, even under a different login
            // name. A wider answer covers an exact one, but only one way.
            (
                ResourceItem::AdministratorCommand { .. },
                ResourceItem::AdministratorCommand { .. },
            ) => ra.covers(rb) && rb.covers(ra),
            _ => ra == rb,
        },
        (
            QuestionSubject::Secret {
                secret_id: id_a,
                site: site_a,
                ..
            },
            QuestionSubject::Secret {
                secret_id: id_b,
                site: site_b,
                ..
            },
        ) => id_a == id_b && site_a == site_b,
        _ => a == b,
    }
}

/// Keep `approval` as an open question, its parts masked already
/// ([`SqliteStorage::masked_question`]), with `call_digest` computed from the
/// unmasked call beforehand.
fn insert_question(
    conn: &rusqlite::Connection,
    id: Uuid,
    approval: &NewApprovalRequest,
    digest: Option<&str>,
) -> rusqlite::Result<ApprovalRequest> {
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let subject_text = to_json_text(&approval.subject)?;
    let offered_text = to_json_text(&approval.offered)?;
    let state_str = ApprovalState::Pending.to_string();
    let timeout_at_str = approval.timeout_at.map(|at| at.to_rfc3339());
    let timeout_policy_str = approval.timeout_policy.to_string();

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

    conn.execute("INSERT INTO chat_code_sequence DEFAULT VALUES", [])?;
    let chat_code = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO approval_requests
         (id, owner, agent_id, subject, offered, tool_name, tool_arguments,
          hook_name, prompt, context, state, timeout_at, timeout_policy, created_at,
          place, alternatives, call_digest, chat_code)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            id.to_string(),
            to_json_text(&approval.owner)?,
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
            approval.place.as_ref().map(to_json_text).transpose()?,
            to_json_text(&approval.alternatives)?,
            digest,
            chat_code,
        ],
    )?;

    conn.query_row(
        &format!("SELECT {APPROVAL_COLUMNS} FROM session_questions WHERE id = ?1"),
        params![id.to_string()],
        row_to_approval,
    )
}

/// The name a scope has on the wire, which is how a question keeps it.
fn scope_column(scope: AnswerScope) -> rusqlite::Result<String> {
    Ok(to_json_text(&scope)?.trim_matches('"').to_owned())
}

/// End the single use that `forgotten` would leave behind it: that of every
/// question it was given to. The answer is kept with the first of them
/// alone, so the others are known by what was allowed, how far and where.
fn end_uses_of(conn: &rusqlite::Connection, forgotten: &RememberedAnswer) -> rusqlite::Result<()> {
    end_answers(conn, |question| {
        let (Some(scope), Some(session_id)) = (question.allowed_for, question.session_id) else {
            return false;
        };
        let place = question.place.clone().unwrap_or(QuestionPlace {
            session_id,
            ..Default::default()
        });
        !scope.is_once()
            && question
                .alternative
                .map_or(&question.subject, |index| {
                    &question.alternatives[index as usize]
                })
                .allows()
                .into_iter()
                .any(|subject| {
                    same_remembered_target(&subject, &forgotten.subject)
                        && RememberedAnswer::given(subject, scope, &place)
                            .is_some_and(|given| given.remembered_for == forgotten.remembered_for)
                })
    })
}

/// The questions whose yes the person has not ended. Its work has still to
/// take it up, or has done and may give it back.
fn answers_not_ended(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<ApprovalRequest>> {
    conn.prepare(&format!(
        "SELECT {APPROVAL_COLUMNS} FROM session_questions
         WHERE state = 'approved' AND ended_at IS NULL AND owner_session_id IS NOT NULL"
    ))?
    .query_map([], row_to_approval)?
    .collect()
}

/// End the single use of each yes given to a question `ended` holds of, so
/// that no work takes it up, nor gives it back to be taken up again.
pub(super) fn end_answers(
    conn: &rusqlite::Connection,
    ended: impl Fn(&ApprovalRequest) -> bool,
) -> rusqlite::Result<()> {
    let given = answers_not_ended(conn)?;
    for question in given.iter().filter(|question| ended(question)) {
        conn.execute(
            "UPDATE approval_requests SET used_at = COALESCE(used_at, ?1), ended_at = ?1
             WHERE id = ?2",
            params![Utc::now().to_rfc3339(), question.id.to_string()],
        )?;
    }
    Ok(())
}

pub(super) fn every_remembered_answer(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<Vec<StoredRememberedAnswer>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REMEMBERED_ANSWER_COLUMNS}
         FROM remembered_answers
         ORDER BY created_at ASC"
    ))?;
    let rows = stmt.query_map([], row_to_remembered_answer)?;
    rows.collect()
}

/// Write what the remembered answer `id` allows, which names the same thing
/// as before under another name, unless another answer kept for the same place
/// allows exactly that. Says whether it was written.
pub(super) fn store_answers_subject(
    conn: &rusqlite::Connection,
    id: Uuid,
    subject: &QuestionSubject,
) -> rusqlite::Result<bool> {
    let written = conn.execute(
        "UPDATE OR IGNORE remembered_answers SET subject = ?2 WHERE id = ?1",
        params![id.to_string(), to_json_text(subject)?],
    )?;
    Ok(written > 0)
}

/// Delete a remembered answer and record that it was forgotten, in the
/// caller's transaction.
pub(super) fn forget_remembered_answer(
    conn: &rusqlite::Connection,
    kept: &StoredRememberedAnswer,
    source: &str,
    forgotten_by: Option<ActingAgent>,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM remembered_answers WHERE id = ?1",
        params![kept.id.to_string()],
    )?;
    // The yes it was kept from is not left to be used once, as one given to a
    // question of the conversation's own can be.
    end_uses_of(conn, &kept.answer)?;
    let mut metadata = serde_json::json!({
        "kind": kept.answer.subject.kind(),
        "subject": kept.answer.subject,
        "remembered_for": kept.answer.remembered_for,
        "leaves_out": kept.answer.leaves_out,
        "source": source,
    });
    if let Some(agent) = forgotten_by {
        agent.name_in(&mut metadata);
    }
    crate::sqlite::audit::insert_audit_event(
        conn,
        NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: match kept.answer.remembered_for {
                RememberedFor::Session { session_id } => Some(session_id),
                _ => None,
            },
            entity_kind: "remembered_answer".to_string(),
            entity_id: kept.id.to_string(),
            event_kind: "answer_forgotten".to_string(),
            summary: "remembered answer forgotten".to_string(),
            metadata,
        },
    )?;
    Ok(())
}

/// The answer, the chat that gave it and consumption of its message
/// stand or fall together, even if the gateway stops before replying.
fn record_answer_source(
    conn: &rusqlite::Connection,
    id: Uuid,
    source: Option<crate::model::ChatAnswerSource>,
) -> rusqlite::Result<()> {
    let Some(source) = source else {
        return Ok(());
    };
    let chat = source.chat;
    let marked = conn.execute(
        "UPDATE approval_chat_deliveries SET answered_here = 1
         WHERE approval_id = ?1 AND integration = ?2 AND account = ?3 AND conversation = ?4",
        params![
            id.to_string(),
            chat.integration,
            chat.account,
            chat.conversation
        ],
    )?;
    if marked != 1 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    if let Some(message_id) = source.inbox_id {
        let consumed = conn.execute(
            "UPDATE channel_inbound_messages
             SET state = 'discarded', discard_reason = 'answered_question'
             WHERE id = ?1 AND integration = ?2 AND account = ?3 AND conversation = ?4
               AND state = 'pending'
               AND NOT EXISTS (SELECT 1 FROM turn_queue_channel_messages q WHERE q.message_id = channel_inbound_messages.id)",
            params![message_id.to_string(), chat.integration, chat.account, chat.conversation],
        )?;
        if consumed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
    }
    Ok(())
}

/// Settle the question `id`, where a turn still waits on it. A question
/// somebody else settled first keeps their answer, and one left to its session
/// is settled as the session's, with what follows from its answer, however it
/// was read before.
fn settle(
    conn: &rusqlite::Connection,
    id: Uuid,
    state: ApprovalState,
    reason: Option<&str>,
    alternative: Option<u32>,
) -> rusqlite::Result<bool> {
    let settled = conn.execute(
        "UPDATE approval_requests
         SET state = ?1, decision_reason = ?2, decided_at = ?3, alternative = ?5
         WHERE id = ?4 AND state = 'pending' AND owner_session_id IS NULL",
        params![
            state.to_string(),
            reason,
            Utc::now().to_rfc3339(),
            id.to_string(),
            alternative,
        ],
    )?;
    Ok(settled > 0)
}

/// Whether the login `id` can be used and has been marked `marks` times, as
/// it had when a question about it was answered.
fn login_stands(conn: &rusqlite::Connection, id: Uuid, marks: u32) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM secrets WHERE id = ?1 AND times_marked = ?2
         AND status = 'active' AND ended_at IS NULL)",
        params![id.to_string(), marks],
        |row| row.get(0),
    )
}

impl SqliteStorage {
    /// Apply the same masking to the question and to a call taking up
    /// its one use. A schedule can ask for several commands at once.
    fn mask_administrator_arguments(&self, subject: &mut QuestionSubject) -> bool {
        use swage_protocol::client::resource::ResourceItem;

        let resources = match subject {
            QuestionSubject::Resource { resource } => std::slice::from_mut(resource),
            QuestionSubject::ScheduleNeeds { needs, .. } => needs.as_mut_slice(),
            _ => return false,
        };
        let mut changed = false;
        for resource in resources {
            if let ResourceItem::AdministratorCommand { call } = &mut resource.item {
                changed |= call.mask_arguments(|text| self.secret_values.mask(text));
            }
        }
        changed
    }

    /// `approval` with every registered secret's value taken out of it.
    fn masked_question(&self, mut approval: NewApprovalRequest) -> NewApprovalRequest {
        self.mask(&mut approval.prompt);
        for subject in std::iter::once(&mut approval.subject).chain(&mut approval.alternatives) {
            // A masked command or a missing or masked action cannot
            // identify a reusable permission.
            let once = match subject {
                QuestionSubject::ToolCall {
                    action: Some(action),
                    ..
                } => action.is_empty() || self.secret_values.mask(action),
                _ => self.mask_administrator_arguments(subject),
            };
            if once {
                approval.offered.retain(AnswerScope::is_once);
            }
        }
        if approval.offered.iter().all(AnswerScope::is_once) {
            approval.alternatives.clear();
        }
        if let Some(arguments) = approval.tool_arguments.as_mut() {
            self.mask_json(arguments);
        }
        if let Some(context) = approval.context.as_mut() {
            self.mask_json(context);
        }

        approval
    }
}

fn unsettled_changes(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<UnsettledChange>> {
    conn.prepare(
        "SELECT value, being_saved, was, made, asked_in, question_id
         FROM unsettled_changes ORDER BY value, being_saved",
    )?
    .query_map([], |row| {
        let json = |column| parse_str::<serde_json::Value>(&row.get::<_, String>(column)?, column);
        Ok(UnsettledChange {
            value: row.get(0)?,
            being_saved: row.get(1)?,
            was: json(2)?,
            made: json(3)?,
            asked_in: parse_uuid(&row.get::<_, String>(4)?)?,
            question_id: row
                .get::<_, Option<String>>(5)?
                .map(|id| parse_uuid(&id))
                .transpose()?,
        })
    })?
    .collect()
}

/// End an open question of the session's for `reason`, with nothing to follow
/// from it. Returns whether it was open.
fn withdraw(
    conn: &rusqlite::Connection,
    session_id: Uuid,
    id: Uuid,
    reason: &str,
) -> rusqlite::Result<bool> {
    let withdrawn = conn.execute(
        "UPDATE approval_requests
         SET state = 'expired', offered = '[]', decision_reason = ?3, decided_at = ?4
         WHERE id = ?1 AND owner_session_id = ?2 AND state = 'pending'",
        params![
            id.to_string(),
            session_id.to_string(),
            reason,
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(withdrawn > 0)
}

/// Record that the work of `session_id` in `turn_id` took up a yes given
/// once, or gave it back since the call it was for did not run.
fn record_use(
    conn: &rusqlite::Connection,
    answer: &ApprovalRequest,
    event_kind: &str,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
) -> rusqlite::Result<()> {
    crate::sqlite::audit::insert_audit_event(
        conn,
        NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: answer.session_id,
            entity_kind: "approval".to_string(),
            entity_id: answer.id.to_string(),
            event_kind: event_kind.to_string(),
            summary: event_kind.replace('_', " "),
            metadata: serde_json::json!({
                "kind": answer.subject.kind(),
                "subject": answer.subject,
                "session_id": session_id,
                "turn_id": turn_id,
            }),
        },
    )
    .map(drop)
}

fn spend_answer(
    tx: &rusqlite::Transaction<'_>,
    answer: &mut ApprovalRequest,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
) -> rusqlite::Result<()> {
    let now = Utc::now();
    tx.execute(
        "UPDATE approval_requests SET used_at = ?2 WHERE id = ?1",
        params![answer.id.to_string(), now.to_rfc3339()],
    )?;
    record_use(tx, answer, "answer_used", session_id, turn_id)?;
    answer.used_at = Some(now);
    Ok(())
}

/// Make a question that nothing waits on any more its session's own.
const GIVE_TO_SESSION: &str = "owner = json_object('session_id', ?2)";

#[async_trait]
impl ApprovalStore for SqliteStorage {
    async fn create_approval_as(
        &self,
        id: Uuid,
        approval: NewApprovalRequest,
    ) -> Result<ApprovalRequest, StorageError> {
        let digest = call_digest(
            approval.tool_name.as_deref(),
            approval.tool_arguments.as_ref(),
        );
        let approval = self.masked_question(approval);
        self.with_conn(move |conn| insert_question(conn, id, &approval, digest.as_deref()))
            .await
    }

    async fn reopen_approval_carrying_digest(
        &self,
        approval: NewApprovalRequest,
        from_approval_id: Uuid,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        let already_redacted = approval
            .tool_name
            .as_deref()
            .is_some_and(|name| name.contains(swage_core::REDACTED_SECRET))
            || approval
                .tool_arguments
                .as_ref()
                .is_some_and(json_contains_redacted);
        let fresh_digest = (!already_redacted)
            .then(|| {
                call_digest(
                    approval.tool_name.as_deref(),
                    approval.tool_arguments.as_ref(),
                )
            })
            .flatten();
        let mut approval = self.masked_question(approval);
        self.with_conn(move |conn| {
            let source: Option<(Option<String>, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT call_digest, tool_name, tool_arguments
                     FROM approval_requests WHERE id = ?1",
                    params![from_approval_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let digest = if approval.tool_name.is_some() {
                match source {
                    Some((Some(stored_digest), _, _)) => Some(stored_digest),
                    Some((None, source_tool, source_args))
                        if source_tool
                            .as_deref()
                            .is_some_and(|n| n.contains(swage_core::REDACTED_SECRET))
                            || source_args
                                .as_deref()
                                .is_some_and(|a| a.contains(swage_core::REDACTED_SECRET)) =>
                    {
                        // Upgraded masked row whose unmasked call was never
                        // hashed: never hash the redacted text and never offer
                        // an unusable one-time scope.
                        approval.offered.retain(|scope| !scope.is_once());
                        None
                    }
                    _ => fresh_digest,
                }
            } else {
                None
            };
            if approval.offered.is_empty() {
                return Ok(None);
            }
            insert_question(conn, Uuid::new_v4(), &approval, digest.as_deref()).map(Some)
        })
        .await
    }

    async fn get_approval(&self, id: Uuid) -> Result<Option<ApprovalRequest>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {APPROVAL_COLUMNS} FROM session_questions WHERE id = ?1"),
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

    async fn decide_session_question(
        &self,
        session_id: Uuid,
        id: Uuid,
        decision: crate::model::SessionQuestionDecision,
    ) -> Result<crate::model::SessionQuestionResult<()>, StorageError> {
        self.decide_session_question_discarding(session_id, id, decision, None)
            .await
    }

    async fn decide_session_question_discarding(
        &self,
        session_id: Uuid,
        id: Uuid,
        decision: crate::model::SessionQuestionDecision,
        answer_source: Option<crate::model::ChatAnswerSource>,
    ) -> Result<crate::model::SessionQuestionResult<()>, StorageError> {
        use crate::model::SessionQuestionDecision;

        let result = self
            .with_conn(move |conn| {
                super::session_question::while_pending(conn, session_id, id, |tx| {
                    let mut used_at = None;
                    let mut allowed_for = None;
                    let mut alternative = None;
                    // A switch of preset is whole in this write, so nothing is
                    // left to follow it.
                    let follow_up =
                        !matches!(decision, SessionQuestionDecision::AllowPreset { .. });
                    let (outcome, reason) = match decision {
                        SessionQuestionDecision::Reject { reason } => {
                            (ApprovalState::Rejected, reason)
                        }
                        SessionQuestionDecision::Allow {
                            alternative: selected,
                            scope,
                            remember,
                            reason,
                        } => {
                            if !schedule_matches_in_tx(tx, id)? {
                                return Ok(false);
                            }
                            allowed_for = Some(scope_column(scope)?);
                            alternative = selected;
                            used_at = remember.iter().any(reaches_the_work_again).then(Utc::now);
                            for answer in remember {
                                store_remembered_answer(tx, answer, Some(id))?;
                            }
                            tx.execute(
                                "DELETE FROM unsettled_changes WHERE question_id = ?1",
                                [id.to_string()],
                            )?;
                            (ApprovalState::Approved, reason)
                        }
                        SessionQuestionDecision::AllowCovered { scope, reason } => {
                            if !schedule_matches_in_tx(tx, id)? {
                                return Ok(false);
                            }
                            allowed_for = Some(scope_column(scope)?);
                            used_at = Some(Utc::now());
                            tx.execute(
                                "DELETE FROM unsettled_changes WHERE question_id = ?1",
                                [id.to_string()],
                            )?;
                            (ApprovalState::Approved, reason)
                        }
                        SessionQuestionDecision::AllowPreset {
                            choice,
                            remember,
                            reason,
                        } => {
                            if let Some(answer) = remember {
                                store_remembered_answer(tx, answer, Some(id))?;
                            }
                            tx.execute(
                                "UPDATE sessions SET permission_preset = ?1, ask_before_changes = ?2 \
                                 WHERE id = ?3",
                                params![
                                    super::session::preset_column(choice.preset),
                                    choice.ask_before_changes,
                                    session_id.to_string()
                                ],
                            )?;
                            (ApprovalState::Approved, reason)
                        }
                    };
                    tx.execute(
                        &format!(
                            "UPDATE approval_requests
                         SET state = ?1, decision_reason = ?2, decided_at = ?3,
                             used_at = {USED_WHERE_REMEMBERED} ?5 END,
                             allowed_for = ?6, follow_up_due = ?7, alternative = ?8
                         WHERE id = ?4"
                        ),
                        params![
                            outcome.to_string(),
                            reason,
                            Utc::now().to_rfc3339(),
                            id.to_string(),
                            used_at.map(|at| at.to_rfc3339()),
                            allowed_for,
                            follow_up,
                            alternative,
                        ],
                    )?;
                    sync_tool_call_status(tx, id, &outcome.to_string())?;
                    record_answer_source(tx, id, answer_source)?;
                    Ok(true)
                })
            })
            .await?;
        Ok(match result {
            crate::model::SessionQuestionResult::InTime(true) => {
                crate::model::SessionQuestionResult::InTime(())
            }
            crate::model::SessionQuestionResult::InTime(false) => {
                crate::model::SessionQuestionResult::Closed
            }
            crate::model::SessionQuestionResult::ExpiredNow => {
                crate::model::SessionQuestionResult::ExpiredNow
            }
            crate::model::SessionQuestionResult::Closed => {
                crate::model::SessionQuestionResult::Closed
            }
        })
    }

    async fn list_pending_by_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<ApprovalRequest>, StorageError> {
        let agent_id = agent_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM session_questions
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
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM session_questions
                 WHERE state = 'pending'
                   AND session_id = ?1
                 ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map(params![&session_id_str], row_to_approval)?;
            rows.collect()
        })
        .await
    }

    async fn list_session_approvals(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ApprovalRequest>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM session_questions
                 WHERE session_id = ?1 OR json_extract(place, '$.session_id') = ?1
                 ORDER BY created_at DESC"
            ))?;
            let rows = stmt.query_map(params![session_id.to_string()], row_to_approval)?;
            rows.collect()
        })
        .await
    }

    async fn list_all_pending(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM session_questions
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
                "SELECT {APPROVAL_COLUMNS} FROM session_questions ORDER BY created_at DESC"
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
        self.update_approval_state_discarding(id, state, reason, None)
            .await
    }

    async fn update_approval_state_discarding(
        &self,
        id: Uuid,
        state: ApprovalState,
        reason: Option<&str>,
        answer_source: Option<crate::model::ChatAnswerSource>,
    ) -> Result<bool, StorageError> {
        let reason = reason.map(|s| s.to_owned());
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let settled = settle(&tx, id, state, reason.as_deref(), None)?;
            if settled {
                record_answer_source(&tx, id, answer_source)?;
            }
            tx.commit()?;
            Ok(settled)
        })
        .await
    }

    async fn set_approval_deadline(
        &self,
        id: Uuid,
        timeout_at: Option<chrono::DateTime<Utc>>,
    ) -> Result<(), StorageError> {
        let timeout_at = timeout_at.map(|at| at.to_rfc3339());
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE approval_requests SET timeout_at = ?1
                 WHERE id = ?2 AND state = 'pending'",
                params![timeout_at, id.to_string()],
            )
            .map(drop)
        })
        .await
    }

    async fn leave_question_waiting(
        &self,
        id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        self.with_conn(move |conn| {
            let left = conn.execute(
                &format!(
                    "UPDATE approval_requests SET {GIVE_TO_SESSION}
                     WHERE id = ?1 AND state = 'pending' AND turn_id IS NOT NULL"
                ),
                params![id.to_string(), session_id.to_string()],
            )?;
            if left == 0 {
                return Ok(None);
            }
            conn.query_row(
                &format!("SELECT {APPROVAL_COLUMNS} FROM session_questions WHERE id = ?1"),
                params![id.to_string()],
                row_to_approval,
            )
            .optional()
        })
        .await
    }

    async fn allow_after_all(
        &self,
        id: Uuid,
        session_id: Uuid,
        scope: AnswerScope,
        alternative: Option<u32>,
        remember: Vec<RememberedAnswer>,
    ) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            if !schedule_matches_in_tx(&tx, id)? {
                return Ok(false);
            }
            let now = Utc::now().to_rfc3339();
            let used_at = remember.iter().any(reaches_the_work_again).then_some(&now);
            let allowed = tx.execute(
                &format!(
                    "UPDATE approval_requests
                     SET {GIVE_TO_SESSION}, state = 'approved', decision_reason = NULL,
                         decided_at = ?3, used_at = {USED_WHERE_REMEMBERED} ?4 END,
                         allowed_for = ?5, follow_up_due = 1, alternative = ?6
                     WHERE id = ?1 AND state IN ('rejected', 'expired')
                       AND (turn_id IS NOT NULL OR owner_session_id IS NOT NULL)"
                ),
                params![
                    id.to_string(),
                    session_id.to_string(),
                    &now,
                    used_at,
                    scope_column(scope)?,
                    alternative,
                ],
            )?;
            if allowed == 0 {
                return Ok(false);
            }
            for answer in remember {
                store_remembered_answer(&tx, answer, Some(id))?;
            }
            sync_tool_call_status(&tx, id, "approved")?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    async fn use_answer_for_resumption(
        &self,
        id: Uuid,
        session_id: Uuid,
        turn_id: Uuid,
    ) -> Result<Option<swage_protocol::client::resource::Resource>, StorageError> {
        self.with_conn(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let Some(mut answer) = tx
                .query_row(
                    &format!(
                        "SELECT {APPROVAL_COLUMNS} FROM session_questions
                          WHERE id = ?1 AND owner_session_id = ?2
                            AND state = 'approved' AND used_at IS NULL"
                    ),
                    params![id.to_string(), session_id.to_string()],
                    row_to_approval,
                )
                .optional()?
            else {
                return Ok(None);
            };
            let Some(resource) = answer.resumed_resource() else {
                return Ok(None);
            };
            if !schedule_matches_in_tx(&tx, id)? {
                return Ok(None);
            }
            spend_answer(&tx, &mut answer, Some(session_id), Some(turn_id))?;
            tx.commit()?;
            Ok(Some(resource))
        })
        .await
    }

    async fn use_answer_for_change(
        &self,
        sessions: Vec<Uuid>,
        turn_id: Option<Uuid>,
        schedule_id: Option<Uuid>,
        mut asked: QuestionSubject,
        call: Option<(String, serde_json::Value)>,
        also_opens: Vec<AlsoOpens>,
        expected_change_digest: Option<String>,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        // Compute the unmasked call digest before masking so two calls
        // differing only in which stored secret they hold never compare equal.
        let incoming_digest = call
            .as_ref()
            .and_then(|(tool, arguments)| call_digest(Some(tool), Some(arguments)));
        // A question's arguments are kept masked, so the call is compared as
        // it would be kept.
        let masked_command = self.mask_administrator_arguments(&mut asked);
        let call = call.map(|(tool, mut arguments)| {
            self.mask_json(&mut arguments);
            (tool, arguments)
        });
        self.with_conn(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let unused = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {APPROVAL_COLUMNS}, call_digest FROM session_questions
                     WHERE state = 'approved' AND used_at IS NULL AND owner_session_id = ?1
                     ORDER BY created_at ASC"
                ))?;
                let mut unused: Vec<(ApprovalRequest, Option<String>)> = Vec::new();
                for session in &sessions {
                    for row in stmt.query_map(params![session.to_string()], |row| {
                        Ok((
                            row_to_approval(row)?,
                            row.get::<_, Option<String>>("call_digest")?,
                        ))
                    })? {
                        let (answer, digest) = row?;
                        if !unused.iter().any(|(existing, _)| existing.id == answer.id) {
                            unused.push((answer, digest));
                        }
                    }
                }
                if let Some(sched_id) = schedule_id {
                    // A schedule's reopened or left-waiting question may sit in
                    // its maker, continuation or notice conversation rather than
                    // a fresh run's own session; match any unused approved answer
                    // placed for this schedule.
                    let mut sched_stmt = tx.prepare(&format!(
                        "SELECT {APPROVAL_COLUMNS}, call_digest FROM session_questions
                         WHERE state = 'approved' AND used_at IS NULL
                           AND json_extract(place, '$.schedule_id') = ?1
                         ORDER BY created_at ASC"
                    ))?;
                    for row in sched_stmt.query_map(params![sched_id.to_string()], |row| {
                        Ok((
                            row_to_approval(row)?,
                            row.get::<_, Option<String>>("call_digest")?,
                        ))
                    })? {
                        let (answer, digest) = row?;
                        if !unused.iter().any(|(existing, _)| existing.id == answer.id) {
                            unused.push((answer, digest));
                        }
                    }
                }
                unused
            };
            let mut matched = None;
            for (answer, stored_digest) in unused {
                // A worker continues on its own answer. Another worker
                // sharing the conversation must not spend its one-off yes.
                if let Some(place) = &answer.place
                    && sessions.first() != Some(&place.session_id)
                    && tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND origin_kind='workflow_worker')",
                        [place.session_id.to_string()], |row| row.get::<_, bool>(0),
                    )?
                {
                    continue;
                }
                let masked_without_digest = stored_digest.is_none()
                    && (answer
                        .tool_name
                        .as_deref()
                        .is_some_and(|name| name.contains(swage_core::REDACTED_SECRET))
                        || answer
                            .tool_arguments
                            .as_ref()
                            .is_some_and(json_contains_redacted));
                let digest_matches = !masked_without_digest
                    && match (stored_digest.as_deref(), incoming_digest.as_deref()) {
                        (Some(stored), Some(incoming)) => stored == incoming,
                        // Masked arguments alone cannot tell two commands apart.
                        _ => !masked_command,
                    };
                if digest_matches
                    && answer.allows_once(
                        &asked,
                        call.as_ref(),
                        &also_opens,
                        schedule_id,
                        expected_change_digest.as_deref(),
                    )
                    && schedule_matches_in_tx(&tx, answer.id)?
                {
                    matched = Some(answer);
                    break;
                }
            }
            let Some(mut answer) = matched else {
                return Ok(None);
            };
            spend_answer(&tx, &mut answer, sessions.first().copied(), turn_id)?;
            tx.commit()?;
            Ok(Some(answer))
        })
        .await
    }

    async fn chat_code_of(&self, id: Uuid) -> Result<Option<u64>, StorageError> {
        self.with_conn(move |conn| {
            let code: Option<Option<i64>> = conn
                .query_row(
                    "SELECT chat_code FROM approval_requests WHERE id = ?1",
                    params![id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(code.flatten().and_then(|c| u64::try_from(c).ok()))
        })
        .await
    }

    async fn record_chat_delivery(
        &self,
        approval_id: Uuid,
        integration: &str,
        account: &str,
        conversation: &str,
        sent_at: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        self.record_chat_delivery_outcome(
            approval_id,
            integration,
            account,
            conversation,
            sent_at,
            crate::model::ChatDeliveryStatus::Delivered,
            None,
        )
        .await
    }

    async fn record_chat_delivery_parts(
        &self,
        approval_id: Uuid,
        integration: &str,
        account: &str,
        conversation: &str,
        started_at: DateTime<Utc>,
        sent_at: DateTime<Utc>,
        status: crate::model::ChatDeliveryStatus,
        external_message_ids: Vec<i64>,
    ) -> Result<(), StorageError> {
        let integration = integration.to_owned();
        let account = account.to_owned();
        let conversation = conversation.to_owned();
        let started_at = started_at.to_rfc3339();
        let sent_at = sent_at.to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO approval_chat_deliveries
                 (approval_id, integration, account, conversation, started_at, sent_at, delivery_status, external_message_ids)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(approval_id, integration, account, conversation) DO UPDATE SET
                   started_at = MIN(COALESCE(approval_chat_deliveries.started_at, excluded.started_at), excluded.started_at),
                   sent_at = excluded.sent_at,
                   delivery_status = excluded.delivery_status,
                   external_message_ids = excluded.external_message_ids,
                   pending_part = NULL, pending_part_is_last = 0",
                params![
                    approval_id.to_string(),
                    integration,
                    account,
                    conversation,
                    started_at,
                    sent_at,
                    status.as_str(),
                    to_json_text(&external_message_ids)?,
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn record_chat_delivery_outcome(
        &self,
        approval_id: Uuid,
        integration: &str,
        account: &str,
        conversation: &str,
        sent_at: DateTime<Utc>,
        status: crate::model::ChatDeliveryStatus,
        external_message_id: Option<i64>,
    ) -> Result<(), StorageError> {
        self.record_chat_delivery_parts(
            approval_id,
            integration,
            account,
            conversation,
            sent_at,
            sent_at,
            status,
            external_message_id.into_iter().collect(),
        )
        .await
    }

    async fn expect_question_part(
        &self,
        id: Uuid,
        chat: &crate::model::PendingChannelOrigin,
        digest: [u8; 48],
        last: bool,
    ) -> Result<(), StorageError> {
        let chat = chat.clone();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE approval_chat_deliveries SET pending_part = ?5, pending_part_is_last = ?6
                 WHERE approval_id = ?1 AND integration = ?2 AND account = ?3 AND conversation = ?4
                   AND delivery_status = 'uncertain' AND pending_part IS NULL",
                params![
                    id.to_string(),
                    chat.integration,
                    chat.account,
                    chat.conversation,
                    digest.as_slice(),
                    last
                ],
            )?;
            if changed != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            Ok(())
        })
        .await
    }

    async fn confirm_question_part(
        &self,
        chat: &crate::model::PendingChannelOrigin,
        digest: [u8; 48],
        message_id: i64,
    ) -> Result<(), StorageError> {
        let chat = chat.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE approval_chat_deliveries
                 SET external_message_ids = json_insert(external_message_ids, '$[#]', ?5),
                     sent_at = ?6,
                     delivery_status = CASE WHEN pending_part_is_last THEN 'delivered' ELSE 'uncertain' END,
                     pending_part = NULL, pending_part_is_last = 0
                 WHERE integration = ?1 AND account = ?2 AND conversation = ?3 AND pending_part = ?4",
                params![chat.integration, chat.account, chat.conversation, digest.as_slice(), message_id, Utc::now().to_rfc3339()],
            )?;
            Ok(())
        }).await
    }

    async fn remove_chat_delivery(
        &self,
        approval_id: Uuid,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<(), StorageError> {
        let integration = integration.to_owned();
        let account = account.to_owned();
        let conversation = conversation.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM approval_chat_deliveries
                 WHERE approval_id = ?1 AND integration = ?2 AND account = ?3 AND conversation = ?4",
                params![approval_id.to_string(), integration, account, conversation],
            )?;
            Ok(())
        })
        .await
    }

    async fn chat_delivery_records_for(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Vec<crate::model::ChatQuestionDelivery>, StorageError> {
        let integration = integration.to_owned();
        let account = account.to_owned();
        let conversation = conversation.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS}, q.chat_code, COALESCE(d.started_at, d.sent_at) AS delivery_started_at, d.sent_at, d.delivery_status, d.external_message_ids, d.answered_here
                 FROM approval_chat_deliveries d
                 JOIN session_questions q ON q.id = d.approval_id
                 WHERE d.integration = ?1 AND d.account = ?2 AND d.conversation = ?3
                 ORDER BY q.created_at ASC"
            ))?;
            let rows = stmt.query_map(params![integration, account, conversation], |row| {
                let question = row_to_approval(row)?;
                let chat_code = row
                    .get::<_, Option<i64>>("chat_code")?
                    .and_then(|c| u64::try_from(c).ok());
                let started_at = parse_dt(&row.get::<_, String>("delivery_started_at")?)?;
                let sent_at = parse_dt(&row.get::<_, String>("sent_at")?)?;
                let status_str: String = row.get("delivery_status")?;
                let ids = row.as_ref().column_index("external_message_ids")?;
                let answered_here = row.get::<_, i64>("answered_here")? != 0;
                Ok(crate::model::ChatQuestionDelivery {
                    question,
                    chat_code,
                    started_at,
                    sent_at,
                    status: crate::model::ChatDeliveryStatus::from_column(&status_str),
                    external_message_ids: parse_typed_json(&row.get::<_, String>(ids)?, ids)?,
                    answered_here,
                })
            })?;
            rows.collect()
        })
        .await
    }

    async fn chat_deliveries_for(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<u64>, DateTime<Utc>)>, StorageError> {
        let records = self
            .chat_delivery_records_for(integration, account, conversation)
            .await?;
        Ok(records
            .into_iter()
            .map(|r| (r.question, r.chat_code, r.sent_at))
            .collect())
    }

    async fn answers_not_ended(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        self.with_conn(answers_not_ended).await
    }

    async fn end_answers(&self, ids: Vec<Uuid>) -> Result<(), StorageError> {
        self.with_conn(move |conn| end_answers(conn, |question| ids.contains(&question.id)))
            .await
    }

    async fn give_back_answers(&self, ids: Vec<Uuid>) -> Result<(), StorageError> {
        use swage_protocol::client::resource::ResourceItem;
        self.with_conn(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            for id in ids {
                let answer: Option<ApprovalRequest> = tx
                    .query_row(
                        &format!(
                            "SELECT {APPROVAL_COLUMNS} FROM session_questions
                             WHERE id = ?1 AND state = 'approved' AND used_at IS NOT NULL AND ended_at IS NULL"
                        ),
                        params![id.to_string()],
                        row_to_approval,
                    )
                    .optional()?;
                let Some(answer) = answer else {
                    continue;
                };
                if !schedule_matches_in_tx(&tx, id)? {
                    continue;
                }
                let login_id = match &answer.subject {
                    QuestionSubject::Secret { secret_id, .. } => Some(*secret_id),
                    QuestionSubject::Resource { resource } => match resource.item {
                        ResourceItem::Login { id, .. } => id,
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(login_id) = login_id {
                    let active: bool = tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM secrets
                         WHERE id = ?1 AND status = 'active' AND ended_at IS NULL)",
                        params![login_id.to_string()],
                        |row| row.get(0),
                    )?;
                    if !active {
                        continue;
                    }
                }
                if answer.allowed_for.is_some_and(|scope| !scope.is_once()) {
                    let still_remembered: bool = tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM remembered_answers WHERE approval_id = ?1)",
                        params![id.to_string()],
                        |row| row.get(0),
                    )?;
                    if !still_remembered {
                        continue;
                    }
                }
                tx.execute(
                    "UPDATE approval_requests SET used_at = NULL WHERE id = ?1",
                    params![id.to_string()],
                )?;
                record_use(&tx, &answer, "answer_given_back", answer.session_id, None)?;
            }
            tx.commit()
        })
        .await
    }

    async fn questions_to_follow_up(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        self.with_conn(|conn| {
            conn.prepare(&format!(
                "SELECT {APPROVAL_COLUMNS} FROM session_questions
                 WHERE follow_up_due = 1 ORDER BY decided_at ASC"
            ))?
            .query_map([], row_to_approval)?
            .collect()
        })
        .await
    }

    async fn followed_up(&self, id: Uuid, decision: ApprovalState) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            // The only change to a settled decision is from refused or
            // expired to approved. No decision can come round again.
            conn.execute(
                "UPDATE approval_requests SET follow_up_due = 0
                 WHERE id = ?1 AND state = ?2 AND follow_up_due = 1",
                params![id.to_string(), decision.to_string()],
            )
            .map(|rows| rows != 0)
        })
        .await
    }

    async fn replace_session_questions(
        &self,
        replaced: Vec<(Uuid, Uuid)>,
        reason: &str,
        question: NewApprovalRequest,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        let digest = call_digest(
            question.tool_name.as_deref(),
            question.tool_arguments.as_ref(),
        );
        let (question, reason) = (self.masked_question(question), reason.to_owned());
        self.with_conn(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            for (session_id, id) in replaced {
                if !withdraw(&tx, session_id, id, &reason)? {
                    return Ok(None);
                }
            }
            let asked = insert_question(&tx, Uuid::new_v4(), &question, digest.as_deref())?;
            tx.commit()?;
            Ok(Some(asked))
        })
        .await
    }

    async fn unsettled_changes(&self) -> Result<Vec<UnsettledChange>, StorageError> {
        self.with_conn(unsettled_changes).await
    }

    async fn replace_unsettled_changes(
        &self,
        read: Vec<UnsettledChange>,
        mut edit: UnsettledChangesEdit,
    ) -> Result<bool, StorageError> {
        let digest = edit.ask.as_ref().and_then(|(_, question)| {
            call_digest(
                question.tool_name.as_deref(),
                question.tool_arguments.as_ref(),
            )
        });
        edit.ask = edit
            .ask
            .map(|(id, question)| (id, self.masked_question(question)));
        for (_, _, prompt) in &mut edit.reworded {
            self.mask(prompt);
        }
        if let Some((_, outcome)) = &mut edit.outcome {
            self.mask(outcome);
        }
        self.with_conn(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            if unsettled_changes(&tx)? != read {
                return Ok(false);
            }
            if let Some((id, question)) = &edit.ask {
                insert_question(&tx, *id, question, digest.as_deref())?;
            }
            tx.execute("DELETE FROM unsettled_changes", [])?;
            for row in &edit.now {
                tx.execute(
                    "INSERT INTO unsettled_changes
                     (value, being_saved, was, made, asked_in, question_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        row.value,
                        row.being_saved,
                        to_json_text(&row.was)?,
                        to_json_text(&row.made)?,
                        row.asked_in.to_string(),
                        row.question_id.map(|id| id.to_string()),
                    ],
                )?;
            }
            for (id, subject, prompt) in &edit.reworded {
                tx.execute(
                    "UPDATE approval_requests SET subject = ?2, prompt = ?3
                     WHERE id = ?1 AND state = 'pending'",
                    params![id.to_string(), to_json_text(subject)?, prompt],
                )?;
            }
            for (session_id, id) in &edit.closed {
                withdraw(&tx, *session_id, *id, "nothing is left of it to ask")?;
            }
            if let Some((id, outcome)) = &edit.outcome {
                tx.execute(
                    "UPDATE approval_requests SET context = json_object('outcome', ?2)
                     WHERE id = ?1",
                    params![id.to_string(), outcome],
                )?;
            }
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    async fn withdraw_session_question(
        &self,
        session_id: Uuid,
        id: Uuid,
        reason: &str,
    ) -> Result<bool, StorageError> {
        let reason = reason.to_owned();
        self.with_conn(move |conn| withdraw(conn, session_id, id, &reason))
            .await
    }

    async fn record_turn_stop(
        &self,
        turn_id: Uuid,
        reason: &str,
        at: DateTime<Utc>,
        hold_queue: bool,
    ) -> Result<u64, StorageError> {
        let reason = reason.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let at_str = at.to_rfc3339();
            let rows_changed = tx.execute(
                "UPDATE approval_requests
                 SET state = 'expired', decision_reason = ?1, decided_at = ?2
                 WHERE turn_id = ?3 AND state = 'pending'",
                params![&reason, &at_str, turn_id.to_string()],
            )?;
            let session_id = tx
                .query_row(
                    "SELECT h.session_id FROM turns t JOIN threads h ON h.id = t.thread_id
                     WHERE t.id = ?1",
                    [turn_id.to_string()],
                    |row| parse_uuid(&row.get::<_, String>(0)?),
                )
                .optional()?;
            let metadata = if hold_queue {
                serde_json::json!({})
            } else {
                serde_json::json!({ "hold_queue": false })
            };
            super::audit::insert_audit_event_at(
                &tx,
                crate::model::NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id,
                    entity_kind: "turn".into(),
                    entity_id: turn_id.to_string(),
                    event_kind: super::turn_queue::TURN_STOP_REQUESTED.into(),
                    summary: reason,
                    metadata,
                },
                at,
            )?;
            tx.commit()?;
            Ok(rows_changed as u64)
        })
        .await
    }

    async fn cleanup_orphaned_approvals(&self) -> Result<u64, StorageError> {
        self.with_conn(|conn| {
            let rows_changed = conn.execute(
                "UPDATE approval_requests
                 SET state = 'expired'
                 WHERE state = 'pending'
                   AND id IN (SELECT id FROM session_questions WHERE session_id IS NULL)",
                [],
            )?;
            let rows_changed =
                rows_changed + super::workflow::close_finished_worker_questions(conn, None)?;
            Ok(rows_changed as u64)
        })
        .await
    }

    async fn remember_answer_if_current(
        &self,
        answer: RememberedAnswer,
        approval_id: Option<Uuid>,
        login: Option<(Uuid, u32)>,
    ) -> Result<StoredRememberedAnswer, StorageError> {
        self.with_conn(move |conn| {
            let Some((id, marks)) = login else {
                return store_remembered_answer(conn, answer, approval_id).map(Some);
            };
            let transaction = conn.unchecked_transaction()?;
            let kept = store_remembered_answer(&transaction, answer, approval_id)?;
            if !login_stands(&transaction, id, marks)? {
                return Ok(None);
            }
            transaction.commit()?;
            Ok(Some(kept))
        })
        .await?
        .ok_or_else(|| StorageError::ConstraintViolation("The login changed.".into()))
    }

    async fn approve_and_remember(
        &self,
        id: Uuid,
        reason: Option<&str>,
        alternative: Option<u32>,
        answer: RememberedAnswer,
        login: Option<(Uuid, u32)>,
    ) -> Result<Option<bool>, StorageError> {
        self.approve_and_remember_discarding(id, reason, alternative, answer, login, None)
            .await
    }

    async fn approve_and_remember_discarding(
        &self,
        id: Uuid,
        reason: Option<&str>,
        alternative: Option<u32>,
        answer: RememberedAnswer,
        login: Option<(Uuid, u32)>,
        answer_source: Option<crate::model::ChatAnswerSource>,
    ) -> Result<Option<bool>, StorageError> {
        let reason = reason.map(str::to_owned);
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            if !settle(
                &transaction,
                id,
                ApprovalState::Approved,
                reason.as_deref(),
                alternative,
            )? {
                return Ok(None);
            }
            let stands = match login {
                Some((login, marks)) => login_stands(&transaction, login, marks)?,
                None => true,
            };
            if stands {
                store_remembered_answer(&transaction, answer, Some(id))?;
            }
            record_answer_source(&transaction, id, answer_source)?;
            transaction.commit()?;
            Ok(Some(stands))
        })
        .await
    }

    async fn remembered_answers(
        &self,
        place: QuestionPlace,
    ) -> Result<Vec<StoredRememberedAnswer>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {REMEMBERED_ANSWER_COLUMNS}
                 FROM remembered_answers
                 WHERE session_id = ?1
                    OR topic_id = ?2
                    OR schedule_id = ?3
                    OR task_id = ?4
                    OR agent_id = ?5
                    OR COALESCE(session_id, topic_id, schedule_id, task_id, agent_id) IS NULL
                 ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map(
                params![
                    place.session_id.to_string(),
                    place.topic_id.map(|id| id.to_string()),
                    place.schedule_id.map(|id| id.to_string()),
                    place.task_id,
                    place.agent_id,
                ],
                row_to_remembered_answer,
            )?;
            rows.collect()
        })
        .await
    }

    async fn every_remembered_answer(&self) -> Result<Vec<StoredRememberedAnswer>, StorageError> {
        self.with_conn(every_remembered_answer).await
    }

    async fn forget_answer(
        &self,
        id: Uuid,
        source: &str,
        forgotten_by: Option<ActingAgent>,
    ) -> Result<Option<RememberedAnswer>, StorageError> {
        let source = source.to_owned();
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            let kept = transaction
                .query_row(
                    &format!(
                        "SELECT {REMEMBERED_ANSWER_COLUMNS}
                         FROM remembered_answers WHERE id = ?1"
                    ),
                    params![id.to_string()],
                    row_to_remembered_answer,
                )
                .optional()?;
            let Some(kept) = kept else {
                return Ok(None);
            };
            forget_remembered_answer(&transaction, &kept, &source, forgotten_by)?;
            transaction.commit()?;
            Ok(Some(kept.answer))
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
        AnswerScope, AskingWork, LocationAccess, QuestionPlace, QuestionSubject, RememberedAnswer,
        RememberedFor,
    };
    use swage_protocol::client::resource::{Resource, ResourceItem};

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
                action: None,
            },
            alternatives: Vec::new(),
            offered: vec![AnswerScope::Once, AnswerScope::Session],
            tool_name: Some("shell".to_string()),
            tool_arguments: Some(serde_json::json!({"cmd": "rm -rf /tmp/test"})),
            hook_name: None,
            prompt: "Approve shell command?".to_string(),
            context: None,
            timeout_at: Some(Utc::now() + chrono::Duration::seconds(60)),
            timeout_policy: ApprovalTimeoutPolicy::Reject,
            place: None,
        }
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_action_subjects_do_not_retain_registered_secret_material() {
        use crate::store::SecretStore;

        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let secret = "test-registered-action";
        storage
            .registered_secret_values()
            .replace(vec![secret.into()]);
        let mut request = tool_request(turn_id);
        request.subject = QuestionSubject::ToolCall {
            tool: "shell".into(),
            action: Some(secret.into()),
        };
        request.tool_arguments = Some(serde_json::json!({"action": secret}));

        let created = storage.create_approval(request).await.unwrap();
        let stored = storage.get_approval(created.id).await.unwrap().unwrap();
        assert_eq!(
            stored.subject,
            QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: Some(swage_core::secret_masking::REDACTED_SECRET.into()),
            }
        );
        assert_eq!(created.subject, stored.subject);
        assert_eq!(stored.offered, vec![AnswerScope::Once]);
        assert_eq!(
            stored.tool_arguments.unwrap()["action"],
            swage_core::secret_masking::REDACTED_SECRET
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_masked_administrator_command_allows_only_its_original_call_once() {
        use crate::store::SecretStore;
        use swage_protocol::client::resource::AdministratorCommand;

        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session) = make_session(&storage, "masked-command").await;
        storage
            .registered_secret_values()
            .replace(vec!["private-alpha".into(), "private-beta".into()]);
        let request = |argument: &str| {
            let command = vec!["/bin/echo".to_owned(), argument.to_owned()];
            let arguments = serde_json::json!({"command": command});
            let subject = QuestionSubject::for_resource(&Resource::here(
                ResourceItem::AdministratorCommand {
                    call: Box::new(AdministratorCommand {
                        destination: None,
                        login: None,
                        login_id: None,
                        times_marked: None,
                        command,
                        script: None,
                        digest: None,
                    }),
                },
            ));
            NewApprovalRequest {
                alternatives: subject.alternatives(),
                tool_name: Some("administrator_command".into()),
                tool_arguments: Some(arguments),
                ..left_in(session, subject)
            }
        };
        let asked = storage
            .create_approval(request("private-alpha"))
            .await
            .unwrap();
        assert!(
            !serde_json::to_string(&asked)
                .unwrap()
                .contains("private-alpha")
        );
        assert_eq!(asked.offered, [AnswerScope::Once]);
        assert!(asked.alternatives.is_empty());
        storage
            .decide_session_question(session, asked.id, allow(AnswerScope::Once, vec![]))
            .await
            .unwrap();
        for (argument, allowed) in [
            ("private-beta", false),
            ("private-alpha", true),
            ("private-alpha", false),
        ] {
            let incoming = request(argument);
            let call = incoming.tool_name.zip(incoming.tool_arguments);
            let used = storage
                .use_answer(vec![session], None, None, incoming.subject, call, vec![])
                .await
                .unwrap();
            assert_eq!(used.is_some(), allowed, "{argument}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_and_get_approval() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;

        let created = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        assert_eq!(
            created.owner,
            swage_protocol::client::question::QuestionOwner::Turn(turn_id)
        );
        assert_eq!(created.agent_id, "test-agent");
        assert_eq!(created.tool_name.as_deref(), Some("shell"));
        assert_eq!(created.state, ApprovalState::Pending);
        assert!(created.decided_at.is_none());
        assert!(created.decision_reason.is_none());

        let fetched = storage.get_approval(created.id).await.unwrap().unwrap();
        assert_eq!(fetched.id, created.id);
        assert_eq!(fetched.owner, created.owner);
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
    async fn a_deadline_moves_only_while_its_question_is_pending() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let question = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        let deadline = Utc::now() + chrono::Duration::minutes(5);
        for timeout_at in [None, Some(deadline)] {
            storage
                .set_approval_deadline(question.id, timeout_at)
                .await
                .unwrap();
            let moved = storage.get_approval(question.id).await.unwrap().unwrap();
            assert_eq!(moved.timeout_at, timeout_at);
        }
        storage
            .update_approval_state(question.id, ApprovalState::Approved, None)
            .await
            .unwrap();
        storage
            .set_approval_deadline(question.id, None)
            .await
            .unwrap();
        let decided = storage.get_approval(question.id).await.unwrap().unwrap();
        assert_eq!(decided.timeout_at, Some(deadline));
    }

    /// A Stop's reason reaches every question its turn left unanswered,
    /// and no question already answered or expired: a decision once
    /// recorded keeps its reason.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_records_its_reason_on_unanswered_questions_only() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(
                storage
                    .create_approval(tool_request(turn_id))
                    .await
                    .unwrap()
                    .id,
            );
        }
        let [pending, cancelled, timed_out, approved] = ids[..] else {
            unreachable!()
        };
        for (id, state, reason) in [
            (cancelled, ApprovalState::Expired, "stopped unattributed"),
            (timed_out, ApprovalState::Expired, "approval timed out"),
            (approved, ApprovalState::Approved, "lgtm"),
        ] {
            storage
                .update_approval_state(id, state, Some(reason))
                .await
                .unwrap();
        }
        let recorded = storage
            .record_turn_questions_stopped(turn_id, "stopped by the person")
            .await
            .unwrap();
        assert_eq!(recorded, 1);
        for (id, state, reason) in [
            (
                pending,
                ApprovalState::Expired,
                Some("stopped by the person"),
            ),
            (
                cancelled,
                ApprovalState::Expired,
                Some("stopped unattributed"),
            ),
            (
                timed_out,
                ApprovalState::Expired,
                Some("approval timed out"),
            ),
            (approved, ApprovalState::Approved, Some("lgtm")),
        ] {
            let question = storage.get_approval(id).await.unwrap().unwrap();
            assert_eq!(question.state, state);
            assert_eq!(question.decision_reason.as_deref(), reason);
        }
        let events = storage.list_audit_events().await.unwrap();
        let reasons = |id: Uuid| {
            events
                .iter()
                .filter(|event| {
                    event.event_kind == "state_transition" && event.entity_id == id.to_string()
                })
                .map(|event| event.metadata["decision_reason"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(reasons(pending), ["stopped by the person"]);
        assert_eq!(reasons(cancelled), ["stopped unattributed"]);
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
                     (id, owner, agent_id, subject, offered, prompt, state, timeout_at, timeout_policy, created_at)
                     VALUES (?1,json_object('turn_id',?2),'orphan-agent','{\"kind\":\"unsandboxed\"}','[\"session\"]','?','pending',?3,'reject',?4)",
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

    /// A gateway that stops between the two would otherwise have allowed a
    /// call and lost how long the person allowed it for.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_is_approved_and_its_answer_kept_in_one_write() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let (topic_id, session_id) = make_session(&storage, "answers").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
        };
        let answer =
            |path| RememberedAnswer::given(read_of(path), AnswerScope::Session, &place).unwrap();
        let question = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        let approve = async |id, path, login| {
            storage
                .approve_and_remember(id, Some("yes"), None, answer(path), login)
                .await
                .unwrap()
        };
        assert_eq!(approve(question.id, "/srv/data", None).await, Some(true));
        assert_eq!(approve(question.id, "/srv/late", None).await, None);
        let settled = storage.get_approval(question.id).await.unwrap().unwrap();
        assert_eq!(settled.state, ApprovalState::Approved);

        // The login it was about can no longer be used: this once stands.
        let gone = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        let login = Some((Uuid::new_v4(), 0));
        assert_eq!(approve(gone.id, "/srv/gone", login).await, Some(false));
        let settled = storage.get_approval(gone.id).await.unwrap().unwrap();
        assert_eq!(settled.state, ApprovalState::Approved);
        let kept = storage.every_remembered_answer().await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].answer, answer("/srv/data"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_remembered_answer_is_read_back_with_what_it_allows_and_where() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
        };
        let answer =
            RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Topic, &place).unwrap();

        let stored = storage.remember_answer(answer.clone(), None).await.unwrap();
        assert_eq!(stored.answer, answer);

        let kept = storage.remembered_answers(place.clone()).await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(
            kept[0].answer.remembered_for,
            RememberedFor::Topic { topic_id }
        );
        assert!(kept[0].answer.leaves_out.is_empty());
        assert!(
            kept[0]
                .answer
                .covers(&read_of("/srv/data/in"), &place, AskingWork::Unread)
        );
        assert!(!kept[0].answer.covers(
            &QuestionSubject::Location {
                path: "/srv/data".to_string(),
                access: LocationAccess::Write,
            },
            &place,
            AskingWork::Unread
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_is_kept_with_the_work_it_leaves_out_and_beside_one_that_leaves_none() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let (_, agent_session_id) = make_session(&storage, "q").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
        };
        let persons =
            RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Everywhere, &place).unwrap();
        // A lineage is kept as given: the session above the agent's is one
        // the store no longer holds.
        let lineage = vec![agent_session_id, Uuid::new_v4()];
        let agents = persons.clone().leaving_out(lineage.clone());

        let first = storage.remember_answer(agents.clone(), None).await.unwrap();
        let again = storage.remember_answer(agents.clone(), None).await.unwrap();
        assert_eq!(first.id, again.id);
        assert_eq!(first.answer, agents);
        let whole = storage
            .remember_answer(persons.clone(), None)
            .await
            .unwrap();
        assert_ne!(whole.id, first.id);

        let kept = storage.remembered_answers(place.clone()).await.unwrap();
        assert_eq!(kept.len(), 2);
        let asked_in = |lineage: &[Uuid]| {
            kept.iter()
                .filter(|kept| {
                    kept.answer
                        .covers(&read_of("/srv/data"), &place, AskingWork::Lineage(lineage))
                })
                .map(|kept| kept.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(asked_in(&[session_id]), [first.id, whole.id]);
        assert_eq!(asked_in(&[Uuid::new_v4(), agent_session_id]), [whole.id]);

        storage.delete_session(agent_session_id).await.unwrap();
        assert_eq!(
            storage
                .forget_answer(first.id, "operator_http", None)
                .await
                .unwrap(),
            Some(agents),
            "the work left out outlives the agent's session"
        );
        let events = storage.list_audit_events().await.unwrap();
        for kind in ["answer_remembered", "answer_forgotten"] {
            let event = events
                .iter()
                .find(|event| event.event_kind == kind && event.entity_id == first.id.to_string())
                .unwrap_or_else(|| panic!("an audit event for {kind}"));
            assert_eq!(
                event.metadata["leaves_out"],
                serde_json::json!(lineage),
                "{kind}"
            );
        }
        let remembered_whole = events
            .iter()
            .find(|event| {
                event.event_kind == "answer_remembered" && event.entity_id == whole.id.to_string()
            })
            .expect("an audit event for the person's answer");
        assert_eq!(
            remembered_whole.metadata["leaves_out"],
            serde_json::json!([])
        );
        assert_eq!(
            remembered_whole.summary,
            "answer remembered for every session"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remembered_answers_are_listed_only_where_they_apply() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let (other_topic_id, other_session_id) = make_session(&storage, "q").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
        };
        let other = QuestionPlace {
            session_id: other_session_id,
            topic_id: Some(other_topic_id),
            ..Default::default()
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

        assert_eq!(
            storage
                .remembered_answers(place.clone())
                .await
                .unwrap()
                .len(),
            3
        );
        let elsewhere = storage.remembered_answers(other).await.unwrap();
        assert_eq!(elsewhere.len(), 1);
        assert_eq!(
            elsewhere[0].answer.remembered_for,
            RememberedFor::Everywhere
        );
        let without_topic = QuestionPlace {
            session_id: other_session_id,
            topic_id: None,
            ..Default::default()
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
            ..Default::default()
        };
        let answer =
            RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Everywhere, &place).unwrap();

        let first = storage.remember_answer(answer.clone(), None).await.unwrap();
        let second = storage.remember_answer(answer, None).await.unwrap();

        assert_eq!(first.id, second.id);
        assert_eq!(
            storage
                .remembered_answers(place.clone())
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_for_a_schedule_a_task_or_an_agent_is_read_back_where_it_applies() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (session_id, topic_id) = make_session(&storage, "answers").await;
        let schedule_id = Uuid::new_v4();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO schedules (id, message, status, kind, expression, session_policy,
                                            creator_kind, delivery_json, created_at, updated_at)
                     VALUES (?1, 'look', 'active', 'once', 'now', '{}', 'agent', '{}', 'now', 'now')",
                    params![schedule_id.to_string()],
                )
            })
            .await
            .unwrap();
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            schedule_id: Some(schedule_id),
            task_id: Some("weekly".into()),
            agent_id: Some("keeper".into()),
            turn_id: None,
        };
        let scopes = [AnswerScope::Schedule, AnswerScope::Task, AnswerScope::Agent];
        for scope in scopes {
            let answer = RememberedAnswer::given(read_of("/srv/a"), scope, &place).unwrap();
            let kept = storage.remember_answer(answer.clone(), None).await.unwrap();
            assert_eq!(kept.answer, answer);
        }
        assert_eq!(
            storage
                .remembered_answers(place.clone())
                .await
                .unwrap()
                .iter()
                .map(|kept| kept.answer.remembered_for.scope())
                .collect::<Vec<_>>(),
            scopes
        );
        let elsewhere = QuestionPlace {
            session_id: Uuid::new_v4(),
            ..Default::default()
        };
        assert!(
            storage
                .remembered_answers(elsewhere)
                .await
                .unwrap()
                .is_empty()
        );
        // The schedule's go with it.
        storage
            .with_conn(|conn| conn.execute("DELETE FROM schedules", []))
            .await
            .unwrap();
        assert_eq!(
            storage
                .remembered_answers(place.clone())
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_workers_one_off_answer_is_not_a_siblings_to_use() {
        use swage_protocol::client::question::{QuestionOwner, QuestionPlace};

        let storage = SqliteStorage::in_memory().unwrap();
        let (topic, conversation) = make_session(&storage, "workers").await;
        let run = crate::fixtures::new_workflow_run(topic);
        let run_id = crate::store::WorkflowStore::create_workflow_run(&storage, run)
            .await
            .unwrap()
            .id;
        let worker = async || {
            storage
                .create_session(NewSession {
                    origin: crate::model::SessionOrigin::WorkflowWorker { run_id },
                    ..crate::fixtures::new_session(topic)
                })
                .await
                .unwrap()
                .id
        };
        let asking = worker().await;
        let sibling = worker().await;
        let request = NewApprovalRequest {
            owner: QuestionOwner::Session(conversation),
            place: Some(QuestionPlace {
                session_id: asking,
                topic_id: Some(topic),
                schedule_id: None,
                task_id: None,
                agent_id: None,
                turn_id: Some(Uuid::new_v4()),
            }),
            ..tool_request(Uuid::nil())
        };
        let call = (
            request.tool_name.clone().unwrap(),
            request.tool_arguments.clone().unwrap(),
        );
        let subject = request.subject.clone();
        let asked = storage.create_approval(request).await.unwrap();
        storage
            .decide_session_question(conversation, asked.id, allow(AnswerScope::Once, vec![]))
            .await
            .unwrap();
        let take = |session| {
            storage.use_answer(
                vec![session, conversation],
                None,
                None,
                subject.clone(),
                Some(call.clone()),
                vec![],
            )
        };
        assert!(take(sibling).await.unwrap().is_none());
        assert_eq!(take(asking).await.unwrap().unwrap().id, asked.id);
        assert!(take(asking).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_left_waiting_is_answered_later_and_allows_its_own_call_once() {
        use crate::model::{SessionQuestionDecision, SessionQuestionResult};
        use swage_protocol::client::question::QuestionOwner;

        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let request = tool_request(turn_id);
        let (subject, tool, arguments) = (
            request.subject.clone(),
            request.tool_name.clone().unwrap(),
            request.tool_arguments.clone().unwrap(),
        );
        let asked = storage.create_approval(request).await.unwrap();
        let session_id = asked.session_id.unwrap();

        let left = storage
            .leave_question_waiting(asked.id, session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(left.owner, QuestionOwner::Session(session_id));
        // The turn it came from is stopped without it.
        assert_eq!(
            storage
                .record_turn_questions_stopped(turn_id, "stopped")
                .await
                .unwrap(),
            0
        );
        let use_with = |arguments: serde_json::Value| {
            storage.use_answer(
                vec![session_id],
                None,
                None,
                subject.clone(),
                Some((tool.clone(), arguments)),
                Vec::new(),
            )
        };
        assert_eq!(use_with(arguments.clone()).await.unwrap().map(|_| ()), None);

        assert_eq!(
            storage
                .decide_session_question(
                    session_id,
                    asked.id,
                    SessionQuestionDecision::Allow {
                        alternative: None,
                        scope: AnswerScope::Once,
                        remember: Vec::new(),
                        reason: None
                    }
                )
                .await
                .unwrap(),
            SessionQuestionResult::InTime(())
        );
        // Another call of the same tool is not the one that was shown.
        let other = serde_json::json!({"cmd": "rm -rf /tmp/other"});
        assert!(use_with(other).await.unwrap().is_none());
        assert_eq!(
            use_with(arguments.clone()).await.unwrap().unwrap().id,
            asked.id
        );
        assert!(use_with(arguments).await.unwrap().is_none());
    }

    async fn allowed_for_one_command(item: ResourceItem) {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let subject = QuestionSubject::for_resource(&Resource::here(item));
        let arguments = serde_json::json!({"command": "date"});
        let asked = storage
            .create_approval(NewApprovalRequest {
                subject: subject.clone(),
                tool_arguments: Some(arguments.clone()),
                ..tool_request(turn_id)
            })
            .await
            .unwrap();
        let session = asked.session_id.unwrap();
        storage
            .leave_question_waiting(asked.id, session)
            .await
            .unwrap()
            .unwrap();
        storage
            .decide_session_question(session, asked.id, allow(AnswerScope::Once, Vec::new()))
            .await
            .unwrap();

        let use_for = |arguments| {
            storage.use_answer(
                vec![session],
                None,
                None,
                subject.clone(),
                Some(("shell".into(), arguments)),
                Vec::new(),
            )
        };
        assert!(
            use_for(serde_json::json!({"command": "uptime"}))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            use_for(arguments.clone()).await.unwrap().unwrap().id,
            asked.id
        );
        assert!(use_for(arguments).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_yes_to_leave_the_sandbox_only_allows_the_command_shown() {
        allowed_for_one_command(ResourceItem::Unconfined).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_yes_to_a_login_only_allows_the_command_shown() {
        allowed_for_one_command(ResourceItem::Login {
            id: Some(Uuid::new_v4()),
            name: "mail".into(),
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_question_can_be_allowed_after_all() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let mut request = tool_request(turn_id);
        request.subject = read_of("/srv/a");
        let asked = storage.create_approval(request).await.unwrap();
        let session_id = asked.session_id.unwrap();
        let allow =
            || storage.allow_after_all(asked.id, session_id, AnswerScope::Once, None, Vec::new());
        assert!(!allow().await.unwrap(), "it still waits for its answer");

        storage
            .update_approval_state(asked.id, ApprovalState::Rejected, Some("not now"))
            .await
            .unwrap();
        assert!(allow().await.unwrap());
        // A late yes for a folder raised by a call only allows that call,
        // never other work in the conversation.
        let other = Some((
            "shell".into(),
            serde_json::json!({"cmd": "rm -rf /tmp/other"}),
        ));
        assert!(
            storage
                .use_answer(
                    vec![session_id],
                    None,
                    None,
                    read_of("/srv/a/in"),
                    other,
                    Vec::new(),
                )
                .await
                .unwrap()
                .is_none()
        );
        let original = asked.tool_name.clone().zip(asked.tool_arguments.clone());
        let used = storage
            .use_answer(
                vec![session_id],
                None,
                None,
                read_of("/srv/a/in"),
                original,
                Vec::new(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!((used.id, used.decision_reason), (asked.id, None));
        assert!(!allow().await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_kept_for_the_agent_leaves_no_single_use_behind_it() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let asked = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        let session_id = asked.session_id.unwrap();
        storage
            .update_approval_state(asked.id, ApprovalState::Rejected, None)
            .await
            .unwrap();
        let place = QuestionPlace {
            session_id,
            agent_id: Some("test-agent".into()),
            ..Default::default()
        };
        let remember = RememberedAnswer::given(asked.subject, AnswerScope::Agent, &place)
            .into_iter()
            .collect();
        assert!(
            storage
                .allow_after_all(asked.id, session_id, AnswerScope::Agent, None, remember)
                .await
                .unwrap()
        );
        assert!(
            storage
                .get_approval(asked.id)
                .await
                .unwrap()
                .unwrap()
                .used_at
                .is_some()
        );
        assert_eq!(
            storage
                .remembered_answers(place.clone())
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forgetting_an_answer_leaves_no_single_use_of_it() {
        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let asked = storage
            .create_approval(tool_request(turn_id))
            .await
            .unwrap();
        let session_id = asked.session_id.unwrap();
        storage
            .update_approval_state(asked.id, ApprovalState::Rejected, None)
            .await
            .unwrap();
        let place = QuestionPlace {
            session_id,
            ..Default::default()
        };
        let remember = RememberedAnswer::given(asked.subject.clone(), AnswerScope::Session, &place)
            .into_iter()
            .collect();
        assert!(
            storage
                .allow_after_all(asked.id, session_id, AnswerScope::Session, None, remember)
                .await
                .unwrap()
        );
        let [kept] = storage
            .remembered_answers(place)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        storage
            .forget_answer(kept.id, "test", None)
            .await
            .unwrap()
            .expect("the answer was there to forget");
        let call = asked.tool_name.zip(asked.tool_arguments);
        assert!(
            storage
                .use_answer(
                    vec![session_id],
                    None,
                    None,
                    asked.subject,
                    call,
                    Vec::new()
                )
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A question of the session's own about `subject`.
    fn left_in(session_id: Uuid, subject: QuestionSubject) -> NewApprovalRequest {
        NewApprovalRequest {
            owner: swage_protocol::client::question::QuestionOwner::Session(session_id),
            subject,
            ..tool_request(Uuid::nil())
        }
    }

    fn allow(
        scope: AnswerScope,
        remember: Vec<RememberedAnswer>,
    ) -> crate::model::SessionQuestionDecision {
        crate::model::SessionQuestionDecision::Allow {
            alternative: None,
            scope,
            remember,
            reason: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_settled_question_is_due_until_its_answer_has_been_followed() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "due").await;
        let due = async || {
            let due = storage.questions_to_follow_up().await.unwrap();
            due.into_iter().map(|one| one.id).collect::<Vec<_>>()
        };
        let mut ids = Vec::new();
        for (path, ends) in [("/srv/a", Some(0)), ("/srv/b", None), ("/srv/c", None)] {
            let mut question = left_in(session_id, read_of(path));
            question.timeout_at = ends.map(|after| Utc::now() + chrono::Duration::seconds(after));
            ids.push(storage.create_approval(question).await.unwrap().id);
        }
        assert!(due().await.is_empty(), "they are all open");
        storage
            .refresh_session_question(session_id, ids[0])
            .await
            .unwrap();
        storage
            .decide_session_question(session_id, ids[1], allow(AnswerScope::Once, vec![]))
            .await
            .unwrap();
        assert_eq!(due().await, ids[..2]);
        assert!(
            storage
                .withdraw_session_question(session_id, ids[2], "changed")
                .await
                .unwrap()
        );
        assert_eq!(due().await, ids[..2], "nothing follows a withdrawn one");
        assert!(
            storage
                .followed_up(ids[0], ApprovalState::Expired)
                .await
                .unwrap()
        );
        assert_eq!(due().await, ids[1..2]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn acknowledging_a_refusal_leaves_a_later_approval_due() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session) = make_session(&storage, "reconsidered").await;
        let id = storage
            .create_approval(left_in(session, read_of("/srv/a")))
            .await
            .unwrap()
            .id;
        storage
            .decide_session_question(
                session,
                id,
                crate::model::SessionQuestionDecision::Reject { reason: None },
            )
            .await
            .unwrap();
        let [refusal] = storage
            .questions_to_follow_up()
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert!(
            storage
                .allow_after_all(id, session, AnswerScope::Once, None, Vec::new())
                .await
                .unwrap()
        );
        assert!(
            !storage
                .followed_up(refusal.id, refusal.state)
                .await
                .unwrap()
        );
        let due = storage.questions_to_follow_up().await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].state, ApprovalState::Approved);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_is_replaced_only_while_it_is_open() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "replaced").await;
        let first = storage
            .create_approval(left_in(session_id, read_of("/srv/a")))
            .await
            .unwrap();
        let replace = async |ids: &[Uuid]| {
            storage
                .replace_session_questions(
                    ids.iter().map(|id| (session_id, *id)).collect(),
                    "asked again",
                    left_in(session_id, read_of("/srv/b")),
                )
                .await
                .unwrap()
        };
        let second = replace(&[first.id]).await.unwrap();
        assert!(replace(&[second.id, first.id]).await.is_none());
        let open = storage.list_all_pending().await.unwrap();
        assert_eq!(
            open.iter().map(|one| one.id).collect::<Vec<_>>(),
            [second.id]
        );
        let first = storage.get_approval(first.id).await.unwrap().unwrap();
        assert_eq!(first.state, ApprovalState::Expired);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_given_back_is_used_again_and_the_trail_says_by_what() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "given-back").await;
        let asked = storage
            .create_approval(left_in(session_id, read_of("/srv/a")))
            .await
            .unwrap();
        storage
            .decide_session_question(session_id, asked.id, allow(AnswerScope::Once, vec![]))
            .await
            .unwrap();
        let original = asked.tool_name.clone().zip(asked.tool_arguments.clone());
        let turn_id = Uuid::new_v4();
        let take = async || {
            storage
                .use_answer(
                    vec![session_id],
                    Some(turn_id),
                    None,
                    read_of("/srv/a"),
                    original.clone(),
                    Vec::new(),
                )
                .await
                .unwrap()
                .is_some()
        };
        assert!(take().await);
        assert!(!take().await);
        storage.give_back_answers(vec![asked.id]).await.unwrap();
        assert!(take().await);
        let used: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_id == asked.id.to_string())
            .filter(|event| event.event_kind.starts_with("answer_"))
            .collect();
        assert_eq!(used.len(), 3);
        assert!(
            used.iter()
                .any(|event| event.metadata["turn_id"] == turn_id.to_string())
        );
    }

    /// Work can hold a yes while it waits on another question, and give it
    /// back when that is refused. What the person did meanwhile stands.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_that_ended_while_work_held_it_is_not_given_back() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "ended").await;
        for (path, scope) in [
            ("/srv/listed", AnswerScope::Once),
            ("/srv/forgotten", AnswerScope::Session),
        ] {
            let asked = storage
                .create_approval(left_in(session_id, read_of(path)))
                .await
                .unwrap();
            let remember = (scope == AnswerScope::Session).then(|| RememberedAnswer {
                subject: read_of(path),
                remembered_for: RememberedFor::Session { session_id },
                leaves_out: Vec::new(),
            });
            storage
                .decide_session_question(
                    session_id,
                    asked.id,
                    allow(scope, remember.into_iter().collect()),
                )
                .await
                .unwrap();
            let call = asked.tool_name.clone().zip(asked.tool_arguments.clone());
            let take = async || {
                let sessions = vec![session_id];
                storage
                    .use_answer(
                        sessions,
                        None,
                        None,
                        read_of(path),
                        call.clone(),
                        Vec::new(),
                    )
                    .await
                    .unwrap()
            };
            assert!(take().await.is_some(), "{path}");
            if scope == AnswerScope::Session {
                for kept in storage.every_remembered_answer().await.unwrap() {
                    storage.forget_answer(kept.id, "test", None).await.unwrap();
                }
            } else {
                storage.end_answers(vec![asked.id]).await.unwrap();
            }
            storage.give_back_answers(vec![asked.id]).await.unwrap();
            assert!(take().await.is_none(), "{path}");
        }
    }

    /// The same answer given to two questions is kept once, and forgotten for
    /// both.
    #[tokio::test(flavor = "multi_thread")]
    async fn forgetting_an_answer_leaves_no_use_of_another_question_it_was_given_to() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "twice").await;
        let place = QuestionPlace {
            session_id,
            ..Default::default()
        };
        for scope in [
            AnswerScope::Session,
            AnswerScope::Session,
            AnswerScope::Once,
        ] {
            let asked = storage
                .create_approval(left_in(session_id, read_of("/srv/a")))
                .await
                .unwrap();
            let remember = RememberedAnswer::given(read_of("/srv/a"), scope, &place)
                .into_iter()
                .collect();
            storage
                .decide_session_question(session_id, asked.id, allow(scope, remember))
                .await
                .unwrap();
        }
        let [kept] = storage
            .remembered_answers(place)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        storage.forget_answer(kept.id, "test", None).await.unwrap();
        let original = Some((
            "shell".into(),
            serde_json::json!({"cmd": "rm -rf /tmp/test"}),
        ));
        let take = async || {
            storage
                .use_answer(
                    vec![session_id],
                    None,
                    None,
                    read_of("/srv/a"),
                    original.clone(),
                    Vec::new(),
                )
                .await
                .unwrap()
                .is_some()
        };
        assert!(take().await, "the one given for one time stands");
        assert!(!take().await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_answer_goes_with_its_session() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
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

        assert!(
            storage
                .remembered_answers(place.clone())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_forgotten_answer_no_longer_applies_and_the_forgetting_is_recorded() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
        };
        let stored = storage
            .remember_answer(
                RememberedAnswer::given(read_of("/srv/data"), AnswerScope::Everywhere, &place)
                    .unwrap(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            storage
                .forget_answer(stored.id, "operator_http", None)
                .await
                .unwrap(),
            Some(stored.answer)
        );
        assert_eq!(
            storage
                .forget_answer(stored.id, "operator_http", None)
                .await
                .unwrap(),
            None
        );

        assert!(
            storage
                .remembered_answers(place.clone())
                .await
                .unwrap()
                .is_empty()
        );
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
            .create_approval(NewApprovalRequest {
                context: Some(serde_json::json!({"hook_reason": "touches /tmp"})),
                ..tool_request(turn_id)
            })
            .await
            .unwrap();

        let events = storage.list_audit_events().await.unwrap();
        let asked = events
            .iter()
            .find(|event| event.event_kind == "question_asked")
            .expect("an audit event for the waiting question");
        assert_eq!(asked.entity_id, approval.id.to_string());
        let session_id = approval.session_id.expect("question's session");
        let session = storage.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(asked.session_id, Some(session_id));
        assert_eq!(asked.metadata["topic_id"], session.topic_id.to_string());
        assert_eq!(asked.metadata["kind"], "tool_call");
        assert_eq!(asked.metadata["subject"]["tool"], "shell");
        assert_eq!(
            asked.metadata["offered"],
            serde_json::json!(["once", "session"])
        );
        assert_eq!(asked.metadata["tool_arguments"]["cmd"], "rm -rf /tmp/test");
        assert_eq!(asked.metadata["prompt"], "Approve shell command?");
        assert_eq!(asked.metadata["context"]["hook_reason"], "touches /tmp");
        assert!(asked.metadata["timeout_at"].is_string());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn granting_and_forgetting_report_the_same_scope() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "research").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
        };
        for scope in [
            AnswerScope::Session,
            AnswerScope::Topic,
            AnswerScope::Everywhere,
        ] {
            let answer = RememberedAnswer::given(read_of("/srv/notes"), scope, &place).unwrap();
            let expected = serde_json::to_value(&answer.remembered_for).unwrap();
            let stored = storage.remember_answer(answer, None).await.unwrap();
            assert_eq!(
                storage
                    .forget_answer(stored.id, "operator_http", None)
                    .await
                    .unwrap(),
                Some(stored.answer)
            );

            let events = storage.list_audit_events().await.unwrap();
            for kind in ["answer_remembered", "answer_forgotten"] {
                let event = events
                    .iter()
                    .find(|event| {
                        event.event_kind == kind && event.entity_id == stored.id.to_string()
                    })
                    .unwrap_or_else(|| panic!("missing {kind} for {scope:?}"));
                assert_eq!(event.metadata["remembered_for"], expected, "{kind}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remembering_an_answer_is_in_the_audit_trail() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (topic_id, session_id) = make_session(&storage, "p").await;
        let place = QuestionPlace {
            session_id,
            topic_id: Some(topic_id),
            ..Default::default()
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

    #[tokio::test(flavor = "multi_thread")]
    async fn two_calls_differing_only_in_stored_secret_do_not_share_a_late_yes() {
        use crate::store::SecretStore;

        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "secret-digest").await;
        storage
            .registered_secret_values()
            .replace(vec!["secret-alpha".into(), "secret-beta".into()]);
        let subject = QuestionSubject::ToolCall {
            tool: "shell".into(),
            action: None,
        };
        let asked = storage
            .create_approval(NewApprovalRequest {
                owner: swage_protocol::client::question::QuestionOwner::Session(session_id),
                subject: subject.clone(),
                tool_name: Some("shell".into()),
                tool_arguments: Some(serde_json::json!({"command": "curl -H secret-alpha"})),
                ..tool_request(Uuid::nil())
            })
            .await
            .unwrap();
        storage
            .decide_session_question(session_id, asked.id, allow(AnswerScope::Once, Vec::new()))
            .await
            .unwrap();

        // Both calls mask to identical `[REDACTED]` arguments, yet the call
        // holding a different secret must not match the late yes.
        let other = Some((
            "shell".into(),
            serde_json::json!({"command": "curl -H secret-beta"}),
        ));
        assert!(
            storage
                .use_answer(
                    vec![session_id],
                    None,
                    None,
                    subject.clone(),
                    other,
                    Vec::new(),
                )
                .await
                .unwrap()
                .is_none()
        );
        let same = Some((
            "shell".into(),
            serde_json::json!({"command": "curl -H secret-alpha"}),
        ));
        assert_eq!(
            storage
                .use_answer(vec![session_id], None, None, subject, same, Vec::new())
                .await
                .unwrap()
                .unwrap()
                .id,
            asked.id
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_yes_for_a_schedule_is_never_used_by_a_person_turn() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "sched-iso").await;
        let schedule_id = Uuid::new_v4();
        let call = Some((
            "shell".into(),
            serde_json::json!({"cmd": "rm -rf /tmp/test"}),
        ));
        let mut req = left_in(session_id, read_of("/srv/sched"));
        req.place = Some(QuestionPlace {
            session_id,
            schedule_id: Some(schedule_id),
            ..Default::default()
        });
        let asked = storage.create_approval(req).await.unwrap();
        storage
            .decide_session_question(session_id, asked.id, allow(AnswerScope::Once, Vec::new()))
            .await
            .unwrap();

        // A person's own turn (schedule_id = None) cannot take the schedule's yes.
        assert!(
            storage
                .use_answer(
                    vec![session_id],
                    None,
                    None,
                    read_of("/srv/sched"),
                    call.clone(),
                    Vec::new(),
                )
                .await
                .unwrap()
                .is_none()
        );
        // A run of the same schedule can take it once.
        assert_eq!(
            storage
                .use_answer(
                    vec![session_id],
                    None,
                    Some(schedule_id),
                    read_of("/srv/sched"),
                    call,
                    Vec::new(),
                )
                .await
                .unwrap()
                .unwrap()
                .id,
            asked.id
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forgetting_a_renamed_login_spends_unused_late_yes_for_it() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "renamed-login").await;
        let login_id = Uuid::new_v4();
        let old_subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Login {
            id: Some(login_id),
            name: "old-bank".into(),
        }));
        let new_subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Login {
            id: Some(login_id),
            name: "new-bank".into(),
        }));
        let place = QuestionPlace {
            session_id,
            ..Default::default()
        };
        let asked = storage
            .create_approval(left_in(session_id, old_subject.clone()))
            .await
            .unwrap();
        let remember = RememberedAnswer::given(new_subject, AnswerScope::Session, &place)
            .into_iter()
            .collect();
        storage
            .decide_session_question(session_id, asked.id, allow(AnswerScope::Session, remember))
            .await
            .unwrap();
        let [kept] = storage
            .remembered_answers(place)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        storage.forget_answer(kept.id, "test", None).await.unwrap();

        let call = asked.tool_name.zip(asked.tool_arguments);
        assert!(
            storage
                .use_answer(vec![session_id], None, None, old_subject, call, Vec::new())
                .await
                .unwrap()
                .is_none(),
            "forgetting the renamed login must spend the unused yes for the same login id"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chat_codes_are_monotonic_and_deliveries_record_timestamps() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (_, session_id) = make_session(&storage, "chat-codes").await;
        let first = storage
            .create_approval(left_in(session_id, read_of("/srv/1")))
            .await
            .unwrap();
        let second = storage
            .create_approval(left_in(session_id, read_of("/srv/2")))
            .await
            .unwrap();
        let c1 = storage.chat_code_of(first.id).await.unwrap().unwrap();
        let c2 = storage.chat_code_of(second.id).await.unwrap().unwrap();
        assert_eq!(c2, c1 + 1);

        let now = Utc::now();
        storage
            .record_chat_delivery(first.id, "dev_dm", "local", "chat-1", now)
            .await
            .unwrap();
        let delivered = storage
            .chat_deliveries_for("dev_dm", "local", "chat-1")
            .await
            .unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0.id, first.id);
        assert_eq!(delivered[0].1, Some(c1));
        assert!(
            storage
                .chat_deliveries_for("dev_dm", "local", "chat-other")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settling_a_question_updates_original_tool_call_status() {
        use crate::model::NewToolCall;
        use crate::store::{ThreadStore, ToolCallStore, TurnStore};

        let storage = SqliteStorage::in_memory().unwrap();
        let turn_id = make_turn(&storage).await;
        let thread_id = storage.get_turn(turn_id).await.unwrap().unwrap().thread_id;
        let thread = ThreadStore::get(&storage, thread_id)
            .await
            .unwrap()
            .unwrap();
        let conv_id = thread.session_id;

        let tc = storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id,
                agent_id: "assistant".into(),
                call_id: "call-sync-1".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"id"}"#.into(),
                result: None,
                model_result: None,
                status: Some("waiting".into()),
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();

        let mut req = left_in(conv_id, read_of("/srv/sync"));
        req.place = Some(QuestionPlace {
            session_id: conv_id,
            turn_id: Some(turn_id),
            ..Default::default()
        });
        req.context = crate::model::with_tool_call_id(None, Some("call-sync-1"));
        let asked = storage.create_approval(req).await.unwrap();

        storage
            .decide_session_question(
                conv_id,
                asked.id,
                crate::model::SessionQuestionDecision::Reject { reason: None },
            )
            .await
            .unwrap();
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(
            calls
                .iter()
                .find(|c| c.id == tc.id)
                .unwrap()
                .status
                .as_deref(),
            Some("rejected")
        );

        assert!(
            storage
                .allow_after_all(asked.id, conv_id, AnswerScope::Once, None, Vec::new())
                .await
                .unwrap()
        );
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(
            calls
                .iter()
                .find(|c| c.id == tc.id)
                .unwrap()
                .status
                .as_deref(),
            Some("approved")
        );
    }
}
