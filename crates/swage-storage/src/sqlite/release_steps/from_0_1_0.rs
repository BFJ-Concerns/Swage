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
    afterwards: KEEP_AGENTS_PLUGINS_FROM_THE_PERSONS_SECRETS,
    ..Step::BY_NAME
};

/// Record each secret that `agent` no longer owns, then take back, and
/// record, each grant an agent made of a secret that is the person's.
const KEEP_AGENTS_PLUGINS_FROM_THE_PERSONS_SECRETS: &str = "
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
";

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
}
