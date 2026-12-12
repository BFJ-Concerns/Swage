//! A provider wrapper's two handlers, as a host standing the wrapper
//! around its provider calls invokes them. Like a provider adapter's
//! translations, the calls carry no session context: the session and turn a
//! call serves, where it serves one, ride in the request the handler is
//! handed. The exchange with the endpoint belongs to the caller's
//! cancellable provider future or stream, outside the isolate queue.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use swage_protocol::plugin::provider_call::{
    ProviderCallReply, ProviderCallRequest, ReplyDecision, RequestDecision,
};

use super::{InvocationKind, PluginError, PluginHost, PluginRuntime, ProgramId};

impl PluginRuntime {
    /// Hand the wrapper `name` a request before it is sent, once for each
    /// attempt, and return what the wrapper decided with the program that
    /// decided it. An error is not a decision: the caller sends nothing on
    /// one.
    pub async fn wrapper_request(
        &self,
        name: &str,
        request: &ProviderCallRequest,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<(RequestDecision, ProgramId), PluginError> {
        self.wrapper_request_entering(name, request, host, Arc::default())
            .await
    }

    /// Also expose which program entered the handler if the awaiting caller goes away.
    pub async fn wrapper_request_entering(
        &self,
        name: &str,
        request: &ProviderCallRequest,
        host: Option<Arc<dyn PluginHost>>,
        entered: Arc<AtomicU64>,
    ) -> Result<(RequestDecision, ProgramId), PluginError> {
        let decision = self
            .invoke_entering(
                InvocationKind::WrapperRequest,
                name,
                request,
                None,
                host,
                Arc::clone(&entered),
                None,
            )
            .await?;
        Ok((decision, ProgramId(entered.load(Ordering::SeqCst))))
    }

    /// Identify the live program that entered a request handler.
    pub fn entered_wrapper_program(entered: &AtomicU64) -> Option<ProgramId> {
        let id = entered.load(Ordering::SeqCst);
        (id != 0).then_some(ProgramId(id))
    }

    /// Tell the reply handler that a call is over and discard its answer.
    pub async fn wrapper_unfinished(
        &self,
        name: &str,
        reply: &ProviderCallReply,
        program: ProgramId,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<(), PluginError> {
        self.invoke_entering::<serde::de::IgnoredAny>(
            InvocationKind::WrapperReply,
            name,
            reply,
            None,
            host,
            Arc::default(),
            Some(program),
        )
        .await
        .map(|_| ())
    }

    /// Hand the wrapper `name` one part of a reply before the caller reads
    /// it, in the program that decided the call's request, and return what
    /// the wrapper decided for that part. Where the isolate has since ended
    /// that program the part reaches no handler and the answer is
    /// [`PluginError::ProgramEnded`]. An error is not a decision: the
    /// caller reads no more of the reply on one.
    pub async fn wrapper_reply(
        &self,
        name: &str,
        reply: &ProviderCallReply,
        program: ProgramId,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<ReplyDecision, PluginError> {
        self.invoke_entering(
            InvocationKind::WrapperReply,
            name,
            reply,
            None,
            host,
            Arc::default(),
            Some(program),
        )
        .await
    }
}
