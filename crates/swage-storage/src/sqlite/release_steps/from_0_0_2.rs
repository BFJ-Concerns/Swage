//! The step from the schema release 0.0.2 shipped, which 0.0.3 shipped
//! unchanged, to the release after them.
//!
//! Both releases stored the model chosen for a session as the person gave
//! it, a catalogue key or an alias, and looked the name up at each turn. The next
//! form stores the key alone (`sessions.selected_model_id`), and holds a
//! choice that named no one model in a column of its own
//! (`sessions.unmatched_model_choice`). Which model a name meant is in the
//! data root's configuration and not in the store, so the step reads it
//! there. A queued API request could also name an alias in
//! `turn_queue.requested_model`. Resolve that name independently of the
//! session selection before the queue starts admitting requests by key.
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

mod choice_audit;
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
    protecting_digests::take_again(conn, data_root)?;
    key_chosen_models(conn, data_root)
}

struct Chosen {
    session: String,
    scope: ScopeLocation,
    agent: String,
    choice: String,
    queued: Option<String>,
    run: Option<String>,
    run_models: Option<String>,
}

#[derive(Default)]
struct Catalogues(HashMap<(ScopeLocation, String), ResolvedConfig>);

impl Catalogues {
    fn get(
        &mut self,
        root: &dyn DataRoot,
        scope: ScopeLocation,
        agent: String,
    ) -> Result<&ResolvedConfig, Failure> {
        Ok(match self.0.entry((scope, agent)) {
            std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
            std::collections::hash_map::Entry::Vacant(unread) => {
                let (scope, agent) = unread.key();
                let config = root.catalogue_config(scope, agent).map_err(|why| {
                    Failure(format!("catalogue for {scope}, agent {agent}: {why}"))
                })?;
                unread.insert(config)
            }
        })
    }
}

