//! The step from the schema release 0.1.0 shipped to the release after it.
//!
//! 0.1.0 was the first release to let an agent store a secret, under the
//! owner `agent`, and grant one to a plugin. It also took `agent` as a label
//! from a client's request or an imported recovery bundle, and kept no mark
//! on a grant to say who made it. The next form reads the owner `agent` as
//! the gateway's own word that the value is an agent's, and keeps which
//! grants an agent made, so that a person's value never reaches a plugin an
//! agent chose. What 0.1.0 left unsaid is read from its audit trail, where a
//! change an agent made names the session it was made in and a person's names
//! none:
//!
//! - A secret labelled `agent` stays an agent's where an agent's call is on
//!   record as creating it and no one else is on record as rotating it.
//!   Otherwise it is carried as the person's.
//! - A grant is the person's where the last record of it is a person granting
//!   that secret, and otherwise an agent's. Every release has written a grant
//!   and its record in one transaction, and a record is deleted only with the
//!   session it names, so a grant whose own record is gone was made in a
//!   session since deleted, which makes it an agent's.
//! - An agent's grant of a secret that is the person's is taken back, as it
//!   is when a person gives an agent's secret a value.
//!
//! The first cannot be read from a missing record as the second can: a
//! secret's creation was recorded after it was stored, and an imported secret
//! has no such record.
//!
//! Each secret whose owner changes and each grant taken back is recorded. A
//! store carried from 0.0.8 or before takes this step too. It holds only a
//! person's creations and grants, so its secrets and grants are all carried
//! as the person's.
//!
//! 0.1.0 shipped the `project-docs` skill switched on. The next form ships
//! it off, with the other skills that serve people who keep a repository.
//! An install that has it on keeps it, by a row a person can switch off
//! again; one where a person has switched it keeps their choice.
//!
//! 0.1.0 kept everything about a model call in its `completion` audit
//! event, beside everything the call was sent. The next form keeps what a
//! list of model calls shows of each call in `model_calls`, so that a list
//! is read without the events. A carried store's calls are listed as they
//! were recorded: each `completion` event gives its row, with no purpose,
//! since 0.1.0 recorded none, and ended to the millisecond.
//!
//! A turn that ran in an installed program (Codex, Antigravity, Claude
//! Code) made model calls the gateway never saw, and the next form records
//! such a turn with an event of its own
//! ([`INSTALLED_PROGRAM_TURN_EVENT`](crate::INSTALLED_PROGRAM_TURN_EVENT)),
//! so that a list of a session's model calls can say they are missing from
//! it. 0.1.0 recorded no such event. What it did record is each call a
//! program reported, in the record of prompt-cache use, under an id that
//! is no `completion` event's: a carried turn with such a call gets its
//! event, naming the provider the call was recorded under. A carried turn
//! whose program reported no call is not known to have run in one.
//!
//! 0.1.0 also had a preset, `read_only`, that refused every change. In the
//! next form asking before changes is a setting of its own beside the preset,
//! so a `read_only` session is carried as a `workspace` one that asks: what
//! was refused waits for the person's yes, or is refused where nobody is
//! there to give it.

use super::{ColumnValue, Step};

