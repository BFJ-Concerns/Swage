//! Storage layer with SQLite persistence.

pub mod branch_copy;
mod context_report;
pub use context_report::{mask_context_report, mask_succession};
pub(crate) use context_report::{mask_context_report_changed, mask_report_entry};
mod message_attachments;
pub use message_attachments::mask_message_attachments;

#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;
pub mod model;
mod report_update;
pub mod request_input;
pub use report_update::{ReportEntry, ReportList, ReportUpdate};
mod resource_decision;
pub use resource_decision::{DecidedFor, Decision, ResourceDecision};
mod session_selection;
pub use session_selection::{
    DelegatedModelSource, DelegatedSelection, ModelProviderScope, SelectionReason, VariantDecision,
};
pub mod sqlite;
pub mod store;
pub mod turn_input_account;

pub use crate::sqlite::secret::{
    MANAGED_SECRET_KEY_ENV, ManagedSecretEncryptionDiagnostics,
    managed_secret_encryption_diagnostics,
};
pub use model::{
    AGENT_SUPPLIED_EXTRACTOR, ActingAgent, ActiveSkillRecord, AgentDefinition, AgentMessage,
    ApprovalRequest, ApprovalState, Attachment, AttachmentKind, AttachmentScopeKind,
    AttachmentStatus, AuditCursor, AuditEvent, AuditEventFilter, BOARD_SPECIALIST_REQUESTED_EVENT,
    BackgroundJob, BackgroundJobKind, BackgroundJobState, BoardPrefix, BoardPublication,
    BoardRefusal, BoardResult, BoardWorkerSettings, ChannelInboundMessage,
    ChannelInboundMessageState, ChannelLink, ChatDeliveryStatus, ChatQuestionDelivery,
    ContextSnapshotRecord, ConversationStretch, CurationAssertion, CurationAssertionKind,
    DeliveryRecord, DrainedTurnQueue, ExtractionDerivation, GateConfig, GateDecision,
    GateObservation, GateVerdict, InboundAudit, KeptUntil, KnowledgeCitation, KnowledgeSearchHit,
    LibraryEntry, LibraryEntryChange, LibraryEntryModule, LibraryEntryUpdate, LibrarySeeding,
    LimitsChange, LoginDetails, LoginRequest, LoginRequestState, Material, MaterialSourceKind,
    MaterialStatus, MaterialTitle, Message, MessageHistory, MessageOrigin, ModuleSourceReplacement,
    NewAgentDefinition, NewAgentMessage, NewApprovalRequest, NewAttachment, NewAuditEvent,
    NewBackgroundJob, NewBoardPost, NewChannelInboundMessage, NewChannelLink, NewCurationAssertion,
    NewDeliveryRecord, NewKnowledgeCitation, NewLibraryEntry, NewLibraryEntryModule,
    NewLoginRequest, NewMaterial, NewMessage, NewOrientationCard, NewPendingChannelLinkCommand,
    NewPluginRevision, NewSchedule, NewScheduleDeliveries, NewScheduleRun, NewSecretRecord,
    NewSession, NewSourceObservation, NewSurface, NewSurfaceAnnotation, NewSurfaceModule,
    NewTaskDefinition, NewThread, NewToolCall, NewTopic, NewTurn, NewTurnGraphRevision,
    NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowRunEvent, NewWorkflowRunHold,
    NewWorkflowRunHoldRejection, NewWorkflowScript, NewWorkspaceAttachment, ObservationOrigin,
    OpenWorkflowQuestion, OrientationCard, OrientationCardLifecycle, OrientationCardLifecycleKind,
    PendingChannelLinkCommand, PendingChannelOrigin, PendingLinkCommandOutcome,
    PluginEnablementRecord, PluginRevisionRecord, PluginSettingsRecord, ProviderRoundReasoning,
    ProviderRoundRecord, ProviderRoundText, QueuedInputAdmission, QueuedMessageRefusal,
    RemovedSurfaceModule, ResumedScheduleRouting, Schedule, ScheduleCreator, ScheduleDelivery,
    ScheduleKind, ScheduleRun, ScheduleRunState, ScheduleRunTrigger, ScheduleRunUpdate,
    ScheduleScript, ScheduleStatus, ScheduleTrouble, ScriptFollowUp, ScriptResult, ScriptRun,
    SecretRecord, Session, SessionActivity, SessionDispatchBounds, SessionListing, SessionOrigin,
    SessionPolicy, SessionRuntime, SessionTurnActivity, SessionVariable, SkipReason, SourceCapture,
    SourceObservation, SpecialistOutcome, StoredRememberedAnswer, Surface, SurfaceAnnotation,
    SurfaceModule, TaskDefinition, Thread, ThreadBranch, ThreadState, ToolCallRecord, Topic,
    TopicSlug, Turn, TurnGraphRevisionRecord, TurnIsolation, TurnOpeningRecord, TurnState,
    UpdateSchedule, UpdateWorkflowScript, VetoedMessage, WORKFLOW_SCRIPT_RETURNED_EVENT,
    WorkflowCatalogueScope, WorkflowHoldSettlement, WorkflowJournalRecord, WorkflowModelIdentity,
    WorkflowRunEventRecord, WorkflowRunHoldAnswer, WorkflowRunHoldRecord,
    WorkflowRunHoldRejectionRecord, WorkflowRunModels, WorkflowRunRecord,
    WorkflowRunWorkerPlacement, WorkflowScriptLimits, WorkflowScriptRecord, WorkflowScriptVersion,
    WorkspaceAttachment,
};
pub use sqlite::turn_queue::TURN_STOP_REQUESTED;
pub use sqlite::{CommittedStore, PreparedStore, SqliteStorage};
pub use store::{
    AgentDefinitionStore, AgentMessageStore, ApprovalStore, AttachmentStore, AuditStore,
    BackgroundJobStore, ChannelLinkStore, ChannelQueueStore, CitationStore, ContextSnapshotStore,
    CurationAssertionStore, DeliveryStore, MaterialStore, MessageStore, ObservationStore,
    OrientationCardStore, PluginStore, ProviderRoundStore, ScheduleStore, SecretStore,
    SessionStore, SessionVariableStore, SkillActivationStore, Storage, SurfaceAnnotationStore,
    SurfaceStore, TaskDefinitionStore, ThreadStore, ToolCallStore, TopicDeletion, TopicStore,
    TurnGraphStore, TurnOpeningStore, TurnStore, WorkflowStore, WorkspaceAttachmentStore,
};

// The turn queue: messages held behind a running turn.
pub use model::name_acted_on;
pub use model::{
    NewQueuedTurnInput, PromptCacheObservation, QueuedApiRequest, QueuedTurnInput,
    QueuedTurnOptions,
};
// The model calls the audit record holds, as a list reads them.
pub use model::{
    INSTALLED_PROGRAM_TURN_EVENT, ModelCallFilter, ModelCallPage, ModelCallRecord, ModelCallTotals,
    NewModelCall, ProgramTurnCalls, TurnCost,
};
pub use store::TurnQueueStore;
