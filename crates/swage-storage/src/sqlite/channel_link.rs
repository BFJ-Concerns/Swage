use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{ChannelLink, NewChannelLink};
use crate::sqlite::SqliteStorage;
use crate::store::ChannelLinkStore;

fn parse_uuid(s: &str) -> rusqlite::Result<Uuid> {
    s.parse::<Uuid>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn parse_json(json: Option<&str>) -> rusqlite::Result<Option<serde_json::Value>> {
    json.map(|value| {
        serde_json::from_str(value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    })
    .transpose()
}

fn serialise_json(value: Option<&serde_json::Value>) -> Result<Option<String>, rusqlite::Error> {
    value
        .map(|value| {
            serde_json::to_string(value)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
        })
        .transpose()
}

fn row_to_channel_link(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChannelLink> {
    let topic_id: String = row.get(3)?;
    let session_id: Option<String> = row.get(5)?;
    let linked_at: String = row.get(7)?;
    let updated_at: String = row.get(8)?;

    Ok(ChannelLink {
        integration: row.get(0)?,
        account: row.get(1)?,
        conversation: row.get(2)?,
        topic_id: parse_uuid(&topic_id)?,
        agent_id: row.get(4)?,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        home_target: parse_json(row.get::<_, Option<String>>(6)?.as_deref())?,
        linked_at: parse_dt(&linked_at)?,
        updated_at: parse_dt(&updated_at)?,
    })
}

fn write_channel_link(
    conn: &rusqlite::Connection,
    link: NewChannelLink,
) -> rusqlite::Result<ChannelLink> {
    let home_target_json = serialise_json(link.home_target.as_ref())?;
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    conn.execute(
                "INSERT INTO channel_links
                 (integration, account, conversation, topic_id, agent_id, session_id, home_target_json, linked_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
                 ON CONFLICT(integration, account, conversation) DO UPDATE SET
                     linked_at = CASE WHEN topic_id != excluded.topic_id
                                        OR agent_id != excluded.agent_id
                                        OR session_id IS NOT excluded.session_id
                                      THEN excluded.linked_at ELSE linked_at END,
                     topic_id = excluded.topic_id,
                     agent_id = excluded.agent_id,
                     session_id = excluded.session_id,
                     home_target_json = excluded.home_target_json,
                     updated_at = excluded.updated_at",
                params![
                    &link.integration,
                    &link.account,
                    &link.conversation,
                    link.topic_id.to_string(),
                    &link.agent_id,
                    link.session_id.map(|value| value.to_string()),
                    &home_target_json,
                    &now_str,
                ],
            )?;

    let linked_at: String = conn.query_row(
        "SELECT linked_at FROM channel_links
                 WHERE integration = ?1 AND account = ?2 AND conversation = ?3",
        params![&link.integration, &link.account, &link.conversation],
        |row| row.get(0),
    )?;

    Ok(ChannelLink {
        integration: link.integration,
        account: link.account,
        conversation: link.conversation,
        topic_id: link.topic_id,
        agent_id: link.agent_id,
        session_id: link.session_id,
        home_target: link.home_target,
        linked_at: parse_dt(&linked_at)?,
        updated_at: now,
    })
}

#[async_trait]
impl ChannelLinkStore for SqliteStorage {
    async fn save_channel_link_code(
        &self,
        code: crate::model::ChannelLinkCode,
    ) -> Result<(), StorageError> {
        let home_target = serialise_json(code.home_target.as_ref())
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute("INSERT INTO channel_link_codes (code, integration, topic_id, agent_id, home_target_json, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![code.code, code.integration, code.topic_id.map(|id| id.to_string()), code.agent_id, home_target, code.expires_at.to_rfc3339()])?;
            Ok(())
        }).await
    }

    async fn list_channel_link_codes(
        &self,
    ) -> Result<Vec<crate::model::ChannelLinkCode>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT code, integration, topic_id, agent_id, home_target_json, expires_at FROM channel_link_codes WHERE expires_at > ?1 ORDER BY expires_at DESC, code")?;
            stmt.query_map([Utc::now().to_rfc3339()], |row| Ok(crate::model::ChannelLinkCode {
                code: row.get(0)?, integration: row.get(1)?, topic_id: row.get::<_, Option<String>>(2)?.as_deref().map(parse_uuid).transpose()?, agent_id: row.get(3)?, home_target: parse_json(row.get::<_, Option<String>>(4)?.as_deref())?, expires_at: parse_dt(&row.get::<_, String>(5)?)?,
            }))?.collect()
        }).await
    }

    async fn redeem_channel_link_code(
        &self,
        code: &str,
        link: NewChannelLink,
    ) -> Result<Option<ChannelLink>, StorageError> {
        let code = code.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let claimed = tx.execute("DELETE FROM channel_link_codes WHERE code = ?1 AND expires_at > ?2 AND integration = ?3", params![code, Utc::now().to_rfc3339(), link.integration])?;
            if claimed == 0 { return Ok(None); }
            let saved = write_channel_link(&tx, link)?;
            tx.commit()?;
            Ok(Some(saved))
        }).await
    }

    async fn redeem_channel_link_code_for_command(
        &self,
        command_id: Uuid,
        code: &str,
        link: NewChannelLink,
        audit: crate::model::NewAuditEvent,
    ) -> Result<Option<ChannelLink>, StorageError> {
        let code = code.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let decided = tx.execute(
                "UPDATE pending_channel_link_commands
                 SET outcome = 'linked', code_digest = NULL
                 WHERE id = ?1 AND outcome IS NULL",
                params![command_id.to_string()],
            )?;
            if decided == 0 {
                return Ok(None);
            }
            let claimed = tx.execute(
                "DELETE FROM channel_link_codes WHERE code = ?1 AND expires_at > ?2 AND integration = ?3",
                params![code, Utc::now().to_rfc3339(), link.integration],
            )?;
            if claimed == 0 {
                return Ok(None);
            }
            let saved = write_channel_link(&tx, link)?;
            super::audit::insert_audit_event(&tx, audit)?;
            tx.commit()?;
            Ok(Some(saved))
        })
        .await
    }

    async fn upsert_channel_link(&self, link: NewChannelLink) -> Result<ChannelLink, StorageError> {
        self.with_conn(move |conn| write_channel_link(conn, link))
            .await
    }

    async fn bind_channel_session(
        &self,
        link: &ChannelLink,
        session_id: Uuid,
    ) -> Result<bool, StorageError> {
        let link = link.clone();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE channel_links SET session_id = ?1, updated_at = ?2
                 WHERE integration = ?3 AND account = ?4 AND conversation = ?5
                   AND linked_at = ?6 AND session_id IS NULL",
                params![
                    session_id.to_string(),
                    Utc::now().to_rfc3339(),
                    link.integration,
                    link.account,
                    link.conversation,
                    link.linked_at.to_rfc3339(),
                ],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    async fn get_channel_link(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Option<ChannelLink>, StorageError> {
        let integration = integration.to_string();
        let account = account.to_string();
        let conversation = conversation.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT integration, account, conversation, topic_id, agent_id, session_id, home_target_json, linked_at, updated_at
                 FROM channel_links
                 WHERE integration = ?1 AND account = ?2 AND conversation = ?3",
                params![integration, account, conversation],
                row_to_channel_link,
            )
            .optional()
        })
        .await
    }

    async fn list_channel_links(&self) -> Result<Vec<ChannelLink>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT integration, account, conversation, topic_id, agent_id, session_id, home_target_json, linked_at, updated_at
                 FROM channel_links
                 ORDER BY linked_at ASC, integration ASC, account ASC, conversation ASC",
            )?;
            let rows = stmt.query_map([], row_to_channel_link)?;
            rows.collect()
        })
        .await
    }

    async fn delete_channel_link(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<bool, StorageError> {
        let integration = integration.to_string();
        let account = account.to_string();
        let conversation = conversation.to_string();
        self.with_conn(move |conn| {
            let affected = conn.execute(
                "DELETE FROM channel_links
                 WHERE integration = ?1 AND account = ?2 AND conversation = ?3",
                params![integration, account, conversation],
            )?;
            Ok(affected > 0)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use crate::model::NewSession;
    use crate::model::NewTopic;
    use crate::store::{ChannelLinkStore, SessionStore, TopicStore};

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn channel_link_round_trips_and_updates_bound_session() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage
            .create(NewTopic {
                name: "channel-topic".into(),
                slug: "channel-topic".into(),
            })
            .await
            .unwrap();
        let first = storage
            .upsert_channel_link(NewChannelLink {
                integration: "dev_dm".into(),
                account: "workspace-a".into(),
                conversation: "alice".into(),
                topic_id: topic.id,
                agent_id: "gateway".into(),
                session_id: None,
                home_target: Some(serde_json::json!({
                    "kind": "local_storage"
                })),
            })
            .await
            .unwrap();
        assert_eq!(first.session_id, None);

        let session_id = storage
            .create_session(NewSession {
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap()
            .id;
        assert!(
            storage
                .bind_channel_session(&first, session_id)
                .await
                .unwrap()
        );

        let fetched = storage
            .get_channel_link("dev_dm", "workspace-a", "alice")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.session_id, Some(session_id));
        assert_eq!(fetched.linked_at, first.linked_at);
        assert_eq!(fetched.home_target, first.home_target);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opening_a_conversation_cannot_restore_a_link_that_was_replaced() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let link = NewChannelLink {
            integration: "telegram".into(),
            account: "12345".into(),
            conversation: "777".into(),
            topic_id: topic.id,
            agent_id: "gateway".into(),
            session_id: None,
            home_target: None,
        };
        let original = storage.upsert_channel_link(link.clone()).await.unwrap();
        let opened = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        assert!(
            storage
                .delete_channel_link("telegram", "12345", "777")
                .await
                .unwrap()
        );
        assert!(
            !storage
                .bind_channel_session(&original, opened.id)
                .await
                .unwrap()
        );
        let replacement = storage.upsert_channel_link(link).await.unwrap();
        assert!(
            !storage
                .bind_channel_session(&original, opened.id)
                .await
                .unwrap()
        );
        assert!(
            storage
                .bind_channel_session(&replacement, opened.id)
                .await
                .unwrap()
        );
    }
}