pub(super) const STEP: Step = Step {
    values: &[
        ColumnValue {
            table: "sessions",
            column: "permission_preset",
            value: "CASE permission_preset WHEN 'read_only' THEN 'workspace'
                ELSE permission_preset END",
        },
        ColumnValue {
            table: "sessions",
            column: "ask_before_changes",
            value: "permission_preset IS 'read_only'",
        },
        ColumnValue {
            table: "secrets",
            column: "owner_kind",
            value: "CASE WHEN owner_kind <> 'agent' THEN owner_kind
                WHEN EXISTS (
                    SELECT 1 FROM previous.audit_events AS event
                    WHERE event.entity_kind = 'secret' AND event.entity_id = secrets.id
                      AND event.event_kind = 'created' AND event.session_id IS NOT NULL
                ) AND NOT EXISTS (
                    SELECT 1 FROM previous.audit_events AS event
                    WHERE event.entity_kind = 'secret' AND event.entity_id = secrets.id
                      AND event.event_kind = 'rotated' AND event.session_id IS NULL
                ) THEN 'agent'
                ELSE 'operator' END",
        },
        ColumnValue {
            table: "plugin_secret_grants",
            column: "made_by_agent",
            value: "COALESCE((
                SELECT event.session_id IS NOT NULL
                    OR json_extract(event.metadata_json, '$.secret_id')
                        IS NOT plugin_secret_grants.secret_id
                FROM previous.audit_events AS event
                WHERE event.entity_kind = 'plugin'
                  AND event.entity_id = plugin_secret_grants.plugin_name
                  AND event.event_kind IN ('secret_granted', 'secret_revoked')
                  AND json_extract(event.metadata_json, '$.revision')
                      = plugin_secret_grants.revision
                  AND json_extract(event.metadata_json, '$.declared_name')
                      = plugin_secret_grants.declared_name
                ORDER BY event.rowid DESC LIMIT 1
            ), 1)",
        },
    ],
    afterwards: AFTERWARDS,
    ..Step::BY_NAME
};

