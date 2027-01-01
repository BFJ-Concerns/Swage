use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::{BoardPublication, BoardResult, NewBoardPost};
use swage_core::StorageError;
use swage_protocol::client::question::{AlsoOpens, QuestionPlace, RememberedAnswer};
use swage_protocol::client::workflow::{
    WorkflowRunEventSource,
    board::{BoardDirectory, BoardFollowRequest, WorkflowBoard},
};
use swage_protocol::hosting::SecretProblem;

use crate::model::{
    ActingAgent, ActiveSkillRecord, AgentDefinition, AgentMessage, AppendMessage, ApprovalRequest,
    ApprovalState, Attachment, AttachmentStatus, AuditEvent, AuditEventFilter, BackgroundJob,
    ChannelInboundMessage, ChannelLink, ContextSnapshotRecord, ConversationStretch,
    CurationAssertion, DeliveryRecord, DeviceRegistration, DrainedTurnQueue, ExtractionDerivation,
    GatewayInterruptionCounts, InboundAudit, KeptUntil, KnowledgeCitation, KnowledgeSearchHit,
    LibraryEntry, LibraryEntryChange, LibraryEntryModule, LibraryEntryUpdate, LibrarySeeding,
    LoginAnswer, LoginDetails, LoginRequest, Material, MaterialTitle, Message, MessageHistory,
    ModuleDelivery, ModuleSourceReplacement, NewAgentDefinition, NewAgentMessage,
    NewApprovalRequest, NewAttachment, NewAuditEvent, NewBackgroundJob, NewChannelInboundMessage,
    NewChannelLink, NewCurationAssertion, NewDeliveryRecord, NewDeviceRegistration,
    NewKnowledgeCitation, NewLibraryEntry, NewLibraryEntryModule, NewLoginRequest, NewMaterial,
    NewMessage, NewOrientationCard, NewPendingChannelLinkCommand, NewPluginRevision, NewSchedule,
    NewScheduleDeliveries, NewScheduleRun, NewSecretRecord, NewSession, NewSourceObservation,
    NewSurface, NewSurfaceAnnotation, NewSurfaceModule, NewTaskDefinition, NewThread, NewToolCall,
    NewTopic, NewTurn, NewTurnGraphRevision, NewWorkflowJournalIntent, NewWorkflowRun,
    NewWorkflowRunEvent, NewWorkflowRunHold, NewWorkflowRunHoldRejection, NewWorkflowScript,
    NewWorkspaceAttachment, OrientationCard, OrientationCardLifecycle, PendingChannelLinkCommand,
    PendingChannelOrigin, PluginEnablementRecord, PluginRevisionRecord, PluginSecretDeclaration,
    PluginSecretGrant, PluginSecretGrantChange, PluginSettingsRecord, ProviderRoundReasoning,
    ProviderRoundRecord, ProviderRoundText, QueuedInputAdmission, QueuedMessageRefusal,
    RemovedSurfaceModule, ResumedScheduleRouting, Schedule, ScheduleDelivery, ScheduleRun,
    ScheduleRunUpdate, ScheduleTrouble, ScriptRun, SecretChangeMaker, SecretRecord, SecretRotation,
    Session, SessionActivity, SessionDispatchBounds, SessionListing, SessionRuntime,
    SessionVariable, SkillSwitchRecord, SourceCapture, SourceObservation, StoredRememberedAnswer,
    Surface, SurfaceAnnotation, SurfaceModule, TaskDefinition, Thread, ThreadBranch, ThreadState,
    ToolCallRecord, Topic, TopicSlug, Turn, TurnAttribution, TurnCost, TurnGraphRevisionRecord,
    TurnIsolation, TurnOpeningRecord, TurnState, UpdateSchedule, UpdateWorkflowScript,
    VetoedMessage, WorkflowHoldSettlement, WorkflowJournalRecord, WorkflowRunEventRecord,
    WorkflowRunHoldAnswer, WorkflowRunHoldRecord, WorkflowRunHoldRejectionRecord,
    WorkflowRunRecord, WorkflowScriptRecord, WorkflowScriptVersion, WorkspaceAttachment,
};
use crate::model::{
    ModelCallFilter, ModelCallPage, NewModelCall, NewQueuedTurnInput, ProgramTurnCalls,
    PromptCacheObservation, QueuedTurnInput,
};

// ---------------------------------------------------------------------------
// Store sub-traits
// ---------------------------------------------------------------------------

/// A replacement list, or the differences from the tags shown to the editor.
pub struct TopicTags {
    pub tags: Vec<String>,
    pub baseline: Option<Vec<String>>,
}

impl TopicTags {
    pub fn apply(self, held: Vec<String>) -> Vec<String> {
        match self.baseline {
            Some(read) => {
                swage_protocol::client::settings_change::edited_choices(&read, &self.tags, &held)
            }
            None => self.tags,
        }
    }
}

#[async_trait]
pub trait TopicStore: Send + Sync {
    async fn create(&self, topic: NewTopic) -> Result<Topic, StorageError>;
    async fn get(&self, id: Uuid) -> Result<Option<Topic>, StorageError>;
    async fn get_by_name(&self, name: &str) -> Result<Option<Topic>, StorageError>;
    /// The general scope — the scope of sessions started without a topic.
    /// Seeded when the store is built.
    async fn general_scope(&self) -> Result<Topic, StorageError>;
    /// The topics a user can choose, ordered by created_at ascending. Never
    /// includes the general scope.
    async fn list_all(&self) -> Result<Vec<Topic>, StorageError>;
    /// Every scope — the general scope first, then the topics — for callers
    /// that enumerate scope-owned records (audit, operator views, recovery).
    async fn list_scopes(&self) -> Result<Vec<Topic>, StorageError>;
    /// Look up a topic by its slug.
    async fn get_by_slug(&self, slug: &str) -> Result<Option<Topic>, StorageError>;
    /// Partially update a topic. Only `Some` fields are changed.
    ///
    /// Returns the updated topic, or `StorageError::NotFound` if `id` is unknown.
    async fn update(
        &self,
        id: Uuid,
        name: Option<String>,
        description: Option<String>,
        slug: Option<TopicSlug>,
        tags: Option<TopicTags>,
    ) -> Result<Topic, StorageError>;
    /// Whether [`TopicStore::delete`] would refuse the topic for what it is
    /// or holds, found by deleting it and putting everything back. A refusal
    /// is a `StorageError::ConstraintViolation` saying why, in words for the
    /// person who asked. Workflow runs still open are no refusal: they are
    /// ended first.
    async fn check_deletable(&self, id: Uuid) -> Result<(), StorageError>;
    /// Delete a topic and cascade its sessions, unless a workflow run in it
    /// is still open. Refuses as [`TopicStore::check_deletable`] does.
    async fn delete(&self, id: Uuid) -> Result<TopicDeletion, StorageError>;
}

/// What became of a topic's deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicDeletion {
    /// The topic is gone, and with it the sessions named here.
    Deleted { sessions: Vec<Uuid> },
    /// There is no such topic.
    NotFound,
    /// Nothing was deleted: a workflow run in the topic has not ended.
    WorkflowRunsOpen,
}

/// An operator mutation of a topic's workspace attachment.
pub enum WorkspaceAttachmentChange {
    Attach {
        workspace: NewWorkspaceAttachment,
        set_as_default: bool,
        active_session_id: Option<Uuid>,
    },
    Edit {
        topic_id: Uuid,
        id: Uuid,
        edit: WorkspaceAttachmentEdit,
    },
}

