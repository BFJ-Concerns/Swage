//! Agent configuration types.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_core::ReasoningReplay;

/// How the gateway selected the directory tools run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolRootSource {
    WorkerPlacement,
    AttachedWorkspace,
    ManagedScratch,
}

/// Configuration for an agent instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default = "default_identical_failure_bound")]
    pub max_identical_tool_failures: u32,
    /// Unique identifier for this agent — propagated to all storage records.
    pub agent_id: String,
    /// Tokens shared by the request and reply, when the model's window
    /// is set by the person or listed by the provider.
    #[serde(default)]
    pub context_window: Option<u64>,
    /// When to trigger context compaction.
    pub compaction_threshold: CompactionThreshold,
    /// Arbitrary agent-level metadata.
    pub metadata: HashMap<String, Value>,
    /// JSON Schema to validate agent output against. When present, the agent
    /// validates its final response and retries on schema violations.
    pub output_schema: Option<Value>,
    /// Maximum number of validation retry attempts when output doesn't match
    /// the schema. 0 means no retries — first failure is final.
    pub max_output_retries: u32,
    /// Set when the caller resolves the working directory. The sandbox uses
    /// its source to distinguish managed scratch from a revocable grant.
    pub working_directory_source: Option<ToolRootSource>,
    /// Working directory exposed to tools executed within this agent.
    pub working_directory: PathBuf,
    /// Gateway-governed allowed path roots for tool execution.
    pub allowed_paths: Vec<PathBuf>,
    /// Those of `allowed_paths` held only for as long as the person leaves
    /// them attached, or their yes to them stands. A call's context carries none of them: what runs the
    /// call asks which still stand, so one taken away during the turn is
    /// closed to the next call.
    #[serde(default)]
    pub withdrawable_paths: Vec<PathBuf>,
    /// Writable runtime storage for tool-output artefacts, separate from workspaces.
    pub tool_output_directory: Option<PathBuf>,
    /// Optional generation controls loaded from the selected global preset.
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub stop_sequences: Option<Vec<String>>,
    pub generation_metadata: Option<Value>,
    /// How far reasoning a provider returned in its own form for sending
    /// back — signed thinking, encrypted reasoning, reasoning fields, thought
    /// signatures — is sent back to the model: on every request, within the
    /// turn's tool rounds only, or not at all. Every request unless the
    /// model's configuration says otherwise. The reasoning is recorded
    /// either way.
    #[serde(default = "reasoning_replayed_on_every_request")]
    pub reasoning_replay: ReasoningReplay,
    /// Whether the turn's model accepts reasoning a step supplied on an
    /// assistant message. Where it does not, the adapter leaves that
    /// reasoning out, so compaction does not count it.
    #[serde(default = "supplied_reasoning_accepted")]
    pub accepts_supplied_reasoning: bool,
    /// Configured model key or provider model identifier for this turn.
    ///
    /// When unset, providers use their own default model. Gateway-created
    /// agents set this from the effective conversation model so the request
    /// is routed to that model's provider.
    pub model_id: Option<String>,
    /// When true, the turn loop pre-approves every gate so tool, location,
    /// and hook approval prompts are bypassed. Mirrors the gateway-level
    /// `dangerously_skip_permissions` setting; intended for callers that
    /// have explicitly opted out of the approval system.
    #[serde(default)]
    pub skip_permissions: bool,
    /// The session's permission preset: unrestricted allows reach nobody has
    /// answered for and records it. Calls themselves are decided by the
    /// dispatcher's policy.
    #[serde(default)]
    pub permission_preset: swage_protocol::client::permission::PermissionPreset,
    /// Whether what the agent would change waits for the person's yes. No
    /// question is then skipped, and only the person answers one.
    #[serde(default)]
    pub ask_before_changes: bool,
    /// Whether this turn may pause for an operator approval decision.
    /// Unattended callers disable this while retaining normal tool grant
    /// evaluation and call auditing.
    #[serde(default = "approval_prompts_enabled_by_default")]
    pub approval_prompts_enabled: bool,
    /// Where this turn's questions are asked besides its session: the topic,
    /// schedule, task and agent the person can be offered an answer for.
    /// The session is the one the turn runs in, whatever this says.
    #[serde(default)]
    pub question_place: swage_protocol::client::question::QuestionPlace,
    /// What the person has already allowed for this session: the subjects
    /// of the remembered answers that apply to it, as the gateway read them
    /// when the turn began. A gate that asks about something one of them
    /// covers is passed without a prompt.
    #[serde(default)]
    pub remembered_answers: Vec<swage_protocol::client::question::QuestionSubject>,
    /// How long a pending message from this agent waits for delivery.
    #[serde(default = "default_message_lifetime_secs")]
    pub message_lifetime_secs: u64,
    /// How long each kind of question waits for an answer.
    #[serde(default)]
    pub question_timers: swage_config::HitlConfig,
    /// The request put to the model when its final round after tool rounds
    /// returns no text (`closing_account`). The authored text is the default;
    /// a gateway serving another variant of the request sets it here.
    #[serde(default = "default_closing_account_request")]
    pub closing_account_request: String,
    /// The frame around a tool result that is delivered material — a
    /// delegated agent's result. The authored frame is the default; a
    /// gateway serving another variant sets it here.
    #[serde(default)]
    pub delivered_material_frame: swage_core::DeliveredMaterialFrame,
    /// How many of the most recent images tool results carry reach the
    /// model as images on each request; the rest reach it as the text naming
    /// where each is saved. Zero for a model that reads no images.
    #[serde(default = "authored_recent_result_images")]
    pub recent_result_images: u32,
    /// Whether the turn's model reads images. A model that reads none is
    /// sent each image as a note that one was attached, and the turn's
    /// context is measured that way too.
    #[serde(default = "images_read_by_default")]
    pub reads_images: bool,
}

