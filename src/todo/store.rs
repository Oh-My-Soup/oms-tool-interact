//! Atomic per-session persistence backends for [`crate::TodoTool`].
//!
//! Provides both an in-memory store ([`InMemoryTodoStore`]) and a symlink-safe atomic file
//! store ([`ConfinedFileTodoStore`]) backed by [`oms_platform_fs_safe::ConfinedRoot`].

use std::{
    collections::BTreeMap,
    fmt,
    path::Path,
    sync::{Arc, Mutex},
};

use oms_contracts::SessionId;
use oms_platform_fs_safe::{ConfinedRoot, FsSafeError};

use crate::{
    error::InteractError,
    redaction::TextRedactor,
    todo::{
        model::{AddTodoItem, TodoItem, TodoItemId, TodoListState, UpdateTodoItem},
        ops::redact_todo_id,
    },
};

/// Maximum serialized checklist file size accepted on load (`1 MiB`, `CS-37`).
pub const MAX_TODO_FILE_BYTES: usize = 1024 * 1024;

/// Atomic mutation command applied to a session's [`TodoListState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoMutation {
    /// Append a new item.
    Add(AddTodoItem),
    /// Modify an existing item.
    Update(UpdateTodoItem),
    /// Complete an item (and optionally its descendants).
    Complete {
        /// Item identifier to complete.
        id: TodoItemId,
        /// Whether to complete non-blocked descendants too.
        cascade: bool,
    },
    /// Remove an item (and optionally its descendants).
    Remove {
        /// Item identifier to remove.
        id: TodoItemId,
        /// Whether to remove descendants too.
        cascade: bool,
    },
    /// Clear every item in the session checklist.
    Clear,
}

/// Result of an atomic [`TodoMutation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoMutationOutcome {
    /// Newly added task.
    Added(TodoItem),
    /// Updated task.
    Updated(TodoItem),
    /// Ordered IDs marked completed.
    Completed(Vec<TodoItemId>),
    /// Ordered IDs removed.
    Removed(Vec<TodoItemId>),
    /// Number of items cleared.
    Cleared(usize),
}

/// Per-session durable or in-memory persistence interface for [`crate::TodoTool`].
pub trait TodoStore: Send + Sync {
    /// Load the current checklist snapshot for `session_id` (returns an empty state if absent).
    fn load(&self, session_id: SessionId) -> Result<TodoListState, InteractError>;

    /// Atomically apply `mutation` to `session_id` and persist the resulting state.
    fn apply_mutation(
        &self,
        session_id: SessionId,
        mutation: TodoMutation,
        now_ms: u64,
        redactor: &TextRedactor,
    ) -> Result<(TodoListState, TodoMutationOutcome), InteractError>;
}

/// Thread-safe in-memory [`TodoStore`] with atomic rollback on validation errors.
#[derive(Default)]
pub struct InMemoryTodoStore {
    sessions: Mutex<BTreeMap<SessionId, TodoListState>>,
}

impl fmt::Debug for InMemoryTodoStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.sessions.lock().map_or(0, |guard| guard.len());
        formatter
            .debug_struct("InMemoryTodoStore")
            .field("session_count", &count)
            .finish()
    }
}

impl InMemoryTodoStore {
    /// Create an empty in-memory checklist store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl TodoStore for InMemoryTodoStore {
    fn load(&self, session_id: SessionId) -> Result<TodoListState, InteractError> {
        let guard = self.sessions.lock().map_err(|_| InteractError::Storage {
            context: "lock in-memory todo store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        Ok(guard
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| TodoListState::empty(session_id)))
    }

    fn apply_mutation(
        &self,
        session_id: SessionId,
        mutation: TodoMutation,
        now_ms: u64,
        redactor: &TextRedactor,
    ) -> Result<(TodoListState, TodoMutationOutcome), InteractError> {
        let mut guard = self.sessions.lock().map_err(|_| InteractError::Storage {
            context: "lock in-memory todo store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let mut working = guard
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| TodoListState::empty(session_id));
        let outcome = run_mutation(&mut working, mutation, now_ms, redactor)?;
        guard.insert(session_id, working.clone());
        Ok((working, outcome))
    }
}

/// Symlink-safe, race-resistant atomic file [`TodoStore`] backed by [`ConfinedRoot`].
///
/// Persists one JSON file per session (`session-<id>-todos.json`) using
/// [`ConfinedRoot::write_file_atomic`] and bounded reads (`MAX_TODO_FILE_BYTES`).
pub struct ConfinedFileTodoStore {
    root: Arc<ConfinedRoot>,
    write_lock: Mutex<()>,
}

impl fmt::Debug for ConfinedFileTodoStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfinedFileTodoStore")
            .finish_non_exhaustive()
    }
}

