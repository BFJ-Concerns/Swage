//! Host-side ownership of a tool call while its result is pending.
//!
//! An attended Stop asks the child to cancel and waits for its reply.
//! When its wait drops first, an in-flight call keeps the socket long
//! enough to send the cancel. An incomplete request frame is never
//! finished after cancellation: closing the socket prevents dispatch.

use std::time::Duration;

use tokio::sync::OwnedMutexGuard;

use crate::ipc::message::IpcMessage;
use crate::ipc::transport::IpcTransport;

/// Exclusive use of the transport for one dispatched tool call.
pub(crate) struct InFlightToolCall {
    /// `None` once the call has settled; the guard then releases normally.
    transport: Option<OwnedMutexGuard<Option<IpcTransport>>>,
    request_id: String,
    request_sent: bool,
    cancel_queued: bool,
}

impl InFlightToolCall {
    /// Take ownership of `transport` (which must hold a connection) for the
    /// call identified by `request_id`.
    pub(crate) fn new(
        transport: OwnedMutexGuard<Option<IpcTransport>>,
        request_id: String,
    ) -> Self {
        debug_assert!(transport.is_some(), "in-flight call needs a connection");
        Self {
            transport: Some(transport),
            request_id,
            request_sent: false,
            cancel_queued: false,
        }
    }

    pub(crate) fn transport(&mut self) -> &mut IpcTransport {
        self.transport
            .as_mut()
            .and_then(|guard| guard.as_mut())
            .expect("an in-flight call holds its connection until it settles")
    }

    pub(crate) async fn send(&mut self) -> Result<(), swage_core::SandboxError> {
        self.transport().flush_frame().await?;
        self.request_sent = true;
        Ok(())
    }

    pub(crate) fn request_sent(&self) -> bool {
        self.request_sent
    }

    pub(crate) async fn cancel(&mut self) -> Result<(), swage_core::SandboxError> {
        let cancel = IpcMessage::ToolCallCancel {
            request_id: self.request_id.clone(),
        };
        debug_assert!(self.request_sent);
        self.transport().queue(&cancel)?;
        self.cancel_queued = true;
        self.transport().flush_frame().await
    }

    /// The call reached its result — dropping it now sends no cancel.
    pub(crate) fn settle(mut self) {
        self.transport = None;
    }
}

impl Drop for InFlightToolCall {
    fn drop(&mut self) {
        let Some(mut guard) = self.transport.take() else {
            return;
        };
        if !self.request_sent {
            *guard = None;
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            *guard = None;
            return;
        };
        let request_id = std::mem::take(&mut self.request_id);
        let cancel_queued = self.cancel_queued;
        runtime.spawn(async move {
            let Some(transport) = guard.as_mut() else {
                return;
            };
            transport.abandon_tool_call(request_id.clone());
            let cleanup = tokio::time::timeout(Duration::from_millis(100), async {
                if cancel_queued {
                    transport.flush_frame().await
                } else {
                    transport
                        .send(&IpcMessage::ToolCallCancel { request_id })
                        .await
                }
            })
            .await;
            if !matches!(cleanup, Ok(Ok(()))) {
                tracing::warn!(?cleanup, "could not finish cancelling sandbox tool call");
                *guard = None;
            }
        });
    }
}
