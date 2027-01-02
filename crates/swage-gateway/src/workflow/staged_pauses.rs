//! Points where a test holds workflow code to stage an interleaving.
//!
//! Each pause is keyed by its point and its subject, so two tests staging
//! the same point on different runs do not release each other. Production
//! builds carry none of this.

pub(super) mod workflow_cleanup_test_hook {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicBool, Ordering},
        },
    };

    use tokio::sync::Semaphore;
    use uuid::Uuid;

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub(in crate::workflow) enum Point {
        ActiveGenerationRemoval,
        ParkedCancellationRetained,
        ReturnedCleanup,
    }

    pub(in crate::workflow) struct Pause {
        pub(in crate::workflow) entered: Semaphore,
        pub(in crate::workflow) release: Semaphore,
        pub(in crate::workflow) finished: Semaphore,
        removed: AtomicBool,
    }

    type PauseKey = (Uuid, Point);
    type PauseRegistry = Mutex<HashMap<PauseKey, Arc<Pause>>>;

    impl Pause {
        pub(in crate::workflow) fn record_removal(&self, removed: bool) {
            self.removed.store(removed, Ordering::SeqCst);
        }

        pub(in crate::workflow) fn removed_generation(&self) -> bool {
            self.removed.load(Ordering::SeqCst)
        }
    }

    fn pauses() -> &'static PauseRegistry {
        static PAUSES: OnceLock<PauseRegistry> = OnceLock::new();
        PAUSES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(in crate::workflow) fn install(run_id: Uuid) -> Arc<Pause> {
        install_at(run_id, Point::ActiveGenerationRemoval)
    }

    pub(in crate::workflow) fn install_at(run_id: Uuid, point: Point) -> Arc<Pause> {
        let pause = Arc::new(Pause {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            finished: Semaphore::new(0),
            removed: AtomicBool::new(false),
        });
        pauses()
            .lock()
            .expect("workflow cleanup test-hook registry")
            .insert((run_id, point), Arc::clone(&pause));
        pause
    }

    pub(in crate::workflow) async fn pause_once(run_id: Uuid) -> Option<Arc<Pause>> {
        pause_at(run_id, Point::ActiveGenerationRemoval).await
    }

    pub(in crate::workflow) async fn pause_at(run_id: Uuid, point: Point) -> Option<Arc<Pause>> {
        let pause = pauses()
            .lock()
            .expect("workflow cleanup test-hook registry")
            .remove(&(run_id, point));
        if let Some(pause) = &pause {
            pause.entered.add_permits(1);
            pause
                .release
                .acquire()
                .await
                .expect("workflow cleanup test hook remains open")
                .forget();
        }
        pause
    }
}

