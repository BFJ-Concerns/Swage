//! The connection belongs to the operation that needs it. In particular,
//! a login allowed once and a question sent by a legacy server cannot
//! escape into another call on the same server.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rmcp::model::{
    ClientConfig, ElicitRequestParams, ElicitResult, ElicitationCapability,
    FormElicitationCapability, Implementation, ProtocolVersion, UrlElicitationCapability,
};
use rmcp::service::{ClientInitializeError, NotificationContext, RequestContext, RunningService};
use rmcp::transport::IntoTransport;
use rmcp::transport::auth::{AuthError, AuthorizationManager, CredentialStore, OAuthHttpClient};
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, ErrorData, RoleClient};
use swage_core::ToolError;
use swage_protocol::client::mcp::McpServer;
use swage_tool::{context::ToolContext, tool::Tool};
use tokio::sync::watch;
use tokio_util::sync::DropGuard;
use uuid::Uuid;

use crate::Listing;

/// The gateway supplies its outbound TLS client and a SecretManager-backed
/// store bound to the login id, resource URL and issuer. Browser callbacks
/// and refreshes write through that same store. No tokens in server settings.
pub async fn oauth(
    resource: &str,
    issuer: &str,
    http: Arc<dyn OAuthHttpClient>,
    login: impl CredentialStore + 'static,
) -> Result<AuthorizationManager, AuthError> {
    let mut manager = AuthorizationManager::new_with_oauth_http_client(resource, http).await?;
    manager.set_expected_issuer(issuer)?;
    manager.set_credential_store(login);
    Ok(manager)
}

pub enum Usage<'a> {
    /// Fetch every page under one deadline, off the conversation path.
    List,
    /// Record the server id and original name against this tool call before
    /// sending it. The dispatcher already records arguments, result and outcome.
    Call {
        record_id: Uuid,
        original: &'a str,
        // These three also form the gateway's NamingCall when obtaining a login.
        tool: &'a dyn Tool,
        arguments: &'a serde_json::Value,
        context: &'a dyn ToolContext,
    },
}

/// Bound to one run. Discovery must respect the same sandbox, destination
/// and login restrictions as calls. A server added by an agent cannot
/// confer more than the limits handed on by that agent.
#[async_trait]
pub trait Host: Send + Sync {
    /// Recheck the saved identity and settle access through TurnAccess
    /// before opening anything. Resolve login ids only at the destination
    /// (stdio environment or HTTP authorisation). Never inherit host secrets.
    /// Start the sandboxed command with pipes or open Streamable HTTP using
    /// Swage's outbound client. Cancellation during startup also ends the child.
    async fn acquire(&self, server: &McpServer, usage: Usage<'_>) -> Result<Lease, ToolError>;

    /// Bound startup (including discovery) and a server's reply separately.
    fn startup_timeout(&self) -> Duration;
    fn reply_timeout(&self) -> Duration;
}

/// The supervisor owns the child and watches the guard's token. On release
/// it closes stdin, then stops and reaps a child that outstays its grace
/// period. Dropping the SDK service cancels the protocol reader too.
pub struct Lease {
    service: RunningService<RoleClient, Client>,
    _release: DropGuard,
}

impl Lease {
    /// The guard is live even while starting. Both transports probe with
    /// server/discover before falling back to the older handshake.
    pub async fn open<E, A>(
        client: Client,
        transport: impl IntoTransport<RoleClient, E, A>,
        release: DropGuard,
    ) -> Result<Self, Box<ClientInitializeError>>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        let mode = ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        };
        let service = client.serve_with_lifecycle(transport, mode).await?;
        Ok(Self {
            service,
            _release: release,
        })
    }

    pub fn service(&self) -> &RunningService<RoleClient, Client> {
        &self.service
    }
}

/// The gateway binds this to QuestionOwner::Turn and the tool call's
/// record id in the session question queue. Form answers carry validated
/// fields, URL answers confirm the person's own action. Neither is a
/// remembered approval. A cancelled call withdraws its pending questions.
#[async_trait]
pub trait Questions: Send + Sync {
    async fn ask(&self, request: ElicitRequestParams) -> Result<ElicitResult, ErrorData>;
}

pub struct Client {
    pub questions: Option<Arc<dyn Questions>>,
    pub listing: watch::Sender<Listing>,
}

impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        let mut config = ClientConfig::new(
            Default::default(),
            Implementation::new("Swage", env!("CARGO_PKG_VERSION")),
        );
        if self.questions.is_some() {
            config.capabilities.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new())
                    .with_url(UrlElicitationCapability::new()),
            );
        }
        config
    }

    // RunningService::call_tool routes both input_required rounds and
    // legacy elicitation/create requests here.
    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let cancelled = || ErrorData::internal_error("Question cancelled", None);
        let questions = self.questions.as_ref().ok_or_else(cancelled)?;
        tokio::select! {
            () = context.ct.cancelled() => Err(cancelled()),
            answer = questions.ask(request) => answer,
        }
    }

    async fn on_tool_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.listing.send_replace(Listing::Changed);
    }
}
