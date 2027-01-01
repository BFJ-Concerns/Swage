//! `MockStorage`: every store the gateway uses, held in memory, with
//! switches a test sets to make one read or write fail or wait.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use swage_core::{Role, StorageError};
use swage_protocol::client::question::RememberedAnswer;
use swage_protocol::client::workflow::{
    WorkflowRunEventSource,
    board::{BoardDirectory, BoardFollowRequest, WorkflowBoard},
};
use swage_protocol::hosting::SecretProblem;
use swage_storage::ConversationStretch;
use swage_storage::branch_copy::WrittenStretch;
use swage_storage::model::{
    ActiveSkillRecord, AgentMessage, AppendMessage, ApprovalRequest, ApprovalState, Attachment,
    AttachmentScopeKind, AttachmentStatus, BackgroundJob, ChannelLink, DeviceRegistration,
    LimitsChange, LoginAnswer, Material, MaterialStatus, MaterialTitle, Message, NewAgentMessage,
    NewApprovalRequest, NewAttachment, NewAuditEvent, NewBackgroundJob, NewChannelLink,
    NewDeviceRegistration, NewMaterial, NewMessage, NewPluginRevision, NewSchedule, NewScheduleRun,
    NewSession, NewThread, NewToolCall, NewTopic, NewTurn, NewWorkspaceAttachment,
    PluginEnablementRecord, PluginRevisionRecord, PluginSettingsRecord, Schedule, ScheduleRun,
    ScheduleRunState, ScheduleRunUpdate, ScheduleStatus, Session, Thread, ThreadState,
    ToolCallRecord, Topic, TopicSlug, Turn, TurnOpeningRecord, TurnState, UpdateSchedule,
    WorkspaceAttachment,
};
use swage_storage::store::{
    ApprovalStore, AttachmentStore, BackgroundJobStore, ChannelLinkStore, ContextSnapshotStore,
    DeviceStore, MaterialStore, MessageStore, PluginStore, ScheduleStore, SessionStore,
    SkillActivationStore, ThreadStore, ToolCallStore, TopicStore, TurnGraphStore, TurnOpeningStore,
    TurnStore, WorkspaceAttachmentStore, started_call_settled_record, started_call_settlement,
};
use swage_storage::{BoardPublication, BoardResult, NewBoardPost};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

/// In-memory storage for testing.
pub(crate) struct MockStorage {
    secret_values: swage_core::RegisteredSecretValues,
    pub(crate) db: Mutex<InMemoryDb>,
    pub(crate) activity_write: Mutex<()>,
    remove_completed_turn_on_read: AtomicBool,
    fail_next_turn_read: AtomicBool,
    fail_next_response_write: AtomicBool,
    pub(crate) fail_next_ending: AtomicBool,
    fail_turn_state_writes: AtomicBool,
    fail_failure_message_writes: AtomicBool,
    turn_state_write_calls: AtomicUsize,
    /// Each terminal state written, with what the turn's row held as it was.
    terminal_writes: std::sync::Mutex<Vec<TerminalWrite>>,
    idle_thread_state_write_calls: AtomicUsize,
    fail_inbound_audit_writes: AtomicBool,
    fail_append_message_at: AtomicUsize,
    append_message_calls: AtomicUsize,
    fail_message_lists: AtomicBool,
    fail_session_variable_lists: AtomicBool,
    fail_secret_reads: AtomicBool,
    pub(crate) fail_audit_writes: AtomicBool,
    pub(crate) fail_audit_reads: AtomicBool,
    fail_audit_writes_of_kind: std::sync::Mutex<Option<&'static str>>,
    fail_snapshot_writes: AtomicBool,
    snapshot_write_count: AtomicUsize,
    update_tokens_count: AtomicUsize,
    fail_tool_call_settlement: AtomicBool,
    fail_tool_call_creates: AtomicBool,
    fail_provider_round_writes: AtomicBool,
    fail_workflow_attempt_writes: AtomicBool,
    last_snapshot_list_limit: AtomicUsize,
    pub(crate) approval_read_barrier: std::sync::Mutex<Option<(Arc<tokio::sync::Barrier>, usize)>>,
    pub(crate) fail_next_approval_write: AtomicBool,
    pub(crate) pause_approved_writes: AtomicBool,
    pub(crate) approved_write_release: Notify,
    pub(crate) approved_write_started: Notify,
    pub(crate) interrupted_turn_writes: AtomicUsize,
    pause_structured_output_writes: AtomicBool,
    /// Hold each queued input once it is committed, until released.
    pause_after_enqueue: AtomicBool,
    fail_next_queue_take: AtomicBool,
    pub(crate) fail_settled_accounts_once: AtomicBool,
    enqueue_committed: tokio::sync::Notify,
    enqueue_release: tokio::sync::Notify,
    structured_output_write_started: Notify,
    structured_output_write_release: Notify,
    require_result_working_directory: AtomicBool,
    result_created_without_working_directory: AtomicBool,
}

#[async_trait]
impl swage_storage::ProviderRoundStore for MockStorage {
    async fn open_provider_round(
        &self,
        turn_id: Uuid,
        round: i64,
        started_at: chrono::DateTime<chrono::Utc>,
        outcome: serde_json::Value,
    ) -> Result<swage_storage::ProviderRoundRecord, swage_core::StorageError> {
        if self.fail_provider_round_writes.load(Ordering::SeqCst) {
            return Err(swage_core::StorageError::QueryFailed(
                "provider round write failed".into(),
            ));
        }
        let mut db = self.db.lock().await;
        if let Some(existing) = db
            .provider_rounds
            .iter()
            .find(|record| record.turn_id == turn_id && record.round == round)
        {
            return Ok(existing.clone());
        }
        let record = swage_storage::ProviderRoundRecord {
            id: Uuid::new_v4(),
            turn_id,
            round,
            started_at,
            completed_at: None,
            outcome,
        };
        db.provider_rounds.push(record.clone());
        Ok(record)
    }

    async fn settle_provider_round(
        &self,
        turn_id: Uuid,
        round: i64,
        completed_at: chrono::DateTime<chrono::Utc>,
        outcome: serde_json::Value,
    ) -> Result<(), swage_core::StorageError> {
        if self.fail_provider_round_writes.load(Ordering::SeqCst) {
            return Err(swage_core::StorageError::QueryFailed(
                "provider round write failed".into(),
            ));
        }
        let mut db = self.db.lock().await;
        if let Some(record) = db
            .provider_rounds
            .iter_mut()
            .find(|record| record.turn_id == turn_id && record.round == round)
        {
            record.completed_at = Some(completed_at);
            record.outcome = outcome;
        }
        Ok(())
    }

    async fn interrupt_outstanding_provider_rounds(
        &self,
        turn_id: Uuid,
        outcome: serde_json::Value,
    ) -> Result<(), swage_core::StorageError> {
        if self.fail_provider_round_writes.load(Ordering::SeqCst) {
            return Err(swage_core::StorageError::QueryFailed(
                "provider round write failed".into(),
            ));
        }
        let mut db = self.db.lock().await;
        let now = chrono::Utc::now();
        for record in db
            .provider_rounds
            .iter_mut()
            .filter(|record| record.turn_id == turn_id && record.completed_at.is_none())
        {
            record.completed_at = Some(now);
            record.outcome = outcome.clone();
        }
        Ok(())
    }

    async fn list_provider_rounds_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<swage_storage::ProviderRoundRecord>, swage_core::StorageError> {
        let db = self.db.lock().await;
        let mut rounds = db
            .provider_rounds
            .iter()
            .filter(|record| record.turn_id == turn_id)
            .cloned()
            .collect::<Vec<_>>();
        rounds.sort_by_key(|record| record.round);
        Ok(rounds)
    }

    async fn record_provider_round_reply(
        &self,
        turn_id: Uuid,
        round: i64,
        text: String,
        emitted_text: Option<String>,
        passages: Vec<swage_storage::model::ReasoningPassage>,
        reasoning: Vec<swage_core::NativeReasoning>,
    ) -> Result<(), swage_core::StorageError> {
        let mut db = self.db.lock().await;
        db.provider_round_text
            .retain(|(turn, kept)| !(*turn == turn_id && kept.round == round));
        db.provider_round_text.push((
            turn_id,
            swage_storage::ProviderRoundText {
                round,
                text,
                emitted_text,
                reasoning: Some(passages),
            },
        ));
        db.provider_round_text_recorded_at
            .insert((turn_id, round), chrono::Utc::now());
        db.provider_round_reasoning
            .retain(|(turn, kept)| !(*turn == turn_id && kept.round == round));
        db.provider_round_reasoning
            .extend(reasoning.into_iter().map(|reasoning| {
                (
                    turn_id,
                    swage_storage::ProviderRoundReasoning { round, reasoning },
                )
            }));
        Ok(())
    }