/// Window used when neither the model's settings nor its listing gives one.
pub const fn default_context_window() -> u64 {
    32_768
}

/// Reserve room for the reply without letting a large output limit take
/// more than a fifth of the window. This leaves the reply limit itself alone.
pub fn input_capacity(window: u64, reply: Option<u32>) -> u64 {
    let reserve = window / 5;
    window - reply.map_or(reserve, |limit| u64::from(limit).min(reserve))
}

const fn default_identical_failure_bound() -> u32 {
    3
}

const fn approval_prompts_enabled_by_default() -> bool {
    true
}

const fn supplied_reasoning_accepted() -> bool {
    true
}

const fn reasoning_replayed_on_every_request() -> ReasoningReplay {
    ReasoningReplay::EveryRequest
}

const fn images_read_by_default() -> bool {
    true
}

const fn authored_recent_result_images() -> u32 {
    swage_core::AUTHORED_RECENT_RESULT_IMAGES
}

fn default_closing_account_request() -> String {
    crate::closing_account::CLOSING_ACCOUNT_REQUEST.to_owned()
}

impl AgentConfig {
    /// Size used to plan cuts and bound the writing requests. Only a
    /// known window can rule out sending the remaining work.
    pub fn planning_window(&self) -> u64 {
        self.context_window.unwrap_or_else(default_context_window)
    }

    /// How the person chose for the session to run.
    pub fn permission_choice(&self) -> swage_protocol::client::permission::PermissionChoice {
        swage_protocol::client::permission::PermissionChoice {
            preset: self.permission_preset,
            ask_before_changes: self.ask_before_changes,
        }
    }

    /// Create a new config with sensible defaults.
    ///
    /// Call [`validate`][Self::validate] before using the config with an agent.
    pub fn new(agent_id: impl Into<String>) -> Self {
        Self {
            max_identical_tool_failures: default_identical_failure_bound(),
            agent_id: agent_id.into(),
            context_window: None,
            compaction_threshold: CompactionThreshold::for_window(default_context_window(), None),
            metadata: HashMap::new(),
            output_schema: None,
            max_output_retries: 3,
            working_directory_source: None,
            working_directory: PathBuf::new(),
            allowed_paths: Vec::new(),
            withdrawable_paths: Vec::new(),
            tool_output_directory: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            generation_metadata: None,
            reasoning_replay: reasoning_replayed_on_every_request(),
            accepts_supplied_reasoning: supplied_reasoning_accepted(),
            model_id: None,
            skip_permissions: false,
            permission_preset: Default::default(),
            ask_before_changes: false,
            approval_prompts_enabled: true,
            question_place: Default::default(),
            remembered_answers: Vec::new(),
            message_lifetime_secs: default_message_lifetime_secs(),
            question_timers: swage_config::HitlConfig::default(),
            closing_account_request: default_closing_account_request(),
            delivered_material_frame: swage_core::DeliveredMaterialFrame::authored(),
            recent_result_images: authored_recent_result_images(),
            reads_images: images_read_by_default(),
        }
    }

