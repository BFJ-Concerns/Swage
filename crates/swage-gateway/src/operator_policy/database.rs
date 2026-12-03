//! Persistent authority for session presets, their confirmations and the
//! answers a person has chosen to retain.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::question::{
    AnswerScope, QuestionOwner, QuestionPlace, QuestionSubject, RememberedAnswer,
};
use swage_storage::model::{
    ApprovalRequest, ApprovalState, NewApprovalRequest, Session, SessionQuestionResult,
    StoredRememberedAnswer,
};
use uuid::Uuid;

use super::OperatorPolicyStore;

mod directories;
mod issued_questions;
mod workflow;
#[cfg(target_os = "linux")]
mod worktrees;

pub(crate) use issued_questions::IssuedQuestions;

pub(crate) use directories::{ChangeWorkspaceGrant, NewWorkspaceGrant};

pub(crate) struct AuthorityDatabase {
    connection: Mutex<Connection>,
}

impl AuthorityDatabase {
    pub(crate) fn open(store: &OperatorPolicyStore) -> io::Result<Self> {
        let path = store.authority_database();
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let owner = store.directory.metadata()?.uid();
        check_private_file(&path, owner)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = path.with_file_name(format!("authority.sqlite3{suffix}"));
            match check_private_file(&sidecar, owner) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let connection = sqlite(Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        ))?;
        sqlite(connection.busy_timeout(std::time::Duration::from_secs(5)))?;
        sqlite(connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA temp_store=MEMORY;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS session_authority (
                 session TEXT PRIMARY KEY,
                 topic TEXT NOT NULL,
                 agent TEXT NOT NULL,
                 preset TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS preset_confirmations (
                 id TEXT PRIMARY KEY,
                 session TEXT NOT NULL REFERENCES session_authority(session),
                 open INTEGER NOT NULL CHECK (open IN (0, 1)),
                 place TEXT NOT NULL,
                 record TEXT NOT NULL
             ) STRICT;
             CREATE UNIQUE INDEX IF NOT EXISTS one_preset_confirmation
                 ON preset_confirmations(session) WHERE open = 1;
             CREATE TABLE IF NOT EXISTS retained_answers (
                 id TEXT PRIMARY KEY,
                 answer TEXT UNIQUE NOT NULL,
                 approval TEXT,
                 created TEXT NOT NULL
             ) STRICT;",
        ))?;
        sqlite(connection.execute_batch(directories::WORKSPACE_SCHEMA))?;
        sqlite(connection.execute_batch(issued_questions::SCHEMA))?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn connection(&self) -> io::Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| io::Error::other("authority database lock poisoned"))
    }

    pub(crate) fn preset(&self, session: &Session) -> io::Result<Option<PermissionPreset>> {
        bound_preset(&*self.connection()?, session)
    }

    pub(crate) fn initialise(
        &self,
        session: &Session,
        default: PermissionPreset,
    ) -> io::Result<PermissionPreset> {
        self.initialise_placed(session, default, None)
    }

    pub(crate) fn initialise_placed(
        &self,
        session: &Session,
        default: PermissionPreset,
        placement: Option<&crate::turn::ResolvedWorkerDirectory>,
    ) -> io::Result<PermissionPreset> {
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        sqlite(transaction.execute(
            "INSERT INTO session_authority(session, topic, agent, preset)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(session) DO NOTHING",
            params![
                session.id.to_string(),
                session.topic_id.to_string(),
                session.agent_id,
                encode(&default)?
            ],
        ))?;
        let preset = bound_preset(&transaction, session)?.ok_or_else(unbound)?;
        directories::initialise_directory(&transaction, session, placement)?;
        sqlite(transaction.commit())?;
        Ok(preset)
    }

    pub(crate) fn switch(&self, session: &Session, next: PermissionPreset) -> io::Result<()> {
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        bound_preset(&transaction, session)?.ok_or_else(unbound)?;
        if let Some(mut question) = open_confirmation(&transaction, session.id)? {
            close(
                &mut question,
                ApprovalState::Expired,
                Some("the person switched the session to another preset".into()),
            );
            write_confirmation(&transaction, &question)?;
        }
        write_preset(&transaction, session.id, next)?;
        sqlite(transaction.commit())
    }

    pub(crate) fn confirmation(&self, id: Uuid) -> io::Result<Option<ApprovalRequest>> {
        let connection = self.connection()?;
        confirmation_by_id(&connection, id)
    }

    pub(crate) fn pending_questions(
        &self,
        session: Option<Uuid>,
    ) -> io::Result<Vec<ApprovalRequest>> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare(
            "SELECT record FROM preset_confirmations WHERE open = 1 AND (?1 IS NULL OR session = ?1)",
        ))?;
        let rows = sqlite(
            statement.query_map([session.map(|id| id.to_string())], |row| {
                row.get::<_, String>(0)
            }),
        )?;
        rows.map(|row| decode(&sqlite(row)?)).collect()
    }

    pub(crate) fn refresh(&self, session: Uuid, id: Uuid) -> io::Result<SessionQuestionResult<()>> {
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let Some(mut question) = confirmation_by_id(&transaction, id)?.filter(|question| {
            question.owner == QuestionOwner::Session(session)
                && question.state == ApprovalState::Pending
        }) else {
            return Ok(SessionQuestionResult::Closed);
        };
        let result = if expire_if_due(&transaction, &mut question)? {
            SessionQuestionResult::ExpiredNow
        } else {
            SessionQuestionResult::InTime(())
        };
        sqlite(transaction.commit())?;
        Ok(result)
    }

    pub(crate) fn create_confirmation(
        &self,
        session: &Session,
        place: QuestionPlace,
        request: NewApprovalRequest,
    ) -> io::Result<ApprovalRequest> {
        if request.owner != QuestionOwner::Session(session.id)
            || request.subject != QuestionSubject::Unrestricted
            || request.agent_id != session.agent_id
            || place.session_id != session.id
            || place
                .topic_id
                .is_some_and(|topic| topic != session.topic_id)
            || request.offered != request.subject.offered_scopes(&place)
        {
            return Err(unbound());
        }
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        bound_preset(&transaction, session)?.ok_or_else(unbound)?;
        if let Some(mut existing) = open_confirmation(&transaction, session.id)?
            && !expire_if_due(&transaction, &mut existing)?
        {
            return Ok(existing);
        }
        let question = issued_request(session.id, request);
        sqlite(transaction.execute(
            "INSERT INTO preset_confirmations(id, session, open, place, record)
             VALUES (?1, ?2, 1, ?3, ?4)",
            params![
                question.id.to_string(),
                session.id.to_string(),
                encode(&place)?,
                encode(&question)?
            ],
        ))?;
        sqlite(transaction.commit())?;
        Ok(question)
    }

    /// The persisted question is authoritative for its owner, subject and
    /// offered scopes. The answer and the preset change commit together.
    pub(crate) fn decide_confirmation(
        &self,
        session: &Session,
        id: Uuid,
        allowed: Option<AnswerScope>,
        reason: Option<String>,
    ) -> io::Result<SessionQuestionResult<()>> {
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        bound_preset(&transaction, session)?.ok_or_else(unbound)?;
        let Some(mut question) = confirmation_by_id(&transaction, id)?.filter(|question| {
            question.owner == QuestionOwner::Session(session.id)
                && question.state == ApprovalState::Pending
        }) else {
            return Ok(SessionQuestionResult::Closed);
        };
        if expire_if_due(&transaction, &mut question)? {
            sqlite(transaction.commit())?;
            return Ok(SessionQuestionResult::ExpiredNow);
        }
        if let Some(scope) = allowed {
            if !question.offered.contains(&scope) {
                return Err(unbound());
            }
            if !scope.is_once() {
                let place: String = sqlite(transaction.query_row(
                    "SELECT place FROM preset_confirmations WHERE id = ?1",
                    [id.to_string()],
                    |row| row.get(0),
                ))?;
                let answer =
                    RememberedAnswer::given(question.subject.clone(), scope, &decode(&place)?)
                        .ok_or_else(unbound)?;
                write_answer(&transaction, &answer, Some(id))?;
            }
            write_preset(&transaction, session.id, PermissionPreset::Unrestricted)?;
            close(&mut question, ApprovalState::Approved, reason);
        } else {
            close(&mut question, ApprovalState::Rejected, reason);
        }
        write_confirmation(&transaction, &question)?;
        sqlite(transaction.commit())?;
        Ok(SessionQuestionResult::InTime(()))
    }

    pub(crate) fn answers(&self) -> io::Result<Vec<StoredRememberedAnswer>> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare(
            "SELECT id, answer, approval, created FROM retained_answers ORDER BY created, id",
        ))?;
        let rows = sqlite(statement.query_map([], answer_row))?;
        rows.map(|row| {
            let (id, answer, approval, created) = sqlite(row)?;
            parse_answer(id, answer, approval, created)
        })
        .collect()
    }

    pub(crate) fn forget(&self, id: Uuid) -> io::Result<Option<RememberedAnswer>> {
        let connection = self.connection()?;
        let answer = sqlite(
            connection
                .query_row(
                    "DELETE FROM retained_answers WHERE id = ?1 RETURNING answer",
                    [id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional(),
        )?;
        answer.map(|answer| decode(&answer)).transpose()
    }
}

fn issued_request(session: Uuid, request: NewApprovalRequest) -> ApprovalRequest {
    ApprovalRequest {
        id: Uuid::new_v4(),
        owner: request.owner,
        session_id: Some(session),
        agent_id: request.agent_id,
        subject: request.subject,
        offered: request.offered,
        tool_name: request.tool_name,
        tool_arguments: request.tool_arguments,
        hook_name: request.hook_name,
        prompt: request.prompt,
        context: request.context,
        state: ApprovalState::Pending,
        timeout_at: request.timeout_at,
        timeout_policy: request.timeout_policy,
        decision_reason: None,
        created_at: Utc::now(),
        decided_at: None,
    }
}

fn bound_preset(
    connection: &Connection,
    session: &Session,
) -> io::Result<Option<PermissionPreset>> {
    let row = sqlite(
        connection
            .query_row(
                "SELECT topic, agent, preset FROM session_authority WHERE session = ?1",
                [session.id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional(),
    )?;
    row.map(|(topic, agent, preset)| {
        if topic != session.topic_id.to_string() || agent != session.agent_id {
            return Err(unbound());
        }
        decode(&preset)
    })
    .transpose()
}

fn open_confirmation(
    connection: &Connection,
    session: Uuid,
) -> io::Result<Option<ApprovalRequest>> {
    let record = sqlite(
        connection
            .query_row(
                "SELECT record FROM preset_confirmations WHERE session = ?1 AND open = 1",
                [session.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional(),
    )?;
    record.map(|record| decode(&record)).transpose()
}

fn confirmation_by_id(connection: &Connection, id: Uuid) -> io::Result<Option<ApprovalRequest>> {
    let record = sqlite(
        connection
            .query_row(
                "SELECT record FROM preset_confirmations WHERE id = ?1",
                [id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional(),
    )?;
    record.map(|record| decode(&record)).transpose()
}

fn write_preset(
    connection: &Connection,
    session: Uuid,
    preset: PermissionPreset,
) -> io::Result<()> {
    sqlite(connection.execute(
        "UPDATE session_authority SET preset = ?2 WHERE session = ?1",
        params![session.to_string(), encode(&preset)?],
    ))?;
    Ok(())
}

fn write_confirmation(connection: &Connection, question: &ApprovalRequest) -> io::Result<()> {
    sqlite(connection.execute(
        "UPDATE preset_confirmations SET open = 0, record = ?2 WHERE id = ?1",
        params![question.id.to_string(), encode(question)?],
    ))?;
    Ok(())
}

fn expire_if_due(connection: &Connection, question: &mut ApprovalRequest) -> io::Result<bool> {
    if question
        .timeout_at
        .is_some_and(|deadline| deadline <= Utc::now())
    {
        close(
            question,
            ApprovalState::Expired,
            Some("question timed out".into()),
        );
        write_confirmation(connection, question)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn close(question: &mut ApprovalRequest, state: ApprovalState, reason: Option<String>) {
    question.state = state;
    question.decided_at = Some(Utc::now());
    question.decision_reason = reason;
}

fn write_answer(
    connection: &Connection,
    answer: &RememberedAnswer,
    approval: Option<Uuid>,
) -> io::Result<()> {
    sqlite(connection.execute(
        "INSERT INTO retained_answers(id, answer, approval, created) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(answer) DO NOTHING",
        params![
            Uuid::new_v4().to_string(),
            encode(answer)?,
            approval.map(|id| id.to_string()),
            Utc::now().to_rfc3339()
        ],
    ))?;
    Ok(())
}

type AnswerRow = (String, String, Option<String>, String);

fn answer_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AnswerRow> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn parse_answer(
    id: String,
    answer: String,
    approval: Option<String>,
    created: String,
) -> io::Result<StoredRememberedAnswer> {
    Ok(StoredRememberedAnswer {
        id: Uuid::parse_str(&id).map_err(io::Error::other)?,
        answer: decode(&answer)?,
        approval_id: approval
            .map(|id| Uuid::parse_str(&id))
            .transpose()
            .map_err(io::Error::other)?,
        created_at: chrono::DateTime::parse_from_rfc3339(&created)
            .map_err(io::Error::other)?
            .to_utc(),
    })
}

fn check_private_file(path: &Path, owner: u32) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !(metadata.is_file()
        && metadata.uid() == owner
        && metadata.nlink() == 1
        && metadata.mode() & 0o7777 == 0o600)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "authority database requires a private regular file",
        ));
    }
    Ok(())
}

fn encode(value: &impl serde::Serialize) -> io::Result<String> {
    serde_json::to_string(value).map_err(io::Error::other)
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> io::Result<T> {
    serde_json::from_str(value).map_err(io::Error::other)
}

fn sqlite<T>(result: rusqlite::Result<T>) -> io::Result<T> {
    result.map_err(io::Error::other)
}

fn unbound() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "session does not match the protected authority record",
    )
}
