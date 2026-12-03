use std::io;

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::{
    AuthorityDatabase, decode, directories::validate_worker_write, encode, sqlite, unbound,
};
use crate::turn::ResolvedWorkerDirectory;

impl AuthorityDatabase {
    pub(crate) fn bind_workflow(
        &self,
        run: Uuid,
        topic: Uuid,
        inherited: Option<&ResolvedWorkerDirectory>,
    ) -> io::Result<()> {
        let connection = self.connection()?;
        if let Some(inherited) = inherited {
            validate_worker_write(&connection, topic, inherited)?;
        }
        sqlite(connection.execute(
            "INSERT INTO workflow_authority(run, topic, inherited) VALUES (?1, ?2, ?3)",
            params![
                run.to_string(),
                topic.to_string(),
                inherited.map(encode).transpose()?
            ],
        ))?;
        Ok(())
    }

    pub(crate) fn workflow_inherited(
        &self,
        run: Uuid,
        topic: Uuid,
    ) -> io::Result<Option<ResolvedWorkerDirectory>> {
        let connection = self.connection()?;
        let record = sqlite(
            connection
                .query_row(
                    "SELECT inherited FROM workflow_authority WHERE run = ?1 AND topic = ?2",
                    params![run.to_string(), topic.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional(),
        )?
        .ok_or_else(unbound)?;
        record
            .map(|record| validate(&connection, topic, &record))
            .transpose()
    }

    pub(crate) fn bind_workflow_worker(
        &self,
        run: Uuid,
        session: Uuid,
        thread: Uuid,
    ) -> io::Result<()> {
        let connection = self.connection()?;
        let inserted = sqlite(connection.execute(
            "INSERT INTO workflow_workers(session, run, thread)
             SELECT s.session, a.run, ?3 FROM workflow_authority a
             JOIN session_authority s USING (topic) WHERE a.run = ?1 AND s.session = ?2",
            params![run.to_string(), session.to_string(), thread.to_string()],
        ))?;
        if inserted != 1 {
            return Err(unbound());
        }
        Ok(())
    }

    pub(crate) fn owns_workflow_worker(
        &self,
        run: Uuid,
        session: Uuid,
        thread: Uuid,
    ) -> io::Result<bool> {
        sqlite(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_workers WHERE run = ?1 AND session = ?2 AND thread = ?3)",
            params![run.to_string(), session.to_string(), thread.to_string()],
            |row| row.get(0),
        ))
    }

    pub(crate) fn bind_workflow_directory(
        &self,
        run: Uuid,
        topic: Uuid,
        seq: u64,
        placement: &ResolvedWorkerDirectory,
    ) -> io::Result<()> {
        let connection = self.connection()?;
        validate_worker_write(&connection, topic, placement)?;
        let record = encode(placement)?;
        let inserted = sqlite(connection.execute(
            "INSERT INTO workflow_directories(run, seq, record)
             SELECT run, ?3, ?4 FROM workflow_authority WHERE run = ?1 AND topic = ?2
             ON CONFLICT(run, seq) DO UPDATE SET record = excluded.record
             WHERE workflow_directories.record = excluded.record",
            params![run.to_string(), topic.to_string(), seq.to_string(), record],
        ))?;
        if inserted != 1 {
            return Err(unbound());
        }
        Ok(())
    }

    pub(crate) fn workflow_directory(
        &self,
        run: Uuid,
        topic: Uuid,
        seq: u64,
    ) -> io::Result<Option<ResolvedWorkerDirectory>> {
        let connection = self.connection()?;
        let record = sqlite(connection.query_row(
            "SELECT d.record FROM workflow_directories d JOIN workflow_authority a USING (run)
             WHERE d.run = ?1 AND a.topic = ?2 AND d.seq = ?3",
            params![run.to_string(), topic.to_string(), seq.to_string()], |row| row.get::<_, String>(0),
        ).optional())?;
        record
            .map(|record| validate(&connection, topic, &record))
            .transpose()
    }

    pub(crate) fn workflow_directory_for(
        &self,
        run: Uuid,
        topic: Uuid,
        path: &str,
        context: Uuid,
    ) -> io::Result<ResolvedWorkerDirectory> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare(
            "SELECT inherited FROM workflow_authority WHERE run = ?1 AND topic = ?2
             UNION ALL
             SELECT d.record FROM workflow_directories d
             JOIN workflow_authority a USING (run) WHERE run = ?1 AND topic = ?2",
        ))?;
        let rows = sqlite(
            statement.query_map(params![run.to_string(), topic.to_string()], |row| {
                row.get::<_, Option<String>>(0)
            }),
        )?;
        for row in rows {
            let Some(record) = sqlite(row)? else {
                continue;
            };
            let mut placement: ResolvedWorkerDirectory = decode(&record)?;
            if placement.path.to_str() == Some(path) && placement.authority_context_id == context {
                placement.can_write = validate_worker_write(&connection, topic, &placement)?;
                return Ok(placement);
            }
        }
        Err(unbound())
    }
}

fn validate(
    connection: &Connection,
    topic: Uuid,
    record: &str,
) -> io::Result<ResolvedWorkerDirectory> {
    let mut placement: ResolvedWorkerDirectory = decode(record)?;
    placement.can_write = validate_worker_write(connection, topic, &placement)?;
    Ok(placement)
}
