//! Compaction-surviving session notes tool ([`NotesTool`]) implementing [`oms_sdk::Tool`].
//!
//! Supports `add`, `list`, `pin`, `remove`, and `clear` operations bridging cleanly to
//! [`oms_contracts::SessionNote`] with [`oms_contracts::MAX_SESSION_NOTES`] and
//! [`oms_contracts::MAX_SESSION_NOTE_BODY_BYTES`] bounds plus secret redaction (`CS-55`).

pub mod store;

use std::{fmt, fmt::Write as _, path::Path, sync::Arc};

use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, CapabilitySpec, ConflictFootprint, ContentBlock, MAX_BOUNDED_ID_LEN,
    MAX_SESSION_NOTE_BODY_BYTES, MAX_SESSION_NOTES, MountMode, SchedulingClass, SessionId,
    SessionNote, SessionNoteId, SpeculationClass, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{
    Clock, SdkError, SystemClock, Tool, ToolExecutionContext, is_bidi_control,
    sanitize_terminal_text,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use self::store::{
    ConfinedFileNotesBackend, InMemoryNotesBackend, MAX_NOTES_FILE_BYTES, NOTES_SCHEMA_VERSION,
    SessionNotesBackend, session_notes_file_name, sort_session_notes,
};
use crate::{
    authorize_session_capabilities,
    error::InteractError,
    redaction::{REDACTED_MARKER, TextRedactor, sanitize_single_line, truncate_utf8_bytes},
};

/// Canonical OMS tool identifier for [`NotesTool`].
pub const NOTES_TOOL_ID: &str = "notes";

const NOTES_LOCK_KEY: &str = "session_notes";

/// Operation kind executed by [`NotesTool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotesOp {
    /// Insert or replace a session note.
    Add,
    /// List session notes (optionally filtered by `id` or `pinned_only`).
    List,
    /// Pin or unpin an existing session note.
    Pin,
    /// Remove a single session note by identifier.
    Remove,
    /// Clear session notes (optionally preserving pinned notes).
    Clear,
}

/// Structured input payload accepted by [`NotesTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum NotesInput {
    /// Add or update a compaction-surviving [`SessionNote`].
    Add {
        /// Validated bounded [`SessionNoteId`].
        id: SessionNoteId,
        /// Non-blank UTF-8 note text (`<= MAX_SESSION_NOTE_BODY_BYTES`).
        body: String,
        /// Whether to pin the note for priority retention across compaction (defaults to `false`).
        #[serde(default)]
        pinned: bool,
    },
    /// List session notes in deterministic pinned-first order.
    List {
        /// Optional single note ID to fetch.
        #[serde(default)]
        id: Option<SessionNoteId>,
        /// When `true`, return only pinned notes.
        #[serde(default)]
        pinned_only: bool,
    },
    /// Pin or unpin an existing note.
    Pin {
        /// Target [`SessionNoteId`].
        id: SessionNoteId,
        /// Target pinned flag (defaults to `true`).
        #[serde(default = "default_true")]
        pinned: bool,
    },
    /// Remove a note by [`SessionNoteId`].
    Remove {
        /// Target [`SessionNoteId`].
        id: SessionNoteId,
    },
    /// Clear notes attached to the session.
    Clear {
        /// When `true`, keep pinned notes intact while clearing unpinned notes (defaults to `false`).
        #[serde(default)]
        preserve_pinned: bool,
    },
}

/// Structured details payload emitted in `ToolOutput::details_json` by [`NotesTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesToolDetails {
    /// Executed operation.
    pub op: NotesOp,
    /// Owning session identifier.
    pub session_id: SessionId,
    /// Resulting redacted [`SessionNote`] list (pinned-first deterministic order).
    pub notes: Vec<SessionNote>,
    /// Number of notes currently attached to the session (or returned by filtered `list`).
    pub note_count: usize,
    /// Contract upper bound (`MAX_SESSION_NOTES`).
    pub max_notes: usize,
    /// Number of pinned notes in `notes`.
    pub pinned_count: usize,
    /// Target note ID for `add`, `pin`, or `remove`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_id: Option<SessionNoteId>,
    /// Number of notes removed by `clear`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_count: Option<usize>,
}

/// Compaction-surviving session notes tool (`notes`) bridging to [`oms_contracts::SessionNote`].
#[derive(Clone)]
pub struct NotesTool {
    backend: Arc<dyn SessionNotesBackend>,
    clock: Arc<dyn Clock>,
    redactor: TextRedactor,
}