pub(crate) mod workflow_pause_test_hook {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex, OnceLock},
    };

    use tokio::sync::Semaphore;
    use uuid::Uuid;

    pub(crate) struct Pause {
        pub(crate) entered: Semaphore,
        pub(crate) release: Semaphore,
    }

    /// A staged pause is keyed by the point it holds and the run or hold it
    /// holds there, so two tests staging the same point on different subjects
    /// do not release each other.
    type PauseRegistry = Mutex<HashMap<(&'static str, Uuid), Arc<Pause>>>;

    fn pauses() -> &'static PauseRegistry {
        static PAUSES: OnceLock<PauseRegistry> = OnceLock::new();
        PAUSES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Hold the next pass through `point` for `subject` until the test lets
    /// it go, so an interleaving a race depends on can be staged rather than
    /// hoped for.
    pub(crate) fn install(point: &'static str, subject: Uuid) -> Arc<Pause> {
        let pause = Arc::new(Pause {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        pauses()
            .lock()
            .expect("workflow pause test-hook registry")
            .insert((point, subject), Arc::clone(&pause));
        pause
    }

    pub(crate) async fn pause(point: &'static str, subject: Uuid) {
        let pause = pauses()
            .lock()
            .expect("workflow pause test-hook registry")
            .remove(&(point, subject));
        if let Some(pause) = pause {
            pause.entered.add_permits(1);
            pause
                .release
                .acquire()
                .await
                .expect("workflow pause test hook remains open")
                .forget();
        }
    }
}

/// Before an agent call's configured deadline starts counting down.
pub(super) const PAUSE_BEFORE_AGENT_CALL_DEADLINE: &str = "agent-call-deadline";

/// Between a hold's settlement and the resume it provisions.
pub(super) const PAUSE_AFTER_HOLD_SETTLEMENT: &str = "hold-settlement";

/// Between reading a run to cancel and claiming its cancellation.
pub(super) const PAUSE_BEFORE_CANCELLATION_CLAIM: &str = "cancellation-claim";

/// After start is announced and before the engine can run.
pub(super) const PAUSE_AFTER_START_ANNOUNCEMENT: &str = "start-announcement";

/// After the engine hands back its result and before the host loop drains.
pub(super) const PAUSE_BEFORE_HOST_DRAIN: &str = "host-drain";

/// After the engine hands back its result and before the supervisor reads
/// whether a Stop or the gateway's shutdown came first.
pub(super) const PAUSE_AFTER_ENGINE_RESULT: &str = "engine-result";

/// Before a launch reads the run's journal.
pub(super) const PAUSE_BEFORE_LAUNCH_JOURNAL_READ: &str = "launch-journal-read";

/// After a cancellation without an engine commits and before its caller can
/// return.
pub(super) const PAUSE_AFTER_PARKED_CANCELLATION: &str = "parked-cancellation";

/// Between a hold opening and the durable park it asks for.
pub(super) const PAUSE_BEFORE_HOLD_PARK: &str = "hold-park";

pub(super) mod workflow_test_hook {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex, OnceLock},
    };

    use tokio::sync::Semaphore;
    use uuid::Uuid;

    pub(in crate::workflow) struct Pause {
        pub(in crate::workflow) entered: Semaphore,
        pub(in crate::workflow) release: Semaphore,
    }

    fn pauses() -> &'static Mutex<HashMap<Uuid, Arc<Pause>>> {
        static PAUSES: OnceLock<Mutex<HashMap<Uuid, Arc<Pause>>>> = OnceLock::new();
        PAUSES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(in crate::workflow) fn install(run_id: Uuid) -> Arc<Pause> {
        let pause = Arc::new(Pause {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        pauses()
            .lock()
            .expect("workflow run detail test-hook registry")
            .insert(run_id, Arc::clone(&pause));
        pause
    }

    pub(in crate::workflow) async fn pause_once(run_id: Uuid) {
        let pause = pauses()
            .lock()
            .expect("workflow run detail test-hook registry")
            .remove(&run_id);
        if let Some(pause) = pause {
            pause.entered.add_permits(1);
            pause
                .release
                .acquire()
                .await
                .expect("workflow run detail test hook remains open")
                .forget();
        }
    }
}

/// While the step's workflow is preparing its model bindings.
pub(super) const PAUSE_DURING_SLOT_MODEL_CAPTURE: &str = "slot-model-capture";

/// After a step's run exists, before its script can start.
pub(super) const PAUSE_BEFORE_SLOT_ENGINE_START: &str = "slot-engine-start";

/// After a step's detached starter has finished its work.
pub(super) const PAUSE_AFTER_SLOT_START: &str = "slot-start-settled";

/// After a worker has settled its turn, before inspecting its worktree.
pub(super) const PAUSE_BEFORE_WORKER_WORKTREE_FINISH: &str = "worker-worktree-finish";

/// After admitting a composed call and before creating its child run.
pub(super) const PAUSE_BEFORE_CHILD_CREATION: &str = "child-creation";

/// A child has a record and is ready to run its script.
pub(super) const PAUSE_BEFORE_CHILD_SCRIPT: &str = "child-script";

/// The loop must keep reading because an earlier answer is still due.
pub(super) const PAUSE_REPLAY_WAIT: &str = "replay-wait";

/// A decision has a journal position and is about to be opened in storage.
pub(super) const PAUSE_BEFORE_OPEN_HOLD: &str = "open-hold";

/// The script has taken the answer and released the next turn.
pub(super) const PAUSE_AFTER_ANSWER: &str = "after-answer";
