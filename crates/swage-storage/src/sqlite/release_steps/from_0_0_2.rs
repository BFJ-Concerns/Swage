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
use swage_config::{
    RESERVED_WORKFLOW_AGENT_ID, ResolvedConfig, model_listing::listing_key_readings,
};
use swage_core::ScopeLocation;

use super::super::carry::Failure;
use super::{DataRoot, RenamedColumn, Step};
use crate::WorkflowRunModels;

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
    workflow_worker: bool,
    run_models: Option<String>,
}

/// Give each session the catalogue key its chosen model names among the
/// models the session is offered, and set a choice that names no one model
/// aside as it was given. A workflow worker uses its run's catalogue
/// scope when one was captured. Every rewrite is recorded under its session.
fn key_chosen_models(conn: &Connection, data_root: &dyn DataRoot) -> Result<(), Failure> {
    let mut statement = conn.prepare(
        "SELECT sessions.id, topics.is_general, topics.slug, sessions.agent_id,
                sessions.selected_model_id, sessions.origin_kind = 'workflow_worker',
                workflow_runs.models_json
         FROM sessions JOIN topics ON topics.id = sessions.topic_id
         LEFT JOIN workflow_runs ON sessions.origin_kind = 'workflow_worker'
                                AND workflow_runs.id = sessions.origin_source_id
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
                workflow_worker: row.get(5)?,
                run_models: row.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut catalogues: HashMap<(ScopeLocation, String), ResolvedConfig> = HashMap::new();
    for Chosen {
        session,
        scope,
        agent,
        choice,
        workflow_worker,
        run_models,
    } in chosen
    {
        let (scope, agent) = match run_models {
            Some(models) => workflow_catalogue(conn, &models)?.unwrap_or((scope, agent)),
            // The old workflow dispatcher stored keys. A worker whose run
            // has been deleted has no captured catalogue left to consult.
            None if workflow_worker => continue,
            None => (scope, agent),
        };
        let config = match catalogues.entry((scope, agent)) {
            std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
            std::collections::hash_map::Entry::Vacant(unread) => {
                let (scope, agent) = unread.key();
                let config = data_root.catalogue_config(scope, agent).map_err(Failure)?;
                unread.insert(config)
            }
        };
        match named(config, &choice)? {
            Named::Key(key) if key == choice => {}
            Named::Key(key) => {
                conn.execute(
                    "UPDATE sessions SET selected_model_id = ?2 WHERE id = ?1",
                    params![session, key],
                )?;
                record(conn, &session, "model alias carried as its catalogue key")?;
            }
            Named::NoOneModel(why) => {
                conn.execute(
                    "UPDATE sessions SET selected_model_id = NULL, unmatched_model_choice = ?2
                     WHERE id = ?1",
                    params![session, choice],
                )?;
                record(conn, &session, why)?;
            }
        }
    }
    Ok(())
}

/// The catalogue supplied by the run's captured topic and optional agent.
fn workflow_catalogue(
    conn: &Connection,
    models: &str,
) -> Result<Option<(ScopeLocation, String)>, Failure> {
    let models: WorkflowRunModels = serde_json::from_str(models)
        .map_err(|_| Failure("a workflow worker's saved run catalogue could not be read".into()))?;
    let Some(scope) = models.catalogue_scope else {
        return Ok(None);
    };
    let topic = conn.query_row(
        "SELECT is_general, slug FROM topics WHERE id = ?1",
        [scope.topic_id.to_string()],
        |row| {
            if row.get(0)? {
                Ok(ScopeLocation::General)
            } else {
                Ok(ScopeLocation::topic(row.get::<_, String>(1)?))
            }
        },
    )?;
    Ok(Some((
        topic,
        scope
            .agent_id
            .unwrap_or_else(|| RESERVED_WORKFLOW_AGENT_ID.into()),
    )))
}

enum Named<'a> {
    Key(&'a str),
    NoOneModel(&'static str),
}

fn named<'a>(config: &'a ResolvedConfig, choice: &'a str) -> Result<Named<'a>, Failure> {
    let models = &config.models;
    if models.entries.contains_key(choice) {
        return Ok(Named::Key(choice));
    }
    let withheld = models.withheld.contains_key(choice);
    let known_listing_key = choice.match_indices('/').any(|(at, _)| {
        models
            .listings
            .providers
            .get(&choice[..at])
            .is_some_and(|listing| listing.models.contains_key(&choice[at + 1..]))
    });

    // A withdrawn listing row can have been the saved key. An offered
    // alias reusing that name cannot establish that it was the same model.
    // A switched-off configured row was excluded when the release looked
    // up an otherwise working alias.
    if known_listing_key && !withheld {
        return Ok(Named::Key(choice));
    }
    Ok(match models.lookup(choice) {
        Ok(Some(_))
            if !withheld
                && listing_key_readings(choice, &config.providers)
                    .into_iter()
                    .any(|(id, _)| {
                        models
                            .listings
                            .for_provider(id, &config.providers.entries[id])
                            .is_none()
                    }) =>
        {
            return Err(Failure(
                "a saved model choice matches an alias but could be a listing key, and its provider's saved listing is missing; restore a matching listing or choose an offered model by its exact key in the previous release before upgrading"
                    .into(),
            ));
        }
        Ok(Some((key, _))) => Named::Key(key),
        Ok(None) if withheld => Named::Key(choice),
        Ok(None) => Named::NoOneModel("no model the session was offered had that name"),
        Err(_) => Named::NoOneModel("several models the session was offered had that name"),
    })
}

/// The audit records the decision without copying configuration text or
/// the stored choice, either of which could contain a registered secret.
fn record(conn: &Connection, session: &str, summary: &str) -> Result<(), Failure> {
    conn.execute(
        "INSERT INTO audit_events
             (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
         VALUES (?1, ?2, 'session', ?2, 'model_choice_carried', ?3, ?4, ?5)",
        params![
            uuid::Uuid::new_v4().to_string(),
            session,
            summary,
            r#"{"source_schema":"0.0.2"}"#,
            chrono::Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use swage_config::{
        ModelCatalogConfig, ModelEndpointConfig, Protocol, ProviderEndpointConfig, ResolvedConfig,
    };
    use swage_core::ScopeLocation;

    use super::super::super::SqliteStorage;
    use super::super::{DataRoot, made_by_release};

    /// Rows in the form 0.0.2 stored them, one for each kind of thing the
    /// assertions below read back. A schema change that touches a table adds
    /// a row of that table here and an assertion of what became of it.
    const ROWS: &str = "
        INSERT INTO topics (id, name, is_general, slug, created_at, updated_at)
        VALUES ('topic-general', 'general', 1, 'general', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z'),
               ('b25d88ee-d392-4e4a-857f-33d99a3429bd', 'Alloys', 0, 'alloys', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z');
        INSERT INTO sessions (id, topic_id, agent_id, selected_model_id, created_at, updated_at)
        VALUES ('session-1', 'topic-general', 'agent-1', NULL, '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-key', 'topic-general', 'agent-1', 'house/large', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-alias', 'topic-general', 'agent-1', 'quick', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-topic-alias', 'b25d88ee-d392-4e4a-857f-33d99a3429bd', 'agent-1', 'quick', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-shared-alias', 'topic-general', 'agent-1', 'best', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-no-name', 'topic-general', 'agent-1', 'example-registered-secret', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('by-missing-listing', 'topic-general', 'agent-1', 'codex/removed', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('switched-off', 'topic-general', 'agent-1', 'house/off', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('withdrawn', 'topic-general', 'agent-1', 'house/discontinued', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('workflow-worker', 'topic-general', 'agent-1', 'alloys/assay', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z'),
               ('workflow-worker-alias', 'topic-general', 'agent-1', 'quick', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');

        INSERT INTO workflow_runs
            (id, topic_id, source_hash, args_json, budget_json, state, engine_version, created_at,
             dispatch_bound_agent_ids_json, dispatch_bound_task_definition_ids_json, models_json)
        VALUES ('run', 'topic-general', '', '{}', '{}', 'running', '1', '2026-12-01T09:01:00Z',
                '[]', '[]', '{\"roles\": {}, \"catalogue_scope\":{
                    \"topic_id\":\"b25d88ee-d392-4e4a-857f-33d99a3429bd\", \"agent_id\":null}}');
        UPDATE sessions SET origin_kind = 'workflow_worker', origin_source_id = 'run'
            WHERE id IN ('workflow-worker', 'workflow-worker-alias');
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
        fn catalogue_config(
            &self,
            scope: &ScopeLocation,
            _: &str,
        ) -> Result<ResolvedConfig, String> {
            let model = |aliases: &[&str]| ModelEndpointConfig {
                aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
                ..Default::default()
            };
            let mut models = ModelCatalogConfig::default();
            models
                .entries
                .insert("house/large".into(), model(&["best"]));
            models.withheld.insert("house/off".into(), model(&[]));
            models.withheld.insert("quick".into(), model(&[]));
            let provider = ProviderEndpointConfig::default();
            models.listings.follow(
                "house",
                &provider,
                [("discontinued".into(), Default::default())],
            );
            models.listings.follow("house", &provider, []);
            if scope.is_general() {
                models.entries.insert(
                    "house/small".into(),
                    model(&["quick", "best", "house/discontinued"]),
                );
            } else {
                models
                    .entries
                    .insert("house/small".into(), model(&["best"]));
                models
                    .entries
                    .insert("alloys/assay".into(), model(&["quick"]));
            }
            let mut config = ResolvedConfig {
                models,
                ..Default::default()
            };
            config.providers.entries.insert(
                "codex".into(),
                ProviderEndpointConfig {
                    protocol: Protocol::Codex,
                    ..Default::default()
                },
            );
            Ok(config)
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn skill_bundle_digests(
            &self,
            _: &str,
        ) -> Result<Option<super::super::SkillBundleDigests>, String> {
            Ok(None)
        }
    }

    #[test]
    fn an_unavailable_listing_blocks_only_a_rewrite_to_one_offered_alias() {
        use super::{Named, named};

        let choice = "house/sub/removed";
        for (protocol, stale_listing) in [
            (Protocol::Codex, false),
            (Protocol::OpenAi, false),
            (Protocol::OpenAi, true),
        ] {
            let mut config = ResolvedConfig::default();
            let provider = ProviderEndpointConfig {
                protocol,
                base_url: Some("http://127.0.0.1:9".into()),
                ..Default::default()
            };
            config
                .providers
                .entries
                .insert("house/sub".into(), provider.clone());
            if stale_listing {
                let old_provider = ProviderEndpointConfig {
                    base_url: Some("http://127.0.0.1:10".into()),
                    ..provider
                };
                config
                    .models
                    .listings
                    .follow("house/sub", &old_provider, []);
            }

            assert!(matches!(named(&config, choice), Ok(Named::NoOneModel(_))));

            let alias = ModelEndpointConfig {
                aliases: vec![choice.into()],
                ..Default::default()
            };
            config
                .models
                .entries
                .insert("house/sub/current".into(), alias.clone());
            assert!(
                named(&config, choice).is_err(),
                "a unique alias could retarget the choice"
            );

            config
                .models
                .entries
                .insert("house/sub/other".into(), alias);
            assert!(matches!(named(&config, choice), Ok(Named::NoOneModel(_))));

            config
                .models
                .entries
                .insert(choice.into(), ModelEndpointConfig::default());
            assert!(matches!(named(&config, choice), Ok(Named::Key(key)) if key == choice));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn both_releases_carry_their_rows_and_the_models_each_scope_named() {
        for version in ["0.0.2", "0.0.3"] {
            assert_choices_carried(version).await;
        }
    }

    async fn assert_choices_carried(version: &str) {
        let (directory, path) = made_by_release::store(version, ROWS);
        let secret = directory.path().join("registered-secret");
        std::fs::write(&secret, "example-registered-secret").unwrap();
        let original = rusqlite::Connection::open(&path).unwrap();
        original
            .execute(
                "INSERT INTO secrets
                (id, name, material_kind, owner_kind, backend_kind, scope_kind,
                 reference, external_reference, metadata_json, status, created_at, updated_at)
             VALUES ('secret', 'example', 'provider_key', 'user', 'file', 'global',
                     'secret://example', ?1, '{}', 'active', 'now', 'now')",
                [secret.to_str().unwrap()],
            )
            .unwrap();
        drop(original);

        let storage = SqliteStorage::open_in_data_root(&path, &AsReleaseLeftIt)
            .expect("a 0.0.2 store carries forward and opens");

        let (topics, turn_thread, own_turn, choices, recorded) = storage
            .with_conn(|conn| {
                let column = |query: &str| {
                    conn.prepare(query)?
                        .query_map([], |row| row.get(0))?
                        .collect::<Result<Vec<String>, _>>()
                };
                Ok((
                    conn.query_row("SELECT COUNT(*) FROM topics", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    conn.query_row(
                        "SELECT thread_id FROM turns WHERE id = 'turn-1'",
                        [],
                        |row| row.get::<_, String>(0),
                    )?,
                    conn.query_row(
                        "SELECT own_turn FROM turn_queue WHERE id = 'queued-1'",
                        [],
                        |row| row.get::<_, bool>(0),
                    )?,
                    column(
                        "SELECT id || ': ' || coalesce(selected_model_id, '-')
                                 || ' / ' || coalesce(unmatched_model_choice, '-')
                             FROM sessions ORDER BY id",
                    )?,
                    column(
                        "SELECT session_id || ': ' || summary || ' / ' || metadata_json
                             FROM audit_events WHERE event_kind = 'model_choice_carried'
                             ORDER BY session_id",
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
                "by-missing-listing: - / codex/removed",
                "by-no-name: - / example-registered-secret",
                "by-shared-alias: - / best",
                "by-topic-alias: alloys/assay / -",
                "session-1: - / -",
                "switched-off: house/off / -",
                "withdrawn: house/discontinued / -",
                "workflow-worker: alloys/assay / -",
                "workflow-worker-alias: alloys/assay / -",
            ],
            "each session's key, then the choice set aside where it named no one model"
        );
        assert_eq!(
            recorded,
            [
                r#"by-alias: model alias carried as its catalogue key / {"source_schema":"0.0.2"}"#,
                r#"by-missing-listing: no model the session was offered had that name / {"source_schema":"0.0.2"}"#,
                r#"by-no-name: no model the session was offered had that name / {"source_schema":"0.0.2"}"#,
                r#"by-shared-alias: several models the session was offered had that name / {"source_schema":"0.0.2"}"#,
                r#"by-topic-alias: model alias carried as its catalogue key / {"source_schema":"0.0.2"}"#,
                r#"workflow-worker-alias: model alias carried as its catalogue key / {"source_schema":"0.0.2"}"#,
            ],
            "every choice the step rewrote, under its session"
        );
    }
    #[test]
    fn a_standalone_open_requires_the_data_root_for_saved_choices() {
        let (_directory, path) = made_by_release::store("0.0.3", ROWS);
        let before = std::fs::read(&path).unwrap();

        let error = SqliteStorage::open(&path)
            .err()
            .expect("needs the data root");
        assert!(error.to_string().contains("opened on its own"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
