//! A provider wrapper's two handlers, as a host standing the wrapper
//! around its provider calls invokes them. Like a provider adapter's
//! translations, the calls carry no session context: the session and turn a
//! call serves, where it serves one, ride in the request the handler is
//! handed. The exchange with the endpoint belongs to the caller's
//! cancellable provider future or stream, outside the isolate queue.

use std::sync::Arc;

use swage_protocol::plugin::provider_call::{
    ProviderCallReply, ProviderCallRequest, ReplyDecision, RequestDecision,
};

use super::{InvocationKind, PluginError, PluginHost, PluginRuntime};

impl PluginRuntime {
    /// Hand the wrapper `name` a request before it is sent, once for each
    /// attempt, and return what the wrapper decided. An error is not a
    /// decision: the caller sends nothing on one.
    pub async fn wrapper_request(
        &self,
        name: &str,
        request: &ProviderCallRequest,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<RequestDecision, PluginError> {
        self.invoke(InvocationKind::WrapperRequest, name, request, None, host)
            .await
    }

    /// Hand the wrapper `name` one part of a reply before the caller reads
    /// it, and return what the wrapper decided for that part. An error is
    /// not a decision: the caller reads no more of the reply on one.
    pub async fn wrapper_reply(
        &self,
        name: &str,
        reply: &ProviderCallReply,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<ReplyDecision, PluginError> {
        self.invoke(InvocationKind::WrapperReply, name, reply, None, host)
            .await
    }
}