impl ConfinedFileTodoStore {
    /// Open `root_dir` as a confined directory handle for per-session checklist files.
    pub fn open(root_dir: &Path) -> Result<Self, InteractError> {
        let root = ConfinedRoot::open(root_dir).map_err(|error| InteractError::Storage {
            context: "open confined todo root",
            reason: error.to_string(),
        })?;
        Ok(Self::from_confined_root(Arc::new(root)))
    }

    /// Wrap an already-opened [`ConfinedRoot`].
    pub fn from_confined_root(root: Arc<ConfinedRoot>) -> Self {
        Self {
            root,
            write_lock: Mutex::new(()),
        }
    }

    fn read_unlocked(&self, session_id: SessionId) -> Result<TodoListState, InteractError> {
        let file_name = session_todo_file_name(session_id);
        let bounded = match self.root.read_file_bounded(&file_name, MAX_TODO_FILE_BYTES) {
            Ok(read) => read,
            Err(FsSafeError::NotFound { .. }) => return Ok(TodoListState::empty(session_id)),
            Err(error) => {
                return Err(InteractError::Storage {
                    context: "read todo checklist",
                    reason: error.to_string(),
                });
            }
        };
        if bounded.truncated {
            return Err(InteractError::LimitExceeded {
                field: "todo.file_bytes",
                max: MAX_TODO_FILE_BYTES,
                actual: usize::try_from(bounded.total_size_bytes).unwrap_or(usize::MAX),
            });
        }
        let state: TodoListState =
            serde_json::from_slice(&bounded.bytes).map_err(|error| InteractError::Storage {
                context: "parse todo checklist JSON",
                reason: error.to_string(),
            })?;
        if state.session_id != session_id {
            return Err(InteractError::Storage {
                context: "verify todo checklist session",
                reason: format!(
                    "persisted checklist belongs to session {}, expected {}",
                    state.session_id.as_u64(),
                    session_id.as_u64()
                ),
            });
        }
        state.validate()?;
        Ok(state)
    }

    fn write_unlocked(&self, state: &TodoListState) -> Result<(), InteractError> {
        state.validate()?;
        let bytes = serde_json::to_vec_pretty(state).map_err(|error| InteractError::Storage {
            context: "serialize todo checklist JSON",
            reason: error.to_string(),
        })?;
        if bytes.len() > MAX_TODO_FILE_BYTES {
            return Err(InteractError::LimitExceeded {
                field: "todo.file_bytes",
                max: MAX_TODO_FILE_BYTES,
                actual: bytes.len(),
            });
        }
        let file_name = session_todo_file_name(state.session_id);
        self.root
            .write_file_atomic(&file_name, &bytes, false, true)
            .map_err(|error| InteractError::Storage {
                context: "atomic write todo checklist",
                reason: error.to_string(),
            })
    }
}

impl TodoStore for ConfinedFileTodoStore {
    fn load(&self, session_id: SessionId) -> Result<TodoListState, InteractError> {
        let _guard = self.write_lock.lock().map_err(|_| InteractError::Storage {
            context: "lock file todo store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        self.read_unlocked(session_id)
    }

    fn apply_mutation(
        &self,
        session_id: SessionId,
        mutation: TodoMutation,
        now_ms: u64,
        redactor: &TextRedactor,
    ) -> Result<(TodoListState, TodoMutationOutcome), InteractError> {
        let _guard = self.write_lock.lock().map_err(|_| InteractError::Storage {
            context: "lock file todo store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let mut working = self.read_unlocked(session_id)?;
        let outcome = run_mutation(&mut working, mutation, now_ms, redactor)?;
        self.write_unlocked(&working)?;
        Ok((working, outcome))
    }
}

/// Deterministic cross-platform filename for a session's checklist JSON file.
pub fn session_todo_file_name(session_id: SessionId) -> String {
    format!("session-{}-todos.json", session_id.as_u64())
}

fn run_mutation(
    state: &mut TodoListState,
    mutation: TodoMutation,
    now_ms: u64,
    redactor: &TextRedactor,
) -> Result<TodoMutationOutcome, InteractError> {
    *state = state.redacted(redactor);
    match mutation {
        TodoMutation::Add(add) => state
            .add_item(add, now_ms, redactor)
            .map(TodoMutationOutcome::Added),
        TodoMutation::Update(update) => state
            .update_item(update, now_ms, redactor)
            .map(TodoMutationOutcome::Updated),
        TodoMutation::Complete { id, cascade } => {
            let safe_id = redact_todo_id(&id, redactor);
            state
                .complete_item(&safe_id, cascade, now_ms)
                .map(TodoMutationOutcome::Completed)
        }
        TodoMutation::Remove { id, cascade } => {
            let safe_id = redact_todo_id(&id, redactor);
            state
                .remove_item(&safe_id, cascade)
                .map(TodoMutationOutcome::Removed)
        }
        TodoMutation::Clear => state.clear().map(TodoMutationOutcome::Cleared),
    }
}
