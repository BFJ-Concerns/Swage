use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{NewWorkspaceAttachment, WorkspaceAttachment};
use crate::sqlite::SqliteStorage;
use crate::store::{
    WorkspaceAttachmentAudit, WorkspaceAttachmentChange, WorkspaceAttachmentChangeError,
    WorkspaceAttachmentEdit, WorkspaceAttachmentStore,
};

use super::audit::insert_audit_event;

fn parse_uuid(column: usize, value: String) -> rusqlite::Result<Uuid> {
    value.parse::<Uuid>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_dt(column: usize, value: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&value)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn parse_permissions(value: String) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceAttachment> {
    let id: String = row.get(0)?;
    let topic_id: String = row.get(1)?;
    let permissions_json: String = row.get(4)?;
    let created_at: String = row.get(9)?;
    let updated_at: String = row.get(10)?;

    Ok(WorkspaceAttachment {
        id: parse_uuid(0, id)?,
        topic_id: parse_uuid(1, topic_id)?,
        label: row.get(2)?,
        path: row.get(3)?,
        canonical_path: row.get(6)?,
        is_missing: row.get::<_, i64>(7)? != 0,
        is_default: row.get::<_, i64>(8)? != 0,
        permissions: parse_permissions(permissions_json)?,
        is_trusted: row.get::<_, i64>(5)? != 0,
        created_at: parse_dt(9, created_at)?,
        updated_at: parse_dt(10, updated_at)?,
    })
}

#[async_trait]
impl WorkspaceAttachmentStore for SqliteStorage {
    async fn change_workspace_attachment(
        &self,
        change: WorkspaceAttachmentChange,
        audit: WorkspaceAttachmentAudit,
    ) -> Result<WorkspaceAttachment, WorkspaceAttachmentChangeError> {
        use WorkspaceAttachmentChangeError::{
            AttachmentNotFound, AttachmentOutsideTopic, SessionNotFound, SessionOutsideTopic,
            Storage, TopicNotFound,
        };

        self.with_conn(move |conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let (prior, present, result) = match change {
                WorkspaceAttachmentChange::Attach {
                    workspace,
                    set_as_default,
                    active_session_id,
                } => {
                    let topic_id = workspace.topic_id;
                    let topic_exists: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM topics WHERE id = ?1)",
                        [topic_id.to_string()],
                        |row| row.get(0),
                    )?;
                    if !topic_exists {
                        return Ok(Err(TopicNotFound(topic_id)));
                    }
                    if let Some(session_id) = active_session_id {
                        let session_topic: Option<String> = tx
                            .query_row(
                                "SELECT topic_id FROM sessions WHERE id = ?1",
                                [session_id.to_string()],
                                |row| row.get(0),
                            )
                            .optional()?;
                        match session_topic {
                            Some(found) if found == topic_id.to_string() => {}
                            Some(_) => {
                                return Ok(Err(SessionOutsideTopic {
                                    session_id,
                                    topic_id,
                                }));
                            }
                            None => return Ok(Err(SessionNotFound(session_id))),
                        }
                    }
                    // A topic's first folder is where its work goes until
                    // another is made the default.
                    let is_first: bool = tx.query_row(
                        "SELECT NOT EXISTS(
                             SELECT 1 FROM workspace_attachments WHERE topic_id = ?1)",
                        [topic_id.to_string()],
                        |row| row.get(0),
                    )?;
                    let id = insert_workspace(&tx, workspace)?;
                    if set_as_default || is_first {
                        set_default_workspace(&tx, topic_id, Some(&id.to_string()))?;
                    }
                    if let Some(session_id) = active_session_id {
                        tx.execute(
                            "UPDATE sessions
                             SET active_workspace_attachment_id = ?2, updated_at = ?3
                             WHERE id = ?1",
                            params![
                                session_id.to_string(),
                                id.to_string(),
                                Utc::now().to_rfc3339()
                            ],
                        )?;
                    }
                    let attached = read_workspace(&tx, id)?;
                    (None, true, attached)
                }
                WorkspaceAttachmentChange::Edit { topic_id, id, edit } => {
                    let Some(prior) = read_workspace(&tx, id).optional()? else {
                        return Ok(Err(AttachmentNotFound(id)));
                    };
                    if prior.topic_id != topic_id {
                        return Ok(Err(AttachmentOutsideTopic { id, topic_id }));
                    }
                    match edit {
                        WorkspaceAttachmentEdit::SetTrust(is_trusted) => {
                            update_trust(&tx, id, is_trusted)?;
                            (Some(prior), true, read_workspace(&tx, id)?)
                        }
                        WorkspaceAttachmentEdit::Relink(path) => {
                            update_path(&tx, id, &path)?;
                            (Some(prior), true, read_workspace(&tx, id)?)
                        }
                        WorkspaceAttachmentEdit::Detach => {
                            if !delete_workspace(&tx, id)? {
                                return Ok(Err(AttachmentNotFound(id)));
                            }
                            (None, false, prior)
                        }
                    }
                }
            };
            let (prior, new) = if present {
                (prior.as_ref(), Some(&result))
            } else {
                (Some(&result), None)
            };
            let event = match audit(&result, prior, new) {
                Ok(event) => event,
                Err(error) => return Ok(Err(Storage(error))),
            };
            if let Err(error) = insert_audit_event(&tx, event) {
                return Ok(Err(Storage(StorageError::QueryFailed(format!(
                    "could not record workspace change: {error}"
                )))));
            }
            tx.commit()?;
            Ok(Ok(result))
        })
        .await?
    }

    async fn create_workspace_attachment(
        &self,
        workspace: NewWorkspaceAttachment,
    ) -> Result<WorkspaceAttachment, StorageError> {
        self.with_conn(move |conn| {
            let id = insert_workspace(conn, workspace)?;
            read_workspace(conn, id)
        })
        .await
    }

    async fn get_workspace_attachment(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkspaceAttachment>, StorageError> {
        self.with_conn(move |conn| read_workspace(conn, id).optional())
            .await
    }

    async fn list_workspace_attachments_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkspaceAttachment>, StorageError> {
        self.with_conn(move |conn| {
            let mut statement = conn.prepare(
                "SELECT id, topic_id, label, path, permissions_json, is_trusted, canonical_path, is_missing, is_default, created_at, updated_at
                 FROM workspace_attachments
                 WHERE topic_id = ?1
                 ORDER BY created_at ASC, label ASC",
            )?;
            let rows = statement.query_map(params![topic_id.to_string()], row_to_workspace)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
    }

    async fn set_workspace_trust(
        &self,
        id: Uuid,
        is_trusted: bool,
    ) -> Result<WorkspaceAttachment, StorageError> {
        let affected = self
            .with_conn(move |conn| update_trust(conn, id, is_trusted))
            .await?;
        if affected == 0 {
            return Err(StorageError::NotFound {
                entity: "workspace_attachment".to_string(),
                id: id.to_string(),
            });
        }
        self.get_workspace_attachment(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "workspace_attachment".to_string(),
                id: id.to_string(),
            })
    }

    async fn relink_workspace_attachment(
        &self,
        id: Uuid,
        path: String,
    ) -> Result<WorkspaceAttachment, StorageError> {
        let affected = self
            .with_conn(move |conn| update_path(conn, id, &path))
            .await?;
        if affected == 0 {
            return Err(StorageError::NotFound {
                entity: "workspace_attachment".to_string(),
                id: id.to_string(),
            });
        }
        self.get_workspace_attachment(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "workspace_attachment".to_string(),
                id: id.to_string(),
            })
    }

    async fn set_workspace_missing_state(
        &self,
        id: Uuid,
        is_missing: bool,
    ) -> Result<WorkspaceAttachment, StorageError> {
        let affected = self
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE workspace_attachments
                     SET is_missing = ?2, updated_at = ?3
                     WHERE id = ?1",
                    params![
                        id.to_string(),
                        if is_missing { 1 } else { 0 },
                        Utc::now().to_rfc3339()
                    ],
                )
            })
            .await?;
        if affected == 0 {
            return Err(StorageError::NotFound {
                entity: "workspace_attachment".to_string(),
                id: id.to_string(),
            });
        }
        self.get_workspace_attachment(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "workspace_attachment".to_string(),
                id: id.to_string(),
            })
    }

    async fn set_topic_default_workspace(
        &self,
        topic_id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Result<(), StorageError> {
        let workspace_id = workspace_id.map(|id| id.to_string());
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if let Some(ref workspace_id) = workspace_id {
                let found_topic: Option<String> = tx
                    .query_row(
                        "SELECT topic_id FROM workspace_attachments WHERE id = ?1",
                        params![workspace_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match found_topic {
                    Some(found_topic) if found_topic == topic_id.to_string() => {}
                    Some(_) => {
                        return Err(rusqlite::Error::InvalidParameterName(
                            "workspace does not belong to topic".to_string(),
                        ));
                    }
                    None => return Err(rusqlite::Error::QueryReturnedNoRows),
                }
            }

            set_default_workspace(&tx, topic_id, workspace_id.as_deref())?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn delete_workspace_attachment(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(move |conn| delete_workspace(conn, id)).await
    }
}

fn read_workspace(conn: &Connection, id: Uuid) -> rusqlite::Result<WorkspaceAttachment> {
    conn.query_row(
        "SELECT id, topic_id, label, path, permissions_json, is_trusted, canonical_path, is_missing, is_default, created_at, updated_at
         FROM workspace_attachments
         WHERE id = ?1",
        [id.to_string()],
        row_to_workspace,
    )
}

fn insert_workspace(
    conn: &Connection,
    workspace: NewWorkspaceAttachment,
) -> rusqlite::Result<Uuid> {
    let permissions_json = serde_json::to_string(&workspace.permissions)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let id = Uuid::new_v4();
    conn.execute(
        "INSERT INTO workspace_attachments (
            id, topic_id, label, path, permissions_json, is_trusted, canonical_path, is_missing, is_default, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?4, 0, 0, ?7, ?7)",
        params![
            id.to_string(),
            workspace.topic_id.to_string(),
            workspace.label,
            workspace.path,
            permissions_json,
            workspace.is_trusted,
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(id)
}

fn update_trust(conn: &Connection, id: Uuid, is_trusted: bool) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE workspace_attachments
         SET is_trusted = ?2, updated_at = ?3
         WHERE id = ?1",
        params![id.to_string(), is_trusted, Utc::now().to_rfc3339()],
    )
}

fn update_path(conn: &Connection, id: Uuid, path: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE workspace_attachments
         SET path = ?2, canonical_path = ?2, is_missing = 0, updated_at = ?3
         WHERE id = ?1",
        params![id.to_string(), path, Utc::now().to_rfc3339()],
    )
}

fn set_default_workspace(
    conn: &Connection,
    topic_id: Uuid,
    workspace_id: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE workspace_attachments
         SET is_default = 0, updated_at = ?2
         WHERE topic_id = ?1 AND is_default = 1",
        params![topic_id.to_string(), Utc::now().to_rfc3339()],
    )?;
    if let Some(workspace_id) = workspace_id {
        conn.execute(
            "UPDATE workspace_attachments SET is_default = 1, updated_at = ?2 WHERE id = ?1",
            params![workspace_id, Utc::now().to_rfc3339()],
        )?;
    }
    Ok(())
}

fn delete_workspace(conn: &Connection, id: Uuid) -> rusqlite::Result<bool> {
    conn.execute(
        "DELETE FROM workspace_attachments WHERE id = ?1",
        [id.to_string()],
    )
    .map(|affected| affected != 0)
}
