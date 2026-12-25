//! What each conversation's requests open with, in SQLite.

use std::collections::HashMap;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Row, params};
use swage_core::StorageError;
use uuid::Uuid;

use super::SqliteStorage;
use super::surface::parse_uuid;
use crate::model::TurnOpeningRecord;
use crate::store::TurnOpeningStore;

fn json(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<serde_json::Value>> {
    row.get::<_, Option<String>>(column)?
        .map(|text| parse(&text))
        .transpose()
}

fn parse(text: &str) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn row_to_opening(row: &Row<'_>) -> rusqlite::Result<TurnOpeningRecord> {
    Ok(TurnOpeningRecord {
        turn_id: parse_uuid(&row.get::<_, String>("turn_id")?)?,
        opening: json(row, "opening_json")?,
        opened_for: row.get("opened_for")?,
        changes: json(row, "changes_json")?.unwrap_or_default(),
        told_text: row.get("told_text")?,
        lent: serde_json::from_value(json(row, "lent_json")?.unwrap_or_default()).map_err(
            |error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            },
        )?,
    })
}

#[async_trait]
impl TurnOpeningStore for SqliteStorage {
    async fn record_turn_opening(
        &self,
        record: TurnOpeningRecord,
        definitions: Vec<(String, serde_json::Value)>,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            for (digest, definition) in definitions {
                transaction.execute(
                    "INSERT OR IGNORE INTO sent_tool_definitions (digest, definition_json)
                     VALUES (?1, ?2)",
                    params![digest, definition.to_string()],
                )?;
            }
            transaction.execute(
                "INSERT INTO turn_openings
                 (turn_id, opening_json, opened_for, changes_json, told_text, lent_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (turn_id) DO UPDATE SET
                     opening_json = excluded.opening_json, opened_for = excluded.opened_for,
                     changes_json = excluded.changes_json, told_text = excluded.told_text,
                     lent_json = excluded.lent_json",
                params![
                    record.turn_id.to_string(),
                    record.opening.map(|opening| opening.to_string()),
                    record.opened_for,
                    record.changes.to_string(),
                    record.told_text,
                    serde_json::json!(record.lent).to_string(),
                ],
            )?;
            transaction.commit()
        })
        .await
    }

    async fn standing_turn_openings(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<TurnOpeningRecord>, StorageError> {
        self.with_conn(move |conn| {
            // A turn's row id is the order it was written in, which a clock
            // that stepped back leaves true.
            conn.prepare_cached(
                "SELECT opening.* FROM turn_openings AS opening
                 JOIN turns ON turns.id = opening.turn_id
                 WHERE turns.thread_id = ?1 AND turns.rowid >= (
                     SELECT MAX(turns.rowid) FROM turn_openings
                     JOIN turns ON turns.id = turn_openings.turn_id
                     WHERE turns.thread_id = ?1 AND opening_json IS NOT NULL)
                 ORDER BY turns.rowid",
            )?
            .query_map([thread_id.to_string()], row_to_opening)?
            .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    async fn sent_tool_definitions(
        &self,
        digests: &[String],
    ) -> Result<HashMap<String, serde_json::Value>, StorageError> {
        let digests = digests.to_vec();
        self.with_conn(move |conn| {
            let mut held = conn.prepare_cached(
                "SELECT definition_json FROM sent_tool_definitions WHERE digest = ?1",
            )?;
            let mut definitions = HashMap::new();
            for digest in digests {
                if let Some(text) = held
                    .query_row([&digest], |row| row.get::<_, String>(0))
                    .optional()?
                {
                    definitions.insert(digest, parse(&text)?);
                }
            }
            Ok(definitions)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::model::{NewMessage, NewThread, NewTopic, NewTurn, TurnState};
    use crate::store::{MessageStore, SessionStore, ThreadStore, TopicStore, TurnStore};
    use swage_core::Role;

    fn opened(turn_id: Uuid, opening: &str) -> TurnOpeningRecord {
        TurnOpeningRecord {
            turn_id,
            opening: Some(json!({ "says": opening })),
            opened_for: Some("first".into()),
            changes: json!([]),
            told_text: None,
            lent: vec!["/work".into()],
        }
    }

    fn told(turn_id: Uuid, text: &str) -> TurnOpeningRecord {
        TurnOpeningRecord {
            turn_id,
            opening: None,
            opened_for: None,
            changes: json!([{ "key": text }]),
            told_text: Some(text.into()),
            lent: vec!["/work".into(), "/more".into()],
        }
    }

    /// A store with a conversation of `turns` turns, each opened by a message.
    async fn conversation(turns: usize) -> (SqliteStorage, Uuid, Vec<(Uuid, Uuid)>) {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = TopicStore::create(
            &storage,
            NewTopic {
                name: "p".into(),
                slug: "p".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let mut made = Vec::new();
        for position in 0..turns {
            let turn = storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "gateway".into(),
                    state: TurnState::Completed,
                    user_input: Some("hello".into()),
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            let message = storage
                .create_message(NewMessage {
                    turn_id: Some(turn.id),
                    ..crate::fixtures::new_message(
                        thread.id,
                        Role::User,
                        "hello",
                        i32::try_from(position).unwrap(),
                    )
                })
                .await
                .unwrap();
            made.push((turn.id, message.id));
        }
        (storage, thread.id, made)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversation_stands_on_its_latest_opening_and_what_was_told_since() {
        let (storage, thread, turns) = conversation(5).await;
        assert_eq!(storage.standing_turn_openings(thread).await.unwrap(), []);
        let records = [
            opened(turns[0].0, "one"),
            told(turns[1].0, "before the second opening"),
            opened(turns[2].0, "two"),
            told(turns[4].0, "after it"),
        ];
        // Written out of order: a turn's place is its own.
        for at in [3, 1, 2, 0] {
            storage
                .record_turn_opening(records[at].clone(), Vec::new())
                .await
                .unwrap();
        }
        assert_eq!(
            storage.standing_turn_openings(thread).await.unwrap(),
            records[2..]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_opens_as_the_conversation_it_left_did() {
        let (storage, thread, turns) = conversation(3).await;
        for record in [
            opened(turns[0].0, "one"),
            told(turns[1].0, "a change"),
            opened(turns[2].0, "two"),
        ] {
            storage
                .record_turn_opening(record, Vec::new())
                .await
                .unwrap();
        }
        let branch = storage
            .create_branch(thread, turns[1].1, false)
            .await
            .unwrap();
        let carried: Vec<_> = storage
            .standing_turn_openings(branch.child_thread_id)
            .await
            .unwrap()
            .into_iter()
            .map(|record| (record.opening, record.told_text, record.lent.len()))
            .collect();
        assert_eq!(
            carried,
            [
                (Some(json!({ "says": "one" })), None, 1),
                (None, Some("a change".to_owned()), 2),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tools_definition_is_held_once_and_read_by_its_digest() {
        let (storage, _, turns) = conversation(2).await;
        let definition = json!({ "name": "echo" });
        for (turn, _) in &turns {
            storage
                .record_turn_opening(
                    opened(*turn, "one"),
                    vec![("digest".into(), definition.clone())],
                )
                .await
                .unwrap();
        }
        let held = storage
            .sent_tool_definitions(&["digest".into(), "other".into()])
            .await
            .unwrap();
        assert_eq!(held, HashMap::from([("digest".to_owned(), definition)]));
    }
}
