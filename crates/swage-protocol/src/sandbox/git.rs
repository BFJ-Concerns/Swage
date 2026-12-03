//! One request and matching reply per connection to a placement's Git listener.
//! Both are length-prefixed JSON (big-endian u32). Bound the length before
//! allocating, including for refusals. Closing the stream abandons the request.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::hosting::{GitCredentialResponse, GitSignRequest, GitSignResponse};

/// The supervisor binds this name in the placement and projects the listener
/// at the same name under /run/swage in the worker view.
pub const SOCKET_NAME: &str = "git.sock";
pub const MAX_REQUEST_BYTES: u32 = 4 * 1024 * 1024;
pub const MAX_REPLY_BYTES: u32 = 256 * 1024;

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CredentialProtocol {
    Http,
    Https,
}

/// The listener identifies the lease. The gateway selects the operator
/// configuration from its live binding to the workspace grant.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum GitRequest {
    /// Git credential protocol fields. A worker directory cannot select a
    /// configuration on the host.
    Credential {
        protocol: CredentialProtocol,
        host: String,
        path: Option<String>,
        username: Option<String>,
    },
    Sign(GitSignRequest),
}

/// Credential material and signed content stay off the call record.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum GitReply {
    Credential(GitCredentialResponse),
    Sign(GitSignResponse),
}

/// Public Git settings installed read-only alongside the worker adapters.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerGitConfig {
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub signing: Option<WorkerSigningConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerSigningConfig {
    pub format: String,
    pub key: Option<String>,
    pub sign_commits: bool,
    pub sign_tags: bool,
}
