//! `oms-tool-interact` — Opt-in interactive `ask` structured forms, per-session `todo` task
//! checklists, and compaction-surviving `notes` tools for OMS v2 (`P1-23`, RFC-0001 §4.3–§4.4).
//!
//! # Security & Engineering Guarantees
//! - `#![forbid(unsafe_code)]` (`CS-15`, `CS-64`).
//! - **Trusted UI Isolation (`R16`)**: [`AskTool`] dispatches structured forms strictly across
//!   [`oms_contracts::HostUiRequest`] / [`oms_contracts::HostUiResponse`] via [`HostUiChannel`],
//!   never sharing channels or tokens with `TrustedApprovalChannel`.
//! - **Fail-Closed Non-Interactive Handling (`CS-34`)**: [`HeadlessHostUiChannel`] and closed
//!   channels unconditionally deny `ask` with `SdkError::CapabilityDenied`.
//! - **Atomic Confined Persistence**: [`ConfinedFileTodoStore`] and [`ConfinedFileNotesBackend`]
//!   persist per-session state atomically via `oms-platform-fs-safe` (`ConfinedRoot`) with
//!   bounded reads and zero symlink traversal.
//! - **Contract Alignment & Redaction (`CS-37`, `CS-54`, `CS-55`)**: [`NotesTool`] bridges
//!   directly to [`oms_contracts::SessionNote`] (`MAX_SESSION_NOTES`,
//!   `MAX_SESSION_NOTE_BODY_BYTES`), and secret scrubbing protects persisted notes, todos, and
//!   `Debug` output.

#![forbid(unsafe_code)]
#![warn(clippy::arithmetic_side_effects)]

pub mod ask;
pub mod error;
pub mod notes;
pub mod redaction;
pub mod todo;

use std::sync::Arc;

pub use ask::{
    ASK_TOOL_ID, AskAnswer, AskChoice, AskConfig, AskField, AskFieldId, AskInput, AskKind,
    AskRequestId, AskResult, AskTool, ChannelHostUiBridge, ConfirmFieldSpec,
    DEFAULT_ASK_TIMEOUT_MS, DEFAULT_CONFIRM_NO_LABEL, DEFAULT_CONFIRM_YES_LABEL,
    HeadlessHostUiChannel, HostUiBridgeHandle, HostUiChannel, MAX_ASK_ANSWER_BYTES,
    MAX_ASK_CHOICE_DESCRIPTION_BYTES, MAX_ASK_CHOICE_LABEL_BYTES, MAX_ASK_CHOICE_VALUE_BYTES,
    MAX_ASK_CHOICES, MAX_ASK_FIELD_ID_BYTES, MAX_ASK_FIELDS, MAX_ASK_MULTI_SELECT_TOGGLES,
    MAX_ASK_PLACEHOLDER_BYTES, MAX_ASK_PROMPT_BYTES, MAX_ASK_TEXT_RETRIES, MAX_ASK_TIMEOUT_MS,
    MAX_HOST_UI_QUEUE_CAPACITY, MIN_ASK_TIMEOUT_MS, MultiSelectFieldSpec, OptionNote,
    PendingHostUiInteraction, SelectFieldSpec, TextFieldSpec, ValidatedAskPlan,
    ask_input_schema_json, request_id_of, response_id_of,
};
pub use error::InteractError;
pub use notes::{
    ConfinedFileNotesBackend, InMemoryNotesBackend, MAX_NOTES_FILE_BYTES, NOTES_SCHEMA_VERSION,
    NOTES_TOOL_ID, NotesInput, NotesOp, NotesTool, NotesToolDetails, SessionNotesBackend,
    notes_input_schema_json, render_session_notes_markdown, session_notes_file_name,
    sort_session_notes,
};
use oms_contracts::{
    CapabilitySpec, ContractSlot, SessionId, ToolDescriptor, ToolInvocation, ToolOutput, TrustClass,
};
use oms_sdk::{RpcToolServer, SdkError, Tool, ToolExecutionContext, default_handshake_info};
use oms_wire::{WireLimits, proto::HandshakeInfo};
pub use redaction::{
    MAX_REDACTED_LITERALS, MIN_REDACTED_LITERAL_BYTES, REDACTED_MARKER, TextRedactor,
    scrub_generic_secret_patterns,
};
pub use todo::{
    AddTodoItem, ConfinedFileTodoStore, DEFAULT_TODO_HUD_VISIBLE_ITEMS, FieldUpdate,
    InMemoryTodoStore, MAX_TODO_BLOCKED_REASON_BYTES, MAX_TODO_DEPTH, MAX_TODO_FILE_BYTES,
    MAX_TODO_GROUP_BYTES, MAX_TODO_HUD_VISIBLE_ITEMS, MAX_TODO_ID_BYTES,
    MAX_TODO_ITEMS_PER_SESSION, MAX_TODO_NOTES_BYTES, MAX_TODO_TITLE_BYTES, TODO_SCHEMA_VERSION,
    TODO_TOOL_ID, TodoHudItem, TodoHudSnapshot, TodoInput, TodoItem, TodoItemId, TodoListState,
    TodoMutation, TodoMutationOutcome, TodoOp, TodoStatus, TodoStore, TodoTool, TodoToolDetails,
    UpdateTodoItem, project_todo_hud, session_todo_file_name, todo_input_schema_json,
};