fn key_chosen_models(conn: &Connection, data_root: &dyn DataRoot) -> Result<(), Failure> {
    let mut statement = conn.prepare(
        "WITH choices(session_id, choice, queued) AS (
             SELECT id, selected_model_id, NULL FROM sessions
             UNION ALL
             SELECT session_id, requested_model, id FROM turn_queue
         )
         SELECT s.id, topics.is_general, topics.slug, s.agent_id, c.choice, c.queued,
                r.id, r.models_json
         FROM choices c JOIN sessions s ON s.id = c.session_id
         JOIN topics ON topics.id = s.topic_id
         LEFT JOIN workflow_runs r ON c.queued IS NULL AND s.origin_kind = 'workflow_worker'
                                   AND r.id = s.origin_source_id
         WHERE trim(c.choice) <> ''
         ORDER BY s.id, c.queued",
    )?;
    let chosen = statement
        .query_map([], |row| {
            Ok(Chosen {
                session: row.get(0)?,
                scope: if row.get(1)? {
                    ScopeLocation::General
                } else {
                    ScopeLocation::topic(row.get::<_, String>(2)?)
                },
                agent: row.get(3)?,
                choice: row.get(4)?,
                queued: row.get(5)?,
                run: row.get(6)?,
                run_models: row.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut catalogues = Catalogues::default();
    let audit = choice_audit::Audit::default();
    for saved in chosen {
        // Workflow dispatch saved exact keys. Only a direct send could
        // have written an alias, and it used the worker's own catalogue.
        if let (Some(run), Some(models)) = (&saved.run, &saved.run_models) {
            let captured = workflow_catalogue(conn, models)
                .map_err(|why| Failure(format!("workflow run {run}: {}", why.0)))?;
            if let Some((scope, agent)) = captured {
                let config = catalogues
                    .get(data_root, scope, agent)
                    .map_err(|why| Failure(format!("workflow run {run}: {}", why.0)))?;
                if exact_key(config, &saved.choice) {
                    continue;
                }
            }
        }
        let config = catalogues.get(data_root, saved.scope.clone(), saved.agent.clone())?;
        let (key, summary) = match named(config, &saved.choice)? {
            Named::Key(key) if key == saved.choice => continue,
            Named::Key(key) => (Some(key), "model alias carried as its catalogue key"),
            Named::NoOneModel(why) => (None, why),
        };
        if let Some(id) = &saved.queued {
            // Keep an unresolved request explicit so admission refuses it.
            // NULL would silently give it the conversation's model.
            let Some(key) = key else { continue };
            conn.execute(
                "UPDATE turn_queue SET requested_model = ?2 WHERE id = ?1",
                params![id, key],
            )?;
        } else {
            conn.execute(
                "UPDATE sessions SET selected_model_id = ?2, unmatched_model_choice = ?3 WHERE id = ?1",
                params![saved.session, key, key.is_none().then_some(&saved.choice)],
            )?;
        }
        audit.record(conn, data_root, &saved, key, summary)?;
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

/// A configured row owns its provider/model pair even under another
/// key. The release could not have generated a second key for that pair.
fn listing_candidates<'a>(
    config: &'a ResolvedConfig,
    choice: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    listing_key_readings(choice, &config.providers)
        .into_iter()
        .filter(|&(id, model)| {
            !config
                .models
                .every_row()
                .any(|(_, row)| !row.from_listing && row.provider_id == id && row.model_id == model)
        })
}

/// The served catalogue already contains every current listing key.
/// Only a withdrawn chat model can supply a further historical key.
fn exact_key(config: &ResolvedConfig, choice: &str) -> bool {
    let models = &config.models;
    models.entries.contains_key(choice)
        || (!models.withheld.contains_key(choice)
            && listing_candidates(config, choice).any(|(id, model)| {
                models
                    .listings
                    .for_provider(id, &config.providers.entries[id])
                    .and_then(|listing| listing.models.get(model))
                    .is_some_and(|row| row.missing && row.listed.answers_chat != Some(false))
            }))
}

fn named<'a>(config: &'a ResolvedConfig, choice: &'a str) -> Result<Named<'a>, Failure> {
    let models = &config.models;
    if exact_key(config, choice) {
        return Ok(Named::Key(choice));
    }
    let withheld = models.withheld.contains_key(choice);
    Ok(match models.lookup(choice) {
        Ok(Some(_))
            if !withheld
                && listing_candidates(config, choice).any(|(id, _)| {
                    models
                        .listings
                        .for_provider(id, &config.providers.entries[id])
                        .is_none()
                }) =>
        {
            return Err(Failure(
                "a saved model choice matches an alias but could be a listing key, and its provider's saved listing is missing. Choose an offered model by its exact key in the previous release or restore a matching saved listing before upgrading.".into(),
            ));
        }
        Ok(Some((key, _))) => Named::Key(key),
        Ok(None) if withheld => Named::Key(choice),
        Ok(None) => Named::NoOneModel("no model the session was offered had that name"),
        Err(_) => Named::NoOneModel("several models the session was offered had that name"),
    })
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
            config.providers.entries.insert("house".into(), provider);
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

    #[tokio::test(flavor = "multi_thread")]
    async fn direct_sends_to_workers_use_their_own_aliases_even_after_run_deletion() {
        for delete in ["", "DELETE FROM workflow_runs;"] {
            let rows = format!("{ROWS} {delete}");
            let (_directory, path) = made_by_release::store("0.0.3", &rows);
            let storage = SqliteStorage::open_in_data_root(&path, &AsReleaseLeftIt).unwrap();
            let result = storage
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT selected_model_id FROM sessions WHERE id='workflow-worker-alias'",
                        [],
                        |row| row.get::<_, Option<String>>(0),
                    )
                })
                .await
                .unwrap();
            assert_eq!(result.as_deref(), Some("house/small"));
        }
    }

    #[test]
    fn a_configured_pair_cannot_supply_a_listing_key() {
        let mut config = ResolvedConfig::default();
        let provider = ProviderEndpointConfig::default();
        config
            .providers
            .entries
            .insert("local".into(), provider.clone());
        config.models.entries.insert(
            "mine".into(),
            ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "chat".into(),
                aliases: vec!["local/chat".into()],
                ..Default::default()
            },
        );
        for listed in [false, true] {
            if listed {
                config.models.listings.follow(
                    "local",
                    &provider,
                    [("chat".into(), Default::default())],
                );
            }
            config.models.serve(&config.providers);
            assert!(
                matches!(
                    super::named(&config, "local/chat"),
                    Ok(super::Named::Key("mine"))
                ),
                "listed={listed}"
            );
        }
    }

    #[test]
    fn a_listing_row_that_answers_no_chat_cannot_claim_an_alias() {
        let mut config = ResolvedConfig::default();
        let provider = ProviderEndpointConfig::default();
        config
            .providers
            .entries
            .insert("local".into(), provider.clone());
        config.models.entries.insert(
            "mine".into(),
            ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "chat".into(),
                aliases: vec!["local/audio".into()],
                ..Default::default()
            },
        );
        config.models.listings.follow(
            "local",
            &provider,
            [(
                "audio".into(),
                swage_config::ListedCapabilities {
                    answers_chat: Some(false),
                    ..Default::default()
                },
            )],
        );
        config.models.serve(&config.providers);
        assert!(matches!(
            super::named(&config, "local/audio"),
            Ok(super::Named::Key("mine"))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_alias_uses_the_session_catalogue_without_pinning_the_session() {
        let rows = format!("{ROWS}
            UPDATE turn_queue SET requested_model = 'quick';
            INSERT INTO turn_queue (id, session_id, thread_id, seq, origin, content, created_at, attended, unattended_only, requested_model)
            VALUES ('queued-2', 'session-1', 'thread-1', 1, 'user', 'second', '2026-12-01T09:04:00Z', 0, 1, 'best');");
        let (_directory, path) = made_by_release::store("0.0.3", &rows);
        let storage = SqliteStorage::open_in_data_root(&path, &AsReleaseLeftIt).unwrap();
        let result = storage.with_conn(|conn| {
            conn.prepare(
                "SELECT requested_model, selected_model_id, json_extract(e.metadata_json, '$.saved_choice')
                 FROM turn_queue q JOIN sessions s ON s.id=q.session_id
                 LEFT JOIN audit_events e ON json_extract(e.metadata_json, '$.queued_id') = q.id
                 ORDER BY q.seq",
            )?.query_map([], |row| Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            )))?.collect::<Result<Vec<_>, _>>()
        }).await.unwrap();
        assert_eq!(
            result,
            [
                ("house/small".into(), None, Some("quick".into())),
                ("best".into(), None, None),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreadable_secret_withholds_both_names_without_losing_the_choice() {
        let rows = format!(
            "{ROWS}
            INSERT INTO secrets
                (id, name, material_kind, owner_kind, backend_kind, scope_kind,
                 reference, external_reference, metadata_json, status, created_at, updated_at)
            VALUES ('secret', 'example', 'provider_key', 'user', 'file', 'global',
                    'secret://example', NULL, '{{}}', 'active', 'now', 'now');"
        );
        let (_directory, path) = made_by_release::store("0.0.3", &rows);
        let storage = SqliteStorage::open_in_data_root(&path, &AsReleaseLeftIt).unwrap();
        let (choice, metadata) = storage
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT selected_model_id, e.metadata_json FROM sessions s
                 JOIN audit_events e ON e.session_id = s.id
                 WHERE s.id = 'by-alias' AND e.event_kind = 'model_choice_carried'",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
            })
            .await
            .unwrap();
        assert_eq!(choice, "house/small");
        let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(metadata["saved_choice"], "[REDACTED_SECRET]");
        assert_eq!(metadata["model_key"], "[REDACTED_SECRET]");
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
                config.models.listings.follow(
                    "house/sub",
                    &old_provider,
                    [("removed".into(), Default::default())],
                );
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
                        "SELECT session_id || ': ' || summary || ' / ' ||
                               json_extract(metadata_json, '$.source_schema') || ' / ' ||
                               json_extract(metadata_json, '$.saved_choice') || ' -> ' ||
                               coalesce(json_extract(metadata_json, '$.model_key'), '-')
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
                "workflow-worker-alias: house/small / -",
            ],
            "each session's key, then the choice set aside where it named no one model"
        );
        assert_eq!(
            recorded,
            [
                "by-alias: model alias carried as its catalogue key / 0.0.2 / quick -> house/small",
                "by-missing-listing: no model the session was offered had that name / 0.0.2 / codex/removed -> -",
                "by-no-name: no model the session was offered had that name / 0.0.2 / [REDACTED_SECRET] -> -",
                "by-shared-alias: several models the session was offered had that name / 0.0.2 / best -> -",
                "by-topic-alias: model alias carried as its catalogue key / 0.0.2 / quick -> alloys/assay",
                "workflow-worker-alias: model alias carried as its catalogue key / 0.0.2 / quick -> house/small",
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
