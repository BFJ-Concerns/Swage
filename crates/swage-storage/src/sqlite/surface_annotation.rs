//! SQLite implementation of the surface-annotation half of SurfaceStore.
//!
//! Annotations are host-owned notes keyed to surface and module ids — the shared
//! reference a user and an agent both point at. Anchoring stops at module
//! grain: a note names the module it hangs on, never a position inside that
//! module's content. Rows carry current truth only; the audit trail is where
//! a superseded body survives.

use async_trait::async_trait;
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{NewAuditEvent, NewSurfaceAnnotation, SurfaceAnnotation};
use crate::sqlite::SqliteStorage;
use crate::sqlite::surface::{parse_dt, parse_uuid};
use crate::store::SurfaceAnnotationStore;

/// Tags live in one column as a JSON array: they are read and written whole,
/// never queried across, so a side table would buy nothing.
fn encode_tags(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".to_string())
}

fn decode_tags(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

pub(crate) fn row_to_annotation(row: &rusqlite::Row<'_>) -> rusqlite::Result<SurfaceAnnotation> {
    let id: String = row.get(0)?;
    let surface_id: String = row.get(1)?;
    let module_id: String = row.get(2)?;
    let tags: String = row.get(4)?;
    let created: String = row.get(6)?;
    let updated: String = row.get(7)?;
    Ok(SurfaceAnnotation {
        resolved_at: row
            .get::<_, Option<String>>(8)?
            .as_deref()
            .map(parse_dt)
            .transpose()?,
        id: parse_uuid(&id)?,
        surface_id: parse_uuid(&surface_id)?,
        module_id: parse_uuid(&module_id)?,
        body: row.get(3)?,
        tags: decode_tags(&tags),
        author: row.get(5)?,
        edited_by: row.get(9)?,
        created_at: parse_dt(&created)?,
        updated_at: parse_dt(&updated)?,
    })
}

pub(crate) const COLUMNS: &str = "id, surface_id, module_id, body, tags, author, created_at, updated_at, \
     resolved_at, edited_by";

/// Write a note back as it was, its times and author with it.
pub(crate) fn insert_annotation(
    conn: &rusqlite::Connection,
    annotation: &SurfaceAnnotation,
) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO surface_annotations ({COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
        ),
        params![
            annotation.id.to_string(),
            annotation.surface_id.to_string(),
            annotation.module_id.to_string(),
            &annotation.body,
            encode_tags(&annotation.tags),
            &annotation.author,
            annotation.created_at.to_rfc3339(),
            annotation.updated_at.to_rfc3339(),
            annotation.resolved_at.map(|at| at.to_rfc3339()),
            &annotation.edited_by,
        ],
    )?;
    Ok(())
}

/// A note as the event of its removal holds it.
#[derive(serde::Deserialize)]
struct RemovedAnnotation {
    removed: SurfaceAnnotation,
}

#[async_trait]
impl SurfaceAnnotationStore for SqliteStorage {
    async fn create_surface_annotation(
        &self,
        annotation: NewSurfaceAnnotation,
    ) -> Result<SurfaceAnnotation, StorageError> {
        self.with_conn(move |conn| {
            let id = Uuid::new_v4();
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let tags = encode_tags(&annotation.tags);
            conn.execute(
                "INSERT INTO surface_annotations
                     (id, surface_id, module_id, body, tags, author, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    id.to_string(),
                    annotation.surface_id.to_string(),
                    annotation.module_id.to_string(),
                    &annotation.body,
                    &tags,
                    &annotation.author,
                    &now_str,
                ],
            )?;
            // An annotation is a change to the surface: the surface's
            // "has this surface moved?" read must see it.
            conn.execute(
                "UPDATE surfaces SET updated_at = ?1 WHERE id = ?2",
                params![&now_str, annotation.surface_id.to_string()],
            )?;
            Ok(SurfaceAnnotation {
                resolved_at: None,
                id,
                surface_id: annotation.surface_id,
                module_id: annotation.module_id,
                body: annotation.body,
                tags: annotation.tags,
                author: annotation.author,
                edited_by: None,
                created_at: now,
                updated_at: now,
            })
        })
        .await
    }

