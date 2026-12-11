//! The step from the schema release 0.0.2 shipped, which 0.0.3 shipped
//! unchanged, to the release after them.
//!
//! Both releases stored the model chosen for a session as the person gave
//! it, a catalogue key or an alias, and looked the name up at each turn. The next
//! form stores the key alone (`sessions.selected_model_id`), and holds a
//! choice that named no one model in a column of its own
//! (`sessions.unmatched_model_choice`). Which model a name meant is in the
//! data root's configuration and not in the store, so the step reads it
//! there.
//!
//! Both releases also took with SHA-256 stored digests that protect
//! something, which the next form takes with SHA-384; the step takes them
//! again ([`protecting_digests`]).

use std::collections::HashMap;

use rusqlite::{Connection, params};
use swage_config::ModelCatalogConfig;
use swage_core::ScopeLocation;

use super::super::carry::Failure;
use super::{DataRoot, RenamedColumn, Step};

mod protecting_digests;

pub(super) const STEP: Step = Step {
    from_data_root: Some(from_data_root),
    renamed_columns: &[RenamedColumn {
        table: "turn_queue",
        column: "own_turn",
        was: "unattended_only",
    }],
    ..Step::BY_NAME
};

/// What the next form holds that the release's rows give only with the data
/// root beside them or a digest taken again.
fn from_data_root(conn: &Connection, data_root: &dyn DataRoot) -> Result<(), Failure> {
    key_chosen_models(conn, data_root)?;
    protecting_digests::take_again(conn, data_root)
}

/// A session with a model chosen for it, as 0.0.2 stored the choice.
struct Chosen {
    session: String,
    scope: ScopeLocation,
    agent: String,
    choice: String,
}

