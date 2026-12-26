//! Servers added to this installation. Adding a server grants neither its
//! tools nor its logins. Grants name individual tools and stored logins.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddMcpServerRequest {
    pub name: String,
    pub connection: McpConnection,
}

/// A command and its arguments are separate, public parts of the definition.
/// A credential belongs in a stored login, never in an argument or URL.
#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpConnection {
    Stdio {
        command: String,
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        args: Vec<String>,
        /// Environment variable to stored login id.
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        logins: BTreeMap<String, Uuid>,
    },
    StreamableHttp {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        login: Option<McpHttpLogin>,
    },
}

#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpHttpLogin {
    Bearer {
        id: Uuid,
    },
    /// Absent until the person completes browser sign-in.
    #[serde(rename = "oauth")]
    OAuth {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        id: Option<Uuid>,
    },
}

#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct McpServer {
    /// Assigned by the gateway. Replacing the command or destination gives
    /// the replacement a fresh identity, even under the same display name.
    pub id: Uuid,
    pub definition: AddMcpServerRequest,
}