    async fn list_provider_round_reasoning(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<swage_storage::ProviderRoundReasoning>, swage_core::StorageError> {
        let db = self.db.lock().await;
        let mut kept = db
            .provider_round_reasoning
            .iter()
            .filter(|(turn, _)| *turn == turn_id)
            .map(|(_, kept)| kept.clone())
            .collect::<Vec<_>>();
        kept.sort_by_key(|kept| kept.round);
        Ok(kept)
    }

    async fn list_provider_round_text(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<swage_storage::ProviderRoundText>, swage_core::StorageError> {
        let db = self.db.lock().await;
        let mut kept = db
            .provider_round_text
            .iter()
            .filter(|(turn, _)| *turn == turn_id)
            .map(|(_, kept)| kept.clone())
            .collect::<Vec<_>>();
        kept.sort_by_key(|kept| kept.round);
        Ok(kept)
    }
}

#[async_trait]
impl swage_storage::WorkflowStore for MockStorage {
    async fn open_workflow_board(
        &self,
        _: Uuid,
        _: BoardDirectory,
    ) -> Result<Option<swage_storage::WorkflowJournalRecord>, StorageError> {
        Ok(None)
    }

    async fn workflow_board_inputs(
        &self,
        _: &[Uuid],
    ) -> Result<HashMap<Uuid, HashSet<u64>>, StorageError> {
        Ok(HashMap::new())
    }

    async fn workflow_board(&self, _: Uuid) -> Result<Option<BoardDirectory>, StorageError> {
        Ok(None)
    }

    async fn board_worker(&self, _: Uuid) -> Result<Option<(Uuid, Uuid)>, StorageError> {
        Ok(None)
    }
    async fn board_snapshot(&self, _: Uuid) -> Result<WorkflowBoard, StorageError> {
        unimplemented!()
    }

    async fn board_prefixes(
        &self,
        _: Uuid,
        _: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, swage_storage::BoardPrefix>, StorageError> {
        unimplemented!()
    }

    async fn send_board_post(
        &self,
        _: NewBoardPost,
        _: Vec<String>,
    ) -> Result<BoardResult<BoardPublication>, StorageError> {
        unimplemented!()
    }

    async fn set_board_following(
        &self,
        _: Uuid,
        _: Uuid,
        _: BoardFollowRequest,
        _: WorkflowRunEventSource,
    ) -> Result<BoardResult<WorkflowBoard>, StorageError> {
        unimplemented!()
    }

    async fn list_unacknowledged_workflow_runs(
        &self,
        _: Uuid,
        _: &str,
        _: usize,
    ) -> Result<Vec<swage_storage::WorkflowRunRecord>, StorageError> {
        Ok(vec![])
    }
    async fn acknowledge_workflow_runs(
        &self,
        _: Uuid,
        _: &str,
        _: &[Uuid],
    ) -> Result<(), StorageError> {
        Ok(())
    }

    async fn create_workflow_script(
        &self,
        _: swage_storage::NewWorkflowScript,
    ) -> Result<
        (
            swage_storage::WorkflowScriptRecord,
            swage_storage::WorkflowScriptVersion,
        ),
        StorageError,
    > {
        unimplemented!()
    }
    async fn get_workflow_script(
        &self,
        _: Uuid,
    ) -> Result<Option<swage_storage::WorkflowScriptRecord>, StorageError> {
        unimplemented!()
    }
    async fn get_workflow_script_version(
        &self,
        _: Uuid,
    ) -> Result<Option<swage_storage::WorkflowScriptVersion>, StorageError> {
        unimplemented!()
    }
    async fn update_workflow_script(
        &self,
        _: Uuid,
        _: swage_storage::UpdateWorkflowScript,
    ) -> Result<swage_storage::WorkflowScriptRecord, StorageError> {
        unimplemented!()
    }
    async fn list_workflow_scripts(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowScriptRecord>, StorageError> {
        unimplemented!()
    }
    async fn record_workflow_run(
        &self,
        _: swage_storage::NewWorkflowRun,
        _: Option<Uuid>,
        _: Option<swage_storage::NewAuditEvent>,
    ) -> Result<swage_storage::WorkflowRunRecord, StorageError> {
        unimplemented!()
    }
    async fn pending_workflow_notices(
        &self,
        _: Option<Uuid>,
        _: Option<Uuid>,
    ) -> Result<Vec<swage_storage::model::WorkflowNotice>, StorageError> {
        Ok(Vec::new())
    }
    async fn append_workflow_notice(
        &self,
        _: Uuid,
        _: swage_storage::model::AppendMessage,
    ) -> Result<swage_storage::model::Message, StorageError> {
        unimplemented!()
    }
    async fn answered_workflow_questions(&self, _: Uuid) -> Result<Vec<u64>, StorageError> {
        Ok(Vec::new())
    }
    async fn workflow_run_standing(
        &self,
        _: Uuid,
    ) -> Result<Option<(String, u32, bool)>, StorageError> {
        Ok(None)
    }
    async fn open_workflow_questions(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::OpenWorkflowQuestion>, StorageError> {
        Ok(Vec::new())
    }
    async fn workflow_call_labels(&self, _: Uuid) -> Result<Vec<(Uuid, String)>, StorageError> {
        Ok(Vec::new())
    }
    async fn get_workflow_run(
        &self,
        _: Uuid,
    ) -> Result<Option<swage_storage::WorkflowRunRecord>, StorageError> {
        Ok(None)
    }
    async fn find_child_workflow_run(
        &self,
        _: Uuid,
        _: u64,
    ) -> Result<Option<swage_storage::WorkflowRunRecord>, StorageError> {
        unimplemented!()
    }
    async fn fail_workflow_journal_entry_with_details(
        &self,
        _: Uuid,
        _: &str,
        _: Option<serde_json::Value>,
        _: Option<serde_json::Value>,
    ) -> Result<swage_storage::WorkflowJournalRecord, StorageError> {
        unimplemented!()
    }
    async fn record_workflow_call_dispatch(
        &self,
        _: Uuid,
        _: serde_json::Value,
    ) -> Result<(), StorageError> {
        Ok(())
    }
    async fn open_workflow_call_attempt(
        &self,
        _: Uuid,
        _: serde_json::Value,
    ) -> Result<Vec<serde_json::Value>, StorageError> {
        // The mock keeps no journal, so no attempt precedes this one.
        Ok(Vec::new())
    }
    async fn resolve_workflow_call_attempt(
        &self,
        _: Uuid,
        _: serde_json::Value,
    ) -> Result<(), StorageError> {
        if self.fail_workflow_attempt_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected workflow attempt write failure".into(),
            ));
        }
        Ok(())
    }
    async fn list_workflow_runs(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowRunRecord>, StorageError> {
        Ok(Vec::new())
    }
    async fn update_workflow_run_state(
        &self,
        _: Uuid,
        _: &str,
        _: Option<serde_json::Value>,
        _: Option<serde_json::Value>,
        _: Option<&str>,
    ) -> Result<(), StorageError> {
        unimplemented!()
    }
    async fn set_workflow_run_terminal_account(
        &self,
        _: Uuid,
        _: serde_json::Value,
    ) -> Result<(), StorageError> {
        unimplemented!()
    }
    async fn try_finalise_workflow_run(
        &self,
        _: Uuid,
        _: swage_storage::model::WorkflowRunFinalisation,
    ) -> Result<Option<Vec<swage_storage::WorkflowJournalRecord>>, StorageError> {
        unimplemented!()
    }
    async fn record_gateway_interruption(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<swage_storage::model::GatewayInterruptionCounts, StorageError> {
        unimplemented!()
    }
    async fn try_transition_workflow_run_state(
        &self,
        _: Uuid,
        _: &str,
        _: &str,
    ) -> Result<bool, StorageError> {
        unimplemented!()
    }
    async fn set_workflow_run_parked(
        &self,
        _: Uuid,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError> {
        unimplemented!()
    }
    async fn park_waiting_workflow_run(
        &self,
        _: Uuid,
        _: Option<chrono::DateTime<chrono::Utc>>,
        _: &[String],
        _: &[Uuid],
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, StorageError> {
        unimplemented!()
    }
    async fn post_external_workflow_run_event(
        &self,
        _: swage_storage::NewWorkflowRunEvent,
        _: Option<u64>,
    ) -> Result<Option<(swage_storage::WorkflowRunEventRecord, bool)>, StorageError> {
        unimplemented!()
    }
    async fn list_due_parked_workflow_runs(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<swage_storage::WorkflowRunRecord>, StorageError> {
        unimplemented!()
    }
    async fn list_parked_workflow_runs(
        &self,
    ) -> Result<Vec<swage_storage::WorkflowRunRecord>, StorageError> {
        unimplemented!()
    }
    async fn list_interrupted_workflow_runs(
        &self,
    ) -> Result<Vec<swage_storage::WorkflowRunRecord>, StorageError> {
        unimplemented!()
    }
    async fn create_workflow_run_event(
        &self,
        _: swage_storage::NewWorkflowRunEvent,
    ) -> Result<swage_storage::WorkflowRunEventRecord, StorageError> {
        unimplemented!()
    }
    async fn list_pending_workflow_run_events(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowRunEventRecord>, StorageError> {
        unimplemented!()
    }
    async fn list_workflow_run_events(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowRunEventRecord>, StorageError> {
        unimplemented!()
    }
    async fn mark_workflow_run_events_delivered(
        &self,
        _: Uuid,
        _: u64,
        _: u64,
    ) -> Result<u64, StorageError> {
        unimplemented!()
    }
    async fn mark_workflow_run_event_delivered(
        &self,
        _: Uuid,
        _: u64,
        _: u64,
    ) -> Result<bool, StorageError> {
        unimplemented!()
    }
    async fn create_workflow_run_hold(
        &self,
        _: swage_storage::NewWorkflowRunHold,
    ) -> Result<swage_storage::WorkflowRunHoldRecord, StorageError> {
        unimplemented!()
    }
    async fn get_workflow_run_hold(
        &self,
        _: Uuid,
    ) -> Result<Option<swage_storage::WorkflowRunHoldRecord>, StorageError> {
        unimplemented!()
    }
    async fn list_workflow_run_holds(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowRunHoldRecord>, StorageError> {
        Ok(Vec::new())
    }
    async fn list_open_workflow_run_holds(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowRunHoldRecord>, StorageError> {
        Ok(Vec::new())
    }
    async fn close_open_workflow_run_holds(&self, _: Uuid) -> Result<u64, StorageError> {
        Ok(0)
    }
    async fn answer_workflow_run_hold(
        &self,
        _: Uuid,
        _: swage_storage::WorkflowRunHoldAnswer,
    ) -> Result<swage_storage::WorkflowHoldSettlement, StorageError> {
        unimplemented!()
    }
    async fn create_workflow_run_hold_rejection(
        &self,
        _: swage_storage::NewWorkflowRunHoldRejection,
    ) -> Result<Option<swage_storage::WorkflowRunHoldRejectionRecord>, StorageError> {
        unimplemented!()
    }
    async fn list_workflow_run_hold_rejections(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowRunHoldRejectionRecord>, StorageError> {
        Ok(Vec::new())
    }
    async fn create_workflow_journal_intent(
        &self,
        _: swage_storage::NewWorkflowJournalIntent,
    ) -> Result<swage_storage::WorkflowJournalRecord, StorageError> {
        unimplemented!()
    }
    async fn create_failed_workflow_journal_entry(
        &self,
        _: swage_storage::NewWorkflowJournalIntent,
        _: &str,
    ) -> Result<swage_storage::WorkflowJournalRecord, StorageError> {
        unimplemented!()
    }
    async fn complete_workflow_journal_entry(
        &self,
        _: Uuid,
        _: serde_json::Value,
    ) -> Result<swage_storage::WorkflowJournalRecord, StorageError> {
        unimplemented!()
    }
    async fn set_workflow_journal_terminal_metadata(
        &self,
        _: Uuid,
        _: serde_json::Value,
    ) -> Result<swage_storage::WorkflowJournalRecord, StorageError> {
        unimplemented!()
    }
    async fn list_workflow_journal(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::WorkflowJournalRecord>, StorageError> {
        // The mock keeps no journal: every call it dispatches is a first
        // attempt, and nothing it is asked about has entries.
        Ok(Vec::new())
    }
}

#[async_trait]
impl swage_storage::SessionVariableStore for MockStorage {
    async fn set_session_variable(
        &self,
        _: Uuid,
        _: &str,
        _: &str,
    ) -> Result<swage_storage::SessionVariable, StorageError> {
        unimplemented!()
    }

    async fn list_session_variables(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<swage_storage::SessionVariable>, StorageError> {
        if self.fail_session_variable_lists.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected session variable list failure".into(),
            ));
        }
        Ok(self
            .db
            .lock()
            .await
            .session_variables
            .iter()
            .filter(|variable| variable.session_id == session_id)
            .cloned()
            .collect())
    }

    async fn delete_session_variable(&self, _: Uuid, _: &str) -> Result<bool, StorageError> {
        unimplemented!()
    }
}

/// A terminal state a turn was given, with what its row held at that moment.
#[derive(Debug, Clone)]
pub(crate) struct TerminalWrite {
    pub(crate) state: TurnState,
    pub(crate) failure_message: Option<String>,
    pub(crate) structured_output: Option<serde_json::Value>,
}

#[derive(Default)]
pub(crate) struct InMemoryDb {
    pub(crate) topics: HashMap<Uuid, Topic>,
    pub(crate) thread_branches: Vec<swage_storage::ThreadBranch>,
    pub(crate) remembered_answers: Vec<swage_storage::StoredRememberedAnswer>,
    pub(crate) sessions: HashMap<Uuid, Session>,
    pub(crate) devices: HashMap<String, DeviceRegistration>,
    pub(crate) channel_links: HashMap<(String, String, String), ChannelLink>,
    pub(crate) threads: HashMap<Uuid, Thread>,
    pub(crate) program_conversations: HashMap<Uuid, swage_storage::model::ProgramConversation>,
    pub(crate) turns: HashMap<Uuid, Turn>,
    /// Each turn's id in the order it was written.
    pub(crate) turns_written: Vec<Uuid>,
    pub(crate) active_skills: Vec<ActiveSkillRecord>,
    pub(crate) turn_openings: HashMap<Uuid, TurnOpeningRecord>,
    pub(crate) sent_tool_definitions: HashMap<String, serde_json::Value>,
    pub(crate) messages: Vec<Message>,
    // An inherited input awaits the original even through nested branches.
    branch_input_sources: HashMap<Uuid, Uuid>,
    pub(crate) tool_calls: Vec<ToolCallRecord>,
    /// When each tool call was settled, which the SQLite store keeps in a
    /// column the record does not carry; a branch cut reads it.
    pub(crate) tool_call_settled_at: HashMap<Uuid, chrono::DateTime<chrono::Utc>>,
    /// When each provider round's reply text was recorded, by turn and
    /// round, which SQLite keeps beside the text; a branch cut reads it.
    pub(crate) provider_round_text_recorded_at: HashMap<(Uuid, i64), chrono::DateTime<chrono::Utc>>,
    /// When each of a turn's step-failure notices was recorded, in the
    /// order the turn lists them; a branch cut reads it.
    pub(crate) step_failure_notice_recorded_at: HashMap<Uuid, Vec<chrono::DateTime<chrono::Utc>>>,
    pub(crate) snapshots: HashMap<Uuid, (String, chrono::DateTime<chrono::Utc>)>,
    stretches: HashMap<Uuid, Vec<WrittenStretch>>,
    // Carried by branch copies independently of their context snapshots.
    history_compacted: HashSet<Uuid>,
    pub(crate) approvals: HashMap<Uuid, ApprovalRequest>,
    pub(crate) audit_events: Vec<swage_storage::AuditEvent>,
    /// What a list of model calls shows of each call recorded.
    pub(crate) model_calls: Vec<swage_storage::ModelCallRecord>,
    pub(crate) skill_switches:
        std::collections::BTreeMap<String, swage_storage::model::SkillSwitchRecord>,
    pub(crate) prompt_cache_observations: Vec<swage_storage::PromptCacheObservation>,
    pub(crate) agent_messages: HashMap<Uuid, AgentMessage>,
    pub(crate) schedules: HashMap<Uuid, Schedule>,
    pub(crate) schedule_runs: HashMap<Uuid, ScheduleRun>,
    schedule_troubles_told: HashSet<(Uuid, swage_storage::ScheduleTrouble)>,
    pub(crate) attachments: HashMap<Uuid, Attachment>,
    pub(crate) background_jobs: HashMap<Uuid, BackgroundJob>,
    pub(crate) materials: HashMap<Uuid, Material>,
    pub(crate) workspace_attachments: HashMap<Uuid, WorkspaceAttachment>,
    pub(crate) secrets: HashMap<Uuid, swage_storage::SecretRecord>,
    pub(crate) managed_secret_values: HashMap<Uuid, String>,
    pub(crate) password_store_notices: HashMap<Uuid, (Uuid, SecretProblem)>,
    pub(crate) login_requests: Vec<swage_storage::LoginRequest>,
    pub(crate) pending_login_answers: HashMap<Uuid, String>,
    pub(crate) login_request_schedules: HashMap<Uuid, Vec<Uuid>>,
    pub(crate) login_request_schedule_routing:
        HashMap<Uuid, Vec<swage_storage::ResumedScheduleRouting>>,
    pub(crate) provider_rounds: Vec<swage_storage::ProviderRoundRecord>,
    pub(crate) provider_round_reasoning: Vec<(Uuid, swage_storage::ProviderRoundReasoning)>,
    pub(crate) provider_round_text: Vec<(Uuid, swage_storage::ProviderRoundText)>,
    pub(crate) session_variables: Vec<swage_storage::SessionVariable>,
    pub(crate) turn_queue: Vec<swage_storage::QueuedTurnInput>,
    /// Each drained input's source and admission decision, keyed by the
    /// batch turn that drained it, as the store's `turn_input_accounts`.
    pub(crate) turn_input_accounts:
        Vec<(Uuid, swage_storage::turn_input_account::TurnInputAccount)>,
    pub(crate) channel_messages: Vec<swage_storage::ChannelInboundMessage>,
}

/// A parent turn's copy on a branch.
struct BranchedTurn {
    id: Uuid,
    /// The copy keeps the parent's delivered account of how it ended, written
    /// after the final reply the cut includes.
    carries_ending: bool,
}

impl InMemoryDb {
    /// Whether `end` has come by `now`.
    fn is_over(&self, end: &swage_storage::KeptUntil, now: chrono::DateTime<chrono::Utc>) -> bool {
        use swage_storage::KeptUntil;
        match end {
            KeptUntil::Date { at } => *at <= now,
            KeptUntil::Conversation { session_id } => self
                .sessions
                .get(session_id)
                .is_none_or(|session| session.archived_at.is_some()),
            KeptUntil::Schedule { schedule_id } => {
                self.schedules.get(schedule_id).is_none_or(|schedule| {
                    let runs = || {
                        self.schedule_runs
                            .values()
                            .filter(|run| run.schedule_id == schedule.id)
                    };
                    let running = |run: &ScheduleRun| {
                        matches!(
                            run.state,
                            ScheduleRunState::Pending | ScheduleRunState::Running
                        )
                    };
                    let to_be_recorded = schedule.last_run_at.is_some_and(|fired| {
                        fired > now - chrono::Duration::minutes(1)
                            && !runs().any(|run| run.created_at >= fired)
                    });
                    schedule.status == ScheduleStatus::Completed
                        && !runs().any(running)
                        && !to_be_recorded
                })
            }
        }
    }

    fn thread_turns(&self, thread_id: Uuid) -> Vec<Turn> {
        let mut turns: Vec<Turn> = self
            .turns
            .values()
            .filter(|t| t.thread_id == thread_id)
            .cloned()
            .collect();
        turns.sort_by_key(|t| t.created_at);
        turns
    }

    fn thread_messages(&self, thread_id: Uuid) -> Vec<Message> {
        let mut msgs: Vec<Message> = self
            .messages
            .iter()
            .filter(|m| m.thread_id == thread_id)
            .cloned()
            .collect();
        msgs.sort_by_key(|m| m.position);
        msgs
    }

    /// Whether the conversation was stopped at or after `since`.
    fn stopped_since(&self, session_id: Uuid, since: chrono::DateTime<chrono::Utc>) -> bool {
        self.audit_events.iter().any(|event| {
            event.entity_kind == "session"
                && event.entity_id == session_id.to_string()
                && event.event_kind == swage_storage::TURN_STOP_REQUESTED
                && event.created_at >= since
        })
    }

    /// Stop events that reached `turn` (on `turn` itself or its conversation)
    /// at or after `turn.created_at`.
    fn stop_events_reaching_turn<'a>(
        &'a self,
        turn: &'a swage_storage::Turn,
    ) -> impl Iterator<Item = &'a swage_storage::AuditEvent> + 'a {
        let session = self
            .threads
            .get(&turn.thread_id)
            .map(|thread| thread.session_id.to_string());
        let turn_id = turn.id.to_string();
        let created_at = turn.created_at;
        self.audit_events.iter().filter(move |event| {
            event.event_kind == swage_storage::TURN_STOP_REQUESTED
                && event.created_at >= created_at
                && ((event.entity_kind == "session"
                    && session.as_deref() == Some(event.entity_id.as_str()))
                    || (event.entity_kind == "turn" && event.entity_id == turn_id))
        })
    }

    /// Whether the conversation's queue is held by a Stop at or after `since`.
    fn queue_stopped_since(&self, session_id: Uuid, since: chrono::DateTime<chrono::Utc>) -> bool {
        let session = session_id.to_string();
        let direct = self.audit_events.iter().any(|event| {
            event.event_kind == swage_storage::TURN_STOP_REQUESTED
                && event.created_at >= since
                && ((event.entity_kind == "session" && event.entity_id == session)
                    || (event.entity_kind == "turn"
                        && event.session_id == Some(session_id)
                        && event.metadata["hold_queue"] != false))
        });
        if direct {
            return true;
        }
        self.turns.values().any(|leaf| {
            if leaf.parent_turn_id.is_none()
                || (leaf.state != swage_storage::TurnState::Cancelled && leaf.state.is_terminal())
                || self
                    .threads
                    .get(&leaf.thread_id)
                    .is_none_or(|thread| thread.session_id != session_id)
            {
                return false;
            }
            let leaf_id = leaf.id.to_string();
            let opted_out = self.audit_events.iter().any(|event| {
                event.entity_kind == "turn"
                    && event.entity_id == leaf_id
                    && event.event_kind == swage_storage::TURN_STOP_REQUESTED
                    && event.metadata["hold_queue"] == false
            });
            if opted_out {
                return false;
            }
            let mut seen = std::collections::HashSet::new();
            let mut cursor = leaf.parent_turn_id;
            while let Some(anc_id) = cursor {
                if !seen.insert(anc_id) {
                    break;
                }
                let Some(anc) = self.turns.get(&anc_id) else {
                    break;
                };
                if self.stop_events_reaching_turn(anc).any(|event| {
                    event.created_at >= since
                        && leaf
                            .completed_at
                            .is_none_or(|done| done >= event.created_at)
                }) {
                    return true;
                }
                cursor = anc.parent_turn_id;
            }
            false
        })
    }

    fn session_queue(&self, session_id: Uuid) -> Vec<swage_storage::QueuedTurnInput> {
        let mut queued: Vec<_> = self
            .turn_queue
            .iter()
            .filter(|queued| queued.session_id == session_id)
            .cloned()
            .collect();
        queued.sort_by_key(|queued| queued.seq);
        queued
    }

    fn finish_branch_inputs(&mut self, source: Uuid, discard: bool) {
        if discard {
            self.messages
                .retain(|message| self.branch_input_sources.get(&message.id) != Some(&source));
        }
        self.branch_input_sources.retain(|_, id| *id != source);
    }

    /// Copy a turn whose reply or recorded request survives the cut. The
    /// anchor turn can retain its ending account and call settlements.
    /// A turn still held by the conversation can only become a prefix.
    fn branch_turn(
        &mut self,
        turn_id: Uuid,
        child_thread_id: Uuid,
        last_position: i32,
        through: chrono::DateTime<chrono::Utc>,
        is_inclusive_anchor_turn: bool,
        is_unsettled: bool,
        record_ids: &mut HashMap<Uuid, Uuid>,
    ) -> Option<BranchedTurn> {
        let parent = self.turns.get(&turn_id)?.clone();
        let mut written: Vec<&Message> = self
            .messages
            .iter()
            .filter(|message| {
                message.thread_id == parent.thread_id && message.turn_id == Some(turn_id)
            })
            .collect();
        written.sort_by_key(|message| message.position);
        let retained_count = written.partition_point(|message| message.position <= last_position);
        let (retained, beyond) = written.split_at(retained_count);
        let retained_reply = retained
            .iter()
            .rev()
            .find(|message| message.role == Role::Assistant)
            .map(|message| message.content.clone());
        let first_summary = self.stretches.get(&parent.thread_id).and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.stretch.turn_id == turn_id)
        });
        let has_activity = retained_reply.is_some()
            || first_summary.is_some_and(|entry| entry.written_at <= through);
        if !parent.state.is_terminal() && !has_activity {
            return None;
        }
        let reaches_settlement = is_inclusive_anchor_turn
            && retained_reply.is_some()
            && swage_storage::model::ending_account_start(&written, |message| {
                swage_storage::model::TurnRow {
                    reply: message.role == Role::Assistant,
                    origin: message.origin,
                    delivered: message.delivered,
                }
            }) <= retained_count;
        let is_request = |message: &Message| message.role == Role::User && !message.delivered;
        let omitted_input = beyond.iter().any(|message| is_request(message));
        let (user_input, inbound_audit) = if omitted_input {
            let inputs: Vec<(&str, bool)> = retained
                .iter()
                .filter(|message| is_request(message))
                .map(|message| {
                    (
                        message.content.as_str(),
                        message.origin == swage_storage::MessageOrigin::User,
                    )
                })
                .collect();
            swage_storage::branch_copy::retained_batch_input(&inputs, parent.inbound_audit.clone())
        } else {
            (parent.user_input.clone(), parent.inbound_audit.clone())
        };
        let notice_times = self
            .step_failure_notice_recorded_at
            .get(&turn_id)
            .cloned()
            .unwrap_or_default();
        let later_activity = self.tool_calls.iter().any(|call| {
            call.turn_id == turn_id
                && (call.created_at > through
                    || (self
                        .tool_call_settled_at
                        .get(&call.id)
                        .is_some_and(|settled| *settled > through)
                        && !reaches_settlement))
        }) || self
            .provider_round_text_recorded_at
            .iter()
            .any(|((turn, _), recorded)| *turn == turn_id && *recorded > through)
            || notice_times.iter().any(|recorded| *recorded > through);
        let ends_on_reply = retained_reply.as_ref().is_some_and(|reply| {
            (reaches_settlement
                || retained
                    .last()
                    .is_some_and(|last| last.role == Role::Assistant))
                && parent
                    .assistant_response
                    .as_ref()
                    .is_none_or(|text| text == reply)
        });
        let keeps_turn_outcome = parent.state.is_terminal()
            && parent.state != TurnState::BranchPrefix
            && !is_unsettled
            && (reaches_settlement || beyond.is_empty())
            && !later_activity
            && (parent.completed_at.is_some_and(|ended| ended <= through) || ends_on_reply);
        let keeps_activity = keeps_turn_outcome || has_activity;
        let cut = (!keeps_turn_outcome).then_some(through);
        let within_cut =
            |recorded: &chrono::DateTime<chrono::Utc>| cut.is_none_or(|cut| *recorded <= cut);
        let kept_notices: Vec<(String, chrono::DateTime<chrono::Utc>)> = if keeps_activity {
            parent
                .step_failure_notices
                .iter()
                .cloned()
                .zip(notice_times)
                .filter(|(_, recorded)| within_cut(recorded))
                .collect()
        } else {
            Vec::new()
        };
        let child_turn_id = Uuid::new_v4();
        let child = Turn {
            id: child_turn_id,
            thread_id: child_thread_id,
            agent_id: parent.agent_id,
            state: if keeps_turn_outcome {
                parent.state.clone()
            } else {
                TurnState::BranchPrefix
            },
            user_input,
            inbound_audit,
            assistant_response: if keeps_turn_outcome {
                parent.assistant_response
            } else {
                retained_reply
            },
            input_tokens: parent.input_tokens.filter(|_| keeps_turn_outcome),
            output_tokens: parent.output_tokens.filter(|_| keeps_turn_outcome),
            cost_microcents: parent.cost_microcents.filter(|_| keeps_turn_outcome),
            known_cost_microcents: parent.known_cost_microcents.filter(|_| keeps_turn_outcome),
            structured_output: parent.structured_output.filter(|_| keeps_turn_outcome),
            // A branch copy has no parent delegation or execution of its own.
            parent_turn_id: None,
            delegated_input_tokens: None,
            delegated_output_tokens: None,
            execution_isolation: None,
            provider_failure: parent.provider_failure.filter(|_| keeps_turn_outcome),
            failure_message: parent.failure_message.filter(|_| keeps_turn_outcome),
            attribution: Default::default(),
            resume_delegation: false,
            waited_helpers: 0,
            created_at: parent.created_at,
            completed_at: parent.completed_at.filter(|_| keeps_turn_outcome),
            step_failure_notices: kept_notices
                .iter()
                .map(|(notice, _)| notice.clone())
                .collect(),
            branch_source_turn_id: parent.branch_source_turn_id.or(Some(turn_id)),
        };
        self.turns.insert(child_turn_id, child);
        self.turns_written.push(child_turn_id);
        if let Some(opening) = self.turn_openings.get(&turn_id).cloned() {
            self.turn_openings.insert(
                child_turn_id,
                TurnOpeningRecord {
                    turn_id: child_turn_id,
                    ..opening
                },
            );
        }
        if self.history_compacted.contains(&turn_id) && first_summary.is_none() {
            self.history_compacted.insert(child_turn_id);
        }
        self.step_failure_notice_recorded_at.insert(
            child_turn_id,
            kept_notices
                .into_iter()
                .map(|(_, recorded)| recorded)
                .collect(),
        );
        if keeps_activity {
            self.copy_tool_calls_for_branch(turn_id, child_turn_id, cut, record_ids);
            self.copy_round_replies_for_branch(turn_id, child_turn_id, cut);
        }
        if keeps_turn_outcome {
            let settled_at = parent
                .completed_at
                .map_or(through, |ended| ended.min(through));
            self.settle_branch_calls(child_turn_id, &parent.state, settled_at);
        }
        Some(BranchedTurn {
            id: child_turn_id,
            carries_ending: keeps_turn_outcome && reaches_settlement,
        })
    }

    /// The tool calls made by the cut, with the results settled by then and
    /// each model replay pointed at the branch's copy, as SQLite copies them.
    fn copy_tool_calls_for_branch(
        &mut self,
        turn_id: Uuid,
        child_turn_id: Uuid,
        cut: Option<chrono::DateTime<chrono::Utc>>,
        record_ids: &mut HashMap<Uuid, Uuid>,
    ) {
        let calls: Vec<ToolCallRecord> = self
            .tool_calls
            .iter()
            .filter(|call| call.turn_id == turn_id && cut.is_none_or(|cut| call.created_at <= cut))
            .cloned()
            .collect();
        let child = child_turn_id.to_string();
        for call in calls {
            let settled_at = self.tool_call_settled_at.get(&call.id).copied();
            let keeps_result =
                cut.is_none_or(|cut| settled_at.is_some_and(|settled| settled <= cut));
            let id = Uuid::new_v4();
            record_ids.insert(call.id, id);
            let copy = if keeps_result {
                ToolCallRecord {
                    id,
                    turn_id: child_turn_id,
                    model_result: call.model_result.clone().map(|stored| {
                        swage_storage::branch_copy::branch_model_replay(
                            stored,
                            &child,
                            &call.call_id,
                            id,
                        )
                    }),
                    ..call
                }
            } else {
                ToolCallRecord {
                    id,
                    turn_id: child_turn_id,
                    result: None,
                    model_result: None,
                    status: None,
                    duration_ms: None,
                    truncated: false,
                    total_bytes: None,
                    execution: None,
                    admitted_as: None,
                    ..call
                }
            };
            if keeps_result && let Some(settled_at) = settled_at {
                self.tool_call_settled_at.insert(id, settled_at);
            }
            self.tool_calls.push(copy);
        }
    }

    /// Record missing results on a copy that keeps its turn's ending.
    fn settle_branch_calls(
        &mut self,
        child_turn_id: Uuid,
        state: &TurnState,
        settled_at: chrono::DateTime<chrono::Utc>,
    ) {
        let (result, status) = started_call_settlement(state);
        for call in self
            .tool_calls
            .iter_mut()
            .filter(|call| call.turn_id == child_turn_id && call.status.is_none())
        {
            let (model_result, execution) = started_call_settled_record(
                child_turn_id,
                &call.call_id,
                call.id,
                call.execution.take(),
                result,
                status,
            );
            call.result = Some(result.to_owned());
            call.model_result = Some(model_result);
            call.status = Some(status.to_owned());
            call.duration_ms = Some(0);
            call.truncated = false;
            call.total_bytes = None;
            call.execution = execution;
            self.tool_call_settled_at.insert(call.id, settled_at);
        }
    }

    /// The provider round text recorded by the cut, and the reasoning of
    /// those rounds, as SQLite copies them.
    fn copy_round_replies_for_branch(
        &mut self,
        turn_id: Uuid,
        child_turn_id: Uuid,
        cut: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        let rounds: Vec<(i64, chrono::DateTime<chrono::Utc>)> = self
            .provider_round_text_recorded_at
            .iter()
            .filter(|((turn, _), recorded)| {
                *turn == turn_id && cut.is_none_or(|cut| **recorded <= cut)
            })
            .map(|((_, round), recorded)| (*round, *recorded))
            .collect();
        for (round, recorded) in rounds {
            let texts: Vec<_> = self
                .provider_round_text
                .iter()
                .filter(|(turn, kept)| *turn == turn_id && kept.round == round)
                .map(|(_, kept)| (child_turn_id, kept.clone()))
                .collect();
            let reasoning: Vec<_> = self
                .provider_round_reasoning
                .iter()
                .filter(|(turn, kept)| *turn == turn_id && kept.round == round)
                .map(|(_, kept)| (child_turn_id, kept.clone()))
                .collect();
            self.provider_round_text.extend(texts);
            self.provider_round_reasoning.extend(reasoning);
            self.provider_round_text_recorded_at
                .insert((child_turn_id, round), recorded);
        }
    }
}

impl MockStorage {
    fn check_message_lists(&self) -> Result<(), StorageError> {
        if self.fail_message_lists.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected message list failure".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn new() -> Self {
        Self {
            secret_values: Default::default(),
            db: Mutex::new(InMemoryDb::default()),
            remove_completed_turn_on_read: AtomicBool::new(false),
            fail_next_turn_read: AtomicBool::new(false),
            fail_next_response_write: AtomicBool::new(false),
            fail_next_ending: AtomicBool::new(false),
            fail_turn_state_writes: AtomicBool::new(false),
            fail_failure_message_writes: AtomicBool::new(false),
            turn_state_write_calls: AtomicUsize::new(0),
            terminal_writes: std::sync::Mutex::new(Vec::new()),
            idle_thread_state_write_calls: AtomicUsize::new(0),
            activity_write: Mutex::new(()),
            fail_inbound_audit_writes: AtomicBool::new(false),
            fail_append_message_at: AtomicUsize::new(0),
            append_message_calls: AtomicUsize::new(0),
            fail_message_lists: AtomicBool::new(false),
            fail_session_variable_lists: AtomicBool::new(false),
            fail_secret_reads: AtomicBool::new(false),
            fail_audit_writes: AtomicBool::new(false),
            fail_audit_reads: AtomicBool::new(false),
            fail_audit_writes_of_kind: std::sync::Mutex::new(None),
            fail_snapshot_writes: AtomicBool::new(false),
            snapshot_write_count: AtomicUsize::new(0),
            update_tokens_count: AtomicUsize::new(0),
            fail_tool_call_settlement: AtomicBool::new(false),
            fail_tool_call_creates: AtomicBool::new(false),
            fail_provider_round_writes: AtomicBool::new(false),
            fail_workflow_attempt_writes: AtomicBool::new(false),
            last_snapshot_list_limit: AtomicUsize::new(0),
            approval_read_barrier: std::sync::Mutex::new(None),
            fail_next_approval_write: AtomicBool::new(false),
            pause_approved_writes: AtomicBool::new(false),
            approved_write_release: Notify::new(),
            approved_write_started: Notify::new(),
            interrupted_turn_writes: AtomicUsize::new(0),
            pause_structured_output_writes: AtomicBool::new(false),
            pause_after_enqueue: AtomicBool::new(false),
            fail_next_queue_take: AtomicBool::new(false),
            fail_settled_accounts_once: AtomicBool::new(false),
            enqueue_committed: tokio::sync::Notify::new(),
            enqueue_release: tokio::sync::Notify::new(),
            structured_output_write_started: Notify::new(),
            structured_output_write_release: Notify::new(),
            require_result_working_directory: AtomicBool::new(false),
            result_created_without_working_directory: AtomicBool::new(false),
        }
    }

    pub(crate) fn fail_next_response_write(&self) {
        self.fail_next_response_write.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_next_turn_read(&self) {
        self.fail_next_turn_read.store(true, Ordering::SeqCst);
    }

    /// Lose a real completed row when its state is reconstructed.
    pub(crate) fn remove_completed_turn_on_read(&self) {
        self.remove_completed_turn_on_read
            .store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_turn_state_writes(&self) {
        self.fail_turn_state_writes.store(true, Ordering::SeqCst);
    }

    pub(crate) fn allow_turn_state_writes(&self) {
        self.fail_turn_state_writes.store(false, Ordering::SeqCst);
    }

    /// Refuse writes of a turn’s failure message.
    pub(crate) fn fail_failure_message_writes(&self) {
        self.fail_failure_message_writes
            .store(true, Ordering::SeqCst);
    }

    pub(crate) fn allow_failure_message_writes(&self) {
        self.fail_failure_message_writes
            .store(false, Ordering::SeqCst);
    }

    fn refuse_failure_message_write(&self) -> Result<(), StorageError> {
        if self.fail_failure_message_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected failure message write failure".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn turn_state_write_calls(&self) -> usize {
        self.turn_state_write_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn idle_thread_state_write_calls(&self) -> usize {
        self.idle_thread_state_write_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn fail_inbound_audit_writes(&self) {
        self.fail_inbound_audit_writes.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_append_message_at(&self, call: usize) {
        self.fail_append_message_at.store(call, Ordering::SeqCst);
    }

    pub(crate) fn fail_message_lists(&self) {
        self.fail_message_lists.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_session_variable_lists(&self) {
        self.fail_session_variable_lists
            .store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_secret_reads(&self) {
        self.fail_secret_reads.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_audit_writes(&self) {
        self.fail_audit_writes.store(true, Ordering::SeqCst);
    }

    /// Fail only the audit writes of one event kind, so a test can lose a
    /// record while the trail stays writable for what reports the loss.
    pub(crate) fn fail_audit_writes_of(&self, event_kind: &'static str) {
        *self.fail_audit_writes_of_kind.lock().unwrap() = Some(event_kind);
    }

    pub(crate) fn allow_audit_writes_of_every_kind(&self) {
        *self.fail_audit_writes_of_kind.lock().unwrap() = None;
    }

    pub(crate) fn fail_workflow_attempt_writes(&self) {
        self.fail_workflow_attempt_writes
            .store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_snapshot_writes(&self) {
        self.fail_snapshot_writes.store(true, Ordering::SeqCst);
    }

    pub(crate) fn allow_snapshot_writes(&self) {
        self.fail_snapshot_writes.store(false, Ordering::SeqCst);
    }

    pub(crate) fn snapshot_write_count(&self) -> usize {
        self.snapshot_write_count.load(Ordering::SeqCst)
    }

    pub(crate) fn update_tokens_count(&self) -> usize {
        self.update_tokens_count.load(Ordering::SeqCst)
    }

    /// Refuse every tool-call row creation from now on.
    pub(crate) fn fail_tool_call_creates(&self) {
        self.fail_tool_call_creates.store(true, Ordering::SeqCst);
    }

    /// Refuse every tool-call settlement from now on.
    pub(crate) fn fail_tool_call_settlement(&self) {
        self.fail_tool_call_settlement.store(true, Ordering::SeqCst);
    }

    /// Each terminal state written so far, with what the turn's row held
    /// as it was written: what a reader that met that state first found.
    pub(crate) fn terminal_writes(&self) -> Vec<TerminalWrite> {
        self.terminal_writes.lock().unwrap().clone()
    }

    /// Hold the next queued input after its row is committed, as a slow
    /// store would, until `release_enqueue`.
    pub(crate) fn fail_next_queue_take(&self) {
        self.fail_next_queue_take.store(true, Ordering::SeqCst);
    }

    pub(crate) fn pause_after_enqueue(&self) {
        self.pause_after_enqueue.store(true, Ordering::SeqCst);
    }

    pub(crate) async fn wait_for_enqueue(&self) {
        self.enqueue_committed.notified().await;
    }

    pub(crate) fn release_enqueue(&self) {
        self.enqueue_release.notify_one();
    }

    pub(crate) fn pause_structured_output_writes(&self) {
        self.pause_structured_output_writes
            .store(true, Ordering::SeqCst);
    }

    pub(crate) async fn wait_for_structured_output_write(&self) {
        self.structured_output_write_started.notified().await;
    }

    pub(crate) fn release_structured_output_write(&self) {
        self.structured_output_write_release.notify_one();
    }

    pub(crate) fn require_result_working_directory(&self) {
        self.require_result_working_directory
            .store(true, Ordering::SeqCst);
    }

    pub(crate) fn result_was_created_without_working_directory(&self) -> bool {
        self.result_created_without_working_directory
            .load(Ordering::SeqCst)
    }

    pub(crate) fn last_snapshot_list_limit(&self) -> usize {
        self.last_snapshot_list_limit.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TopicStore for MockStorage {
    async fn create(&self, topic: NewTopic) -> Result<Topic, StorageError> {
        let p = Topic {
            id: Uuid::new_v4(),
            name: topic.name,
            description: String::new(),
            is_general: false,
            slug: topic.slug,
            tags: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        self.db.lock().await.topics.insert(p.id, p.clone());
        Ok(p)
    }

    async fn get(&self, id: Uuid) -> Result<Option<Topic>, StorageError> {
        Ok(self.db.lock().await.topics.get(&id).cloned())
    }

    async fn get_by_name(&self, name: &str) -> Result<Option<Topic>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .topics
            .values()
            .find(|p| p.name == name)
            .cloned())
    }

    async fn list_scopes(&self) -> Result<Vec<Topic>, StorageError> {
        let mut scopes: Vec<Topic> = self.db.lock().await.topics.values().cloned().collect();
        scopes.sort_by_key(|topic| (!topic.is_general, topic.created_at));
        Ok(scopes)
    }

    async fn general_scope(&self) -> Result<Topic, StorageError> {
        if let Some(p) = self
            .db
            .lock()
            .await
            .topics
            .values()
            .find(|topic| topic.is_general)
            .cloned()
        {
            return Ok(p);
        }
        let topic = Topic {
            id: Uuid::new_v4(),
            name: "general".to_string(),
            description: String::new(),
            is_general: true,
            slug: "general".into(),
            tags: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        self.db.lock().await.topics.insert(topic.id, topic.clone());
        Ok(topic)
    }

    async fn list_all(&self) -> Result<Vec<Topic>, StorageError> {
        let mut topics: Vec<Topic> = self
            .db
            .lock()
            .await
            .topics
            .values()
            .filter(|topic| !topic.is_general)
            .cloned()
            .collect();
        topics.sort_by_key(|p| p.created_at);
        Ok(topics)
    }

    async fn get_by_slug(&self, slug: &str) -> Result<Option<Topic>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .topics
            .values()
            .find(|p| p.slug == slug)
            .cloned())
    }

    async fn update(
        &self,
        id: Uuid,
        name: Option<String>,
        description: Option<String>,
        slug: Option<TopicSlug>,
        tags: Option<swage_storage::store::TopicTags>,
    ) -> Result<Topic, StorageError> {
        let mut db = self.db.lock().await;
        match db.topics.get_mut(&id) {
            None => Err(StorageError::NotFound {
                entity: "Topic".into(),
                id: id.to_string(),
            }),
            Some(p) => {
                if let Some(n) = name {
                    p.name = n;
                }
                if let Some(d) = description {
                    p.description = d;
                }
                if let Some(s) = slug {
                    p.slug = s;
                }
                if let Some(t) = tags {
                    p.tags = t.apply(std::mem::take(&mut p.tags));
                }
                p.updated_at = chrono::Utc::now();
                Ok(p.clone())
            }
        }
    }

    async fn check_deletable(&self, id: Uuid) -> Result<(), StorageError> {
        match self.db.lock().await.topics.get(&id) {
            Some(topic) if topic.is_general => Err(StorageError::ConstraintViolation(
                "The general scope is not a topic and cannot be deleted.".into(),
            )),
            _ => Ok(()),
        }
    }

    async fn delete(&self, id: Uuid) -> Result<swage_storage::TopicDeletion, StorageError> {
        self.check_deletable(id).await?;
        let mut db = self.db.lock().await;
        if db.topics.remove(&id).is_none() {
            return Ok(swage_storage::TopicDeletion::NotFound);
        }
        Ok(swage_storage::TopicDeletion::Deleted {
            sessions: db
                .sessions
                .values()
                .filter(|session| session.topic_id == id)
                .map(|session| session.id)
                .collect(),
        })
    }
}

#[async_trait]
impl SessionStore for MockStorage {
    async fn create_session_with_runtime(
        &self,
        session: NewSession,
        runtime: swage_storage::SessionRuntime,
    ) -> Result<Session, StorageError> {
        let s = Session {
            id: Uuid::new_v4(),
            topic_id: session.topic_id,
            agent_id: session.agent_id,
            origin: session.origin,
            dispatch_bounds: runtime.dispatch_bounds,
            delegated_selection: runtime.delegated_selection,
            archived_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            metadata: session.metadata,
            selected_model_id: None,
            unmatched_model_choice: None,
            active_workspace_attachment_id: session.active_workspace_attachment_id,
            permission_preset: None,
            ask_before_changes: false,
        };
        self.db.lock().await.sessions.insert(s.id, s.clone());
        Ok(s)
    }

    async fn create_conversation_session(
        &self,
        session: NewSession,
        selected_model_id: Option<String>,
    ) -> Result<Session, StorageError> {
        let session = self.create_session(session).await?;
        let session = self
            .set_session_selected_model(session.id, selected_model_id)
            .await?;
        ThreadStore::create(
            self,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await?;
        Ok(session)
    }

    async fn list_recent_sessions(
        &self,
        listing: swage_storage::SessionListing,
    ) -> Result<Vec<swage_storage::SessionActivity>, StorageError> {
        let db = self.db.lock().await;
        let mut activities: Vec<swage_storage::SessionActivity> = db
            .sessions
            .values()
            .filter(|session| {
                listing
                    .topic_id
                    .is_none_or(|topic| session.topic_id == topic)
            })
            .filter(|session| {
                listing.include_archived || session.archived_at.is_some() == listing.archived
            })
            .map(|session| {
                let thread_ids: Vec<Uuid> = db
                    .threads
                    .values()
                    .filter(|thread| thread.session_id == session.id)
                    .map(|thread| thread.id)
                    .collect();
                let latest = db
                    .messages
                    .iter()
                    .filter(|message| thread_ids.contains(&message.thread_id))
                    .filter(|message| matches!(message.role, Role::User | Role::Assistant))
                    .max_by_key(|message| (message.created_at, message.position));
                let has_interrupted_turn = db.turns.values().any(|turn| {
                    thread_ids.contains(&turn.thread_id) && turn.state == TurnState::Interrupted
                });
                let mut turns: Vec<_> = db
                    .turns
                    .values()
                    .filter(|turn| thread_ids.contains(&turn.thread_id))
                    .collect();
                turns.sort_by_key(|turn| {
                    (
                        std::cmp::Reverse(turn.created_at),
                        db.threads[&turn.thread_id].created_at,
                    )
                });
                let latest_turn = turns
                    .first()
                    .map(|turn| swage_storage::SessionTurnActivity {
                        id: turn.id,
                        state: turn.state.clone(),
                    });
                let active_turn = turns
                    .iter()
                    .find(|turn| {
                        matches!(
                            turn.state,
                            TurnState::Processing
                                | TurnState::Delegating
                                | TurnState::AwaitingApproval
                        )
                    })
                    .map(|turn| swage_storage::SessionTurnActivity {
                        id: turn.id,
                        state: turn.state.clone(),
                    });
                swage_storage::SessionActivity {
                    has_processing_turn: active_turn.is_some(),
                    active_turn,
                    latest_turn,
                    last_activity: latest.map_or(session.created_at, |message| message.created_at),
                    latest_message: latest.map(|message| message.content.clone()),
                    opening_message: None,
                    has_interrupted_turn,
                    session: session.clone(),
                }
            })
            .collect();
        activities.sort_by(|a, b| {
            b.last_activity
                .cmp(&a.last_activity)
                .then(b.session.created_at.cmp(&a.session.created_at))
        });
        Ok(activities)
    }

    async fn get_session_activity(
        &self,
        id: Uuid,
    ) -> Result<Option<swage_storage::SessionActivity>, StorageError> {
        let archived = self
            .db
            .lock()
            .await
            .sessions
            .get(&id)
            .map(|session| session.archived_at.is_some());
        let Some(archived) = archived else {
            return Ok(None);
        };
        Ok(self
            .list_recent_sessions(swage_storage::SessionListing {
                topic_id: None,
                archived,
                include_archived: false,
            })
            .await?
            .into_iter()
            .find(|activity| activity.session.id == id))
    }

    async fn archive_inactive_sessions(
        &self,
        inactive_before: chrono::DateTime<chrono::Utc>,
        exempt: &[Uuid],
    ) -> Result<Vec<Uuid>, StorageError> {
        let inactive: Vec<Uuid> = self
            .list_recent_sessions(swage_storage::SessionListing::default())
            .await?
            .into_iter()
            .filter(|activity| activity.last_activity < inactive_before)
            .map(|activity| activity.session.id)
            .filter(|id| !exempt.contains(id))
            .collect();
        let mut db = self.db.lock().await;
        for id in &inactive {
            if let Some(session) = db.sessions.get_mut(id) {
                session.archived_at = Some(chrono::Utc::now());
            }
        }
        Ok(inactive)
    }

    async fn unarchive_session(&self, id: Uuid) -> Result<bool, StorageError> {
        let mut db = self.db.lock().await;
        match db.sessions.get_mut(&id) {
            Some(session) if session.archived_at.is_some() => {
                session.archived_at = None;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn get_session(&self, id: Uuid) -> Result<Option<Session>, StorageError> {
        Ok(self.db.lock().await.sessions.get(&id).cloned())
    }

    async fn list_by_topic(&self, topic_id: Uuid) -> Result<Vec<Session>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .sessions
            .values()
            .filter(|s| s.topic_id == topic_id)
            .cloned()
            .collect())
    }

    async fn list_sessions_by_agent_id(
        &self,
        agent_id: &str,
    ) -> Result<Vec<Session>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .sessions
            .values()
            .filter(|s| s.agent_id == agent_id)
            .cloned()
            .collect())
    }

    /// Follows delegation and memory passes; this store holds no workflow
    /// run for a worker to be reached through.
    async fn list_sessions_set_going_by(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Session>, StorageError> {
        let db = self.db.lock().await;
        let Some(asked) = db.sessions.get(&session_id) else {
            return Ok(Vec::new());
        };
        let mut listed = vec![asked.clone()];
        let mut reached = 0;
        while reached < listed.len() {
            let above = listed[reached].id;
            reached += 1;
            let mut below: Vec<Session> = db
                .sessions
                .values()
                .filter(|session| match &session.origin {
                    swage_storage::SessionOrigin::Delegation { parent_session_id } => {
                        *parent_session_id == above
                    }
                    swage_storage::SessionOrigin::MemoryCuration {
                        attended_session_id,
                    } => *attended_session_id == Some(above),
                    _ => false,
                })
                .filter(|session| listed.iter().all(|known| known.id != session.id))
                .cloned()
                .collect();
            below.sort_by_key(|session| (session.created_at, session.id));
            listed.extend(below);
        }
        Ok(listed)
    }

    async fn delete_session(&self, id: Uuid) -> Result<bool, StorageError> {
        let mut db = self.db.lock().await;
        let db = &mut *db;
        db.stretches
            .retain(|thread, _| db.threads.get(thread).is_none_or(|t| t.session_id != id));
        Ok(db.sessions.remove(&id).is_some())
    }

    async fn update_activity(&self, id: Uuid) -> Result<(), StorageError> {
        let _write = self.activity_write.lock().await;
        if let Some(session) = self.db.lock().await.sessions.get_mut(&id) {
            session.updated_at = chrono::Utc::now();
        }
        Ok(())
    }

    async fn set_session_metadata_key(
        &self,
        id: Uuid,
        key: &str,
        value: serde_json::Value,
    ) -> Result<Session, StorageError> {
        let mut db = self.db.lock().await;
        let session = db
            .sessions
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })?;
        let metadata = session
            .metadata
            .get_or_insert_with(|| serde_json::json!({}));
        metadata[key] = value;
        Ok(session.clone())
    }

    async fn clear_session_metadata_key(
        &self,
        id: Uuid,
        key: &str,
    ) -> Result<Session, StorageError> {
        let mut db = self.db.lock().await;
        let session = db
            .sessions
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })?;
        if let Some(metadata) = session.metadata.as_mut().and_then(|m| m.as_object_mut()) {
            metadata.remove(key);
        }
        Ok(session.clone())
    }

    async fn set_session_metadata(
        &self,
        id: Uuid,
        metadata: Option<serde_json::Value>,
    ) -> Result<Session, StorageError> {
        let mut db = self.db.lock().await;
        let session = db
            .sessions
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })?;
        session.metadata = metadata;
        session.updated_at = chrono::Utc::now();
        Ok(session.clone())
    }

    async fn set_session_active_workspace(
        &self,
        id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Result<Session, StorageError> {
        let mut db = self.db.lock().await;
        let session = db
            .sessions
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })?;
        session.active_workspace_attachment_id = workspace_id;
        session.updated_at = chrono::Utc::now();
        Ok(session.clone())
    }

    async fn set_session_selected_model(
        &self,
        id: Uuid,
        selected_model_id: Option<String>,
    ) -> Result<Session, StorageError> {
        let mut db = self.db.lock().await;
        let session = db
            .sessions
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })?;
        if selected_model_id.is_some() {
            session.unmatched_model_choice = None;
        }
        session.selected_model_id = selected_model_id;
        session.updated_at = chrono::Utc::now();
        Ok(session.clone())
    }

    async fn change_session_model(
        &self,
        id: Uuid,
        model: Option<String>,
        metadata: Vec<(&'static str, Option<serde_json::Value>)>,
        records: Vec<swage_storage::NewAuditEvent>,
    ) -> Result<Session, StorageError> {
        if !records.is_empty() && self.fail_audit_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed("audit write failed".into()));
        }
        for (key, value) in metadata {
            match value {
                Some(value) => self.set_session_metadata_key(id, key, value).await?,
                None => self.clear_session_metadata_key(id, key).await?,
            };
        }
        let session = self.set_session_selected_model(id, model).await?;
        for record in records {
            swage_storage::AuditStore::create_audit_event(self, record).await?;
        }
        Ok(session)
    }

    async fn set_session_permission_preset(
        &self,
        id: Uuid,
        choice: swage_protocol::client::permission::PermissionChoice,
    ) -> Result<Session, StorageError> {
        let mut db = self.db.lock().await;
        let session = db
            .sessions
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })?;
        session.permission_preset = Some(choice.preset);
        session.ask_before_changes = choice.ask_before_changes;
        Ok(session.clone())
    }

    async fn initialise_session_permission_preset(
        &self,
        id: Uuid,
        choice: swage_protocol::client::permission::PermissionChoice,
    ) -> Result<Session, StorageError> {
        let mut db = self.db.lock().await;
        let session = db
            .sessions
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })?;
        if session.permission_preset.is_none() {
            session.permission_preset = Some(choice.preset);
            session.ask_before_changes = choice.ask_before_changes;
        }
        Ok(session.clone())
    }

    async fn find_session_by_channel_origin(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Option<Session>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .sessions
            .values()
            .find(|session| {
                let Some(origin) = session
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("channel_origin"))
                else {
                    return false;
                };
                origin.get("integration").and_then(|value| value.as_str()) == Some(integration)
                    && origin.get("account").and_then(|value| value.as_str()) == Some(account)
                    && origin.get("conversation").and_then(|value| value.as_str())
                        == Some(conversation)
            })
            .cloned())
    }
}

#[async_trait]
impl WorkspaceAttachmentStore for MockStorage {
    async fn change_workspace_attachment(
        &self,
        _: swage_storage::store::WorkspaceAttachmentChange,
        _: swage_storage::store::WorkspaceAttachmentAudit,
    ) -> Result<WorkspaceAttachment, swage_storage::store::WorkspaceAttachmentChangeError> {
        unimplemented!("operator workspace changes use SQLite in gateway tests")
    }

