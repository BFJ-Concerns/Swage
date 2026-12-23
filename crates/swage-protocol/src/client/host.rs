//! Capabilities of the gateway and its host.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::settings::SandboxNetwork;

/// Why this machine cannot run the per-turn sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum HostSandboxProblem {
    /// Bubblewrap is not on the gateway's `PATH`.
    Missing,
    /// Bubblewrap is installed but cannot start a sandbox here, as when the
    /// kernel refuses it the namespaces it needs.
    CannotStart,
}

/// Something outside the sandbox that a sandboxed command must be refused,
/// since it can act as the person through it, and that this machine's kernel
/// cannot refuse one sharing the host's network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum HostSandboxGap {
    /// The gateway's own API, which takes a request from its own machine as
    /// the person's. Refusing it needs Linux 6.7 with Landlock enabled.
    GatewayApi,
    /// Local sockets that have no file, such as an X display's. Refusing
    /// them needs Linux 6.12 with Landlock enabled.
    AbstractSockets,
}

/// Whether turns on this install can run in the sandbox, as the gateway
/// found when it started, and whether the install asks for it. A machine
/// that cannot sandbox leaves two ways out: make bubblewrap work and restart
/// the gateway, or turn the sandbox off for the install, a recorded
/// relaxation. Until one is taken, an attended turn asks before it runs
/// without isolation, and an approval lets the session's later attended
/// turns whose sandbox cannot start run so without asking; an unattended or
/// delegated turn fails —
/// unless `allow_degraded_execution` lets turns run so without asking. A
/// topic or agent may set either differently for itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct HostSandboxResponse {
    /// What stops the sandbox here; absent where it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<HostSandboxProblem>,
    /// Bubblewrap's or the system's own account of the problem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Whether the install's own settings run turns in the sandbox. A topic
    /// or an agent may still turn it off for itself.
    pub sandbox_enabled: bool,
    /// Whether the install's configuration lets a turn whose sandbox cannot
    /// start run without it, without asking anyone
    /// (`sandbox.allow_degraded_execution`).
    pub allow_degraded_execution: bool,
    /// What the install's own settings let a sandboxed command reach on the
    /// network. A topic or an agent may set it otherwise for itself.
    pub sandbox_network: SandboxNetwork,
    /// What this machine's kernel cannot refuse a sandboxed command while
    /// it shares the host's network (`sandbox_network` is `open`). Any other
    /// network setting closes these. Absent where the kernel refuses all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<Vec<HostSandboxGap>>", optional)]
    pub cannot_refuse: Vec<HostSandboxGap>,
    /// Whether the SSH agent offered to sandboxed commands currently lists
    /// no identities. Absent when no agent answered or sandboxing is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_agent_empty: Option<bool>,
}

/// Capabilities available through the gateway's configured defaults.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, TS)]
pub struct WorkflowCapabilitiesResponse {
    pub text: bool,
    pub vision: bool,
    pub embeddings: bool,
    pub image_generation: bool,
    pub tts: bool,
    pub transcription: bool,
}
