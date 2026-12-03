use std::io;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use super::{AuthorityDatabase, decode, encode, sqlite, unbound};
use crate::worktree::WorktreeBinding;

impl AuthorityDatabase {
    pub(crate) fn bind_worktree(&self, binding: WorktreeBinding) -> io::Result<WorktreeBinding> {
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        if let Some(mut existing) = worktree(&transaction, binding.owner, binding.seq)? {
            let base = existing.base_commit.take();
            if existing != binding {
                return Err(unbound());
            }
            existing.base_commit = base;
            return Ok(existing);
        }
        let inserted = sqlite(transaction.execute(
            "INSERT INTO leased_worktrees (owner, seq, record)
             SELECT ?1, ?2, ?3 FROM workspace_grants
             WHERE grant_id = ?4 AND topic = ?5 AND root = ?6 AND can_write",
            params![
                binding.owner.to_string(),
                binding.seq.to_string(),
                encode(&binding)?,
                binding.grant.to_string(),
                binding.topic.to_string(),
                binding.root.to_str().ok_or_else(unbound)?
            ],
        ))?;
        if inserted != 1 {
            return Err(unbound());
        }
        sqlite(transaction.commit())?;
        Ok(binding)
    }

    pub(crate) fn worktree(&self, owner: Uuid, seq: u64) -> io::Result<Option<WorktreeBinding>> {
        worktree(&*self.connection()?, owner, seq)
    }

    pub(crate) fn record_worktree_base(&self, binding: &WorktreeBinding) -> io::Result<()> {
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let existing = worktree(&transaction, binding.owner, binding.seq)?.ok_or_else(unbound)?;
        let mut expected = binding.clone();
        expected.base_commit = existing.base_commit.clone();
        if expected != existing
            || (existing.base_commit.is_some() && existing.base_commit != binding.base_commit)
        {
            return Err(unbound());
        }
        sqlite(transaction.execute(
            "UPDATE leased_worktrees SET record = ?3 WHERE owner = ?1 AND seq = ?2",
            params![
                binding.owner.to_string(),
                binding.seq.to_string(),
                encode(binding)?
            ],
        ))?;
        sqlite(transaction.commit())
    }

    pub(crate) fn forget_worktree(&self, owner: Uuid, seq: u64) -> io::Result<()> {
        sqlite(self.connection()?.execute(
            "DELETE FROM leased_worktrees WHERE owner = ?1 AND seq = ?2",
            params![owner.to_string(), seq.to_string()],
        ))?;
        Ok(())
    }

    pub(crate) fn worktrees(&self) -> io::Result<Vec<WorktreeBinding>> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare("SELECT record FROM leased_worktrees"))?;
        let rows = sqlite(statement.query_map([], |row| row.get::<_, String>(0)))?;
        rows.map(|row| decode(&sqlite(row)?)).collect()
    }
}

pub(super) fn worktree(
    connection: &Connection,
    owner: Uuid,
    seq: u64,
) -> io::Result<Option<WorktreeBinding>> {
    let record = sqlite(
        connection
            .query_row(
                "SELECT record FROM leased_worktrees WHERE owner = ?1 AND seq = ?2",
                params![owner.to_string(), seq.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional(),
    )?;
    record.map(|record| decode(&record)).transpose()
}