    async fn create_workspace_attachment(
        &self,
        workspace: NewWorkspaceAttachment,
    ) -> Result<WorkspaceAttachment, StorageError> {
        let now = chrono::Utc::now();
        let record = WorkspaceAttachment {
            id: Uuid::new_v4(),
            topic_id: workspace.topic_id,
            label: workspace.label,

            path: workspace.path.clone(),
            canonical_path: workspace.path,
            is_missing: false,
            is_default: false,
            permissions: workspace.permissions,
            is_trusted: workspace.is_trusted,
            created_at: now,
            updated_at: now,
        };
        self.db
            .lock()
            .await
            .workspace_attachments
            .insert(record.id, record.clone());
        Ok(record)
    }

    async fn get_workspace_attachment(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkspaceAttachment>, StorageError> {
        Ok(self.db.lock().await.workspace_attachments.get(&id).cloned())
    }

    async fn list_workspace_attachments_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkspaceAttachment>, StorageError> {
        let mut workspaces = self
            .db
            .lock()
            .await
            .workspace_attachments
            .values()
            .filter(|workspace| workspace.topic_id == topic_id)
            .cloned()
            .collect::<Vec<_>>();
        workspaces.sort_by_key(|workspace| workspace.created_at);
        Ok(workspaces)
    }

    async fn set_workspace_trust(
        &self,
        id: Uuid,
        is_trusted: bool,
    ) -> Result<WorkspaceAttachment, StorageError> {
        let mut db = self.db.lock().await;
        let workspace =
            db.workspace_attachments
                .get_mut(&id)
                .ok_or_else(|| StorageError::NotFound {
                    entity: "workspace_attachment".to_string(),
                    id: id.to_string(),
                })?;
        workspace.is_trusted = is_trusted;
        workspace.updated_at = chrono::Utc::now();
        Ok(workspace.clone())
    }

    async fn relink_workspace_attachment(
        &self,
        id: Uuid,
        path: String,
    ) -> Result<WorkspaceAttachment, StorageError> {
        let mut db = self.db.lock().await;
        let workspace =
            db.workspace_attachments
                .get_mut(&id)
                .ok_or_else(|| StorageError::NotFound {
                    entity: "workspace_attachment".to_string(),
                    id: id.to_string(),
                })?;
        workspace.path = path.clone();
        workspace.canonical_path = path;
        workspace.is_missing = false;
        workspace.updated_at = chrono::Utc::now();
        Ok(workspace.clone())
    }

    async fn set_workspace_missing_state(
        &self,
        id: Uuid,
        is_missing: bool,
    ) -> Result<WorkspaceAttachment, StorageError> {
        let mut db = self.db.lock().await;
        let workspace =
            db.workspace_attachments
                .get_mut(&id)
                .ok_or_else(|| StorageError::NotFound {
                    entity: "workspace_attachment".to_string(),
                    id: id.to_string(),
                })?;
        workspace.is_missing = is_missing;
        workspace.updated_at = chrono::Utc::now();
        Ok(workspace.clone())
    }

    async fn set_topic_default_workspace(
        &self,
        topic_id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        if let Some(workspace_id) = workspace_id {
            let workspace = db.workspace_attachments.get(&workspace_id).ok_or_else(|| {
                StorageError::NotFound {
                    entity: "workspace_attachment".to_string(),
                    id: workspace_id.to_string(),
                }
            })?;
            if workspace.topic_id != topic_id {
                return Err(StorageError::ConstraintViolation(format!(
                    "workspace attachment {workspace_id} does not belong to topic {topic_id}"
                )));
            }
        }
        for workspace in db.workspace_attachments.values_mut() {
            if workspace.topic_id == topic_id {
                workspace.is_default = Some(workspace.id) == workspace_id;
                workspace.updated_at = chrono::Utc::now();
            }
        }
        Ok(())
    }

    async fn delete_workspace_attachment(&self, id: Uuid) -> Result<bool, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .workspace_attachments
            .remove(&id)
            .is_some())
    }
}

#[async_trait]
impl DeviceStore for MockStorage {
    async fn upsert_device(
        &self,
        device: NewDeviceRegistration,
    ) -> Result<DeviceRegistration, StorageError> {
        let registration = DeviceRegistration {
            device_id: device.device_id,
            label: device.label,
            kind: device.kind,
            shared_token: device.shared_token,
            workspace_root: device.workspace_root,
            workspace_roots: device.workspace_roots,
            capabilities: device.capabilities,
            registered_at: chrono::Utc::now(),
        };
        self.db
            .lock()
            .await
            .devices
            .insert(registration.device_id.clone(), registration.clone());
        Ok(registration)
    }

    async fn list_devices(&self) -> Result<Vec<DeviceRegistration>, StorageError> {
        let mut devices: Vec<DeviceRegistration> =
            self.db.lock().await.devices.values().cloned().collect();
        devices.sort_by(|left, right| {
            left.registered_at
                .cmp(&right.registered_at)
                .then_with(|| left.device_id.cmp(&right.device_id))
        });
        Ok(devices)
    }

    async fn set_device_capabilities(&self, _: &str, _: Vec<String>) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn delete_device(&self, device_id: &str) -> Result<bool, StorageError> {
        Ok(self.db.lock().await.devices.remove(device_id).is_some())
    }
}

#[async_trait]
impl ChannelLinkStore for MockStorage {
    async fn save_channel_link_code(
        &self,
        _: swage_storage::model::ChannelLinkCode,
    ) -> Result<(), StorageError> {
        unimplemented!()
    }
    async fn list_channel_link_codes(
        &self,
    ) -> Result<Vec<swage_storage::model::ChannelLinkCode>, StorageError> {
        unimplemented!()
    }
    async fn redeem_channel_link_code(
        &self,
        _: &str,
        _: NewChannelLink,
    ) -> Result<Option<ChannelLink>, StorageError> {
        unimplemented!()
    }

    async fn redeem_channel_link_code_for_command(
        &self,
        _: Uuid,
        _: &str,
        _: NewChannelLink,
        _: swage_storage::NewAuditEvent,
    ) -> Result<Option<ChannelLink>, StorageError> {
        unimplemented!()
    }

    async fn upsert_channel_link(&self, link: NewChannelLink) -> Result<ChannelLink, StorageError> {
        let now = chrono::Utc::now();
        let key = (
            link.integration.clone(),
            link.account.clone(),
            link.conversation.clone(),
        );
        let linked_at = self
            .db
            .lock()
            .await
            .channel_links
            .get(&key)
            .map(|existing| existing.linked_at)
            .unwrap_or(now);
        let created = ChannelLink {
            integration: link.integration,
            account: link.account,
            conversation: link.conversation,
            topic_id: link.topic_id,
            agent_id: link.agent_id,
            session_id: link.session_id,
            home_target: link.home_target,
            linked_at,
            updated_at: now,
        };
        self.db
            .lock()
            .await
            .channel_links
            .insert(key, created.clone());
        Ok(created)
    }

    async fn get_channel_link(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Option<ChannelLink>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .channel_links
            .get(&(
                integration.to_string(),
                account.to_string(),
                conversation.to_string(),
            ))
            .cloned())
    }

    async fn list_channel_links(&self) -> Result<Vec<ChannelLink>, StorageError> {
        let mut links: Vec<ChannelLink> = self
            .db
            .lock()
            .await
            .channel_links
            .values()
            .cloned()
            .collect();
        links.sort_by_key(|link| link.linked_at);
        Ok(links)
    }

    async fn delete_channel_link(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<bool, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .channel_links
            .remove(&(
                integration.to_string(),
                account.to_string(),
                conversation.to_string(),
            ))
            .is_some())
    }
}

impl InMemoryDb {
    fn insert_schedule_run(&mut self, run: NewScheduleRun) -> ScheduleRun {
        let terminal = run.state.is_terminal();
        let (fallback_instructions, fallback_routing) = self
            .schedules
            .get(&run.schedule_id)
            .map(|s| (Some(s.message.clone()), Some(s.delivery_routing.clone())))
            .unwrap_or((None, None));
        let created = ScheduleRun {
            id: Uuid::new_v4(),
            schedule_id: run.schedule_id,
            trigger: run.trigger,
            state: run.state,
            skip_reason: run.skip_reason,
            scheduled_for: run.scheduled_for,
            session_id: None,
            turn_id: None,
            gate: None,
            script: None,
            instructions: run.instructions.or(fallback_instructions),
            delivery_routing: run.delivery_routing.or(fallback_routing),
            sending_notice: false,
            delivery_interruption: None,
            output_text: None,
            error_message: run.error_message,
            created_at: chrono::Utc::now(),
            started_at: None,
            completed_at: terminal.then(chrono::Utc::now),
        };
        if created.trigger != swage_storage::ScheduleRunTrigger::Tick
            && let Some(schedule) = self.schedules.get_mut(&created.schedule_id)
        {
            schedule.last_run_at = Some(created.created_at);
        }
        self.schedule_runs.insert(created.id, created.clone());
        created
    }
}

#[async_trait]
impl ScheduleStore for MockStorage {
    async fn create_schedule(&self, schedule: NewSchedule) -> Result<Schedule, StorageError> {
        let now = chrono::Utc::now();
        let created = Schedule {
            id: schedule.id,
            message: schedule.message,
            status: schedule.status,
            kind: schedule.kind,
            expression: schedule.expression,
            session_policy: schedule.session_policy,
            creator: schedule.creator,
            delivery_routing: schedule.delivery_routing,
            gate: schedule.gate,
            script: schedule.script,
            next_run_at: schedule.next_run_at,
            last_run_at: schedule.last_run_at,
            created_at: now,
            updated_at: now,
            limits_handed_on: schedule.limits_handed_on,
        };
        self.db
            .lock()
            .await
            .schedules
            .insert(created.id, created.clone());
        Ok(created)
    }

    async fn get_schedule(&self, id: Uuid) -> Result<Option<Schedule>, StorageError> {
        Ok(self.db.lock().await.schedules.get(&id).cloned())
    }

    async fn list_schedules(&self) -> Result<Vec<Schedule>, StorageError> {
        let mut schedules: Vec<Schedule> =
            self.db.lock().await.schedules.values().cloned().collect();
        schedules.sort_by_key(|schedule| schedule.created_at);
        Ok(schedules)
    }

    async fn list_due_schedules(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Schedule>, StorageError> {
        let mut schedules: Vec<Schedule> = self
            .db
            .lock()
            .await
            .schedules
            .values()
            .filter(|schedule| {
                schedule.status == ScheduleStatus::Active
                    && schedule.next_run_at.is_some_and(|next| next <= now)
            })
            .cloned()
            .collect();
        schedules.sort_by_key(|schedule| schedule.next_run_at);
        Ok(schedules)
    }

    async fn update_schedule(
        &self,
        id: Uuid,
        mut update: UpdateSchedule,
    ) -> Result<Schedule, StorageError> {
        let mut db = self.db.lock().await;
        let before = db
            .schedules
            .get(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Schedule".into(),
                id: id.to_string(),
            })?;
        let mut schedule = before.clone();
        let updated_at = update.next_revision(before)?;
        update.apply_resume();
        match update.limits_handed_on {
            None => {}
            Some(LimitsChange::Lift) => schedule.limits_handed_on = None,
            Some(LimitsChange::Hold { to, .. }) => schedule.limits_handed_on = Some(to),
        }
        if let Some(message) = update.message {
            schedule.message = message;
        }
        if let Some(status) = update.status {
            schedule.status = status;
        }
        if let Some(kind) = update.kind {
            schedule.kind = kind;
        }
        if let Some(expression) = update.expression {
            schedule.expression = expression;
        }
        if let Some(delivery_routing) = update.delivery_routing {
            schedule.delivery_routing = delivery_routing;
        }
        if let Some(gate) = update.gate {
            schedule.gate = gate;
        }
        if let Some(script) = update.script {
            schedule.script = script;
        }
        if let Some(next_run_at) = update.next_run_at {
            schedule.next_run_at = next_run_at;
        }
        if let Some(last_run_at) = update.last_run_at {
            schedule.last_run_at = last_run_at;
        }
        schedule.updated_at = updated_at;
        let events = update
            .beside
            .into_iter()
            .chain(update.audit.map(|audit| audit(before, &schedule)))
            .map(|event| self.prepare_audit_event(event, updated_at))
            .collect::<Result<Vec<_>, _>>()?;
        db.audit_events.extend(events);
        db.schedules.insert(id, schedule.clone());
        Ok(schedule)
    }

    async fn delete_schedule(&self, id: Uuid) -> Result<bool, StorageError> {
        Ok(self.db.lock().await.schedules.remove(&id).is_some())
    }

    async fn claim_due_schedule(
        &self,
        id: Uuid,
        expected_updated_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
        next: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<ScheduleRun, StorageError> {
        let mut db = self.db.lock().await;
        db.schedules
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Schedule".into(),
                id: id.to_string(),
            })?
            .advance_due(expected_updated_at, now, next)?;
        let busy = db
            .schedule_runs
            .values()
            .any(|run| run.schedule_id == id && !run.state.is_terminal());
        Ok(db.insert_schedule_run(NewScheduleRun::due(id, now, busy)))
    }

    async fn create_schedule_run(&self, run: NewScheduleRun) -> Result<ScheduleRun, StorageError> {
        Ok(self.db.lock().await.insert_schedule_run(run))
    }

    async fn get_schedule_run(&self, id: Uuid) -> Result<Option<ScheduleRun>, StorageError> {
        Ok(self.db.lock().await.schedule_runs.get(&id).cloned())
    }

    async fn schedule_at_work(&self, session_id: Uuid) -> Result<Option<Uuid>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .schedule_runs
            .values()
            .find(|run| {
                run.session_id == Some(session_id)
                    && run.state == swage_storage::ScheduleRunState::Running
            })
            .map(|run| run.schedule_id))
    }

    async fn schedule_runs_of_turn(&self, turn_id: Uuid) -> Result<Vec<ScheduleRun>, StorageError> {
        let db = self.db.lock().await;
        let runs = db.schedule_runs.values();
        Ok(runs
            .filter(|run| run.turn_id == Some(turn_id))
            .cloned()
            .collect())
    }

    async fn list_schedule_runs(
        &self,
        schedule_id: Uuid,
    ) -> Result<Vec<ScheduleRun>, StorageError> {
        let mut runs: Vec<ScheduleRun> = self
            .db
            .lock()
            .await
            .schedule_runs
            .values()
            .filter(|run| run.schedule_id == schedule_id)
            .cloned()
            .collect();
        runs.sort_by_key(|run| run.created_at);
        Ok(runs)
    }

    async fn update_schedule_run(
        &self,
        id: Uuid,
        update: ScheduleRunUpdate,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        let run = db
            .schedule_runs
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "ScheduleRun".into(),
                id: id.to_string(),
            })?;
        if run.state.is_terminal() {
            if update.state.is_none() && update.turn_id.is_some() {
                run.turn_id = update.turn_id;
            }
            return Ok(());
        }
        if let Some(state) = update.state {
            run.state = state;
            if matches!(state, ScheduleRunState::Running) && run.started_at.is_none() {
                run.started_at = Some(chrono::Utc::now());
            }
            if state.is_terminal() {
                run.completed_at = Some(chrono::Utc::now());
            }
        }
        if let Some(skip_reason) = update.skip_reason {
            run.skip_reason = Some(skip_reason);
        }
        if let Some(session_id) = update.session_id {
            run.session_id = Some(session_id);
        }
        if let Some(turn_id) = update.turn_id {
            run.turn_id = Some(turn_id);
        }
        if let Some(gate) = update.gate {
            run.gate = Some(gate);
        }
        if let Some(script) = update.script {
            run.script = Some(script);
        }
        if let Some(output_text) = update.output_text {
            run.output_text = Some(output_text);
        }
        if let Some(error_message) = update.error_message {
            run.error_message = Some(error_message);
        }
        Ok(())
    }

    async fn requires_topic_agent(&self, _: Uuid) -> Result<bool, StorageError> {
        // This store does not support deleting agent definitions.
        Ok(false)
    }

    async fn schedule_trouble_told(
        &self,
        id: Uuid,
        trouble: swage_storage::ScheduleTrouble,
    ) -> Result<bool, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .schedule_troubles_told
            .contains(&(id, trouble)))
    }

    async fn begin_schedule_notice(
        &self,
        id: Uuid,
        trouble: swage_storage::ScheduleTrouble,
        _: &str,
    ) -> Result<(), StorageError> {
        // This store keeps no deliveries, so word sent counts as told.
        let mut db = self.db.lock().await;
        if let Some(schedule_id) = db.schedule_runs.get(&id).map(|run| run.schedule_id) {
            db.schedule_troubles_told.insert((schedule_id, trouble));
        }
        Ok(())
    }

    async fn clear_schedule_trouble_told(
        &self,
        id: Uuid,
        trouble: swage_storage::ScheduleTrouble,
    ) -> Result<(), StorageError> {
        self.db
            .lock()
            .await
            .schedule_troubles_told
            .remove(&(id, trouble));
        Ok(())
    }

    async fn prune_schedule_runs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        max_age: std::time::Duration,
        max_per_schedule: u32,
    ) -> Result<u64, StorageError> {
        let cutoff = now
            - chrono::Duration::from_std(max_age)
                .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let mut db = self.db.lock().await;
        let mut terminal: Vec<(Uuid, Uuid, chrono::DateTime<chrono::Utc>)> = db
            .schedule_runs
            .values()
            .filter(|run| run.state.is_terminal())
            .map(|run| (run.id, run.schedule_id, run.created_at))
            .collect();

        let mut remove: std::collections::HashSet<Uuid> = terminal
            .iter()
            .filter_map(|(id, _, created_at)| (*created_at < cutoff).then_some(*id))
            .collect();

        terminal.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then_with(|| right.2.cmp(&left.2))
                .then_with(|| right.0.cmp(&left.0))
        });

        let mut seen_by_schedule: std::collections::HashMap<Uuid, u32> =
            std::collections::HashMap::new();
        for (id, schedule_id, _) in terminal {
            let seen = seen_by_schedule.entry(schedule_id).or_default();
            *seen += 1;
            if *seen > max_per_schedule {
                remove.insert(id);
            }
        }

        let count = remove.len() as u64;
        for id in remove {
            db.schedule_runs.remove(&id);
        }
        Ok(count)
    }

    async fn recover_incomplete_schedule_runs(
        &self,
        error_message: &str,
    ) -> Result<u64, StorageError> {
        let mut db = self.db.lock().await;
        let now = chrono::Utc::now();
        let mut recovered = 0;
        for run in db.schedule_runs.values_mut() {
            if !run.state.is_terminal() {
                run.state = ScheduleRunState::Failed;
                run.error_message = Some(error_message.to_string());
                run.completed_at = Some(now);
                recovered += 1;
            }
        }
        Ok(recovered)
    }
}