/// Canonical OMS module identifier advertised in `oms-module.toml` and RPC `Hello`.
pub const MODULE_ID: &str = "oms/tool-interact";

/// Enforce non-empty `invocation.granted_capabilities` against session-scoped `SessionRead` /
/// `SessionAppend` grants (`RFC-0001 R13`, `CS-34`).
pub(crate) fn authorize_session_capabilities(
    tool_id: &str,
    session_id: SessionId,
    granted: &[CapabilitySpec],
    require_append: bool,
) -> Result<(), SdkError> {
    if granted.is_empty() {
        return Ok(());
    }
    let has_read = granted.iter().any(|cap| {
        matches!(
            cap,
            CapabilitySpec::SessionRead { session_scope }
                if session_scope.is_none() || *session_scope == Some(session_id)
        )
    });
    if !has_read {
        return Err(SdkError::CapabilityDenied(format!(
            "{tool_id} operation for session {} requires SessionRead capability",
            session_id.as_u64()
        )));
    }
    if require_append {
        let has_append = granted.iter().any(|cap| {
            matches!(
                cap,
                CapabilitySpec::SessionAppend { session_scope }
                    if session_scope.is_none() || *session_scope == Some(session_id)
            )
        });
        if !has_append {
            return Err(SdkError::CapabilityDenied(format!(
                "mutating {tool_id} operation for session {} requires SessionAppend capability",
                session_id.as_u64()
            )));
        }
    }
    Ok(())
}

/// Canonical OMS publisher identifier advertised in `oms-module.toml`.
pub const PUBLISHER_ID: &str = "oms-dev";

/// Semantic package version of `oms-tool-interact`.
pub const MODULE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Embedded `oms-module.toml` manifest for this tool module.
pub fn module_manifest_toml() -> &'static str {
    include_str!("../oms-module.toml")
}

/// Build the RPC [`HandshakeInfo`] advertised by `oms-tool-interact`.
pub fn handshake_info(limits: &WireLimits) -> HandshakeInfo {
    default_handshake_info(
        MODULE_ID,
        MODULE_VERSION,
        TrustClass::ConfinedNative,
        &[ContractSlot::Tool],
        limits,
    )
}

/// Combined Slot 3 router multiplexing [`AskTool`], [`TodoTool`], and [`NotesTool`].
#[derive(Debug, Clone)]
pub struct InteractPackRouter {
    ask: Arc<AskTool>,
    todo: Arc<TodoTool>,
    notes: Arc<NotesTool>,
}

