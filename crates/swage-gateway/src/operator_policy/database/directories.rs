//! Session directory bindings in the installation's authority database.
//!
//! Attach and change access with operator proof. The gateway records the
//! session's choice and, at dispatch, the exact child directory and the
//! dispatcher's effective access ceiling. Nested dispatch narrows the parent's
//! verified directory and carries its source grant. Resume and replay look
//! up the original binding by the session or run id held by the dispatcher.
//! Session ids, including parent and child links, come from that protected
//! dispatch, never from journal payloads. Projection writes follow commit.
//! Topic sessions resolve the protected active attachment or the protected
//! default from workspace_grants. That same table supplies every attachment
//! ceiling to FilesystemAuthority, including those whose trust was cleared.
//!
//! A managed scratch root takes its identity from protected scope and context.
//! An isolated worktree needs the provisioner's binding of the exact tree to
//! its live source grant. A remembered location needs the issuing authority's
//! live answer in scope. Each source has its own lookup before projection.

use std::io;
use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use swage_storage::Session;
use uuid::Uuid;

use super::{AuthorityDatabase, sqlite, unbound};
use crate::turn::{ResolvedWorkerDirectory, TrustedWorkspacePath, WorkspaceAttachmentAccess};

pub(super) const WORKSPACE_SCHEMA: &str = include_str!("workspaces.sql");

pub(crate) struct NewWorkspaceGrant<'a> {
    pub id: Uuid,
    pub topic: Uuid,
    pub root: &'a str,
    pub label: &'a str,
    pub trusted: bool,
    pub permissions: &'a [String],
    pub default: bool,
    pub active_session: Option<Uuid>,
}

pub(crate) enum ChangeWorkspaceGrant<'a> {
    Trust(bool),
    Relink(&'a str),
    Detach,
}

pub(super) fn initialise_directory(
    connection: &Connection,
    session: &Session,
    placement: Option<&ResolvedWorkerDirectory>,
) -> io::Result<()> {
    if let Some(placement) = placement {
        let grant = placement.workspace_grant.ok_or_else(unbound)?;
        let relative = placement
            .path
            .strip_prefix(&placement.authority_path)
            .map_err(|_| unbound())?;
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(unbound());
        }
        let inserted = sqlite(connection.execute(
            "INSERT INTO session_directories
                 (session, kind, source_grant, relative_directory, dispatch_context, max_write)
             SELECT ?1, 'workspace_worker', grant_id, ?4, ?5, ?6 FROM workspace_grants
             WHERE grant_id = ?2 AND topic = ?3 AND root = ?7 AND (can_read OR can_write)",
            params![
                session.id.to_string(),
                grant.to_string(),
                session.topic_id.to_string(),
                relative.to_str().ok_or_else(unbound)?,
                placement.authority_context_id.to_string(),
                placement.can_write,
                placement.authority_path.to_str().ok_or_else(unbound)?
            ],
        ))?;
        return if inserted == 1 {
            Ok(())
        } else {
            Err(unbound())
        };
    }
    sqlite(connection.execute(
        "INSERT INTO session_directories(session, kind, active_attachment)
         VALUES (?1, 'topic', ?2) ON CONFLICT(session) DO NOTHING",
        params![
            session.id.to_string(),
            session.active_workspace_attachment_id.map(|id| id.to_string())
        ],
    ))?;
    Ok(())
}

impl AuthorityDatabase {
    pub(crate) fn attach(&self, grant: NewWorkspaceGrant<'_>) -> io::Result<()> {
        if !Path::new(grant.root).is_absolute() {
            return Err(unbound());
        }
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        if grant.default {
            sqlite(transaction.execute(
                "UPDATE workspace_grants SET is_default = 0 WHERE topic = ?1",
                [grant.topic.to_string()],
            ))?;
        }
        sqlite(transaction.execute(
            "INSERT INTO workspace_grants
                 (attachment, topic, root, label, grant_id, can_read, can_write, is_default)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![grant.id.to_string(), grant.topic.to_string(), grant.root, grant.label,
                grant.trusted.then(|| Uuid::new_v4().to_string()),
                grant.permissions.iter().any(|permission| permission == "read"),
                grant.permissions.iter().any(|permission| permission == "write"),
                grant.default],
        ))?;
        if let Some(session) = grant.active_session {
            let changed = sqlite(transaction.execute(
                "UPDATE session_directories SET active_attachment = ?1
                 WHERE session = ?2 AND kind = 'topic'
                   AND EXISTS (SELECT 1 FROM session_authority WHERE session = ?2 AND topic = ?3)",
                params![
                    grant.id.to_string(),
                    session.to_string(),
                    grant.topic.to_string()
                ],
            ))?;
            if changed != 1 {
                return Err(unbound());
            }
        }
        sqlite(transaction.commit())
    }

