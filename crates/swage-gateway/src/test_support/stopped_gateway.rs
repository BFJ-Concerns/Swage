//! A gateway that is stopped at a moment the test chooses, and the next one
//! to start on the store it leaves.

use std::{path::Path, sync::Arc};

use swage_storage::{ContextSnapshotStore, SqliteStorage};
use tokio::{sync::oneshot, task::JoinHandle};

use super::{HANG_BOUND, make_state_with_storage_and_root};
use crate::{secret::SecretManager, state::AppState, turn::UnfinishedReports};

/// Keeps a store's one connection, so that whatever else uses the store
/// waits for it, until this is dropped.
pub(crate) struct HeldStore {
    storage: Arc<SqliteStorage>,
    /// Lets the connection go when it is dropped.
    holding: std::sync::mpsc::Sender<()>,
    /// How many rows had been written as this came to have the connection.
    written: i64,
}

impl HeldStore {
    pub(crate) async fn hold(storage: &Arc<SqliteStorage>) -> Self {
        let (holding, held, holder) = Self::holder(storage);
        tokio::spawn(holder);
        Self {
            storage: Arc::clone(storage),
            holding,
            written: held.await.unwrap(),
        }
    }

    fn holder(
        storage: &Arc<SqliteStorage>,
    ) -> (
        std::sync::mpsc::Sender<()>,
        oneshot::Receiver<i64>,
        impl Future<Output = ()> + Send + Unpin + use<>,
    ) {
        let storage = Arc::clone(storage);
        let (holding, released) = std::sync::mpsc::channel();
        let (reached, held) = oneshot::channel();
        let holder = Box::pin(async move {
            let held = storage.with_conn(move |conn| {
                let written = "SELECT total_changes()";
                let _ = reached.send(conn.query_row(written, [], |row| row.get(0))?);
                let _ = released.recv();
                Ok(())
            });
            held.await.unwrap();
        });
        (holding, held, holder)
    }

    /// Run `work` until it has written to the store `writes` times more, and
    /// no further than where it next waits for the store. Whether it ended
    /// before that.
    pub(crate) async fn let_through(
        &mut self,
        writes: usize,
        work: &mut (impl Future + Unpin),
    ) -> bool {
        let mut made = 0;
        while made < writes {
            if futures::poll!(&mut *work).is_ready() {
                return true;
            }
            // The connection goes to whoever asked first, so the next holder
            // has it once `work` has used it.
            let (holding, held, mut holder) = Self::holder(&self.storage);
            assert!(futures::poll!(&mut holder).is_pending());
            tokio::spawn(holder);
            self.holding = holding;
            let written = tokio::select! {
                biased;
                _ = &mut *work => return true,
                written = held => written.unwrap(),
            };
            made += usize::from(written != self.written);
            self.written = written;
        }
        false
    }
}

/// A gateway started on a store, as far as having recovered what the one
/// before it left.
pub(crate) struct Started {
    pub(crate) storage: Arc<SqliteStorage>,
    pub(crate) secrets: Arc<SecretManager>,
    pub(crate) reading: JoinHandle<()>,
    pub(crate) finishing: JoinHandle<()>,
}

impl Started {
    pub(crate) async fn on(path: &Path) -> Self {
        let storage = Arc::new(SqliteStorage::open(path).unwrap());
        let (state, _) = make_state_with_storage_and_root(vec![], Arc::clone(&storage), None).await;
        let secrets = Arc::clone(&state.secret_manager);
        secrets.read_registered_values_at_start().await.unwrap();
        let reading = tokio::spawn({
            let secrets = Arc::clone(&secrets);
            async move { secrets.read_other_stores().await }
        });
        let left = recover(&state).await;
        Self {
            storage,
            secrets,
            reading,
            finishing: tokio::spawn(left.finish()),
        }
    }

    /// The store once this gateway has read the person's logins and has
    /// nothing left to do of what the one before it left.
    pub(crate) async fn settled(self) -> Arc<SqliteStorage> {
        tokio::time::timeout(HANG_BOUND, self.finishing)
            .await
            .expect("the reports left unfinished are finished")
            .unwrap();
        let left = self.storage.unfinished_snapshots().await.unwrap();
        assert!(left.is_empty());
        self.storage
    }

    pub(crate) async fn stop(self) {
        for task in [self.reading, self.finishing] {
            task.abort();
            let _ = task.await;
        }
    }
}

/// End the turns an earlier gateway left running, then take up the reports it
/// left unfinished.
pub(crate) async fn recover(state: &AppState) -> UnfinishedReports {
    crate::shutdown::recover_orphaned_turns_at_startup(state)
        .await
        .unwrap();
    UnfinishedReports::left_by_the_last_run(
        state.storage.clone(),
        Arc::clone(&state.secret_manager),
    )
    .await
}

/// Save a login of the person's whose value is `value`, kept by a command of
/// their own as a password store is, and read it.
pub(crate) async fn save_login(state: &AppState, value: &str) {
    let login = serde_json::json!({
        "name": "mail", "material_kind": "password", "owner_kind": "user",
        "backend_kind": "command", "scope_kind": "global",
        "external_reference": format!("echo {value}"),
    });
    state
        .secret_manager
        .create_secret(serde_json::from_value(login).unwrap())
        .await
        .unwrap();
    state.secret_manager.read_other_stores().await;
    assert!(state.storage.registered_secret_values().holds_any(value));
}