#[async_trait]
impl AttachmentStore for MockStorage {
    async fn queue_attachment_ingestion(
        &self,
        attachment: NewAttachment,
        job: NewBackgroundJob,
    ) -> Result<(Attachment, BackgroundJob), StorageError> {
        let mut db = self.db.lock().await;
        let now = chrono::Utc::now();
        let byte_count = i64::try_from(attachment.bytes.len()).unwrap_or(i64::MAX);
        let attachment_record = Attachment {
            id: attachment.id,
            scope_kind: attachment.scope_kind,
            session_id: attachment.session_id,
            topic_id: attachment.topic_id,
            kind: attachment.kind,
            status: AttachmentStatus::Pending,
            filename: attachment.filename,
            mime_type: attachment.mime_type,
            bytes: attachment.bytes,
            byte_count,
            created_at: now,
            updated_at: now,
        };
        let job_record = BackgroundJob {
            id: job.id,
            kind: job.kind,
            state: swage_storage::BackgroundJobState::Queued,
            attachment_id: job.attachment_id,
            payload: job.payload,
            result: None,
            error_message: None,
            attempt_count: 0,
            created_at: now,
            updated_at: now,
            started_at: None,
            completed_at: None,
        };
        db.attachments
            .insert(attachment_record.id, attachment_record.clone());
        db.background_jobs.insert(job_record.id, job_record.clone());
        Ok((attachment_record, job_record))
    }

    async fn get_attachment(&self, id: Uuid) -> Result<Option<Attachment>, StorageError> {
        Ok(self.db.lock().await.attachments.get(&id).cloned())
    }

    async fn list_attachments_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Attachment>, StorageError> {
        let mut attachments: Vec<Attachment> = self
            .db
            .lock()
            .await
            .attachments
            .values()
            .filter(|attachment| attachment.session_id == Some(session_id))
            .cloned()
            .collect();
        attachments.sort_by_key(|attachment| attachment.created_at);
        Ok(attachments)
    }

    async fn list_attachments_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<Attachment>, StorageError> {
        let mut attachments: Vec<Attachment> = self
            .db
            .lock()
            .await
            .attachments
            .values()
            .filter(|attachment| attachment.topic_id == Some(topic_id))
            .cloned()
            .collect();
        attachments.sort_by_key(|attachment| attachment.created_at);
        Ok(attachments)
    }

    async fn update_attachment_ingestion(
        &self,
        id: Uuid,
        status: AttachmentStatus,
    ) -> Result<Attachment, StorageError> {
        let mut db = self.db.lock().await;
        let attachment = db
            .attachments
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Attachment".into(),
                id: id.to_string(),
            })?;
        attachment.status = status;
        attachment.updated_at = chrono::Utc::now();
        Ok(attachment.clone())
    }
}

#[async_trait]
impl BackgroundJobStore for MockStorage {
    async fn get_background_job(&self, id: Uuid) -> Result<Option<BackgroundJob>, StorageError> {
        Ok(self.db.lock().await.background_jobs.get(&id).cloned())
    }

    async fn list_runnable_background_jobs(&self) -> Result<Vec<BackgroundJob>, StorageError> {
        let mut jobs: Vec<BackgroundJob> = self
            .db
            .lock()
            .await
            .background_jobs
            .values()
            .filter(|job| {
                matches!(
                    job.state,
                    swage_storage::BackgroundJobState::Queued
                        | swage_storage::BackgroundJobState::Retried
                )
            })
            .cloned()
            .collect();
        jobs.sort_by_key(|job| job.created_at);
        Ok(jobs)
    }

    async fn mark_background_job_running(&self, id: Uuid) -> Result<BackgroundJob, StorageError> {
        let mut db = self.db.lock().await;
        let job = db
            .background_jobs
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "BackgroundJob".into(),
                id: id.to_string(),
            })?;
        let now = chrono::Utc::now();
        job.state = swage_storage::BackgroundJobState::Running;
        job.attempt_count += 1;
        job.started_at = Some(now);
        job.completed_at = None;
        job.updated_at = now;
        Ok(job.clone())
    }

    async fn complete_background_job(
        &self,
        id: Uuid,
        result: Option<&serde_json::Value>,
    ) -> Result<BackgroundJob, StorageError> {
        let mut db = self.db.lock().await;
        let job = db
            .background_jobs
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "BackgroundJob".into(),
                id: id.to_string(),
            })?;
        let now = chrono::Utc::now();
        job.state = swage_storage::BackgroundJobState::Completed;
        job.result = result.cloned();
        job.error_message = None;
        job.completed_at = Some(now);
        job.updated_at = now;
        Ok(job.clone())
    }

    async fn fail_background_job(
        &self,
        id: Uuid,
        error_message: &str,
    ) -> Result<BackgroundJob, StorageError> {
        let mut db = self.db.lock().await;
        let job = db
            .background_jobs
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "BackgroundJob".into(),
                id: id.to_string(),
            })?;
        let now = chrono::Utc::now();
        job.state = swage_storage::BackgroundJobState::Failed;
        job.error_message = Some(error_message.to_string());
        job.completed_at = Some(now);
        job.updated_at = now;
        Ok(job.clone())
    }

    async fn retry_background_job(&self, id: Uuid) -> Result<BackgroundJob, StorageError> {
        let mut db = self.db.lock().await;
        let job = db
            .background_jobs
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "BackgroundJob".into(),
                id: id.to_string(),
            })?;
        job.state = swage_storage::BackgroundJobState::Retried;
        job.result = None;
        job.error_message = None;
        job.started_at = None;
        job.completed_at = None;
        job.updated_at = chrono::Utc::now();
        Ok(job.clone())
    }

    async fn list_background_jobs_by_attachment(
        &self,
        attachment_id: Uuid,
    ) -> Result<Vec<BackgroundJob>, StorageError> {
        let mut jobs: Vec<BackgroundJob> = self
            .db
            .lock()
            .await
            .background_jobs
            .values()
            .filter(|job| job.attachment_id == Some(attachment_id))
            .cloned()
            .collect();
        jobs.sort_by_key(|job| job.created_at);
        Ok(jobs)
    }

    async fn recover_running_background_jobs(
        &self,
        error_message: &str,
    ) -> Result<u64, StorageError> {
        let mut db = self.db.lock().await;
        let now = chrono::Utc::now();
        let mut recovered = 0;
        for job in db.background_jobs.values_mut() {
            if job.state == swage_storage::BackgroundJobState::Running {
                job.state = swage_storage::BackgroundJobState::Retried;
                job.error_message = Some(error_message.to_string());
                job.completed_at = None;
                job.updated_at = now;
                recovered += 1;
            }
        }
        Ok(recovered)
    }
}

#[async_trait]
impl MaterialStore for MockStorage {
    async fn create_material(&self, material: NewMaterial) -> Result<Material, StorageError> {
        let now = chrono::Utc::now();
        let record = Material {
            id: material.id,
            scope_kind: material.scope_kind,
            session_id: material.session_id,
            topic_id: material.topic_id,
            source_kind: material.source_kind,
            source_attachment_id: material.source_attachment_id,
            status: MaterialStatus::Active,
            title: material.title,
            relative_path: material.relative_path,
            mime_type: material.mime_type,
            content_text: material.content_text,
            created_at: now,
            updated_at: now,
            archived_at: None,
        };
        self.db
            .lock()
            .await
            .materials
            .insert(record.id, record.clone());
        Ok(record)
    }

    async fn get_material(&self, id: Uuid) -> Result<Option<Material>, StorageError> {
        Ok(self.db.lock().await.materials.get(&id).cloned())
    }

    async fn get_material_by_source_attachment(
        &self,
        attachment_id: Uuid,
    ) -> Result<Option<Material>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .materials
            .values()
            .find(|material| material.source_attachment_id == Some(attachment_id))
            .cloned())
    }

    async fn list_materials_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Material>, StorageError> {
        let mut materials: Vec<Material> = self
            .db
            .lock()
            .await
            .materials
            .values()
            .filter(|material| material.session_id == Some(session_id))
            .cloned()
            .collect();
        materials.sort_by_key(|material| material.created_at);
        Ok(materials)
    }

    async fn list_attached_material_titles(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<MaterialTitle>, StorageError> {
        Ok(self
            .list_materials_by_session(session_id)
            .await?
            .into_iter()
            .filter(|material| material.status == MaterialStatus::Active)
            .map(|material| MaterialTitle {
                id: material.id,
                title: material.title,
            })
            .collect())
    }

    async fn list_materials_by_topic(&self, topic_id: Uuid) -> Result<Vec<Material>, StorageError> {
        let mut materials: Vec<Material> = self
            .db
            .lock()
            .await
            .materials
            .values()
            .filter(|material| {
                material.topic_id == Some(topic_id)
                    && material.scope_kind == AttachmentScopeKind::Topic
            })
            .cloned()
            .collect();
        materials.sort_by_key(|material| material.created_at);
        Ok(materials)
    }

    async fn update_material_content(
        &self,
        id: Uuid,
        content_text: &str,
        mime_type: &str,
    ) -> Result<Material, StorageError> {
        let mut db = self.db.lock().await;
        let material = db
            .materials
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Material".into(),
                id: id.to_string(),
            })?;
        material.content_text = content_text.to_string();
        material.mime_type = mime_type.to_string();
        material.status = MaterialStatus::Active;
        material.archived_at = None;
        material.updated_at = chrono::Utc::now();
        Ok(material.clone())
    }

    async fn archive_material(&self, id: Uuid) -> Result<Material, StorageError> {
        let mut db = self.db.lock().await;
        let material = db
            .materials
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Material".into(),
                id: id.to_string(),
            })?;
        material.status = MaterialStatus::Archived;
        material.archived_at = Some(chrono::Utc::now());
        material.updated_at = chrono::Utc::now();
        Ok(material.clone())
    }

    async fn restore_material(&self, id: Uuid) -> Result<Material, StorageError> {
        let mut db = self.db.lock().await;
        let material = db
            .materials
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Material".into(),
                id: id.to_string(),
            })?;
        material.status = MaterialStatus::Active;
        material.archived_at = None;
        material.updated_at = chrono::Utc::now();
        Ok(material.clone())
    }

    async fn promote_material(
        &self,
        id: Uuid,
        scope_kind: AttachmentScopeKind,
        session_id: Option<Uuid>,
        topic_id: Option<Uuid>,
        relative_path: &str,
    ) -> Result<Material, StorageError> {
        let mut db = self.db.lock().await;
        let material = db
            .materials
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Material".into(),
                id: id.to_string(),
            })?;
        material.scope_kind = scope_kind;
        material.session_id = session_id;
        material.topic_id = topic_id;
        material.relative_path = relative_path.to_string();
        material.status = MaterialStatus::Active;
        material.archived_at = None;
        material.updated_at = chrono::Utc::now();
        Ok(material.clone())
    }
}

#[async_trait]
impl ThreadStore for MockStorage {
    async fn create(&self, thread: NewThread) -> Result<Thread, StorageError> {
        let t = Thread {
            id: Uuid::new_v4(),
            session_id: thread.session_id,
            agent_id: thread.agent_id,
            state: ThreadState::Idle,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        self.db.lock().await.threads.insert(t.id, t.clone());
        Ok(t)
    }

    async fn get(&self, id: Uuid) -> Result<Option<Thread>, StorageError> {
        Ok(self.db.lock().await.threads.get(&id).cloned())
    }

    async fn list_by_session(&self, session_id: Uuid) -> Result<Vec<Thread>, StorageError> {
        let mut threads: Vec<Thread> = self
            .db
            .lock()
            .await
            .threads
            .values()
            .filter(|t| t.session_id == session_id)
            .cloned()
            .collect();
        threads.sort_by_key(|t| t.created_at);
        Ok(threads)
    }

    async fn latest_activity_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<(Uuid, chrono::DateTime<chrono::Utc>)>, StorageError> {
        let db = self.db.lock().await;
        let mut threads: Vec<&Thread> = db
            .threads
            .values()
            .filter(|thread| thread.session_id == session_id)
            .collect();
        threads.sort_by_key(|thread| thread.created_at);
        Ok(threads
            .into_iter()
            .map(|thread| {
                let said = db
                    .messages
                    .iter()
                    .filter(|message| message.thread_id == thread.id)
                    .map(|message| message.created_at);
                let turned = db
                    .turns
                    .values()
                    .filter(|turn| turn.thread_id == thread.id)
                    .flat_map(|turn| [Some(turn.created_at), turn.completed_at])
                    .flatten();
                let latest = said
                    .chain(turned)
                    .fold(thread.created_at, chrono::DateTime::max);
                (thread.id, latest)
            })
            .collect())
    }

    async fn list_threads_by_agent_id(&self, agent_id: &str) -> Result<Vec<Thread>, StorageError> {
        let mut threads: Vec<Thread> = self
            .db
            .lock()
            .await
            .threads
            .values()
            .filter(|t| t.agent_id == agent_id)
            .cloned()
            .collect();
        threads.sort_by_key(|t| t.created_at);
        Ok(threads)
    }

    async fn update_state(&self, id: Uuid, state: ThreadState) -> Result<(), StorageError> {
        if state == ThreadState::Idle {
            self.idle_thread_state_write_calls
                .fetch_add(1, Ordering::SeqCst);
        }
        let mut db = self.db.lock().await;
        match db.threads.get_mut(&id) {
            None => Err(StorageError::NotFound {
                entity: "Thread".into(),
                id: id.to_string(),
            }),
            Some(t) => {
                if !t.state.can_transition_to(&state) {
                    return Err(StorageError::ConstraintViolation(format!(
                        "invalid thread state transition: {:?} → {:?}",
                        t.state, state
                    )));
                }
                t.state = state;
                t.updated_at = chrono::Utc::now();
                Ok(())
            }
        }
    }

    async fn get_program_conversation(
        &self,
        id: Uuid,
    ) -> Result<Option<swage_storage::model::ProgramConversation>, StorageError> {
        Ok(self.db.lock().await.program_conversations.get(&id).cloned())
    }

    async fn set_program_conversation(
        &self,
        id: Uuid,
        conversation: Option<&swage_storage::model::ProgramConversation>,
    ) -> Result<(), StorageError> {
        let conversations = &mut self.db.lock().await.program_conversations;
        match conversation {
            Some(conversation) => conversations.insert(id, conversation.clone()),
            None => conversations.remove(&id),
        };
        Ok(())
    }

    async fn delete(&self, id: Uuid) -> Result<bool, StorageError> {
        let mut db = self.db.lock().await;
        db.stretches.remove(&id);
        Ok(db.threads.remove(&id).is_some())
    }

    async fn create_branch_beside(
        &self,
        parent_thread_id: Uuid,
        branched_from_message_id: Uuid,
        before: bool,
        unsettled_turn: Option<Uuid>,
        _made_by: Option<swage_storage::ActingAgent>,
    ) -> Result<swage_storage::ThreadBranch, StorageError> {
        let mut db = self.db.lock().await;
        let parent =
            db.threads
                .get(&parent_thread_id)
                .cloned()
                .ok_or_else(|| StorageError::NotFound {
                    entity: "Thread".into(),
                    id: parent_thread_id.to_string(),
                })?;
        let (source_position, anchor_time, anchor_turn) = db
            .messages
            .iter()
            .find(|message| {
                message.id == branched_from_message_id && message.thread_id == parent_thread_id
            })
            .map(|message| (message.position, message.created_at, message.turn_id))
            .ok_or_else(|| StorageError::NotFound {
                entity: "Message".into(),
                id: branched_from_message_id.to_string(),
            })?;
        // The branch keeps what the SQLite store keeps: the messages up to
        // the cut with their attachments, and for each turn they belong to a
        // copy of that turn on the branch holding only the work recorded up
        // to the cut, so the parent's later tool calls stay the parent's.
        let through = if before {
            anchor_time - chrono::TimeDelta::nanoseconds(1)
        } else {
            anchor_time
        };
        let last_position = source_position - i32::from(before);
        let branch = swage_storage::ThreadBranch {
            child_thread_id: Uuid::new_v4(),
            parent_thread_id,
            branched_from_message_id,
            created_at: chrono::Utc::now(),
        };
        db.threads.insert(
            branch.child_thread_id,
            Thread {
                id: branch.child_thread_id,
                session_id: parent.session_id,
                agent_id: parent.agent_id,
                state: ThreadState::Idle,
                created_at: branch.created_at,
                updated_at: branch.created_at,
            },
        );
        let mut messages_to_copy: Vec<_> = db
            .messages
            .iter()
            .filter(|message| {
                message.thread_id == parent_thread_id && message.position <= last_position
            })
            .cloned()
            .collect();
        messages_to_copy.sort_by_key(|message| message.position);
        let mut turn_id_map = HashMap::new();
        let mut record_ids = HashMap::new();
        let mut ending_turn = None;
        for message in &messages_to_copy {
            let Some(turn_id) = message.turn_id else {
                continue;
            };
            if turn_id_map.contains_key(&turn_id) {
                continue;
            }
            if let Some(child_turn) = db.branch_turn(
                turn_id,
                branch.child_thread_id,
                last_position,
                through,
                !before && anchor_turn == Some(turn_id),
                unsettled_turn == Some(turn_id),
                &mut record_ids,
            ) {
                if child_turn.carries_ending {
                    ending_turn = Some(turn_id);
                }
                turn_id_map.insert(turn_id, child_turn.id);
            }
        }
        if let Some(ending_turn) = ending_turn {
            let mut ending: Vec<_> = db
                .messages
                .iter()
                .filter(|message| {
                    message.thread_id == parent_thread_id
                        && message.position > last_position
                        && message.turn_id == Some(ending_turn)
                })
                .cloned()
                .collect();
            ending.sort_by_key(|message| message.position);
            messages_to_copy.extend(ending);
        }
        for message in messages_to_copy {
            let id = Uuid::new_v4();
            record_ids.insert(message.id, id);
            let source = db.branch_input_sources.get(&message.id).copied().or_else(|| {
                db.turn_input_accounts.iter().find_map(|(_, account)| {
                    (account.message_id == message.id
                        && account.outcome == swage_storage::turn_input_account::InputOutcome::AwaitingAdmission)
                        .then_some(message.id)
                })
            });
            if let Some(source) = source {
                db.branch_input_sources.insert(id, source);
            }
            db.messages.push(swage_storage::Message {
                workflow_run_id: message.workflow_run_id,
                id,
                thread_id: branch.child_thread_id,
                turn_id: message
                    .turn_id
                    .and_then(|turn_id| turn_id_map.get(&turn_id).copied()),
                ..message
            });
        }
        if let Some(entries) = db.stretches.get(&parent_thread_id) {
            let copies = entries
                .iter()
                .cloned()
                .map_while(|entry| {
                    let mut copy = entry.into_branch(
                        branch.child_thread_id,
                        through,
                        &turn_id_map,
                        &record_ids,
                    )?;
                    copy.stretch.mask(&self.secret_values);
                    Some(copy)
                })
                .collect();
            db.stretches.insert(branch.child_thread_id, copies);
        }
        db.thread_branches.push(branch.clone());
        Ok(branch)
    }

    async fn list_branches_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<swage_storage::ThreadBranch>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .thread_branches
            .iter()
            .filter(|branch| {
                db.threads
                    .get(&branch.child_thread_id)
                    .map(|thread| thread.session_id == session_id)
                    .unwrap_or(false)
            })
            .cloned()
            .collect())
    }

    async fn get_branch(
        &self,
        child_thread_id: Uuid,
    ) -> Result<Option<swage_storage::ThreadBranch>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .thread_branches
            .iter()
            .find(|branch| branch.child_thread_id == child_thread_id)
            .cloned())
    }
}

#[async_trait]
impl swage_storage::SurfaceStore for MockStorage {
    async fn rename_surface(
        &self,
        _: Uuid,
        _: &str,
        _: swage_storage::NewAuditEvent,
    ) -> Result<Option<String>, StorageError> {
        unimplemented!()
    }
    async fn create_page(
        &self,
        _: swage_storage::NewSurface,
    ) -> Result<swage_storage::Surface, StorageError> {
        unimplemented!()
    }
    async fn get_page(&self, _: Uuid) -> Result<Option<swage_storage::Surface>, StorageError> {
        Ok(None)
    }
    async fn list_surfaces_by_session(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::Surface>, StorageError> {
        Ok(Vec::new())
    }
    async fn create_surface_module(
        &self,
        _: swage_storage::NewSurfaceModule,
    ) -> Result<swage_storage::SurfaceModule, StorageError> {
        unimplemented!()
    }
    async fn get_surface_module(
        &self,
        _: Uuid,
    ) -> Result<Option<swage_storage::SurfaceModule>, StorageError> {
        unimplemented!()
    }
    async fn append_surface_module(
        &self,
        _: Uuid,
        _: &str,
        _: &str,
        _: Option<swage_storage::model::ModuleDelivery>,
    ) -> Result<swage_storage::SurfaceModule, StorageError> {
        unimplemented!()
    }
    async fn list_surface_modules(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::SurfaceModule>, StorageError> {
        unimplemented!()
    }
    async fn replace_surface_module_source(
        &self,
        _: Uuid,
        _: i64,
        _: &str,
        _: Option<swage_storage::model::ModuleDelivery>,
    ) -> Result<Option<swage_storage::ModuleSourceReplacement>, StorageError> {
        unimplemented!()
    }
    async fn remove_surface_module(
        &self,
        _: Uuid,
        _: swage_storage::store::SurfaceModuleRemovalRecord,
    ) -> Result<Option<swage_storage::RemovedSurfaceModule>, StorageError> {
        unimplemented!()
    }
    async fn restore_surface_module(
        &self,
        _: Uuid,
        _: Uuid,
        _: NewAuditEvent,
    ) -> Result<Option<swage_storage::SurfaceModule>, StorageError> {
        unimplemented!()
    }
    async fn move_surface_module(
        &self,
        _: Uuid,
        _: i32,
    ) -> Result<Option<Vec<swage_storage::SurfaceModule>>, StorageError> {
        unimplemented!()
    }
    async fn create_library_entry(
        &self,
        _: swage_storage::NewLibraryEntry,
        _: Vec<swage_storage::NewLibraryEntryModule>,
        _: swage_storage::NewAuditEvent,
    ) -> Result<swage_storage::LibraryEntry, StorageError> {
        unimplemented!()
    }
    async fn get_library_entry(
        &self,
        _: Uuid,
    ) -> Result<Option<swage_storage::LibraryEntry>, StorageError> {
        Ok(None)
    }
    async fn list_library_entries(&self) -> Result<Vec<swage_storage::LibraryEntry>, StorageError> {
        Ok(Vec::new())
    }
    async fn list_library_entry_modules(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::LibraryEntryModule>, StorageError> {
        unimplemented!()
    }
    async fn update_library_entry(
        &self,
        _: Uuid,
        _: swage_storage::LibraryEntryChange,
        _: swage_storage::NewAuditEvent,
    ) -> Result<Option<swage_storage::LibraryEntryUpdate>, StorageError> {
        Ok(None)
    }
    async fn delete_library_entry(&self, _: Uuid) -> Result<bool, StorageError> {
        Ok(false)
    }
    async fn create_surface_from_library(
        &self,
        _: swage_storage::NewSurface,
        _: Uuid,
        _: swage_storage::LibrarySeeding,
    ) -> Result<swage_storage::Surface, StorageError> {
        unimplemented!()
    }
    async fn list_topic_default_entries(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::LibraryEntry>, StorageError> {
        // A fresh mock session opens with no default surfaces.
        Ok(Vec::new())
    }
    async fn add_topic_default_entry(&self, _: Uuid, _: Uuid) -> Result<(), StorageError> {
        unimplemented!()
    }
    async fn remove_topic_default_entry(&self, _: Uuid, _: Uuid) -> Result<bool, StorageError> {
        Ok(false)
    }
}

#[async_trait]
impl swage_storage::SurfaceAnnotationStore for MockStorage {
    async fn resolve_surface_annotation(
        &self,
        _: Uuid,
        _: swage_storage::NewAuditEvent,
    ) -> Result<bool, StorageError> {
        unimplemented!()
    }
    async fn create_surface_annotation(
        &self,
        _: swage_storage::NewSurfaceAnnotation,
    ) -> Result<swage_storage::SurfaceAnnotation, StorageError> {
        unimplemented!()
    }
    async fn get_surface_annotation(
        &self,
        _: Uuid,
    ) -> Result<Option<swage_storage::SurfaceAnnotation>, StorageError> {
        unimplemented!()
    }
    async fn list_surface_annotations(
        &self,
        _: Uuid,
    ) -> Result<Vec<swage_storage::SurfaceAnnotation>, StorageError> {
        unimplemented!()
    }
    async fn update_surface_annotation(
        &self,
        _: Uuid,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<(), StorageError> {
        unimplemented!()
    }
    async fn delete_surface_annotation_with_audit(
        &self,
        _: Uuid,
        _: NewAuditEvent,
    ) -> Result<bool, StorageError> {
        unimplemented!()
    }
    async fn restore_surface_annotation(
        &self,
        _: Uuid,
        _: Uuid,
        _: NewAuditEvent,
    ) -> Result<Option<swage_storage::SurfaceAnnotation>, StorageError> {
        unimplemented!()
    }
}

impl MockStorage {
    async fn insert_turn(
        &self,
        id: Uuid,
        turn: NewTurn,
        attribution: swage_storage::model::TurnAttribution,
    ) -> Result<Turn, StorageError> {
        let t = Turn {
            id,
            thread_id: turn.thread_id,
            agent_id: turn.agent_id,
            state: turn.state,
            user_input: turn.user_input,
            inbound_audit: None,
            assistant_response: None,
            input_tokens: None,
            output_tokens: None,
            cost_microcents: None,
            known_cost_microcents: None,
            structured_output: None,
            parent_turn_id: turn.parent_turn_id,
            created_at: chrono::Utc::now(),
            completed_at: None,
            delegated_input_tokens: None,
            delegated_output_tokens: None,
            execution_isolation: None,
            failure_message: None,
            provider_failure: None,
            step_failure_notices: Vec::new(),
            branch_source_turn_id: None,
            attribution,
            resume_delegation: false,
            waited_helpers: 0,
        };
        let mut db = self.db.lock().await;
        db.turns.insert(t.id, t.clone());
        db.turns_written.push(t.id);
        Ok(t)
    }
}

impl MockStorage {
    async fn record_helper_wait(
        &self,
        turn_id: Uuid,
        waits: impl Fn(u32) -> u32 + Send,
    ) -> Result<(), StorageError> {
        self.turn_state_write_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_turn_state_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected turn state write failure".into(),
            ));
        }
        if let Some(turn) = self.db.lock().await.turns.get_mut(&turn_id)
            && !turn.state.is_terminal()
        {
            turn.waited_helpers = waits(turn.waited_helpers);
            if turn.state != TurnState::AwaitingApproval {
                turn.state = match turn.waited_helpers {
                    0 => TurnState::Processing,
                    _ => TurnState::Delegating,
                };
            }
        }
        Ok(())
    }
}

#[async_trait]
impl TurnStore for MockStorage {
    async fn create_attributed_turn(
        &self,
        turn: NewTurn,
        attribution: swage_storage::model::TurnAttribution,
    ) -> Result<Turn, StorageError> {
        self.create_reserved_turn(Uuid::new_v4(), turn, attribution)
            .await
    }

    async fn create_reserved_turn(
        &self,
        id: Uuid,
        turn: NewTurn,
        attribution: swage_storage::model::TurnAttribution,
    ) -> Result<Turn, StorageError> {
        // As the store does, a live turn is not registered while messages
        // wait in its session's queue.
        if !turn.state.is_terminal() {
            let db = self.db.lock().await;
            let session_id = db
                .threads
                .get(&turn.thread_id)
                .map(|thread| thread.session_id);
            if db
                .turn_queue
                .iter()
                .any(|queued| Some(queued.session_id) == session_id)
            {
                return Err(StorageError::ConstraintViolation(
                    "conversation already has messages waiting for its next turn".into(),
                ));
            }
        }
        self.insert_turn(id, turn, attribution).await
    }

    async fn update_structured_output(
        &self,
        id: Uuid,
        output: &serde_json::Value,
    ) -> Result<(), StorageError> {
        if self.pause_structured_output_writes.load(Ordering::SeqCst) {
            self.structured_output_write_started.notify_one();
            self.structured_output_write_release.notified().await;
        }
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.structured_output = Some(output.clone());
        }
        Ok(())
    }

    async fn get_turn(&self, id: Uuid) -> Result<Option<Turn>, StorageError> {
        if self.fail_next_turn_read.swap(false, Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected turn read failure".into(),
            ));
        }
        let mut db = self.db.lock().await;
        if db
            .turns
            .get(&id)
            .is_some_and(|turn| turn.state == TurnState::Completed)
            && self
                .remove_completed_turn_on_read
                .swap(false, Ordering::SeqCst)
        {
            db.turns.remove(&id);
        }
        Ok(db.turns.get(&id).cloned())
    }

    async fn list_turn_ids_in_written_order(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<Uuid>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .turns_written
            .iter()
            .filter(|id| {
                db.turns
                    .get(id)
                    .is_some_and(|turn| turn.thread_id == thread_id)
            })
            .copied()
            .collect())
    }

    async fn list_turns_by_thread(&self, thread_id: Uuid) -> Result<Vec<Turn>, StorageError> {
        Ok(self.db.lock().await.thread_turns(thread_id))
    }

    async fn list_child_turns(&self, parent_turn_id: Uuid) -> Result<Vec<Turn>, StorageError> {
        let mut turns: Vec<Turn> = self
            .db
            .lock()
            .await
            .turns
            .values()
            .filter(|t| t.parent_turn_id == Some(parent_turn_id))
            .cloned()
            .collect();
        turns.sort_by_key(|t| t.created_at);
        Ok(turns)
    }

    async fn update_turn_state(&self, id: Uuid, state: TurnState) -> Result<(), StorageError> {
        if state == TurnState::Interrupted {
            self.interrupted_turn_writes.fetch_add(1, Ordering::SeqCst);
        }
        self.turn_state_write_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_turn_state_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected turn state write failure".into(),
            ));
        }
        let mut db = self.db.lock().await;
        if let Some(turn) = db.turns.get_mut(&id) {
            if state.is_terminal() {
                turn.completed_at = Some(chrono::Utc::now());
                self.terminal_writes.lock().unwrap().push(TerminalWrite {
                    state: state.clone(),
                    failure_message: turn.failure_message.clone(),
                    structured_output: turn.structured_output.clone(),
                });
            }
            turn.state = match state {
                TurnState::Processing if turn.waited_helpers > 0 => TurnState::Delegating,
                state => state,
            };
        }
        Ok(())
    }

    async fn begin_helper_wait(&self, turn_id: Uuid) -> Result<(), StorageError> {
        self.record_helper_wait(turn_id, |waits| waits + 1).await
    }

    async fn end_helper_wait(&self, turn_id: Uuid) -> Result<(), StorageError> {
        self.record_helper_wait(turn_id, |waits| waits.saturating_sub(1))
            .await
    }

    async fn fail_turn(&self, id: Uuid, reason: &str) -> Result<(), StorageError> {
        self.turn_state_write_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_turn_state_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected turn state write failure".into(),
            ));
        }
        self.refuse_failure_message_write()?;
        let mut db = self.db.lock().await;
        if let Some(turn) = db.turns.get_mut(&id)
            && !turn.state.is_terminal()
        {
            turn.completed_at = Some(chrono::Utc::now());
            turn.failure_message
                .get_or_insert_with(|| reason.to_owned());
            turn.state = TurnState::Failed;
            self.terminal_writes.lock().unwrap().push(TerminalWrite {
                state: TurnState::Failed,
                failure_message: turn.failure_message.clone(),
                structured_output: turn.structured_output.clone(),
            });
        }
        Ok(())
    }

    async fn force_turn_failure(&self, id: Uuid, reason: &str) -> Result<(), StorageError> {
        self.refuse_failure_message_write()?;
        let mut db = self.db.lock().await;
        if let Some(turn) = db.turns.get_mut(&id) {
            turn.completed_at.get_or_insert_with(chrono::Utc::now);
            turn.failure_message
                .get_or_insert_with(|| reason.to_owned());
            turn.state = TurnState::Failed;
            self.terminal_writes.lock().unwrap().push(TerminalWrite {
                state: TurnState::Failed,
                failure_message: turn.failure_message.clone(),
                structured_output: turn.structured_output.clone(),
            });
        }
        Ok(())
    }

    async fn find_in_progress_by_agent(&self, agent_id: &str) -> Result<Vec<Turn>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .turns
            .values()
            .filter(|t| t.agent_id == agent_id && !t.state.is_terminal())
            .cloned()
            .collect())
    }

    async fn record_told_step_failure(
        &self,
        id: Uuid,
        telling: &swage_storage::model::StepFailureTelling,
        event: NewAuditEvent,
    ) -> Result<(), StorageError> {
        match telling {
            swage_storage::model::StepFailureTelling::Notice(message) => {
                self.append_step_failure_notice(id, message).await?
            }
            swage_storage::model::StepFailureTelling::TurnFailure(message) => {
                self.record_turn_failure_message(id, message).await?
            }
        }
        swage_storage::store::AuditStore::create_audit_event(self, event).await?;
        Ok(())
    }

    async fn end_turn(
        &self,
        thread_id: Uuid,
        turn_id: Uuid,
        reply: Option<AppendMessage>,
        calls: Vec<swage_storage::model::ToolCallSettlement>,
        ending: swage_storage::model::TurnEnding,
    ) -> Result<TurnState, StorageError> {
        if self.fail_next_ending.swap(false, Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected ending write failure".into(),
            ));
        }
        let recorded = self
            .get_turn(turn_id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "turn".into(),
                id: turn_id.to_string(),
            })?
            .state;
        if let Some(reply) = reply {
            let content = reply.content.clone();
            self.append_message(reply).await?;
            self.update_response(turn_id, &content).await?;
        }
        for call in calls {
            self.update_tool_call_result(
                call.id,
                &call.result,
                &call.model_result,
                &call.status,
                call.duration_ms,
                call.truncated,
                call.total_bytes,
                call.execution,
                call.admitted_as,
            )
            .await?;
        }
        let ending = if recorded.is_terminal() {
            recorded
        } else if let swage_storage::model::TurnEnding::ShutDown(reason) = &ending {
            self.interrupt_turn_for_shutdown(turn_id, reason).await?;
            TurnState::Interrupted
        } else {
            if let Some(reason) = ending.reason() {
                self.record_turn_failure_message(turn_id, reason).await?;
                if let swage_storage::model::TurnEnding::ProviderFailed { failure, .. } = &ending
                    && let Some(turn) = self.db.lock().await.turns.get_mut(&turn_id)
                    && turn.failure_message.as_deref() == Some(reason)
                {
                    turn.provider_failure = Some(failure.clone());
                }
            }
            self.update_turn_state(turn_id, ending.state()).await?;
            ending.state()
        };
        let (result, status) = started_call_settlement(&ending);
        self.settle_started_tool_calls(turn_id, result, status)
            .await?;
        if ThreadStore::get(self, thread_id)
            .await?
            .is_some_and(|thread| thread.state == ThreadState::Processing)
        {
            self.update_state(thread_id, ThreadState::Idle).await?;
        }
        Ok(ending)
    }

    async fn update_response(&self, id: Uuid, response: &str) -> Result<(), StorageError> {
        if self.fail_next_response_write.swap(false, Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected reply write failure".into(),
            ));
        }
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.assistant_response = Some(response.to_string());
        }
        Ok(())
    }

    async fn update_reported_tokens(
        &self,
        id: Uuid,
        input: Option<i64>,
        output: Option<i64>,
    ) -> Result<(), StorageError> {
        self.update_tokens_count.fetch_add(1, Ordering::SeqCst);
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.input_tokens = input;
            t.output_tokens = output;
        }
        Ok(())
    }

    async fn add_delegated_tokens(
        &self,
        id: Uuid,
        input: i64,
        output: i64,
    ) -> Result<(), StorageError> {
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.delegated_input_tokens = Some(t.delegated_input_tokens.unwrap_or(0) + input);
            t.delegated_output_tokens = Some(t.delegated_output_tokens.unwrap_or(0) + output);
        }
        Ok(())
    }

    async fn update_cost(
        &self,
        id: Uuid,
        cost: swage_storage::TurnCost,
    ) -> Result<(), StorageError> {
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.cost_microcents = cost.total();
            t.known_cost_microcents = cost.known_microcents;
        }
        Ok(())
    }

    async fn record_turn_failure_message(
        &self,
        id: Uuid,
        message: &str,
    ) -> Result<(), StorageError> {
        self.refuse_failure_message_write()?;
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.failure_message.get_or_insert_with(|| message.to_owned());
        }
        Ok(())
    }

    async fn append_step_failure_notice(
        &self,
        id: Uuid,
        message: &str,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        let turn = db
            .turns
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "Turn".into(),
                id: id.to_string(),
            })?;
        turn.step_failure_notices.push(message.to_owned());
        db.step_failure_notice_recorded_at
            .entry(id)
            .or_default()
            .push(chrono::Utc::now());
        Ok(())
    }

    async fn record_turn_isolation(
        &self,
        id: Uuid,
        isolation: &swage_storage::TurnIsolation,
    ) -> Result<(), StorageError> {
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.execution_isolation = Some(isolation.clone());
        }
        Ok(())
    }

    async fn update_inbound_audit(
        &self,
        id: Uuid,
        audit: &swage_storage::InboundAudit,
    ) -> Result<(), StorageError> {
        if self.fail_inbound_audit_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected inbound audit write failure".into(),
            ));
        }
        if let Some(t) = self.db.lock().await.turns.get_mut(&id) {
            t.inbound_audit = Some(audit.clone());
        }
        Ok(())
    }
}