    /// Set the output schema and maximum retry count.
    ///
    /// When an output schema is configured, the agent validates its final
    /// response text against it and retries up to `max_retries` times on
    /// schema violations.
    pub fn with_output_schema(mut self, schema: Value, max_retries: u32) -> Self {
        self.output_schema = Some(schema);
        self.max_output_retries = max_retries;
        self
    }

    pub fn with_workspace(
        self,
        working_directory: impl Into<PathBuf>,
        allowed_paths: Vec<PathBuf>,
    ) -> Self {
        self.with_tool_root(
            working_directory,
            allowed_paths,
            ToolRootSource::AttachedWorkspace,
        )
    }

    pub fn with_tool_root(
        mut self,
        working_directory: impl Into<PathBuf>,
        allowed_paths: Vec<PathBuf>,
        source: ToolRootSource,
    ) -> Self {
        self.working_directory = working_directory.into();
        self.allowed_paths = allowed_paths;
        self.working_directory_source = Some(source);
        self
    }

    /// The allowed paths a call's context carries whatever happens during the
    /// turn: all but those that can be taken away.
    pub fn standing_paths(&self) -> Vec<PathBuf> {
        self.allowed_paths
            .iter()
            .filter(|path| !self.withdrawable_paths.contains(path))
            .cloned()
            .collect()
    }

    /// Validate the configuration.
    ///
    /// Returns `Err(AgentError::InvalidConfig(...))` if:
    /// - `agent_id` is empty
    /// - `output_schema` is present but not a valid JSON Schema
    pub fn validate(&self) -> Result<(), crate::AgentError> {
        if self.agent_id.is_empty() {
            return Err(crate::AgentError::InvalidConfig(
                "agent_id must not be empty".into(),
            ));
        }
        if self.working_directory_source.is_none() {
            return Err(crate::AgentError::InvalidConfig(
                "working_directory must be resolved with AgentConfig::with_workspace".into(),
            ));
        }
        // Compile the output schema eagerly to catch malformed schemas at
        // construction time rather than at the first validation attempt.
        if let Some(schema) = &self.output_schema {
            swage_core::json_schema_validator(schema).map_err(|e| {
                crate::AgentError::InvalidConfig(format!("output schema compilation failed: {e}"))
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_sets_defaults() {
        let config = AgentConfig::new("test-agent");
        assert_eq!(config.agent_id, "test-agent");
        assert_eq!(config.planning_window(), 32_768);
        assert_eq!(input_capacity(config.planning_window(), None), 26_215);
        assert_eq!(
            config.compaction_threshold,
            CompactionThreshold::TokenCount(20_972)
        );
        assert!(config.metadata.is_empty());
        assert!(config.working_directory_source.is_none());
        assert_eq!(config.working_directory, PathBuf::new());
        assert!(config.allowed_paths.is_empty());
    }

    #[test]
    fn validate_accepts_valid_config() {
        let config = AgentConfig::new("valid-agent").with_workspace("/tmp/swage-test", vec![]);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_empty_agent_id() {
        let config = AgentConfig::new("");
        let err = config.validate().unwrap_err();
        assert!(matches!(err, crate::AgentError::InvalidConfig(_)));
    }

    #[test]
    fn validate_rejects_unresolved_workspace() {
        let config = AgentConfig::new("agent");
        let err = config.validate().unwrap_err();
        assert!(matches!(err, crate::AgentError::InvalidConfig(_)));
        assert!(err.to_string().contains("working_directory"));
    }

    #[test]
    fn validate_leaves_relative_workspace_policy_to_the_turn_owner() {
        let config = AgentConfig::new("agent").with_workspace("relative", vec![]);
        config
            .validate()
            .expect("the turn owner decides whether its execution root is deliberate");
    }

    #[test]
    fn default_has_no_output_schema() {
        let config = AgentConfig::new("test");
        assert!(config.output_schema.is_none());
        assert_eq!(config.max_output_retries, 3);
    }

    #[test]
    fn with_output_schema_sets_both_fields() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "name": { "type": "string" } }
        });
        let config = AgentConfig::new("test").with_output_schema(schema.clone(), 2);
        assert_eq!(config.output_schema, Some(schema));
        assert_eq!(config.max_output_retries, 2);
    }

    #[test]
    fn validate_accepts_valid_output_schema() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "result": { "type": "string" },
                "score": { "type": "number" }
            },
            "required": ["result"]
        });
        let config = AgentConfig::new("test")
            .with_workspace("/tmp/swage-test", vec![])
            .with_output_schema(schema, 2);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_malformed_output_schema() {
        // A schema with an invalid type keyword should fail compilation.
        let schema = serde_json::json!({
            "type": "not-a-real-type"
        });
        let config = AgentConfig::new("test")
            .with_workspace("/tmp/swage-test", vec![])
            .with_output_schema(schema, 1);
        let err = config.validate().unwrap_err();
        match &err {
            crate::AgentError::InvalidConfig(msg) => {
                assert!(
                    msg.contains("output schema"),
                    "error should mention output schema, got: {msg}"
                );
            }
            other => panic!("expected InvalidConfig, got: {other:?}"),
        }
    }

    #[test]
    fn validate_accepts_config_without_output_schema() {
        let config = AgentConfig::new("test").with_workspace("/tmp/swage-test", vec![]);
        assert!(config.validate().is_ok());
    }
}

