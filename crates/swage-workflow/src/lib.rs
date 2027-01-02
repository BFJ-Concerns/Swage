//! Deterministic JavaScript orchestration with journal-backed replay.

mod engine;
mod host;
mod host_calls;
mod model;
mod model_role;
mod recovery;

#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;

pub use engine::{
    EngineLimits, ScriptCapabilities, ScriptMeta, WorkflowEngine, WorkflowEngineError,
    parse_workflow, script_meta,
};
pub use host::{
    AgentCallRequest, AgentCallResult, AgentSessionRef, AwaitEventRequest, DiscussionOpen,
    EffectPayload, EffectReceipt, EventDelivery, GateRequest, HeldWorkerOpen, HoldRequest,
    ResolvedWorkerPlacement, RunEventPost, SpecialistReply, SpecialistRequest, SpecialistResult,
    WorkerLiveness, WorkflowCallRequest, WorkflowHost, WorkflowHostError, WorktreeCompletion,
};
pub use model::EffectKind;
pub use model_role::{ModelRole, RoleModels};
pub use recovery::{EffectRecoveryHost, recover_started_effect};

/// The engine identity recorded on durable workflow runs.
pub use swage_isolate::{Termination, engine_version};

/// The hash a journal entry records of the host call it answers.
pub use swage_core::journal_args_hash;