#[async_trait]
impl ContextSnapshotStore for MockStorage {
    async fn conversation_stretches(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<ConversationStretch>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .stretches
            .get(&thread_id)
            .into_iter()
            .flatten()
            .map(|entry| {
                let mut stretch = entry.stretch.clone();
                stretch.mask(&self.secret_values);
                stretch
            })
            .collect())
    }

    async fn save_stretch(&self, mut stretch: ConversationStretch) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        if db
            .turns
            .get(&stretch.turn_id)
            .is_none_or(|t| t.thread_id != stretch.thread_id)
        {
            return Err(StorageError::NotFound {
                entity: "Turn".into(),
                id: stretch.turn_id.to_string(),
            });
        }
        let mut covered = HashSet::new();
        for &id in &stretch.covered {
            let message = db
                .messages
                .iter()
                .any(|m| m.id == id && m.thread_id == stretch.thread_id);
            let call = db.tool_calls.iter().any(|c| {
                c.id == id
                    && c.parent_call_id.is_none()
                    && db
                        .turns
                        .get(&c.turn_id)
                        .is_some_and(|t| t.thread_id == stretch.thread_id)
            });
            if !(message || call) || !covered.insert(id) {
                return Err(StorageError::ConstraintViolation(
                    "Invalid summary coverage".into(),
                ));
            }
        }
        let entries = db.stretches.entry(stretch.thread_id).or_default();
        if stretch.sequence != entries.len() + 1
            || stretch.covered.is_empty()
            || stretch.summary.trim().is_empty()
            || stretch
                .account
                .as_ref()
                .is_some_and(|a| stretch.sequence == 1 || a.trim().is_empty())
            || entries
                .iter()
                .any(|e| e.stretch.covered.iter().any(|id| covered.contains(id)))
        {
            return Err(StorageError::ConstraintViolation(
                "Invalid conversation stretch".into(),
            ));
        }
        stretch.mask(&self.secret_values);
        entries.push(WrittenStretch::new(stretch));
        Ok(())
    }

    async fn save_stretch_account(
        &self,
        thread_id: Uuid,
        sequence: usize,
        mut account: String,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        let entry = db
            .stretches
            .get_mut(&thread_id)
            .and_then(|entries| entries.get_mut(sequence.checked_sub(1)?))
            .filter(|entry| {
                sequence > 1 && entry.stretch.account.is_none() && !account.trim().is_empty()
            })
            .ok_or_else(|| {
                StorageError::ConstraintViolation("No summary is awaiting that account".into())
            })?;
        self.secret_values.mask(&mut account);
        entry.stretch.account = Some(account);
        entry.account_written_at = Some(chrono::Utc::now());
        Ok(())
    }

    async fn store_snapshot(&self, turn_id: Uuid, report_json: &str) -> Result<(), StorageError> {
        self.snapshot_write_count.fetch_add(1, Ordering::SeqCst);
        if self.fail_snapshot_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected snapshot write failure".into(),
            ));
        }
        let report: serde_json::Value = serde_json::from_str(report_json)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let history_compacted = report["compaction_applied"]
            .as_array()
            .is_some_and(|records| {
                records.iter().any(|record| {
                    matches!(
                        record["element"].as_str(),
                        Some("history" | "agent_history")
                    ) && record["messages_removed"]
                        .as_u64()
                        .is_some_and(|count| count > 0)
                })
            });
        let mut db = self.db.lock().await;
        if !db.turns.contains_key(&turn_id) {
            return Err(StorageError::NotFound {
                entity: "Turn".into(),
                id: turn_id.to_string(),
            });
        }
        db.snapshots
            .insert(turn_id, (report_json.to_owned(), chrono::Utc::now()));
        if history_compacted {
            db.history_compacted.insert(turn_id);
        } else {
            db.history_compacted.remove(&turn_id);
        }
        Ok(())
    }

    async fn store_snapshot_pinning_model(
        &self,
        turn_id: Uuid,
        report_json: &str,
        session_id: Uuid,
        model_key: String,
    ) -> Result<bool, StorageError> {
        self.store_snapshot(turn_id, report_json).await?;
        let mut db = self.db.lock().await;
        let Some(session) = db.sessions.get_mut(&session_id) else {
            return Ok(false);
        };
        if session.unmatched_model_choice.is_some()
            || session
                .selected_model_id
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty())
        {
            return Ok(false);
        }
        session.selected_model_id = Some(model_key);
        session.updated_at = chrono::Utc::now();
        Ok(true)
    }

    async fn get_snapshot(&self, turn_id: Uuid) -> Result<Option<String>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .snapshots
            .get(&turn_id)
            .map(|(report_json, _)| report_json.clone()))
    }

    async fn list_snapshots_by_topic(
        &self,
        topic_id: Uuid,
        limit: usize,
    ) -> Result<Vec<swage_storage::ContextSnapshotRecord>, StorageError> {
        self.last_snapshot_list_limit.store(limit, Ordering::SeqCst);
        let db = self.db.lock().await;
        let mut records = Vec::new();
        for (turn_id, (report_json, created_at)) in &db.snapshots {
            let Some(turn) = db.turns.get(turn_id) else {
                continue;
            };
            let Some(thread) = db.threads.get(&turn.thread_id) else {
                continue;
            };
            let Some(session) = db.sessions.get(&thread.session_id) else {
                continue;
            };
            if session.topic_id != topic_id {
                continue;
            }
            records.push(swage_storage::ContextSnapshotRecord {
                turn_id: *turn_id,
                session_id: session.id,
                topic_id,
                created_at: *created_at,
                report_json: report_json.clone(),
            });
        }
        records.sort_by_key(|record| std::cmp::Reverse(record.created_at));
        records.truncate(limit);
        Ok(records)
    }
}

fn mock_veto_notice(turn: &Turn) -> AppendMessage {
    AppendMessage {
        client_id: None,
        thread_id: turn.thread_id,
        turn_id: Some(turn.id),
        role: Role::User,
        origin: swage_storage::MessageOrigin::Platform,
        delivered: true,
        content: swage_storage::model::INBOUND_VETO_NOTICE.into(),
        attachments: Vec::new(),
        agent_id: turn.agent_id.clone(),
    }
}

#[async_trait]
impl MessageStore for MockStorage {
    async fn conversation_position(
        &self,
        thread_id: Uuid,
        current_turn_id: Option<Uuid>,
        reply_position: Option<i32>,
    ) -> Result<swage_protocol::plugin::ConversationPosition, StorageError> {
        let db = self.db.lock().await;
        let cutoff = reply_position.map(|reply_position| {
            db.messages
                .iter()
                .filter(|message| {
                    message.thread_id == thread_id
                        && current_turn_id.is_some()
                        && message.turn_id == current_turn_id
                })
                .map(|message| message.position)
                .min()
                .unwrap_or(reply_position)
        });
        let mut prior_assistant_replies = 0;
        let mut prior_turns = HashSet::new();
        for message in db.messages.iter().filter(|message| {
            message.thread_id == thread_id
                && message.history == swage_storage::MessageHistory::Replay
                && (current_turn_id.is_none() || message.turn_id != current_turn_id)
                && cutoff.is_none_or(|cutoff| message.position < cutoff)
        }) {
            if message.role == Role::Assistant && !message.delivered {
                prior_assistant_replies += 1;
            }
            prior_turns.extend(message.turn_id);
        }
        let prior_compacted_turns = prior_turns
            .iter()
            .filter(|id| {
                db.turns.contains_key(*id)
                    && (db.history_compacted.contains(*id)
                        || db.stretches.get(&thread_id).is_some_and(|entries| {
                            entries.iter().any(|e| e.stretch.turn_id == **id)
                        }))
            })
            .count() as u32;
        Ok(swage_protocol::plugin::ConversationPosition {
            prior_assistant_replies,
            prior_compacted_turns,
        })
    }

    async fn create_message(&self, message: NewMessage) -> Result<Message, StorageError> {
        let m = Message {
            attachments: message.attachments,
            turn_id: message.turn_id,
            origin: message.origin,
            delivered: message.delivered,
            agent_id: message.agent_id,
            ..swage_storage::fixtures::message(
                message.thread_id,
                message.role,
                message.content,
                message.position,
            )
        };
        self.db.lock().await.messages.push(m.clone());
        Ok(m)
    }

    async fn settle_queued_input(
        &self,
        turn_id: Uuid,
        admission: swage_storage::QueuedInputAdmission,
    ) -> Result<(), StorageError> {
        use swage_storage::turn_input_account::InputOutcome;
        let mut db = self.db.lock().await;
        let awaiting = |message: &Message| {
            message.turn_id == Some(turn_id)
                && message.role == Role::User
                && message.history == swage_storage::MessageHistory::TranscriptOnly
        };
        let refused = !matches!(admission, swage_storage::QueuedInputAdmission::Admitted(_));
        match admission {
            swage_storage::QueuedInputAdmission::Admitted(rows) => {
                for (id, content) in rows {
                    if db
                        .messages
                        .iter()
                        .any(|message| message.id == id && awaiting(message))
                    {
                        let db = &mut *db;
                        for message in &mut db.messages {
                            if message.id == id
                                || db.branch_input_sources.get(&message.id) == Some(&id)
                            {
                                message.content.clone_from(&content);
                                message.history = swage_storage::MessageHistory::Replay;
                            }
                        }
                        db.finish_branch_inputs(id, false);
                        if let Some((_, account)) =
                            db.turn_input_accounts.iter_mut().find(|(batch, account)| {
                                *batch == turn_id
                                    && account.message_id == id
                                    && account.outcome == InputOutcome::AwaitingAdmission
                            })
                        {
                            account.outcome = InputOutcome::Admitted;
                        }
                    }
                }
            }
            swage_storage::QueuedInputAdmission::Discarded
            | swage_storage::QueuedInputAdmission::Refused => {
                let discard = matches!(admission, swage_storage::QueuedInputAdmission::Discarded);
                let sources: Vec<_> = db
                    .messages
                    .iter()
                    .filter(|m| awaiting(m))
                    .map(|m| m.id)
                    .collect();
                for source in sources {
                    db.finish_branch_inputs(source, discard);
                }
                if discard {
                    db.messages.retain(|message| !awaiting(message));
                }
            }
            swage_storage::QueuedInputAdmission::Unreached => {}
        }
        if refused {
            for (_, account) in db
                .turn_input_accounts
                .iter_mut()
                .filter(|(batch, account)| {
                    *batch == turn_id && account.outcome == InputOutcome::AwaitingAdmission
                })
            {
                account.outcome = InputOutcome::Refused;
            }
        }
        Ok(())
    }

    async fn fail_inbound_veto(
        &self,
        turn_id: Uuid,
        reason: &str,
    ) -> Result<Vec<swage_storage::VetoedMessage>, StorageError> {
        let Some(turn) = self.get_turn(turn_id).await? else {
            return Ok(Vec::new());
        };
        if turn.state.is_terminal() {
            return Ok(Vec::new());
        }
        let removed = {
            let db = self.db.lock().await;
            db.turn_input_accounts
                .iter()
                .filter(|(batch, account)| {
                    *batch == turn_id
                        && account.outcome
                            == swage_storage::turn_input_account::InputOutcome::AwaitingAdmission
                })
                .map(|(_, account)| swage_storage::VetoedMessage {
                    id: account.message_id,
                    client_id: db
                        .messages
                        .iter()
                        .find(|message| message.id == account.message_id)
                        .and_then(|message| message.client_id),
                })
                .collect()
        };
        self.fail_turn(turn_id, reason).await?;
        self.settle_queued_input(turn_id, swage_storage::QueuedInputAdmission::Discarded)
            .await?;
        self.append_message(mock_veto_notice(&turn)).await?;
        Ok(removed)
    }

    async fn refuse_queued_message(
        &self,
        message_id: Uuid,
        refusal: swage_storage::QueuedMessageRefusal,
        explanation: &str,
    ) -> Result<Option<Uuid>, StorageError> {
        let awaiting = {
            let db = self.db.lock().await;
            db.messages
                .iter()
                .find(|message| {
                    message.id == message_id
                        && message.role == Role::User
                        && message.history == swage_storage::MessageHistory::TranscriptOnly
                })
                .cloned()
        };
        let Some(message) = awaiting else {
            return Ok(None);
        };
        let Some(draining) = self.get_turn(message.turn_id.unwrap_or_default()).await? else {
            return Ok(None);
        };
        if draining.state.is_terminal() {
            return Ok(None);
        }
        let refused = self
            .create_attributed_turn(
                swage_storage::NewTurn {
                    thread_id: message.thread_id,
                    agent_id: draining.agent_id.clone(),
                    state: swage_storage::TurnState::Failed,
                    user_input: Some(message.content.clone()),
                    parent_turn_id: None,
                },
                swage_storage::model::TurnAttribution {
                    attended: draining.attribution.attended,
                    client_id: None,
                    automation_owned: draining.attribution.automation_owned,
                    delivery_targets: Vec::new(),
                    limits_handed_on: draining.attribution.limits_handed_on.clone(),
                },
            )
            .await?;
        {
            let mut db = self.db.lock().await;
            if let Some(turn) = db.turns.get_mut(&refused.id) {
                turn.failure_message = Some(explanation.to_owned());
            }
            if let Some((_, account)) = db.turn_input_accounts.iter_mut().find(|(_, account)| {
                account.message_id == message_id
                    && account.outcome
                        == swage_storage::turn_input_account::InputOutcome::AwaitingAdmission
            }) {
                account.outcome = swage_storage::turn_input_account::InputOutcome::Refused;
                account.turn_id = refused.id;
            }
            db.finish_branch_inputs(
                message_id,
                refusal == swage_storage::QueuedMessageRefusal::Discarded,
            );
            match refusal {
                swage_storage::QueuedMessageRefusal::Kept => {
                    if let Some(row) = db.messages.iter_mut().find(|row| row.id == message_id) {
                        row.turn_id = Some(refused.id);
                    }
                }
                swage_storage::QueuedMessageRefusal::Discarded => {
                    db.messages.retain(|row| row.id != message_id);
                }
            }
            let remaining = db
                .messages
                .iter()
                .filter(|row| {
                    row.turn_id == Some(draining.id)
                        && row.role == Role::User
                        && row.history == swage_storage::MessageHistory::TranscriptOnly
                })
                .map(|row| row.content.clone())
                .collect::<Vec<_>>()
                .join("\n\n");
            if let Some(turn) = db.turns.get_mut(&draining.id) {
                turn.user_input = Some(remaining);
            }
        }
        if refusal == swage_storage::QueuedMessageRefusal::Discarded {
            self.append_message(mock_veto_notice(&refused)).await?;
        }
        Ok(Some(refused.id))
    }

    async fn append_message_with_history(
        &self,
        message: AppendMessage,
        history: swage_storage::MessageHistory,
    ) -> Result<Message, StorageError> {
        let call = self.append_message_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_append_message_at.load(Ordering::SeqCst) == call {
            return Err(StorageError::QueryFailed(
                "injected append message failure".into(),
            ));
        }
        let mut db = self.db.lock().await;
        let position = db
            .messages
            .iter()
            .filter(|existing| existing.thread_id == message.thread_id)
            .map(|existing| existing.position)
            .max()
            .map_or(0, |max_position| max_position + 1);
        let created = Message {
            workflow_run_id: None,
            client_id: message.client_id,
            attachments: message.attachments,
            turn_id: message.turn_id,
            origin: message.origin,
            delivered: message.delivered,
            history,
            agent_id: message.agent_id,
            ..swage_storage::fixtures::message(
                message.thread_id,
                message.role,
                message.content,
                position,
            )
        };
        db.messages.push(created.clone());
        Ok(created)
    }

    async fn list_messages_by_thread(&self, thread_id: Uuid) -> Result<Vec<Message>, StorageError> {
        self.check_message_lists()?;
        Ok(self.db.lock().await.thread_messages(thread_id))
    }

    async fn thread_snapshot(
        &self,
        session_id: Uuid,
        thread_id: Uuid,
    ) -> Result<swage_storage::model::ThreadSnapshot, StorageError> {
        self.check_message_lists()?;
        let db = self.db.lock().await;
        Ok(swage_storage::model::ThreadSnapshot {
            messages: db.thread_messages(thread_id),
            turns: db.thread_turns(thread_id),
            queued: db.session_queue(session_id),
        })
    }

    async fn get_latest_for_session(
        &self,
        session_id: Uuid,
    ) -> Result<Option<Message>, StorageError> {
        let db = self.db.lock().await;
        // Collect thread_ids belonging to this session.
        let thread_ids: std::collections::HashSet<Uuid> = db
            .threads
            .values()
            .filter(|t| t.session_id == session_id)
            .map(|t| t.id)
            .collect();
        // Return the message with the highest position across all threads.
        Ok(db
            .messages
            .iter()
            .filter(|m| thread_ids.contains(&m.thread_id))
            .max_by_key(|m| (m.created_at, m.position))
            .cloned())
    }

    async fn get_message(&self, id: Uuid) -> Result<Option<Message>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .messages
            .iter()
            .find(|m| m.id == id)
            .cloned())
    }

    async fn delete_by_thread(&self, thread_id: Uuid) -> Result<(), StorageError> {
        self.db
            .lock()
            .await
            .messages
            .retain(|m| m.thread_id != thread_id);
        Ok(())
    }
}

#[async_trait]
impl ToolCallStore for MockStorage {
    async fn create_tool_call(
        &self,
        tool_call: NewToolCall,
    ) -> Result<ToolCallRecord, StorageError> {
        if self.fail_tool_call_creates.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "tool-call creation refused by the test".into(),
            ));
        }
        let record = ToolCallRecord {
            admitted_as: None,
            execution: tool_call.execution,
            id: Uuid::new_v4(),
            turn_id: tool_call.turn_id,
            agent_id: tool_call.agent_id,
            call_id: tool_call.call_id,
            tool: tool_call.tool,
            arguments: tool_call.arguments,
            result: tool_call.result,
            model_result: tool_call.model_result,
            status: tool_call.status,
            duration_ms: tool_call.duration_ms,
            truncated: tool_call.truncated,
            total_bytes: tool_call.total_bytes,
            provider_round: tool_call.provider_round,
            position: tool_call.position,
            created_at: chrono::Utc::now(),
            parent_call_id: tool_call.parent_call_id,
            display_summary: tool_call.display_summary,
        };
        let mut db = self.db.lock().await;
        // A call created with its result is settled as it is made.
        if record.status.is_some() || record.result.is_some() || record.model_result.is_some() {
            db.tool_call_settled_at.insert(record.id, record.created_at);
        }
        db.tool_calls.push(record.clone());
        Ok(record)
    }

    async fn get_tool_call(&self, id: Uuid) -> Result<Option<ToolCallRecord>, StorageError> {
        let db = self.db.lock().await;
        Ok(db.tool_calls.iter().find(|tc| tc.id == id).cloned())
    }

    async fn get_tool_call_by_turn_and_call_id(
        &self,
        turn_id: Uuid,
        call_id: &str,
    ) -> Result<Option<ToolCallRecord>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .tool_calls
            .iter()
            .find(|tc| tc.turn_id == turn_id && tc.call_id == call_id)
            .cloned())
    }

    async fn update_tool_call_result(
        &self,
        id: Uuid,
        result: &str,
        model_result: &str,
        status: &str,
        duration_ms: i64,
        truncated: bool,
        total_bytes: Option<i64>,
        execution: Option<swage_protocol::client::conversation::ToolExecution>,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), StorageError> {
        if self.fail_tool_call_settlement.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "tool-call settlement refused by the test".into(),
            ));
        }
        let mut db = self.db.lock().await;
        let tc = db
            .tool_calls
            .iter_mut()
            .find(|tc| tc.id == id)
            .ok_or_else(|| StorageError::QueryFailed(format!("no tool call with id {id}")))?;
        tc.result = Some(result.to_string());
        tc.model_result = Some(model_result.to_string());
        tc.status = Some(status.to_string());
        tc.duration_ms = Some(duration_ms);
        tc.truncated = truncated;
        tc.total_bytes = total_bytes;
        tc.execution = execution;
        tc.admitted_as = admitted_as;
        db.tool_call_settled_at.insert(id, chrono::Utc::now());
        Ok(())
    }

    async fn record_tool_call_handover(
        &self,
        id: Uuid,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        if let Some(tc) = db
            .tool_calls
            .iter_mut()
            .find(|tc| tc.id == id && tc.status.is_none())
        {
            tc.admitted_as = admitted_as;
        }
        Ok(())
    }

    async fn record_cut_off_tool_call(
        &self,
        id: Uuid,
        execution: swage_protocol::client::conversation::ToolExecution,
        duration_ms: i64,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        if let Some(tc) = db
            .tool_calls
            .iter_mut()
            .find(|tc| tc.id == id && tc.status.is_none())
        {
            tc.execution = Some(execution);
            tc.duration_ms = Some(duration_ms);
            tc.admitted_as = admitted_as;
        }
        Ok(())
    }

    async fn list_tool_calls_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ToolCallRecord>, StorageError> {
        let db = self.db.lock().await;
        let mut calls: Vec<ToolCallRecord> = db
            .tool_calls
            .iter()
            .filter(|tc| tc.turn_id == turn_id)
            .cloned()
            .collect();
        calls.sort_by_key(|tc| (tc.provider_round, tc.position));
        Ok(calls)
    }
}