/// Threshold that triggers context compaction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CompactionThreshold {
    /// Compact when estimated token count exceeds this value.
    TokenCount(u64),
    /// Compact when message count in the active thread exceeds this value.
    MessageCount(u32),
}

impl CompactionThreshold {
    /// Start at 80% of the input capacity, leaving room for tools and
    /// uncertainty in the token count.
    pub fn for_window(window: u64, reply: Option<u32>) -> Self {
        let capacity = input_capacity(window, reply);
        Self::TokenCount(capacity - capacity.div_ceil(5))
    }
}

#[cfg(test)]
mod compaction_threshold_tests {
    use super::*;

    #[test]
    fn the_reply_reserve_follows_a_smaller_limit_and_caps_a_large_one() {
        assert_eq!(input_capacity(10_000, Some(500)), 9_500);
        assert_eq!(input_capacity(10_000, Some(50_000)), 8_000);
        assert_eq!(input_capacity(10_000, None), 8_000);
        assert_eq!(
            CompactionThreshold::for_window(10_000, Some(501)),
            CompactionThreshold::TokenCount(7_599)
        );
    }

    #[test]
    fn equality_same_variant_same_value() {
        assert_eq!(
            CompactionThreshold::TokenCount(1_000),
            CompactionThreshold::TokenCount(1_000)
        );
        assert_eq!(
            CompactionThreshold::MessageCount(50),
            CompactionThreshold::MessageCount(50)
        );
    }

    #[test]
    fn equality_same_variant_different_value() {
        assert_ne!(
            CompactionThreshold::TokenCount(1_000),
            CompactionThreshold::TokenCount(999)
        );
        assert_ne!(
            CompactionThreshold::MessageCount(50),
            CompactionThreshold::MessageCount(51)
        );
    }

    #[test]
    fn equality_different_variants() {
        // u64 and u32 can share the same numeric value — they are still different thresholds.
        assert_ne!(
            CompactionThreshold::TokenCount(100),
            CompactionThreshold::MessageCount(100),
        );
    }

    #[test]
    fn clone_produces_equal_value() {
        let token = CompactionThreshold::TokenCount(5_000);
        assert_eq!(token.clone(), token);

        let message = CompactionThreshold::MessageCount(200);
        assert_eq!(message.clone(), message);
    }

    #[test]
    fn serialisation_round_trip_token_count() {
        let original = CompactionThreshold::TokenCount(10_000);
        let json = serde_json::to_string(&original).expect("serialise TokenCount");
        let decoded: CompactionThreshold =
            serde_json::from_str(&json).expect("deserialise TokenCount");
        assert_eq!(original, decoded);
    }

    #[test]
    fn serialisation_round_trip_message_count() {
        let original = CompactionThreshold::MessageCount(250);
        let json = serde_json::to_string(&original).expect("serialise MessageCount");
        let decoded: CompactionThreshold =
            serde_json::from_str(&json).expect("deserialise MessageCount");
        assert_eq!(original, decoded);
    }
}

fn default_message_lifetime_secs() -> u64 {
    swage_config::CommunicationConfig::default().message_ttl_secs
}
