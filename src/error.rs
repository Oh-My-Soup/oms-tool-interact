//! Unified error types and [`oms_sdk::SdkError`] mappings for `oms-tool-interact`.

use oms_contracts::ContractError;
use oms_sdk::SdkError;
use thiserror::Error;

/// Error returned by interactive tools (`ask`, `todo`, `notes`) and their backing stores.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum InteractError {
    /// Caller provided invalid or malformed structured arguments.
    #[error("invalid `{field}`: {reason}")]
    InvalidInput {
        /// Name of the offending field or argument.
        field: &'static str,
        /// Safe human-readable validation failure reason.
        reason: String,
    },

    /// A bounded capacity or size invariant (`CS-37`) was exceeded.
    #[error("limit exceeded for `{field}`: actual {actual} exceeds maximum {max}")]
    LimitExceeded {
        /// Name of the bounded field or collection.
        field: &'static str,
        /// Configured upper bound.
        max: usize,
        /// Observed value that violated the bound.
        actual: usize,
    },

    /// Interactive user prompt denied fail-closed in non-interactive or headless mode (`CS-34`).
    #[error("interactive UI unavailable: {reason}")]
    NonInteractiveDenied {
        /// Explanation of why interactive prompting was refused.
        reason: String,
    },

    /// Host UI channel returned a mismatched, malformed, or out-of-range [`oms_contracts::HostUiResponse`].
    #[error("host UI protocol violation: {reason}")]
    HostUiProtocolViolation {
        /// Description of the violated `HostUiRequest`/`HostUiResponse` invariant.
        reason: String,
    },

    /// User dismissed the dialog or cooperative cancellation was signalled.
    #[error("operation cancelled: {reason}")]
    Cancelled {
        /// Cancellation reason.
        reason: String,
    },

    /// Interactive prompt exceeded its configured timeout budget.
    #[error("interactive prompt timed out after {timeout_ms} ms")]
    TimedOut {
        /// Timeout duration in milliseconds.
        timeout_ms: u64,
    },

    /// Requested entity (`todo`, `session_note`, etc.) was not found.
    #[error("{entity} not found: `{id}`")]
    NotFound {
        /// Logical entity kind.
        entity: &'static str,
        /// Missing identifier.
        id: String,
    },

    /// Caller attempted to create an entity whose identifier already exists.
    #[error("duplicate {entity} id: `{id}`")]
    DuplicateId {
        /// Logical entity kind.
        entity: &'static str,
        /// Conflicting identifier.
        id: String,
    },

    /// State transition or parent/child structural invariant was violated.
    #[error("invalid transition ({from} -> {to}): {reason}")]
    InvalidTransition {
        /// Source state or structural context.
        from: String,
        /// Target state or structural context.
        to: String,
        /// Explanation of why the transition was refused.
        reason: String,
    },

    /// Persistence or confined filesystem operation failed.
    #[error("storage error during {context}: {reason}")]
    Storage {
        /// Operation context label.
        context: &'static str,
        /// Safe error details.
        reason: String,
    },

    /// Underlying `oms-contracts` domain contract validation error.
    #[error("contract error: {0}")]
    Contract(#[from] ContractError),

    /// Underlying `oms-sdk` runtime error.
    #[error("sdk error: {0}")]
    Sdk(#[from] SdkError),
}

impl From<InteractError> for SdkError {
    fn from(error: InteractError) -> Self {
        match error {
            InteractError::InvalidInput { .. }
            | InteractError::LimitExceeded { .. }
            | InteractError::DuplicateId { .. }
            | InteractError::InvalidTransition { .. } => Self::InvalidArgument(error.to_string()),
            InteractError::NonInteractiveDenied { .. } => Self::CapabilityDenied(error.to_string()),
            InteractError::NotFound { .. } => Self::NotFound(error.to_string()),
            InteractError::Cancelled { .. } => Self::Cancelled(error.to_string()),
            InteractError::TimedOut { .. } => Self::TimedOut(error.to_string()),
            InteractError::HostUiProtocolViolation { .. } | InteractError::Storage { .. } => {
                Self::Internal(error.to_string())
            }
            InteractError::Contract(contract_err) => Self::Contract(contract_err),
            InteractError::Sdk(sdk_err) => sdk_err,
        }
    }
}