// Stub: no plugin is installed in gateway turn tests.
#[async_trait]
impl PluginStore for MockStorage {
    async fn record_plugin_revision(
        &self,
        _revision: NewPluginRevision,
        _: swage_protocol::client::plugin::PluginInstallEnablement,
        _: Option<Uuid>,
    ) -> Result<PluginRevisionRecord, StorageError> {
        Err(StorageError::QueryFailed(
            "plugin installs are not exercised in turn tests".to_owned(),
        ))
    }
    async fn list_plugin_revisions(&self) -> Result<Vec<PluginRevisionRecord>, StorageError> {
        Ok(vec![])
    }
    async fn remove_plugin(
        &self,
        _: &str,
        _: u32,
        _: &str,
        _: Option<Uuid>,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed(
            "plugin removals require SQLite".into(),
        ))
    }
    async fn set_plugin_enablement(
        &self,
        _plugin_name: &str,
        _topic_id: Option<Uuid>,
        _enabled: bool,
        _: Option<Uuid>,
    ) -> Result<PluginEnablementRecord, StorageError> {
        Err(StorageError::QueryFailed(
            "plugin enablement is not exercised in turn tests".to_owned(),
        ))
    }
    async fn list_plugin_secret_grants(
        &self,
    ) -> Result<Vec<swage_storage::model::PluginSecretGrant>, StorageError> {
        Ok(Vec::new())
    }
    async fn set_plugin_secret_grant(
        &self,
        _: &swage_storage::model::PluginSecretDeclaration,
        _: Option<Uuid>,
        _: swage_storage::model::SecretChangeMaker<'_>,
    ) -> Result<swage_storage::model::PluginSecretGrantChange, StorageError> {
        Err(StorageError::QueryFailed(
            "plugin secret grants require SQLite".into(),
        ))
    }
    async fn plugin_secret_reference(
        &self,
        _: &swage_storage::model::PluginSecretDeclaration,
        _: Option<Uuid>,
    ) -> Result<Option<String>, StorageError> {
        Ok(None)
    }
    async fn record_plugin_secret_delivery(
        &self,
        _: &swage_storage::model::PluginSecretDeclaration,
        _: &swage_storage::model::SecretRecord,
        _: NewAuditEvent,
    ) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn save_plugin_settings(
        &self,
        _: &str,
        _: &str,
        _: Option<(&str, &str)>,
        _: u32,
        _: Option<serde_json::Value>,
        _: NewAuditEvent,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed(
            "plugin settings are not exercised in turn tests".into(),
        ))
    }
    async fn prune_plugin_settings(&self, _: &str, _: Vec<String>) -> Result<(), StorageError> {
        Ok(())
    }
    async fn list_plugin_settings(&self) -> Result<Vec<PluginSettingsRecord>, StorageError> {
        Ok(vec![])
    }
    async fn list_plugin_enablement(&self) -> Result<Vec<PluginEnablementRecord>, StorageError> {
        Ok(vec![])
    }
}

#[async_trait]
impl TurnGraphStore for MockStorage {
    /// A revision is answered as recorded, so a turn test can run under
    /// one; nothing is kept for a reload.
    async fn record_turn_graph_revision(
        &self,
        revision: swage_storage::model::NewTurnGraphRevision,
        event: Option<NewAuditEvent>,
    ) -> Result<swage_storage::model::TurnGraphRevisionRecord, StorageError> {
        if let Some(event) = event {
            swage_storage::AuditStore::create_audit_event(self, event).await?;
        }
        Ok(swage_storage::model::TurnGraphRevisionRecord {
            revision: revision.revision,
            graph: revision.graph,
            activation: revision.activation,
            failure: revision.failure,
            created_at: chrono::Utc::now(),
        })
    }
    async fn list_turn_graph_revisions(
        &self,
    ) -> Result<Vec<swage_storage::model::TurnGraphRevisionRecord>, StorageError> {
        Ok(Vec::new())
    }
    async fn activate_turn_graph_revision(
        &self,
        _: u32,
        event: NewAuditEvent,
    ) -> Result<(), StorageError> {
        swage_storage::AuditStore::create_audit_event(self, event)
            .await
            .map(|_| ())
    }
}

#[async_trait]
impl swage_storage::store::SkillSwitchStore for MockStorage {
    async fn list_skill_switches(
        &self,
    ) -> Result<Vec<swage_storage::model::SkillSwitchRecord>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .skill_switches
            .values()
            .cloned()
            .collect())
    }
    async fn set_skill_switch(
        &self,
        skill_name: &str,
        switched_on: bool,
        event: NewAuditEvent,
    ) -> Result<swage_storage::model::SkillSwitchRecord, StorageError> {
        swage_storage::AuditStore::create_audit_event(self, event).await?;
        let record = swage_storage::model::SkillSwitchRecord {
            skill_name: skill_name.to_owned(),
            switched_on,
            changed_at: chrono::Utc::now(),
        };
        self.db
            .lock()
            .await
            .skill_switches
            .insert(skill_name.to_owned(), record.clone());
        Ok(record)
    }
}

#[async_trait]
impl TurnOpeningStore for MockStorage {
    async fn record_turn_opening(
        &self,
        record: TurnOpeningRecord,
        definitions: Vec<(String, serde_json::Value)>,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        db.sent_tool_definitions.extend(definitions);
        db.turn_openings.insert(record.turn_id, record);
        Ok(())
    }

    async fn standing_turn_openings(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<TurnOpeningRecord>, StorageError> {
        let db = self.db.lock().await;
        let records: Vec<_> = db
            .turns_written
            .iter()
            .filter(|id| {
                db.turns
                    .get(id)
                    .is_some_and(|turn| turn.thread_id == thread_id)
            })
            .filter_map(|id| db.turn_openings.get(id).cloned())
            .collect();
        let standing = records.iter().rposition(|record| record.opening.is_some());
        Ok(standing.map_or_else(Vec::new, |from| records[from..].to_vec()))
    }

    async fn sent_tool_definitions(
        &self,
        digests: &[String],
    ) -> Result<HashMap<String, serde_json::Value>, StorageError> {
        let db = self.db.lock().await;
        Ok(digests
            .iter()
            .filter_map(|digest| {
                db.sent_tool_definitions
                    .get(digest)
                    .map(|definition| (digest.clone(), definition.clone()))
            })
            .collect())
    }
}

#[async_trait]
impl SkillActivationStore for MockStorage {
    async fn activate_skill(&self, session_id: Uuid, skill_name: &str) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        let known = |active: &ActiveSkillRecord| {
            active.session_id == session_id && active.skill_name == skill_name
        };
        if !db.active_skills.iter().any(known) {
            db.active_skills.push(ActiveSkillRecord {
                session_id,
                skill_name: skill_name.to_owned(),
                activated_at: chrono::Utc::now(),
            });
        }
        Ok(())
    }
    async fn deactivate_skill(
        &self,
        session_id: Uuid,
        skill_name: &str,
    ) -> Result<bool, StorageError> {
        let mut db = self.db.lock().await;
        let before = db.active_skills.len();
        db.active_skills
            .retain(|active| active.session_id != session_id || active.skill_name != skill_name);
        Ok(db.active_skills.len() < before)
    }
    async fn list_active_skills(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ActiveSkillRecord>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .active_skills
            .iter()
            .filter(|active| active.session_id == session_id)
            .cloned()
            .collect())
    }
    async fn clear_active_skills(&self, session_id: Uuid) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        db.active_skills
            .retain(|active| active.session_id != session_id);
        Ok(())
    }
}

#[async_trait]
impl ApprovalStore for MockStorage {
    async fn decide_session_question(
        &self,
        _session_id: Uuid,
        _id: Uuid,
        _decision: swage_storage::model::SessionQuestionDecision,
    ) -> Result<swage_storage::model::SessionQuestionResult<()>, StorageError> {
        unimplemented!("session decisions require SQLite in these tests")
    }

    async fn replace_session_questions(
        &self,
        replaced: Vec<(Uuid, Uuid)>,
        reason: &str,
        question: NewApprovalRequest,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        {
            let mut db = self.db.lock().await;
            let open = replaced.iter().all(|(_, id)| {
                db.approvals
                    .get(id)
                    .is_some_and(|earlier| earlier.state == ApprovalState::Pending)
            });
            if !open {
                return Ok(None);
            }
            for (_, id) in replaced {
                if let Some(earlier) = db.approvals.get_mut(&id) {
                    earlier.state = ApprovalState::Expired;
                    earlier.decision_reason = Some(reason.to_owned());
                    earlier.decided_at = Some(chrono::Utc::now());
                }
            }
        }
        self.create_approval_as(Uuid::new_v4(), question)
            .await
            .map(Some)
    }

    async fn refresh_session_question(
        &self,
        session_id: Uuid,
        id: Uuid,
    ) -> Result<swage_storage::model::SessionQuestionResult<()>, StorageError> {
        use swage_protocol::client::question::QuestionOwner;
        use swage_storage::model::SessionQuestionResult;

        let mut db = self.db.lock().await;
        let Some(question) = db.approvals.get_mut(&id).filter(|question| {
            question.owner == QuestionOwner::Session(session_id)
                && question.state == ApprovalState::Pending
        }) else {
            return Ok(SessionQuestionResult::Closed);
        };
        let now = chrono::Utc::now();
        if question.timeout_at.is_some_and(|deadline| deadline <= now) {
            question.state = ApprovalState::Expired;
            question.decided_at = Some(now);
            question.decision_reason = Some("question timed out".into());
            return Ok(SessionQuestionResult::ExpiredNow);
        }
        Ok(SessionQuestionResult::InTime(()))
    }

    async fn create_approval_as(
        &self,
        id: Uuid,
        approval: NewApprovalRequest,
    ) -> Result<ApprovalRequest, StorageError> {
        use swage_protocol::client::question::QuestionOwner;
        let mut db = self.db.lock().await;
        let session_id = match approval.owner {
            QuestionOwner::Session(id) => Some(id),
            QuestionOwner::Turn(id) => db
                .turns
                .get(&id)
                .and_then(|turn| db.threads.get(&turn.thread_id))
                .map(|thread| thread.session_id),
            QuestionOwner::ReplyAction(action) => db
                .messages
                .iter()
                .find(|m| m.id == action.message_id)
                .and_then(|m| db.threads.get(&m.thread_id))
                .map(|thread| thread.session_id),
        };
        let approval_req = ApprovalRequest {
            id,
            owner: approval.owner,
            session_id,
            agent_id: approval.agent_id,
            subject: approval.subject,
            offered: approval.offered,
            alternatives: approval.alternatives,
            alternative: None,
            tool_name: approval.tool_name,
            tool_arguments: approval.tool_arguments,
            hook_name: approval.hook_name,
            prompt: approval.prompt,
            context: approval.context,
            timeout_at: approval.timeout_at,
            timeout_policy: approval.timeout_policy,
            state: ApprovalState::Pending,
            decision_reason: None,
            decided_at: None,
            used_at: None,
            allowed_for: None,
            place: approval.place,
            created_at: chrono::Utc::now(),
        };
        db.approvals.insert(approval_req.id, approval_req.clone());
        Ok(approval_req)
    }

    async fn get_approval(&self, id: Uuid) -> Result<Option<ApprovalRequest>, StorageError> {
        let approval = self.db.lock().await.approvals.get(&id).cloned();
        let barrier = {
            let mut hook = self.approval_read_barrier.lock().unwrap();
            hook.as_mut().and_then(|(barrier, remaining)| {
                if *remaining == 0 {
                    return None;
                }
                *remaining -= 1;
                Some(Arc::clone(barrier))
            })
        };
        if let Some(barrier) = barrier {
            barrier.wait().await;
        }
        Ok(approval)
    }

    async fn list_pending_by_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<ApprovalRequest>, StorageError> {
        let db = self.db.lock().await;
        let mut result: Vec<_> = db
            .approvals
            .values()
            .filter(|a| a.agent_id == agent_id && a.state == ApprovalState::Pending)
            .cloned()
            .collect();
        result.sort_by_key(|a| a.created_at);
        Ok(result)
    }

    async fn list_pending_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ApprovalRequest>, StorageError> {
        let db = self.db.lock().await;
        let mut result: Vec<_> = db
            .approvals
            .values()
            .filter(|a| a.state == ApprovalState::Pending && a.session_id == Some(session_id))
            .cloned()
            .collect();
        result.sort_by_key(|a| a.created_at);
        Ok(result)
    }

    async fn list_session_approvals(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ApprovalRequest>, StorageError> {
        let mut asked = self.list_approvals().await?;
        asked.retain(|question| question.session_id == Some(session_id));
        Ok(asked)
    }

    async fn list_all_pending(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        let db = self.db.lock().await;
        let mut result: Vec<_> = db
            .approvals
            .values()
            .filter(|a| a.state == ApprovalState::Pending)
            .cloned()
            .collect();
        result.sort_by_key(|a| a.created_at);
        Ok(result)
    }

    async fn list_approvals(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        let db = self.db.lock().await;
        let mut result: Vec<_> = db.approvals.values().cloned().collect();
        result.sort_by_key(|approval| std::cmp::Reverse(approval.created_at));
        Ok(result)
    }

    async fn update_approval_state(
        &self,
        id: Uuid,
        state: ApprovalState,
        reason: Option<&str>,
    ) -> Result<bool, StorageError> {
        if self.fail_next_approval_write.swap(false, Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "transient approval write failure".into(),
            ));
        }
        if state == ApprovalState::Approved && self.pause_approved_writes.load(Ordering::SeqCst) {
            self.approved_write_started.notify_one();
            self.approved_write_release.notified().await;
        }
        let mut db = self.db.lock().await;
        match db.approvals.get_mut(&id) {
            None => Ok(false),
            Some(approval) => {
                let left_to_a_session = matches!(
                    approval.owner,
                    swage_protocol::client::question::QuestionOwner::Session(_)
                );
                if approval.state != ApprovalState::Pending || left_to_a_session {
                    return Ok(false);
                }
                approval.state = state;
                approval.decision_reason = reason.map(|s| s.to_string());
                approval.decided_at = Some(chrono::Utc::now());
                Ok(true)
            }
        }
    }

    async fn leave_question_waiting(
        &self,
        id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        use swage_protocol::client::question::QuestionOwner;
        let mut db = self.db.lock().await;
        Ok(db
            .approvals
            .get_mut(&id)
            .filter(|question| {
                question.state == ApprovalState::Pending && question.owner.turn_id().is_some()
            })
            .map(|question| {
                question.owner = QuestionOwner::Session(session_id);
                question.session_id = Some(session_id);
                question.clone()
            }))
    }

    async fn allow_after_all(
        &self,
        id: Uuid,
        session_id: Uuid,
        scope: swage_protocol::client::question::AnswerScope,
        alternative: Option<u32>,
        remember: Vec<swage_protocol::client::question::RememberedAnswer>,
    ) -> Result<bool, StorageError> {
        use swage_protocol::client::question::QuestionOwner;
        {
            let mut db = self.db.lock().await;
            let Some(question) = db.approvals.get_mut(&id).filter(|question| {
                matches!(
                    question.state,
                    ApprovalState::Rejected | ApprovalState::Expired
                ) && !matches!(question.owner, QuestionOwner::ReplyAction(_))
            }) else {
                return Ok(false);
            };
            question.owner = QuestionOwner::Session(session_id);
            question.session_id = Some(session_id);
            question.state = ApprovalState::Approved;
            question.allowed_for = Some(scope);
            question.alternative = alternative;
            question.decided_at = Some(chrono::Utc::now());
        }
        for answer in remember {
            self.remember_answer(answer, Some(id)).await?;
        }
        Ok(true)
    }

    async fn answers_not_ended(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        use swage_protocol::client::question::QuestionOwner;
        let db = self.db.lock().await;
        Ok(db
            .approvals
            .values()
            .filter(|answer| {
                answer.state == ApprovalState::Approved
                    && answer.used_at.is_none()
                    && matches!(answer.owner, QuestionOwner::Session(_))
            })
            .cloned()
            .collect())
    }

    async fn end_answers(&self, ids: Vec<Uuid>) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        for id in ids {
            if let Some(answer) = db.approvals.get_mut(&id) {
                answer.used_at.get_or_insert_with(chrono::Utc::now);
            }
        }
        Ok(())
    }

    async fn use_answer_for_resumption(
        &self,
        id: Uuid,
        session_id: Uuid,
        _turn_id: Uuid,
    ) -> Result<Option<swage_protocol::client::resource::Resource>, StorageError> {
        let mut db = self.db.lock().await;
        let Some(answer) = db.approvals.get_mut(&id) else {
            return Ok(None);
        };
        if answer.state != ApprovalState::Approved
            || answer.used_at.is_some()
            || answer.owner != swage_protocol::client::question::QuestionOwner::Session(session_id)
        {
            return Ok(None);
        }
        let resource = answer.resumed_resource();
        if resource.is_some() {
            answer.used_at = Some(chrono::Utc::now());
        }
        Ok(resource)
    }

    async fn use_answer_for_change(
        &self,
        sessions: Vec<Uuid>,
        _turn_id: Option<Uuid>,
        schedule_id: Option<Uuid>,
        asked: swage_protocol::client::question::QuestionSubject,
        call: Option<(String, serde_json::Value)>,
        also_opens: Vec<swage_protocol::client::question::AlsoOpens>,
        expected_change_digest: Option<String>,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        use swage_protocol::client::question::QuestionOwner;
        let mut db = self.db.lock().await;
        let mut unused: Vec<_> = db
            .approvals
            .values_mut()
            .filter(|answer| {
                answer.state == ApprovalState::Approved
                    && answer.used_at.is_none()
                    && matches!(answer.owner, QuestionOwner::Session(id) if sessions.contains(&id))
                    && answer.allows_once(
                        &asked,
                        call.as_ref(),
                        &also_opens,
                        schedule_id,
                        expected_change_digest.as_deref(),
                    )
            })
            .collect();
        unused.sort_by_key(|answer| answer.created_at);
        Ok(unused.into_iter().next().map(|answer| {
            answer.used_at = Some(chrono::Utc::now());
            answer.clone()
        }))
    }

    async fn set_approval_deadline(
        &self,
        id: Uuid,
        timeout_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), StorageError> {
        if let Some(approval) = self.db.lock().await.approvals.get_mut(&id)
            && approval.state == ApprovalState::Pending
        {
            approval.timeout_at = timeout_at;
        }
        Ok(())
    }

    async fn record_turn_stop(
        &self,
        turn_id: Uuid,
        reason: &str,
        at: chrono::DateTime<chrono::Utc>,
        hold_queue: bool,
    ) -> Result<u64, StorageError> {
        let mut db = self.db.lock().await;
        let session_id = db
            .turns
            .get(&turn_id)
            .and_then(|turn| db.threads.get(&turn.thread_id))
            .map(|thread| thread.session_id);
        let metadata = if hold_queue {
            serde_json::json!({})
        } else {
            serde_json::json!({ "hold_queue": false })
        };
        let stop = swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id,
            entity_kind: "turn".into(),
            entity_id: turn_id.to_string(),
            event_kind: swage_storage::TURN_STOP_REQUESTED.into(),
            summary: reason.to_owned(),
            metadata,
        };
        let stop = self.prepare_audit_event(stop, at)?;
        let mut recorded = 0;
        for approval in db.approvals.values_mut().filter(|approval| {
            approval.owner == swage_protocol::client::question::QuestionOwner::Turn(turn_id)
                && approval.state == ApprovalState::Pending
        }) {
            approval.decided_at = Some(at);
            approval.state = ApprovalState::Expired;
            approval.decision_reason = Some(reason.to_owned());
            recorded += 1;
        }
        db.audit_events.push(stop);
        Ok(recorded)
    }

    async fn cleanup_orphaned_approvals(&self) -> Result<u64, StorageError> {
        let mut db = self.db.lock().await;
        let expired_ids: Vec<_> = db
            .approvals
            .iter()
            .filter(|(_, a)| matches!(a.owner, swage_protocol::client::question::QuestionOwner::Turn(id) if !db.turns.contains_key(&id)))
            .map(|(id, _)| *id)
            .collect();
        let count = expired_ids.len() as u64;
        for id in expired_ids {
            if let Some(approval) = db.approvals.get_mut(&id)
                && approval.state == ApprovalState::Pending
            {
                approval.state = ApprovalState::Expired;
                approval.decided_at = Some(chrono::Utc::now());
            }
        }
        Ok(count)
    }

    async fn approve_and_remember(
        &self,
        id: Uuid,
        reason: Option<&str>,
        alternative: Option<u32>,
        answer: swage_protocol::client::question::RememberedAnswer,
        login: Option<(Uuid, u32)>,
    ) -> Result<Option<bool>, StorageError> {
        if !self
            .update_approval_state(id, ApprovalState::Approved, reason)
            .await?
        {
            return Ok(None);
        }
        self.db
            .lock()
            .await
            .approvals
            .get_mut(&id)
            .unwrap()
            .alternative = alternative;
        match self
            .remember_answer_if_current(answer, Some(id), login)
            .await
        {
            Ok(_) => Ok(Some(true)),
            Err(StorageError::ConstraintViolation(_)) => Ok(Some(false)),
            Err(error) => Err(error),
        }
    }

    async fn remember_answer_if_current(
        &self,
        answer: swage_protocol::client::question::RememberedAnswer,
        approval_id: Option<Uuid>,
        login: Option<(Uuid, u32)>,
    ) -> Result<swage_storage::StoredRememberedAnswer, StorageError> {
        let mut db = self.db.lock().await;
        if let Some((id, marks)) = login
            && db.secrets.get(&id).is_none_or(|record| {
                record.times_marked != marks
                    || record.status != "active"
                    || record.ended_at.is_some()
            })
        {
            return Err(StorageError::ConstraintViolation(
                "The login changed.".into(),
            ));
        }
        if let Some(kept) = db
            .remembered_answers
            .iter()
            .find(|kept| kept.answer == answer)
        {
            return Ok(kept.clone());
        }
        let stored = swage_storage::StoredRememberedAnswer {
            id: Uuid::new_v4(),
            answer,
            approval_id,
            created_at: chrono::Utc::now(),
        };
        db.remembered_answers.push(stored.clone());
        Ok(stored)
    }

    async fn remembered_answers(
        &self,
        place: swage_protocol::client::question::QuestionPlace,
    ) -> Result<Vec<swage_storage::StoredRememberedAnswer>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .remembered_answers
            .iter()
            .filter(|kept| kept.answer.remembered_for.includes(&place))
            .cloned()
            .collect())
    }

    async fn every_remembered_answer(
        &self,
    ) -> Result<Vec<swage_storage::StoredRememberedAnswer>, StorageError> {
        Ok(self.db.lock().await.remembered_answers.clone())
    }

    async fn forget_answer(
        &self,
        id: Uuid,
        _: &str,
        _: Option<swage_storage::ActingAgent>,
    ) -> Result<Option<RememberedAnswer>, StorageError> {
        let mut db = self.db.lock().await;
        let position = db
            .remembered_answers
            .iter()
            .position(|answer| answer.id == id);
        Ok(position.map(|index| db.remembered_answers.remove(index).answer))
    }
}

#[async_trait]
impl swage_storage::store::DeliveryStore for MockStorage {
    async fn pending_chat_turns(
        &self,
    ) -> Result<Vec<swage_storage::store::PendingChatTurn>, StorageError> {
        Ok(Vec::new())
    }
    async fn discarded_chat_inputs(
        &self,
    ) -> Result<Vec<swage_storage::store::DiscardedChatInput>, StorageError> {
        Ok(Vec::new())
    }
    async fn prepare_chat_deliveries(
        &self,
        _: swage_storage::store::ReplySource,
        _: &[swage_storage::store::ChatDelivery],
    ) -> Result<bool, StorageError> {
        Ok(true)
    }
    async fn pending_chat_deliveries(
        &self,
    ) -> Result<Vec<swage_storage::store::ChatDelivery>, StorageError> {
        Ok(Vec::new())
    }
    async fn begin_chat_delivery(&self, _: Uuid) -> Result<bool, StorageError> {
        Ok(true)
    }
    async fn reset_chat_delivery(&self, _: Uuid) -> Result<(), StorageError> {
        Ok(())
    }
    async fn settle_chat_delivery(
        &self,
        _: Uuid,
        _: &str,
        _: Option<String>,
    ) -> Result<(), StorageError> {
        Ok(())
    }
    async fn begin_schedule_deliveries(
        &self,
        _: swage_storage::NewScheduleDeliveries,
    ) -> Result<Vec<swage_storage::ScheduleDelivery>, StorageError> {
        Ok(Vec::new())
    }