    async fn get_surface_annotation(
        &self,
        id: Uuid,
    ) -> Result<Option<SurfaceAnnotation>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM surface_annotations WHERE id = ?1"),
                params![id.to_string()],
                row_to_annotation,
            )
            .optional()
        })
        .await
    }

    async fn list_surface_annotations(
        &self,
        surface_id: Uuid,
    ) -> Result<Vec<SurfaceAnnotation>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM surface_annotations
                 WHERE surface_id = ?1 ORDER BY created_at ASC, id ASC"
            ))?;
            let rows = stmt.query_map(params![surface_id.to_string()], row_to_annotation)?;
            rows.collect()
        })
        .await
    }

    async fn update_surface_annotation(
        &self,
        id: Uuid,
        body: &str,
        tags: &[String],
        edited_by: &str,
    ) -> Result<(), StorageError> {
        let edited_by = edited_by.to_owned();
        let body = body.to_owned();
        let tags = encode_tags(tags);
        self.with_conn(move |conn| {
            let now_str = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE surface_annotations
                 SET body = ?1, tags = ?2, updated_at = ?3, edited_by = ?4 WHERE id = ?5",
                params![&body, &tags, &now_str, &edited_by, id.to_string()],
            )?;
            conn.execute(
                "UPDATE surfaces SET updated_at = ?1
                 WHERE id = (SELECT surface_id FROM surface_annotations WHERE id = ?2)",
                params![&now_str, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn resolve_surface_annotation(
        &self,
        id: Uuid,
        mut audit_event: NewAuditEvent,
    ) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let changed = tx.execute(
                "UPDATE surface_annotations SET resolved_at = ?1, updated_at = ?1
                 WHERE id = ?2 AND resolved_at IS NULL",
                params![now_str, id.to_string()],
            )?;
            if changed > 0 {
                tx.execute(
                    "UPDATE surfaces SET updated_at = ?1
                     WHERE id = (SELECT surface_id FROM surface_annotations WHERE id = ?2)",
                    params![now_str, id.to_string()],
                )?;
                let body: String = tx.query_row(
                    "SELECT body FROM surface_annotations WHERE id = ?1",
                    [id.to_string()],
                    |row| row.get(0),
                )?;
                audit_event.metadata["resolved_at"] = serde_json::json!(now);
                audit_event.metadata["body"] = serde_json::json!(body);
                super::audit::insert_audit_event(&tx, audit_event)?;
            }
            tx.commit()?;
            Ok(changed > 0)
        })
        .await
    }

    async fn delete_surface_annotation_with_audit(
        &self,
        id: Uuid,
        mut audit_event: NewAuditEvent,
    ) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // A concurrent edit may have landed after the caller looked up
            // the surface. Undo and the audit must agree with the row lost.
            let Some(annotation) = tx
                .query_row(
                    &format!("DELETE FROM surface_annotations WHERE id = ?1 RETURNING {COLUMNS}"),
                    [id.to_string()],
                    row_to_annotation,
                )
                .optional()?
            else {
                return Ok(false);
            };
            audit_event.metadata["prior_body"] = serde_json::json!(annotation.body);
            audit_event.metadata["prior_tags"] = serde_json::json!(annotation.tags);
            audit_event.metadata["removed"] = serde_json::json!(annotation);

            let now = Utc::now();
            tx.execute(
                "UPDATE surfaces SET updated_at = ?1 WHERE id = ?2",
                params![now.to_rfc3339(), annotation.surface_id.to_string()],
            )?;
            super::audit::insert_audit_event_at(&tx, audit_event, now)?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    async fn restore_surface_annotation(
        &self,
        surface_id: Uuid,
        annotation_id: Uuid,
        audit: NewAuditEvent,
    ) -> Result<Option<SurfaceAnnotation>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let note = |conn: &rusqlite::Connection| {
                conn.query_row(
                    &format!("SELECT {COLUMNS} FROM surface_annotations WHERE id = ?1"),
                    [annotation_id.to_string()],
                    row_to_annotation,
                )
                .optional()
            };
            if let Some(note) = note(&tx)? {
                return Ok((note.surface_id == surface_id).then_some(note));
            }
            let Some(RemovedAnnotation { removed }) = super::audit::last_removal(
                &tx,
                surface_id,
                "surface_annotation_deleted",
                "$.annotation_id",
                annotation_id,
            )?
            else {
                return Ok(None);
            };
            let module_is_there: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM surface_modules WHERE id = ?1 AND surface_id = ?2)",
                params![removed.module_id.to_string(), surface_id.to_string()],
                |row| row.get(0),
            )?;
            if !module_is_there {
                return Ok(None);
            }
            insert_annotation(&tx, &removed)?;
            tx.execute(
                "UPDATE surfaces SET updated_at = ?1 WHERE id = ?2",
                params![Utc::now().to_rfc3339(), surface_id.to_string()],
            )?;
            super::audit::insert_audit_event(&tx, audit)?;
            let restored = note(&tx)?;
            tx.commit()?;
            Ok(restored)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use crate::model::{NewSession, NewSurface, NewSurfaceModule, NewTopic};
    use crate::store::{SessionStore, SurfaceStore, TopicStore};

    use super::*;

    async fn add_module(storage: &SqliteStorage, surface_id: Uuid, position: i32) -> Uuid {
        storage
            .create_surface_module(NewSurfaceModule {
                surface_id,
                kind: "document".into(),
                position,
                source: "# Draft".into(),
                delivery: None,
            })
            .await
            .unwrap()
            .id
    }

    async fn seeded() -> (SqliteStorage, Uuid, Uuid) {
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
            .create_session(NewSession {
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let surface = storage
            .create_page(NewSurface {
                session_id: session.id,
                title: "Planning".into(),
            })
            .await
            .unwrap();
        let module = add_module(&storage, surface.id, 0).await;
        (storage, surface.id, module)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn annotations_round_trip_addressed_to_their_module() {
        let (storage, surface_id, module_id) = seeded().await;

        let second_module = add_module(&storage, surface_id, 1).await;

        let first = storage
            .create_surface_annotation(NewSurfaceAnnotation {
                surface_id,
                module_id,
                body: "this paragraph contradicts the summary".into(),
                tags: vec!["question".into(), "blocking".into()],
                author: "user".into(),
            })
            .await
            .unwrap();
        let second = storage
            .create_surface_annotation(NewSurfaceAnnotation {
                surface_id,
                module_id: second_module,
                body: "needs a second pass".into(),
                tags: Vec::new(),
                author: "assistant".into(),
            })
            .await
            .unwrap();

        let listed = storage.list_surface_annotations(surface_id).await.unwrap();
        assert_eq!(
            listed.iter().map(|a| a.id).collect::<Vec<_>>(),
            vec![first.id, second.id],
            "annotations list oldest first"
        );
        let read = storage
            .get_surface_annotation(first.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            read.module_id, module_id,
            "the note is addressed to the module it hangs on"
        );
        assert_eq!(read.tags, vec!["question", "blocking"]);
        assert_eq!(read.author, "user");
        assert_eq!(
            listed[1].module_id, second_module,
            "each note names its own module — the surface as a whole is not an anchor"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn updating_an_annotation_replaces_body_and_tags() {
        let (storage, surface_id, module_id) = seeded().await;
        let annotation = storage
            .create_surface_annotation(NewSurfaceAnnotation {
                surface_id,
                module_id,
                body: "before".into(),
                tags: vec!["draft".into()],
                author: "user".into(),
            })
            .await
            .unwrap();

        storage
            .update_surface_annotation(
                annotation.id,
                "after",
                &["settled".to_string()],
                "assistant",
            )
            .await
            .unwrap();

        let read = storage
            .get_surface_annotation(annotation.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.body, "after");
        assert_eq!(read.tags, vec!["settled"], "tags are replaced, not merged");
        assert_eq!(read.created_at, annotation.created_at, "identity survives");
        assert_eq!(
            (read.author.as_str(), read.edited_by.as_deref()),
            ("user", Some("assistant")),
            "the note keeps who left it and says who changed it"
        );
    }

    /// The deletion's audit event goes through the audit writer: a large
    /// attachment in the prior body is kept once, and the event carries the
    /// time the surface records for the change.
    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_an_annotation_records_its_body_through_the_audit_writer() {
        use base64::Engine as _;

        let (storage, surface_id, module_id) = seeded().await;
        let body = format!(
            "see data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(vec![5; 8192])
        );
        let annotation = storage
            .create_surface_annotation(NewSurfaceAnnotation {
                surface_id,
                module_id,
                body: body.clone(),
                tags: Vec::new(),
                author: "user".into(),
            })
            .await
            .unwrap();
        let event = NewAuditEvent {
            id: "deleted".into(),
            session_id: None,
            entity_kind: "surface_annotation".into(),
            entity_id: annotation.id.to_string(),
            event_kind: "surface_annotation_deleted".into(),
            summary: "deleted a note".into(),
            metadata: serde_json::json!({}),
        };
        assert!(
            storage
                .delete_surface_annotation_with_audit(annotation.id, event)
                .await
                .unwrap()
        );

        let recorded = crate::AuditStore::list_audit_events(&storage)
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.id == "deleted")
            .unwrap();
        assert_eq!(recorded.metadata["prior_body"], body);
        assert_eq!(recorded.metadata["removed"]["body"], body);
        let surface = storage.get_page(surface_id).await.unwrap().unwrap();
        assert_eq!(recorded.created_at, surface.updated_at);
        let payloads: i64 = storage
            .with_conn(|conn| {
                conn.query_row("SELECT count(*) FROM audit_payloads", [], |row| row.get(0))
            })
            .await
            .unwrap();
        assert_eq!(payloads, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_module_takes_its_annotations_with_it() {
        let (storage, surface_id, module_id) = seeded().await;
        let survivor = add_module(&storage, surface_id, 1).await;
        storage
            .create_surface_annotation(NewSurfaceAnnotation {
                surface_id,
                module_id,
                body: "hangs on the deleted module".into(),
                tags: Vec::new(),
                author: "user".into(),
            })
            .await
            .unwrap();
        storage
            .create_surface_annotation(NewSurfaceAnnotation {
                surface_id,
                module_id: survivor,
                body: "hangs on the module that stays".into(),
                tags: Vec::new(),
                author: "user".into(),
            })
            .await
            .unwrap();

        storage
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM surface_modules WHERE id = ?1",
                    params![module_id.to_string()],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let remaining = storage.list_surface_annotations(surface_id).await.unwrap();
        assert_eq!(
            remaining.len(),
            1,
            "a note goes with the module it hangs on, and only that one"
        );
        assert_eq!(remaining[0].body, "hangs on the module that stays");
    }
}