    pub(crate) fn change_workspace(
        &self,
        topic: Uuid,
        attachment: Uuid,
        change: ChangeWorkspaceGrant<'_>,
    ) -> io::Result<()> {
        let connection = self.connection()?;
        let attachment = attachment.to_string();
        let topic = topic.to_string();
        let changed = match change {
            ChangeWorkspaceGrant::Trust(trusted) => sqlite(connection.execute(
                "UPDATE workspace_grants SET grant_id = CASE WHEN ?3 THEN coalesce(grant_id, ?4) END
                 WHERE attachment = ?1 AND topic = ?2",
                params![attachment, topic, trusted, Uuid::new_v4().to_string()],
            ))?,
            ChangeWorkspaceGrant::Relink(root) => sqlite(connection.execute(
                "UPDATE workspace_grants SET root = ?3,
                     grant_id = CASE WHEN grant_id IS NOT NULL THEN ?4 END
                 WHERE attachment = ?1 AND topic = ?2",
                params![attachment, topic, root, Uuid::new_v4().to_string()],
            ))?,
            ChangeWorkspaceGrant::Detach => sqlite(connection.execute(
                "DELETE FROM workspace_grants WHERE attachment = ?1 AND topic = ?2",
                params![attachment, topic],
            ))?,
        };
        if changed == 1 { Ok(()) } else { Err(unbound()) }
    }