    async fn record_schedule_progress(
        &self,
        _: &swage_storage::ScheduleDelivery,
        _: bool,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    async fn settle_schedule_delivery(
        &self,
        _: &swage_storage::ScheduleDelivery,
        _: Option<swage_storage::store::DeliveryProblem>,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    async fn create_delivery_record(
        &self,
        delivery: swage_storage::NewDeliveryRecord,
    ) -> Result<swage_storage::DeliveryRecord, StorageError> {
        Ok(swage_storage::DeliveryRecord {
            id: Uuid::new_v4(),
            session_id: delivery.session_id,
            run_id: delivery.run_id,
            turn_id: delivery.turn_id,
            target: delivery.target,
            content: delivery.content,
            status: delivery.status,
            error: delivery.error,
            delivered_at: chrono::Utc::now(),
        })
    }

    async fn channel_delivery_summaries(
        &self,
    ) -> Result<Vec<swage_storage::store::ChannelDeliverySummary>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_delivery_records(
        &self,
    ) -> Result<Vec<swage_storage::DeliveryRecord>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_delivery_records_by_session(
        &self,
        _session_id: Uuid,
    ) -> Result<Vec<swage_storage::DeliveryRecord>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_run_deliveries(
        &self,
        _run_id: Uuid,
    ) -> Result<Vec<swage_storage::ScheduleDelivery>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_schedule_deliveries(
        &self,
        _schedule_id: Uuid,
    ) -> Result<Vec<swage_storage::ScheduleDelivery>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_latest_schedule_deliveries(
        &self,
        _schedule_id: Uuid,
    ) -> Result<Vec<swage_storage::ScheduleDelivery>, StorageError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl swage_storage::store::ChannelQueueStore for MockStorage {
    async fn ingest_channel_inbound(
        &self,
        messages: Vec<swage_storage::NewChannelInboundMessage>,
        _cursor_integration: &str,
        _cursor_account: &str,
        _cursor: &str,
    ) -> Result<usize, StorageError> {
        let mut db = self.db.lock().await;
        let count = messages.len();
        for message in messages {
            db.channel_messages
                .push(swage_storage::ChannelInboundMessage {
                    id: Uuid::new_v4(),
                    integration: message.integration,
                    account: message.account,
                    conversation: message.conversation,
                    external_id: message.external_id,
                    sender: message.sender,
                    content: message.content,
                    state: swage_storage::ChannelInboundMessageState::Pending,
                    discard_reason: None,
                    turn_id: None,
                    received_at: chrono::Utc::now(),
                    presented_at: None,
                    sent_at: message.sent_at,
                    external_message_id: message.external_message_id,
                    reply_to_message_id: message.reply_to_message_id,
                });
        }
        Ok(count)
    }

    async fn ingest_channel_inbound_with_link_commands(
        &self,
        messages: Vec<swage_storage::NewChannelInboundMessage>,
        _link_commands: Vec<swage_storage::NewPendingChannelLinkCommand>,
        cursor_integration: &str,
        cursor_account: &str,
        cursor: &str,
    ) -> Result<(usize, usize), StorageError> {
        let count = self
            .ingest_channel_inbound(messages, cursor_integration, cursor_account, cursor)
            .await?;
        Ok((count, 0))
    }

    async fn list_pending_link_commands(
        &self,
        _integration: &str,
    ) -> Result<Vec<swage_storage::PendingChannelLinkCommand>, StorageError> {
        Ok(Vec::new())
    }

    async fn mark_pending_link_command_invalid(
        &self,
        _: Uuid,
        _: swage_storage::NewAuditEvent,
    ) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn begin_pending_link_reply(&self, _: Uuid) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn reset_pending_link_reply(&self, _: Uuid) -> Result<(), StorageError> {
        Ok(())
    }

    async fn finish_pending_link_command(
        &self,
        _: Uuid,
        _: swage_storage::NewAuditEvent,
    ) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn get_channel_cursor(
        &self,
        _integration: &str,
        _account: &str,
    ) -> Result<Option<String>, StorageError> {
        Ok(None)
    }

    async fn list_pending_channel_messages(
        &self,
    ) -> Result<Vec<swage_storage::ChannelInboundMessage>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .channel_messages
            .iter()
            .filter(|row| row.state == swage_storage::ChannelInboundMessageState::Pending)
            .cloned()
            .collect())
    }

    async fn list_pending_channel_origins(
        &self,
    ) -> Result<Vec<swage_storage::PendingChannelOrigin>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_pending_by_origin(
        &self,
        origin: swage_storage::PendingChannelOrigin,
    ) -> Result<Vec<swage_storage::ChannelInboundMessage>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .channel_messages
            .iter()
            .filter(|row| {
                row.state == swage_storage::ChannelInboundMessageState::Pending
                    && row.integration == origin.integration
                    && row.account == origin.account
                    && row.conversation == origin.conversation
            })
            .cloned()
            .collect())
    }

    async fn discard_channel_messages(
        &self,
        _message_ids: Vec<Uuid>,
        _reason: &str,
    ) -> Result<u64, StorageError> {
        Ok(0)
    }

    async fn list_channel_messages_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<swage_storage::ChannelInboundMessage>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .channel_messages
            .iter()
            .filter(|row| row.turn_id == Some(turn_id))
            .cloned()
            .collect())
    }

    async fn channel_messages(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<swage_storage::ChannelInboundMessage>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .channel_messages
            .iter()
            .filter(|row| ids.contains(&row.id))
            .cloned()
            .collect())
    }

    async fn present_channel_messages_on(
        &self,
        turn_id: Uuid,
        message_ids: &[Uuid],
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        for row in db.channel_messages.iter_mut().filter(|row| {
            message_ids.contains(&row.id)
                && row.state == swage_storage::ChannelInboundMessageState::Presented
        }) {
            row.turn_id = Some(turn_id);
        }
        Ok(())
    }

    async fn requeue_presented_for_inflight_turns(&self) -> Result<u64, StorageError> {
        Ok(0)
    }
}

impl MockStorage {
    fn prepare_audit_event(
        &self,
        event: swage_storage::NewAuditEvent,
        created_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<swage_storage::AuditEvent, StorageError> {
        if self.fail_audit_writes.load(Ordering::SeqCst)
            || *self.fail_audit_writes_of_kind.lock().unwrap() == Some(event.event_kind.as_str())
        {
            return Err(StorageError::QueryFailed(
                "injected audit write failure".into(),
            ));
        }
        let event = swage_storage::AuditEvent {
            id: event.id,
            session_id: event.session_id,
            entity_kind: event.entity_kind,
            entity_id: event.entity_id,
            event_kind: event.event_kind,
            summary: event.summary,
            metadata: event.metadata,
            created_at,
        };
        Ok(event)
    }
}

#[async_trait]
impl swage_storage::store::AuditStore for MockStorage {
    async fn create_audit_event(
        &self,
        event: swage_storage::NewAuditEvent,
    ) -> Result<swage_storage::AuditEvent, StorageError> {
        let event = self.prepare_audit_event(event, chrono::Utc::now())?;
        self.db.lock().await.audit_events.push(event.clone());
        Ok(event)
    }

    async fn create_audit_events(
        &self,
        events: Vec<swage_storage::NewAuditEvent>,
    ) -> Result<Vec<swage_storage::AuditEvent>, StorageError> {
        let refused = *self.fail_audit_writes_of_kind.lock().unwrap();
        if self.fail_audit_writes.load(Ordering::SeqCst)
            || events
                .iter()
                .any(|event| Some(event.event_kind.as_str()) == refused)
        {
            return Err(StorageError::QueryFailed(
                "injected audit write failure".into(),
            ));
        }
        let mut recorded = Vec::with_capacity(events.len());
        for event in events {
            recorded.push(self.create_audit_event(event).await?);
        }
        Ok(recorded)
    }

    async fn list_audit_events(&self) -> Result<Vec<swage_storage::AuditEvent>, StorageError> {
        Ok(self.db.lock().await.audit_events.clone())
    }

    async fn list_audit_events_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<swage_storage::AuditEvent>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .audit_events
            .iter()
            .filter(|event| event.session_id == Some(session_id))
            .cloned()
            .collect())
    }

    async fn list_audit_events_filtered(
        &self,
        filter: swage_storage::AuditEventFilter,
    ) -> Result<Vec<swage_storage::AuditEvent>, StorageError> {
        if self.fail_audit_reads.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected audit read failure".into(),
            ));
        }
        let mut events: Vec<_> = self
            .db
            .lock()
            .await
            .audit_events
            .iter()
            .filter(|event| {
                filter
                    .session_id
                    .is_none_or(|id| event.session_id == Some(id))
            })
            .filter(|event| {
                filter.involving_session.is_none_or(|id| {
                    event.session_id == Some(id)
                        || event.metadata["agent_session_id"] == id.to_string()
                        || event.metadata["acted_on_session_id"] == id.to_string()
                        || (matches!(
                            event.entity_kind.as_str(),
                            "conversation"
                                | "session"
                                | "session_effort"
                                | "session_permission_preset"
                        ) && event.entity_id == id.to_string())
                })
            })
            .filter(|event| {
                filter
                    .turn_id
                    .is_none_or(|id| event.metadata["turn_id"] == id.to_string())
            })
            .filter(|event| {
                filter
                    .entity_kind
                    .as_deref()
                    .is_none_or(|kind| event.entity_kind == kind)
            })
            .filter(|event| {
                filter
                    .entity_id
                    .as_deref()
                    .is_none_or(|id| event.entity_id == id)
            })
            .filter(|event| {
                filter
                    .entity_id_prefix
                    .as_deref()
                    .is_none_or(|prefix| event.entity_id.starts_with(prefix))
            })
            .filter(|event| {
                filter
                    .event_kind
                    .as_deref()
                    .is_none_or(|kind| event.event_kind == kind)
                    && (filter.event_kinds.is_empty()
                        || filter.event_kinds.contains(&event.event_kind.as_str()))
            })
            .filter(|event| {
                filter.before.as_ref().is_none_or(|before| {
                    event.created_at < before.created_at
                        || (event.created_at == before.created_at && event.id < before.id)
                })
            })
            .cloned()
            .collect();
        events.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        events.truncate(filter.limit);
        Ok(events)
    }

    async fn record_model_call(
        &self,
        completion: swage_storage::NewAuditEvent,
        call: swage_storage::NewModelCall,
        prompt_cache: Option<swage_storage::PromptCacheObservation>,
        beside: Vec<swage_storage::NewAuditEvent>,
    ) -> Result<(), StorageError> {
        let events = std::iter::once(completion).chain(beside).collect();
        let recorded = self.create_audit_events(events).await?;
        self.db
            .lock()
            .await
            .prompt_cache_observations
            .extend(prompt_cache);
        let completion = &recorded[0];
        self.db
            .lock()
            .await
            .model_calls
            .push(swage_storage::ModelCallRecord {
                id: completion.id.clone(),
                ended_at: completion.created_at,
                session_id: completion.session_id,
                call,
            });
        Ok(())
    }

    async fn list_calls_of_unsettled_turns(
        &self,
    ) -> Result<Vec<swage_storage::NewModelCall>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_model_calls(
        &self,
        filter: swage_storage::ModelCallFilter,
    ) -> Result<swage_storage::ModelCallPage, StorageError> {
        let db = self.db.lock().await;
        let mut calls: Vec<swage_storage::ModelCallRecord> = db
            .model_calls
            .iter()
            .filter(|call| match (&filter.sessions, call.session_id) {
                (Some(sessions), Some(session)) => {
                    sessions.contains(&session)
                        || db
                            .audit_events
                            .iter()
                            .any(|event| match event.event_kind.as_str() {
                                swage_storage::model::MODEL_CALL_CAUSE_EVENT => {
                                    event.entity_id == call.id
                                        && event.session_id.is_some_and(|id| sessions.contains(&id))
                                }
                                crate::work_behind::EVENT_KIND
                                    if event.entity_kind == crate::work_behind::TURN =>
                                {
                                    event.session_id == Some(session)
                                        && call
                                            .call
                                            .turn_id
                                            .is_some_and(|id| id.to_string() == event.entity_id)
                                        && event.metadata["sessions"].as_array().is_some_and(
                                            |parents| {
                                                sessions.iter().any(|id| {
                                                    parents.contains(&serde_json::json!(id))
                                                })
                                            },
                                        )
                                }
                                _ => false,
                            })
                }
                (None, None) => true,
                _ => false,
            })
            .cloned()
            .collect();
        let sum = |of: fn(&swage_storage::NewModelCall) -> Option<u64>| -> Option<u64> {
            calls
                .iter()
                .filter_map(|recorded| of(&recorded.call))
                .reduce(|acc, value| acc + value)
        };
        let totals = swage_storage::ModelCallTotals {
            calls: calls.len() as u64,
            input_tokens: sum(|call| call.input_tokens),
            output_tokens: sum(|call| call.output_tokens),
            cache_read_tokens: sum(|call| call.cache_read_tokens),
            cache_write_tokens: sum(|call| call.cache_write_tokens),
        };
        calls.sort_by(|a, b| b.ended_at.cmp(&a.ended_at).then(b.id.cmp(&a.id)));
        if let Some(before) = &filter.before {
            calls.retain(|call| {
                call.ended_at < before.created_at
                    || (call.ended_at == before.created_at && call.id < before.id)
            });
        }
        calls.truncate(filter.limit);
        Ok(swage_storage::ModelCallPage { calls, totals })
    }

    async fn list_program_turn_calls(
        &self,
        sessions: Vec<Uuid>,
    ) -> Result<Vec<swage_storage::ProgramTurnCalls>, StorageError> {
        let db = self.db.lock().await;
        let text = |event: &swage_storage::AuditEvent, key: &str| {
            event.metadata[key].as_str().map(str::to_owned)
        };
        // Each turn once, under the program and provider its event names.
        let mut ran = std::collections::BTreeMap::new();
        for event in db.audit_events.iter().filter(|event| {
            event.event_kind == swage_storage::INSTALLED_PROGRAM_TURN_EVENT
                && event
                    .session_id
                    .is_some_and(|session| sessions.contains(&session))
        }) {
            ran.entry(event.entity_id.clone())
                .or_insert((text(event, "program"), text(event, "provider_id")));
        }
        let mut listed: Vec<swage_storage::ProgramTurnCalls> = Vec::new();
        let add = |total: &mut Option<u64>, more: Option<u64>| {
            if let Some(more) = more {
                *total = Some(total.unwrap_or(0) + more);
            }
        };
        for (turn_id, (program, provider_id)) in ran {
            let position = listed
                .iter()
                .position(|turns| turns.program == program && turns.provider_id == provider_id)
                .unwrap_or_else(|| {
                    listed.push(swage_storage::ProgramTurnCalls {
                        program,
                        provider_id,
                        ..Default::default()
                    });
                    listed.len() - 1
                });
            let turns = &mut listed[position];
            turns.turns += 1;
            let turn_id = turn_id.parse::<Uuid>().ok();
            // What the program reported of the turn's calls, a call it
            // reported no usage of left out.
            let mut input = None;
            for reported in db
                .prompt_cache_observations
                .iter()
                .filter(|reported| turn_id.is_some() && reported.turn_id == turn_id)
                // A call the gateway made in the turn is a listed call.
                .filter(|reported| {
                    let call_id = reported.call_id.to_string();
                    !db.model_calls.iter().any(|listed| listed.id == call_id)
                })
            {
                let Some(read) = reported.input_tokens else {
                    continue;
                };
                turns.reported_calls += 1;
                add(&mut input, Some(u64::from(read)));
                add(
                    &mut turns.cache_read_tokens,
                    reported.cache_read_tokens.map(u64::from),
                );
                add(
                    &mut turns.cache_write_tokens,
                    reported.cache_write_tokens.map(u64::from),
                );
            }
            add(&mut turns.input_tokens, input);
            // The turn's own count of what its model wrote, where its count
            // of what the model read is that of those calls.
            let count = |count: Option<i64>| count.and_then(|count| u64::try_from(count).ok());
            if let Some(turn) = turn_id.and_then(|id| db.turns.get(&id))
                && input.is_some()
                && count(turn.input_tokens) == input
                && let Some(output) = count(turn.output_tokens)
            {
                add(&mut turns.output_tokens, Some(output));
                turns.output_turns += 1;
            }
        }
        listed.sort_by(|a, b| (&a.program, &a.provider_id).cmp(&(&b.program, &b.provider_id)));
        Ok(listed)
    }

    async fn record_prompt_cache_observation(
        &self,
        observation: swage_storage::PromptCacheObservation,
    ) -> Result<(), StorageError> {
        if self.fail_audit_writes.load(Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected audit write failure".into(),
            ));
        }
        self.db
            .lock()
            .await
            .prompt_cache_observations
            .push(observation);
        Ok(())
    }

    async fn list_prompt_cache_observations(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<swage_storage::PromptCacheObservation>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .prompt_cache_observations
            .iter()
            .filter(|observation| observation.observed_at >= since)
            .cloned()
            .collect())
    }
}

fn enqueue_mock_turn_input(
    db: &mut InMemoryDb,
    input: swage_storage::NewQueuedTurnInput,
    id: Uuid,
) -> swage_storage::QueuedTurnInput {
    let seq = db
        .turn_queue
        .iter()
        .filter(|queued| queued.session_id == input.session_id)
        .map(|queued| queued.seq)
        .max()
        .map_or(0, |seq| seq + 1);
    let queued = swage_storage::QueuedTurnInput {
        requested_model: input.requested_model,
        turn_options: input.turn_options,
        skill_names: input.skill_names,
        delivery_targets: input.delivery_targets,
        attended: input.attended,
        own_turn: input.own_turn,
        client_id: input.client_id,
        id,
        session_id: input.session_id,
        thread_id: input.thread_id,
        seq,
        origin: input.origin,
        content: input.content,
        attachments: input.attachments,
        schedule_run_id: input.schedule_run_id,
        channel_message_ids: input.channel_message_ids,
        created_at: chrono::Utc::now(),
        limits_handed_on: input.limits_handed_on,
    };
    db.turn_queue.push(queued.clone());
    queued
}

#[async_trait]
impl swage_storage::store::TurnQueueStore for MockStorage {
    async fn enqueue_turn_inputs(
        &self,
        inputs: Vec<swage_storage::NewQueuedTurnInput>,
    ) -> Result<Vec<swage_storage::QueuedTurnInput>, StorageError> {
        let mut queued = Vec::new();
        for input in inputs {
            queued.push(self.enqueue_turn_input(input).await?);
        }
        Ok(queued)
    }

    async fn enqueue_turn_input(
        &self,
        input: swage_storage::NewQueuedTurnInput,
    ) -> Result<swage_storage::QueuedTurnInput, StorageError> {
        self.enqueue_reserved_turn_input(Uuid::new_v4(), input)
            .await
    }

    async fn enqueue_reserved_turn_input(
        &self,
        id: Uuid,
        input: swage_storage::NewQueuedTurnInput,
    ) -> Result<swage_storage::QueuedTurnInput, StorageError> {
        let queued = enqueue_mock_turn_input(&mut *self.db.lock().await, input, id);
        if self.pause_after_enqueue.swap(false, Ordering::SeqCst) {
            self.enqueue_committed.notify_one();
            self.enqueue_release.notified().await;
        }
        Ok(queued)
    }

    async fn enqueue_turn_input_once(
        &self,
        id: Uuid,
        input: swage_storage::NewQueuedTurnInput,
        receipt: swage_storage::NewAuditEvent,
    ) -> Result<Vec<swage_storage::QueuedTurnInput>, StorageError> {
        let mut db = self.db.lock().await;
        if db.audit_events.iter().any(|event| event.id == receipt.id) {
            return Ok(Vec::new());
        }
        db.audit_events.push(swage_storage::AuditEvent {
            id: receipt.id,
            session_id: receipt.session_id,
            entity_kind: receipt.entity_kind,
            entity_id: receipt.entity_id,
            event_kind: receipt.event_kind,
            summary: receipt.summary,
            metadata: receipt.metadata,
            created_at: chrono::Utc::now(),
        });
        Ok(vec![enqueue_mock_turn_input(&mut db, input, id)])
    }

    async fn enqueue_helper_result(
        &self,
        result_id: Uuid,
        refused: Option<String>,
        input: swage_storage::NewQueuedTurnInput,
    ) -> Result<Vec<swage_storage::QueuedTurnInput>, StorageError> {
        if !swage_storage::store::AgentMessageStore::update_agent_message_status(
            self,
            result_id,
            match refused {
                Some(_) => swage_core::MessageStatus::Failed,
                None => swage_core::MessageStatus::Delivered,
            },
            refused.as_deref(),
        )
        .await?
        {
            return Ok(Vec::new());
        }
        Ok(vec![
            self.enqueue_reserved_turn_input(result_id, input).await?,
        ])
    }

    async fn append_helper_result(
        &self,
        result_id: Uuid,
        refused: Option<String>,
        message: AppendMessage,
    ) -> Result<Option<Message>, StorageError> {
        let waiting = self
            .db
            .lock()
            .await
            .agent_messages
            .get(&result_id)
            .is_some_and(|result| result.status == swage_core::MessageStatus::Pending);
        if !waiting {
            return Ok(None);
        }
        let row = swage_storage::MessageStore::append_message(self, message).await?;
        swage_storage::store::AgentMessageStore::update_agent_message_status(
            self,
            result_id,
            match refused {
                Some(_) => swage_core::MessageStatus::Failed,
                None => swage_core::MessageStatus::Delivered,
            },
            refused.as_deref(),
        )
        .await?;
        Ok(Some(row))
    }

    async fn enqueue_delegation_continuation(
        &self,
        parent_turn_id: Uuid,
        reason: &str,
        input: swage_storage::NewQueuedTurnInput,
    ) -> Result<swage_storage::QueuedTurnInput, StorageError> {
        use swage_storage::ChannelInboundMessageState::{Pending, Presented};
        let thread_id = input.thread_id;
        let mut db = self.db.lock().await;
        let parent_valid = db.turns.get(&parent_turn_id).is_some_and(|parent| {
            (parent.waits_for_helper() || parent.resume_delegation)
                && parent.parent_turn_id.is_none()
                && parent.thread_id == input.thread_id
        }) && db
            .threads
            .get(&input.thread_id)
            .is_some_and(|thread| thread.session_id == input.session_id);
        let mut seen = std::collections::HashSet::new();
        if !parent_valid
            || input.channel_message_ids.iter().any(|id| {
                !seen.insert(*id)
                    || !db.channel_messages.iter().any(|row| {
                        row.id == *id
                            && row.state == Presented
                            && row.turn_id == Some(parent_turn_id)
                    })
                    || db
                        .turn_queue
                        .iter()
                        .any(|queued| queued.channel_message_ids.contains(id))
            })
        {
            return Err(StorageError::QueryFailed(
                "continuation could not claim parent or inbox rows".into(),
            ));
        }
        for row in &mut db.channel_messages {
            if seen.contains(&row.id) {
                row.state = Pending;
                row.turn_id = None;
                row.presented_at = None;
            }
        }
        let parent = db.turns.get_mut(&parent_turn_id).unwrap();
        parent.state = TurnState::Interrupted;
        parent
            .failure_message
            .get_or_insert_with(|| reason.to_owned());
        parent.resume_delegation = false;
        parent.completed_at = Some(chrono::Utc::now());
        let queued = enqueue_mock_turn_input(&mut db, input, Uuid::new_v4());
        drop(db);
        self.settle_started_tool_calls(
            parent_turn_id,
            swage_storage::store::INTERRUPTED_TOOL_RESULT,
            swage_storage::store::INTERRUPTED_TOOL_STATUS,
        )
        .await?;
        if ThreadStore::get(self, thread_id)
            .await?
            .is_some_and(|thread| thread.state == ThreadState::Processing)
        {
            self.update_state(thread_id, ThreadState::Idle).await?;
        }
        Ok(queued)
    }

    async fn queued_api_request(
        &self,
        turn_id: Uuid,
    ) -> Result<Option<swage_storage::QueuedApiRequest>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .turn_queue
            .iter()
            .any(|input| input.reserved_turn_id() == Some(turn_id))
            .then_some(swage_storage::QueuedApiRequest::Waiting))
    }

    async fn list_queued_turn_inputs(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<swage_storage::QueuedTurnInput>, StorageError> {
        Ok(self.db.lock().await.session_queue(session_id))
    }

    async fn work_stopped(
        &self,
        options: &swage_storage::QueuedTurnOptions,
    ) -> Result<bool, StorageError> {
        let db = self.db.lock().await;
        let asked = |kind: &str, id: Uuid, stops: &[&str]| {
            db.audit_events.iter().any(|event| {
                let earlier = db
                    .turns
                    .get(&id)
                    .is_some_and(|turn| event.created_at < turn.created_at);
                !earlier
                    && event.entity_kind == kind
                    && event.entity_id == id.to_string()
                    && stops.contains(&event.event_kind.as_str())
            })
        };
        let conversation_stopped = |id: &Uuid| {
            let Some(turn) = db.turns.get(id) else {
                return false;
            };
            let conversation = db
                .threads
                .get(&turn.thread_id)
                .map(|thread| thread.session_id);
            conversation.is_some_and(|session| db.stopped_since(session, turn.created_at))
        };
        let turns = options.resume_turns.iter().any(|id| {
            asked("turn", *id, &[swage_storage::TURN_STOP_REQUESTED])
                || (options.delivered && conversation_stopped(id))
                || db
                    .turns
                    .get(id)
                    .is_none_or(|turn| turn.state == swage_storage::TurnState::Cancelled)
        });
        // This store keeps no workflow runs, only what is asked of them.
        let runs = options.resume_runs.iter().any(|id| {
            asked(
                "workflow_run",
                *id,
                &["cancellation_requested", "drain_stop_requested"],
            )
        });
        Ok(turns || runs)
    }

    async fn record_conversation_stopped(
        &self,
        session_id: Uuid,
        reason: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError> {
        let stop = swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session_id),
            entity_kind: "session".into(),
            entity_id: session_id.to_string(),
            event_kind: swage_storage::TURN_STOP_REQUESTED.into(),
            summary: reason.to_owned(),
            metadata: serde_json::json!({}),
        };
        let stop = self.prepare_audit_event(stop, at)?;
        self.db.lock().await.audit_events.push(stop);
        Ok(())
    }

    async fn end_stopped_turn(&self, thread_id: Uuid, turn_id: Uuid) -> Result<bool, StorageError> {
        let stopped = {
            let db = self.db.lock().await;
            let mut seen = std::collections::HashSet::new();
            let mut cursor = Some(turn_id);
            let mut hit = false;
            while let Some(id) = cursor {
                if !seen.insert(id) {
                    break;
                }
                let Some(turn) = db.turns.get(&id) else {
                    break;
                };
                if db.stop_events_reaching_turn(turn).next().is_some() {
                    hit = true;
                    break;
                }
                cursor = turn.parent_turn_id;
            }
            hit
        };
        if stopped {
            let ending = swage_storage::model::TurnEnding::Cancelled;
            self.end_turn(thread_id, turn_id, None, Vec::new(), ending)
                .await?;
        }
        Ok(stopped)
    }

    async fn take_stopped_continuations(
        &self,
    ) -> Result<Vec<swage_storage::model::StoppedContinuation>, StorageError> {
        let waiting = self.db.lock().await.turn_queue.clone();
        let mut taken = Vec::new();
        for item in waiting {
            if let Some(options) = &item.turn_options
                && self.work_stopped(options).await?
            {
                self.db
                    .lock()
                    .await
                    .turn_queue
                    .retain(|queued| queued.id != item.id);
                let kept = if options.delivered {
                    let row = swage_storage::fixtures::append_message(
                        item.thread_id,
                        Role::User,
                        item.content.clone(),
                    );
                    let row = AppendMessage {
                        origin: item.origin,
                        delivered: true,
                        ..row
                    };
                    Some(swage_storage::MessageStore::append_message(self, row).await?)
                } else {
                    None
                };
                taken.push(swage_storage::model::StoppedContinuation {
                    session_id: item.session_id,
                    queued_id: item.id,
                    kept,
                });
            }
        }
        Ok(taken)
    }

    async fn turn_input_accounts(
        &self,
        batch_turn_id: Uuid,
    ) -> Result<Vec<swage_storage::turn_input_account::TurnInputAccount>, StorageError> {
        let db = self.db.lock().await;
        if db
            .turns
            .get(&batch_turn_id)
            .is_some_and(|turn| turn.state.is_terminal())
            && self
                .fail_settled_accounts_once
                .swap(false, Ordering::SeqCst)
        {
            return Err(StorageError::QueryFailed(
                "could not read settled inputs".into(),
            ));
        }
        Ok(db
            .turn_input_accounts
            .iter()
            .filter(|(batch, _)| *batch == batch_turn_id)
            .map(|(_, account)| account.clone())
            .collect())
    }
    async fn drain_queued_turn_inputs(
        &self,
        session_id: Uuid,
        agent_id: &str,
    ) -> Result<Option<swage_storage::DrainedTurnQueue>, StorageError> {
        if self.fail_next_queue_take.swap(false, Ordering::SeqCst) {
            return Err(StorageError::QueryFailed(
                "injected queue take failure".into(),
            ));
        }
        let mut queued = self.list_queued_turn_inputs(session_id).await?;
        if queued.is_empty() {
            return Ok(None);
        }
        {
            let db = self.db.lock().await;
            if !queued
                .iter()
                .any(|item| !db.queue_stopped_since(item.session_id, item.created_at))
            {
                return Ok(None);
            }
        }
        let first = &queued[0];
        let thread_id = first.thread_id;
        let turn_id = first.reserved_turn_id().unwrap_or_else(Uuid::new_v4);
        let group_len = swage_storage::QueuedTurnInput::group_len(&queued);
        queued.truncate(group_len);
        let user_input = queued
            .iter()
            .map(|item| item.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let attribution = swage_storage::model::TurnAttribution::from_queue(&queued);
        let turn = self
            .insert_turn(
                turn_id,
                swage_storage::NewTurn {
                    thread_id,
                    agent_id: agent_id.to_string(),
                    state: swage_storage::TurnState::Pending,
                    user_input: Some(user_input),
                    parent_turn_id: None,
                },
                attribution.clone(),
            )
            .await?;
        let mut messages = Vec::new();
        for item in &queued {
            messages.push(
                self.append_message_with_history(
                    swage_storage::model::AppendMessage {
                        client_id: item.client_id,
                        turn_id: Some(turn.id),
                        origin: item.origin,
                        attachments: item.attachments.clone(),
                        agent_id: agent_id.to_string(),
                        ..swage_storage::fixtures::append_message(
                            thread_id,
                            Role::User,
                            item.content.clone(),
                        )
                    },
                    swage_storage::MessageHistory::TranscriptOnly,
                )
                .await?,
            );
        }
        // The inbox rows the inputs name are presented by this turn, as the
        // real drain presents them, and their chats are the turn's
        // destinations.
        let mut channel_origins: Vec<swage_storage::PendingChannelOrigin> = Vec::new();
        {
            let mut db = self.db.lock().await;
            for item in &queued {
                for message_id in &item.channel_message_ids {
                    if let Some(row) = db
                        .channel_messages
                        .iter_mut()
                        .find(|row| row.id == *message_id)
                    {
                        let origin = swage_storage::PendingChannelOrigin {
                            integration: row.integration.clone(),
                            account: row.account.clone(),
                            conversation: row.conversation.clone(),
                        };
                        if !channel_origins.contains(&origin) {
                            channel_origins.push(origin);
                        }
                        if row.state == swage_storage::ChannelInboundMessageState::Pending {
                            row.state = swage_storage::ChannelInboundMessageState::Presented;
                            row.turn_id = Some(turn.id);
                            row.presented_at = Some(chrono::Utc::now());
                        }
                    }
                }
            }
            db.turn_queue
                .retain(|item| !queued.iter().any(|drained| drained.id == item.id));
            for (item, message) in queued.iter().zip(&messages) {
                db.turn_input_accounts.push((
                    turn.id,
                    swage_storage::turn_input_account::TurnInputAccount {
                        message_id: message.id,
                        source: item.into(),
                        turn_id: turn.id,
                        outcome: swage_storage::turn_input_account::InputOutcome::AwaitingAdmission,
                    },
                ));
            }
        }
        Ok(Some(swage_storage::DrainedTurnQueue {
            delivery_targets: attribution.delivery_targets,
            attended: attribution.attended,
            turn,
            messages,
            inputs: queued,
            schedule_run_ids: Vec::new(),
            channel_origins,
        }))
    }

    async fn sessions_with_queue_to_run(&self) -> Result<Vec<Uuid>, StorageError> {
        let db = self.db.lock().await;
        let mut sessions: Vec<Uuid> = db
            .turn_queue
            .iter()
            .filter(|queued| !db.queue_stopped_since(queued.session_id, queued.created_at))
            .map(|queued| queued.session_id)
            .collect();
        sessions.sort();
        sessions.dedup();
        Ok(sessions)
    }
}