/// Give each session the catalogue key its chosen model names among the
/// models the session is offered, and set a choice that names no one model
/// aside as it was given. A session is offered its scope's and its agent's
/// models, so one name can mean different models in two sessions. Every
/// choice this rewrites is recorded in the audit trail under its session.
fn key_chosen_models(conn: &Connection, data_root: &dyn DataRoot) -> Result<(), Failure> {
    let mut statement = conn.prepare(
        "SELECT sessions.id, topics.is_general, topics.slug, sessions.agent_id,
                sessions.selected_model_id
         FROM sessions JOIN topics ON topics.id = sessions.topic_id
         WHERE trim(coalesce(sessions.selected_model_id, '')) <> ''
         ORDER BY sessions.id",
    )?;
    let chosen = statement
        .query_map([], |row| {
            let general: bool = row.get(1)?;
            let slug: String = row.get(2)?;
            Ok(Chosen {
                session: row.get(0)?,
                scope: if general {
                    ScopeLocation::General
                } else {
                    ScopeLocation::topic(slug)
                },
                agent: row.get(3)?,
                choice: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut offered: HashMap<(ScopeLocation, String), ModelCatalogConfig> = HashMap::new();
    for Chosen {
        session,
        scope,
        agent,
        choice,
    } in chosen
    {
        let models = match offered.entry((scope, agent)) {
            std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
            std::collections::hash_map::Entry::Vacant(unread) => {
                let (scope, agent) = unread.key();
                let models = data_root.models(scope, agent).map_err(Failure)?;
                unread.insert(models)
            }
        };
        match named(models, &choice) {
            Named::Key(key) if key == choice => {}
            Named::Key(key) => {
                conn.execute(
                    "UPDATE sessions SET selected_model_id = ?2 WHERE id = ?1",
                    params![session, key],
                )?;
                record(
                    conn,
                    &session,
                    &choice,
                    Some(key),
                    &format!(
                        "model choice '{choice}' is kept as the catalogue key '{key}' it named"
                    ),
                )?;
            }
            Named::NoOneModel(why) => {
                conn.execute(
                    "UPDATE sessions SET selected_model_id = NULL, unmatched_model_choice = ?2
                     WHERE id = ?1",
                    params![session, choice],
                )?;
                record(
                    conn,
                    &session,
                    &choice,
                    None,
                    &format!("model choice '{choice}' is set aside: {why}"),
                )?;
            }
        }
    }
    Ok(())
}

/// What a stored choice names among the models a session is offered.
enum Named<'a> {
    /// The one model the choice names, by its catalogue key.
    Key(&'a str),
    /// No one model, and why.
    NoOneModel(&'static str),
}

/// A key names its own model, offered or switched off, before any alias is
/// read; an alias names the offered model that has it where only one does,
/// as 0.0.2 read it at a turn.
fn named<'a>(models: &'a ModelCatalogConfig, choice: &'a str) -> Named<'a> {
    if models.withheld.contains_key(choice) {
        return Named::Key(choice);
    }
    match models.lookup(choice) {
        Ok(Some((key, _))) => Named::Key(key),
        Ok(None) => Named::NoOneModel("no model the session was offered had that name"),
        // The lookup's one error: the alias is shared.
        Err(_) => Named::NoOneModel("several models the session was offered had that name"),
    }
}

/// Record under `session` what became of its model choice.
fn record(
    conn: &Connection,
    session: &str,
    choice: &str,
    key: Option<&str>,
    summary: &str,
) -> Result<(), Failure> {
    conn.execute(
        "INSERT INTO audit_events
             (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
         VALUES (?1, ?2, 'session', ?2, 'model_choice_carried', ?3, ?4, ?5)",
        params![
            uuid::Uuid::new_v4().to_string(),
            session,
            summary,
            serde_json::json!({
                "carried_from": "0.0.2",
                "choice": choice,
                "catalogue_key": key,
            })
            .to_string(),
            chrono::Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use swage_config::{ModelCatalogConfig, ModelEndpointConfig};
    use swage_core::ScopeLocation;

    use super::super::super::SqliteStorage;
    use super::super::{DataRoot, made_by_release};

    /// Rows in the form 0.0.2 stored them, one for each kind of thing the
    /// assertions below read back. A schema change that touches a table adds
    /// a row of that table here and an assertion of what became of it.
    const ROWS: &str = "
        INSERT INTO topics (id, name, is_general, slug, created_at, updated_at)
        VALUES ('topic-general', 'general', 1, 'general', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z'),
               ('topic-alloys', 'Alloys', 0, 'alloys', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z');
        INSERT INTO sessions (id, topic_id, agent_id, selected_model_id, created_at, updated_at)
        VALUES ('session-1', 'topic-general', 'agent-1', NULL, '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-key', 'topic-general', 'agent-1', 'house/large', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-alias', 'topic-general', 'agent-1', 'quick', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-topic-alias', 'topic-alloys', 'agent-1', 'quick', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-shared-alias', 'topic-general', 'agent-1', 'best', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-no-name', 'topic-general', 'agent-1', 'retired', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('switched-off', 'topic-general', 'agent-1', 'house/off', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
        INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
        VALUES ('thread-1', 'session-1', 'agent-1', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
        INSERT INTO turns (id, thread_id, agent_id, state, created_at)
        VALUES ('turn-1', 'thread-1', 'agent-1', 'pending', '2026-12-01T09:02:00Z');
        INSERT INTO turn_queue (id, session_id, thread_id, seq, origin, content, created_at, attended, unattended_only)
        VALUES ('queued-1', 'session-1', 'thread-1', 0, 'user', 'waiting', '2026-12-01T09:03:00Z', 0, 1);
    ";

    /// The data root 0.0.2 left: the installation offers two models that
    /// share an alias and has one switched off, and the topic `alloys` gives
    /// the alias `quick` to a model of its own.
    struct AsReleaseLeftIt;

    impl DataRoot for AsReleaseLeftIt {
        fn models(&self, scope: &ScopeLocation, _: &str) -> Result<ModelCatalogConfig, String> {
            let model = |aliases: &[&str]| ModelEndpointConfig {
                aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
                ..Default::default()
            };
            let mut models = ModelCatalogConfig::default();
            models
                .entries
                .insert("house/large".into(), model(&["best"]));
            models.withheld.insert("house/off".into(), model(&[]));
            if scope.is_general() {
                models
                    .entries
                    .insert("house/small".into(), model(&["quick", "best"]));
            } else {
                models
                    .entries
                    .insert("house/small".into(), model(&["best"]));
                models
                    .entries
                    .insert("alloys/assay".into(), model(&["quick"]));
            }
            Ok(models)
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(None)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_release_0_0_2_made_opens_with_its_rows() {
        let (_directory, path) = made_by_release::store("0.0.2", ROWS);

        let storage = SqliteStorage::open_in_data_root(&path, &AsReleaseLeftIt)
            .expect("a 0.0.2 store carries forward and opens");

        let (topics, turn_thread, own_turn, choices, recorded): (
            i64,
            String,
            bool,
            Vec<String>,
            Vec<String>,
        ) = storage
            .with_conn(|conn| {
                let column = |query: &str| {
                    conn.prepare(query)?
                        .query_map([], |row| row.get(0))?
                        .collect::<Result<Vec<String>, _>>()
                };
                Ok((
                    conn.query_row("SELECT COUNT(*) FROM topics", [], |row| row.get(0))?,
                    conn.query_row(
                        "SELECT thread_id FROM turns WHERE id = 'turn-1'",
                        [],
                        |row| row.get(0),
                    )?,
                    conn.query_row(
                        "SELECT own_turn FROM turn_queue WHERE id = 'queued-1'",
                        [],
                        |row| row.get(0),
                    )?,
                    column(
                        "SELECT id || ': ' || coalesce(selected_model_id, '-')
                                 || ' / ' || coalesce(unmatched_model_choice, '-')
                             FROM sessions ORDER BY id",
                    )?,
                    column(
                        "SELECT session_id || ': ' || summary FROM audit_events
                             WHERE event_kind = 'model_choice_carried' ORDER BY session_id",
                    )?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(
            topics, 2,
            "the general topic is carried and not seeded again"
        );
        assert_eq!(turn_thread, "thread-1");
        assert!(own_turn);
        assert_eq!(
            choices,
            [
                "by-alias: house/small / -",
                "by-key: house/large / -",
                "by-no-name: - / retired",
                "by-shared-alias: - / best",
                "by-topic-alias: alloys/assay / -",
                "session-1: - / -",
                "switched-off: house/off / -",
            ],
            "each session's key, then the choice set aside where it named no one model"
        );
        assert_eq!(
            recorded,
            [
                "by-alias: model choice 'quick' is kept as the catalogue key 'house/small' it named",
                "by-no-name: model choice 'retired' is set aside: no model the session was offered had that name",
                "by-shared-alias: model choice 'best' is set aside: several models the session was offered had that name",
                "by-topic-alias: model choice 'quick' is kept as the catalogue key 'alloys/assay' it named",
            ],
            "every choice the step rewrote, under its session"
        );
    }
}