pub enum WorkspaceAttachmentEdit {
    SetTrust(bool),
    Relink(String),
    Detach,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceAttachmentChangeError {
    #[error("topic {0} not found")]
    TopicNotFound(Uuid),
    #[error("session {0} not found")]
    SessionNotFound(Uuid),
    #[error("session {session_id} does not belong to topic {topic_id}")]
    SessionOutsideTopic { session_id: Uuid, topic_id: Uuid },
    #[error("workspace attachment {0} not found")]
    AttachmentNotFound(Uuid),
    #[error("workspace attachment {id} does not belong to topic {topic_id}")]
    AttachmentOutsideTopic { id: Uuid, topic_id: Uuid },
    #[error(transparent)]
    Storage(#[from] StorageError),
}

pub type WorkspaceAttachmentAudit = Box<
    dyn FnOnce(
            &WorkspaceAttachment,
            Option<&WorkspaceAttachment>,
            Option<&WorkspaceAttachment>,
        ) -> Result<NewAuditEvent, StorageError>
        + Send,
>;

#[async_trait]
pub trait WorkspaceAttachmentStore: Send + Sync {
    /// Apply an operator change and write its audit event in one transaction.
    /// The event builder receives the affected attachment and its before and
    /// after snapshots. An absent snapshot means the attachment did not exist.
    /// On detach the returned attachment is the one that was removed.
    async fn change_workspace_attachment(
        &self,
        change: WorkspaceAttachmentChange,
        audit: WorkspaceAttachmentAudit,
    ) -> Result<WorkspaceAttachment, WorkspaceAttachmentChangeError>;

    async fn create_workspace_attachment(
        &self,
        workspace: NewWorkspaceAttachment,
    ) -> Result<WorkspaceAttachment, StorageError>;

    async fn get_workspace_attachment(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkspaceAttachment>, StorageError>;

    async fn list_workspace_attachments_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkspaceAttachment>, StorageError>;

    async fn set_workspace_trust(
        &self,
        id: Uuid,
        is_trusted: bool,
    ) -> Result<WorkspaceAttachment, StorageError>;

    async fn relink_workspace_attachment(
        &self,
        id: Uuid,
        path: String,
    ) -> Result<WorkspaceAttachment, StorageError>;

    async fn set_workspace_missing_state(
        &self,
        id: Uuid,
        is_missing: bool,
    ) -> Result<WorkspaceAttachment, StorageError>;

    async fn set_topic_default_workspace(
        &self,
        topic_id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Result<(), StorageError>;

    async fn delete_workspace_attachment(&self, id: Uuid) -> Result<bool, StorageError>;
}

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn create_session(&self, session: NewSession) -> Result<Session, StorageError> {
        self.create_session_with_runtime(session, SessionRuntime::default())
            .await
    }

    async fn create_session_with_dispatch_bounds(
        &self,
        session: NewSession,
        dispatch_bounds: SessionDispatchBounds,
    ) -> Result<Session, StorageError> {
        self.create_session_with_runtime(
            session,
            SessionRuntime {
                dispatch_bounds,
                ..Default::default()
            },
        )
        .await
    }

    async fn create_session_with_runtime(
        &self,
        session: NewSession,
        runtime: SessionRuntime,
    ) -> Result<Session, StorageError>;
    /// Create the conversation and its root thread together.
    async fn create_conversation_session(
        &self,
        session: NewSession,
        selected_model_id: Option<String>,
    ) -> Result<Session, StorageError>;
    async fn get_session(&self, id: Uuid) -> Result<Option<Session>, StorageError>;
    /// List sessions in the topic ordered by updated_at DESC.
    async fn list_by_topic(&self, topic_id: Uuid) -> Result<Vec<Session>, StorageError>;
    /// List sessions belonging to an agent, ordered by updated_at DESC.
    async fn list_sessions_by_agent_id(&self, agent_id: &str)
    -> Result<Vec<Session>, StorageError>;
    /// A session with every session its work set going, itself first and
    /// the rest oldest first: the sessions a turn of it delegated to, the
    /// memory passes attending it, fresh sessions its schedules started,
    /// the workers of each workflow run it
    /// dispatched and of each run composed from one, and whatever those
    /// sessions set going in turn. Empty where the session is not stored.
    async fn list_sessions_set_going_by(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Session>, StorageError>;
    /// Delete a session. Returns true if it existed and was removed.
    async fn delete_session(&self, id: Uuid) -> Result<bool, StorageError>;
    /// Bump the session's updated_at to now.
    async fn update_activity(&self, id: Uuid) -> Result<(), StorageError>;
    /// The recent-sessions list: sessions with their latest user-or-assistant
    /// activity, newest first, across every scope or one topic, with archive
    /// visibility selected by `SessionListing`.
    async fn list_recent_sessions(
        &self,
        listing: SessionListing,
    ) -> Result<Vec<SessionActivity>, StorageError>;
    /// One session with its activity, as `list_recent_sessions` would read
    /// it, whether or not it is archived.
    async fn get_session_activity(&self, id: Uuid)
    -> Result<Option<SessionActivity>, StorageError>;
    /// The opening words shown in the session list, without needing its activity.
    async fn session_opening(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        Ok(self
            .get_session_activity(id)
            .await?
            .and_then(|activity| activity.opening_message))
    }
    /// The latest visible message used as a session list preview.
    async fn session_preview(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        Ok(self
            .get_session_activity(id)
            .await?
            .and_then(|activity| activity.latest_message))
    }
    /// Archive every live session whose latest user-or-assistant message (or
    /// creation, when it has none) is older than `inactive_before`, except
    /// the ids in `exempt` — the sessions with work executing right now.
    /// Returns the ids archived.
    async fn archive_inactive_sessions(
        &self,
        inactive_before: chrono::DateTime<chrono::Utc>,
        exempt: &[Uuid],
    ) -> Result<Vec<Uuid>, StorageError>;
    /// Return an archived session to the recent list. Returns true when the
    /// session was archived.
    async fn unarchive_session(&self, id: Uuid) -> Result<bool, StorageError>;
    /// Replace host-managed session metadata.
    async fn set_session_metadata(
        &self,
        id: Uuid,
        metadata: Option<serde_json::Value>,
    ) -> Result<Session, StorageError>;
    /// Set one top-level key of the session's metadata, leaving every other
    /// key as the row holds it now — the write for a value owned by one
    /// writer among several.
    async fn set_session_metadata_key(
        &self,
        id: Uuid,
        key: &str,
        value: serde_json::Value,
    ) -> Result<Session, StorageError>;
    /// Remove one top-level key from the session's metadata, leaving every
    /// other key as the row holds it now. A key the metadata lacks is
    /// already removed.
    async fn clear_session_metadata_key(
        &self,
        id: Uuid,
        key: &str,
    ) -> Result<Session, StorageError>;
    async fn set_session_active_workspace(
        &self,
        id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Result<Session, StorageError>;
    /// Keep the preset the session runs under, and whether it asks before
    /// changes: the default it started with, or what the person switched it
    /// to.
    async fn set_session_permission_preset(
        &self,
        id: Uuid,
        choice: swage_protocol::client::permission::PermissionChoice,
    ) -> Result<Session, StorageError>;
    /// Give the session `choice` only where it has no preset yet, in one
    /// write, and return the session as stored: a preset set meanwhile
    /// stands.
    async fn initialise_session_permission_preset(
        &self,
        id: Uuid,
        choice: swage_protocol::client::permission::PermissionChoice,
    ) -> Result<Session, StorageError>;
    async fn set_session_selected_model(
        &self,
        id: Uuid,
        selected_model_id: Option<String>,
    ) -> Result<Session, StorageError>;
    /// Make `model` the session's own, or none, set or remove each key of its
    /// metadata that `metadata` names, and write `records`, all together or
    /// not at all.
    async fn change_session_model(
        &self,
        id: Uuid,
        model: Option<String>,
        metadata: Vec<(&'static str, Option<serde_json::Value>)>,
        records: Vec<NewAuditEvent>,
    ) -> Result<Session, StorageError>;
    /// Find a session whose metadata records the given external channel origin.
    async fn find_session_by_channel_origin(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Option<Session>, StorageError>;
}

#[async_trait]
pub trait DeviceStore: Send + Sync {
    async fn upsert_device(
        &self,
        device: NewDeviceRegistration,
    ) -> Result<DeviceRegistration, StorageError>;
    async fn list_devices(&self) -> Result<Vec<DeviceRegistration>, StorageError>;
    /// Record what a device advertised on connecting. `false` when no such
    /// device is registered.
    async fn set_device_capabilities(
        &self,
        device_id: &str,
        capabilities: Vec<String>,
    ) -> Result<bool, StorageError>;
    async fn delete_device(&self, device_id: &str) -> Result<bool, StorageError>;
}

#[async_trait]
pub trait ChannelLinkStore: Send + Sync {
    async fn save_channel_link_code(
        &self,
        code: crate::model::ChannelLinkCode,
    ) -> Result<(), StorageError>;
    async fn list_channel_link_codes(
        &self,
    ) -> Result<Vec<crate::model::ChannelLinkCode>, StorageError>;
    /// Atomically redeem a still-valid code and save its validated link.
    async fn redeem_channel_link_code(
        &self,
        code: &str,
        link: NewChannelLink,
    ) -> Result<Option<ChannelLink>, StorageError>;

    /// Atomically redeem a still-valid code, save its validated link, mark the
    /// pending link command `command_id` as linked while clearing its digest,
    /// and record the redemption audit event.
    async fn redeem_channel_link_code_for_command(
        &self,
        command_id: Uuid,
        code: &str,
        link: NewChannelLink,
        audit: NewAuditEvent,
    ) -> Result<Option<ChannelLink>, StorageError>;

    async fn upsert_channel_link(&self, link: NewChannelLink) -> Result<ChannelLink, StorageError>;
    async fn get_channel_link(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Option<ChannelLink>, StorageError>;
    async fn list_channel_links(&self) -> Result<Vec<ChannelLink>, StorageError>;
    async fn delete_channel_link(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<bool, StorageError>;
}

/// Explain what remains unsent, or return None if everything arrived.
pub type DeliveryProblem = fn(&[ScheduleDelivery]) -> Option<String>;

/// One integration's deliveries with the same outcome, without their contents.
pub struct ChannelDeliverySummary {
    pub integration: String,
    pub status: String,
    pub count: usize,
    pub latest: chrono::DateTime<chrono::Utc>,
    pub conversation: String,
}

/// A chat input deleted before a turn took it. Its content went with it.
pub struct DiscardedChatInput {
    pub id: Uuid,
    pub session_id: Uuid,
    pub targets: Vec<serde_json::Value>,
    pub message_ids: Vec<Uuid>,
}

/// A settled turn still owing its chats an answer.
pub struct PendingChatTurn {
    pub session_id: Uuid,
    pub turn_id: Uuid,
    /// After a delegation continues, only refused neighbours remain here.
    pub refused_only: bool,
}

/// What still needs to be resolved into individual chat deliveries.
pub enum ReplySource {
    Turn(Uuid),
    Discarded(Uuid),
}

/// One destination of a chat reply. A request already under way when
/// Swage stopped cannot safely be repeated.
#[derive(Clone)]
pub struct ChatDelivery {
    pub id: Uuid,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    /// Present when this delivery carries resumed schedule output, so mid-send
    /// or across-restart destination withdrawals are respected.
    pub schedule_id: Option<Uuid>,
    /// A stored address that can no longer be read must not prevent
    /// startup or silence the other destinations.
    pub target: Option<swage_protocol::client::delivery::DeliveryTarget>,
    pub content: String,
    pub sending: bool,
}

#[async_trait]
pub trait DeliveryStore: Send + Sync {
    /// Conversations and ended turns whose destinations are still to be resolved.
    async fn pending_chat_turns(&self) -> Result<Vec<PendingChatTurn>, StorageError>;
    /// Chat messages that disappeared with a queue.
    async fn discarded_chat_inputs(&self) -> Result<Vec<DiscardedChatInput>, StorageError>;
    /// Replace the source with all its destinations in one write. False if the source has gone.
    async fn prepare_chat_deliveries(
        &self,
        source: ReplySource,
        deliveries: &[ChatDelivery],
    ) -> Result<bool, StorageError>;
    /// Replies left over from the previous process, read before sending starts.
    async fn pending_chat_deliveries(&self) -> Result<Vec<ChatDelivery>, StorageError>;
    /// Claim a waiting request before it leaves. False if it has already gone.
    async fn begin_chat_delivery(&self, id: Uuid) -> Result<bool, StorageError>;
    /// Undo a provisional claim when shutdown stopped sending before any
    /// request left the gateway.
    async fn reset_chat_delivery(&self, id: Uuid) -> Result<(), StorageError>;
    /// Move an attempt to the delivery log with its outcome.
    async fn settle_chat_delivery(
        &self,
        id: Uuid,
        status: &str,
        error: Option<String>,
    ) -> Result<(), StorageError>;
    async fn create_delivery_record(
        &self,
        delivery: NewDeliveryRecord,
    ) -> Result<DeliveryRecord, StorageError>;
    /// Keep what a run is to send, and where, before any of it goes. Where
    /// the run has already begun to send this very content, its deliveries
    /// are answered as they stand, so nothing that arrived is sent anew.
    async fn begin_schedule_deliveries(
        &self,
        deliveries: NewScheduleDeliveries,
    ) -> Result<Vec<ScheduleDelivery>, StorageError>;
    /// Record how far `delivery` has got, before its next part is sent or as
    /// its sending is stopped between two. Answers whether it was recorded:
    /// not where the schedule was deleted nor, with `while_running`, once the
    /// run has ended. A part whose record is refused must not be sent.
    async fn record_schedule_progress(
        &self,
        delivery: &ScheduleDelivery,
        while_running: bool,
    ) -> Result<bool, StorageError>;
    /// Record how sending `delivery` ended, on the run and in the delivery
    /// log, and with it that a schedule's trouble has been told of, where
    /// that is what the run was sending. For a run's output, `problem`
    /// settles the state and explanation of one that has already ended, as
    /// one whose sending failed or was cut short has.
    async fn settle_schedule_delivery(
        &self,
        delivery: &ScheduleDelivery,
        problem: Option<DeliveryProblem>,
    ) -> Result<(), StorageError>;
    async fn channel_delivery_summaries(&self)
    -> Result<Vec<ChannelDeliverySummary>, StorageError>;
    async fn list_delivery_records(&self) -> Result<Vec<DeliveryRecord>, StorageError>;
    async fn list_delivery_records_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<DeliveryRecord>, StorageError>;
    /// What each destination of one schedule run has received.
    async fn list_run_deliveries(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<ScheduleDelivery>, StorageError>;
    /// The same for every run kept of a schedule.
    async fn list_schedule_deliveries(
        &self,
        schedule_id: Uuid,
    ) -> Result<Vec<ScheduleDelivery>, StorageError>;
    /// The same for the schedule's latest ended run to have had anything to
    /// send.
    async fn list_latest_schedule_deliveries(
        &self,
        schedule_id: Uuid,
    ) -> Result<Vec<ScheduleDelivery>, StorageError>;
}

#[async_trait]
pub trait AuditStore: Send + Sync {
    async fn create_audit_event(&self, event: NewAuditEvent) -> Result<AuditEvent, StorageError>;
    /// Record `events` together: every one of them is kept, or none is.
    async fn create_audit_events(
        &self,
        events: Vec<NewAuditEvent>,
    ) -> Result<Vec<AuditEvent>, StorageError>;
    async fn list_audit_events(&self) -> Result<Vec<AuditEvent>, StorageError>;
    async fn list_audit_events_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<AuditEvent>, StorageError>;
    /// One page of the record under a filter, newest first — the read the
    /// audit surface makes, so reconstruction never needs the database.
    async fn list_audit_events_filtered(
        &self,
        filter: AuditEventFilter,
    ) -> Result<Vec<AuditEvent>, StorageError>;
    /// Record a model call the gateway made: its `completion` event,
    /// `call` beside it for the lists that show the call without what it
    /// was sent and returned, its use of its prompt cache, and the events of
    /// the same account in `beside`. Every one of them is kept, or none is.
    async fn record_model_call(
        &self,
        completion: NewAuditEvent,
        call: NewModelCall,
        prompt_cache: Option<PromptCacheObservation>,
        beside: Vec<NewAuditEvent>,
    ) -> Result<(), StorageError>;
    /// The recorded calls of each turn that has ended without its cost
    /// settling, as one the gateway stopped under has, those an installed
    /// program told of among them. None of a turn with no call on record.
    async fn list_calls_of_unsettled_turns(&self) -> Result<Vec<NewModelCall>, StorageError>;
    /// One page of the model calls the record holds under a filter, newest
    /// first, with the totals of every call the filter covers. It reads
    /// what was recorded beside each call's `completion` event and nothing
    /// of the event, however much the call was sent.
    async fn list_model_calls(
        &self,
        filter: ModelCallFilter,
    ) -> Result<ModelCallPage, StorageError>;
    /// The turns of `sessions` that ran in an installed program
    /// ([`INSTALLED_PROGRAM_TURN_EVENT`](crate::INSTALLED_PROGRAM_TURN_EVENT)),
    /// by program, with what each program reported of the model calls it
    /// made in them: calls no list of model calls holds.
    async fn list_program_turn_calls(
        &self,
        sessions: Vec<Uuid>,
    ) -> Result<Vec<ProgramTurnCalls>, StorageError>;
    /// Keep the use of its prompt cache of a call the gateway did not make
    /// itself. One it made has it kept with the call
    /// ([`Self::record_model_call`]).
    async fn record_prompt_cache_observation(
        &self,
        observation: PromptCacheObservation,
    ) -> Result<(), StorageError>;
    /// The prompt-cache observations made at or after `since`, oldest first.
    async fn list_prompt_cache_observations(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<PromptCacheObservation>, StorageError>;
}

/// Store for durable agent definitions.
///
/// Writes are whole-definition upserts because mutations arrive through the
/// audited configuration-change path, which validates and records complete
/// prior/new definition states rather than field patches.
#[async_trait]
pub trait AgentDefinitionStore: Send + Sync {
    async fn upsert_agent_definition(
        &self,
        definition: NewAgentDefinition,
    ) -> Result<AgentDefinition, StorageError>;

    /// Resolve the definition a session starting as `agent_id` in `topic_id`
    /// should use: the topic-scoped definition when one exists, else the
    /// global one, else none (the agent runs on resolved config alone).
    async fn resolve_agent_definition(
        &self,
        agent_id: &str,
        topic_id: Uuid,
    ) -> Result<Option<AgentDefinition>, StorageError>;

    async fn list_agent_definitions(
        &self,
        topic_id: Option<Uuid>,
    ) -> Result<Vec<AgentDefinition>, StorageError>;

    async fn delete_agent_definition(
        &self,
        agent_id: &str,
        topic_id: Option<Uuid>,
    ) -> Result<bool, StorageError>;
}

#[async_trait]
pub trait TaskDefinitionStore: Send + Sync {
    async fn upsert_task_definition(
        &self,
        definition: NewTaskDefinition,
    ) -> Result<TaskDefinition, StorageError>;
    async fn get_task_definition(&self, id: &str) -> Result<Option<TaskDefinition>, StorageError>;
    async fn list_task_definitions(&self) -> Result<Vec<TaskDefinition>, StorageError>;
    async fn delete_task_definition(&self, id: &str) -> Result<bool, StorageError>;
}

/// The turn queue: messages held durably while a session's turn runs, taken
/// as one batch by the drain that starts the next turn.
#[async_trait]
pub trait TurnQueueStore: Send + Sync {
    /// Only corrections addressed to this turn. Hosted programs can ask
    /// repeatedly while the rest of the queue waits for the next turn.
    async fn pending_steers(
        &self,
        _session_id: Uuid,
        _thread_id: Uuid,
        _turn_id: Uuid,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        Ok(Vec::new())
    }

    /// Record admitted inputs before dispatch. Until receipt they stay queued.
    async fn offer_steering(
        &self,
        _offers: Vec<crate::request_input::InputOffer>,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed("steering is unsupported".into()))
    }

    /// Record candidate helper results offered to a running turn before
    /// dispatch. Until provider evidence settles a receipt, the underlying
    /// mailbox Result remains pending.
    async fn offer_delegation_results(
        &self,
        _offers: Vec<crate::request_input::DelegationOffer>,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Reserve an offered result just before writing to an installed program.
    /// False if a wait or another delivery has taken it since it was offered.
    async fn begin_sending_result(
        &self,
        _offer: &crate::request_input::InputOffer,
    ) -> Result<bool, StorageError> {
        Err(StorageError::QueryFailed(
            "helper results are unsupported".into(),
        ))
    }

    /// Release only this offer when the program explicitly declines the input.
    async fn refuse_result_offer(
        &self,
        _offer: &crate::request_input::InputOffer,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed(
            "helper results are unsupported".into(),
        ))
    }

    /// Take a helper's result out of the mailbox as the input that sets its
    /// conversation going again, both in one write. The input takes the
    /// result's ID. Empty where the result was taken already, or where the
    /// work it belongs to has been stopped, which leaves it waiting.
    /// `refused` is why a hook kept the result from the agent, which the input
    /// then says.
    async fn enqueue_helper_result(
        &self,
        _result_id: Uuid,
        _refused: Option<String>,
        _input: NewQueuedTurnInput,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        Err(StorageError::QueryFailed(
            "helper results are unsupported".into(),
        ))
    }

    /// Take a helper's result out of the mailbox as a message of its thread,
    /// both in one write. `None` where the result was taken already.
    /// `refused` is as for [`Self::enqueue_helper_result`].
    async fn append_helper_result(
        &self,
        _result_id: Uuid,
        _refused: Option<String>,
        _message: crate::model::AppendMessage,
    ) -> Result<Option<crate::model::Message>, StorageError> {
        Err(StorageError::QueryFailed(
            "helper results are unsupported".into(),
        ))
    }

    /// Record either a confirmed request or a hand-off to a program
    /// that cannot report what its model read.
    async fn confirm_program_steering(
        &self,
        _receipt: crate::request_input::InputReceipt,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed("steering is unsupported".into()))
    }

    /// Corrections taken by the queue, keyed by their recorded message ids.
    async fn queued_steering_targets(
        &self,
        _messages: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Uuid>, StorageError> {
        Ok(Default::default())
    }

    /// The first requests that took queued messages, in replay order.
    async fn steering_receipts(
        &self,
        _turn_ids: &[Uuid],
    ) -> Result<Vec<crate::request_input::InputReceipt>, StorageError> {
        Ok(Vec::new())
    }

    /// Enqueue a batch atomically, retaining one row per input in sequence.
    async fn enqueue_turn_inputs(
        &self,
        inputs: Vec<NewQueuedTurnInput>,
    ) -> Result<Vec<QueuedTurnInput>, StorageError>;
    async fn enqueue_turn_input(
        &self,
        input: NewQueuedTurnInput,
    ) -> Result<QueuedTurnInput, StorageError>;
    /// Queue an input under the ID reserved for its submission.
    async fn enqueue_reserved_turn_input(
        &self,
        _id: Uuid,
        _input: NewQueuedTurnInput,
    ) -> Result<QueuedTurnInput, StorageError> {
        Err(StorageError::QueryFailed(
            "reserved queue IDs are unsupported".into(),
        ))
    }
    /// Queue once under a stable ID, writing the receipt in the same transaction.
    /// An existing receipt means nothing to announce, even after consumption.
    async fn enqueue_turn_input_once(
        &self,
        _id: Uuid,
        _input: NewQueuedTurnInput,
        _receipt: NewAuditEvent,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        Err(StorageError::QueryFailed(
            "durable queue receipts are unsupported".into(),
        ))
    }
    /// Atomically interrupt a delegating parent and enqueue its continuation,
    /// transferring only its named presented inbox rows back to pending and
    /// claiming them for the queued input. The interruption is the parent's
    /// whole ending: `reason` becomes its failure message unless an earlier
    /// one stands, its started calls are settled as interrupted, and its
    /// thread, if still processing, goes idle. A failed claim changes
    /// nothing.
    async fn enqueue_delegation_continuation(
        &self,
        parent_turn_id: Uuid,
        reason: &str,
        input: NewQueuedTurnInput,
    ) -> Result<QueuedTurnInput, StorageError>;
    /// What became of the API request queued under this reserved turn ID,
    /// while it has no turn: still waiting, or removed before it ran. `None`
    /// when no API request was queued under it, or it now has its turn.
    async fn queued_api_request(
        &self,
        turn_id: Uuid,
    ) -> Result<Option<crate::model::QueuedApiRequest>, StorageError>;
    /// Everything queued for a session, in enqueue order.
    async fn list_queued_turn_inputs(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<QueuedTurnInput>, StorageError>;
    /// Run the first consecutive thread group as one turn, atomically: the turn row created
    /// (its input the queued texts joined by a blank line), one message row per
    /// input in that group in enqueue order with its origin — transcript-only
    /// until the turn admits it (`settle_queued_input`) — and those queue rows
    /// removed — all or nothing. An API submission drains on its own and
    /// uses its reserved turn ID. Returns `None` and leaves the queue intact
    /// when the queue is empty or the session already has a live turn.
    async fn drain_queued_turn_inputs(
        &self,
        session_id: Uuid,
        agent_id: &str,
    ) -> Result<Option<DrainedTurnQueue>, StorageError>;
    /// Take a batch only while the gateway can still start work.
    async fn drain_queued_turn_inputs_before_shutdown(
        &self,
        session_id: Uuid,
        agent_id: &str,
        shutdown: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<DrainedTurnQueue>, StorageError> {
        if shutdown.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return Ok(None);
        }
        self.drain_queued_turn_inputs(session_id, agent_id).await
    }
    /// Whether the person stopped any of the work that `options` continues,
    /// or it is gone.
    async fn work_stopped(
        &self,
        options: &crate::model::QueuedTurnOptions,
    ) -> Result<bool, StorageError>;

    /// Record that the person stopped a conversation `at` a time, whether or
    /// not a turn was running in it. No helper sent off before this starts it again, and
    /// what waits in its queue waits for the next message, also after a
    /// restart.
    async fn record_conversation_stopped(
        &self,
        session_id: Uuid,
        reason: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError>;

    /// End `turn_id`, which Swage closed on, as stopped where the person had
    /// stopped it or the work it was done for, so that nothing goes on from
    /// it, and say whether they had.
    async fn end_stopped_turn(&self, thread_id: Uuid, turn_id: Uuid) -> Result<bool, StorageError>;

    /// Take out of every queue the inputs that would go on with work since
    /// stopped. A helper's result among them is kept in its conversation, in
    /// the same write.
    async fn take_stopped_continuations(
        &self,
    ) -> Result<Vec<crate::model::StoppedContinuation>, StorageError>;

    /// Cancel a turn before admission and restore the inputs it took. A
    /// helper's result is not put back, which would start the stopped work
    /// again: the cancelled turn keeps it.
    ///
    /// A separately submitted request keeps its reserved ID in the queue.
    /// Its provisional turn is removed so the next drain can use that ID.
    async fn restore_unadmitted_queue(
        &self,
        _turn_id: Uuid,
    ) -> Result<Option<crate::model::RestoredTurnQueue>, StorageError> {
        Ok(None)
    }
    /// Sources and admission decisions in queue order, including vetoed rows.
    async fn turn_input_accounts(
        &self,
        batch_turn_id: Uuid,
    ) -> Result<Vec<crate::turn_input_account::TurnInputAccount>, StorageError>;
    /// Admission sources for delivery and delegation recovery. A turn that
    /// did not drain the queue has its own attribution (None). A drained
    /// batch with no admitted input has an empty set of destinations.
    async fn admitted_queued_sources(
        &self,
        batch_turn_id: Uuid,
    ) -> Result<Option<Vec<crate::turn_input_account::QueuedInputSource>>, StorageError> {
        use crate::turn_input_account::InputOutcome;
        self.queued_sources_with(batch_turn_id, &[InputOutcome::Admitted])
            .await
    }
    /// As [`Self::admitted_queued_sources`], for what has to be settled
    /// before admission: with the inputs still waiting for it.
    async fn unrefused_queued_sources(
        &self,
        batch_turn_id: Uuid,
    ) -> Result<Option<Vec<crate::turn_input_account::QueuedInputSource>>, StorageError> {
        use crate::turn_input_account::InputOutcome;
        let outcomes = [InputOutcome::Admitted, InputOutcome::AwaitingAdmission];
        self.queued_sources_with(batch_turn_id, &outcomes).await
    }
    /// What the turn took from the queue that has one of `outcomes`; `None`
    /// where it drained nothing.
    async fn queued_sources_with(
        &self,
        batch_turn_id: Uuid,
        outcomes: &[crate::turn_input_account::InputOutcome],
    ) -> Result<Option<Vec<crate::turn_input_account::QueuedInputSource>>, StorageError> {
        let accounts = self.turn_input_accounts(batch_turn_id).await?;
        if accounts.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            accounts
                .into_iter()
                .filter(|account| outcomes.contains(&account.outcome))
                .map(|account| account.source)
                .collect(),
        ))
    }
    /// Every session with something queued that is to run now: not one where
    /// all of it was there when the person stopped the conversation, which
    /// waits for their next message.
    async fn sessions_with_queue_to_run(&self) -> Result<Vec<Uuid>, StorageError>;
}

#[async_trait]
pub trait SessionVariableStore: Send + Sync {
    async fn set_session_variable(
        &self,
        session_id: Uuid,
        name: &str,
        value: &str,
    ) -> Result<SessionVariable, StorageError>;
    async fn list_session_variables(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<SessionVariable>, StorageError>;
    async fn delete_session_variable(
        &self,
        session_id: Uuid,
        name: &str,
    ) -> Result<bool, StorageError>;
}

/// Store for a topic's knowledge base: immutable source observations and
/// their versioned text extractions, searched by full text.
///
/// Immutability is this store's contract, not a caller convention: nothing
/// here updates or deletes an observation or derivation, and extensions
/// (curation assertions, citations, orientation cards) must keep that shape
/// — later state is always a new row.
#[async_trait]
pub trait ObservationStore: Send + Sync {
    /// Record a capture. Identical bodies within a topic deduplicate: the
    /// existing observation is returned, so evidence identity never forks.
    async fn record_observation(
        &self,
        observation: NewSourceObservation,
    ) -> Result<SourceObservation, StorageError>;

    async fn get_observation(&self, id: Uuid) -> Result<Option<SourceObservation>, StorageError>;

    async fn list_observations_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<SourceObservation>, StorageError>;

    /// Read capture acts belonging to the supplied workflow worker scopes.
    async fn list_source_captures_by_scopes(
        &self,
        topic_id: Uuid,
        capture_scopes: Vec<String>,
    ) -> Result<Vec<SourceCapture>, StorageError>;

    /// Add the next extraction version for an observation. The store assigns
    /// the version; existing derivations are never touched.
    async fn add_extraction(
        &self,
        observation_id: Uuid,
        extracted_text: String,
        extractor: String,
    ) -> Result<ExtractionDerivation, StorageError>;

    async fn get_extraction(
        &self,
        observation_id: Uuid,
        version: u32,
    ) -> Result<Option<ExtractionDerivation>, StorageError>;

    /// The observation's newest extraction — the text default retrieval and
    /// projections read. Older versions stay addressable by `get_extraction`
    /// because citations pin them.
    async fn latest_extraction(
        &self,
        observation_id: Uuid,
    ) -> Result<Option<ExtractionDerivation>, StorageError>;

    /// Full-text search across the topic's newest derivation per
    /// observation, best matches first. Each hit carries the derivation
    /// version and snippet offsets a citation pins to.
    async fn search_extractions(
        &self,
        topic_id: Uuid,
        query: &str,
        limit: usize,
    ) -> Result<Vec<KnowledgeSearchHit>, StorageError>;
}

/// Append-only observation-level curation judgements.
#[async_trait]
pub trait CurationAssertionStore: Send + Sync {
    /// Append a curation judgement. Existing assertions and evidence are never
    /// changed.
    async fn add_curation_assertion(
        &self,
        assertion: NewCurationAssertion,
    ) -> Result<CurationAssertion, StorageError>;

    /// Each observation's newest assertion — its effective curation state,
    /// by the same newest-assertion rule the search filter applies.
    /// Observations with no assertion are absent from the result.
    async fn effective_curation_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<CurationAssertion>, StorageError>;
}

/// Append-only citations to pinned knowledge-base derivations.
#[async_trait]
pub trait CitationStore: Send + Sync {
    /// Locate the supplied quote platform-side and append its citation.
    async fn add_citation(
        &self,
        citation: NewKnowledgeCitation,
    ) -> Result<KnowledgeCitation, StorageError>;

    async fn get_citation(&self, id: Uuid) -> Result<Option<KnowledgeCitation>, StorageError>;
}

/// Immutable orientation cards and their append-only lifecycle.
#[async_trait]
pub trait OrientationCardStore: Send + Sync {
    async fn create_orientation_card(
        &self,
        card: NewOrientationCard,
        session_id: Option<Uuid>,
    ) -> Result<OrientationCard, StorageError>;
    async fn find_orientation_cards(
        &self,
        topic_id: Uuid,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<OrientationCard>, StorageError>;
    async fn supersede_orientation_card(
        &self,
        expected_topic_id: Uuid,
        card_id: Uuid,
        replacement_card_id: Uuid,
        actor: String,
        session_id: Option<Uuid>,
    ) -> Result<OrientationCardLifecycle, StorageError>;
    async fn retire_orientation_card(
        &self,
        expected_topic_id: Uuid,
        card_id: Uuid,
        actor: String,
        session_id: Option<Uuid>,
    ) -> Result<OrientationCardLifecycle, StorageError>;
}

#[async_trait]
pub trait SecretStore: AuditStore + Send + Sync {
    /// Record how to find an external entry before trying to save it. The
    /// notice has its own id so dismissing it cannot delete a live login.
    async fn record_password_store_notice(
        &self,
        login: Uuid,
        notice: SecretProblem,
    ) -> Result<(), StorageError>;
    /// Entries no login points to, with the login each was saved for.
    async fn password_store_notices(&self) -> Result<Vec<(Uuid, SecretProblem)>, StorageError>;
    /// Forget a notice after removal or acknowledgement, only if detached.
    async fn clear_password_store_notice(&self, id: Uuid) -> Result<(), StorageError>;
    async fn create_secret(&self, secret: NewSecretRecord) -> Result<SecretRecord, StorageError> {
        self.create_secret_answering(secret, LoginAnswer::ByName)
            .await?
            .ok_or_else(|| StorageError::QueryFailed("secret was not saved".into()))
    }
    /// When answering, create and settle together or do neither. None means
    /// the request changed, the login expired, or a separate addition
    /// would answer a waiting question.
    async fn create_secret_answering(
        &self,
        secret: NewSecretRecord,
        request: LoginAnswer,
    ) -> Result<Option<SecretRecord>, StorageError>;
    async fn list_secrets(&self) -> Result<Vec<SecretRecord>, StorageError>;
    async fn get_secret(&self, id: Uuid) -> Result<Option<SecretRecord>, StorageError>;
    /// Replace a secret's value, where it is read from and its metadata.
    ///
    /// A value anyone but an agent gives an [`AGENT_OWNER`] secret makes it
    /// [`PERSON_OWNER`]'s, and the same transaction takes back every grant an
    /// agent made of it and records each, so no plugin an agent chose reads
    /// the new value.
    ///
    /// [`AGENT_OWNER`]: crate::model::AGENT_OWNER
    /// [`PERSON_OWNER`]: crate::model::PERSON_OWNER
    async fn rotate_secret(
        &self,
        id: Uuid,
        rotation: SecretRotation,
        maker: SecretChangeMaker<'_>,
    ) -> Result<SecretRecord, StorageError>;
    async fn revoke_secret(&self, id: Uuid) -> Result<SecretRecord, StorageError>;
    async fn restore_secret(&self, id: Uuid) -> Result<SecretRecord, StorageError>;
    /// Change what a secret is listed as and replace what is kept with it.
    /// Marking it to wait for the person's yes ends each yes to it remembered
    /// until now, in the same write.
    async fn set_secret_details(
        &self,
        id: Uuid,
        name: String,
        details: LoginDetails,
        maker: SecretChangeMaker<'_>,
    ) -> Result<SecretRecord, StorageError> {
        self.set_secret_details_if_current(id, name, details, maker, None)
            .await
    }

    /// [`Self::set_secret_details`], refused where the secret has changed
    /// since it stood at `version`: revoked, restored, given another value or
    /// changed in another window.
    async fn set_secret_details_if_current(
        &self,
        id: Uuid,
        name: String,
        details: LoginDetails,
        maker: SecretChangeMaker<'_>,
        version: Option<DateTime<Utc>>,
    ) -> Result<SecretRecord, StorageError>;
    /// Delete a secret and its value, taking back every grant of it to a
    /// plugin, forgetting every remembered yes to it, and recording each. The
    /// removal is recorded with `event`, and does not happen without it.
    async fn remove_secret(
        &self,
        id: Uuid,
        maker: SecretChangeMaker<'_>,
        event: NewAuditEvent,
    ) -> Result<(), StorageError>;
    /// The secrets that have reached their end: a date at or before `now`, a
    /// conversation that is archived or gone, or a schedule that has made its
    /// last run or is gone. One that has stays ended though its conversation is
    /// reopened or its schedule runs again, until it is given another end.
    async fn ended_secrets(&self, now: DateTime<Utc>) -> Result<Vec<SecretRecord>, StorageError>;
    /// Whether `end` has come by `now`, as [`Self::ended_secrets`] takes it.
    async fn is_over(&self, end: KeptUntil, now: DateTime<Utc>) -> Result<bool, StorageError>;
    /// Keep `at` as when the secret was last used, unless a later use is kept.
    async fn record_secret_use(&self, id: Uuid, at: DateTime<Utc>) -> Result<(), StorageError>;
    /// Record that an agent asks for a login, in place of the request
    /// `replaces`. An agent that already waits for one of that name in the
    /// same conversation has that request back, with `false`, and it is then
    /// the later turn's, whose Stop ends it and whose schedules hear of it.
    async fn create_login_request(
        &self,
        request: NewLoginRequest,
        replaces: Option<Uuid>,
    ) -> Result<(LoginRequest, bool), StorageError>;
    async fn get_login_request(&self, id: Uuid) -> Result<Option<LoginRequest>, StorageError>;
    /// The schedules whose run made the request.
    async fn login_request_schedules(&self, id: Uuid) -> Result<Vec<Uuid>, StorageError>;
    /// The authorised schedule delivery routing captured when the request was
    /// recorded. `None` only for requests carried from a release that did not
    /// snapshot routing.
    async fn login_request_schedule_routing(
        &self,
        id: Uuid,
    ) -> Result<Option<Vec<ResumedScheduleRouting>>, StorageError>;
    /// The logins `session_id` is waiting for, or with none every session,
    /// oldest first.
    async fn waiting_login_requests(
        &self,
        session_id: Option<Uuid>,
    ) -> Result<Vec<LoginRequest>, StorageError>;
    /// Settle against the login as read, or decline with none. Only an
    /// explicit grant may add the asking agent, in the same write. Return
    /// None if the request or login changed first.
    async fn settle_login_request(
        &self,
        id: Uuid,
        login: Option<&SecretRecord>,
        grant: Option<NewAuditEvent>,
    ) -> Result<Option<LoginRequest>, StorageError>;
    /// Settled answers still to be given to the conversation.
    async fn pending_login_answers(&self) -> Result<Vec<(LoginRequest, String)>, StorageError>;
    async fn finish_login_answer(&self, id: Uuid) -> Result<(), StorageError>;
    async fn get_managed_secret_value(&self, id: Uuid) -> Result<Option<String>, StorageError>;
    /// The registered secret values this store masks out of the conversation
    /// records it writes — turn input and replies, messages, tool calls, queued
    /// input and context snapshots. Whoever reads the values from their
    /// backends replaces the set, so every writer masks against the same one.
    fn registered_secret_values(&self) -> swage_core::RegisteredSecretValues;
    /// Those of `candidates` this store holds as its own keys: values of its
    /// identifier and slug columns. An answer that masks registered values
    /// keeps these, so it still names what it points at.
    async fn stored_keys_among(
        &self,
        candidates: Vec<String>,
    ) -> Result<std::collections::HashSet<String>, StorageError>;
}

#[async_trait]
pub trait AttachmentStore: Send + Sync {
    async fn queue_attachment_ingestion(
        &self,
        attachment: NewAttachment,
        job: NewBackgroundJob,
    ) -> Result<(Attachment, BackgroundJob), StorageError>;
    async fn get_attachment(&self, id: Uuid) -> Result<Option<Attachment>, StorageError>;
    async fn list_attachments_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Attachment>, StorageError>;
    async fn list_attachments_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<Attachment>, StorageError>;
    async fn update_attachment_ingestion(
        &self,
        id: Uuid,
        status: AttachmentStatus,
    ) -> Result<Attachment, StorageError>;
}

#[async_trait]
pub trait BackgroundJobStore: Send + Sync {
    async fn get_background_job(&self, id: Uuid) -> Result<Option<BackgroundJob>, StorageError>;
    async fn list_runnable_background_jobs(&self) -> Result<Vec<BackgroundJob>, StorageError>;
    async fn mark_background_job_running(&self, id: Uuid) -> Result<BackgroundJob, StorageError>;
    async fn complete_background_job(
        &self,
        id: Uuid,
        result: Option<&serde_json::Value>,
    ) -> Result<BackgroundJob, StorageError>;
    async fn fail_background_job(
        &self,
        id: Uuid,
        error_message: &str,
    ) -> Result<BackgroundJob, StorageError>;
    async fn retry_background_job(&self, id: Uuid) -> Result<BackgroundJob, StorageError>;
    async fn list_background_jobs_by_attachment(
        &self,
        attachment_id: Uuid,
    ) -> Result<Vec<BackgroundJob>, StorageError>;
    async fn recover_running_background_jobs(
        &self,
        error_message: &str,
    ) -> Result<u64, StorageError>;
}

#[async_trait]
pub trait MaterialStore: Send + Sync {
    async fn create_material(&self, material: NewMaterial) -> Result<Material, StorageError>;
    async fn get_material(&self, id: Uuid) -> Result<Option<Material>, StorageError>;
    async fn get_material_by_source_attachment(
        &self,
        attachment_id: Uuid,
    ) -> Result<Option<Material>, StorageError>;
    async fn list_materials_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Material>, StorageError>;
    /// The materials attached to a session now, oldest first, by title
    /// alone: a list of them is read far more often than their text.
    async fn list_attached_material_titles(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<MaterialTitle>, StorageError>;
    async fn list_materials_by_topic(&self, topic_id: Uuid) -> Result<Vec<Material>, StorageError>;
    async fn update_material_content(
        &self,
        id: Uuid,
        content_text: &str,
        mime_type: &str,
    ) -> Result<Material, StorageError>;
    async fn archive_material(&self, id: Uuid) -> Result<Material, StorageError>;
    async fn restore_material(&self, id: Uuid) -> Result<Material, StorageError>;
    async fn promote_material(
        &self,
        id: Uuid,
        scope_kind: crate::model::AttachmentScopeKind,
        session_id: Option<Uuid>,
        topic_id: Option<Uuid>,
        relative_path: &str,
    ) -> Result<Material, StorageError>;
}

#[async_trait]
pub trait TurnStore: Send + Sync {
    async fn create_turn(&self, turn: NewTurn) -> Result<Turn, StorageError> {
        self.create_attributed_turn(turn, TurnAttribution::default())
            .await
    }
    async fn create_attributed_turn(
        &self,
        turn: NewTurn,
        attribution: TurnAttribution,
    ) -> Result<Turn, StorageError>;

    /// Open a turn under the ID reserved for its submission.
    async fn create_reserved_turn(
        &self,
        _id: Uuid,
        _turn: NewTurn,
        _attribution: TurnAttribution,
    ) -> Result<Turn, StorageError> {
        Err(StorageError::QueryFailed(
            "reserved turn IDs are unsupported".into(),
        ))
    }

    async fn get_turn(&self, id: Uuid) -> Result<Option<Turn>, StorageError>;
    /// Interrupt a live turn while retaining any delegation it was waiting
    /// on, with `reason` as its failure message unless an earlier one
    /// stands, in one write: the turn reads why it was interrupted whoever
    /// owned it and whether or not its task outlives the shutdown. A turn
    /// already ended keeps its ending.
    async fn interrupt_turn_for_shutdown(
        &self,
        id: Uuid,
        reason: &str,
    ) -> Result<(), StorageError> {
        self.end_turn_with_reason(id, TurnState::Interrupted, reason)
            .await
    }
    /// List all turns for a thread ordered by created_at ascending.
    async fn list_turns_by_thread(&self, thread_id: Uuid) -> Result<Vec<Turn>, StorageError>;
    /// The ids of a thread's turns in the order they were written, which
    /// stands where a clock stepped back between two of them and
    /// `created_at` does not.
    async fn list_turn_ids_in_written_order(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<Uuid>, StorageError>;
    /// The turns a delegating turn started — its children by
    /// `parent_turn_id` — in creation order.
    async fn list_child_turns(&self, parent_turn_id: Uuid) -> Result<Vec<Turn>, StorageError>;
    /// Update a turn's state, preserving a terminal state once recorded.
    /// Calls of a turn overlap: one that goes back to `Processing`, as when
    /// its question closes, leaves the turn `Delegating` while another waits
    /// for a helper.
    async fn update_turn_state(&self, id: Uuid, state: TurnState) -> Result<(), StorageError>;
    /// Record that a call of the turn waits for a helper's answer from now.
    /// The turn is `Delegating`, unless a question of it is open: it goes on
    /// awaiting that. A turn that has ended is left as it is.
    async fn begin_helper_wait(&self, turn_id: Uuid) -> Result<(), StorageError>;
    /// Record that a wait [`begin_helper_wait`](Self::begin_helper_wait)
    /// recorded is over. The turn goes on awaiting a question that is open,
    /// and is otherwise `Delegating` while another call waits, and
    /// `Processing` once none does.
    async fn end_helper_wait(&self, turn_id: Uuid) -> Result<(), StorageError>;
    /// End a turn cut short of its reply, in one write: its partial
    /// `reply`, when there is one, joins the transcript and becomes the
    /// turn's response; an open turn takes `ending`, with its reason as the
    /// failure message unless an earlier one stands; each call in `calls`
    /// takes the result its settlement gives it, and every other started
    /// call without a result is settled as the turn's ending settles it; and
    /// the thread, if still processing, goes idle. A turn something else ended
    /// first keeps that ending, and its calls are settled by it. A failed
    /// write leaves all of it unwritten. Returns the state the turn ended in.
    async fn end_turn(
        &self,
        thread_id: Uuid,
        turn_id: Uuid,
        reply: Option<crate::model::AppendMessage>,
        calls: Vec<crate::model::ToolCallSettlement>,
        ending: crate::model::TurnEnding,
    ) -> Result<TurnState, StorageError>;
    /// Keep the cause with the terminal state of a turn that is still open.
    async fn end_turn_with_reason(
        &self,
        id: Uuid,
        state: TurnState,
        reason: &str,
    ) -> Result<(), StorageError> {
        if matches!(state, TurnState::Failed | TurnState::Interrupted)
            && self
                .get_turn(id)
                .await?
                .is_some_and(|turn| !turn.state.is_terminal())
        {
            self.record_turn_failure_message(id, reason).await?;
        }
        self.update_turn_state(id, state).await
    }
    /// Fail a turn still open, with `reason` as its failure message unless an
    /// earlier one stands, in one write: the turn never reads failed without
    /// why, and a write that cannot keep the reason leaves the turn open.
    /// A turn that has already ended keeps its ending, as with
    /// `update_turn_state`.
    async fn fail_turn(&self, id: Uuid, reason: &str) -> Result<(), StorageError>;
    /// Force a turn to `Failed`, overriding the first-terminal-wins guard.
    ///
    /// The one sanctioned terminal-to-terminal transition: the record
    /// durability escalation, where a turn whose record is known-incomplete
    /// must not stand as `Completed`. Every other caller uses
    /// `update_turn_state`. `reason` becomes the turn's failure message in
    /// the same write, unless an earlier one stands, so the turn never reads
    /// failed without why.
    async fn force_turn_failure(&self, id: Uuid, reason: &str) -> Result<(), StorageError>;
    /// Find all non-terminal turns for a given agent.
    ///
    /// Used by an inter-agent cancel, as its broadest fallback, and by an
    /// inter-agent shutdown message, to find the recipient's in-flight turns.
    async fn find_in_progress_by_agent(&self, agent_id: &str) -> Result<Vec<Turn>, StorageError>;
    /// Persist the assistant's response text onto a completed turn.
    async fn update_response(&self, id: Uuid, response: &str) -> Result<(), StorageError>;
    /// Persist inbound canonicalisation audit metadata for a turn.
    async fn update_inbound_audit(
        &self,
        id: Uuid,
        inbound_audit: &InboundAudit,
    ) -> Result<(), StorageError>;
    /// Replace the turn's token totals with the cumulative counts given.
    /// When to call it is the caller's: the agent loop calls it each time a
    /// provider round reports usage, so its turns keep their counts however
    /// they end.
    async fn update_tokens(&self, id: Uuid, input: i64, output: i64) -> Result<(), StorageError> {
        self.update_reported_tokens(id, Some(input), Some(output))
            .await
    }
    /// Preserve a provider's independently missing counts during a stream.
    async fn update_reported_tokens(
        &self,
        id: Uuid,
        input: Option<i64>,
        output: Option<i64>,
    ) -> Result<(), StorageError>;
    /// Fold a completed delegated child's spend (the child's own tokens plus
    /// its own delegated aggregate, so roll-up is transitive) into this
    /// turn's delegated billing aggregate. Accumulating: NULL columns start
    /// at zero and later children add on.
    async fn add_delegated_tokens(
        &self,
        id: Uuid,
        input: i64,
        output: i64,
    ) -> Result<(), StorageError>;
    /// Settle what the turn cost: nothing more can be charged to it.
    async fn update_cost(&self, id: Uuid, cost: TurnCost) -> Result<(), StorageError>;
    /// Record the execution boundary the turn's dispatcher settled at — the
    /// turn's own statement of where it ran, read back with the turn.
    async fn record_turn_isolation(
        &self,
        id: Uuid,
        isolation: &TurnIsolation,
    ) -> Result<(), StorageError>;
    /// Record the explanation shown to the person when the turn ended
    /// without a reply. The first explanation recorded for a turn stands.
    async fn record_turn_failure_message(
        &self,
        id: Uuid,
        message: &str,
    ) -> Result<(), StorageError>;
    /// Append a failure reported on a reply that took its site's fallback.
    async fn append_step_failure_notice(&self, id: Uuid, message: &str)
    -> Result<(), StorageError>;
    /// Tell a step's failure on turn `id` as `telling` says, and record the
    /// step's visit `event`, in one write: what the conversation shows of
    /// the failure and the event saying it was told are kept together or
    /// not at all.
    async fn record_told_step_failure(
        &self,
        id: Uuid,
        telling: &crate::model::StepFailureTelling,
        event: crate::model::NewAuditEvent,
    ) -> Result<(), StorageError>;
    /// Persist the validated structured output for a completed turn.
    ///
    /// Called when output schema validation succeeds. The `output` value is
    /// serialised as JSON text for storage. Subsequent `get_turn` calls will
    /// return it deserialised in `Turn::structured_output`.
    async fn update_structured_output(
        &self,
        id: Uuid,
        output: &serde_json::Value,
    ) -> Result<(), StorageError>;
}

/// Store for message CRUD operations.
///
/// Messages belong to threads and may optionally reference the turn that
/// produced them. `position` is monotonically increasing within a thread and
/// is used to reconstruct conversation order.
/// Text that opening a thread shows, as the store recorded it.
#[derive(Debug, Clone, Copy)]
pub enum RecordedText<'a> {
    /// A message, or a person's own words where a hook rewrote them.
    Message(&'a str),
    /// What a tool call returned: a JSON document, or plain text.
    ToolResult(&'a str),
}

#[async_trait]
pub trait MessageStore: Send + Sync {
    /// Persist a new message. Returns the stored record with its assigned id.
    async fn create_message(&self, message: NewMessage) -> Result<Message, StorageError>;

    /// Persist a new message at the end of the thread.
    ///
    /// The storage layer allocates the next monotonic `position` atomically so
    /// concurrent writers cannot race on client-side `len()` calculations.
    async fn append_message(&self, message: AppendMessage) -> Result<Message, StorageError> {
        self.append_message_with_history(message, MessageHistory::Replay)
            .await
    }

    /// Append the message and its replay policy together at the next position.
    async fn append_message_with_history(
        &self,
        message: AppendMessage,
        history: MessageHistory,
    ) -> Result<Message, StorageError>;

    /// Settle the user rows a drained queue recorded for `turn_id` that are
    /// still transcript-only, as the turn's admission decided. Rows already
    /// in the model's history are left alone, so settling twice is harmless.
    async fn settle_queued_input(
        &self,
        turn_id: Uuid,
        admission: QueuedInputAdmission,
    ) -> Result<(), StorageError>;

    /// Commit a veto's ending, transcript notice and removal of awaiting inputs together.
    /// Returns the messages it removed.
    async fn fail_inbound_veto(
        &self,
        _turn_id: Uuid,
        _reason: &str,
    ) -> Result<Vec<VetoedMessage>, StorageError> {
        Err(StorageError::QueryFailed(
            "atomic inbound veto is unsupported".into(),
        ))
    }

    /// Give one queued message that admission refused the failed turn of its
    /// own a refused direct message has, so the turn that drained it goes on
    /// with the rest: a failed turn on the same thread, attended as the
    /// draining turn was and created just before it, so that the draining
    /// turn stays the session's latest, which the row moves to (`Kept`) or which keeps no
    /// row (`Discarded`), and which carries `explanation` as its failure
    /// message from the moment it is failed. The draining turn's recorded
    /// input drops the message's text. `None` when `message_id` is not a queued row still
    /// awaiting its live turn's admission, and nothing changes.
    async fn refuse_queued_message(
        &self,
        message_id: Uuid,
        refusal: QueuedMessageRefusal,
        explanation: &str,
    ) -> Result<Option<Uuid>, StorageError>;

    /// Read a thread and its session queue in one snapshot. A Stop can move
    /// a message back to the queue just as a new turn can take it out.
    async fn thread_snapshot(
        &self,
        session_id: Uuid,
        thread_id: Uuid,
    ) -> Result<crate::model::ThreadSnapshot, StorageError>;

    /// The threads, in no particular order, holding text that `wanted`
    /// accepts. It reads the whole record of what was said and returned, and
    /// lets waiting writes through as it goes. The text is as recorded, so a
    /// secret registered since can stand in it.
    async fn threads_holding(
        &self,
        _wanted: &(dyn for<'a> Fn(RecordedText<'a>) -> bool + Send + Sync),
    ) -> Result<Vec<Uuid>, StorageError> {
        Err(StorageError::QueryFailed(
            "searching recorded text is unsupported".into(),
        ))
    }

    /// Fetch all messages in a thread ordered by position ascending.
    async fn list_messages_by_thread(&self, thread_id: Uuid) -> Result<Vec<Message>, StorageError>;

    /// Count the retained history before a turn on this thread. For a
    /// historical reply, cut before the first message of its turn (or the
    /// reply itself if it has no turn).
    async fn conversation_position(
        &self,
        thread_id: Uuid,
        current_turn_id: Option<Uuid>,
        reply_position: Option<i32>,
    ) -> Result<swage_protocol::plugin::ConversationPosition, StorageError>;

    /// Fetch the most recent message in a session, across all its threads.
    ///
    /// Used for conversation summaries. Returns `None` if the session has
    /// no messages yet.
    async fn get_latest_for_session(
        &self,
        session_id: Uuid,
    ) -> Result<Option<Message>, StorageError>;

    /// Fetch a single message by id. Returns `None` if not found.
    async fn get_message(&self, id: Uuid) -> Result<Option<Message>, StorageError>;

    /// Delete all messages belonging to a thread.
    ///
    /// Called when the thread itself is deleted, as a complement to the
    /// database's ON DELETE CASCADE (useful when callers need to know the
    /// count of removed rows or trigger application-level cleanup).
    async fn delete_by_thread(&self, thread_id: Uuid) -> Result<(), StorageError>;
}

#[async_trait]
pub trait ToolCallStore: Send + Sync {
    /// Insert a new tool call record. Returns the persisted record with its assigned id.
    async fn create_tool_call(
        &self,
        tool_call: NewToolCall,
    ) -> Result<ToolCallRecord, StorageError>;

    /// Fetch a single tool call by id. Returns `None` if not found.
    async fn get_tool_call(&self, id: Uuid) -> Result<Option<ToolCallRecord>, StorageError>;

    /// Fetch a single tool call by provider call id, scoped to the owning
    /// turn. A call id can recur within a turn; this is the first call of
    /// it, and [`get_tool_call`](Self::get_tool_call) reads any one call.
    async fn get_tool_call_by_turn_and_call_id(
        &self,
        turn_id: Uuid,
        call_id: &str,
    ) -> Result<Option<ToolCallRecord>, StorageError>;

    /// Settle a started tool call with its outcome.
    ///
    /// `result` is the raw output kept in the store; `model_result` is the
    /// model-facing text the caller computed (leak-scanned and compacted),
    /// which history replays to the provider. `id` identifies the exact row
    /// returned by `create_tool_call`, even if a provider reuses a call ID.
    /// `admitted_as` records a replacement handed to execution under that ID.
    #[allow(clippy::too_many_arguments)]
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
    ) -> Result<(), StorageError>;

    /// Record what a started call that has not settled is handed to
    /// execution as, in place of the call raised (`admitted_as` on its
    /// record), or with `None` that nothing of it is in execution now — it
    /// came back from execution to wait on a question. A call settled by
    /// whoever never heard from it — a stopped or interrupted turn's
    /// [`settle_started_tool_calls`](Self::settle_started_tool_calls) — then
    /// says what it was running as, if anything. A settled call is left as
    /// it is.
    async fn record_tool_call_handover(
        &self,
        id: Uuid,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), StorageError>;

    /// Record what a started call had reached when its turn's cancellation
    /// cut it off — how far its execution got, how long it ran, and what it
    /// was handed to execution as — leaving it unsettled: whoever ends the
    /// turn settles it as that ending settles every started call, and a
    /// cancelled settlement keeps this execution. A settled call is left as
    /// it is.
    async fn record_cut_off_tool_call(
        &self,
        id: Uuid,
        execution: swage_protocol::client::conversation::ToolExecution,
        duration_ms: i64,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), StorageError>;

    /// Fetch all tool calls for a turn, ordered by position ascending.
    async fn list_tool_calls_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ToolCallRecord>, StorageError>;

    /// Settle every started (unsettled) tool call of a turn.
    ///
    /// A started row is a call the model selected whose outcome was never
    /// written. The caller supplies the result and status that describe why
    /// the outcome is absent; history replays that explanation to the model.
    /// Returns how many rows were settled.
    async fn settle_started_tool_calls(
        &self,
        turn_id: Uuid,
        result: &str,
        status: &str,
    ) -> Result<usize, StorageError> {
        let mut settled = 0;
        for record in self.list_tool_calls_by_turn(turn_id).await? {
            if self
                .settle_started_tool_call(record, result, status)
                .await?
                .is_some()
            {
                settled += 1;
            }
        }
        Ok(settled)
    }

    /// Settle `record` as [`settle_started_tool_calls`](Self::settle_started_tool_calls)
    /// settles each started call, when it has not settled. Returns the call
    /// as settled, or `None` where it had already settled.
    async fn settle_started_tool_call(
        &self,
        record: ToolCallRecord,
        result: &str,
        status: &str,
    ) -> Result<Option<ToolCallRecord>, StorageError> {
        if record.status.is_some() {
            return Ok(None);
        }
        let (model_result, execution) = started_call_settled_record(
            record.turn_id,
            &record.call_id,
            record.id,
            record.execution,
            result,
            status,
        );
        self.update_tool_call_result(
            record.id,
            result,
            &model_result,
            status,
            record.duration_ms.unwrap_or(0),
            false,
            None,
            execution,
            record.admitted_as.clone(),
        )
        .await?;
        Ok(Some(ToolCallRecord {
            result: Some(result.to_owned()),
            model_result: Some(model_result),
            status: Some(status.to_owned()),
            execution,
            ..record
        }))
    }
}

/// The model-facing result and the execution a started call records when it
/// is settled with `result` and `status`: a cancelled call keeps any
/// execution it had already reported, and otherwise records an unknown stage
/// and completion; every other settlement records no execution.
pub fn started_call_settled_record(
    turn_id: Uuid,
    call_id: &str,
    record_id: Uuid,
    execution: Option<swage_protocol::client::conversation::ToolExecution>,
    result: &str,
    status: &str,
) -> (
    String,
    Option<swage_protocol::client::conversation::ToolExecution>,
) {
    let model_result = swage_core::compact_tool_result_for_model_with_reference(
        result,
        true,
        swage_core::tool_result_reference(&turn_id.to_string(), call_id, Some(record_id)),
    );
    let execution = (status == CANCELLED_TOOL_STATUS).then(|| {
        execution.unwrap_or(swage_protocol::client::conversation::ToolExecution {
            outcome: swage_protocol::client::conversation::ToolOutcome::Cancelled,
            stage: swage_protocol::client::conversation::ToolExecutionStage::Unknown,
            completion: swage_protocol::client::conversation::ToolCompletion::Unknown,
        })
    });
    (model_result, execution)
}

/// Status for a started call with no recorded result when its turn is interrupted.
pub const INTERRUPTED_TOOL_STATUS: &str = "interrupted";

/// Result a started tool call settles with when its result was not recorded.
pub const INTERRUPTED_TOOL_RESULT: &str =
    "tool call did not report a result; its outcome is unknown";

/// Status for a started call whose turn was stopped while it ran.
pub const CANCELLED_TOOL_STATUS: &str = "cancelled";

/// Result a started tool call settles with when its turn was stopped; the
/// call's dispatch was dropped. Completion certainty is recorded separately;
/// dropping a future does not establish that external effects stopped.
pub const CANCELLED_TOOL_RESULT: &str = "tool call was cancelled when its turn was stopped";

/// The result a call cut short before it returned settles with: `settlement`,
/// which says why it has no result of its own, then what the call had
/// reported doing by then, where it reported anything.
pub fn cut_short_result(settlement: &str, progress: Option<&str>) -> String {
    match progress
        .map(str::trim)
        .filter(|account| !account.is_empty())
    {
        Some(account) => format!("{settlement}. What it had done by then: {account}"),
        None => settlement.to_owned(),
    }
}

/// How a started call settles when its turn's dispatch was cut off: a
/// shutdown records the turn interrupted before it wakes the token a Stop
/// uses, so a call it cut off is interrupted with its turn, and any other
/// wake is a stop, which cancels the call.
pub async fn cut_short_settlement<S: TurnStore + ?Sized>(
    storage: &S,
    turn_id: Uuid,
) -> (&'static str, &'static str) {
    let interrupted = storage
        .get_turn(turn_id)
        .await
        .is_ok_and(|turn| turn.is_some_and(|turn| turn.state == TurnState::Interrupted));
    started_call_settlement(if interrupted {
        &TurnState::Interrupted
    } else {
        &TurnState::Cancelled
    })
}

/// Status for a call that ran but whose result could not be recorded.
pub const TOOL_RESULT_UNAVAILABLE_STATUS: &str = "result_unavailable";

/// Result replayed when a completed turn has a call with no recorded result.
pub const TOOL_RESULT_UNAVAILABLE: &str = "tool call ran, but its result could not be recorded";

/// The result and status a started call that never reported settles with
/// once its turn has ended in `state`: a completed turn's call ran without
/// its result being recorded, a stopped turn's call was cancelled with it,
/// and any other ending cut the call off with its outcome unknown.
pub fn started_call_settlement(state: &TurnState) -> (&'static str, &'static str) {
    match state {
        TurnState::Completed => (TOOL_RESULT_UNAVAILABLE, TOOL_RESULT_UNAVAILABLE_STATUS),
        TurnState::Cancelled => (CANCELLED_TOOL_RESULT, CANCELLED_TOOL_STATUS),
        _ => (INTERRUPTED_TOOL_RESULT, INTERRUPTED_TOOL_STATUS),
    }
}

/// Store for context assembly report snapshots.
///
/// One snapshot per turn — stores the serialised JSON of an `AssemblyReport`
/// produced by the context assembly engine. Using raw JSON avoids coupling the
/// storage layer to the `AssemblyReport` type.
#[async_trait]
pub trait ContextSnapshotStore: Send + Sync {
    /// All of a thread's summaries and accounts, earliest first.
    async fn conversation_stretches(
        &self,
        _thread_id: Uuid,
    ) -> Result<Vec<ConversationStretch>, StorageError> {
        Ok(Vec::new())
    }

    /// Append the next stretch without replacing an earlier summary.
    async fn save_stretch(&self, _stretch: ConversationStretch) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed(
            "This store cannot save conversation summaries".into(),
        ))
    }

    /// Complete a stretch whose account was still missing. A recorded
    /// account stays as it was at that point in the conversation.
    async fn save_stretch_account(
        &self,
        _thread_id: Uuid,
        _sequence: usize,
        _account: String,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed(
            "This store cannot save conversation accounts".into(),
        ))
    }

    /// Persist an assembly report for `turn_id`. Replaces any existing entry.
    async fn store_snapshot(&self, turn_id: Uuid, report_json: &str) -> Result<(), StorageError>;
    /// Persist a first turn's assembly report and, where its session still
    /// has no model, make `model_key` the session's model: both are written
    /// or neither, so a conversation's model is never set without the
    /// record of the turn that chose it. Answers whether the model was set.
    async fn store_snapshot_pinning_model(
        &self,
        turn_id: Uuid,
        report_json: &str,
        session_id: Uuid,
        model_key: String,
    ) -> Result<bool, StorageError>;
    /// Bring the report stored for `turn_id` up to date with what has changed
    /// of it, or begin it where the update has its base. The cost is that of
    /// the changes, however long the report has grown.
    async fn update_snapshot(
        &self,
        turn_id: Uuid,
        update: crate::ReportUpdate,
    ) -> Result<(), StorageError> {
        let mut report = match self.get_snapshot(turn_id).await? {
            Some(stored) => serde_json::from_str(&stored)
                .map_err(|error| StorageError::QueryFailed(error.to_string()))?,
            None if update.base.is_some() => serde_json::json!({}),
            None => {
                return Err(StorageError::NotFound {
                    entity: "context snapshot".into(),
                    id: turn_id.to_string(),
                });
            }
        };
        update.apply(&mut report);
        self.store_snapshot(turn_id, &report.to_string()).await
    }
    /// Fetch the raw report JSON for `turn_id`. Returns `None` if no snapshot
    /// was stored for that turn.
    async fn get_snapshot(&self, turn_id: Uuid) -> Result<Option<String>, StorageError>;
    /// Read just the skills carried by these turns, without returning the
    /// provider requests and responses in each snapshot.
    async fn loaded_skills(
        &self,
        turns: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<String>>, StorageError> {
        #[derive(serde::Deserialize)]
        struct Skills {
            loaded_skills: Vec<String>,
        }
        let mut loaded = std::collections::HashMap::new();
        for &id in turns {
            if let Some(snapshot) = self.get_snapshot(id).await?
                && let Ok(skills) = serde_json::from_str::<Skills>(&snapshot)
            {
                loaded.insert(id, skills.loaded_skills);
            }
        }
        Ok(loaded)
    }
    /// List recent context snapshots for a topic, newest first.
    async fn list_snapshots_by_topic(
        &self,
        topic_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ContextSnapshotRecord>, StorageError>;
}

/// Store for thread CRUD operations.
///
/// Threads scope a single agent's execution within a session. Each agent
/// invocation gets its own thread; the thread's state machine tracks whether
/// the agent is currently active.
#[async_trait]
pub trait ThreadStore: Send + Sync {
    /// Persist a new thread. Returns the stored record with its assigned id.
    async fn create(&self, thread: NewThread) -> Result<Thread, StorageError>;

    /// Fetch a thread by id. Returns `None` if not found.
    async fn get(&self, id: Uuid) -> Result<Option<Thread>, StorageError>;

    /// List all threads for a session ordered by created_at ascending.
    async fn list_by_session(&self, session_id: Uuid) -> Result<Vec<Thread>, StorageError>;

    /// When each thread of a session last had something happen on it: its
    /// making, a message recorded on it, or a turn of its own starting or
    /// ending, whichever is latest. A branch's copies of its parent's
    /// messages and turns keep the times they were first recorded at, so a
    /// branch nothing has been said on dates from its making.
    async fn latest_activity_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<(Uuid, chrono::DateTime<chrono::Utc>)>, StorageError>;

    /// List all threads owned by an agent, ordered by created_at ascending.
    async fn list_threads_by_agent_id(&self, agent_id: &str) -> Result<Vec<Thread>, StorageError>;

    /// Transition a thread to a new state.
    ///
    /// Implementations must fetch the current state and reject invalid
    /// transitions with `StorageError::ConstraintViolation`. Returns
    /// `StorageError::NotFound` if `id` is unknown.
    async fn update_state(&self, id: Uuid, state: ThreadState) -> Result<(), StorageError>;

    /// The conversation a maker's program keeps of this thread, when one
    /// does.
    async fn get_program_conversation(
        &self,
        _id: Uuid,
    ) -> Result<Option<crate::model::ProgramConversation>, StorageError> {
        Ok(None)
    }

    /// Replace what is known of the conversation a maker's program keeps of
    /// this thread.
    async fn set_program_conversation(
        &self,
        _id: Uuid,
        _conversation: Option<&crate::model::ProgramConversation>,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Delete a thread. Returns `true` if it existed and was removed.
    async fn delete(&self, id: Uuid) -> Result<bool, StorageError>;

    /// Create a branch from `parent_thread_id` at `branched_from_message_id`,
    /// with no turn of the source still writing its ending.
    async fn create_branch(
        &self,
        parent_thread_id: Uuid,
        branched_from_message_id: Uuid,
        before: bool,
    ) -> Result<ThreadBranch, StorageError> {
        self.create_branch_beside(
            parent_thread_id,
            branched_from_message_id,
            before,
            None,
            None,
        )
        .await
    }

    /// Create a branch from `parent_thread_id` at `branched_from_message_id`.
    ///
    /// `unsettled_turn` names a turn that still holds its conversation: its
    /// ending, recorded or not, may yet be missing the account of why it
    /// ended, so the branch copies it as work up to the cut and not as an
    /// ended turn. `made_by` is the agent the branch's record names, where
    /// one made it.
    async fn create_branch_beside(
        &self,
        parent_thread_id: Uuid,
        branched_from_message_id: Uuid,
        before: bool,
        unsettled_turn: Option<Uuid>,
        made_by: Option<ActingAgent>,
    ) -> Result<ThreadBranch, StorageError>;

    /// List branch lineage rows for a session ordered by creation time.
    async fn list_branches_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ThreadBranch>, StorageError>;

    /// Fetch the branch lineage row for a child thread, if it is a branch.
    async fn get_branch(&self, child_thread_id: Uuid)
    -> Result<Option<ThreadBranch>, StorageError>;
}

/// The install's choices of which skills are switched on.
#[async_trait]
pub trait SkillSwitchStore: Send + Sync {
    /// Every skill a person has switched on or off, by name.
    async fn list_skill_switches(&self) -> Result<Vec<SkillSwitchRecord>, StorageError>;

    /// Switch `skill_name` on or off for the install, writing `event`, which
    /// records the change, in the same transaction.
    async fn set_skill_switch(
        &self,
        skill_name: &str,
        switched_on: bool,
        event: NewAuditEvent,
    ) -> Result<SkillSwitchRecord, StorageError>;
}

/// Store for what each conversation's requests open with, ahead of the
/// conversation itself.
#[async_trait]
pub trait TurnOpeningStore: Send + Sync {
    /// Record what a turn is about to open with or tell, replacing an
    /// earlier record of the same turn. `definitions` are the tools'
    /// definitions an opening names, by digest; one already held is left.
    async fn record_turn_opening(
        &self,
        record: TurnOpeningRecord,
        definitions: Vec<(String, serde_json::Value)>,
    ) -> Result<(), StorageError>;

    /// The thread's records in the order its turns were written, from the
    /// latest that holds an opening on. Empty where none does.
    async fn standing_turn_openings(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<TurnOpeningRecord>, StorageError>;

    /// The definitions held under `digests`; one that is not held is absent.
    async fn sent_tool_definitions(
        &self,
        digests: &[String],
    ) -> Result<std::collections::HashMap<String, serde_json::Value>, StorageError>;
}

/// Store for per-session skill activation state.
///
/// Tracks which skills are currently active for a session. State survives
/// client disconnections and gateway restarts because it is persisted in
/// the `active_skills` table, which cascades on session delete.
#[async_trait]
pub trait SkillActivationStore: Send + Sync {
    /// Mark a skill as active for a session. Idempotent — calling this for
    /// an already-active skill is a no-op (INSERT OR IGNORE).
    async fn activate_skill(&self, session_id: Uuid, skill_name: &str) -> Result<(), StorageError>;

    /// Remove a skill from the active set.
    ///
    /// Returns `true` if the skill was active and has been removed, or `false`
    /// if the skill was not in the active set (nothing to remove).
    async fn deactivate_skill(
        &self,
        session_id: Uuid,
        skill_name: &str,
    ) -> Result<bool, StorageError>;

    /// List all skills currently active for a session, ordered by activation
    /// time ascending (the order in which they were activated).
    async fn list_active_skills(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ActiveSkillRecord>, StorageError>;

    /// Remove all active skills for a session in one operation.
    ///
    /// Used when resetting or closing a session without deleting it.
    async fn clear_active_skills(&self, session_id: Uuid) -> Result<(), StorageError>;
}

/// Store for installed plugins: their revisions and where each is enabled.
///
/// The package files live under the install root; these rows are the record
/// of what was installed, when, from where, and which revision serves. A
/// reinstall is a new revision, never an edit of the last.
#[async_trait]
pub trait PluginStore: Send + Sync {
    /// Record an installed revision as the plugin's active one; the plugin's
    /// earlier revisions become inactive in the same write. A revision number
    /// already recorded for the plugin is refused. Commit the install audit
    /// event with the revision. If the install chooses an enablement scope,
    /// commit that decision and its audit event in the same transaction.
    async fn record_plugin_revision(
        &self,
        revision: NewPluginRevision,
        enable: swage_protocol::client::plugin::PluginInstallEnablement,
        session_id: Option<Uuid>,
    ) -> Result<PluginRevisionRecord, StorageError>;

    /// Every recorded revision of every plugin, by name then revision.
    async fn list_plugin_revisions(&self) -> Result<Vec<PluginRevisionRecord>, StorageError>;

    /// Archive the installed package at its latest revision and clear its
    /// live configuration in the same transaction as the removal event,
    /// which names the surface (`source`) and the session that removed it.
    async fn remove_plugin(
        &self,
        name: &str,
        revision: u32,
        source: &str,
        session_id: Option<Uuid>,
    ) -> Result<(), StorageError>;

    /// Set whether `plugin_name` is enabled for the install (`topic_id`
    /// absent) or for one topic. Record the prior and new decisions with the write.
    async fn set_plugin_enablement(
        &self,
        plugin_name: &str,
        topic_id: Option<Uuid>,
        enabled: bool,
        session_id: Option<Uuid>,
    ) -> Result<PluginEnablementRecord, StorageError>;

    /// Every enablement row, by plugin name.
    async fn list_plugin_enablement(&self) -> Result<Vec<PluginEnablementRecord>, StorageError>;

    /// The grants on serving revisions, including bindings to secrets that
    /// have since been revoked in the inventory.
    async fn list_plugin_secret_grants(&self) -> Result<Vec<PluginSecretGrant>, StorageError>;

    /// Change the grant and record its old and new IDs in one transaction,
    /// with who changed it. An agent's grant is refused unless the secret is
    /// one an agent stored in Swage or the person's store. Check as the grant
    /// is written. A person's grant of what an agent had granted makes
    /// the grant the person's.
    async fn set_plugin_secret_grant(
        &self,
        declaration: &PluginSecretDeclaration,
        secret_id: Option<Uuid>,
        maker: SecretChangeMaker<'_>,
    ) -> Result<PluginSecretGrantChange, StorageError>;

    /// Find the reference only while this revision and grant can serve it.
    async fn plugin_secret_reference(
        &self,
        declaration: &PluginSecretDeclaration,
        session_id: Option<Uuid>,
    ) -> Result<Option<String>, StorageError>;

    /// Record release only if the resolved secret and the grant are still current.
    async fn record_plugin_secret_delivery(
        &self,
        declaration: &PluginSecretDeclaration,
        secret: &SecretRecord,
        event: NewAuditEvent,
    ) -> Result<bool, StorageError>;

    /// Replace or remove a section's saved values and commit its audit event
    /// in the same transaction. An absent target addresses the defaults.
    async fn save_plugin_settings(
        &self,
        plugin_name: &str,
        section: &str,
        target: Option<(&str, &str)>,
        revision: u32,
        values: Option<serde_json::Value>,
        event: NewAuditEvent,
    ) -> Result<(), StorageError>;

    /// Discard overrides whose keys are absent from this dimension's catalogue.
    async fn prune_plugin_settings(
        &self,
        dimension: &str,
        keys: Vec<String>,
    ) -> Result<(), StorageError>;

    /// Every saved settings section of every plugin, by plugin then section.
    async fn list_plugin_settings(&self) -> Result<Vec<PluginSettingsRecord>, StorageError>;
}

/// The turn graph's revisions: recorded in order, one active at a time.
#[async_trait]
pub trait TurnGraphStore: Send + Sync {
    /// Record a revision as proposed, with its activation as decided, and
    /// `event` recording the change in the same transaction: where the
    /// event cannot be written, neither is the revision.
    async fn record_turn_graph_revision(
        &self,
        revision: NewTurnGraphRevision,
        event: Option<NewAuditEvent>,
    ) -> Result<TurnGraphRevisionRecord, StorageError>;
    /// Every revision, oldest first.
    async fn list_turn_graph_revisions(&self)
    -> Result<Vec<TurnGraphRevisionRecord>, StorageError>;
    /// Make `revision` the active one: the revision active before becomes
    /// superseded, and `event` is written, in one transaction.
    async fn activate_turn_graph_revision(
        &self,
        revision: u32,
        event: NewAuditEvent,
    ) -> Result<(), StorageError>;
}

/// Store for human-in-the-loop approval requests.
///
/// Each approval request is created when an agent turn hits an approval gate
/// (tool dispatch or hook). The turn is suspended in
/// `TurnState::AwaitingApproval` until the request reaches a terminal state
/// (Approved / Rejected / Expired).
#[async_trait]
pub trait ApprovalStore: Send + Sync {
    /// Persist a new approval request under an id of its own; see
    /// [`Self::create_approval_as`].
    ///
    /// For a question nothing in the process waits on. One that something
    /// does wait on takes `create_approval_as`, so that the wait is
    /// registered before anyone can read the question.
    async fn create_approval(
        &self,
        approval: NewApprovalRequest,
    ) -> Result<ApprovalRequest, StorageError> {
        self.create_approval_as(Uuid::new_v4(), approval).await
    }

    /// Persist a new approval request under `id`, with `state = Pending` and
    /// no `decided_at`. Returns the stored record. It can be read, and so
    /// answered, from the moment it is stored: before this returns.
    async fn create_approval_as(
        &self,
        id: Uuid,
        approval: NewApprovalRequest,
    ) -> Result<ApprovalRequest, StorageError>;

    /// Persist a reopened copy of `from_approval_id`, carrying forward its
    /// unmasked call digest when one was stored so a call containing a masked
    /// secret still matches on retry. If the source was an upgraded masked
    /// row with no digest, one-time scope is stripped; returns `None` if no
    /// answer scope remains to offer.
    async fn reopen_approval_carrying_digest(
        &self,
        approval: NewApprovalRequest,
        _from_approval_id: Uuid,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        if approval.offered.is_empty() {
            return Ok(None);
        }
        self.create_approval(approval).await.map(Some)
    }

    /// Fetch a single approval request by id. Returns `None` if not found.
    async fn get_approval(&self, id: Uuid) -> Result<Option<ApprovalRequest>, StorageError>;

    /// Reconcile a session-owned question with its stored deadline for a
    /// pending view or a timer wake. An answer checks again inside the
    /// transaction that applies it.
    async fn refresh_session_question(
        &self,
        session_id: Uuid,
        id: Uuid,
    ) -> Result<crate::model::SessionQuestionResult<()>, StorageError>;

    /// Settle a session question and apply its authorised changes together, if in time.
    async fn decide_session_question(
        &self,
        session_id: Uuid,
        id: Uuid,
        decision: crate::model::SessionQuestionDecision,
    ) -> Result<crate::model::SessionQuestionResult<()>, StorageError>;

    /// List all pending approval requests for a specific agent.
    ///
    /// Used by the agent runtime to check which of its own turns are
    /// suspended. Ordered by `created_at` ascending.
    async fn list_pending_by_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<ApprovalRequest>, StorageError>;

    /// List pending approval requests scoped to a specific session.
    ///
    /// Joins through turns → threads → session to return only approvals whose
    /// turn belongs to the given session. Used by the WebSocket handler to
    /// re-emit approvals without leaking cross-session data.
    async fn list_pending_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ApprovalRequest>, StorageError>;

    /// Every question the session was asked, settled or not, the latest first.
    async fn list_session_approvals(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ApprovalRequest>, StorageError>;

    /// List all pending approval requests across all agents.
    ///
    /// Used during startup recovery and by the gateway to re-emit pending
    /// approvals to newly connected clients.
    async fn list_all_pending(&self) -> Result<Vec<ApprovalRequest>, StorageError>;
    /// List all approval requests across all states.
    async fn list_approvals(&self) -> Result<Vec<ApprovalRequest>, StorageError>;

    /// Transition an approval request from Pending to `state`.
    ///
    /// Sets `decision_reason` and `decided_at` atomically. Returns `true` if
    /// the update succeeded (the request was in Pending state), or `false` if
    /// the request was already in a terminal state (concurrent decision). Only
    /// non-Pending → terminal transitions are valid.
    async fn update_approval_state(
        &self,
        id: Uuid,
        state: ApprovalState,
        reason: Option<&str>,
    ) -> Result<bool, StorageError>;

    /// The settled questions of sessions whose answer nothing has followed
    /// yet, the oldest first: the work is still to be told, or a change to be
    /// put back. Settling a question leaves it here until
    /// [`Self::followed_up`] says that it is done.
    async fn questions_to_follow_up(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
        Ok(Vec::new())
    }

    /// Clear only the decision that was followed. False means it was
    /// no longer due, for example because the person allowed it after all.
    async fn followed_up(&self, _id: Uuid, _decision: ApprovalState) -> Result<bool, StorageError> {
        Ok(true)
    }

    /// Put `question` in the place of `replaced`, open questions named with
    /// the session each belongs to, which end unanswered for `reason`. `None`
    /// changes nothing: one of the earlier ones had been settled.
    async fn replace_session_questions(
        &self,
        _replaced: Vec<(Uuid, Uuid)>,
        _reason: &str,
        _question: NewApprovalRequest,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        Err(StorageError::QueryFailed(
            "replacing a question is unsupported".into(),
        ))
    }

    /// Every value an agent changed that nobody has settled. An allowing
    /// answer ([`Self::decide_session_question`]) takes away the rows of its
    /// question as it is stored.
    async fn unsettled_changes(&self) -> Result<Vec<crate::model::UnsettledChange>, StorageError> {
        Ok(Vec::new())
    }

    /// Make the rows of [`Self::unsettled_changes`] what `edit` says, with
    /// its questions, in one write. `false` changes nothing: the rows are no
    /// longer as they were `read`.
    async fn replace_unsettled_changes(
        &self,
        _read: Vec<crate::model::UnsettledChange>,
        _edit: crate::model::UnsettledChangesEdit,
    ) -> Result<bool, StorageError> {
        Err(StorageError::QueryFailed(
            "keeping unsettled changes is unsupported".into(),
        ))
    }

    /// Close an open question of `session_id`'s that asks for nothing any
    /// more, for `reason`. Nothing follows from it. Returns whether it was
    /// open.
    async fn withdraw_session_question(
        &self,
        _session_id: Uuid,
        _id: Uuid,
        _reason: &str,
    ) -> Result<bool, StorageError> {
        Err(StorageError::QueryFailed(
            "withdrawing a question is unsupported".into(),
        ))
    }

    /// Leave a pending question that a turn asked to the session: the turn no
    /// longer waits on it, and an answer allows the work once it is taken up
    /// again. Returns the question as it now stands, or `None` where it is
    /// settled already or was no turn's.
    async fn leave_question_waiting(
        &self,
        id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<ApprovalRequest>, StorageError>;

    /// Allow a question that was refused, or that ended with no answer. What
    /// asked has gone on without it, so the answer is `session_id`'s to use
    /// once ([`Self::use_answer`]), with each of `remember` kept beyond that. Returns
    /// `false` where the question is not one of those.
    async fn allow_after_all(
        &self,
        id: Uuid,
        session_id: Uuid,
        scope: swage_protocol::client::question::AnswerScope,
        alternative: Option<u32>,
        remember: Vec<RememberedAnswer>,
    ) -> Result<bool, StorageError>;

    /// Spend the one-time permission that starts this turn. The gateway
    /// supplies the id of the answer admitted as the turn's only input.
    async fn use_answer_for_resumption(
        &self,
        id: Uuid,
        session_id: Uuid,
        turn_id: Uuid,
    ) -> Result<Option<swage_protocol::client::resource::Resource>, StorageError>;

    /// Take up the oldest yes the person gave to `asked` in one of
    /// `sessions` while nothing was waiting on it, so that it allows this one
    /// time and no other. `call` is the call that asks, by tool and
    /// arguments, and `also_opens` what its question would say a yes opens
    /// beside ([`ApprovalRequest::allows_once`]). The audit trail keeps
    /// which work took it, the first of `sessions` in `turn_id`.
    async fn use_answer(
        &self,
        sessions: Vec<Uuid>,
        turn_id: Option<Uuid>,
        schedule_id: Option<Uuid>,
        asked: swage_protocol::client::question::QuestionSubject,
        call: Option<(String, serde_json::Value)>,
        also_opens: Vec<AlsoOpens>,
    ) -> Result<Option<ApprovalRequest>, StorageError> {
        self.use_answer_for_change(
            sessions,
            turn_id,
            schedule_id,
            asked,
            call,
            also_opens,
            None,
        )
        .await
    }

    /// Like [`Self::use_answer`], also requiring the stored question's
    /// inspected change digest (for definition-tool limits changes) to match
    /// `expected_change_digest`.
    #[allow(clippy::too_many_arguments)]
    async fn use_answer_for_change(
        &self,
        sessions: Vec<Uuid>,
        turn_id: Option<Uuid>,
        schedule_id: Option<Uuid>,
        asked: swage_protocol::client::question::QuestionSubject,
        call: Option<(String, serde_json::Value)>,
        also_opens: Vec<AlsoOpens>,
        expected_change_digest: Option<String>,
    ) -> Result<Option<ApprovalRequest>, StorageError>;

    /// The short speakable chat code assigned to `id`, if one was recorded.
    async fn chat_code_of(&self, _id: Uuid) -> Result<Option<u64>, StorageError> {
        Ok(None)
    }

    /// Like [`Self::decide_session_question`], also recording the chat
    /// and consuming its reply in the decision transaction.
    async fn decide_session_question_discarding(
        &self,
        session_id: Uuid,
        id: Uuid,
        decision: crate::model::SessionQuestionDecision,
        _answer_source: Option<crate::model::ChatAnswerSource>,
    ) -> Result<crate::model::SessionQuestionResult<()>, StorageError> {
        self.decide_session_question(session_id, id, decision).await
    }

    /// Like [`Self::update_approval_state`], also recording the chat
    /// and consuming its reply in the decision transaction.
    async fn update_approval_state_discarding(
        &self,
        id: Uuid,
        state: ApprovalState,
        reason: Option<&str>,
        _answer_source: Option<crate::model::ChatAnswerSource>,
    ) -> Result<bool, StorageError> {
        self.update_approval_state(id, state, reason).await
    }

    /// Like [`Self::approve_and_remember`], also recording the chat
    /// and consuming its reply in the decision transaction.
    #[allow(clippy::too_many_arguments)]
    async fn approve_and_remember_discarding(
        &self,
        id: Uuid,
        reason: Option<&str>,
        alternative: Option<u32>,
        answer: swage_protocol::client::question::RememberedAnswer,
        login: Option<(Uuid, u32)>,
        _answer_source: Option<crate::model::ChatAnswerSource>,
    ) -> Result<Option<bool>, StorageError> {
        self.approve_and_remember(id, reason, alternative, answer, login)
            .await
    }

    /// Record that `approval_id` was delivered to (or left uncertain on) the
    /// linked chat identified by `(integration, account, conversation)`,
    /// keeping the timing and exact message IDs of a multipart send.
    #[allow(clippy::too_many_arguments)]
    async fn record_chat_delivery_parts(
        &self,
        approval_id: Uuid,
        integration: &str,
        account: &str,
        conversation: &str,
        _started_at: chrono::DateTime<chrono::Utc>,
        sent_at: chrono::DateTime<chrono::Utc>,
        status: crate::model::ChatDeliveryStatus,
        external_message_ids: Vec<i64>,
    ) -> Result<(), StorageError> {
        self.record_chat_delivery_outcome(
            approval_id,
            integration,
            account,
            conversation,
            sent_at,
            status,
            external_message_ids.last().copied(),
        )
        .await
    }

    /// Record that `approval_id` was delivered to (or left uncertain on) the
    /// linked chat identified by `(integration, account, conversation)`.
    async fn record_chat_delivery_outcome(
        &self,
        approval_id: Uuid,
        integration: &str,
        account: &str,
        conversation: &str,
        sent_at: chrono::DateTime<chrono::Utc>,
        _status: crate::model::ChatDeliveryStatus,
        _external_message_id: Option<i64>,
    ) -> Result<(), StorageError> {
        self.record_chat_delivery(approval_id, integration, account, conversation, sent_at)
            .await
    }

    async fn record_chat_delivery(
        &self,
        _approval_id: Uuid,
        _integration: &str,
        _account: &str,
        _conversation: &str,
        _sent_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Remember exactly which part is going out before handing it to the chat.
    async fn expect_question_part(
        &self,
        _id: Uuid,
        _chat: &crate::model::PendingChannelOrigin,
        _digest: [u8; 48],
        _last: bool,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed(
            "Cannot track question delivery".into(),
        ))
    }

    /// Accept a receipt once, whether from the send or from a native reply
    /// that carries the original message. Only the last part completes delivery.
    async fn confirm_question_part(
        &self,
        _chat: &crate::model::PendingChannelOrigin,
        _digest: [u8; 48],
        _message_id: i64,
    ) -> Result<(), StorageError> {
        Err(StorageError::QueryFailed(
            "Cannot confirm question delivery".into(),
        ))
    }

    /// Remove a provisional chat delivery row after a clean pre-send failure
    /// where nothing reached the chat.
    async fn remove_chat_delivery(
        &self,
        _approval_id: Uuid,
        _integration: &str,
        _account: &str,
        _conversation: &str,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Every question delivery recorded for the linked chat identified by
    /// `(integration, account, conversation)`, including delivery status and
    /// external message IDs.
    async fn chat_delivery_records_for(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Vec<crate::model::ChatQuestionDelivery>, StorageError> {
        let rows = self
            .chat_deliveries_for(integration, account, conversation)
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(question, chat_code, sent_at)| crate::model::ChatQuestionDelivery {
                    question,
                    chat_code,
                    started_at: sent_at,
                    sent_at,
                    status: crate::model::ChatDeliveryStatus::Delivered,
                    external_message_ids: Vec::new(),
                    answered_here: false,
                },
            )
            .collect())
    }

    /// Every question that was actually sent to the linked chat identified by
    /// `(integration, account, conversation)`, together with its short chat
    /// code and the time it was sent there.
    async fn chat_deliveries_for(
        &self,
        _integration: &str,
        _account: &str,
        _conversation: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<u64>, chrono::DateTime<chrono::Utc>)>, StorageError>
    {
        Ok(Vec::new())
    }

    /// The questions left with a session whose yes the person has not ended:
    /// their work has still to take it up once ([`Self::use_answer`]), or has
    /// done and may give it back ([`Self::give_back_answers`]).
    async fn answers_not_ended(&self) -> Result<Vec<ApprovalRequest>, StorageError>;

    /// End each yes given to the questions `ids`, so that no work takes it up,
    /// nor gives it back to be taken up again.
    async fn end_answers(&self, ids: Vec<Uuid>) -> Result<(), StorageError>;

    /// Give back answers taken with [`Self::use_answer`] for a call that then
    /// did not run, to be used when it does. One the person has ended since
    /// stays used.
    async fn give_back_answers(&self, _ids: Vec<Uuid>) -> Result<(), StorageError> {
        Ok(())
    }

    /// Move when a pending question's time runs out: `None` while its clock
    /// stands still. A question already decided keeps the one it had.
    async fn set_approval_deadline(
        &self,
        id: Uuid,
        timeout_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), StorageError>;

    /// Record each question `turn_id` asked that is still pending as expired
    /// for `reason`, and record the Stop at `at` in the same write. When
    /// `hold_queue` is `true`, messages queued in the turn's conversation
    /// before `at` wait for the person's next one; pass `false` when the Stop
    /// is to run a replacement message right away or stops a task that had not
    /// claimed its conversation.
    async fn record_turn_stop(
        &self,
        turn_id: Uuid,
        reason: &str,
        at: chrono::DateTime<chrono::Utc>,
        hold_queue: bool,
    ) -> Result<u64, StorageError>;

    /// Record each question `turn_id` asked that is still pending as expired
    /// for `reason`. A question already answered or expired keeps its
    /// decision and reason. Returns how many questions were recorded.
    ///
    /// The Stop itself is recorded in the same write, so that work the turn
    /// left waiting stays stopped even where the turn's own ending was
    /// already being written.
    async fn record_turn_questions_stopped(
        &self,
        turn_id: Uuid,
        reason: &str,
    ) -> Result<u64, StorageError> {
        self.record_turn_stop(turn_id, reason, chrono::Utc::now(), true)
            .await
    }

    /// Mark as Expired any pending approval whose parent turn no longer exists.
    ///
    /// Called during startup recovery to handle the case where an agent was
    /// killed with approvals in flight. Returns the number of rows updated.
    async fn cleanup_orphaned_approvals(&self) -> Result<u64, StorageError>;

    /// Keep an allowing answer that was asked to be remembered, with the
    /// question it was given to. This is the one place a remembered answer
    /// is kept, whatever kind of question it answers and whoever gave it.
    /// Remembering an answer that is already kept returns the kept one; the
    /// same answer leaving other work out (`RememberedAnswer::leaves_out`)
    /// is another answer, kept beside it.
    async fn remember_answer(
        &self,
        answer: RememberedAnswer,
        approval_id: Option<Uuid>,
    ) -> Result<StoredRememberedAnswer, StorageError> {
        self.remember_answer_if_current(answer, approval_id, None)
            .await
    }

    /// A mark made since a login question was answered ends that answer
    /// even if it was still being written. Check in the same transaction.
    async fn remember_answer_if_current(
        &self,
        answer: RememberedAnswer,
        approval_id: Option<Uuid>,
        login: Option<(Uuid, u32)>,
    ) -> Result<StoredRememberedAnswer, StorageError>;

    /// Approve the question `id` where it still waits, and keep its answer,
    /// in one write. `None` says that it no longer waited. `Some(false)`
    /// says that it is approved and nothing is kept, since the login it is
    /// about was marked or stopped being usable after the answer was given.
    async fn approve_and_remember(
        &self,
        id: Uuid,
        reason: Option<&str>,
        alternative: Option<u32>,
        answer: RememberedAnswer,
        login: Option<(Uuid, u32)>,
    ) -> Result<Option<bool>, StorageError>;

    /// Every answer remembered for a question asked at `place`: those
    /// remembered for its session, its topic, its schedule, its task and its
    /// agent, and for every session, whatever work each leaves out. The store cannot tell whose work a
    /// question is, so a caller asks each answer whether it applies to the
    /// asking work and covers the question (`RememberedAnswer::covers`).
    async fn remembered_answers(
        &self,
        place: QuestionPlace,
    ) -> Result<Vec<StoredRememberedAnswer>, StorageError>;

    /// Every answer the install remembers, wherever it applies, oldest
    /// first: the list a person reads to forget one.
    async fn every_remembered_answer(&self) -> Result<Vec<StoredRememberedAnswer>, StorageError>;

    /// Stop remembering an answer, so that what it allowed is asked about
    /// again, recording the surface (`source`) and the session that forgot
    /// it, where an agent did (`made_in`). Returns the deleted answer so
    /// callers can refresh its scope.
    async fn forget_answer(
        &self,
        id: Uuid,
        source: &str,
        forgotten_by: Option<ActingAgent>,
    ) -> Result<Option<RememberedAnswer>, StorageError>;
}

/// Persistent mailbox for inter-agent messages.
///
/// Follows actor-model semantics: messages are store-and-forward for durable
/// kinds (Delegate, Result, Cancel, Shutdown) and at-most-once for Notify.
/// Status transitions are atomic — only one transition from Pending to a
/// terminal state succeeds.
#[async_trait]
pub trait AgentMessageStore: Send + Sync {
    /// Persist a new agent message with status = Pending.
    async fn create_agent_message(
        &self,
        msg: NewAgentMessage,
    ) -> Result<AgentMessage, StorageError>;

    /// Retrieve a single message by ID.
    async fn get_agent_message(&self, id: Uuid) -> Result<Option<AgentMessage>, StorageError>;

    /// List all pending messages for a recipient agent, ordered by creation time.
    ///
    /// Used by the mailbox on agent instantiation to discover queued work.
    async fn list_pending_for_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<AgentMessage>, StorageError>;

    /// Atomically transition a message to a terminal status (Delivered or Failed).
    ///
    /// Returns `true` if the transition succeeded (message was Pending), `false`
    /// if the message was already in a terminal state (concurrent delivery).
    /// Sets `delivered_at` when transitioning to Delivered.
    async fn update_agent_message_status(
        &self,
        id: Uuid,
        status: swage_core::MessageStatus,
        failure_reason: Option<&str>,
    ) -> Result<bool, StorageError>;

    /// Update the payload of an existing message.
    ///
    /// Used by `DelegationExecutor` to annotate delegate messages with the
    /// child thread_id after creation, enabling scoped cancel fallback.
    async fn update_agent_message_payload(
        &self,
        id: Uuid,
        payload: serde_json::Value,
    ) -> Result<(), StorageError>;

    /// The delegate message that started a turn on the child thread
    /// `thread_id`: the newest delegate annotated with that thread and
    /// created no later than `started_by` — a named child's thread is
    /// reused across delegations, each starting its own turn after its own
    /// delegate — or none when no delegate names it.
    async fn find_delegate_for_thread(
        &self,
        thread_id: Uuid,
        started_by: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<AgentMessage>, StorageError>;

    /// List all messages sharing a correlation ID, ordered by creation time.
    ///
    /// Used to trace delegation chains (Delegate → Result/Cancel).
    async fn list_by_correlation(
        &self,
        correlation_id: Uuid,
    ) -> Result<Vec<AgentMessage>, StorageError>;

    /// Fail each pending message whose recorded deadline has arrived with
    /// reason "delivery timeout". Sweeps and restart recovery use this same
    /// transition. Returns the number of rows that changed state.
    ///
    /// A helper's result addressed to a conversation has no deadline: the
    /// conversation takes it when it can, however long Swage was closed.
    async fn expire_due_messages(&self) -> Result<u64, StorageError>;

    /// The results waiting for conversations that sent helpers off, oldest
    /// first, whichever agent they are for.
    async fn list_waiting_helper_results(&self) -> Result<Vec<AgentMessage>, StorageError>;

    /// The last result that a helper gave the thread `parent_thread_id`,
    /// waiting or not, or that had been delivered to the thread it was branched
    /// from before the message it was branched at. `helper` is its delegation's
    /// id, its session's id or the name it was given.
    async fn last_helper_result(
        &self,
        parent_thread_id: Uuid,
        helper: &str,
    ) -> Result<Option<AgentMessage>, StorageError>;

    /// Keep pending `results` for the answer of the call `tool_call_id`, which
    /// is still running. Set apart those already being sent to a program.
    /// No turn is given those held for the call. The write that records
    /// the call's success takes them out of the mailbox; where the call ends
    /// any other way, or never does, they wait as before.
    async fn give_results_in_answer(
        &self,
        tool_call_id: Uuid,
        results: Vec<crate::model::ResultInAnswer>,
    ) -> Result<crate::model::HelperDeliveries, StorageError>;

    /// The delegations sent off to work beside their conversation whose child
    /// began and that have no result, oldest first.
    async fn list_unanswered_helpers(&self) -> Result<Vec<AgentMessage>, StorageError>;

    /// How the helpers of `thread_id` have failed since the last one that got
    /// something done, or the person's last message there. One sent together
    /// with a helper that got something done is no failure, whichever of them
    /// ended first, and a helper that was stopped counts neither way.
    async fn helper_failures_in_a_row(
        &self,
        thread_id: Uuid,
    ) -> Result<crate::model::HelperFailures, StorageError>;
}

/// Durable schedule and run storage.
#[async_trait]
pub trait ScheduleStore: Send + Sync {
    async fn create_schedule(&self, schedule: NewSchedule) -> Result<Schedule, StorageError>;

    async fn get_schedule(&self, id: Uuid) -> Result<Option<Schedule>, StorageError>;

    async fn list_schedules(&self) -> Result<Vec<Schedule>, StorageError>;

    async fn list_due_schedules(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Schedule>, StorageError>;

    async fn update_schedule(
        &self,
        id: Uuid,
        update: UpdateSchedule,
    ) -> Result<Schedule, StorageError>;

    async fn delete_schedule(&self, id: Uuid) -> Result<bool, StorageError>;

    /// Delete `id` only if its stored `updated_at` still equals
    /// `expected_updated_at`; otherwise fail with [`StorageError::Superseded`].
    async fn delete_schedule_at_revision(
        &self,
        id: Uuid,
        expected_updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StorageError> {
        let Some(current) = self.get_schedule(id).await? else {
            return Ok(false);
        };
        if current.updated_at != expected_updated_at {
            return Err(StorageError::Superseded {
                entity: "schedule".into(),
            });
        }
        self.delete_schedule(id).await
    }

    /// Spend a due occurrence and record its pending run or overlap skip in
    /// one write. A stale snapshot leaves both the clock and history alone.
    async fn claim_due_schedule(
        &self,
        id: Uuid,
        expected_updated_at: DateTime<Utc>,
        now: DateTime<Utc>,
        next: Option<DateTime<Utc>>,
    ) -> Result<ScheduleRun, StorageError>;

    async fn create_schedule_run(&self, run: NewScheduleRun) -> Result<ScheduleRun, StorageError>;

    async fn get_schedule_run(&self, id: Uuid) -> Result<Option<ScheduleRun>, StorageError>;

    /// The schedule whose run has the turn that is under way in the session.
    /// None where the turn is somebody else's, such as one begun while a
    /// run's output is still being sent, or takes the runs of two schedules
    /// at once: neither may use what the other was allowed.
    async fn schedule_at_work(&self, session_id: Uuid) -> Result<Option<Uuid>, StorageError>;

    /// The runs whose briefs the turn carried out.
    async fn schedule_runs_of_turn(&self, turn_id: Uuid) -> Result<Vec<ScheduleRun>, StorageError>;

    async fn list_schedule_runs(&self, schedule_id: Uuid)
    -> Result<Vec<ScheduleRun>, StorageError>;

    /// The schedule's script as its most recent run to have started one ran
    /// it.
    async fn latest_script_run(
        &self,
        schedule_id: Uuid,
    ) -> Result<Option<ScriptRun>, StorageError> {
        let runs = self.list_schedule_runs(schedule_id).await?;
        Ok(runs.into_iter().rev().find_map(|run| run.script))
    }

    async fn update_schedule_run(
        &self,
        id: Uuid,
        update: ScheduleRunUpdate,
    ) -> Result<(), StorageError>;

    /// A topic definition this schedule used was deleted. A global
    /// namesake cannot stand in for it.
    async fn requires_topic_agent(&self, id: Uuid) -> Result<bool, StorageError>;

    /// Whether this problem has already been reported since it began.
    async fn schedule_trouble_told(
        &self,
        id: Uuid,
        trouble: ScheduleTrouble,
    ) -> Result<bool, StorageError>;

    /// Associate a notice with its run before attempting delivery, and keep
    /// why the run failed, `reason`, for a run cut off before it could end.
    async fn begin_schedule_notice(
        &self,
        run_id: Uuid,
        trouble: ScheduleTrouble,
        reason: &str,
    ) -> Result<(), StorageError>;

    /// Record that `trouble` is over, so that word is sent if it begins
    /// again. Another trouble told since is left.
    async fn clear_schedule_trouble_told(
        &self,
        id: Uuid,
        trouble: ScheduleTrouble,
    ) -> Result<(), StorageError>;

    /// Reap terminal schedule-run rows outside the configured local history
    /// window. Pending and running rows are always retained.
    async fn prune_schedule_runs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        max_age: std::time::Duration,
        max_per_schedule: u32,
    ) -> Result<u64, StorageError>;

    /// Fail every pending/running run — startup repair after an unclean
    /// shutdown orphaned them.
    async fn recover_incomplete_schedule_runs(
        &self,
        error_message: &str,
    ) -> Result<u64, StorageError>;
}

/// Durable queue for inbound external-channel messages.
#[async_trait]
pub trait ChannelQueueStore: Send + Sync {
    async fn ingest_channel_inbound(
        &self,
        messages: Vec<NewChannelInboundMessage>,
        cursor_integration: &str,
        cursor_account: &str,
        cursor: &str,
    ) -> Result<usize, StorageError>;

    /// Commit inbound messages, link commands, and the poll cursor in one
    /// transaction. Returns `(messages_inserted, link_commands_inserted)`.
    async fn ingest_channel_inbound_with_link_commands(
        &self,
        messages: Vec<NewChannelInboundMessage>,
        link_commands: Vec<NewPendingChannelLinkCommand>,
        cursor_integration: &str,
        cursor_account: &str,
        cursor: &str,
    ) -> Result<(usize, usize), StorageError>;

    async fn list_pending_link_commands(
        &self,
        integration: &str,
    ) -> Result<Vec<PendingChannelLinkCommand>, StorageError>;

    async fn mark_pending_link_command_invalid(
        &self,
        id: Uuid,
        audit: NewAuditEvent,
    ) -> Result<bool, StorageError>;

    async fn begin_pending_link_reply(&self, id: Uuid) -> Result<bool, StorageError>;

    async fn reset_pending_link_reply(&self, id: Uuid) -> Result<(), StorageError>;

    async fn finish_pending_link_command(
        &self,
        id: Uuid,
        audit: NewAuditEvent,
    ) -> Result<bool, StorageError>;

    async fn get_channel_cursor(
        &self,
        integration: &str,
        account: &str,
    ) -> Result<Option<String>, StorageError>;

    /// Pending inbox rows not yet transferred, in global arrival order.
    async fn list_pending_channel_messages(
        &self,
    ) -> Result<Vec<ChannelInboundMessage>, StorageError>;

    async fn list_pending_channel_origins(&self)
    -> Result<Vec<PendingChannelOrigin>, StorageError>;

    async fn list_pending_by_origin(
        &self,
        origin: PendingChannelOrigin,
    ) -> Result<Vec<ChannelInboundMessage>, StorageError>;

    async fn discard_channel_messages(
        &self,
        message_ids: Vec<Uuid>,
        reason: &str,
    ) -> Result<u64, StorageError>;

    /// Every inbox row a turn presented — the channel messages it drained
    /// as its inputs — in arrival order; empty for a turn no channel started.
    async fn list_channel_messages_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ChannelInboundMessage>, StorageError>;
    /// The inbox rows with these ids, in the order they arrived.
    async fn channel_messages(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<ChannelInboundMessage>, StorageError>;
    /// Attribute presented inbox rows to `turn_id`: the failed turn a
    /// queued channel message refused at admission took, which presented
    /// it in place of the turn that drained it. Rows not presented are left
    /// alone.
    async fn present_channel_messages_on(
        &self,
        turn_id: Uuid,
        message_ids: &[Uuid],
    ) -> Result<(), StorageError>;

    /// Return the presented rows of turns a restart cut off to the inbox,
    /// so they are drained again. A turn cut off while delegating is left
    /// out: recovery resumes it with its rows on the continuation
    /// (`list_channel_messages_by_turn`), so its reply still reaches the
    /// chat, and a second presentation would run its input twice.
    async fn requeue_presented_for_inflight_turns(&self) -> Result<u64, StorageError>;
}

/// Durable saved workflow definitions and detached run state.
#[async_trait]
pub trait WorkflowStore: Send + Sync {
    /// Commit a directory and its journal result together. Return the
    /// same entry on retry, or None if the opening was refused.
    async fn open_workflow_board(
        &self,
        opening_id: Uuid,
        board: BoardDirectory,
    ) -> Result<Option<WorkflowJournalRecord>, StorageError>;
    async fn workflow_board(&self, run_id: Uuid) -> Result<Option<BoardDirectory>, StorageError>;

    /// Runs whose inputs can contain board material, including attempts
    /// that failed before creating a directory. For each, identify the
    /// journal positions that passed inputs to a child on the way to a board.
    async fn workflow_board_inputs(
        &self,
        run_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, std::collections::HashSet<u64>>, StorageError>;

    async fn board_worker(&self, session_id: Uuid) -> Result<Option<(Uuid, Uuid)>, StorageError>;
    async fn board_snapshot(&self, run_id: Uuid) -> Result<WorkflowBoard, StorageError>;
    /// Snapshot visible to `viewer` (`None` returns the full local record;
    /// `Some(member_id)` includes direct messages only for their correspondents).
    async fn board_snapshot_for(
        &self,
        run_id: Uuid,
        viewer: Option<Uuid>,
    ) -> Result<WorkflowBoard, StorageError> {
        let _ = viewer;
        self.board_snapshot(run_id).await
    }

    /// Earlier task deliveries by post id, excluding reads already in tool history.
    async fn board_prefixes(
        &self,
        run_id: Uuid,
        member_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, crate::BoardPrefix>, StorageError>;

    async fn send_board_post(
        &self,
        post: NewBoardPost,
        followers: Vec<String>,
    ) -> Result<BoardResult<BoardPublication>, StorageError>;

    /// What the workers on a run's board that are still open were opened with.
    async fn board_worker_settings(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<crate::BoardWorkerSettings>, StorageError> {
        let _ = run_id;
        Ok(Vec::new())
    }

    /// Emit `board.worker_due` wakes for idle workers with waiting addressed
    /// mail on `when_idle` boards. Returns runs whose parked wake was set.
    async fn reconsider_board_wakes(
        &self,
        run_id: Option<Uuid>,
        worker_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, StorageError> {
        let _ = (run_id, worker_id);
        Ok(Vec::new())
    }

    async fn set_board_following(
        &self,
        run_id: Uuid,
        member_id: Uuid,
        choice: BoardFollowRequest,
        source: WorkflowRunEventSource,
    ) -> Result<BoardResult<WorkflowBoard>, StorageError>;

    async fn list_unacknowledged_workflow_runs(
        &self,
        topic_id: Uuid,
        consumer: &str,
        limit: usize,
    ) -> Result<Vec<WorkflowRunRecord>, StorageError>;
    async fn acknowledge_workflow_runs(
        &self,
        topic_id: Uuid,
        consumer: &str,
        run_ids: &[Uuid],
    ) -> Result<(), StorageError>;

    async fn create_workflow_script(
        &self,
        script: NewWorkflowScript,
    ) -> Result<(WorkflowScriptRecord, WorkflowScriptVersion), StorageError>;
    async fn get_workflow_script(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkflowScriptRecord>, StorageError>;
    async fn get_workflow_script_version(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkflowScriptVersion>, StorageError>;
    /// Change a saved workflow: its row, its new version and what holds its
    /// runs, all at once. Setting `authoring_session_id` marks the row as a
    /// conversation's own work, which
    /// [`WorkflowScriptRecord::effective_delivery_grant`] reads as "this
    /// script never delivers".
    async fn update_workflow_script(
        &self,
        id: Uuid,
        update: UpdateWorkflowScript,
    ) -> Result<WorkflowScriptRecord, StorageError>;
    async fn list_workflow_scripts(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkflowScriptRecord>, StorageError>;
    async fn create_workflow_run(
        &self,
        run: NewWorkflowRun,
    ) -> Result<WorkflowRunRecord, StorageError> {
        self.create_workflow_run_for_turn(run, None).await
    }

    async fn create_workflow_run_for_turn(
        &self,
        run: NewWorkflowRun,
        turn_id: Option<Uuid>,
    ) -> Result<WorkflowRunRecord, StorageError> {
        self.record_workflow_run(run, turn_id, None).await
    }
    /// Record a run that starts, for the turn `turn_id` where one starts it,
    /// and with it `beside`, an event about the run, whose id the event is
    /// given.
    async fn record_workflow_run(
        &self,
        run: NewWorkflowRun,
        turn_id: Option<Uuid>,
        beside: Option<NewAuditEvent>,
    ) -> Result<WorkflowRunRecord, StorageError>;

    /// Undelivered notices for a thread at a turn boundary, a single run
    /// on arrival, or all threads on recovery.
    async fn pending_workflow_notices(
        &self,
        thread_id: Option<Uuid>,
        run_id: Option<Uuid>,
    ) -> Result<Vec<crate::model::WorkflowNotice>, StorageError>;

    async fn append_workflow_notice(
        &self,
        run_id: Uuid,
        message: crate::model::AppendMessage,
    ) -> Result<crate::model::Message, StorageError>;
    /// The sequences of the run's own questions whose answer its script has
    /// taken. An answer still queued, or one the script passes over, takes
    /// none.
    async fn answered_workflow_questions(&self, run_id: Uuid) -> Result<Vec<u64>, StorageError>;
    /// State, open decision count and whether the run cannot resume, for a
    /// conversation card without loading worker instructions or results.
    async fn workflow_run_standing(
        &self,
        id: Uuid,
    ) -> Result<Option<(String, u32, bool)>, StorageError>;
    /// The questions `workflow_run_standing` counts, first asked first,
    /// whichever way the script asked each.
    async fn open_workflow_questions(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<crate::model::OpenWorkflowQuestion>, StorageError>;
    /// What the run calls each piece of its workers' work that it named, by
    /// the turn that did it.
    async fn workflow_call_labels(&self, run_id: Uuid)
    -> Result<Vec<(Uuid, String)>, StorageError>;
    async fn get_workflow_run(&self, id: Uuid) -> Result<Option<WorkflowRunRecord>, StorageError>;

    /// The child run a parent's journalled `workflow()` call already started,
    /// if any — how a resumed parent finds its child instead of duplicating it.
    async fn find_child_workflow_run(
        &self,
        parent_run_id: Uuid,
        parent_seq: u64,
    ) -> Result<Option<WorkflowRunRecord>, StorageError>;
    async fn list_workflow_runs(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkflowRunRecord>, StorageError>;
    async fn update_workflow_run_state(
        &self,
        id: Uuid,
        state: &str,
        final_output: Option<serde_json::Value>,
        handover: Option<serde_json::Value>,
        error_message: Option<&str>,
    ) -> Result<(), StorageError>;
    /// Write the run's terminal account. Separate from the state update so
    /// the boot recovery path can account for a run it cannot resume without
    /// moving the run's state.
    ///
    /// A terminal row is first-write-wins. An account on a still-running row
    /// is a crash residue from the pre-terminal write and is replaceable by
    /// the resumed run's actual ending.
    async fn set_workflow_run_terminal_account(
        &self,
        id: Uuid,
        account: serde_json::Value,
    ) -> Result<(), StorageError>;
    /// Publish the outcome, account, and settled journal together.
    /// A lost state claim leaves every record untouched.
    async fn try_finalise_workflow_run(
        &self,
        id: Uuid,
        finalisation: crate::model::WorkflowRunFinalisation,
    ) -> Result<Option<Vec<WorkflowJournalRecord>>, StorageError>;
    /// A boot's interruption pass, in one transaction: every run still
    /// `running` is marked `interrupted` (the process that ran it is gone;
    /// the waker relaunches it by replay), and every run that was running
    /// or parked gets an interruption entry stamped `detected_at` — the
    /// gateway's absence over a parked wait is a fact the record shows too.
    async fn record_gateway_interruption(
        &self,
        detected_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<GatewayInterruptionCounts, StorageError>;
    /// Atomically move a run from one expected state to another. `false`
    /// means the run was no longer in `from` — the caller lost the race
    /// (a concurrent cancellation, another waker) and must not proceed.
    ///
    /// This is the one claim every run-state transition goes through, so a
    /// concurrent answer and cancellation have exactly one winner. A
    /// terminal target settles the run completely: the wake time is cleared
    /// and the completion stamped in the same write, leaving nothing for a
    /// loser to finish.
    async fn try_transition_workflow_run_state(
        &self,
        id: Uuid,
        from: &str,
        to: &str,
    ) -> Result<bool, StorageError>;
    /// Park a run on a timer, recording its deadline along with the scheduler wake time.
    async fn set_workflow_run_parked(
        &self,
        id: Uuid,
        wake_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError>;
    /// Park only if the run still runs, every decision is open and none
    /// of the events the script awaits is pending. Any one can wake it.
    async fn park_waiting_workflow_run(
        &self,
        id: Uuid,
        timer: Option<chrono::DateTime<chrono::Utc>>,
        kinds: &[String],
        holds: &[Uuid],
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, StorageError>;
    /// Accept an external event and make a parked run due in one write.
    /// With a question sequence, post only while that question is still
    /// open and has no valid answer queued. Return None when it no longer
    /// takes an answer or the run ended.
    async fn post_external_workflow_run_event(
        &self,
        event: NewWorkflowRunEvent,
        question_seq: Option<u64>,
    ) -> Result<Option<(WorkflowRunEventRecord, bool)>, StorageError>;
    /// Parked runs whose `wake_at` has arrived, oldest due first.
    async fn list_due_parked_workflow_runs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<WorkflowRunRecord>, StorageError>;
    /// All parked runs, oldest wake first, including runs not yet due.
    async fn list_parked_workflow_runs(&self) -> Result<Vec<WorkflowRunRecord>, StorageError>;
    /// Runs a crash or shutdown left interrupted, oldest first — the boot
    /// resume's work list.
    async fn list_interrupted_workflow_runs(&self) -> Result<Vec<WorkflowRunRecord>, StorageError>;
    /// Append to the run's pending-event queue. `seq` is assigned by the
    /// store, dense per run; the insert is idempotent on
    /// `journal_entry_id` — a replayed post returns its existing row.
    async fn create_workflow_run_event(
        &self,
        event: NewWorkflowRunEvent,
    ) -> Result<WorkflowRunEventRecord, StorageError>;
    /// The run's undelivered events, ordered by seq ascending.
    async fn list_pending_workflow_run_events(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowRunEventRecord>, StorageError>;
    /// All of the run's events, delivered or not, ordered by seq ascending.
    async fn list_workflow_run_events(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowRunEventRecord>, StorageError>;
    /// Stamp pending events up to and including `up_to_seq` as delivered by
    /// the wake at `delivered_wake_seq` (a journal seq). Already-delivered
    /// events are untouched, so the call is idempotent. Returns the number
    /// stamped.
    async fn mark_workflow_run_events_delivered(
        &self,
        run_id: Uuid,
        up_to_seq: u64,
        delivered_wake_seq: u64,
    ) -> Result<u64, StorageError>;
    /// Stamp one pending event as returned by an `awaitEvent` call. Other
    /// pending kinds remain available to later waits.
    async fn mark_workflow_run_event_delivered(
        &self,
        run_id: Uuid,
        event_seq: u64,
        delivered_wake_seq: u64,
    ) -> Result<bool, StorageError>;
    /// Open a decision hold. `seq` is assigned by the store, dense per run;
    /// the insert is idempotent on `journal_entry_id` — a replayed raise
    /// reads its existing hold back rather than opening a second decision.
    async fn create_workflow_run_hold(
        &self,
        hold: NewWorkflowRunHold,
    ) -> Result<WorkflowRunHoldRecord, StorageError>;
    async fn get_workflow_run_hold(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkflowRunHoldRecord>, StorageError>;
    /// All of a run's holds, answered or not, ordered by seq ascending.
    async fn list_workflow_run_holds(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowRunHoldRecord>, StorageError>;
    /// Every unanswered hold across a topic's runs, oldest first — what an
    /// agent holding the answering tool may still decide.
    async fn list_open_workflow_run_holds(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkflowRunHoldRecord>, StorageError>;
    /// Close every unanswered hold once its run has completed without using
    /// it. Closed holds remain on the run record but are no longer decisions
    /// an agent can answer.
    async fn close_open_workflow_run_holds(&self, run_id: Uuid) -> Result<u64, StorageError>;
    /// Settle a hold with an accepted verdict and, when its run is parked on
    /// that decision, make the run due in the same write.
    ///
    /// A settlement that is not the decision leaves both untouched:
    /// `settled` is `false` when another answerer won the race or the run
    /// can no longer take a verdict.
    async fn answer_workflow_run_hold(
        &self,
        id: Uuid,
        answer: WorkflowRunHoldAnswer,
    ) -> Result<WorkflowHoldSettlement, StorageError>;
    /// Record an answer refused for falling outside the accepted set, but
    /// only while the hold is open and its run can still resume. `None`
    /// means the hold or run settled first. The hold itself is untouched.
    async fn create_workflow_run_hold_rejection(
        &self,
        rejection: NewWorkflowRunHoldRejection,
    ) -> Result<Option<WorkflowRunHoldRejectionRecord>, StorageError>;
    /// A hold's refused answers, oldest first.
    async fn list_workflow_run_hold_rejections(
        &self,
        hold_id: Uuid,
    ) -> Result<Vec<WorkflowRunHoldRejectionRecord>, StorageError>;
    async fn create_workflow_journal_intent(
        &self,
        intent: NewWorkflowJournalIntent,
    ) -> Result<WorkflowJournalRecord, StorageError>;
    /// Records a command that was refused before it started as a terminal
    /// entry. Creation and settlement are one storage operation so replay can
    /// never mistake the refusal for in-flight work.
    async fn create_failed_workflow_journal_entry(
        &self,
        intent: NewWorkflowJournalIntent,
        error_message: &str,
    ) -> Result<WorkflowJournalRecord, StorageError>;
    async fn complete_workflow_journal_entry(
        &self,
        id: Uuid,
        result: serde_json::Value,
    ) -> Result<WorkflowJournalRecord, StorageError>;
    /// Persists outcome-independent metadata before an entry's terminal
    /// status is committed.
    async fn set_workflow_journal_terminal_metadata(
        &self,
        id: Uuid,
        metadata: serde_json::Value,
    ) -> Result<WorkflowJournalRecord, StorageError>;
    /// Settles an entry as `failed`, preserving the failure's own message so
    /// replay returns the recorded error instead of re-executing the call.
    async fn fail_workflow_journal_entry(
        &self,
        id: Uuid,
        error_message: &str,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        self.fail_workflow_journal_entry_with_details(id, error_message, None, None)
            .await
    }
    /// Settles the failure, request annotations and terminal metadata in one write.
    async fn fail_workflow_journal_entry_with_details(
        &self,
        id: Uuid,
        error_message: &str,
        request: Option<serde_json::Value>,
        terminal_metadata: Option<serde_json::Value>,
    ) -> Result<WorkflowJournalRecord, StorageError>;
    async fn record_workflow_call_dispatch(
        &self,
        id: Uuid,
        dispatch: serde_json::Value,
    ) -> Result<(), StorageError>;
    /// Append an attempt to the call's record before its turn starts: the
    /// attempt's cause and opening time, with no resolution yet. Returns
    /// the earlier attempts it supersedes, oldest first, so what they left
    /// outstanding can end the moment nothing can answer it any more.
    async fn open_workflow_call_attempt(
        &self,
        id: Uuid,
        attempt: serde_json::Value,
    ) -> Result<Vec<serde_json::Value>, StorageError>;
    /// Resolve the call's open attempt — the latest one with no turn — with
    /// what its turn resolved, merged over the opened record. An entry with
    /// no open attempt is an error: a turn nobody opened an attempt for
    /// must not run.
    async fn resolve_workflow_call_attempt(
        &self,
        id: Uuid,
        resolution: serde_json::Value,
    ) -> Result<(), StorageError>;
    async fn list_workflow_journal(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowJournalRecord>, StorageError>;
}

// ---------------------------------------------------------------------------
// Storage supertrait
// ---------------------------------------------------------------------------

/// Combined storage interface implemented by `SqliteStorage`.
///
/// `TopicStore` is not included — it is independently available and consumers
/// that need topic operations import it separately.
/// Surfaces: agent-run tabs on a topic assembled from module instances. The
/// database is authoritative for surface content; renderings derive from it.
#[async_trait]
pub trait ProviderRoundStore: Send + Sync {
    async fn open_provider_round(
        &self,
        turn_id: Uuid,
        round: i64,
        started_at: DateTime<Utc>,
        outcome: serde_json::Value,
    ) -> Result<ProviderRoundRecord, StorageError>;
    async fn settle_provider_round(
        &self,
        turn_id: Uuid,
        round: i64,
        completed_at: DateTime<Utc>,
        outcome: serde_json::Value,
    ) -> Result<(), StorageError>;
    async fn list_provider_rounds_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ProviderRoundRecord>, StorageError>;
    async fn interrupt_outstanding_provider_rounds(
        &self,
        turn_id: Uuid,
        outcome: serde_json::Value,
    ) -> Result<(), StorageError>;
    /// Keep what a round returned that later requests send back: its
    /// reasoning, in the order the provider returned it, which may be none,
    /// and the text its reply settled on, in place of whatever an earlier
    /// run of the same round kept. `emitted_text` is the reply text sent to
    /// views since the previous recorded round, masked as the reply is, with
    /// each passage placed in the masked text (`Some("")` when they were sent
    /// none; `None` when delivery order is unknown).
    async fn record_provider_round_reply(
        &self,
        turn_id: Uuid,
        round: i64,
        text: String,
        emitted_text: Option<String>,
        passages: Vec<crate::model::ReasoningPassage>,
        reasoning: Vec<swage_core::NativeReasoning>,
    ) -> Result<(), StorageError>;
    /// The reasoning the turn's rounds returned, by round and then in the
    /// order each round returned it.
    async fn list_provider_round_reasoning(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ProviderRoundReasoning>, StorageError>;
    /// The text each of the turn's kept rounds settled its reply on, by
    /// round.
    async fn list_provider_round_text(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ProviderRoundText>, StorageError>;
}

/// Builds the event of a module's removal from what was removed.
pub type SurfaceModuleRemovalRecord =
    Box<dyn FnOnce(&RemovedSurfaceModule) -> NewAuditEvent + Send>;

#[async_trait]
pub trait SurfaceStore: Send + Sync {
    /// Rename and audit one surface atomically, returning the displaced title.
    async fn rename_surface(
        &self,
        id: Uuid,
        title: &str,
        audit_event: NewAuditEvent,
    ) -> Result<Option<String>, StorageError>;
    async fn create_page(&self, surface: NewSurface) -> Result<Surface, StorageError>;
    async fn get_page(&self, id: Uuid) -> Result<Option<Surface>, StorageError>;
    /// A session's surfaces, oldest first — the surfaces open with it.
    async fn list_surfaces_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Surface>, StorageError>;
    async fn create_surface_module(
        &self,
        module: NewSurfaceModule,
    ) -> Result<SurfaceModule, StorageError>;
    async fn get_surface_module(&self, id: Uuid) -> Result<Option<SurfaceModule>, StorageError>;
    /// Append a module instance after the surface's last one, its position
    /// assigned under the connection lock so two appends never share one;
    /// `delivery` records the run or turn whose output it is, when one is.
    async fn append_surface_module(
        &self,
        surface_id: Uuid,
        kind: &str,
        source: &str,
        delivery: Option<ModuleDelivery>,
    ) -> Result<SurfaceModule, StorageError>;
    /// A surface's module instances in position order.
    async fn list_surface_modules(
        &self,
        surface_id: Uuid,
    ) -> Result<Vec<SurfaceModule>, StorageError>;
    /// Replace a module instance's source, provided its revision is still
    /// the one the writer read; a moved-on revision leaves the row untouched
    /// and returns it as it now stands. A landed replace advances the
    /// revision and the owning surface's updated_at. `None` when there is no
    /// such module.
    /// `delivery` names the run or turn whose output the new source is;
    /// `None` is an edit by hand, which keeps the delivery the module has.
    async fn replace_surface_module_source(
        &self,
        id: Uuid,
        expected_revision: i64,
        source: &str,
        delivery: Option<ModuleDelivery>,
    ) -> Result<Option<ModuleSourceReplacement>, StorageError>;
    /// Remove a module instance and the notes hung on it, closing the gap in
    /// the surface's positions, and write `record`'s event of it in the same
    /// transaction. `None` when there is no such module.
    async fn remove_surface_module(
        &self,
        id: Uuid,
        record: SurfaceModuleRemovalRecord,
    ) -> Result<Option<RemovedSurfaceModule>, StorageError>;
    /// Put a removed module back on its surface as it was, notes and all,
    /// from the last `surface_module_deleted` event of it, and write `audit`
    /// in the same transaction. A module that is on the surface is returned
    /// as it stands, with nothing written. `None` when no record holds it
    /// whole.
    async fn restore_surface_module(
        &self,
        surface_id: Uuid,
        module_id: Uuid,
        audit: NewAuditEvent,
    ) -> Result<Option<SurfaceModule>, StorageError>;
    /// Place a module instance at `position` among its surface's modules —
    /// 0 first, anything past the end last — renumbering the rest
    /// contiguously. Returns the surface's modules in their new order;
    /// `None` when there is no such module.
    async fn move_surface_module(
        &self,
        id: Uuid,
        position: i32,
    ) -> Result<Option<Vec<SurfaceModule>>, StorageError>;
    /// Save a surface to the library: the entry and every module it keeps
    /// and their audit event land in one transaction. The generated entry id
    /// replaces `audit.entity_id` before the event is inserted.
    async fn create_library_entry(
        &self,
        entry: NewLibraryEntry,
        modules: Vec<NewLibraryEntryModule>,
        audit: NewAuditEvent,
    ) -> Result<LibraryEntry, StorageError>;
    async fn get_library_entry(&self, id: Uuid) -> Result<Option<LibraryEntry>, StorageError>;
    /// The whole library, newest first. Callers narrow by tag; the catalogue
    /// is small and the narrowing is a client-side filter over names,
    /// descriptions and tags, never over module content.
    async fn list_library_entries(&self) -> Result<Vec<LibraryEntry>, StorageError>;
    /// An entry's module rows in position order.
    async fn list_library_entry_modules(
        &self,
        entry_id: Uuid,
    ) -> Result<Vec<LibraryEntryModule>, StorageError>;
    /// Change a library entry's name, description or tags, and record the
    /// change, in one transaction. What the entry had and what it has now
    /// are both settled here, from the one read the transaction makes, so
    /// that two changes arriving together each leave a true record: the
    /// name, description and tags it now has are written to
    /// `audit.metadata` under those names, and the ones it had under
    /// `prior`. The summary ends with the resulting name.
    /// Where the entry already has everything asked for, nothing
    /// is written or recorded. `None` when there is no such entry.
    async fn update_library_entry(
        &self,
        id: Uuid,
        change: LibraryEntryChange,
        audit: NewAuditEvent,
    ) -> Result<Option<LibraryEntryUpdate>, StorageError>;
    /// Delete a library entry and its modules. Surfaces seeded from it keep
    /// their rows and their recorded origin. Returns true if it existed.
    async fn delete_library_entry(&self, id: Uuid) -> Result<bool, StorageError>;
    /// Add a library entry to a session: a new surface seeded from the
    /// entry's modules, its origin recorded on the surface. `seeding` decides
    /// whether the saved content comes over or only the shape. The surface
    /// row and its seeded modules land in one write.
    async fn create_surface_from_library(
        &self,
        surface: NewSurface,
        entry_id: Uuid,
        seeding: LibrarySeeding,
    ) -> Result<Surface, StorageError>;
    /// The library entries a topic opens in each of its new sessions, in the
    /// order they were designated.
    async fn list_topic_default_entries(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<LibraryEntry>, StorageError>;
    /// Designate a library entry as one of a topic's defaults. Idempotent.
    async fn add_topic_default_entry(
        &self,
        topic_id: Uuid,
        entry_id: Uuid,
    ) -> Result<(), StorageError>;
    /// Withdraw a library entry from a topic's defaults. Returns true if it
    /// was a default.
    async fn remove_topic_default_entry(
        &self,
        topic_id: Uuid,
        entry_id: Uuid,
    ) -> Result<bool, StorageError>;
}

/// Annotations on a surface's modules: the notes a user and an agent both hang
/// on the same module rather than describing a location to each other.
///
/// Anchoring is at module grain — an annotation names the module it is about,
/// or none for a note on the surface as a whole. Rows carry current truth only;
/// a superseded body survives in the audit trail, not in a version row.
#[async_trait]
pub trait SurfaceAnnotationStore: Send + Sync {
    /// Resolve and audit a note and stamp its surface atomically. False if already resolved or absent.
    async fn resolve_surface_annotation(
        &self,
        id: Uuid,
        audit_event: NewAuditEvent,
    ) -> Result<bool, StorageError>;
    async fn create_surface_annotation(
        &self,
        annotation: NewSurfaceAnnotation,
    ) -> Result<SurfaceAnnotation, StorageError>;
    async fn get_surface_annotation(
        &self,
        id: Uuid,
    ) -> Result<Option<SurfaceAnnotation>, StorageError>;
    /// Every annotation on a surface, oldest first. Each anchors one module.
    async fn list_surface_annotations(
        &self,
        surface_id: Uuid,
    ) -> Result<Vec<SurfaceAnnotation>, StorageError>;
    /// Replace an annotation's body and tags together: the note as its author
    /// now states it, with no version row left behind.
    async fn update_surface_annotation(
        &self,
        id: Uuid,
        body: &str,
        tags: &[String],
        edited_by: &str,
    ) -> Result<(), StorageError>;
    /// Delete an annotation, advance its surface timestamp and record the
    /// removed note in the audit event, all in one transaction. `false`
    /// means another writer removed it first, so no event was written.
    async fn delete_surface_annotation_with_audit(
        &self,
        id: Uuid,
        audit_event: NewAuditEvent,
    ) -> Result<bool, StorageError>;
    /// Put a removed note back on its module as it was, from the last
    /// `surface_annotation_deleted` event of it, and write `audit` in the
    /// same transaction. A note that is there is returned as it stands, with
    /// nothing written. `None` when no record holds it whole, or its module
    /// is no longer on the surface.
    async fn restore_surface_annotation(
        &self,
        surface_id: Uuid,
        annotation_id: Uuid,
        audit: NewAuditEvent,
    ) -> Result<Option<SurfaceAnnotation>, StorageError>;
}

pub trait Storage:
    SessionStore
    + WorkspaceAttachmentStore
    + AttachmentStore
    + BackgroundJobStore
    + MaterialStore
    + DeviceStore
    + ChannelLinkStore
    + DeliveryStore
    + AuditStore
    + TurnQueueStore
    + AgentDefinitionStore
    + TaskDefinitionStore
    + SessionVariableStore
    + ObservationStore
    + CurationAssertionStore
    + CitationStore
    + OrientationCardStore
    + SecretStore
    + ThreadStore
    + TurnStore
    + MessageStore
    + ToolCallStore
    + ContextSnapshotStore
    + TurnOpeningStore
    + SkillActivationStore
    + SkillSwitchStore
    + ApprovalStore
    + AgentMessageStore
    + ScheduleStore
    + ChannelQueueStore
    + WorkflowStore
    + ProviderRoundStore
    + SurfaceStore
    + SurfaceAnnotationStore
    + PluginStore
    + TurnGraphStore
    + Send
    + Sync
{
}

/// Blanket implementation so any type satisfying all sub-traits gets Storage for free.
impl<T> Storage for T where
    T: SessionStore
        + WorkspaceAttachmentStore
        + AttachmentStore
        + BackgroundJobStore
        + MaterialStore
        + DeviceStore
        + ChannelLinkStore
        + DeliveryStore
        + AuditStore
        + TurnQueueStore
        + AgentDefinitionStore
        + TaskDefinitionStore
        + SessionVariableStore
        + ObservationStore
        + CurationAssertionStore
        + CitationStore
        + OrientationCardStore
        + SecretStore
        + ThreadStore
        + TurnStore
        + MessageStore
        + ToolCallStore
        + ContextSnapshotStore
        + TurnOpeningStore
        + SkillActivationStore
        + SkillSwitchStore
        + ApprovalStore
        + AgentMessageStore
        + ScheduleStore
        + ChannelQueueStore
        + WorkflowStore
        + ProviderRoundStore
        + SurfaceStore
        + SurfaceAnnotationStore
        + PluginStore
        + TurnGraphStore
        + Send
        + Sync
{
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NewToolCall, ToolCallRecord};
    use crate::store::ContextSnapshotStore;

    /// Compile-time check: a type implementing all sub-traits satisfies Storage.
    ///
    /// This struct exists only to verify the trait bounds compile correctly.
    /// It panics if any method is actually called.
    struct StubStorage;

    #[async_trait]
    impl TopicStore for StubStorage {
        async fn create(&self, _: NewTopic) -> Result<Topic, StorageError> {
            unimplemented!()
        }
        async fn get(&self, _: Uuid) -> Result<Option<Topic>, StorageError> {
            unimplemented!()
        }
        async fn get_by_name(&self, _: &str) -> Result<Option<Topic>, StorageError> {
            unimplemented!()
        }
        async fn general_scope(&self) -> Result<Topic, StorageError> {
            unimplemented!()
        }
        async fn list_all(&self) -> Result<Vec<Topic>, StorageError> {
            unimplemented!()
        }
        async fn list_scopes(&self) -> Result<Vec<Topic>, StorageError> {
            unimplemented!()
        }
        async fn get_by_slug(&self, _: &str) -> Result<Option<Topic>, StorageError> {
            unimplemented!()
        }
        async fn update(
            &self,
            _: Uuid,
            _: Option<String>,
            _: Option<String>,
            _: Option<TopicSlug>,
            _: Option<TopicTags>,
        ) -> Result<Topic, StorageError> {
            unimplemented!()
        }
        async fn check_deletable(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn delete(&self, _: Uuid) -> Result<TopicDeletion, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SessionStore for StubStorage {
        async fn create_session_with_runtime(
            &self,
            _: NewSession,
            _: SessionRuntime,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn create_conversation_session(
            &self,
            _: NewSession,
            _: Option<String>,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn get_session(&self, _: Uuid) -> Result<Option<Session>, StorageError> {
            unimplemented!()
        }
        async fn list_by_topic(&self, _: Uuid) -> Result<Vec<Session>, StorageError> {
            unimplemented!()
        }
        async fn list_sessions_by_agent_id(&self, _: &str) -> Result<Vec<Session>, StorageError> {
            unimplemented!()
        }
        async fn list_sessions_set_going_by(&self, _: Uuid) -> Result<Vec<Session>, StorageError> {
            unimplemented!()
        }
        async fn delete_session(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn update_activity(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_recent_sessions(
            &self,
            _: SessionListing,
        ) -> Result<Vec<SessionActivity>, StorageError> {
            unimplemented!()
        }
        async fn get_session_activity(
            &self,
            _: Uuid,
        ) -> Result<Option<SessionActivity>, StorageError> {
            unimplemented!()
        }
        async fn archive_inactive_sessions(
            &self,
            _: chrono::DateTime<chrono::Utc>,
            _: &[Uuid],
        ) -> Result<Vec<Uuid>, StorageError> {
            unimplemented!()
        }
        async fn unarchive_session(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn set_session_metadata(
            &self,
            _: Uuid,
            _: Option<serde_json::Value>,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn set_session_metadata_key(
            &self,
            _: Uuid,
            _: &str,
            _: serde_json::Value,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn clear_session_metadata_key(
            &self,
            _: Uuid,
            _: &str,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn set_session_active_workspace(
            &self,
            _: Uuid,
            _: Option<Uuid>,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn set_session_permission_preset(
            &self,
            _: Uuid,
            _: swage_protocol::client::permission::PermissionChoice,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn initialise_session_permission_preset(
            &self,
            _: Uuid,
            _: swage_protocol::client::permission::PermissionChoice,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn set_session_selected_model(
            &self,
            _: Uuid,
            _: Option<String>,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn change_session_model(
            &self,
            _: Uuid,
            _: Option<String>,
            _: Vec<(&'static str, Option<serde_json::Value>)>,
            _: Vec<NewAuditEvent>,
        ) -> Result<Session, StorageError> {
            unimplemented!()
        }
        async fn find_session_by_channel_origin(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<Session>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl DeviceStore for StubStorage {
        async fn upsert_device(
            &self,
            _: NewDeviceRegistration,
        ) -> Result<DeviceRegistration, StorageError> {
            unimplemented!()
        }
        async fn list_devices(&self) -> Result<Vec<DeviceRegistration>, StorageError> {
            unimplemented!()
        }
        async fn set_device_capabilities(
            &self,
            _: &str,
            _: Vec<String>,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn delete_device(&self, _: &str) -> Result<bool, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ChannelLinkStore for StubStorage {
        async fn save_channel_link_code(
            &self,
            _: crate::model::ChannelLinkCode,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_channel_link_codes(
            &self,
        ) -> Result<Vec<crate::model::ChannelLinkCode>, StorageError> {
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
            _: NewAuditEvent,
        ) -> Result<Option<ChannelLink>, StorageError> {
            unimplemented!()
        }

        async fn upsert_channel_link(
            &self,
            _: NewChannelLink,
        ) -> Result<ChannelLink, StorageError> {
            unimplemented!()
        }
        async fn get_channel_link(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<ChannelLink>, StorageError> {
            unimplemented!()
        }
        async fn list_channel_links(&self) -> Result<Vec<ChannelLink>, StorageError> {
            unimplemented!()
        }
        async fn delete_channel_link(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl DeliveryStore for StubStorage {
        async fn pending_chat_turns(&self) -> Result<Vec<PendingChatTurn>, StorageError> {
            unimplemented!()
        }
        async fn discarded_chat_inputs(&self) -> Result<Vec<DiscardedChatInput>, StorageError> {
            unimplemented!()
        }
        async fn prepare_chat_deliveries(
            &self,
            _: ReplySource,
            _: &[ChatDelivery],
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn pending_chat_deliveries(&self) -> Result<Vec<ChatDelivery>, StorageError> {
            unimplemented!()
        }
        async fn begin_chat_delivery(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn reset_chat_delivery(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn settle_chat_delivery(
            &self,
            _: Uuid,
            _: &str,
            _: Option<String>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn create_delivery_record(
            &self,
            _: NewDeliveryRecord,
        ) -> Result<DeliveryRecord, StorageError> {
            unimplemented!()
        }
        async fn begin_schedule_deliveries(
            &self,
            _: NewScheduleDeliveries,
        ) -> Result<Vec<ScheduleDelivery>, StorageError> {
            unimplemented!()
        }
        async fn record_schedule_progress(
            &self,
            _: &ScheduleDelivery,
            _: bool,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn settle_schedule_delivery(
            &self,
            _: &ScheduleDelivery,
            _: Option<crate::store::DeliveryProblem>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn channel_delivery_summaries(
            &self,
        ) -> Result<Vec<crate::store::ChannelDeliverySummary>, StorageError> {
            unimplemented!()
        }
        async fn list_delivery_records(&self) -> Result<Vec<DeliveryRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_delivery_records_by_session(
            &self,
            _: Uuid,
        ) -> Result<Vec<DeliveryRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_run_deliveries(
            &self,
            _: Uuid,
        ) -> Result<Vec<ScheduleDelivery>, StorageError> {
            unimplemented!()
        }
        async fn list_schedule_deliveries(
            &self,
            _: Uuid,
        ) -> Result<Vec<ScheduleDelivery>, StorageError> {
            unimplemented!()
        }
        async fn list_latest_schedule_deliveries(
            &self,
            _: Uuid,
        ) -> Result<Vec<ScheduleDelivery>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ChannelQueueStore for StubStorage {
        async fn ingest_channel_inbound(
            &self,
            _: Vec<NewChannelInboundMessage>,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<usize, StorageError> {
            unimplemented!()
        }

        async fn ingest_channel_inbound_with_link_commands(
            &self,
            _: Vec<NewChannelInboundMessage>,
            _: Vec<NewPendingChannelLinkCommand>,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(usize, usize), StorageError> {
            unimplemented!()
        }

        async fn list_pending_link_commands(
            &self,
            _: &str,
        ) -> Result<Vec<PendingChannelLinkCommand>, StorageError> {
            unimplemented!()
        }

        async fn mark_pending_link_command_invalid(
            &self,
            _: Uuid,
            _: NewAuditEvent,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }

        async fn begin_pending_link_reply(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }

        async fn reset_pending_link_reply(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }

        async fn finish_pending_link_command(
            &self,
            _: Uuid,
            _: NewAuditEvent,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }

        async fn get_channel_cursor(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<String>, StorageError> {
            unimplemented!()
        }

        async fn list_pending_channel_messages(
            &self,
        ) -> Result<Vec<ChannelInboundMessage>, StorageError> {
            unimplemented!()
        }

        async fn list_pending_channel_origins(
            &self,
        ) -> Result<Vec<PendingChannelOrigin>, StorageError> {
            unimplemented!()
        }

        async fn list_pending_by_origin(
            &self,
            _: PendingChannelOrigin,
        ) -> Result<Vec<ChannelInboundMessage>, StorageError> {
            unimplemented!()
        }

        async fn discard_channel_messages(
            &self,
            _: Vec<Uuid>,
            _: &str,
        ) -> Result<u64, StorageError> {
            unimplemented!()
        }

        async fn list_channel_messages_by_turn(
            &self,
            _: Uuid,
        ) -> Result<Vec<ChannelInboundMessage>, StorageError> {
            unimplemented!()
        }
        async fn channel_messages(
            &self,
            _: &[Uuid],
        ) -> Result<Vec<ChannelInboundMessage>, StorageError> {
            unimplemented!()
        }
        async fn present_channel_messages_on(
            &self,
            _: Uuid,
            _: &[Uuid],
        ) -> Result<(), StorageError> {
            unimplemented!()
        }

        async fn requeue_presented_for_inflight_turns(&self) -> Result<u64, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl AuditStore for StubStorage {
        async fn create_audit_event(&self, _: NewAuditEvent) -> Result<AuditEvent, StorageError> {
            unimplemented!()
        }
        async fn create_audit_events(
            &self,
            _: Vec<NewAuditEvent>,
        ) -> Result<Vec<AuditEvent>, StorageError> {
            unimplemented!()
        }
        async fn list_audit_events(&self) -> Result<Vec<AuditEvent>, StorageError> {
            unimplemented!()
        }
        async fn list_audit_events_by_session(
            &self,
            _: Uuid,
        ) -> Result<Vec<AuditEvent>, StorageError> {
            unimplemented!()
        }
        async fn list_audit_events_filtered(
            &self,
            _: AuditEventFilter,
        ) -> Result<Vec<AuditEvent>, StorageError> {
            unimplemented!()
        }
        async fn record_model_call(
            &self,
            _: NewAuditEvent,
            _: NewModelCall,
            _: Option<PromptCacheObservation>,
            _: Vec<NewAuditEvent>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_calls_of_unsettled_turns(&self) -> Result<Vec<NewModelCall>, StorageError> {
            unimplemented!()
        }
        async fn list_model_calls(
            &self,
            _: ModelCallFilter,
        ) -> Result<ModelCallPage, StorageError> {
            unimplemented!()
        }
        async fn list_program_turn_calls(
            &self,
            _: Vec<Uuid>,
        ) -> Result<Vec<ProgramTurnCalls>, StorageError> {
            unimplemented!()
        }
        async fn record_prompt_cache_observation(
            &self,
            _: PromptCacheObservation,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_prompt_cache_observations(
            &self,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<Vec<PromptCacheObservation>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl AgentDefinitionStore for StubStorage {
        async fn upsert_agent_definition(
            &self,
            _: NewAgentDefinition,
        ) -> Result<AgentDefinition, StorageError> {
            unimplemented!()
        }

        async fn resolve_agent_definition(
            &self,
            _: &str,
            _: Uuid,
        ) -> Result<Option<AgentDefinition>, StorageError> {
            unimplemented!()
        }

        async fn list_agent_definitions(
            &self,
            _: Option<Uuid>,
        ) -> Result<Vec<AgentDefinition>, StorageError> {
            unimplemented!()
        }

        async fn delete_agent_definition(
            &self,
            _: &str,
            _: Option<Uuid>,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl TaskDefinitionStore for StubStorage {
        async fn upsert_task_definition(
            &self,
            _: NewTaskDefinition,
        ) -> Result<TaskDefinition, StorageError> {
            unimplemented!()
        }
        async fn get_task_definition(
            &self,
            _: &str,
        ) -> Result<Option<TaskDefinition>, StorageError> {
            unimplemented!()
        }
        async fn list_task_definitions(&self) -> Result<Vec<TaskDefinition>, StorageError> {
            unimplemented!()
        }
        async fn delete_task_definition(&self, _: &str) -> Result<bool, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl TurnQueueStore for StubStorage {
        async fn enqueue_turn_inputs(
            &self,
            _: Vec<NewQueuedTurnInput>,
        ) -> Result<Vec<QueuedTurnInput>, StorageError> {
            unimplemented!()
        }
        async fn enqueue_turn_input(
            &self,
            _: NewQueuedTurnInput,
        ) -> Result<QueuedTurnInput, StorageError> {
            unimplemented!()
        }
        async fn enqueue_delegation_continuation(
            &self,
            _: Uuid,
            _: &str,
            _: NewQueuedTurnInput,
        ) -> Result<QueuedTurnInput, StorageError> {
            unimplemented!()
        }
        async fn work_stopped(
            &self,
            _: &crate::model::QueuedTurnOptions,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn end_stopped_turn(&self, _: Uuid, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn record_conversation_stopped(
            &self,
            _: Uuid,
            _: &str,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn take_stopped_continuations(
            &self,
        ) -> Result<Vec<crate::model::StoppedContinuation>, StorageError> {
            unimplemented!()
        }
        async fn queued_api_request(
            &self,
            _: Uuid,
        ) -> Result<Option<crate::model::QueuedApiRequest>, StorageError> {
            unimplemented!()
        }
        async fn list_queued_turn_inputs(
            &self,
            _: Uuid,
        ) -> Result<Vec<QueuedTurnInput>, StorageError> {
            unimplemented!()
        }
        async fn drain_queued_turn_inputs(
            &self,
            _: Uuid,
            _: &str,
        ) -> Result<Option<DrainedTurnQueue>, StorageError> {
            unimplemented!()
        }
        async fn turn_input_accounts(
            &self,
            _: Uuid,
        ) -> Result<Vec<crate::turn_input_account::TurnInputAccount>, StorageError> {
            unimplemented!()
        }
        async fn sessions_with_queue_to_run(&self) -> Result<Vec<Uuid>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SessionVariableStore for StubStorage {
        async fn set_session_variable(
            &self,
            _: Uuid,
            _: &str,
            _: &str,
        ) -> Result<SessionVariable, StorageError> {
            unimplemented!()
        }
        async fn list_session_variables(
            &self,
            _: Uuid,
        ) -> Result<Vec<SessionVariable>, StorageError> {
            unimplemented!()
        }
        async fn delete_session_variable(&self, _: Uuid, _: &str) -> Result<bool, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ObservationStore for StubStorage {
        async fn record_observation(
            &self,
            _: NewSourceObservation,
        ) -> Result<SourceObservation, StorageError> {
            unimplemented!()
        }

        async fn get_observation(
            &self,
            _: Uuid,
        ) -> Result<Option<SourceObservation>, StorageError> {
            unimplemented!()
        }

        async fn list_observations_by_topic(
            &self,
            _: Uuid,
        ) -> Result<Vec<SourceObservation>, StorageError> {
            unimplemented!()
        }

        async fn list_source_captures_by_scopes(
            &self,
            _: Uuid,
            _: Vec<String>,
        ) -> Result<Vec<SourceCapture>, StorageError> {
            unimplemented!()
        }

        async fn add_extraction(
            &self,
            _: Uuid,
            _: String,
            _: String,
        ) -> Result<ExtractionDerivation, StorageError> {
            unimplemented!()
        }

        async fn get_extraction(
            &self,
            _: Uuid,
            _: u32,
        ) -> Result<Option<ExtractionDerivation>, StorageError> {
            unimplemented!()
        }

        async fn latest_extraction(
            &self,
            _: Uuid,
        ) -> Result<Option<ExtractionDerivation>, StorageError> {
            unimplemented!()
        }

        async fn search_extractions(
            &self,
            _: Uuid,
            _: &str,
            _: usize,
        ) -> Result<Vec<KnowledgeSearchHit>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl CurationAssertionStore for StubStorage {
        async fn add_curation_assertion(
            &self,
            _: NewCurationAssertion,
        ) -> Result<CurationAssertion, StorageError> {
            unimplemented!()
        }

        async fn effective_curation_by_topic(
            &self,
            _: Uuid,
        ) -> Result<Vec<CurationAssertion>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl CitationStore for StubStorage {
        async fn add_citation(
            &self,
            _: NewKnowledgeCitation,
        ) -> Result<KnowledgeCitation, StorageError> {
            unimplemented!()
        }

        async fn get_citation(&self, _: Uuid) -> Result<Option<KnowledgeCitation>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl OrientationCardStore for StubStorage {
        async fn create_orientation_card(
            &self,
            _: NewOrientationCard,
            _: Option<Uuid>,
        ) -> Result<OrientationCard, StorageError> {
            unimplemented!()
        }
        async fn find_orientation_cards(
            &self,
            _: Uuid,
            _: Option<&str>,
            _: usize,
        ) -> Result<Vec<OrientationCard>, StorageError> {
            unimplemented!()
        }
        async fn supersede_orientation_card(
            &self,
            _: Uuid,
            _: Uuid,
            _: Uuid,
            _: String,
            _: Option<Uuid>,
        ) -> Result<OrientationCardLifecycle, StorageError> {
            unimplemented!()
        }
        async fn retire_orientation_card(
            &self,
            _: Uuid,
            _: Uuid,
            _: String,
            _: Option<Uuid>,
        ) -> Result<OrientationCardLifecycle, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SecretStore for StubStorage {
        async fn record_password_store_notice(
            &self,
            _: Uuid,
            _: SecretProblem,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn password_store_notices(&self) -> Result<Vec<(Uuid, SecretProblem)>, StorageError> {
            unimplemented!()
        }
        async fn clear_password_store_notice(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        fn registered_secret_values(&self) -> swage_core::RegisteredSecretValues {
            swage_core::RegisteredSecretValues::default()
        }

        async fn stored_keys_among(
            &self,
            _: Vec<String>,
        ) -> Result<std::collections::HashSet<String>, StorageError> {
            unimplemented!()
        }

        async fn create_secret_answering(
            &self,
            _: NewSecretRecord,
            _: LoginAnswer,
        ) -> Result<Option<SecretRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_secrets(&self) -> Result<Vec<SecretRecord>, StorageError> {
            unimplemented!()
        }
        async fn get_secret(&self, _: Uuid) -> Result<Option<SecretRecord>, StorageError> {
            unimplemented!()
        }
        async fn rotate_secret(
            &self,
            _: Uuid,
            _: SecretRotation,
            _: SecretChangeMaker<'_>,
        ) -> Result<SecretRecord, StorageError> {
            unimplemented!()
        }
        async fn revoke_secret(&self, _: Uuid) -> Result<SecretRecord, StorageError> {
            unimplemented!()
        }
        async fn restore_secret(&self, _: Uuid) -> Result<SecretRecord, StorageError> {
            unimplemented!()
        }
        async fn set_secret_details_if_current(
            &self,
            _: Uuid,
            _: String,
            _: LoginDetails,
            _: SecretChangeMaker<'_>,
            _: Option<DateTime<Utc>>,
        ) -> Result<SecretRecord, StorageError> {
            unimplemented!()
        }
        async fn remove_secret(
            &self,
            _: Uuid,
            _: SecretChangeMaker<'_>,
            _: NewAuditEvent,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn ended_secrets(&self, _: DateTime<Utc>) -> Result<Vec<SecretRecord>, StorageError> {
            unimplemented!()
        }
        async fn is_over(&self, _: KeptUntil, _: DateTime<Utc>) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn record_secret_use(&self, _: Uuid, _: DateTime<Utc>) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn create_login_request(
            &self,
            _: NewLoginRequest,
            _: Option<Uuid>,
        ) -> Result<(LoginRequest, bool), StorageError> {
            unimplemented!()
        }
        async fn get_login_request(&self, _: Uuid) -> Result<Option<LoginRequest>, StorageError> {
            unimplemented!()
        }
        async fn login_request_schedules(&self, _: Uuid) -> Result<Vec<Uuid>, StorageError> {
            unimplemented!()
        }
        async fn login_request_schedule_routing(
            &self,
            _: Uuid,
        ) -> Result<Option<Vec<ResumedScheduleRouting>>, StorageError> {
            unimplemented!()
        }
        async fn waiting_login_requests(
            &self,
            _: Option<Uuid>,
        ) -> Result<Vec<LoginRequest>, StorageError> {
            unimplemented!()
        }
        async fn pending_login_answers(&self) -> Result<Vec<(LoginRequest, String)>, StorageError> {
            unimplemented!()
        }
        async fn finish_login_answer(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn settle_login_request(
            &self,
            _: Uuid,
            _: Option<&SecretRecord>,
            _: Option<NewAuditEvent>,
        ) -> Result<Option<LoginRequest>, StorageError> {
            unimplemented!()
        }
        async fn get_managed_secret_value(&self, _: Uuid) -> Result<Option<String>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl WorkspaceAttachmentStore for StubStorage {
        async fn change_workspace_attachment(
            &self,
            _: WorkspaceAttachmentChange,
            _: WorkspaceAttachmentAudit,
        ) -> Result<WorkspaceAttachment, WorkspaceAttachmentChangeError> {
            unimplemented!()
        }

        async fn create_workspace_attachment(
            &self,
            _: NewWorkspaceAttachment,
        ) -> Result<WorkspaceAttachment, StorageError> {
            unimplemented!()
        }

        async fn get_workspace_attachment(
            &self,
            _: Uuid,
        ) -> Result<Option<WorkspaceAttachment>, StorageError> {
            unimplemented!()
        }

        async fn list_workspace_attachments_by_topic(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkspaceAttachment>, StorageError> {
            unimplemented!()
        }

        async fn set_workspace_trust(
            &self,
            _: Uuid,
            _: bool,
        ) -> Result<WorkspaceAttachment, StorageError> {
            unimplemented!()
        }

        async fn relink_workspace_attachment(
            &self,
            _: Uuid,
            _: String,
        ) -> Result<WorkspaceAttachment, StorageError> {
            unimplemented!()
        }

        async fn set_workspace_missing_state(
            &self,
            _: Uuid,
            _: bool,
        ) -> Result<WorkspaceAttachment, StorageError> {
            unimplemented!()
        }

        async fn set_topic_default_workspace(
            &self,
            _: Uuid,
            _: Option<Uuid>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }

        async fn delete_workspace_attachment(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl AttachmentStore for StubStorage {
        async fn queue_attachment_ingestion(
            &self,
            _: NewAttachment,
            _: NewBackgroundJob,
        ) -> Result<(Attachment, BackgroundJob), StorageError> {
            unimplemented!()
        }

        async fn get_attachment(&self, _: Uuid) -> Result<Option<Attachment>, StorageError> {
            unimplemented!()
        }

        async fn list_attachments_by_session(
            &self,
            _: Uuid,
        ) -> Result<Vec<Attachment>, StorageError> {
            unimplemented!()
        }

        async fn list_attachments_by_topic(
            &self,
            _: Uuid,
        ) -> Result<Vec<Attachment>, StorageError> {
            unimplemented!()
        }

        async fn update_attachment_ingestion(
            &self,
            _: Uuid,
            _: AttachmentStatus,
        ) -> Result<Attachment, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl BackgroundJobStore for StubStorage {
        async fn get_background_job(&self, _: Uuid) -> Result<Option<BackgroundJob>, StorageError> {
            unimplemented!()
        }

        async fn list_runnable_background_jobs(&self) -> Result<Vec<BackgroundJob>, StorageError> {
            unimplemented!()
        }

        async fn mark_background_job_running(
            &self,
            _: Uuid,
        ) -> Result<BackgroundJob, StorageError> {
            unimplemented!()
        }

        async fn complete_background_job(
            &self,
            _: Uuid,
            _: Option<&serde_json::Value>,
        ) -> Result<BackgroundJob, StorageError> {
            unimplemented!()
        }

        async fn fail_background_job(
            &self,
            _: Uuid,
            _: &str,
        ) -> Result<BackgroundJob, StorageError> {
            unimplemented!()
        }

        async fn retry_background_job(&self, _: Uuid) -> Result<BackgroundJob, StorageError> {
            unimplemented!()
        }

        async fn list_background_jobs_by_attachment(
            &self,
            _: Uuid,
        ) -> Result<Vec<BackgroundJob>, StorageError> {
            unimplemented!()
        }

        async fn recover_running_background_jobs(&self, _: &str) -> Result<u64, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl MaterialStore for StubStorage {
        async fn create_material(&self, _: NewMaterial) -> Result<Material, StorageError> {
            unimplemented!()
        }

        async fn get_material(&self, _: Uuid) -> Result<Option<Material>, StorageError> {
            unimplemented!()
        }

        async fn get_material_by_source_attachment(
            &self,
            _: Uuid,
        ) -> Result<Option<Material>, StorageError> {
            unimplemented!()
        }

        async fn list_materials_by_session(&self, _: Uuid) -> Result<Vec<Material>, StorageError> {
            unimplemented!()
        }

        async fn list_attached_material_titles(
            &self,
            _: Uuid,
        ) -> Result<Vec<MaterialTitle>, StorageError> {
            unimplemented!()
        }

        async fn list_materials_by_topic(&self, _: Uuid) -> Result<Vec<Material>, StorageError> {
            unimplemented!()
        }

        async fn update_material_content(
            &self,
            _: Uuid,
            _: &str,
            _: &str,
        ) -> Result<Material, StorageError> {
            unimplemented!()
        }

        async fn archive_material(&self, _: Uuid) -> Result<Material, StorageError> {
            unimplemented!()
        }

        async fn restore_material(&self, _: Uuid) -> Result<Material, StorageError> {
            unimplemented!()
        }

        async fn promote_material(
            &self,
            _: Uuid,
            _: crate::model::AttachmentScopeKind,
            _: Option<Uuid>,
            _: Option<Uuid>,
            _: &str,
        ) -> Result<Material, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SurfaceStore for StubStorage {
        async fn rename_surface(
            &self,
            _id: Uuid,
            _title: &str,
            _audit_event: NewAuditEvent,
        ) -> Result<Option<String>, StorageError> {
            unimplemented!()
        }
        async fn create_page(&self, _: NewSurface) -> Result<Surface, StorageError> {
            unimplemented!()
        }
        async fn get_page(&self, _: Uuid) -> Result<Option<Surface>, StorageError> {
            unimplemented!()
        }
        async fn list_surfaces_by_session(&self, _: Uuid) -> Result<Vec<Surface>, StorageError> {
            unimplemented!()
        }
        async fn create_surface_module(
            &self,
            _: NewSurfaceModule,
        ) -> Result<SurfaceModule, StorageError> {
            unimplemented!()
        }
        async fn get_surface_module(&self, _: Uuid) -> Result<Option<SurfaceModule>, StorageError> {
            unimplemented!()
        }
        async fn append_surface_module(
            &self,
            _: Uuid,
            _: &str,
            _: &str,
            _: Option<ModuleDelivery>,
        ) -> Result<SurfaceModule, StorageError> {
            unimplemented!()
        }
        async fn list_surface_modules(&self, _: Uuid) -> Result<Vec<SurfaceModule>, StorageError> {
            unimplemented!()
        }
        async fn replace_surface_module_source(
            &self,
            _: Uuid,
            _: i64,
            _: &str,
            _: Option<ModuleDelivery>,
        ) -> Result<Option<ModuleSourceReplacement>, StorageError> {
            unimplemented!()
        }
        async fn remove_surface_module(
            &self,
            _: Uuid,
            _: SurfaceModuleRemovalRecord,
        ) -> Result<Option<RemovedSurfaceModule>, StorageError> {
            unimplemented!()
        }
        async fn restore_surface_module(
            &self,
            _: Uuid,
            _: Uuid,
            _: NewAuditEvent,
        ) -> Result<Option<SurfaceModule>, StorageError> {
            unimplemented!()
        }
        async fn move_surface_module(
            &self,
            _: Uuid,
            _: i32,
        ) -> Result<Option<Vec<SurfaceModule>>, StorageError> {
            unimplemented!()
        }
        async fn create_library_entry(
            &self,
            _: NewLibraryEntry,
            _: Vec<NewLibraryEntryModule>,
            _: NewAuditEvent,
        ) -> Result<LibraryEntry, StorageError> {
            unimplemented!()
        }
        async fn get_library_entry(&self, _: Uuid) -> Result<Option<LibraryEntry>, StorageError> {
            unimplemented!()
        }
        async fn list_library_entries(&self) -> Result<Vec<LibraryEntry>, StorageError> {
            unimplemented!()
        }
        async fn list_library_entry_modules(
            &self,
            _: Uuid,
        ) -> Result<Vec<LibraryEntryModule>, StorageError> {
            unimplemented!()
        }
        async fn update_library_entry(
            &self,
            _: Uuid,
            _: LibraryEntryChange,
            _: NewAuditEvent,
        ) -> Result<Option<LibraryEntryUpdate>, StorageError> {
            unimplemented!()
        }
        async fn delete_library_entry(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn create_surface_from_library(
            &self,
            _: NewSurface,
            _: Uuid,
            _: LibrarySeeding,
        ) -> Result<Surface, StorageError> {
            unimplemented!()
        }
        async fn list_topic_default_entries(
            &self,
            _: Uuid,
        ) -> Result<Vec<LibraryEntry>, StorageError> {
            unimplemented!()
        }
        async fn add_topic_default_entry(&self, _: Uuid, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn remove_topic_default_entry(&self, _: Uuid, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SurfaceAnnotationStore for StubStorage {
        async fn resolve_surface_annotation(
            &self,
            _id: Uuid,
            _audit_event: NewAuditEvent,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn create_surface_annotation(
            &self,
            _: NewSurfaceAnnotation,
        ) -> Result<SurfaceAnnotation, StorageError> {
            unimplemented!()
        }
        async fn get_surface_annotation(
            &self,
            _: Uuid,
        ) -> Result<Option<SurfaceAnnotation>, StorageError> {
            unimplemented!()
        }
        async fn list_surface_annotations(
            &self,
            _: Uuid,
        ) -> Result<Vec<SurfaceAnnotation>, StorageError> {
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
        ) -> Result<Option<SurfaceAnnotation>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl TurnStore for StubStorage {
        async fn record_told_step_failure(
            &self,
            _: Uuid,
            _: &crate::model::StepFailureTelling,
            _: NewAuditEvent,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn end_turn(
            &self,
            _: Uuid,
            _: Uuid,
            _: Option<crate::model::AppendMessage>,
            _: Vec<crate::model::ToolCallSettlement>,
            _: crate::model::TurnEnding,
        ) -> Result<TurnState, StorageError> {
            unimplemented!()
        }
        async fn create_attributed_turn(
            &self,
            _: NewTurn,
            _: TurnAttribution,
        ) -> Result<Turn, StorageError> {
            unimplemented!()
        }
        async fn get_turn(&self, _: Uuid) -> Result<Option<Turn>, StorageError> {
            unimplemented!()
        }
        async fn list_turn_ids_in_written_order(
            &self,
            _thread_id: Uuid,
        ) -> Result<Vec<Uuid>, StorageError> {
            unimplemented!()
        }
        async fn list_turns_by_thread(&self, _thread_id: Uuid) -> Result<Vec<Turn>, StorageError> {
            unimplemented!()
        }
        async fn list_child_turns(&self, _: Uuid) -> Result<Vec<Turn>, StorageError> {
            unimplemented!()
        }
        async fn update_turn_state(&self, _: Uuid, _: TurnState) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn begin_helper_wait(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn end_helper_wait(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn fail_turn(&self, _: Uuid, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn force_turn_failure(&self, _: Uuid, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn find_in_progress_by_agent(
            &self,
            _agent_id: &str,
        ) -> Result<Vec<Turn>, StorageError> {
            unimplemented!()
        }
        async fn update_response(&self, _id: Uuid, _response: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn update_reported_tokens(
            &self,
            _id: Uuid,
            _input: Option<i64>,
            _output: Option<i64>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }

        async fn add_delegated_tokens(&self, _: Uuid, _: i64, _: i64) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn update_cost(&self, _id: Uuid, _cost: TurnCost) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn record_turn_failure_message(
            &self,
            _id: Uuid,
            _message: &str,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn append_step_failure_notice(&self, _: Uuid, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn record_turn_isolation(
            &self,
            _id: Uuid,
            _isolation: &TurnIsolation,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn update_inbound_audit(
            &self,
            _id: Uuid,
            _inbound_audit: &InboundAudit,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn update_structured_output(
            &self,
            _id: Uuid,
            _output: &serde_json::Value,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ContextSnapshotStore for StubStorage {
        async fn store_snapshot(
            &self,
            _turn_id: Uuid,
            _report_json: &str,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn store_snapshot_pinning_model(
            &self,
            _turn_id: Uuid,
            _report_json: &str,
            _session_id: Uuid,
            _model_key: String,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn get_snapshot(&self, _turn_id: Uuid) -> Result<Option<String>, StorageError> {
            unimplemented!()
        }
        async fn list_snapshots_by_topic(
            &self,
            _topic_id: Uuid,
            _limit: usize,
        ) -> Result<Vec<ContextSnapshotRecord>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl MessageStore for StubStorage {
        async fn conversation_position(
            &self,
            _thread_id: Uuid,
            _current_turn_id: Option<Uuid>,
            _reply_position: Option<i32>,
        ) -> Result<swage_protocol::plugin::ConversationPosition, StorageError> {
            unimplemented!()
        }

        async fn create_message(&self, _: NewMessage) -> Result<Message, StorageError> {
            unimplemented!()
        }
        async fn settle_queued_input(
            &self,
            _: Uuid,
            _: QueuedInputAdmission,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn refuse_queued_message(
            &self,
            _: Uuid,
            _: QueuedMessageRefusal,
            _: &str,
        ) -> Result<Option<Uuid>, StorageError> {
            unimplemented!()
        }
        async fn append_message_with_history(
            &self,
            _: AppendMessage,
            _: MessageHistory,
        ) -> Result<Message, StorageError> {
            unimplemented!()
        }
        async fn thread_snapshot(
            &self,
            _: Uuid,
            _: Uuid,
        ) -> Result<crate::model::ThreadSnapshot, StorageError> {
            unimplemented!()
        }

        async fn list_messages_by_thread(&self, _: Uuid) -> Result<Vec<Message>, StorageError> {
            unimplemented!()
        }
        async fn get_latest_for_session(&self, _: Uuid) -> Result<Option<Message>, StorageError> {
            unimplemented!()
        }
        async fn get_message(&self, _: Uuid) -> Result<Option<Message>, StorageError> {
            unimplemented!()
        }
        async fn delete_by_thread(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ThreadStore for StubStorage {
        async fn create(&self, _: NewThread) -> Result<Thread, StorageError> {
            unimplemented!()
        }
        async fn get(&self, _: Uuid) -> Result<Option<Thread>, StorageError> {
            unimplemented!()
        }
        async fn list_by_session(&self, _: Uuid) -> Result<Vec<Thread>, StorageError> {
            unimplemented!()
        }
        async fn latest_activity_by_session(
            &self,
            _: Uuid,
        ) -> Result<Vec<(Uuid, chrono::DateTime<chrono::Utc>)>, StorageError> {
            unimplemented!()
        }
        async fn list_threads_by_agent_id(&self, _: &str) -> Result<Vec<Thread>, StorageError> {
            unimplemented!()
        }
        async fn update_state(&self, _: Uuid, _: ThreadState) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn delete(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn create_branch_beside(
            &self,
            _: Uuid,
            _: Uuid,
            _: bool,
            _: Option<Uuid>,
            _: Option<ActingAgent>,
        ) -> Result<ThreadBranch, StorageError> {
            unimplemented!()
        }
        async fn list_branches_by_session(
            &self,
            _: Uuid,
        ) -> Result<Vec<ThreadBranch>, StorageError> {
            unimplemented!()
        }
        async fn get_branch(&self, _: Uuid) -> Result<Option<ThreadBranch>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ToolCallStore for StubStorage {
        async fn create_tool_call(&self, _: NewToolCall) -> Result<ToolCallRecord, StorageError> {
            unimplemented!()
        }
        async fn get_tool_call(&self, _: Uuid) -> Result<Option<ToolCallRecord>, StorageError> {
            unimplemented!()
        }
        async fn get_tool_call_by_turn_and_call_id(
            &self,
            _: Uuid,
            _: &str,
        ) -> Result<Option<ToolCallRecord>, StorageError> {
            unimplemented!()
        }
        async fn update_tool_call_result(
            &self,
            _id: Uuid,
            _result: &str,
            _model_result: &str,
            _status: &str,
            _duration_ms: i64,
            _truncated: bool,
            _total_bytes: Option<i64>,
            _execution: Option<swage_protocol::client::conversation::ToolExecution>,
            _admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn record_tool_call_handover(
            &self,
            _: Uuid,
            _: Option<swage_protocol::client::conversation::ToolInvocation>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn record_cut_off_tool_call(
            &self,
            _: Uuid,
            _: swage_protocol::client::conversation::ToolExecution,
            _: i64,
            _: Option<swage_protocol::client::conversation::ToolInvocation>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_tool_calls_by_turn(
            &self,
            _: Uuid,
        ) -> Result<Vec<ToolCallRecord>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SkillSwitchStore for StubStorage {
        async fn list_skill_switches(&self) -> Result<Vec<SkillSwitchRecord>, StorageError> {
            Ok(Vec::new())
        }
        async fn set_skill_switch(
            &self,
            _: &str,
            _: bool,
            _: NewAuditEvent,
        ) -> Result<SkillSwitchRecord, StorageError> {
            Err(StorageError::QueryFailed("stub".into()))
        }
    }

    #[async_trait]
    impl TurnOpeningStore for StubStorage {
        async fn record_turn_opening(
            &self,
            _: TurnOpeningRecord,
            _: Vec<(String, serde_json::Value)>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }

        async fn standing_turn_openings(
            &self,
            _: Uuid,
        ) -> Result<Vec<TurnOpeningRecord>, StorageError> {
            unimplemented!()
        }

        async fn sent_tool_definitions(
            &self,
            _: &[String],
        ) -> Result<std::collections::HashMap<String, serde_json::Value>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SkillActivationStore for StubStorage {
        async fn activate_skill(&self, _: Uuid, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn deactivate_skill(&self, _: Uuid, _: &str) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn list_active_skills(
            &self,
            _: Uuid,
        ) -> Result<Vec<ActiveSkillRecord>, StorageError> {
            unimplemented!()
        }
        async fn clear_active_skills(&self, _: Uuid) -> Result<(), StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl PluginStore for StubStorage {
        async fn record_plugin_revision(
            &self,
            _: NewPluginRevision,
            _: swage_protocol::client::plugin::PluginInstallEnablement,
            _: Option<Uuid>,
        ) -> Result<PluginRevisionRecord, StorageError> {
            unimplemented!()
        }
        async fn list_plugin_revisions(&self) -> Result<Vec<PluginRevisionRecord>, StorageError> {
            unimplemented!()
        }
        async fn remove_plugin(
            &self,
            _: &str,
            _: u32,
            _: &str,
            _: Option<Uuid>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn set_plugin_enablement(
            &self,
            _: &str,
            _: Option<Uuid>,
            _: bool,
            _: Option<Uuid>,
        ) -> Result<PluginEnablementRecord, StorageError> {
            unimplemented!()
        }
        async fn list_plugin_enablement(
            &self,
        ) -> Result<Vec<PluginEnablementRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_plugin_secret_grants(&self) -> Result<Vec<PluginSecretGrant>, StorageError> {
            Ok(Vec::new())
        }
        async fn set_plugin_secret_grant(
            &self,
            _: &PluginSecretDeclaration,
            _: Option<Uuid>,
            _: SecretChangeMaker<'_>,
        ) -> Result<PluginSecretGrantChange, StorageError> {
            Err(StorageError::QueryFailed(
                "plugin secret grants require SQLite".into(),
            ))
        }
        async fn plugin_secret_reference(
            &self,
            _: &PluginSecretDeclaration,
            _: Option<Uuid>,
        ) -> Result<Option<String>, StorageError> {
            Ok(None)
        }
        async fn record_plugin_secret_delivery(
            &self,
            _: &PluginSecretDeclaration,
            _: &SecretRecord,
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
            unimplemented!()
        }
        async fn prune_plugin_settings(&self, _: &str, _: Vec<String>) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_plugin_settings(&self) -> Result<Vec<PluginSettingsRecord>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl TurnGraphStore for StubStorage {
        async fn record_turn_graph_revision(
            &self,
            _: NewTurnGraphRevision,
            _: Option<NewAuditEvent>,
        ) -> Result<TurnGraphRevisionRecord, StorageError> {
            Err(StorageError::QueryFailed("stub".into()))
        }
        async fn list_turn_graph_revisions(
            &self,
        ) -> Result<Vec<TurnGraphRevisionRecord>, StorageError> {
            Ok(Vec::new())
        }
        async fn activate_turn_graph_revision(
            &self,
            _: u32,
            _: NewAuditEvent,
        ) -> Result<(), StorageError> {
            Err(StorageError::QueryFailed("stub".into()))
        }
    }

    #[async_trait]
    impl ApprovalStore for StubStorage {
        async fn leave_question_waiting(
            &self,
            _: Uuid,
            _: Uuid,
        ) -> Result<Option<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn allow_after_all(
            &self,
            _: Uuid,
            _: Uuid,
            _: swage_protocol::client::question::AnswerScope,
            _: Option<u32>,
            _: Vec<RememberedAnswer>,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn use_answer_for_resumption(
            &self,
            _: Uuid,
            _: Uuid,
            _: Uuid,
        ) -> Result<Option<swage_protocol::client::resource::Resource>, StorageError> {
            unimplemented!()
        }
        async fn use_answer_for_change(
            &self,
            _: Vec<Uuid>,
            _: Option<Uuid>,
            _: Option<Uuid>,
            _: swage_protocol::client::question::QuestionSubject,
            _: Option<(String, serde_json::Value)>,
            _: Vec<AlsoOpens>,
            _: Option<String>,
        ) -> Result<Option<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn answers_not_ended(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn end_answers(&self, _: Vec<Uuid>) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn decide_session_question(
            &self,
            _session_id: Uuid,
            _id: Uuid,
            _decision: crate::model::SessionQuestionDecision,
        ) -> Result<crate::model::SessionQuestionResult<()>, StorageError> {
            unimplemented!("session decisions require SQLite in these tests")
        }

        async fn refresh_session_question(
            &self,
            _: Uuid,
            _: Uuid,
        ) -> Result<crate::model::SessionQuestionResult<()>, StorageError> {
            Ok(crate::model::SessionQuestionResult::Closed)
        }

        async fn create_approval_as(
            &self,
            _: Uuid,
            _: NewApprovalRequest,
        ) -> Result<ApprovalRequest, StorageError> {
            unimplemented!()
        }
        async fn get_approval(&self, _: Uuid) -> Result<Option<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn list_pending_by_agent(
            &self,
            _: &str,
        ) -> Result<Vec<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn list_pending_by_session(
            &self,
            _: Uuid,
        ) -> Result<Vec<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn list_session_approvals(
            &self,
            _: Uuid,
        ) -> Result<Vec<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn list_all_pending(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn list_approvals(&self) -> Result<Vec<ApprovalRequest>, StorageError> {
            unimplemented!()
        }
        async fn update_approval_state(
            &self,
            _: Uuid,
            _: ApprovalState,
            _: Option<&str>,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn set_approval_deadline(
            &self,
            _: Uuid,
            _: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn record_turn_stop(
            &self,
            _: Uuid,
            _: &str,
            _: chrono::DateTime<chrono::Utc>,
            _: bool,
        ) -> Result<u64, StorageError> {
            unimplemented!()
        }
        async fn cleanup_orphaned_approvals(&self) -> Result<u64, StorageError> {
            unimplemented!()
        }
        async fn remember_answer_if_current(
            &self,
            _: RememberedAnswer,
            _: Option<Uuid>,
            _: Option<(Uuid, u32)>,
        ) -> Result<StoredRememberedAnswer, StorageError> {
            unimplemented!()
        }
        async fn approve_and_remember(
            &self,
            _: Uuid,
            _: Option<&str>,
            _: Option<u32>,
            _: RememberedAnswer,
            _: Option<(Uuid, u32)>,
        ) -> Result<Option<bool>, StorageError> {
            unimplemented!()
        }
        async fn remembered_answers(
            &self,
            _: QuestionPlace,
        ) -> Result<Vec<StoredRememberedAnswer>, StorageError> {
            unimplemented!()
        }
        async fn every_remembered_answer(
            &self,
        ) -> Result<Vec<StoredRememberedAnswer>, StorageError> {
            unimplemented!()
        }
        async fn forget_answer(
            &self,
            _: Uuid,
            _: &str,
            _: Option<ActingAgent>,
        ) -> Result<Option<RememberedAnswer>, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ScheduleStore for StubStorage {
        async fn create_schedule(&self, _: NewSchedule) -> Result<Schedule, StorageError> {
            unimplemented!()
        }
        async fn get_schedule(&self, _: Uuid) -> Result<Option<Schedule>, StorageError> {
            unimplemented!()
        }
        async fn list_schedules(&self) -> Result<Vec<Schedule>, StorageError> {
            unimplemented!()
        }
        async fn list_due_schedules(
            &self,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<Vec<Schedule>, StorageError> {
            unimplemented!()
        }
        async fn update_schedule(
            &self,
            _: Uuid,
            _: UpdateSchedule,
        ) -> Result<Schedule, StorageError> {
            unimplemented!()
        }
        async fn delete_schedule(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn claim_due_schedule(
            &self,
            _: Uuid,
            _: chrono::DateTime<chrono::Utc>,
            _: chrono::DateTime<chrono::Utc>,
            _: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<ScheduleRun, StorageError> {
            unimplemented!()
        }
        async fn create_schedule_run(
            &self,
            _: NewScheduleRun,
        ) -> Result<ScheduleRun, StorageError> {
            unimplemented!()
        }
        async fn get_schedule_run(&self, _: Uuid) -> Result<Option<ScheduleRun>, StorageError> {
            unimplemented!()
        }
        async fn schedule_at_work(&self, _: Uuid) -> Result<Option<Uuid>, StorageError> {
            unimplemented!()
        }
        async fn schedule_runs_of_turn(&self, _: Uuid) -> Result<Vec<ScheduleRun>, StorageError> {
            unimplemented!()
        }
        async fn list_schedule_runs(&self, _: Uuid) -> Result<Vec<ScheduleRun>, StorageError> {
            unimplemented!()
        }
        async fn update_schedule_run(
            &self,
            _: Uuid,
            _: ScheduleRunUpdate,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn requires_topic_agent(&self, _: Uuid) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn schedule_trouble_told(
            &self,
            _: Uuid,
            _: ScheduleTrouble,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn begin_schedule_notice(
            &self,
            _: Uuid,
            _: ScheduleTrouble,
            _: &str,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn clear_schedule_trouble_told(
            &self,
            _: Uuid,
            _: ScheduleTrouble,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }

        async fn prune_schedule_runs(
            &self,
            _: chrono::DateTime<chrono::Utc>,
            _: std::time::Duration,
            _: u32,
        ) -> Result<u64, StorageError> {
            unimplemented!()
        }

        async fn recover_incomplete_schedule_runs(&self, _: &str) -> Result<u64, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl AgentMessageStore for StubStorage {
        async fn find_delegate_for_thread(
            &self,
            _: Uuid,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<Option<AgentMessage>, StorageError> {
            unimplemented!()
        }
        async fn create_agent_message(
            &self,
            _: NewAgentMessage,
        ) -> Result<AgentMessage, StorageError> {
            unimplemented!()
        }
        async fn get_agent_message(&self, _: Uuid) -> Result<Option<AgentMessage>, StorageError> {
            unimplemented!()
        }
        async fn list_pending_for_agent(&self, _: &str) -> Result<Vec<AgentMessage>, StorageError> {
            unimplemented!()
        }
        async fn update_agent_message_status(
            &self,
            _: Uuid,
            _: swage_core::MessageStatus,
            _: Option<&str>,
        ) -> Result<bool, StorageError> {
            unimplemented!()
        }
        async fn update_agent_message_payload(
            &self,
            _: Uuid,
            _: serde_json::Value,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_by_correlation(&self, _: Uuid) -> Result<Vec<AgentMessage>, StorageError> {
            unimplemented!()
        }
        async fn expire_due_messages(&self) -> Result<u64, StorageError> {
            unimplemented!()
        }

        async fn list_waiting_helper_results(&self) -> Result<Vec<AgentMessage>, StorageError> {
            unimplemented!()
        }

        async fn last_helper_result(
            &self,
            _: Uuid,
            _: &str,
        ) -> Result<Option<AgentMessage>, StorageError> {
            unimplemented!()
        }

        async fn give_results_in_answer(
            &self,
            _: Uuid,
            _: Vec<crate::model::ResultInAnswer>,
        ) -> Result<crate::model::HelperDeliveries, StorageError> {
            unimplemented!()
        }

        async fn list_unanswered_helpers(&self) -> Result<Vec<AgentMessage>, StorageError> {
            unimplemented!()
        }

        async fn helper_failures_in_a_row(
            &self,
            _thread_id: Uuid,
        ) -> Result<crate::model::HelperFailures, StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl WorkflowStore for StubStorage {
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
        ) -> Result<std::collections::HashMap<Uuid, crate::BoardPrefix>, StorageError> {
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

        async fn open_workflow_board(
            &self,
            _: Uuid,
            _: BoardDirectory,
        ) -> Result<Option<WorkflowJournalRecord>, StorageError> {
            unimplemented!()
        }

        async fn workflow_board_inputs(
            &self,
            _: &[Uuid],
        ) -> Result<std::collections::HashMap<Uuid, std::collections::HashSet<u64>>, StorageError>
        {
            unimplemented!()
        }

        async fn workflow_board(&self, _: Uuid) -> Result<Option<BoardDirectory>, StorageError> {
            unimplemented!()
        }

        async fn list_unacknowledged_workflow_runs(
            &self,
            _: Uuid,
            _: &str,
            _: usize,
        ) -> Result<Vec<WorkflowRunRecord>, StorageError> {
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
            _: NewWorkflowScript,
        ) -> Result<(WorkflowScriptRecord, WorkflowScriptVersion), StorageError> {
            unimplemented!()
        }
        async fn get_workflow_script(
            &self,
            _: Uuid,
        ) -> Result<Option<WorkflowScriptRecord>, StorageError> {
            unimplemented!()
        }
        async fn get_workflow_script_version(
            &self,
            _: Uuid,
        ) -> Result<Option<WorkflowScriptVersion>, StorageError> {
            unimplemented!()
        }
        async fn update_workflow_script(
            &self,
            _: Uuid,
            _: UpdateWorkflowScript,
        ) -> Result<WorkflowScriptRecord, StorageError> {
            unimplemented!()
        }
        async fn list_workflow_scripts(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowScriptRecord>, StorageError> {
            unimplemented!()
        }
        async fn record_workflow_run(
            &self,
            _: NewWorkflowRun,
            _: Option<Uuid>,
            _: Option<NewAuditEvent>,
        ) -> Result<WorkflowRunRecord, StorageError> {
            unimplemented!()
        }
        async fn pending_workflow_notices(
            &self,
            _: Option<Uuid>,
            _: Option<Uuid>,
        ) -> Result<Vec<crate::model::WorkflowNotice>, StorageError> {
            Ok(Vec::new())
        }
        async fn append_workflow_notice(
            &self,
            _: Uuid,
            _: crate::model::AppendMessage,
        ) -> Result<crate::model::Message, StorageError> {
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
        ) -> Result<Vec<crate::model::OpenWorkflowQuestion>, StorageError> {
            Ok(Vec::new())
        }
        async fn workflow_call_labels(&self, _: Uuid) -> Result<Vec<(Uuid, String)>, StorageError> {
            Ok(Vec::new())
        }
        async fn get_workflow_run(
            &self,
            _: Uuid,
        ) -> Result<Option<WorkflowRunRecord>, StorageError> {
            unimplemented!()
        }
        async fn find_child_workflow_run(
            &self,
            _: Uuid,
            _: u64,
        ) -> Result<Option<WorkflowRunRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_workflow_runs(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowRunRecord>, StorageError> {
            unimplemented!()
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
            _: crate::model::WorkflowRunFinalisation,
        ) -> Result<Option<Vec<WorkflowJournalRecord>>, StorageError> {
            unimplemented!()
        }
        async fn record_gateway_interruption(
            &self,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<GatewayInterruptionCounts, StorageError> {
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
            _: NewWorkflowRunEvent,
            _: Option<u64>,
        ) -> Result<Option<(WorkflowRunEventRecord, bool)>, StorageError> {
            Ok(None)
        }
        async fn list_due_parked_workflow_runs(
            &self,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<Vec<WorkflowRunRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_parked_workflow_runs(&self) -> Result<Vec<WorkflowRunRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_interrupted_workflow_runs(
            &self,
        ) -> Result<Vec<WorkflowRunRecord>, StorageError> {
            unimplemented!()
        }
        async fn create_workflow_run_event(
            &self,
            _: NewWorkflowRunEvent,
        ) -> Result<WorkflowRunEventRecord, StorageError> {
            unimplemented!()
        }
        async fn list_pending_workflow_run_events(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowRunEventRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_workflow_run_events(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowRunEventRecord>, StorageError> {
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
            _: NewWorkflowRunHold,
        ) -> Result<WorkflowRunHoldRecord, StorageError> {
            unimplemented!()
        }
        async fn get_workflow_run_hold(
            &self,
            _: Uuid,
        ) -> Result<Option<WorkflowRunHoldRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_workflow_run_holds(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowRunHoldRecord>, StorageError> {
            Ok(Vec::new())
        }
        async fn list_open_workflow_run_holds(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowRunHoldRecord>, StorageError> {
            Ok(Vec::new())
        }
        async fn close_open_workflow_run_holds(&self, _: Uuid) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn answer_workflow_run_hold(
            &self,
            _: Uuid,
            _: WorkflowRunHoldAnswer,
        ) -> Result<WorkflowHoldSettlement, StorageError> {
            unimplemented!()
        }
        async fn create_workflow_run_hold_rejection(
            &self,
            _: NewWorkflowRunHoldRejection,
        ) -> Result<Option<WorkflowRunHoldRejectionRecord>, StorageError> {
            unimplemented!()
        }
        async fn list_workflow_run_hold_rejections(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowRunHoldRejectionRecord>, StorageError> {
            Ok(Vec::new())
        }
        async fn create_workflow_journal_intent(
            &self,
            _: NewWorkflowJournalIntent,
        ) -> Result<WorkflowJournalRecord, StorageError> {
            unimplemented!()
        }
        async fn create_failed_workflow_journal_entry(
            &self,
            _: NewWorkflowJournalIntent,
            _: &str,
        ) -> Result<WorkflowJournalRecord, StorageError> {
            unimplemented!()
        }
        async fn complete_workflow_journal_entry(
            &self,
            _: Uuid,
            _: serde_json::Value,
        ) -> Result<WorkflowJournalRecord, StorageError> {
            unimplemented!()
        }
        async fn set_workflow_journal_terminal_metadata(
            &self,
            _: Uuid,
            _: serde_json::Value,
        ) -> Result<WorkflowJournalRecord, StorageError> {
            unimplemented!()
        }
        async fn fail_workflow_journal_entry_with_details(
            &self,
            _: Uuid,
            _: &str,
            _: Option<serde_json::Value>,
            _: Option<serde_json::Value>,
        ) -> Result<WorkflowJournalRecord, StorageError> {
            unimplemented!()
        }
        async fn list_workflow_journal(
            &self,
            _: Uuid,
        ) -> Result<Vec<WorkflowJournalRecord>, StorageError> {
            unimplemented!()
        }

        async fn record_workflow_call_dispatch(
            &self,
            _: Uuid,
            _: serde_json::Value,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn open_workflow_call_attempt(
            &self,
            _: Uuid,
            _: serde_json::Value,
        ) -> Result<Vec<serde_json::Value>, StorageError> {
            unimplemented!()
        }
        async fn resolve_workflow_call_attempt(
            &self,
            _: Uuid,
            _: serde_json::Value,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ProviderRoundStore for StubStorage {
        async fn open_provider_round(
            &self,
            _: Uuid,
            _: i64,
            _: DateTime<Utc>,
            _: serde_json::Value,
        ) -> Result<ProviderRoundRecord, StorageError> {
            unimplemented!()
        }
        async fn settle_provider_round(
            &self,
            _: Uuid,
            _: i64,
            _: DateTime<Utc>,
            _: serde_json::Value,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_provider_rounds_by_turn(
            &self,
            _: Uuid,
        ) -> Result<Vec<ProviderRoundRecord>, StorageError> {
            unimplemented!()
        }
        async fn interrupt_outstanding_provider_rounds(
            &self,
            _: Uuid,
            _: serde_json::Value,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn record_provider_round_reply(
            &self,
            _: Uuid,
            _: i64,
            _: String,
            _: Option<String>,
            _: Vec<crate::model::ReasoningPassage>,
            _: Vec<swage_core::NativeReasoning>,
        ) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn list_provider_round_reasoning(
            &self,
            _: Uuid,
        ) -> Result<Vec<ProviderRoundReasoning>, StorageError> {
            unimplemented!()
        }
        async fn list_provider_round_text(
            &self,
            _: Uuid,
        ) -> Result<Vec<ProviderRoundText>, StorageError> {
            unimplemented!()
        }
    }

    // --- MessageStore: thread-ownership API compile checks ---

    /// list_messages_by_thread exists on MessageStore and is callable via T: MessageStore.
    #[test]
    fn message_store_list_messages_by_thread_compile_check() {
        fn _assert<T: MessageStore>(t: &T) {
            std::mem::drop(t.list_messages_by_thread(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// get_message exists on MessageStore.
    #[test]
    fn message_store_get_message_compile_check() {
        fn _assert<T: MessageStore>(t: &T) {
            std::mem::drop(t.get_message(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// delete_by_thread exists on MessageStore.
    #[test]
    fn message_store_delete_by_thread_compile_check() {
        fn _assert<T: MessageStore>(t: &T) {
            std::mem::drop(t.delete_by_thread(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// get_latest_for_session (renamed from get_latest_message_for_session) exists.
    #[test]
    fn message_store_get_latest_for_session_compile_check() {
        fn _assert<T: MessageStore>(t: &T) {
            std::mem::drop(t.get_latest_for_session(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// Verify that a type implementing all sub-traits satisfies the Storage supertrait.
    #[test]
    fn storage_supertrait_includes_tool_call_store() {
        // This is a compile-time check: if Storage doesn't require ToolCallStore,
        // the blanket impl and this constraint would be inconsistent.
        fn _assert_is_storage<T: Storage>(_: &T) {}
        let stub = StubStorage;
        _assert_is_storage(&stub);
    }

    /// Compile-time check: StubStorage implements ThreadStore.
    #[test]
    fn thread_store_compile_check() {
        fn _assert_is_thread_store<T: ThreadStore>(_: &T) {}
        let stub = StubStorage;
        _assert_is_thread_store(&stub);
    }

    /// Compile-time check: Storage implies ThreadStore.
    ///
    /// `update_state` is unique to `ThreadStore`. Calling it via a
    /// `T: Storage` bound only compiles when Storage ⊇ ThreadStore.
    #[test]
    fn storage_supertrait_includes_thread_store() {
        fn _assert<T: Storage>(t: &T) {
            std::mem::drop(t.update_state(Uuid::new_v4(), ThreadState::Processing));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// Compile-time check: TurnStore has list_turns_by_thread and find_in_progress_by_agent.
    #[test]
    fn turn_store_new_methods_compile_check() {
        fn _assert_turn_store<T: TurnStore>(_: &T) {}
        let stub = StubStorage;
        _assert_turn_store(&stub);
        // The existence of the impl above is enough — if the new methods are missing
        // from StubStorage, the trait impl won't compile.
    }

    /// Compile-time check: TurnStore has update_cost.
    #[test]
    fn turn_store_update_cost_compile_check() {
        fn _assert<T: TurnStore>(t: &T) {
            std::mem::drop(t.update_cost(Uuid::new_v4(), TurnCost::whole(42)));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// Compile-time check: ContextSnapshotStore is accessible and has the expected methods.
    #[test]
    fn context_snapshot_store_compile_check() {
        fn _assert<T: ContextSnapshotStore>(t: &T) {
            std::mem::drop(t.store_snapshot(Uuid::new_v4(), "{\"total_tokens\":100}"));
            std::mem::drop(t.get_snapshot(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// Compile-time check: SkillActivationStore has the expected methods.
    #[test]
    fn skill_activation_store_compile_check() {
        fn _assert<T: SkillActivationStore>(t: &T) {
            std::mem::drop(t.activate_skill(Uuid::new_v4(), "forge"));
            std::mem::drop(t.deactivate_skill(Uuid::new_v4(), "forge"));
            std::mem::drop(t.list_active_skills(Uuid::new_v4()));
            std::mem::drop(t.clear_active_skills(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// Compile-time check: Storage implies SkillActivationStore.
    #[test]
    fn storage_supertrait_includes_skill_activation_store() {
        fn _assert<T: Storage>(t: &T) {
            std::mem::drop(t.activate_skill(Uuid::new_v4(), "forge"));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// Compile-time check: ApprovalStore has the expected methods.
    #[test]
    fn approval_store_compile_check() {
        fn _assert<T: ApprovalStore>(t: &T) {
            std::mem::drop(t.get_approval(Uuid::new_v4()));
            std::mem::drop(t.list_pending_by_agent("agent-1"));
            std::mem::drop(t.list_all_pending());
            std::mem::drop(t.list_approvals());
            std::mem::drop(t.list_session_approvals(Uuid::nil()));
            std::mem::drop(t.cleanup_orphaned_approvals());
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    /// Compile-time check: Storage implies ApprovalStore.
    ///
    /// `list_all_pending` is unique to ApprovalStore. Calling it via a
    /// `T: Storage` bound only compiles when Storage ⊇ ApprovalStore.
    #[test]
    fn storage_supertrait_includes_approval_store() {
        fn _assert<T: Storage>(t: &T) {
            std::mem::drop(t.list_all_pending());
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    #[test]
    fn delivery_store_compile_check() {
        fn _assert<T: DeliveryStore>(t: &T) {
            std::mem::drop(t.list_delivery_records());
            std::mem::drop(t.list_delivery_records_by_session(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    #[test]
    fn audit_store_compile_check() {
        fn _assert<T: AuditStore>(t: &T) {
            std::mem::drop(t.create_audit_event(NewAuditEvent {
                id: "audit".into(),
                session_id: None,
                entity_kind: "secret".into(),
                entity_id: "1".into(),
                event_kind: "created".into(),
                summary: "created".into(),
                metadata: serde_json::json!({}),
            }));
            std::mem::drop(t.list_audit_events());
            std::mem::drop(t.list_audit_events_by_session(Uuid::new_v4()));
        }
        let stub = StubStorage;
        _assert(&stub);
    }

    #[test]
    fn secret_store_compile_check() {
        fn _assert<T: SecretStore>(t: &T) {
            let id = Uuid::new_v4();
            std::mem::drop(t.create_secret(NewSecretRecord {
                id,
                name: "provider".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                external_reference: None,
                metadata: serde_json::json!({}),
                value: Some("secret".into()),
                details: LoginDetails::default(),
            }));
            std::mem::drop(t.list_secrets());
            std::mem::drop(t.get_secret(id));
            std::mem::drop(t.rotate_secret(
                id,
                SecretRotation {
                    value: Some("rotated".into()),
                    value_replaced_elsewhere: false,
                    external_reference: None,
                    metadata: serde_json::json!({}),
                },
                SecretChangeMaker {
                    source: "operator_http",
                    session_id: None,
                    by_agent: false,
                },
            ));
            std::mem::drop(t.revoke_secret(id));
            std::mem::drop(t.restore_secret(id));
            std::mem::drop(t.get_managed_secret_value(id));
        }
        let stub = StubStorage;
        _assert(&stub);
    }
}
