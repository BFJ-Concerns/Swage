//! Keep board writes under one run's transaction. For a send, look up
//! (run, author, request_id) before reading today's followers. Compare
//! the intent on a retry, then return the existing post. Only a fresh
//! send checks liveness, resolves targets and writes the post, deliveries
//! and work due together. Never wait for a worker inside the transaction.

use rusqlite::{Connection, OptionalExtension, params};
use swage_protocol::client::workflow::board::{
    AddressedTurns, BoardDirectory, BoardMember, BoardRole,
};
use uuid::Uuid;

use super::uuid;

pub(super) fn open(
    conn: &Connection,
    opening_id: Uuid,
    board: BoardDirectory,
) -> rusqlite::Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let run = board.run_id.to_string();
    let opening = opening_id.to_string();
    let policy = match board.addressed_turns {
        AddressedTurns::NextTurn => "next_turn",
        AddressedTurns::WhenIdle => "when_idle",
    };
    let inserted = tx.execute(
        "INSERT INTO workflow_boards (run_id, opening_id, addressed_turns)
         SELECT id, ?2, ?3 FROM workflow_runs WHERE id = ?1 AND state = 'running'
         ON CONFLICT(run_id) DO NOTHING",
        params![run, opening, policy],
    )?;
    if inserted == 0 {
        // The previous attempt may have committed before its journal
        // completion. Never replace the directory or reset membership.
        return tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_boards WHERE run_id = ?1 AND opening_id = ?2)",
            params![run, opening],
            |row| row.get(0),
        );
    }
    for member in board.members {
        let (role, worker) = match member.role {
            BoardRole::Operator => ("operator", None),
            BoardRole::Workflow => ("workflow", None),
            BoardRole::Worker { worker_id } => ("worker", Some(worker_id.to_string())),
            BoardRole::Specialist => ("specialist", None),
        };
        tx.execute(
            "INSERT INTO workflow_board_members
             (run_id, id, address, responsibility, role, worker_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                run,
                member.id.to_string(),
                member.address,
                member.responsibility,
                role,
                worker
            ],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub(super) fn directory(
    conn: &Connection,
    run_id: Uuid,
) -> rusqlite::Result<Option<BoardDirectory>> {
    let run = run_id.to_string();
    let Some(addressed_turns) = conn
        .query_row(
            "SELECT addressed_turns FROM workflow_boards WHERE run_id = ?1",
            [&run],
            |row| match row.get::<_, String>(0)?.as_str() {
                "next_turn" => Ok(AddressedTurns::NextTurn),
                "when_idle" => Ok(AddressedTurns::WhenIdle),
                _ => Err(rusqlite::Error::InvalidQuery),
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut query = conn.prepare(
        "SELECT id, address, responsibility, role, worker_id FROM workflow_board_members
         WHERE run_id = ?1 ORDER BY address",
    )?;
    let members = query
        .query_map([run], |row| {
            Ok(BoardMember {
                id: uuid(row.get(0)?)?,
                address: row.get(1)?,
                responsibility: row.get(2)?,
                role: match row.get::<_, String>(3)?.as_str() {
                    "operator" => BoardRole::Operator,
                    "workflow" => BoardRole::Workflow,
                    "worker" => BoardRole::Worker {
                        worker_id: uuid(row.get(4)?)?,
                    },
                    "specialist" => BoardRole::Specialist,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(BoardDirectory {
        run_id,
        addressed_turns,
        members,
    }))
}
