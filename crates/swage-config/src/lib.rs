// Hierarchical TOML configuration with cascade merging, instruction assembly,
// and validation for the Swage platform.

pub mod agent_guidance;
pub mod agent_set_endpoints;
pub mod discovery;
pub mod effort_control;
pub mod error;
pub mod instructions;
mod masked_string;
pub mod merge;
pub mod model;
pub mod model_connection;
pub mod model_listing;
mod preset_file;
pub mod prompt_rule;
pub mod provider_calls;
pub mod resolve;
pub mod skill;
pub mod validation;

/// Reserved identity used for bare workflow workers.
///
/// It must never resolve an authored agent directory or appear in discovery.
pub const RESERVED_WORKFLOW_AGENT_ID: &str = "__workflow_ephemeral__";

// ---------------------------------------------------------------------------
// Re-exports — public surface of the crate
// ---------------------------------------------------------------------------

// Resolved config types
pub use masked_string::MaskedString;
pub use model::{
    AccessGateMode, AttachmentsConfig, BrowserScreenshotPolicy, BrowserToolConfig,
    CapabilitySource, ChannelsConfig, Checked, CheckedCapabilities, CommunicationConfig,
    ContextConfig, ContextTransferConfig, ContextTransferField, ContextTransferMode,
    ContextTransferTargetConfig, EffortParameters, GenerationConfig, GenerationPresetConfig,
    HierarchyLevel, HitlConfig, InstructionLayout, JudgeConfig, ListedCapabilities, LogLevel,
    LoggingConfig, MemoryConfig, ModelAnswers, ModelCapabilitiesConfig, ModelCatalogConfig,
    ModelEndpointConfig, ModelPricing, ObservabilityConfig, OpenAiApi, OutputConfig,
    PlaintextCredentialPolicy, PricingConfig, Protocol, ProviderCatalogConfig,
    ProviderEndpointConfig, ProviderRoute, PythonExecuteToolConfig, PythonRuntimePolicy,
    QuestionTimers, ReasoningReplay, RequireApprovalEntry, ResolvedConfig, SandboxConfig,
    SandboxNetwork, ScopedToolLists, SearchProviderConfig, ServerConfig, SessionsConfig,
    SettledAnswer, Sourced, TelegramChannelConfig, ToolConfig, ToolPermissionConfig, VoiceConfig,
    is_openais_own, resolve_provider_route,
};

pub use agent_set_endpoints::{
    AGENT_SET_ENDPOINTS_FILE, AgentSetEndpoints, EndpointChosenBy, SEARCH_ADDRESS_SETTING,
    provider_address_setting,
};
pub use model_connection::{KeyMark, ModelConnection, ModelServer, ProviderAccount};
pub use model_listing::{CheckApi, ListingEndpoint, ModelListings, listing_key};
pub use provider_calls::{PROVIDER_CALLS_FILE, PlacedWrapper, ProviderCallPlacement};

// Error types
pub use error::{ConfigError, ConfigProblem, ConfigProblemKind};

// Discovery
pub use discovery::{
    DiscoveredTopic, discover, discover_agents, effective_root_path, resolve_root,
};

// Merge types — PartialConfig for programmatic overlays (task definitions)
pub use merge::PartialConfig;

// Resolution pipeline — primary public API
pub use resolve::{
    apply_overlay, configuration_hierarchy, load_resolved_config, load_resolved_config_from,
    load_running_config, load_running_config_from, load_running_config_with_listing_problem,
    overlay_scope_configuration, overlay_scope_layers, validate_files,
};
