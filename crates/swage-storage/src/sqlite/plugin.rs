//! SQLite implementation of the plugin install record: revisions and
//! enablement per scope.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;
use swage_protocol::client::plugin::{PluginInstallEnablement, PluginSettingsSection};

use crate::model::{
    AGENT_OWNER, NewAuditEvent, NewPluginRevision, PluginEnablementRecord, PluginRevisionRecord,
    PluginSecretDeclaration, PluginSecretGrant, PluginSecretGrantChange, PluginSettingsRecord,
    SecretChangeMaker, SecretRecord, plugin_settings_audit_state,
};
use crate::sqlite::SqliteStorage;
use crate::store::PluginStore;

/// The enablement row's scope for the install itself; a topic's scope is its
/// id.
const INSTALL_SCOPE: &str = "install";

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

fn parse_json(s: &str) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(s).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

const REVISION_COLUMNS: &str = "id, plugin_name, revision, version, description, manifest, \
     installed_from, install_dir, installed_at, active, provenance, removed";

fn row_to_revision(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginRevisionRecord> {
    let id: String = row.get(0)?;
    let revision: i64 = row.get(2)?;
    let manifest: String = row.get(5)?;
    let installed_at: String = row.get(8)?;
    let active: i64 = row.get(9)?;
    Ok(PluginRevisionRecord {
        id: parse_uuid(&id)?,
        plugin_name: row.get(1)?,
        revision: u32::try_from(revision).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        version: row.get(3)?,
        description: row.get(4)?,
        manifest: parse_json(&manifest)?,
        installed_from: row.get(6)?,
        provenance: row.get(10)?,
        install_dir: row.get(7)?,
        installed_at: parse_dt(&installed_at)?,
        active: active == 1,
        removed: row.get(11)?,
    })
}

fn row_to_enablement(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginEnablementRecord> {
    let scope: String = row.get(1)?;
    let enabled: i64 = row.get(2)?;
    let changed_at: String = row.get(3)?;
    Ok(PluginEnablementRecord {
        plugin_name: row.get(0)?,
        topic_id: if scope == INSTALL_SCOPE {
            None
        } else {
            Some(parse_uuid(&scope)?)
        },
        enabled: enabled == 1,
        changed_at: parse_dt(&changed_at)?,
    })
}

fn row_to_settings(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginSettingsRecord> {
    let revision: i64 = row.get(4)?;
    let values: String = row.get(5)?;
    let changed_at: String = row.get(6)?;
    Ok(PluginSettingsRecord {
        plugin_name: row.get(0)?,
        section: row.get(1)?,
        dimension: row.get(2)?,
        target_key: row.get(3)?,
        revision: u32::try_from(revision).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        values: parse_json(&values)?,
        changed_at: parse_dt(&changed_at)?,
    })
}

fn scope_key(topic_id: Option<Uuid>) -> String {
    topic_id.map_or_else(|| INSTALL_SCOPE.to_owned(), |id| id.to_string())
}

/// Join a grant against its serving revision and an eligible inventory entry.
/// Provider wrappers serve only through placement. Other plugin functions
/// require their install or topic enablement to be live when a secret is read.
const SERVING_SECRET: &str = "FROM plugin_secret_grants g
     JOIN plugin_revisions r ON r.plugin_name = g.plugin_name AND r.revision = g.revision
     JOIN secrets s ON s.id = g.secret_id
     WHERE g.plugin_name = ?1 AND g.revision = ?2 AND g.declared_name = ?3 AND r.active = 1
     AND s.status = 'active' AND s.ended_at IS NULL AND
         (s.scope_kind = 'global' OR (s.scope_kind = 'plugin' AND s.scope_id = g.plugin_name))
     AND (?4 IS NULL OR EXISTS (SELECT 1 FROM sessions WHERE id = ?4))
     AND (json_array_length(r.manifest, '$.provides.provider_wrappers') > 0
          OR COALESCE(
             (SELECT enabled FROM plugin_enablement WHERE plugin_name = g.plugin_name
              AND scope = (SELECT topic_id FROM sessions WHERE id = ?4)),
             (SELECT enabled FROM plugin_enablement WHERE plugin_name = g.plugin_name
              AND scope = 'install'),
             0) = 1)";

#[derive(Clone, Copy)]
enum EnablementScope {
    Install,
    General(Uuid),
    Topic(Uuid),
}

impl EnablementScope {
    fn read(conn: &rusqlite::Connection, topic_id: Option<Uuid>) -> rusqlite::Result<Self> {
        let Some(id) = topic_id else {
            return Ok(Self::Install);
        };
        let general: bool = conn.query_row(
            "SELECT is_general FROM topics WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )?;
        Ok(if general {
            Self::General(id)
        } else {
            Self::Topic(id)
        })
    }

    fn change(self, prior: Option<bool>, enabled: Option<bool>) -> serde_json::Value {
        let (scope, topic_id, label) = match self {
            Self::Install => ("install", None, "Enabled for the install"),
            Self::General(id) => ("general", Some(id), "Enabled in the general scope"),
            Self::Topic(id) => ("topic", Some(id), "Enabled in this topic"),
        };
        serde_json::json!({
            "scope": scope, "topic_id": topic_id, "label": label,
            "prior_enabled": prior, "enabled": enabled,
        })
    }

    fn description(self) -> String {
        match self {
            Self::Install => "the install".to_owned(),
            Self::General(_) => "the general scope".to_owned(),
            Self::Topic(id) => format!("topic {id}"),
        }
    }
}

/// Remove a deleted topic's explicit decisions and record what each held.
pub(super) fn clear_topic_enablement(
    conn: &rusqlite::Transaction<'_>,
    topic_id: Uuid,
) -> rusqlite::Result<()> {
    let mut delete = conn
        .prepare("DELETE FROM plugin_enablement WHERE scope = ?1 RETURNING plugin_name, enabled")?;
    let mut removed = delete
        .query_map([topic_id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    removed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (plugin_name, enabled) in removed {
        super::audit::insert_audit_event(
            conn,
            NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "plugin".into(),
                entity_id: plugin_name.clone(),
                event_kind: "plugin_enablement_cleared".into(),
                summary: format!(
                    "Cleared plugin {plugin_name} enablement for deleted topic {topic_id}"
                ),
                metadata: serde_json::json!({
                    "enablement_changes": [EnablementScope::Topic(topic_id).change(Some(enabled), None)],
                }),
            },
        )?;
    }
    Ok(())
}

fn removed_enablement(
    conn: &rusqlite::Connection,
    name: &str,
) -> rusqlite::Result<Vec<serde_json::Value>> {
    let mut query = conn.prepare(
        "SELECT scope, enabled FROM plugin_enablement WHERE plugin_name = ?1 ORDER BY scope",
    )?;
    query
        .query_map([name], |row| {
            let scope: String = row.get(0)?;
            let enabled: bool = row.get(1)?;
            let scope = if scope == INSTALL_SCOPE {
                EnablementScope::Install
            } else {
                let id = parse_uuid(&scope)?;
                // A row saved before topic deletion cleared enablement can
                // still identify its deleted topic.
                match EnablementScope::read(conn, Some(id)) {
                    Err(rusqlite::Error::QueryReturnedNoRows) => EnablementScope::Topic(id),
                    result => result?,
                }
            };
            Ok(scope.change(Some(enabled), None))
        })?
        .collect()
}

fn write_enablement(
    conn: &rusqlite::Connection,
    plugin_name: &str,
    topic_id: Option<Uuid>,
    enabled: bool,
    session_id: Option<Uuid>,
) -> rusqlite::Result<(PluginEnablementRecord, NewAuditEvent)> {
    let audit_scope = EnablementScope::read(conn, topic_id)?;
    let scope = scope_key(topic_id);
    let prior: Option<bool> = conn
        .query_row(
            "SELECT enabled FROM plugin_enablement WHERE plugin_name = ?1 AND scope = ?2",
            params![plugin_name, scope],
            |row| row.get(0),
        )
        .optional()?;
    let changed_at = Utc::now();
    conn.execute(
        "INSERT INTO plugin_enablement (plugin_name, scope, enabled, changed_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (plugin_name, scope)
         DO UPDATE SET enabled = excluded.enabled, changed_at = excluded.changed_at",
        params![plugin_name, scope, enabled, changed_at.to_rfc3339()],
    )?;
    let decision = PluginEnablementRecord {
        plugin_name: plugin_name.into(),
        topic_id,
        enabled,
        changed_at,
    };
    let event = NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id,
        entity_kind: "plugin".into(),
        entity_id: plugin_name.into(),
        event_kind: if enabled {
            "plugin_enabled"
        } else {
            "plugin_disabled"
        }
        .into(),
        summary: format!(
            "{} plugin {plugin_name} for {}",
            if enabled { "Enabled" } else { "Disabled" },
            audit_scope.description(),
        ),
        metadata: serde_json::json!({
            "enablement_changes": [audit_scope.change(prior, Some(enabled))],
        }),
    };
    Ok((decision, event))
}

fn removed_settings(
    conn: &rusqlite::Connection,
    name: &str,
    latest_revision: u32,
) -> rusqlite::Result<Vec<serde_json::Value>> {
    let mut query = conn.prepare(
        "SELECT s.plugin_name, s.section, s.dimension, s.target_key, s.revision, s.setting_values,
                s.changed_at, current_revision.manifest, original.manifest
         FROM plugin_settings s
         JOIN plugin_revisions current_revision
             ON current_revision.plugin_name = s.plugin_name AND current_revision.revision = ?2
         LEFT JOIN plugin_revisions original ON original.plugin_name = s.plugin_name AND original.revision = s.revision
         WHERE s.plugin_name = ?1 ORDER BY s.section, s.dimension, s.target_key",
    )?;
    query
        .query_map(params![name, latest_revision], |row| {
            let setting = row_to_settings(row)?;
            let current = parse_json(&row.get::<_, String>(7)?)?;
            let original = row
                .get::<_, Option<String>>(8)?
                .as_deref()
                .map(parse_json)
                .transpose()?;
            let section = |manifest: &serde_json::Value| {
                manifest["provides"]["settings_sections"]
                    .as_array()?
                    .iter()
                    .find(|section| section["name"].as_str() == Some(setting.section.as_str()))
                    .and_then(|section| {
                        serde_json::from_value::<PluginSettingsSection>(section.clone()).ok()
                    })
            };
            let original = original.as_ref().and_then(section);
            let target = (!setting.dimension.is_empty())
                .then_some((setting.dimension.as_str(), setting.target_key.as_str()));
            let mut declaration = section(&current)
                .filter(|section| {
                    target.is_none_or(|(dimension, _)| {
                        section
                            .varies_by
                            .is_some_and(|varies_by| varies_by.as_str() == dimension)
                    })
                })
                .or_else(|| original.clone());
            if let Some(declaration) = &mut declaration
                && let Some(original) = original
                && let Some(values) = setting.values.as_object()
            {
                for (name, field) in original.fields {
                    let Some(value) = values.get(&name) else {
                        continue;
                    };
                    // Settings only displays saved values of the declared kind.
                    let kind = serde_json::from_value::<
                        swage_protocol::client::plugin::PluginSettingValue,
                    >(value.clone())
                    .ok()
                    .map(|value| value.kind());
                    if declaration
                        .fields
                        .get(&name)
                        .is_none_or(|current| Some(current.default.kind()) != kind)
                    {
                        declaration.fields.insert(name, field);
                    }
                }
            }
            Ok(plugin_settings_audit_state(
                &setting.section,
                declaration.as_ref(),
                &setting.values,
                setting.revision,
                target,
                if target.is_some() {
                    "override"
                } else {
                    "saved"
                },
            ))
        })?
        .collect()
}

/// The record of one change to what `declared` is granted.
fn grant_event(
    declared: &PluginSecretDeclaration,
    kind: &str,
    summary: &str,
    previous: Option<Uuid>,
    granted: Option<Uuid>,
    maker: SecretChangeMaker<'_>,
) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: maker.session_id,
        entity_kind: "plugin".into(),
        entity_id: declared.plugin_name.clone(),
        event_kind: kind.into(),
        summary: summary.into(),
        metadata: serde_json::json!({
            "revision": declared.revision,
            "declared_name": declared.name,
            "previous_secret_id": previous,
            "secret_id": granted,
            "source": maker.source,
        }),
    }
}

/// Remove every grant an agent made of the secret `id`, recording each as
/// taken back by `maker`, whose change made the secret the person's.
pub(super) fn take_back_agents_grants(
    conn: &rusqlite::Connection,
    id: Uuid,
    maker: SecretChangeMaker<'_>,
) -> rusqlite::Result<()> {
    take_back_grants(
        conn,
        id,
        "made_by_agent = 1",
        "Took back an agent's grant of a secret that is now the person's",
        maker,
    )
}

/// Remove every grant of the secret `id`, whoever made it, recording each as
/// taken back by `maker`, who is removing the secret.
pub(super) fn take_back_every_grant(
    conn: &rusqlite::Connection,
    id: Uuid,
    maker: SecretChangeMaker<'_>,
) -> rusqlite::Result<()> {
    take_back_grants(
        conn,
        id,
        "TRUE",
        "Took back a grant of a secret that was removed",
        maker,
    )
}

fn take_back_grants(
    conn: &rusqlite::Connection,
    id: Uuid,
    which: &str,
    summary: &str,
    maker: SecretChangeMaker<'_>,
) -> rusqlite::Result<()> {
    let taken_back = conn
        .prepare(&format!(
            "DELETE FROM plugin_secret_grants WHERE secret_id = ?1 AND {which}
             RETURNING plugin_name, revision, declared_name"
        ))?
        .query_map([id.to_string()], |row| {
            Ok(PluginSecretDeclaration {
                plugin_name: row.get(0)?,
                revision: row.get(1)?,
                name: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for declared in &taken_back {
        super::audit::insert_audit_event(
            conn,
            grant_event(declared, "secret_revoked", summary, Some(id), None, maker),
        )?;
    }
    Ok(())
}

#[async_trait]
impl PluginStore for SqliteStorage {
    async fn record_plugin_revision(
        &self,
        revision: NewPluginRevision,
        enable: PluginInstallEnablement,
        session_id: Option<Uuid>,
    ) -> Result<PluginRevisionRecord, StorageError> {
        let id = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            transaction.execute(
                "UPDATE plugin_revisions SET active = 0 WHERE plugin_name = ?1 AND active = 1",
                params![revision.plugin_name],
            )?;
            transaction.execute(
                "INSERT INTO plugin_revisions (id, plugin_name, revision, version, description, \
                 manifest, installed_from, install_dir, installed_at, active, provenance)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10)",
                params![
                    id.to_string(),
                    revision.plugin_name,
                    i64::from(revision.revision),
                    revision.version,
                    revision.description,
                    revision.manifest.to_string(),
                    revision.installed_from,
                    revision.install_dir,
                    now,
                    revision.provenance,
                ],
            )?;
            let record = transaction.query_row(
                &format!("SELECT {REVISION_COLUMNS} FROM plugin_revisions WHERE id = ?1"),
                params![id.to_string()],
                row_to_revision,
            )?;
            let scope = match enable {
                PluginInstallEnablement::Install => Some(None),
                PluginInstallEnablement::Topic { topic_id } => Some(Some(topic_id)),
                PluginInstallEnablement::Unchanged => None,
            };
            let enablement = scope
                .map(|topic_id| {
                    write_enablement(
                        &transaction,
                        &revision.plugin_name,
                        topic_id,
                        true,
                        session_id,
                    )
                })
                .transpose()?;
            let mut metadata = serde_json::json!({
                "revision": revision.revision,
                "version": revision.version,
                "installed_from": revision.installed_from,
                "install_dir": revision.install_dir,
                "package_digest": revision.package_digest,
                "provenance": revision.provenance,
                "provides": revision.manifest["provides"],
                "grants": revision.manifest["grants"],
                "secrets": revision.manifest["secrets"],
                "variant_of": revision.manifest["variant_of"],
                "graph": revision.manifest["graph"],
            });
            if let Some((_, event)) = &enablement {
                metadata["enablement_changes"] = event.metadata["enablement_changes"].clone();
            }
            self.mask_json(&mut metadata);
            super::audit::insert_audit_event_at(
                &transaction,
                NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id,
                    entity_kind: "plugin".into(),
                    entity_id: revision.plugin_name.clone(),
                    event_kind: "plugin_installed".into(),
                    summary: format!(
                        "Installed plugin {} revision {}",
                        revision.plugin_name, revision.revision
                    ),
                    metadata,
                },
                record.installed_at,
            )?;
            if let Some((decision, event)) = enablement {
                super::audit::insert_audit_event_at(&transaction, event, decision.changed_at)?;
            }
            transaction.commit()?;
            Ok(record)
        })
        .await
    }

    async fn list_plugin_revisions(&self) -> Result<Vec<PluginRevisionRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {REVISION_COLUMNS} FROM plugin_revisions ORDER BY plugin_name, revision"
            ))?;
            statement
                .query_map([], row_to_revision)?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    async fn remove_plugin(
        &self,
        name: &str,
        revision: u32,
        source: &str,
        session_id: Option<Uuid>,
    ) -> Result<(), StorageError> {
        self.with_conn(|conn| {
            let transaction = conn.unchecked_transaction()?;
            transaction.execute(
                "UPDATE plugin_revisions SET active = 0 WHERE plugin_name = ?1 AND active = 1",
                [name],
            )?;
            let changed = transaction.execute(
                "UPDATE plugin_revisions SET removed = 1
                 WHERE plugin_name = ?1 AND revision = ?2 AND removed = 0
                   AND revision = (SELECT MAX(revision) FROM plugin_revisions WHERE plugin_name = ?1)",
                params![name, revision],
            )?;
            if changed == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            let mut prior_state = transaction.query_row(
                "SELECT json_object(
                    'secret_bindings', json((
                        SELECT json_group_array(json_object(
                            'revision', revision, 'name', declared_name, 'secret_id', secret_id
                        ) ORDER BY revision, declared_name)
                        FROM plugin_secret_grants WHERE plugin_name = ?1
                    ))
                )",
                [name],
                |row| parse_json(&row.get::<_, String>(0)?),
            )?;
            prior_state["settings"] = serde_json::json!(removed_settings(&transaction, name, revision)?);
            let mut metadata = serde_json::json!({
                "revision": revision,
                "source": source,
                "enablement_changes": removed_enablement(&transaction, name)?,
                "prior_state": prior_state,
                "new_state": {"settings": [], "secret_bindings": []},
            });
            self.mask_json(&mut metadata);
            transaction.execute("DELETE FROM plugin_enablement WHERE plugin_name = ?1", [name])?;
            transaction.execute("DELETE FROM plugin_secret_grants WHERE plugin_name = ?1", [name])?;
            transaction.execute("DELETE FROM plugin_settings WHERE plugin_name = ?1", [name])?;
            super::audit::insert_audit_event(&transaction, NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id,
                entity_kind: "plugin".into(),
                entity_id: name.into(),
                event_kind: "plugin_removed".into(),
                summary: format!("Removed plugin {name} at revision {revision}"),
                metadata,
            })?;
            transaction.commit()
        })
        .await
    }

    async fn set_plugin_enablement(
        &self,
        plugin_name: &str,
        topic_id: Option<Uuid>,
        enabled: bool,
        session_id: Option<Uuid>,
    ) -> Result<PluginEnablementRecord, StorageError> {
        self.with_conn(|conn| {
            let transaction = conn.unchecked_transaction()?;
            let (decision, event) =
                write_enablement(&transaction, plugin_name, topic_id, enabled, session_id)?;
            super::audit::insert_audit_event_at(&transaction, event, decision.changed_at)?;
            transaction.commit()?;
            Ok(decision)
        })
        .await
    }

    async fn list_plugin_enablement(&self) -> Result<Vec<PluginEnablementRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT plugin_name, scope, enabled, changed_at FROM plugin_enablement
                 ORDER BY plugin_name, scope <> 'install', scope",
            )?;
            statement
                .query_map([], row_to_enablement)?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    async fn list_plugin_secret_grants(&self) -> Result<Vec<PluginSecretGrant>, StorageError> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT g.plugin_name, g.revision, g.declared_name, g.secret_id
                 FROM plugin_secret_grants g JOIN plugin_revisions r
                   ON r.plugin_name = g.plugin_name AND r.revision = g.revision
                 WHERE r.active = 1",
            )?;
            statement
                .query_map([], |row| {
                    Ok(PluginSecretGrant {
                        declaration: PluginSecretDeclaration {
                            plugin_name: row.get(0)?,
                            revision: row.get(1)?,
                            name: row.get(2)?,
                        },
                        secret_id: parse_uuid(&row.get::<_, String>(3)?)?,
                    })
                })?
                .collect()
        })
        .await
    }

    async fn set_plugin_secret_grant(
        &self,
        declared: &PluginSecretDeclaration,
        secret_id: Option<Uuid>,
        maker: SecretChangeMaker<'_>,
    ) -> Result<PluginSecretGrantChange, StorageError> {
        self.with_conn(|conn| {
            let transaction = conn.unchecked_transaction()?;
            let serving: bool = transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM plugin_revisions
                 WHERE plugin_name = ?1 AND revision = ?2 AND active = 1)",
                params![declared.plugin_name, declared.revision],
                |row| row.get(0),
            )?;
            if !serving {
                return Ok(PluginSecretGrantChange::StaleRevision);
            }

            let previous: Option<(String, bool)> = transaction.query_row(
                "SELECT secret_id, made_by_agent FROM plugin_secret_grants
                 WHERE plugin_name = ?1 AND revision = ?2 AND declared_name = ?3",
                params![declared.plugin_name, declared.revision, declared.name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?;
            let made_by_agent = previous.as_ref().is_some_and(|(_, by_agent)| *by_agent);
            let previous = previous.map(|(id, _)| parse_uuid(&id)).transpose()?;

            if let Some(id) = secret_id {
                if maker.by_agent {
                    // The gateway marks an entry it saved in the person's
                    // store with kept_with. A direct command has no such mark.
                    let agents: bool = transaction.query_row(
                        "SELECT EXISTS (SELECT 1 FROM secrets WHERE id = ?1
                         AND owner_kind = ?2 AND (backend_kind = 'managed'
                           OR (backend_kind = 'command'
                               AND json_type(metadata_json, '$.kept_with') = 'object')))",
                        params![id.to_string(), AGENT_OWNER],
                        |row| row.get(0),
                    )?;
                    if !agents {
                        return Ok(PluginSecretGrantChange::NotAnAgentsSecret);
                    }
                }
                super::secret::keep_ends_reached(&transaction, Utc::now())?;
                let available: bool = transaction.query_row(
                    "SELECT EXISTS (SELECT 1 FROM secrets WHERE id = ?1 AND status = 'active'
                     AND ended_at IS NULL
                     AND (scope_kind = 'global' OR (scope_kind = 'plugin' AND scope_id = ?2)))",
                    params![id.to_string(), declared.plugin_name],
                    |row| row.get(0),
                )?;
                if !available {
                    return Ok(PluginSecretGrantChange::UnavailableSecret);
                }
            }
            let becomes_the_persons = made_by_agent && !maker.by_agent;
            if previous == secret_id && !becomes_the_persons {
                return Ok(PluginSecretGrantChange::Applied);
            }

            let (kind, summary) = if let Some(id) = secret_id {
                transaction.execute(
                    "INSERT INTO plugin_secret_grants (plugin_name, revision, declared_name, secret_id, made_by_agent)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (plugin_name, revision, declared_name)
                     DO UPDATE SET secret_id = excluded.secret_id,
                                   made_by_agent = excluded.made_by_agent",
                    params![
                        declared.plugin_name,
                        declared.revision,
                        declared.name,
                        id.to_string(),
                        maker.by_agent
                    ],
                )?;
                ("secret_granted", "Granted a declared secret to a plugin")
            } else {
                transaction.execute(
                    "DELETE FROM plugin_secret_grants
                     WHERE plugin_name = ?1 AND revision = ?2 AND declared_name = ?3",
                    params![declared.plugin_name, declared.revision, declared.name],
                )?;
                ("secret_revoked", "Revoked a declared secret from a plugin")
            };
            super::audit::insert_audit_event(
                &transaction,
                grant_event(declared, kind, summary, previous, secret_id, maker),
            )?;
            transaction.commit()?;
            Ok(PluginSecretGrantChange::Applied)
        }).await
    }

    async fn plugin_secret_reference(
        &self,
        declared: &PluginSecretDeclaration,
        session_id: Option<Uuid>,
    ) -> Result<Option<String>, StorageError> {
        self.with_conn(|conn| {
            conn.query_row(
                &format!("SELECT s.reference {SERVING_SECRET}"),
                params![
                    declared.plugin_name,
                    declared.revision,
                    declared.name,
                    session_id.map(|id| id.to_string()),
                ],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    async fn record_plugin_secret_delivery(
        &self,
        declared: &PluginSecretDeclaration,
        secret: &SecretRecord,
        event: NewAuditEvent,
    ) -> Result<bool, StorageError> {
        self.with_conn(|conn| {
            let transaction = conn.unchecked_transaction()?;
            // Unlocking the password store may have taken the login past its end.
            if secret.details.kept_until.is_some() {
                super::secret::keep_ends_reached(&transaction, Utc::now())?;
            }
            let still_current: bool = transaction.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 {SERVING_SECRET}
                          AND s.id = ?5 AND s.updated_at = ?6)"
                ),
                params![
                    declared.plugin_name,
                    declared.revision,
                    declared.name,
                    event.session_id.map(|id| id.to_string()),
                    secret.id.to_string(),
                    secret.updated_at.to_rfc3339(),
                ],
                |row| row.get(0),
            )?;
            if still_current {
                super::audit::insert_audit_event(&transaction, event)?;
                super::secret::keep_last_use(&transaction, secret.id, Utc::now())?;
            }
            transaction.commit()?;
            Ok(still_current)
        })
        .await
    }

    async fn save_plugin_settings(
        &self,
        plugin_name: &str,
        section: &str,
        target: Option<(&str, &str)>,
        revision: u32,
        values: Option<serde_json::Value>,
        event: NewAuditEvent,
    ) -> Result<(), StorageError> {
        let plugin_name = plugin_name.to_owned();
        let section = section.to_owned();
        let (dimension, key) = target.unwrap_or_default();
        let (dimension, key) = (dimension.to_owned(), key.to_owned());
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            if let Some(values) = values {
                transaction.execute(
                    "INSERT INTO plugin_settings (plugin_name, section, dimension, target_key, revision, setting_values, changed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (plugin_name, section, dimension, target_key)
                     DO UPDATE SET revision = excluded.revision,
                                   setting_values = excluded.setting_values,
                                   changed_at = excluded.changed_at",
                    params![plugin_name, section, dimension, key, i64::from(revision), values.to_string(), now],
                )?;
            } else {
                transaction.execute(
                    "DELETE FROM plugin_settings
                     WHERE plugin_name = ?1 AND section = ?2 AND dimension = ?3 AND target_key = ?4",
                    params![plugin_name, section, dimension, key],
                )?;
            }
            super::audit::insert_audit_event(&transaction, event)?;
            transaction.commit()
        })
        .await
    }

    async fn prune_plugin_settings(
        &self,
        dimension: &str,
        keys: Vec<String>,
    ) -> Result<(), StorageError> {
        let dimension = dimension.to_owned();
        let keys = serde_json::json!(keys).to_string();
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            let removed = {
                let mut statement = transaction.prepare(
                    "DELETE FROM plugin_settings WHERE dimension = ?1
                     AND target_key NOT IN (SELECT value FROM json_each(?2))
                     RETURNING plugin_name, section, target_key, revision, setting_values",
                )?;
                statement
                    .query_map(params![dimension, keys], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, u32>(3)?,
                            parse_json(&row.get::<_, String>(4)?)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for (plugin, section, key, revision, values) in removed {
                super::audit::insert_audit_event(
                    &transaction,
                    NewAuditEvent {
                        id: Uuid::new_v4().to_string(),
                        session_id: None,
                        entity_kind: "plugin_settings".into(),
                        entity_id: format!("{plugin}/{section}/{dimension}/{key}"),
                        event_kind: "plugin_settings_override_discarded".into(),
                        summary: format!("Discarded settings for removed {dimension} '{key}'"),
                        metadata: serde_json::json!({
                            "plugin": plugin, "section": section, "dimension": dimension,
                            "key": key, "revision": revision, "values": values,
                        }),
                    },
                )?;
            }
            transaction.commit()
        })
        .await
    }

    async fn list_plugin_settings(&self) -> Result<Vec<PluginSettingsRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT plugin_name, section, dimension, target_key, revision, setting_values, changed_at
                 FROM plugin_settings ORDER BY plugin_name, section, dimension, target_key",
            )?;
            statement
                .query_map([], row_to_settings)?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::AuditStore;

    fn settings_event(id: &str) -> NewAuditEvent {
        NewAuditEvent {
            id: id.into(),
            session_id: None,
            entity_kind: "plugin_settings".into(),
            entity_id: "notes/files".into(),
            event_kind: "configuration_change".into(),
            summary: "Saved note settings".into(),
            metadata: serde_json::json!({}),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plugin_settings_save_by_target_and_roll_back_if_the_audit_write_fails() {
        let storage = SqliteStorage::in_memory().unwrap();
        let save = |target, revision, path, event| {
            storage.save_plugin_settings(
                "notes",
                "files",
                target,
                revision,
                Some(serde_json::json!({ "path": path })),
                settings_event(event),
            )
        };
        save(None, 1, "default.md", "default").await.unwrap();
        save(Some(("model", "one")), 2, "one.md", "one")
            .await
            .unwrap();
        save(Some(("model", "two")), 2, "two.md", "two")
            .await
            .unwrap();
        save(Some(("model", "one")), 3, "one-again.md", "one-again")
            .await
            .unwrap();
        assert!(
            save(Some(("model", "one")), 4, "never.md", "one")
                .await
                .is_err()
        );

        let rows = storage.list_plugin_settings().await.unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].target_key, "");
        assert_eq!(rows[0].values["path"], "default.md");
        assert_eq!(rows[1].dimension, "model");
        assert_eq!(rows[1].target_key, "one");
        assert_eq!(rows[1].revision, 3);
        assert_eq!(rows[1].values["path"], "one-again.md");
        assert_eq!(rows[2].target_key, "two");
        assert_eq!(rows[2].values["path"], "two.md");

        storage
            .save_plugin_settings(
                "notes",
                "files",
                Some(("model", "two")),
                3,
                None,
                settings_event("reset"),
            )
            .await
            .unwrap();
        let rows = storage.list_plugin_settings().await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].target_key, "");
        assert_eq!(rows[1].target_key, "one");

        save(Some(("model", "two")), 3, "two-again.md", "two-again")
            .await
            .unwrap();
        storage
            .prune_plugin_settings("model", vec!["two".into()])
            .await
            .unwrap();
        let rows = storage.list_plugin_settings().await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].target_key, "");
        assert_eq!(rows[1].target_key, "two");
        assert_eq!(rows[1].values["path"], "two-again.md");
        let discarded = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "plugin_settings_override_discarded")
            .collect::<Vec<_>>();
        let [discarded] = discarded.as_slice() else {
            panic!("expected one discard, got {discarded:?}");
        };
        assert_eq!(discarded.entity_id, "notes/files/model/one");
        assert_eq!(discarded.metadata["values"]["path"], "one-again.md");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removal_labels_values_from_the_revision_that_still_describes_them() {
        use serde_json::json;
        let storage = SqliteStorage::in_memory().unwrap();
        let mut first = revision("notes", 1);
        first.manifest = json!({"provides": {"settings_sections": [
            {
                "name": "format", "label": "Format", "fields": {
                    "style": {"label": "Uppercase", "default": false},
                    "suffix": {"label": "Suffix", "default": ""},
                },
            },
            {
                "name": "files", "label": "Model files", "varies_by": "model",
                "fields": {"path": {"label": "Model path", "default": ""}},
            },
        ]}});
        storage
            .record_plugin_revision(first, PluginInstallEnablement::Unchanged, None)
            .await
            .unwrap();
        storage
            .save_plugin_settings(
                "notes",
                "format",
                None,
                1,
                Some(json!({"style": true, "suffix": "!"})),
                settings_event("format"),
            )
            .await
            .unwrap();
        storage
            .save_plugin_settings(
                "notes",
                "files",
                Some(("model", "one")),
                1,
                Some(json!({"path": "one.md"})),
                settings_event("files"),
            )
            .await
            .unwrap();
        let mut second = revision("notes", 2);
        second.manifest = json!({"provides": {"settings_sections": [
            {
                "name": "format", "label": "Format", "fields": {
                    "style": {"label": "Prefix", "default": ""},
                    "suffix": {"label": "Closing text", "default": ""},
                },
            },
            {
                "name": "files", "label": "Shared files",
                "fields": {"path": {"label": "Shared path", "default": ""}},
            },
        ]}});
        storage
            .record_plugin_revision(second, PluginInstallEnablement::Unchanged, None)
            .await
            .unwrap();
        storage
            .remove_plugin("notes", 2, "operator_http", None)
            .await
            .unwrap();
        let audit = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.event_kind == "plugin_removed")
            .unwrap();
        assert_eq!(
            audit.metadata["prior_state"]["settings"],
            json!([
                {
                    "section": "files", "label": "Model files", "revision": 1,
                    "values": "override", "target": {"dimension": "model", "key": "one"},
                    "fields": {"path": {"label": "Model path", "value": "one.md"}},
                },
                {
                    "section": "format", "label": "Format", "revision": 1, "values": "saved",
                    "fields": {
                        "style": {"label": "Uppercase", "value": true},
                        "suffix": {"label": "Closing text", "value": "!"},
                    },
                },
            ])
        );
    }

    fn revision(name: &str, revision: u32) -> NewPluginRevision {
        NewPluginRevision {
            plugin_name: name.into(),
            revision,
            version: format!("1.{revision}"),
            description: "A plugin.".into(),
            manifest: serde_json::json!({ "name": name, "provides": { "tools": [] } }),
            installed_from: "/src/plugin".into(),
            provenance: "installed".into(),
            package_digest: "test-package".into(),
            install_dir: format!("/root/plugins/{name}/{revision}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_revision_becomes_the_active_one_and_earlier_ones_stay_recorded() {
        let storage = SqliteStorage::in_memory().unwrap();
        let first = storage
            .record_plugin_revision(
                revision("echo", 1),
                PluginInstallEnablement::Unchanged,
                None,
            )
            .await
            .unwrap();
        assert!(first.active);
        assert_eq!(first.revision, 1);
        let second = storage
            .record_plugin_revision(
                revision("echo", 2),
                PluginInstallEnablement::Unchanged,
                None,
            )
            .await
            .unwrap();
        assert!(second.active);
        storage
            .record_plugin_revision(
                revision("other", 1),
                PluginInstallEnablement::Unchanged,
                None,
            )
            .await
            .unwrap();

        let listed = storage.list_plugin_revisions().await.unwrap();
        let names: Vec<(String, u32, bool)> = listed
            .iter()
            .map(|record| (record.plugin_name.clone(), record.revision, record.active))
            .collect();
        assert_eq!(
            names,
            vec![
                ("echo".into(), 1, false),
                ("echo".into(), 2, true),
                ("other".into(), 1, true),
            ]
        );
        assert_eq!(listed[1].manifest["name"], "echo");
        assert_eq!(listed[1].install_dir, "/root/plugins/echo/2");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_revision_number_is_refused() {
        let storage = SqliteStorage::in_memory().unwrap();
        storage
            .record_plugin_revision(
                revision("echo", 1),
                PluginInstallEnablement::Unchanged,
                None,
            )
            .await
            .unwrap();
        let error = storage
            .record_plugin_revision(
                revision("echo", 1),
                PluginInstallEnablement::Unchanged,
                None,
            )
            .await
            .expect_err("refused");
        assert!(
            error.to_string().contains("UNIQUE") || error.to_string().contains("constraint"),
            "{error}"
        );
        let listed = storage.list_plugin_revisions().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(
            listed[0].active,
            "the refused write left the active row in place"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn enablement_is_one_answer_per_scope_replaced_in_place() {
        let storage = SqliteStorage::in_memory().unwrap();
        use crate::store::TopicStore;
        let topic = storage.general_scope().await.unwrap().id;
        let install = storage
            .set_plugin_enablement("echo", None, true, None)
            .await
            .unwrap();
        assert_eq!(install.topic_id, None);
        assert!(install.enabled);
        storage
            .set_plugin_enablement("echo", Some(topic), true, None)
            .await
            .unwrap();
        let replaced = storage
            .set_plugin_enablement("echo", Some(topic), false, None)
            .await
            .unwrap();
        assert_eq!(replaced.topic_id, Some(topic));
        assert!(!replaced.enabled);

        let listed = storage.list_plugin_enablement().await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].topic_id, None);
        assert_eq!(listed[1].topic_id, Some(topic));
        assert!(!listed[1].enabled);
    }
}