/// What the next form builds from several of 0.1.0's rows.
const AFTERWARDS: &str = concat!(
    // Record each secret that `agent` no longer owns, then take back, and
    // record, each grant an agent made of a secret that is the person's.
    "
    INSERT INTO audit_events
        (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
    SELECT 'secret-owner-carried-' || secrets.id, NULL, 'secret', secrets.id,
           'secret_owner_carried',
           'Recorded a secret as the person''s, since nothing shows its value is still an agent''s',
           json_object('carried_from', '0.1.0', 'reference', secrets.reference,
                       'previous_owner_kind', was.owner_kind, 'owner_kind', secrets.owner_kind),
           strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')
    FROM secrets JOIN previous.secrets AS was ON was.id = secrets.id
    WHERE was.owner_kind <> secrets.owner_kind;

    INSERT INTO audit_events
        (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
    SELECT 'secret-grant-carried-' || lower(hex(randomblob(16))), NULL, 'plugin',
           taken.plugin_name, 'secret_revoked',
           'Took back an agent''s grant of a secret that is the person''s',
           json_object('carried_from', '0.1.0', 'revision', taken.revision,
                       'declared_name', taken.declared_name,
                       'previous_secret_id', taken.secret_id, 'secret_id', NULL,
                       'source', 'upgrade'),
           strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')
    FROM plugin_secret_grants AS taken JOIN secrets ON secrets.id = taken.secret_id
    WHERE taken.made_by_agent = 1 AND secrets.owner_kind <> 'agent';

    DELETE FROM plugin_secret_grants
    WHERE made_by_agent = 1
      AND secret_id IN (SELECT id FROM secrets WHERE owner_kind <> 'agent');
",
    // List each model call from its `completion` event, then record each
    // turn a program reported a call of as having run in one.
    "
    INSERT INTO model_calls (
        event_id, session_id, ended_at, turn_id, purpose, model, outcome,
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
        cache_write_long_tokens, cache_verdict, cost_usd, duration_ms
    )
    SELECT id, session_id,
           strftime('%Y-%m-%dT%H:%M:%f', created_at) || '000Z',
           json_extract(metadata_json, '$.turn_id'),
           json_extract(metadata_json, '$.purpose'),
           COALESCE(json_extract(metadata_json, '$.model'), ''),
           COALESCE(json_extract(metadata_json, '$.outcome'), ''),
           json_extract(metadata_json, '$.input_tokens'),
           json_extract(metadata_json, '$.output_tokens'),
           json_extract(metadata_json, '$.prompt_cache.read_tokens'),
           json_extract(metadata_json, '$.prompt_cache.written_tokens'),
           json_extract(metadata_json, '$.prompt_cache.written_for_longer_tokens'),
           json_extract(metadata_json, '$.prompt_cache.verdict'),
           json_extract(metadata_json, '$.cost_usd'),
           json_extract(metadata_json, '$.duration_ms')
      FROM audit_events
     WHERE event_kind = 'completion'
     ORDER BY rowid;

    INSERT INTO audit_events (
        id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
    )
    SELECT lower(printf('%s-%s-4%s-8%s-%s',
                        hex(randomblob(4)), hex(randomblob(2)),
                        substr(hex(randomblob(2)), 2), substr(hex(randomblob(2)), 2),
                        hex(randomblob(6)))),
           reported.session_id, 'turn', reported.turn_id, 'installed_program_turn',
           'The turn ran in a program installed on this machine, which sent its own requests to its model: the gateway recorded no model call of it',
           json_object('provider_id', MIN(reported.provider_id)),
           MIN(reported.observed_at)
      FROM prompt_cache_observations AS reported
     WHERE reported.turn_id IS NOT NULL
       AND reported.session_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM audit_events AS completion
                        WHERE completion.id = reported.call_id)
     GROUP BY reported.session_id, reported.turn_id;
",
    // Keep on the skill 0.1.0 had on that the next form ships off.
    "
    INSERT INTO skill_switches (skill_name, switched_on, changed_at)
    SELECT 'project-docs', 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE NOT EXISTS (SELECT 1 FROM skill_switches WHERE skill_name = 'project-docs');
",
);

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{CARRIED, NoDataRoot, made_by_release};
    use crate::sqlite::carry;

    /// A 0.1.0 store with a conversation, a plugin and whatever `rows` adds.
    fn store(rows: &str) -> String {
        format!(
            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
             VALUES ('session', 'topic', 'gateway', 'now', 'now'),
                    ('deleted', 'topic', 'gateway', 'now', 'now');
             INSERT INTO plugin_revisions (id, plugin_name, revision, version, description, manifest,
                                           installed_from, provenance, install_dir, installed_at, active)
             VALUES ('greeter-1', 'greeter', 1, '1', '', '', '', 'installed', '', 'now', 1);
             {rows}
             DELETE FROM sessions WHERE id = 'deleted';"
        )
    }

    fn secret(id: &str, owner: &str) -> String {
        format!(
            "INSERT INTO secrets (id, name, material_kind, owner_kind, backend_kind, scope_kind,
                                  reference, metadata_json, status, created_at, updated_at)
             VALUES ('{id}', '{id}', 'token', '{owner}', 'managed', 'global',
                     'secret://managed/{id}', '{{}}', 'active', 'now', 'now');"
        )
    }

    /// The record of a change to the secret `id`: an agent's where it was
    /// made in a session, and the person's in none.
    fn secret_event(id: &str, kind: &str, session: Option<&str>) -> String {
        event("secret", id, kind, session, "{}")
    }

    fn event(entity: &str, id: &str, kind: &str, session: Option<&str>, metadata: &str) -> String {
        let session = session.map_or("NULL".to_owned(), |session| format!("'{session}'"));
        format!(
            "INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                       summary, metadata_json, created_at)
             VALUES (lower(hex(randomblob(16))), {session}, '{entity}', '{id}', '{kind}', '',
                     '{metadata}', 'now');"
        )
    }

    /// The record of `name` being granted `secret`, or of its grant being
    /// taken away where there is none.
    fn grant_event(name: &str, secret: Option<&str>, session: Option<&str>) -> String {
        let kind = secret.map_or("secret_revoked", |_| "secret_granted");
        let secret = secret.map_or("null".to_owned(), |secret| format!("\"{secret}\""));
        event(
            "plugin",
            "greeter",
            kind,
            session,
            &format!(r#"{{"revision":1,"declared_name":"{name}","secret_id":{secret}}}"#),
        )
    }

    fn grant(name: &str, secret: &str) -> String {
        format!(
            "INSERT INTO plugin_secret_grants (plugin_name, revision, declared_name, secret_id)
             VALUES ('greeter', 1, '{name}', '{secret}');"
        )
    }

    fn carried(version: &str, rows: &str) -> (tempfile::TempDir, Connection) {
        let (directory, path) = made_by_release::store(version, &store(rows));
        let from = CARRIED
            .iter()
            .position(|release| release.version == version)
            .unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let store = Connection::open(path).unwrap();
        (directory, store)
    }

    fn owner(store: &Connection, id: &str) -> String {
        store
            .query_row(
                "SELECT owner_kind FROM secrets WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Each grant left, as the declared name, its secret and whether it is
    /// an agent's.
    fn grants(store: &Connection) -> Vec<(String, String, bool)> {
        store
            .prepare(
                "SELECT declared_name, secret_id, made_by_agent FROM plugin_secret_grants
                 ORDER BY declared_name",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// What the step recorded, as each record's kind and what it is of.
    fn recorded(store: &Connection) -> Vec<(String, String)> {
        store
            .prepare(
                "SELECT event_kind, COALESCE(json_extract(metadata_json, '$.declared_name'), entity_id)
                 FROM audit_events
                 WHERE json_extract(metadata_json, '$.carried_from') = '0.1.0' ORDER BY rowid",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn a_read_only_session_becomes_a_workspace_one_that_asks_before_changes() {
        let session = |id: &str, preset: &str| {
            format!(
                "INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at,
                                       permission_preset)
                 VALUES ('{id}', 'topic', 'gateway', 'now', 'now', {preset});"
            )
        };
        let rows = [
            session("read-only", "'read_only'"),
            session("workspace", "'workspace'"),
            session("unrestricted", "'unrestricted'"),
            session("unsettled", "NULL"),
        ]
        .concat();
        for version in ["0.0.8", "0.1.0"] {
            let (_directory, store) = carried(version, &rows);
            for (id, expected) in [
                ("read-only", (Some("workspace"), true)),
                ("workspace", (Some("workspace"), false)),
                ("unrestricted", (Some("unrestricted"), false)),
                ("unsettled", (None, false)),
            ] {
                let kept: (Option<String>, bool) = store
                    .query_row(
                        "SELECT permission_preset, ask_before_changes FROM sessions WHERE id = ?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!((kept.0.as_deref(), kept.1), expected, "{version}: {id}");
            }
        }
    }

    #[test]
    fn a_secret_stays_an_agents_only_where_the_records_show_its_value_is_one() {
        let agent = Some("session");
        let rows = [
            secret("stored", "agent"),
            secret_event("stored", "created", agent),
            secret("rotated-by-agent", "agent"),
            secret_event("rotated-by-agent", "created", agent),
            secret_event("rotated-by-agent", "rotated", agent),
            secret("revoked-by-person", "agent"),
            secret_event("revoked-by-person", "created", agent),
            secret_event("revoked-by-person", "revoked", None),
            secret("rotated-by-person", "agent"),
            secret_event("rotated-by-person", "created", agent),
            secret_event("rotated-by-person", "rotated", None),
            secret_event("rotated-by-person", "rotated", agent),
            secret("labelled", "agent"),
            secret_event("labelled", "created", None),
            secret("labelled-then-rotated", "agent"),
            secret_event("labelled-then-rotated", "created", None),
            secret_event("labelled-then-rotated", "rotated", agent),
            secret("imported", "agent"),
            secret("session-deleted", "agent"),
            secret_event("session-deleted", "created", Some("deleted")),
            secret("service", "service"),
            secret_event("service", "created", None),
        ]
        .concat();
        let (_directory, store) = carried("0.1.0", &rows);
        for (id, expected) in [
            ("stored", "agent"),
            ("rotated-by-agent", "agent"),
            ("revoked-by-person", "agent"),
            ("rotated-by-person", "operator"),
            ("labelled", "operator"),
            ("labelled-then-rotated", "operator"),
            ("imported", "operator"),
            ("session-deleted", "operator"),
            ("service", "service"),
        ] {
            assert_eq!(owner(&store, id), expected, "{id}");
        }
        let mut of: Vec<String> = recorded(&store)
            .into_iter()
            .map(|(kind, id)| {
                assert_eq!(kind, "secret_owner_carried");
                id
            })
            .collect();
        of.sort();
        assert_eq!(
            of,
            [
                "imported",
                "labelled",
                "labelled-then-rotated",
                "rotated-by-person",
                "session-deleted"
            ]
        );
    }

    #[test]
    fn a_grant_is_an_agents_unless_its_last_record_is_the_persons() {
        let agent = Some("session");
        let deleted = Some("deleted");
        let rows = [
            secret("agents", "agent"),
            secret_event("agents", "created", agent),
            secret("other", "agent"),
            secret_event("other", "created", agent),
            grant("by-agent", "agents"),
            grant_event("by-agent", Some("agents"), agent),
            grant("by-person", "agents"),
            grant_event("by-person", Some("agents"), agent),
            grant_event("by-person", None, None),
            grant_event("by-person", Some("agents"), None),
            grant("by-agent-after-person", "agents"),
            grant_event("by-agent-after-person", Some("other"), None),
            grant_event("by-agent-after-person", Some("agents"), agent),
            grant("session-deleted", "agents"),
            grant_event("session-deleted", Some("agents"), deleted),
            grant("session-deleted-after-person", "agents"),
            grant_event("session-deleted-after-person", Some("other"), None),
            grant_event("session-deleted-after-person", Some("agents"), deleted),
            grant("session-deleted-after-revoke", "agents"),
            grant_event("session-deleted-after-revoke", None, None),
            grant_event("session-deleted-after-revoke", Some("agents"), deleted),
        ]
        .concat();
        let (_directory, store) = carried("0.1.0", &rows);
        assert_eq!(
            grants(&store),
            [
                ("by-agent", true),
                ("by-agent-after-person", true),
                ("by-person", false),
                ("session-deleted", true),
                ("session-deleted-after-person", true),
                ("session-deleted-after-revoke", true),
            ]
            .map(|(name, by_agent)| (name.to_owned(), "agents".to_owned(), by_agent))
        );
        assert!(recorded(&store).is_empty(), "nothing was taken back");
    }

    #[test]
    fn no_plugin_an_agent_chose_reads_a_persons_secret_after_the_carry() {
        let agent = Some("session");
        let rows = [
            // 0.1.0 gave the secret to the operator with the person's value,
            // and left the agent's grant of it.
            secret("replaced", "operator"),
            secret_event("replaced", "created", agent),
            secret_event("replaced", "rotated", None),
            grant("agents-choice", "replaced"),
            grant_event("agents-choice", Some("replaced"), agent),
            grant("forgotten-choice", "replaced"),
            grant_event("forgotten-choice", Some("replaced"), Some("deleted")),
            grant("persons-choice", "replaced"),
            grant_event("persons-choice", Some("replaced"), None),
            // The person's by the step's own reading, not by its label.
            secret("labelled", "agent"),
            secret_event("labelled", "created", None),
            grant("labelled-choice", "labelled"),
            grant_event("labelled-choice", Some("labelled"), agent),
        ]
        .concat();
        let (_directory, store) = carried("0.1.0", &rows);
        assert_eq!(
            grants(&store),
            [("persons-choice".to_owned(), "replaced".to_owned(), false)]
        );
        let mut taken_back = recorded(&store);
        taken_back.sort();
        assert_eq!(
            taken_back,
            [
                ("secret_owner_carried", "labelled"),
                ("secret_revoked", "agents-choice"),
                ("secret_revoked", "forgotten-choice"),
                ("secret_revoked", "labelled-choice"),
            ]
            .map(|(kind, of)| (kind.to_owned(), of.to_owned()))
        );
    }

    /// 0.0.8 let no agent store or grant a secret, and took `agent` as a
    /// label like any other.
    #[test]
    fn a_0_0_8_stores_secrets_and_grants_are_carried_as_the_persons() {
        let rows = [
            secret("labelled", "agent"),
            secret_event("labelled", "created", None),
            grant("token", "labelled"),
            grant_event("token", Some("labelled"), None),
        ]
        .concat();
        let (_directory, store) = carried("0.0.8", &rows);
        assert_eq!(owner(&store, "labelled"), "operator");
        assert_eq!(
            grants(&store),
            [("token".to_owned(), "labelled".to_owned(), false)]
        );
    }

    /// Whether the carried store has a row for the skill, and what it says.
    fn project_docs(store: &Connection) -> Option<bool> {
        store
            .query_row(
                "SELECT switched_on FROM skill_switches WHERE skill_name = 'project-docs'",
                [],
                |row| row.get(0),
            )
            .ok()
    }

    #[test]
    fn a_carried_install_keeps_project_docs_as_it_had_it() {
        for version in ["0.0.8", "0.1.0"] {
            let (_directory, store) = carried(version, "");
            assert_eq!(project_docs(&store), Some(true), "{version} had it on");
        }
        let switched_off = "INSERT INTO skill_switches (skill_name, switched_on, changed_at)
             VALUES ('project-docs', 0, 'then');";
        let (_directory, store) = carried("0.1.0", switched_off);
        assert_eq!(
            project_docs(&store),
            Some(false),
            "a person's choice stands"
        );
    }
}

#[cfg(test)]
mod model_call_tests {
    use uuid::Uuid;

    use super::super::super::SqliteStorage;
    use super::super::{NoDataRoot, made_by_release};
    use crate::store::AuditStore;
    use crate::{ModelCallFilter, ProgramTurnCalls};

    const SESSION: &str = "5f0c5b0e-6a55-4a0e-9d5e-0c1f5a0e7a11";
    const TURN: &str = "0d1c7c0a-1a0b-4c6e-8f43-5b2f6d1e9a22";
    const PROGRAM_TURN: &str = "7a8b9c0d-2b1c-4d7f-9a54-6c3a7e2f0b33";

    /// A store as 0.1.0 left it: a conversation with two calls the gateway
    /// made, one in a turn and one that failed with nothing reported, and a
    /// turn that ran in an installed program, which reported two calls.
    fn carried() -> (tempfile::TempDir, std::path::PathBuf) {
        made_by_release::store(
            "0.1.0",
            &format!(
                r#"INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                   VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
                   INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                   VALUES ('{SESSION}', 'topic', 'gateway', 'now', 'now');
                   INSERT INTO audit_events
                       (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
                   VALUES
                       ('served', '{SESSION}', 'completion', 'served', 'completion', 'completion m finished',
                        '{{"model":"m","turn_id":"{TURN}","outcome":"finished","input_tokens":1000,
                           "output_tokens":50,"cost_usd":0.25,"duration_ms":1200,
                           "prompt_cache":{{"verdict":"served","read_tokens":900,"written_tokens":100,
                                            "written_for_longer_tokens":40}},
                           "request":{{"body":"everything the call was sent"}}}}',
                        '2026-12-20T10:00:00.123456789+00:00'),
                       ('failed', NULL, 'completion', 'failed', 'completion', 'completion m failed',
                        '{{"model":"m","turn_id":null,"outcome":"failed","input_tokens":null,
                           "output_tokens":null,"cost_usd":null,"duration_ms":7,"prompt_cache":null}}',
                        '2026-12-20T10:00:01+00:00'),
                       ('another-kind', '{SESSION}', 'turn', '{TURN}', 'turn_state_changed', 'changed', '{{}}',
                        '2026-12-20T10:00:02+00:00');
                   INSERT INTO prompt_cache_observations
                       (call_id, observed_at, provider_id, model, session_id, turn_id, input_tokens,
                        cache_read_tokens, verdict)
                   VALUES
                       ('served', '2026-12-20T10:00:00.123456Z', 'anthropic', 'm', '{SESSION}', '{TURN}',
                        1000, 900, 'served'),
                       ('8d3f0f6e-0000-4000-8000-000000000001', '2026-12-20T11:00:00.000000Z', 'codex',
                        'gpt', '{SESSION}', '{PROGRAM_TURN}', 4000, 3000, 'served'),
                       ('8d3f0f6e-0000-4000-8000-000000000002', '2026-12-20T11:00:05.000000Z', 'codex',
                        'gpt', '{SESSION}', '{PROGRAM_TURN}', 5000, NULL, 'unreported');"#
            ),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_carried_stores_model_calls_are_listed_as_they_were_recorded() {
        let (_directory, path) = carried();
        let store = SqliteStorage::open_in_data_root(&path, &NoDataRoot).unwrap();
        let session: Uuid = SESSION.parse().unwrap();

        let of_session = store
            .list_model_calls(ModelCallFilter {
                sessions: Some(vec![session]),
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(of_session.calls.len(), 1);
        let served = &of_session.calls[0];
        assert_eq!(served.id, "served");
        assert_eq!(
            served.ended_at.to_rfc3339(),
            "2026-12-20T10:00:00.123+00:00"
        );
        assert_eq!(served.session_id, Some(session));
        assert_eq!(served.call.turn_id, Some(TURN.parse().unwrap()));
        assert_eq!(served.call.purpose, None, "0.1.0 recorded no purpose");
        assert_eq!(served.call.model, "m");
        assert_eq!(served.call.outcome, "finished");
        assert_eq!(served.call.input_tokens, Some(1000));
        assert_eq!(served.call.output_tokens, Some(50));
        assert_eq!(served.call.cache_read_tokens, Some(900));
        assert_eq!(served.call.cache_write_tokens, Some(100));
        assert_eq!(served.call.cache_write_long_tokens, Some(40));
        assert_eq!(
            served.call.cache_verdict,
            Some(swage_protocol::hosting::PromptCacheVerdict::Served)
        );
        assert_eq!(served.call.cost_usd, Some(0.25));
        assert_eq!(served.call.duration_ms, Some(1200));
        assert_eq!(of_session.totals.calls, 1);
        assert_eq!(of_session.totals.input_tokens, 1000);

        let of_none = store
            .list_model_calls(ModelCallFilter {
                sessions: None,
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(of_none.calls.len(), 1);
        let failed = &of_none.calls[0];
        assert_eq!(failed.id, "failed");
        assert_eq!(failed.call.outcome, "failed");
        assert_eq!(failed.call.input_tokens, None);
        assert_eq!(failed.call.cache_verdict, None);
        assert_eq!(failed.call.duration_ms, Some(7));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_carried_turn_whose_program_reported_calls_is_known_to_have_run_in_one() {
        let (_directory, path) = carried();
        let store = SqliteStorage::open_in_data_root(&path, &NoDataRoot).unwrap();
        let session: Uuid = SESSION.parse().unwrap();

        assert_eq!(
            store.list_program_turn_calls(vec![session]).await.unwrap(),
            [ProgramTurnCalls {
                program: None,
                provider_id: Some("codex".into()),
                turns: 1,
                reported_calls: 2,
                input_tokens: Some(9000),
                output_tokens: None,
                output_turns: 0,
                cache_read_tokens: Some(3000),
                cache_write_tokens: None,
            }]
        );
        let events = store.list_audit_events_by_session(session).await.unwrap();
        let ran: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == crate::INSTALLED_PROGRAM_TURN_EVENT)
            .collect();
        assert_eq!(ran.len(), 1, "the turn the gateway called for has none");
        assert_eq!(ran[0].entity_kind, "turn");
        assert_eq!(ran[0].entity_id, PROGRAM_TURN);
        assert!(ran[0].id.parse::<Uuid>().is_ok());
        assert_eq!(
            ran[0].created_at.to_rfc3339(),
            "2026-12-20T11:00:00+00:00",
            "recorded as of the first call the program reported"
        );
    }
}