    pub(crate) fn workspace_attachments(
        &self,
        topic: Uuid,
    ) -> io::Result<Vec<WorkspaceAttachmentAccess>> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare(
            "SELECT attachment, root, label, grant_id IS NOT NULL, can_read, can_write, is_default
             FROM workspace_grants WHERE topic = ?1 ORDER BY attachment",
        ))?;
        let rows = sqlite(statement.query_map([topic.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        }))?;
        rows.map(|row| {
            let (id, path, label, is_trusted, can_read, can_write, is_default) = sqlite(row)?;
            Ok(WorkspaceAttachmentAccess {
                id: Uuid::parse_str(&id).map_err(io::Error::other)?,
                is_default,
                label,
                declared_path: PathBuf::from(&path),
                grant: TrustedWorkspacePath {
                    path: PathBuf::from(path),
                    is_trusted,
                    can_read,
                    can_write,
                },
            })
        })
        .collect()
    }

    pub(crate) fn default_workspace(&self, topic: Uuid) -> io::Result<Option<Uuid>> {
        let connection = self.connection()?;
        let attachment = sqlite(
            connection
                .query_row(
                    "SELECT attachment FROM workspace_grants WHERE topic = ?1 AND is_default",
                    [topic.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional(),
        )?;
        attachment
            .map(|id| Uuid::parse_str(&id).map_err(io::Error::other))
            .transpose()
    }

    pub(crate) fn active_workspace(&self, session: &Session) -> io::Result<Option<Uuid>> {
        let connection = self.connection()?;
        let attachment = sqlite(
            connection
                .query_row(
                    "SELECT d.active_attachment FROM session_authority s
             JOIN session_directories d USING (session)
             WHERE s.session = ?1 AND s.topic = ?2 AND s.agent = ?3",
                    params![
                        session.id.to_string(),
                        session.topic_id.to_string(),
                        session.agent_id
                    ],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional(),
        )?
        .ok_or_else(unbound)?;
        attachment
            .map(|id| Uuid::parse_str(&id).map_err(io::Error::other))
            .transpose()
    }

    pub(crate) fn remember_named_worker(
        &self,
        parent: Uuid,
        name: &str,
        child: Uuid,
        thread: Uuid,
        agent: &str,
    ) -> io::Result<()> {
        let connection = self.connection()?;
        let inserted = sqlite(connection.execute(
            "INSERT INTO named_workers(parent, name, child, thread)
             SELECT p.session, ?2, c.session, ?4
             FROM session_authority p JOIN session_authority c USING (topic)
             WHERE p.session = ?1 AND c.session = ?3 AND c.agent = ?5
             ON CONFLICT(parent, name) DO UPDATE SET thread = excluded.thread
             WHERE named_workers.child = excluded.child AND named_workers.thread = excluded.thread",
            params![
                parent.to_string(),
                name,
                child.to_string(),
                thread.to_string(),
                agent
            ],
        ))?;
        if inserted == 1 {
            Ok(())
        } else {
            Err(unbound())
        }
    }

    pub(crate) fn named_worker(
        &self,
        parent: Uuid,
        name: &str,
        agent: &str,
    ) -> io::Result<Option<(Uuid, Uuid)>> {
        let connection = self.connection()?;
        let row = sqlite(
            connection
                .query_row(
                    "SELECT n.child, n.thread, a.agent FROM named_workers n
             JOIN session_authority a ON a.session = n.child
             WHERE n.parent = ?1 AND n.name = ?2",
                    params![parent.to_string(), name],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional(),
        )?;
        row.map(|(child, thread, recorded_agent)| {
            if recorded_agent != agent {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    format!("child {name:?} belongs to {recorded_agent:?}; choose a different name for {agent:?}")));
            }
            Ok((Uuid::parse_str(&child).map_err(io::Error::other)?,
                Uuid::parse_str(&thread).map_err(io::Error::other)?))
        }).transpose()
    }

    pub(crate) fn worker_workspace_write(
        &self,
        topic: Uuid,
        placement: &ResolvedWorkerDirectory,
    ) -> io::Result<bool> {
        let grant = placement.workspace_grant.ok_or_else(unbound)?;
        let connection = self.connection()?;
        let can_write: bool = sqlite(
            connection
                .query_row(
                    "SELECT can_write FROM workspace_grants
             WHERE topic = ?1 AND grant_id = ?2 AND root = ?3 AND (can_read OR can_write)",
                    params![
                        topic.to_string(),
                        grant.to_string(),
                        placement.authority_path.to_str().ok_or_else(unbound)?
                    ],
                    |row| row.get(0),
                )
                .optional(),
        )?
        .ok_or_else(unbound)?;
        Ok(can_write && placement.can_write)
    }

    pub(crate) fn workspace_grant_for(
        &self,
        topic: Uuid,
        candidate: &Path,
    ) -> io::Result<Option<(Uuid, PathBuf, bool)>> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare(
            "SELECT grant_id, root, can_write FROM workspace_grants
             WHERE topic = ?1 AND grant_id IS NOT NULL AND (can_read OR can_write)
             ORDER BY length(root) DESC, can_write ASC, attachment",
        ))?;
        let rows = sqlite(statement.query_map([topic.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
                row.get(2)?,
            ))
        }))?;
        for row in rows {
            let (id, root, can_write) = sqlite(row)?;
            if candidate.starts_with(&root) {
                return Ok(Some((
                    Uuid::parse_str(&id).map_err(io::Error::other)?,
                    root,
                    can_write,
                )));
            }
        }
        Ok(None)
    }

    /// One database snapshot binds the worker to its scope and current grant.
    /// Only an explicitly unplaced session may use ordinary topic placement.
    /// The supervisor resolves the result beneath its registered export and
    /// pins the directory through use. The returned access is a ceiling. The
    /// call still intersects it with the effective preset, other attachment
    /// restrictions and the operator-only exclusions before projecting it.
    pub(crate) fn session_worker_directory(
        &self,
        session: &Session,
    ) -> io::Result<Option<ResolvedWorkerDirectory>> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare(
            "SELECT d.kind, g.root, d.relative_directory, d.dispatch_context,
                    d.max_write AND g.can_write, d.source_grant
             FROM session_authority s JOIN session_directories d USING (session)
             LEFT JOIN workspace_grants g ON g.grant_id = d.source_grant AND g.topic = s.topic
                                          AND (g.can_read OR g.can_write)
             WHERE s.session = ?1 AND s.topic = ?2 AND s.agent = ?3",
        ))?;
        let mut rows = sqlite(statement.query(params![
            session.id.to_string(),
            session.topic_id.to_string(),
            session.agent_id
        ]))?;
        let row = sqlite(rows.next())?.ok_or_else(unbound)?;
        match sqlite(row.get::<_, String>(0))?.as_str() {
            "topic" => Ok(None),
            "workspace_worker" => {
                // A revoked grant leaves a binding whose joined root is NULL.
                let root =
                    PathBuf::from(sqlite(row.get::<_, Option<String>>(1))?.ok_or_else(unbound)?);
                let relative = PathBuf::from(sqlite(row.get::<_, String>(2))?);
                if !root.is_absolute()
                    || !relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                {
                    return Err(unbound());
                }
                let path = root.join(relative);
                Ok(Some(ResolvedWorkerDirectory {
                    authority_path: root,
                    path,
                    workspace_grant: Some(
                        Uuid::parse_str(&sqlite(row.get::<_, String>(5))?)
                            .map_err(io::Error::other)?,
                    ),
                    authority_context_id: Uuid::parse_str(&sqlite(row.get::<_, String>(3))?)
                        .map_err(io::Error::other)?,
                    can_write: sqlite(row.get(4))?,
                }))
            }
            _ => Err(unbound()),
        }
    }
}
