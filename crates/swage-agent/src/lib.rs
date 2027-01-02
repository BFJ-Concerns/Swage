//! Agent runtime for the Swage framework.
//!
//! Provides the single-agent execution loop that ties together the LLM provider,
//! tool system, hooks, safety layer, and persistence into a coherent agent.

pub mod agent;
pub mod approval;
pub mod builder;
pub mod cancel;
pub mod closing_account;
pub mod compaction;
pub mod config;
pub mod context;
pub mod context_transfer;
pub mod continuation;
pub mod delegation;
pub mod error;
pub mod event;
pub mod expiry;
pub mod extraction;
pub mod failure_explanation;
pub mod judge;
pub mod mailbox;
pub mod message;
pub mod model_call;
pub mod repeated_failures;
pub mod request_input;
pub mod router;
pub mod schema_contract;
mod stopped_call;
mod tool_questions;

#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;

// Public re-exports — the primary surface for consumers.
pub use agent::Agent;
pub use agent::CutShort;
pub use agent::hosted_turn::{
    ActionReview, HostedToolResult, HostedTurn, NO_LONGER_WANTED, OwnCall, OwnCallEnd,
    ProposedAction,
};
pub use approval::{ApprovalChannelRegistrar, ApprovalDecision};
pub use builder::AgentBuilder;
pub use config::{AgentConfig, CompactionThreshold};
pub use context_transfer::TransferredContext;
pub use delegation::{
    ActiveDelegation, ActiveDelegations, ChildStart, DelegatedAssembly, DelegatedAssemblyError,
    DelegatedChildContinuation, DelegationContextAssembler, DelegationExecutor, DelegationHandler,
    DelegationOutcome, DelegationSnapshotRecorder, DetachedDelegation, ObserveDelegatedEnd,
    ObserveWrittenResult, STOPPED_DELEGATE, active_delegations,
};
pub use error::AgentError;
pub use event::{AgentEvent, ProviderRoundOutcome};
pub use expiry::{DEFAULT_EXPIRY_INTERVAL, DEFAULT_MESSAGE_TTL};
pub use failure_explanation::FailureExplanation;
pub use judge::{
    JUSTIFICATION_DESCRIPTION, JUSTIFICATION_PARAMETER, JudgeRequest, JudgeVerdict, Judgement,
    RequestJudge, RequestedReach, SharedRequestJudge,
};
pub use mailbox::{MailboxContents, check_mailbox};
pub use message::{ErrorResponse, OutboundMessage, TurnRequest};
pub use model_call::{
    ModelCallSteps, ModelReply, ModelRequest, ReplyCalls, StepMessage, accept_reply,
    accept_request, accept_request_value, model_request,
};
pub use router::MessageRouter;
