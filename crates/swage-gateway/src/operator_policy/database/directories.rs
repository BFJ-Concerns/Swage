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
use std::path::{Component, PathBuf};

use rusqlite::params;
use swage_storage::Session;
use uuid::Uuid;

use super::{AuthorityDatabase, sqlite, unbound};
use crate::turn::ResolvedWorkerDirectory;

pub(super) const WORKSPACE_SCHEMA: &str = include_str!("workspaces.sql");

impl AuthorityDatabase {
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
                    d.max_write AND g.can_write, d.active_attachment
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
            "topic" => {
                let active = sqlite(row.get::<_, Option<String>>(5))?;
                if active
                    != session
                        .active_workspace_attachment_id
                        .map(|id| id.to_string())
                {
                    return Err(unbound());
                }
                Ok(None)
            }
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
                    authority_path: path.clone(),
                    path,
                    authority_context_id: Uuid::parse_str(&sqlite(row.get::<_, String>(3))?)
                        .map_err(io::Error::other)?,
                    can_write: sqlite(row.get(4))?,
                }))
            }
            _ => Err(unbound()),
        }
    }
}
