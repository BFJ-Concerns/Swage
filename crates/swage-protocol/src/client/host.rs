//! Capabilities of the gateway and its host.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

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
/// cannot refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum HostSandboxGap {
    /// The gateway's own API, which takes a request from its own machine as
    /// the person's. A command reaches it where it shares the host's
    /// network. Refusing it needs Linux 6.7.
    GatewayApi,
    /// Local sockets that have no file, such as an X display's. A command
    /// reaches them where it shares the host's network. Refusing them needs
    /// Linux 6.12.
    AbstractSockets,
    /// Local sockets by their path, whatever the network. The sandbox hides
    /// those it finds as it starts, and a command run without isolation has
    /// none hidden. Refusing them all needs Linux 7.1.
    LocalSockets,
}

/// What keeps this machine's kernel from holding sandboxed commands to the
/// sandbox, under the settings of the install and of every topic and agent
/// as they stand: a gap that no turn's settings leave open is not told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
pub struct HostSandboxLimits {
    /// What a command can reach, the gateway's API first.
    pub gaps: Vec<HostSandboxGap>,
    /// What a command can do through each, for the person to read.
    pub finding: String,
    /// What closes them, and where the settings that can are, for the
    /// person to read.
    pub way_out: String,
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
    /// What this machine's kernel cannot refuse the sandboxed commands of
    /// some turn here. Absent where it refuses all it must.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<HostSandboxLimits>,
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