impl fmt::Debug for NotesTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NotesTool")
            .field("redactor", &self.redactor)
            .finish_non_exhaustive()
    }
}

impl NotesTool {
    /// Construct a [`NotesTool`] backed by `backend`.
    pub fn new(backend: Arc<dyn SessionNotesBackend>) -> Self {
        Self {
            backend,
            clock: Arc::new(SystemClock),
            redactor: TextRedactor::new(),
        }
    }

    /// Construct a [`NotesTool`] backed by an in-memory store.
    pub fn in_memory() -> Self {
        Self::new(Arc::new(InMemoryNotesBackend::new()))
    }

    /// Construct a [`NotesTool`] persisting atomically beneath `root_dir` via `oms-platform-fs-safe`.
    pub fn with_confined_dir(root_dir: &Path) -> Result<Self, InteractError> {
        let backend = ConfinedFileNotesBackend::open(root_dir)?;
        Ok(Self::new(Arc::new(backend)))
    }

    /// Attach a custom [`Clock`] (e.g. [`oms_sdk::FixedClock`] in deterministic tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Attach a [`TextRedactor`] so registered session secrets are scrubbed on write and read (`CS-55`).
    pub fn with_redactor(mut self, redactor: TextRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// List redacted [`SessionNote`]s for `session_id` in deterministic pinned-first order.
    pub async fn list_notes(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<SessionNote>, InteractError> {
        let raw_notes = self.backend.list_notes(session_id).await?;
        let mut redacted = Vec::with_capacity(raw_notes.len());
        for note in &raw_notes {
            redacted.push(self.redact_note(note)?);
        }
        sort_session_notes(&mut redacted);
        Ok(redacted)
    }

    /// Render persisted session notes into a compaction-surviving markdown block (`None` if empty).
    pub async fn render_compaction_markdown(
        &self,
        session_id: SessionId,
    ) -> Result<Option<String>, InteractError> {
        let notes = self.list_notes(session_id).await?;
        Ok(render_session_notes_markdown(&notes))
    }

    /// Execute one structured [`NotesInput`] against `session_id`.
    pub async fn execute_input(
        &self,
        session_id: SessionId,
        input: NotesInput,
    ) -> Result<NotesToolDetails, InteractError> {
        match input {
            NotesInput::Add { id, body, pinned } => {
                let now_ms = self.clock.now_unix_ms();
                validate_note_id_terminal_safe(&id)?;
                // Validate raw contract bounds BEFORE redacting so oversized inputs fail closed
                // instead of being silently truncated.
                let unredacted = SessionNote::new(id, body, now_ms, pinned)?;
                validate_note_body_terminal_non_blank(&unredacted.body)?;
                let safe_note = self.redact_note(&unredacted)?;
                let saved = self.backend.upsert_note(session_id, safe_note).await?;
                let notes = self.list_notes(session_id).await?;
                Ok(build_notes_details(
                    NotesOp::Add,
                    session_id,
                    notes,
                    Some(saved.id),
                    None,
                ))
            }
            NotesInput::List { id, pinned_only } => {
                let mut notes = self.list_notes(session_id).await?;
                if let Some(target_id) = id {
                    validate_note_id_terminal_safe(&target_id)?;
                    let safe_target = self.redact_note_id(&target_id)?;
                    let matched: Vec<SessionNote> = notes
                        .into_iter()
                        .filter(|note| note.id == safe_target)
                        .collect();
                    if matched.is_empty() {
                        return Err(InteractError::NotFound {
                            entity: "session_note",
                            id: safe_target.to_string(),
                        });
                    }
                    notes = matched;
                }
                if pinned_only {
                    notes.retain(|note| note.pinned);
                }
                Ok(build_notes_details(
                    NotesOp::List,
                    session_id,
                    notes,
                    None,
                    None,
                ))
            }
            NotesInput::Pin { id, pinned } => {
                validate_note_id_terminal_safe(&id)?;
                let safe_id = self.redact_note_id(&id)?;
                let updated = match self.backend.set_pinned(session_id, &safe_id, pinned).await {
                    Ok(note) => note,
                    Err(InteractError::NotFound { .. }) if safe_id != id => {
                        match self.backend.set_pinned(session_id, &id, pinned).await {
                            Ok(note) => note,
                            Err(InteractError::NotFound { .. }) => {
                                return Err(InteractError::NotFound {
                                    entity: "session_note",
                                    id: safe_id.to_string(),
                                });
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Err(InteractError::NotFound { .. }) => {
                        return Err(InteractError::NotFound {
                            entity: "session_note",
                            id: safe_id.to_string(),
                        });
                    }
                    Err(error) => return Err(error),
                };
                let affected_id = self.redact_note_id(&updated.id)?;
                let notes = self.list_notes(session_id).await?;
                Ok(build_notes_details(
                    NotesOp::Pin,
                    session_id,
                    notes,
                    Some(affected_id),
                    None,
                ))
            }
            NotesInput::Remove { id } => {
                validate_note_id_terminal_safe(&id)?;
                let safe_id = self.redact_note_id(&id)?;
                let mut removed = self.backend.remove_note(session_id, &safe_id).await?;
                if !removed && safe_id != id {
                    removed = self.backend.remove_note(session_id, &id).await?;
                }
                if !removed {
                    return Err(InteractError::NotFound {
                        entity: "session_note",
                        id: safe_id.to_string(),
                    });
                }
                let notes = self.list_notes(session_id).await?;
                Ok(build_notes_details(
                    NotesOp::Remove,
                    session_id,
                    notes,
                    Some(safe_id),
                    None,
                ))
            }
            NotesInput::Clear { preserve_pinned } => {
                let cleared = self
                    .backend
                    .clear_notes(session_id, preserve_pinned)
                    .await?;
                let notes = self.list_notes(session_id).await?;
                Ok(build_notes_details(
                    NotesOp::Clear,
                    session_id,
                    notes,
                    None,
                    Some(cleared),
                ))
            }
        }
    }

    fn redact_note_id(&self, id: &SessionNoteId) -> Result<SessionNoteId, InteractError> {
        let raw_id = self.redactor.redact(id.as_str());
        let sanitized = sanitize_single_line(&raw_id);
        let bounded = truncate_utf8_bytes(&sanitized, MAX_BOUNDED_ID_LEN);
        let trimmed = bounded.trim();
        let safe = if trimmed.is_empty() {
            REDACTED_MARKER.to_owned()
        } else {
            trimmed.to_owned()
        };
        Ok(SessionNoteId::new(safe)?)
    }

    fn redact_note(&self, note: &SessionNote) -> Result<SessionNote, InteractError> {
        let safe_id = self.redact_note_id(&note.id)?;
        let raw_body = self.redactor.redact(&note.body);
        let bounded_body = truncate_utf8_bytes(&raw_body, MAX_SESSION_NOTE_BODY_BYTES);
        let safe_body = if sanitize_terminal_text(&bounded_body).trim().is_empty() {
            REDACTED_MARKER.to_owned()
        } else {
            bounded_body
        };
        Ok(SessionNote::new(
            safe_id,
            safe_body,
            note.created_at_unix_ms,
            note.pinned,
        )?)
    }
}

#[async_trait]
impl Tool for NotesTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            tool_id: NOTES_TOOL_ID.to_owned(),
            description: "Manage compaction-surviving session notes (add, list, pin, remove, clear) bridged to oms_contracts::SessionNote.".to_owned(),
            input_schema_json: notes_input_schema_json(),
            scheduling_class: SchedulingClass::Write,
            conflict_footprint: Some(ConflictFootprint {
                read_resources: Vec::new(),
                write_resources: Vec::new(),
                exclusive_lock_keys: vec![NOTES_LOCK_KEY.to_owned()],
            }),
            approval_severity: ApprovalSeverity::Low,
            speculation_class: SpeculationClass::None,
            mount_mode: MountMode::TopLevel,
            required_capabilities: vec![
                CapabilitySpec::SessionRead {
                    session_scope: None,
                },
                CapabilitySpec::SessionAppend {
                    session_scope: None,
                },
            ],
        }
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        let input: NotesInput = serde_json::from_value(arguments.clone()).map_err(|error| {
            SdkError::InvalidArgument(format!("invalid notes arguments: {error}"))
        })?;
        match input {
            NotesInput::List { .. } => Ok(vec![CapabilitySpec::SessionRead {
                session_scope: None,
            }]),
            NotesInput::Add { .. }
            | NotesInput::Pin { .. }
            | NotesInput::Remove { .. }
            | NotesInput::Clear { .. } => Ok(self.descriptor().required_capabilities),
        }
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        if matches!(
            serde_json::from_value::<NotesInput>(arguments.clone()),
            Ok(NotesInput::List { .. })
        ) {
            None
        } else {
            self.descriptor().conflict_footprint
        }
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        if ctx.cancel.is_cancelled() {
            return Err(SdkError::Cancelled(
                "notes invocation cancelled before execution".to_owned(),
            ));
        }

        let input: NotesInput =
            serde_json::from_value(invocation.arguments_json).map_err(|error| {
                InteractError::InvalidInput {
                    field: "arguments",
                    reason: error.to_string(),
                }
            })?;

        let require_append = !matches!(input, NotesInput::List { .. });
        authorize_session_capabilities(
            NOTES_TOOL_ID,
            invocation.session_id,
            &invocation.granted_capabilities,
            require_append,
        )?;

        let details = self.execute_input(invocation.session_id, input).await?;
        let summary_text = format_notes_output_text(&details);
        let details_json =
            serde_json::to_value(&details).map_err(|error| InteractError::Storage {
                context: "serialize notes result",
                reason: error.to_string(),
            })?;

        Ok(ToolOutput {
            content_blocks: vec![ContentBlock::Text { text: summary_text }],
            details_json,
            is_error: false,
            artifacts: Vec::new(),
        })
    }
}

/// Render a slice of [`SessionNote`] records as a deterministic compaction-surviving markdown
/// block (`None` when `notes` is empty).
///
/// Strips terminal control sequences and Unicode bidi overrides from note identifiers and bodies
/// (`R16`) so untrusted note content can never inject terminal escapes into output or prompts.
pub fn render_session_notes_markdown(notes: &[SessionNote]) -> Option<String> {
    if notes.is_empty() {
        return None;
    }
    let mut rendered = String::from("# Session Notes\n");
    for note in notes {
        let pin_tag = if note.pinned { " [pinned]" } else { "" };
        let clean_id = sanitize_single_line(note.id.as_str());
        let display_id = if clean_id.is_empty() {
            REDACTED_MARKER
        } else {
            clean_id.as_str()
        };
        let clean_body = sanitize_terminal_text(&note.body);
        if writeln!(rendered, "- ({display_id}){pin_tag}: {clean_body}").is_err() {
            return None;
        }
    }
    Some(rendered)
}

pub(crate) fn validate_note_id_terminal_safe(id: &SessionNoteId) -> Result<(), InteractError> {
    let raw = id.as_str();
    if raw.chars().any(|ch| ch.is_control() || is_bidi_control(ch)) {
        return Err(InteractError::InvalidInput {
            field: "session_note.id",
            reason: "note id must not contain terminal control or bidi characters".to_owned(),
        });
    }
    if sanitize_single_line(raw).is_empty() {
        return Err(InteractError::InvalidInput {
            field: "session_note.id",
            reason: "note id must not be empty or whitespace-only".to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn validate_note_body_terminal_non_blank(body: &str) -> Result<(), InteractError> {
    if sanitize_terminal_text(body).trim().is_empty() {
        return Err(InteractError::InvalidInput {
            field: "session_note.body",
            reason: "note body must not be empty or whitespace-only".to_owned(),
        });
    }
    Ok(())
}

/// JSON Schema advertised in [`NotesTool`]'s [`oms_contracts::ToolDescriptor`].
pub fn notes_input_schema_json() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["op"],
        "properties": {
            "op": {
                "type": "string",
                "enum": ["add", "list", "pin", "remove", "clear"]
            },
            "id": { "type": "string", "minLength": 1, "maxLength": MAX_BOUNDED_ID_LEN },
            "body": { "type": "string", "minLength": 1, "maxLength": MAX_SESSION_NOTE_BODY_BYTES },
            "pinned": { "type": "boolean" },
            "pinned_only": { "type": "boolean" },
            "preserve_pinned": { "type": "boolean" }
        }
    })
}

const fn default_true() -> bool {
    true
}

fn build_notes_details(
    op: NotesOp,
    session_id: SessionId,
    notes: Vec<SessionNote>,
    affected_id: Option<SessionNoteId>,
    cleared_count: Option<usize>,
) -> NotesToolDetails {
    let note_count = notes.len();
    let pinned_count = notes.iter().filter(|note| note.pinned).count();
    NotesToolDetails {
        op,
        session_id,
        notes,
        note_count,
        max_notes: MAX_SESSION_NOTES,
        pinned_count,
        affected_id,
        cleared_count,
    }
}

fn format_notes_output_text(details: &NotesToolDetails) -> String {
    let mut lines = vec![format!(
        "Session notes: {}/{} ({} pinned).",
        details.note_count, details.max_notes, details.pinned_count
    )];
    if let Some(cleared) = details.cleared_count {
        lines.push(format!("Cleared {cleared} note(s)."));
    }
    if let Some(markdown) = render_session_notes_markdown(&details.notes) {
        lines.push(markdown.trim_end().to_owned());
    } else {
        lines.push("No session notes.".to_owned());
    }
    lines.join("\n")
}
