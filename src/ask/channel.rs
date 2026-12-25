//! Trusted UI isolation channel (`RFC-0001 R16`) for [`crate::AskTool`].
//!
//! All user interaction passes strictly through [`oms_contracts::HostUiRequest`] and
//! [`oms_contracts::HostUiResponse`]. Capability approvals (`ApprovalRequest` /
//! `TrustedApprovalChannel`) are intentionally excluded by type construction.

use std::fmt;

use async_trait::async_trait;
use oms_contracts::{HostUiRequest, HostUiResponse};
use oms_sdk::SdkError;
use tokio::sync::{mpsc, oneshot};

/// Maximum queued interactive UI requests accepted by [`ChannelHostUiBridge`] (`CS-37`).
pub const MAX_HOST_UI_QUEUE_CAPACITY: usize = 64;

/// Non-security interactive host UI transport strictly isolated from approval channels (`R16`).
#[async_trait]
pub trait HostUiChannel: Send + Sync {
    /// Returns `true` only when a live interactive human-facing UI surface is attached.
    ///
    /// Returning `false` causes [`crate::AskTool`] to fail closed without prompting (`CS-34`).
    fn is_interactive(&self) -> bool;

    /// Dispatch one non-security [`HostUiRequest`] and await the frontend's [`HostUiResponse`].
    async fn request(&self, request: HostUiRequest) -> Result<HostUiResponse, SdkError>;
}

/// Fail-closed non-interactive / headless [`HostUiChannel`] (`CS-34`).
///
/// Unconditionally denies every interactive `ask` invocation with [`SdkError::CapabilityDenied`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HeadlessHostUiChannel;

#[async_trait]
impl HostUiChannel for HeadlessHostUiChannel {
    fn is_interactive(&self) -> bool {
        false
    }

    async fn request(&self, _request: HostUiRequest) -> Result<HostUiResponse, SdkError> {
        Err(SdkError::CapabilityDenied(
            "ask tool requires an interactive host UI; headless/non-interactive execution is denied"
                .to_owned(),
        ))
    }
}

/// One in-flight [`HostUiRequest`] awaiting a reply from a host frontend.
pub struct PendingHostUiInteraction {
    request: HostUiRequest,
    reply_tx: oneshot::Sender<Result<HostUiResponse, SdkError>>,
}

impl fmt::Debug for PendingHostUiInteraction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingHostUiInteraction")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl PendingHostUiInteraction {
    /// Inspect the pending [`HostUiRequest`].
    pub fn request(&self) -> &HostUiRequest {
        &self.request
    }

    /// Complete the interaction with a [`HostUiResponse`].
    ///
    /// Returns `Err(response)` if the waiting caller cancelled or timed out.
    pub fn respond(self, response: HostUiResponse) -> Result<(), HostUiResponse> {
        self.reply_tx
            .send(Ok(response))
            .map_err(|returned| match returned {
                Ok(resp) => resp,
                Err(_) => HostUiResponse::Dismissed {
                    request_id: request_id_of(&self.request).to_owned(),
                },
            })
    }

    /// Fail the interaction with an explicit [`SdkError`] (e.g. frontend closed or cancelled).
    pub fn fail(self, error: SdkError) -> Result<(), SdkError> {
        self.reply_tx
            .send(Err(error))
            .map_err(|returned| match returned {
                Err(err) => err,
                Ok(_) => {
                    SdkError::Cancelled("ask caller dropped before failure delivery".to_owned())
                }
            })
    }
}

/// Async bounded bridge implementing [`HostUiChannel`] for interactive frontends (TUI, ACP, RPC).
#[derive(Clone)]
pub struct ChannelHostUiBridge {
    tx: mpsc::Sender<PendingHostUiInteraction>,
}

impl fmt::Debug for ChannelHostUiBridge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChannelHostUiBridge")
            .field("is_closed", &self.tx.is_closed())
            .finish()
    }
}

/// Frontend-side receiver paired with a [`ChannelHostUiBridge`].
pub struct HostUiBridgeHandle {
    rx: mpsc::Receiver<PendingHostUiInteraction>,
}

impl fmt::Debug for HostUiBridgeHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostUiBridgeHandle")
            .finish_non_exhaustive()
    }
}

impl ChannelHostUiBridge {
    /// Construct a bounded `(ChannelHostUiBridge, HostUiBridgeHandle)` pair.
    ///
    /// `capacity` is clamped to `1..=MAX_HOST_UI_QUEUE_CAPACITY` (`CS-37`).
    pub fn pair(capacity: usize) -> (Self, HostUiBridgeHandle) {
        let bounded = capacity.clamp(1, MAX_HOST_UI_QUEUE_CAPACITY);
        let (tx, rx) = mpsc::channel(bounded);
        (Self { tx }, HostUiBridgeHandle { rx })
    }
}

#[async_trait]
impl HostUiChannel for ChannelHostUiBridge {
    fn is_interactive(&self) -> bool {
        !self.tx.is_closed()
    }

    async fn request(&self, request: HostUiRequest) -> Result<HostUiResponse, SdkError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let pending = PendingHostUiInteraction { request, reply_tx };
        self.tx.send(pending).await.map_err(|_| {
            SdkError::CapabilityDenied(
                "interactive host UI channel closed; refusing to proceed headless".to_owned(),
            )
        })?;
        reply_rx.await.map_err(|_| {
            SdkError::Cancelled("interactive host UI closed before replying".to_owned())
        })?
    }
}

impl HostUiBridgeHandle {
    /// Receive the next pending [`HostUiRequest`] submitted by [`crate::AskTool`].
    pub async fn next_request(&mut self) -> Option<PendingHostUiInteraction> {
        self.rx.recv().await
    }

    /// Close the frontend handle so subsequent [`HostUiChannel::is_interactive`] checks fail closed.
    pub fn close(&mut self) {
        self.rx.close();
    }
}

/// Extract the correlation `request_id` carried by any [`HostUiRequest`] variant.
pub fn request_id_of(request: &HostUiRequest) -> &str {
    match request {
        HostUiRequest::SelectOption { request_id, .. }
        | HostUiRequest::PromptInput { request_id, .. }
        | HostUiRequest::Notify { request_id, .. } => request_id,
    }
}

/// Extract the correlation `request_id` carried by any [`HostUiResponse`] variant.
pub fn response_id_of(response: &HostUiResponse) -> &str {
    match response {
        HostUiResponse::OptionSelected { request_id, .. }
        | HostUiResponse::InputProvided { request_id, .. }
        | HostUiResponse::Acknowledged { request_id }
        | HostUiResponse::Dismissed { request_id } => request_id,
    }
}