#[async_trait]
impl swage_storage::store::AgentDefinitionStore for MockStorage {
    async fn upsert_agent_definition(
        &self,
        _: swage_storage::NewAgentDefinition,
    ) -> Result<swage_storage::AgentDefinition, StorageError> {
        unimplemented!("turn tests do not author agent definitions")
    }

    async fn resolve_agent_definition(
        &self,
        _: &str,
        _: uuid::Uuid,
    ) -> Result<Option<swage_storage::AgentDefinition>, StorageError> {
        // Sessions without definitions are the ordinary mock case.
        Ok(None)
    }

    async fn list_agent_definitions(
        &self,
        _: Option<uuid::Uuid>,
    ) -> Result<Vec<swage_storage::AgentDefinition>, StorageError> {
        Ok(vec![])
    }

    async fn delete_agent_definition(
        &self,
        _: &str,
        _: Option<uuid::Uuid>,
    ) -> Result<bool, StorageError> {
        unimplemented!("turn tests do not author agent definitions")
    }
}

#[async_trait]
impl swage_storage::TaskDefinitionStore for MockStorage {
    async fn upsert_task_definition(
        &self,
        _: swage_storage::NewTaskDefinition,
    ) -> Result<swage_storage::TaskDefinition, StorageError> {
        unimplemented!("turn tests use SQLite for task definitions")
    }
    async fn get_task_definition(
        &self,
        _: &str,
    ) -> Result<Option<swage_storage::TaskDefinition>, StorageError> {
        Ok(None)
    }
    async fn list_task_definitions(
        &self,
    ) -> Result<Vec<swage_storage::TaskDefinition>, StorageError> {
        Ok(vec![])
    }
    async fn delete_task_definition(&self, _: &str) -> Result<bool, StorageError> {
        unimplemented!("turn tests use SQLite for task definitions")
    }
}

#[async_trait]
impl swage_storage::store::ObservationStore for MockStorage {
    async fn record_observation(
        &self,
        _: swage_storage::NewSourceObservation,
    ) -> Result<swage_storage::SourceObservation, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }

    async fn get_observation(
        &self,
        _: uuid::Uuid,
    ) -> Result<Option<swage_storage::SourceObservation>, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }

    async fn list_observations_by_topic(
        &self,
        _: uuid::Uuid,
    ) -> Result<Vec<swage_storage::SourceObservation>, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }

    async fn list_source_captures_by_scopes(
        &self,
        _: uuid::Uuid,
        _: Vec<String>,
    ) -> Result<Vec<swage_storage::SourceCapture>, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }

    async fn add_extraction(
        &self,
        _: uuid::Uuid,
        _: String,
        _: String,
    ) -> Result<swage_storage::ExtractionDerivation, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }

    async fn get_extraction(
        &self,
        _: uuid::Uuid,
        _: u32,
    ) -> Result<Option<swage_storage::ExtractionDerivation>, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }

    async fn latest_extraction(
        &self,
        _: uuid::Uuid,
    ) -> Result<Option<swage_storage::ExtractionDerivation>, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }

    async fn search_extractions(
        &self,
        _: uuid::Uuid,
        _: &str,
        _: usize,
    ) -> Result<Vec<swage_storage::KnowledgeSearchHit>, StorageError> {
        unimplemented!("turn tests do not exercise the knowledge base")
    }
}

#[async_trait]
impl swage_storage::store::CurationAssertionStore for MockStorage {
    async fn add_curation_assertion(
        &self,
        _: swage_storage::NewCurationAssertion,
    ) -> Result<swage_storage::CurationAssertion, StorageError> {
        unimplemented!("turn tests do not exercise knowledge curation")
    }

    async fn effective_curation_by_topic(
        &self,
        _: uuid::Uuid,
    ) -> Result<Vec<swage_storage::CurationAssertion>, StorageError> {
        unimplemented!("turn tests do not exercise knowledge curation")
    }
}

#[async_trait]
impl swage_storage::store::CitationStore for MockStorage {
    async fn add_citation(
        &self,
        _: swage_storage::NewKnowledgeCitation,
    ) -> Result<swage_storage::KnowledgeCitation, StorageError> {
        unimplemented!("turn tests do not exercise knowledge citations")
    }

    async fn get_citation(
        &self,
        _: uuid::Uuid,
    ) -> Result<Option<swage_storage::KnowledgeCitation>, StorageError> {
        unimplemented!("turn tests do not exercise knowledge citations")
    }
}

#[async_trait]
impl swage_storage::store::OrientationCardStore for MockStorage {
    async fn create_orientation_card(
        &self,
        _: swage_storage::NewOrientationCard,
        _: Option<uuid::Uuid>,
    ) -> Result<swage_storage::OrientationCard, StorageError> {
        unimplemented!("turn tests do not exercise orientation cards")
    }
    async fn find_orientation_cards(
        &self,
        _: uuid::Uuid,
        _: Option<&str>,
        _: usize,
    ) -> Result<Vec<swage_storage::OrientationCard>, StorageError> {
        unimplemented!("turn tests do not exercise orientation cards")
    }
    async fn supersede_orientation_card(
        &self,
        _: uuid::Uuid,
        _: uuid::Uuid,
        _: uuid::Uuid,
        _: String,
        _: Option<uuid::Uuid>,
    ) -> Result<swage_storage::OrientationCardLifecycle, StorageError> {
        unimplemented!("turn tests do not exercise orientation cards")
    }
    async fn retire_orientation_card(
        &self,
        _: uuid::Uuid,
        _: uuid::Uuid,
        _: String,
        _: Option<uuid::Uuid>,
    ) -> Result<swage_storage::OrientationCardLifecycle, StorageError> {
        unimplemented!("turn tests do not exercise orientation cards")
    }
}

fn mock_secret_record(
    secret: swage_storage::NewSecretRecord,
) -> (swage_storage::SecretRecord, Option<String>) {
    let record = swage_storage::SecretRecord {
        id: secret.id,
        name: secret.name,
        material_kind: secret.material_kind,
        owner_kind: secret.owner_kind,
        backend_kind: secret.backend_kind.clone(),
        scope_kind: secret.scope_kind,
        scope_id: secret.scope_id,
        reference: format!("secret://{}/{}", secret.backend_kind, secret.id),
        external_reference: secret.external_reference,
        metadata: secret.metadata,
        status: "active".into(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        revoked_at: None,
        times_marked: u32::from(secret.details.waits_for_yes),
        details: secret.details,
        ended_at: None,
        last_used_at: None,
    };
    (record, secret.value)
}

impl InMemoryDb {
    fn answer_login(
        &mut self,
        id: Uuid,
        login: Option<&swage_storage::SecretRecord>,
        grant: Option<NewAuditEvent>,
    ) -> Option<swage_storage::LoginRequest> {
        let request = self.login_requests.iter_mut().find(|request| {
            request.id == id && request.state == swage_storage::LoginRequestState::Waiting
        })?;
        let name = if let Some(login) = login {
            let current = self.secrets.get_mut(&login.id)?;
            if current.updated_at != login.updated_at || current.status != "active" {
                return None;
            }
            if let Some(agents) = &mut current.details.agents
                && !agents.contains(&request.agent_id)
            {
                grant?;
                agents.push(request.agent_id.clone());
                current.updated_at = chrono::Utc::now();
            }
            request.state = swage_storage::LoginRequestState::Stored;
            request.secret_id = Some(login.id);
            login.name.clone()
        } else {
            request.state = swage_storage::LoginRequestState::Declined;
            request.name.clone()
        };
        request.settled_at = Some(chrono::Utc::now());
        self.pending_login_answers.insert(id, name);
        Some(request.clone())
    }
}

#[async_trait]
impl swage_storage::store::SecretStore for MockStorage {
    async fn record_password_store_notice(
        &self,
        login: Uuid,
        notice: SecretProblem,
    ) -> Result<(), StorageError> {
        self.db
            .lock()
            .await
            .password_store_notices
            .insert(notice.secret_id, (login, notice));
        Ok(())
    }

    async fn password_store_notices(&self) -> Result<Vec<(Uuid, SecretProblem)>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .password_store_notices
            .values()
            .filter(|(login, notice)| {
                db.secrets.get(login).is_none_or(|record| {
                    record.metadata["kept_with"]["notice_id"] != serde_json::json!(notice.secret_id)
                })
            })
            .cloned()
            .collect())
    }

    async fn clear_password_store_notice(&self, id: Uuid) -> Result<(), StorageError> {
        self.db.lock().await.password_store_notices.remove(&id);
        Ok(())
    }

    fn registered_secret_values(&self) -> swage_core::RegisteredSecretValues {
        self.secret_values.clone()
    }

    async fn stored_keys_among(
        &self,
        _: Vec<String>,
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        Ok(std::collections::HashSet::new())
    }

    async fn create_secret_answering(
        &self,
        secret: swage_storage::NewSecretRecord,
        request: LoginAnswer,
    ) -> Result<Option<swage_storage::SecretRecord>, StorageError> {
        let mut db = self.db.lock().await;
        if request == LoginAnswer::Separate
            && db
                .login_requests
                .iter()
                .any(|waiting| secret.would_answer(waiting))
        {
            return Ok(None);
        }
        let (record, value) = mock_secret_record(secret);
        db.secrets.insert(record.id, record.clone());
        if let LoginAnswer::Requested(id) = request
            && db.answer_login(id, Some(&record), None).is_none()
        {
            db.secrets.remove(&record.id);
            return Ok(None);
        }
        if let Some(value) = value {
            db.managed_secret_values.insert(record.id, value);
        }
        Ok(Some(record))
    }

    async fn list_secrets(&self) -> Result<Vec<swage_storage::SecretRecord>, StorageError> {
        if self.fail_secret_reads.load(Ordering::SeqCst) {
            return Err(StorageError::ConnectionFailed(
                "injected secret storage failure".into(),
            ));
        }
        Ok(self.db.lock().await.secrets.values().cloned().collect())
    }

    async fn get_secret(
        &self,
        id: Uuid,
    ) -> Result<Option<swage_storage::SecretRecord>, StorageError> {
        Ok(self.db.lock().await.secrets.get(&id).cloned())
    }

    async fn rotate_secret(
        &self,
        id: Uuid,
        rotation: swage_storage::model::SecretRotation,
        maker: swage_storage::model::SecretChangeMaker<'_>,
    ) -> Result<swage_storage::SecretRecord, StorageError> {
        let mut db = self.db.lock().await;
        let persons_value =
            (rotation.value.is_some() || rotation.value_replaced_elsewhere) && !maker.by_agent;
        if let Some(value) = rotation.value {
            db.managed_secret_values.insert(id, value);
        }
        let record = db
            .secrets
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "secret".into(),
                id: id.to_string(),
            })?;
        record.external_reference = rotation.external_reference;
        record.metadata = rotation.metadata;
        if persons_value && record.owner_kind == swage_storage::model::AGENT_OWNER {
            record.owner_kind = swage_storage::model::PERSON_OWNER.into();
        }
        record.updated_at = chrono::Utc::now();
        Ok(record.clone())
    }

    async fn revoke_secret(&self, id: Uuid) -> Result<swage_storage::SecretRecord, StorageError> {
        let mut db = self.db.lock().await;
        let record = db
            .secrets
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "secret".into(),
                id: id.to_string(),
            })?;
        record.status = "revoked".into();
        record.updated_at = chrono::Utc::now();
        record.revoked_at = Some(chrono::Utc::now());
        Ok(record.clone())
    }

    async fn restore_secret(&self, id: Uuid) -> Result<swage_storage::SecretRecord, StorageError> {
        let mut db = self.db.lock().await;
        let record = db
            .secrets
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "secret".into(),
                id: id.to_string(),
            })?;
        record.status = "active".into();
        record.updated_at = chrono::Utc::now();
        record.revoked_at = None;
        Ok(record.clone())
    }

    async fn set_secret_details_if_current(
        &self,
        id: Uuid,
        name: String,
        details: swage_storage::LoginDetails,
        _: swage_storage::model::SecretChangeMaker<'_>,
        version: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<swage_storage::SecretRecord, StorageError> {
        let mut db = self.db.lock().await;
        let record = db
            .secrets
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "secret".into(),
                id: id.to_string(),
            })?;
        if version.is_some_and(|version| version != record.updated_at) {
            return Err(StorageError::ConstraintViolation(
                "This login changed while you were editing it.".into(),
            ));
        }
        record.name = name;
        record.times_marked += u32::from(details.waits_for_yes && !record.details.waits_for_yes);
        record.details = details;
        record.updated_at = chrono::Utc::now();
        Ok(record.clone())
    }

    async fn remove_secret(
        &self,
        id: Uuid,
        _maker: swage_storage::model::SecretChangeMaker<'_>,
        event: swage_storage::NewAuditEvent,
    ) -> Result<(), StorageError> {
        if !self.db.lock().await.secrets.contains_key(&id) {
            return Err(StorageError::NotFound {
                entity: "secret".into(),
                id: id.to_string(),
            });
        }
        swage_storage::store::AuditStore::create_audit_event(self, event).await?;
        let mut db = self.db.lock().await;
        db.managed_secret_values.remove(&id);
        db.secrets.remove(&id);
        Ok(())
    }

    async fn ended_secrets(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<swage_storage::SecretRecord>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .secrets
            .values()
            .filter(|secret| {
                secret
                    .details
                    .kept_until
                    .as_ref()
                    .is_some_and(|end| db.is_over(end, now))
            })
            .cloned()
            .collect())
    }

    async fn is_over(
        &self,
        end: swage_storage::KeptUntil,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        Ok(self.db.lock().await.is_over(&end, now))
    }

    async fn record_secret_use(
        &self,
        id: Uuid,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError> {
        if let Some(record) = self.db.lock().await.secrets.get_mut(&id) {
            record.last_used_at = record.last_used_at.max(Some(at));
        }
        Ok(())
    }

    async fn create_login_request(
        &self,
        request: swage_storage::NewLoginRequest,
        replaces: Option<Uuid>,
    ) -> Result<(swage_storage::LoginRequest, bool), StorageError> {
        let mut db = self.db.lock().await;
        if let Some(previous) = replaces {
            db.login_requests.retain(|old| {
                old.id != previous || old.state != swage_storage::LoginRequestState::Waiting
            });
            db.login_request_schedules.remove(&previous);
            db.login_request_schedule_routing.remove(&previous);
        }
        let mut request = request;
        let put_right = db.login_requests.iter().position(|waiting| {
            waiting.state == swage_storage::LoginRequestState::Waiting
                && waiting.session_id == request.session_id
                && waiting.agent_id == request.agent_id
                && waiting.asks_for(&request.name)
                && request.puts_right(waiting)
        });
        if let Some(at) = put_right {
            let earlier = db.login_requests.remove(at);
            db.login_request_schedules.remove(&earlier.id);
            db.login_request_schedule_routing.remove(&earlier.id);
            request.username = request.username.or(earlier.username);
        }
        let schedule_ids = request.schedule_ids;
        let schedule_routing = request.schedule_routing;
        let request = swage_storage::LoginRequest {
            id: Uuid::new_v4(),
            session_id: request.session_id,
            turn_id: request.turn_id,
            agent_id: request.agent_id,
            name: request.name,
            purpose: request.purpose,
            material_kind: request.material_kind,
            username: request.username,
            site: request.site,
            state: swage_storage::LoginRequestState::Waiting,
            secret_id: None,
            created_at: chrono::Utc::now(),
            settled_at: None,
        };
        if let Some(waiting) = db.login_requests.iter_mut().find(|waiting| {
            waiting.state == swage_storage::LoginRequestState::Waiting
                && waiting.session_id == request.session_id
                && waiting.agent_id == request.agent_id
                && waiting.asks_for(&request.name)
        }) {
            waiting.turn_id = request.turn_id;
            let waiting = waiting.clone();
            db.login_request_schedules.insert(waiting.id, schedule_ids);
            db.login_request_schedule_routing
                .insert(waiting.id, schedule_routing);
            return Ok((waiting, false));
        }
        db.login_request_schedules.insert(request.id, schedule_ids);
        db.login_request_schedule_routing
            .insert(request.id, schedule_routing);
        db.login_requests.push(request.clone());
        Ok((request, true))
    }

    async fn get_login_request(
        &self,
        id: Uuid,
    ) -> Result<Option<swage_storage::LoginRequest>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .login_requests
            .iter()
            .find(|request| request.id == id)
            .cloned())
    }

    async fn login_request_schedules(&self, id: Uuid) -> Result<Vec<Uuid>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .login_request_schedules
            .get(&id)
            .cloned()
            .unwrap_or_default())
    }

    async fn login_request_schedule_routing(
        &self,
        id: Uuid,
    ) -> Result<Option<Vec<swage_storage::ResumedScheduleRouting>>, StorageError> {
        Ok(self
            .db
            .lock()
            .await
            .login_request_schedule_routing
            .get(&id)
            .cloned())
    }

    async fn waiting_login_requests(
        &self,
        session_id: Option<Uuid>,
    ) -> Result<Vec<swage_storage::LoginRequest>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .login_requests
            .iter()
            .filter(|request| {
                session_id.is_none_or(|session| request.session_id == session)
                    && request.state == swage_storage::LoginRequestState::Waiting
            })
            .cloned()
            .collect())
    }

    async fn settle_login_request(
        &self,
        id: Uuid,
        login: Option<&swage_storage::SecretRecord>,
        grant: Option<NewAuditEvent>,
    ) -> Result<Option<swage_storage::LoginRequest>, StorageError> {
        Ok(self.db.lock().await.answer_login(id, login, grant))
    }

    async fn pending_login_answers(
        &self,
    ) -> Result<Vec<(swage_storage::LoginRequest, String)>, StorageError> {
        let db = self.db.lock().await;
        Ok(db
            .login_requests
            .iter()
            .filter_map(|request| {
                let name = db.pending_login_answers.get(&request.id)?;
                Some((request.clone(), name.clone()))
            })
            .collect())
    }

    async fn finish_login_answer(&self, id: Uuid) -> Result<(), StorageError> {
        self.db.lock().await.pending_login_answers.remove(&id);
        Ok(())
    }

    async fn get_managed_secret_value(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        if self.fail_secret_reads.load(Ordering::SeqCst) {
            return Err(StorageError::ConnectionFailed(
                "injected managed-secret storage failure".into(),
            ));
        }
        Ok(self.db.lock().await.managed_secret_values.get(&id).cloned())
    }
}

#[async_trait]
impl swage_storage::store::AgentMessageStore for MockStorage {
    async fn create_agent_message(
        &self,
        msg: NewAgentMessage,
    ) -> Result<AgentMessage, StorageError> {
        msg.validate()?;

        if self.require_result_working_directory.load(Ordering::SeqCst)
            && msg.kind == swage_core::MessageKind::Result
            && msg.payload.get("working_directory").is_none()
        {
            self.result_created_without_working_directory
                .store(true, Ordering::SeqCst);
        }

        let now = chrono::Utc::now();
        let expires_at_ms = Some(msg.expires_at_ms(now)?);
        let record = AgentMessage {
            topic_id: msg.topic_id,
            expires_at_ms,
            id: Uuid::new_v4(),
            sender_agent_id: msg.sender_agent_id,
            recipient_agent_id: msg.recipient_agent_id,
            kind: msg.kind,
            correlation_id: msg.correlation_id,
            payload: msg.payload,
            status: swage_core::MessageStatus::Pending,
            failure_reason: None,
            created_at: now,
            delivered_at: None,
        };
        self.db
            .lock()
            .await
            .agent_messages
            .insert(record.id, record.clone());
        Ok(record)
    }
    async fn get_agent_message(&self, id: Uuid) -> Result<Option<AgentMessage>, StorageError> {
        Ok(self.db.lock().await.agent_messages.get(&id).cloned())
    }
    async fn list_pending_for_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<AgentMessage>, StorageError> {
        let mut messages: Vec<_> = self
            .db
            .lock()
            .await
            .agent_messages
            .values()
            .filter(|message| {
                message.recipient_agent_id == agent_id
                    && message.status == swage_core::MessageStatus::Pending
            })
            .cloned()
            .collect();
        messages.sort_by_key(|message| message.created_at);
        Ok(messages)
    }
    async fn update_agent_message_status(
        &self,
        id: Uuid,
        status: swage_core::MessageStatus,
        failure_reason: Option<&str>,
    ) -> Result<bool, StorageError> {
        let mut db = self.db.lock().await;
        let Some(message) = db.agent_messages.get_mut(&id) else {
            return Ok(false);
        };
        if message.status != swage_core::MessageStatus::Pending {
            return Ok(false);
        }

        message.status = status.clone();
        message.failure_reason = failure_reason.map(str::to_string);
        message.delivered_at = if status == swage_core::MessageStatus::Delivered {
            Some(chrono::Utc::now())
        } else {
            None
        };
        Ok(true)
    }
    async fn update_agent_message_payload(
        &self,
        id: Uuid,
        payload: serde_json::Value,
    ) -> Result<(), StorageError> {
        let mut db = self.db.lock().await;
        let message = db
            .agent_messages
            .get_mut(&id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "agent_message".into(),
                id: id.to_string(),
            })?;
        message.payload = payload;
        Ok(())
    }
    async fn find_delegate_for_thread(
        &self,
        thread_id: Uuid,
        started_by: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<AgentMessage>, StorageError> {
        let thread = thread_id.to_string();
        let mut delegates: Vec<_> = self
            .db
            .lock()
            .await
            .agent_messages
            .values()
            .filter(|message| {
                message.kind == swage_core::MessageKind::Delegate
                    && message.payload.get("_thread_id").and_then(|v| v.as_str()) == Some(&thread)
                    && message.created_at <= started_by
            })
            .cloned()
            .collect();
        delegates.sort_by_key(|message| message.created_at);
        Ok(delegates.pop())
    }

    async fn list_by_correlation(
        &self,
        correlation_id: Uuid,
    ) -> Result<Vec<AgentMessage>, StorageError> {
        let mut messages: Vec<_> = self
            .db
            .lock()
            .await
            .agent_messages
            .values()
            .filter(|message| message.correlation_id == Some(correlation_id))
            .cloned()
            .collect();
        messages.sort_by_key(|message| message.created_at);
        Ok(messages)
    }
    async fn expire_due_messages(&self) -> Result<u64, StorageError> {
        let now = chrono::Utc::now();
        let mut db = self.db.lock().await;
        let mut expired = 0;
        for message in db.agent_messages.values_mut() {
            if message.status != swage_core::MessageStatus::Pending || is_addressed_result(message)
            {
                continue;
            }
            if message
                .expires_at_ms
                .is_some_and(|deadline| deadline <= now.timestamp_millis())
            {
                message.status = swage_core::MessageStatus::Failed;
                message.failure_reason = Some("delivery timeout".into());
                message.delivered_at = None;
                expired += 1;
            }
        }
        Ok(expired)
    }

    async fn list_waiting_helper_results(&self) -> Result<Vec<AgentMessage>, StorageError> {
        let db = self.db.lock().await;
        let mut waiting: Vec<_> = db
            .agent_messages
            .values()
            .filter(|message| {
                message.status == swage_core::MessageStatus::Pending && is_addressed_result(message)
            })
            .cloned()
            .collect();
        waiting.sort_by_key(|message| message.created_at);
        Ok(waiting)
    }

    async fn last_helper_result(
        &self,
        parent_thread_id: Uuid,
        helper: &str,
    ) -> Result<Option<AgentMessage>, StorageError> {
        let id = Uuid::parse_str(helper).ok();
        let db = self.db.lock().await;
        Ok(db
            .agent_messages
            .values()
            .filter(|message| {
                message.kind == swage_core::MessageKind::Result
                    && message.payload["parent_thread_id"] == parent_thread_id.to_string()
                    && (message.payload["child_name"] == helper
                        || id.is_some_and(|id| {
                            message.correlation_id == Some(id)
                                || message.payload["child_session_id"] == id.to_string()
                        }))
            })
            .max_by_key(|message| message.created_at)
            .cloned())
    }

    async fn give_results_in_answer(
        &self,
        _: Uuid,
        _: Vec<swage_storage::model::ResultInAnswer>,
    ) -> Result<swage_storage::model::HelperDeliveries, StorageError> {
        unimplemented!()
    }

    async fn list_unanswered_helpers(&self) -> Result<Vec<AgentMessage>, StorageError> {
        let db = self.db.lock().await;
        let mut unanswered: Vec<_> = db
            .agent_messages
            .values()
            .filter(|message| {
                message.kind == swage_core::MessageKind::Delegate
                    && message.payload["completion_mode"] == "detach"
                    && message.payload["_turn_id"].is_string()
                    && !db.agent_messages.values().any(|answer| {
                        answer.kind == swage_core::MessageKind::Result
                            && answer.correlation_id == Some(message.id)
                    })
            })
            .cloned()
            .collect();
        unanswered.sort_by_key(|message| message.created_at);
        Ok(unanswered)
    }

    async fn helper_failures_in_a_row(
        &self,
        thread_id: Uuid,
    ) -> Result<swage_storage::model::HelperFailures, StorageError> {
        let db = self.db.lock().await;
        let mut results: Vec<_> = db
            .agent_messages
            .values()
            .filter(|message| {
                message.kind == swage_core::MessageKind::Result
                    && message.payload["parent_thread_id"] == thread_id.to_string()
                    && message.payload["stopped"] != true
            })
            .collect();
        results.sort_by_key(|message| std::cmp::Reverse(message.created_at));
        let written = db
            .messages
            .iter()
            .filter(|message| {
                message.thread_id == thread_id
                    && message.origin == swage_storage::MessageOrigin::User
            })
            .map(|message| message.created_at)
            .max();
        let sent_by = |result: &AgentMessage| {
            result.payload["child_turn_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .and_then(|child| db.turns.get(&child)?.parent_turn_id)
                .unwrap_or(result.id)
        };
        let failed = |result: &AgentMessage| result.payload.get("error").is_some();
        let got_something_done: std::collections::HashSet<_> = results
            .iter()
            .filter(|result| !failed(result))
            .map(|result| sent_by(result))
            .collect();
        let mut turns = std::collections::HashSet::new();
        let mut helpers = 0;
        for result in results {
            let sender = sent_by(result);
            if written.is_some_and(|written| result.created_at <= written) {
                break;
            }
            if got_something_done.contains(&sender) {
                if failed(result) {
                    continue;
                }
                break;
            }
            turns.insert(sender);
            helpers += 1;
        }
        Ok(swage_storage::model::HelperFailures {
            helpers,
            turns: turns.len() as u32,
        })
    }
}

fn is_addressed_result(message: &AgentMessage) -> bool {
    message.kind == swage_core::MessageKind::Result
        && message.payload["parent_thread_id"].is_string()
}

#[cfg(test)]
#[path = "mock_storage/branch_tests.rs"]
mod branch_tests;