impl InteractPackRouter {
    /// Construct a router from pre-configured `ask`, `todo`, and `notes` tool instances.
    pub fn new(ask: Arc<AskTool>, todo: Arc<TodoTool>, notes: Arc<NotesTool>) -> Self {
        Self { ask, todo, notes }
    }

    /// Borrow the underlying [`AskTool`].
    pub fn ask_tool(&self) -> &Arc<AskTool> {
        &self.ask
    }

    /// Borrow the underlying [`TodoTool`].
    pub fn todo_tool(&self) -> &Arc<TodoTool> {
        &self.todo
    }

    /// Borrow the underlying [`NotesTool`].
    pub fn notes_tool(&self) -> &Arc<NotesTool> {
        &self.notes
    }

    /// Return static [`ToolDescriptor`]s for `ask`, `todo`, and `notes` in deterministic order.
    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            self.ask.descriptor(),
            self.todo.descriptor(),
            self.notes.descriptor(),
        ]
    }

    /// Dispatch a [`ToolInvocation`] in-process to `ask`, `todo`, or `notes`.
    pub async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        match invocation.tool_id.as_str() {
            ASK_TOOL_ID => self.ask.execute(invocation, ctx).await,
            TODO_TOOL_ID => self.todo.execute(invocation, ctx).await,
            NOTES_TOOL_ID => self.notes.execute(invocation, ctx).await,
            other => Err(SdkError::NotFound(format!(
                "unknown interact pack tool_id `{other}` (expected `ask`, `todo`, or `notes`)"
            ))),
        }
    }

    /// Build a multiplexed [`RpcToolServer`] hosting `ask`, `todo`, and `notes`.
    pub fn build_rpc_server(&self) -> RpcToolServer {
        build_rpc_server(
            Arc::clone(&self.ask),
            Arc::clone(&self.todo),
            Arc::clone(&self.notes),
        )
    }
}

/// Build a ready-to-serve [`RpcToolServer`] hosting `ask`, `todo`, and `notes`.
pub fn build_rpc_server(
    ask_tool: Arc<AskTool>,
    todo_tool: Arc<TodoTool>,
    notes_tool: Arc<NotesTool>,
) -> RpcToolServer {
    let limits = WireLimits::default();
    RpcToolServer::new(handshake_info(&limits))
        .with_limits(limits)
        .with_tool(ask_tool)
        .with_tool(todo_tool)
        .with_tool(notes_tool)
}

#[cfg(test)]
mod manifest_tests {
    use oms_contracts::{CapabilitySpec, ModuleManifest, ModuleTransport};

    use super::*;

    #[test]
    fn embedded_module_manifest_parses_and_is_host_compatible() {
        let manifest = ModuleManifest::from_toml_str(module_manifest_toml()).unwrap();
        manifest.check_host_compatibility().unwrap();
        assert_eq!(manifest.module_id.as_str(), MODULE_ID);
        assert_eq!(manifest.publisher_id.as_str(), PUBLISHER_ID);
        assert_eq!(manifest.trust_class, TrustClass::ConfinedNative);
        assert_eq!(manifest.transport, ModuleTransport::NativeRpcStdio);
        assert!(manifest.entrypoint.is_some());

        let limits = WireLimits::default();
        let info = handshake_info(&limits);
        let expected_confined = default_handshake_info(
            MODULE_ID,
            MODULE_VERSION,
            TrustClass::ConfinedNative,
            &[ContractSlot::Tool],
            &limits,
        );
        assert_eq!(info.trust_class, expected_confined.trust_class);

        let caps = &manifest.interfaces[0].capabilities;
        assert!(caps.contains(&CapabilitySpec::SessionRead {
            session_scope: None
        }));
        assert!(caps.contains(&CapabilitySpec::SessionAppend {
            session_scope: None
        }));
    }
}
