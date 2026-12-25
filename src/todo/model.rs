//! Domain model, typed IDs, parent/child hierarchy invariants, and status transitions
//! for [`crate::TodoTool`].

use std::{collections::BTreeSet, fmt};

use oms_contracts::SessionId;
use serde::{Deserialize, Deserializer, Serialize, de};

use crate::error::InteractError;

/// Current on-disk schema version for persisted [`TodoListState`] snapshots.
pub const TODO_SCHEMA_VERSION: u32 = 1;

/// Maximum number of todo items permitted in a single session checklist (`CS-37`).
pub const MAX_TODO_ITEMS_PER_SESSION: usize = 256;

/// Maximum UTF-8 byte length of a [`TodoItemId`] (`CS-37`).
pub const MAX_TODO_ID_BYTES: usize = 64;

/// Maximum UTF-8 byte length of a todo item title (`CS-37`).
pub const MAX_TODO_TITLE_BYTES: usize = 512;

/// Maximum UTF-8 byte length of optional todo item notes (`CS-37`).
pub const MAX_TODO_NOTES_BYTES: usize = 2_048;

/// Maximum UTF-8 byte length of an optional group/phase label (`CS-37`).
pub const MAX_TODO_GROUP_BYTES: usize = 128;

/// Maximum UTF-8 byte length of an optional blocked reason (`CS-37`).
pub const MAX_TODO_BLOCKED_REASON_BYTES: usize = 512;

/// Maximum parent/child nesting depth (root items have depth `0`) (`CS-37`).
pub const MAX_TODO_DEPTH: usize = 4;

/// Validated bounded identifier for a [`TodoItem`] (`CS-27`).
///
/// Must be non-empty, at most [`MAX_TODO_ID_BYTES`] bytes, start with an ASCII alphanumeric
/// character, and contain only ASCII alphanumeric characters, `_`, `-`, or `.`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct TodoItemId(String);

impl TodoItemId {
    /// Validate and construct a [`TodoItemId`].
    pub fn new(raw: impl Into<String>) -> Result<Self, InteractError> {
        let value = raw.into();
        if value.is_empty() {
            return Err(InteractError::InvalidInput {
                field: "todo.id",
                reason: "todo id must not be empty".to_owned(),
            });
        }
        if value.len() > MAX_TODO_ID_BYTES {
            return Err(InteractError::LimitExceeded {
                field: "todo.id",
                max: MAX_TODO_ID_BYTES,
                actual: value.len(),
            });
        }
        let mut bytes = value.bytes();
        let first_ok = bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric());
        let rest_ok =
            bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
        if !first_ok || !rest_ok {
            return Err(InteractError::InvalidInput {
                field: "todo.id",
                reason:
                    "todo id must start with ASCII alphanumeric and contain only [A-Za-z0-9_.-]"
                        .to_owned(),
            });
        }
        Ok(Self(value))
    }

    /// Borrow the underlying identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn redacted_fallback() -> Self {
        Self("REDACTED".to_owned())
    }
}

impl AsRef<str> for TodoItemId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TodoItemId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for TodoItemId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(de::Error::custom)
    }
}

/// Lifecycle state of a checklist task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// Not started yet.
    #[default]
    Pending,
    /// Actively being worked on.
    InProgress,
    /// Finished cleanly.
    Completed,
    /// Blocked on an external dependency or decision; must be unblocked before completion.
    Blocked,
}

impl TodoStatus {
    /// Whether transitioning from `self` to `target` is valid under the checklist state machine.
    ///
    /// Rules:
    /// - `Pending` -> any state.
    /// - `InProgress` -> any state.
    /// - `Blocked` -> `Blocked`, `Pending`, or `InProgress` (cannot jump directly to `Completed`).
    /// - `Completed` -> `Completed`, `Pending`, or `InProgress` (must reopen before `Blocked`).
    pub const fn can_transition_to(self, target: Self) -> bool {
        match (self, target) {
            (Self::Pending | Self::InProgress, _)
            | (Self::Blocked, Self::Blocked | Self::Pending | Self::InProgress)
            | (Self::Completed, Self::Completed | Self::Pending | Self::InProgress) => true,
            (Self::Blocked, Self::Completed) | (Self::Completed, Self::Blocked) => false,
        }
    }

    /// Canonical snake-case status label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
        }
    }

    /// Compact ASCII checkbox glyph for plain-text summaries and HUD rows.
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[/]",
            Self::Completed => "[x]",
            Self::Blocked => "[!]",
        }
    }
}

impl fmt::Display for TodoStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured task inside a session checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// Unique stable task identifier within the session.
    pub id: TodoItemId,
    /// Concise task description (secret-redacted before persistence).
    pub title: String,
    /// Current lifecycle status.
    pub status: TodoStatus,
    /// Optional parent task identifier for hierarchical grouping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<TodoItemId>,
    /// Optional named phase/group label (e.g. `"Design"`, `"Verification"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Optional extended notes attached to this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Optional explanation when `status == TodoStatus::Blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: u64,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at_ms: u64,
    /// Completion timestamp in Unix epoch milliseconds when `status == TodoStatus::Completed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<u64>,
}

/// Parameters for adding a new [`TodoItem`] to a [`TodoListState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddTodoItem {
    /// Optional caller-chosen ID; auto-generated as `todo-<seq>` when omitted.
    pub id: Option<TodoItemId>,
    /// Task title.
    pub title: String,
    /// Optional parent task identifier.
    pub parent_id: Option<TodoItemId>,
    /// Optional phase/group label.
    pub group: Option<String>,
    /// Optional extended task notes.
    pub notes: Option<String>,
    /// Optional initial status (defaults to [`TodoStatus::Pending`]).
    pub status: Option<TodoStatus>,
    /// Optional blocked explanation (only valid when initial status is [`TodoStatus::Blocked`]).
    pub blocked_reason: Option<String>,
}

/// Patch describing which optional field to leave unchanged, clear, or update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FieldUpdate<T> {
    /// Leave the existing value untouched.
    #[default]
    Unchanged,
    /// Clear the optional field to `None`.
    Clear,
    /// Replace the field with a new value.
    Set(T),
}

impl<T> FieldUpdate<T> {
    /// Returns `true` when this patch leaves the field unchanged.
    pub const fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }
}

impl<T: Serialize> Serialize for FieldUpdate<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Unchanged | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => serializer.serialize_some(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FieldUpdate<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Option::<T>::deserialize(deserializer)? {
            None => Ok(Self::Clear),
            Some(value) => Ok(Self::Set(value)),
        }
    }
}

/// Parameters for updating an existing [`TodoItem`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateTodoItem {
    /// Target task identifier.
    pub id: TodoItemId,
    /// Optional replacement title.
    pub title: Option<String>,
    /// Optional target status.
    pub status: Option<TodoStatus>,
    /// Optional parent link update.
    pub parent_id: FieldUpdate<TodoItemId>,
    /// Optional group label update.
    pub group: FieldUpdate<String>,
    /// Optional notes update.
    pub notes: FieldUpdate<String>,
    /// Optional blocked reason update.
    pub blocked_reason: FieldUpdate<String>,
}

/// Canonical per-session checklist state persisted atomically by [`crate::TodoStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoListState {
    /// On-disk schema version (`TODO_SCHEMA_VERSION`).
    pub schema_version: u32,
    /// Owning session identifier.
    pub session_id: SessionId,
    /// Monotonic revision bumped on every committed mutation (`CS-36`).
    pub revision: u64,
    /// Monotonic counter used to allocate unique `todo-<n>` IDs (`CS-36`).
    pub next_seq: u64,
    /// Ordered checklist items (`<= MAX_TODO_ITEMS_PER_SESSION`).
    pub items: Vec<TodoItem>,
}

impl TodoListState {
    /// Construct an empty checklist state for `session_id`.
    pub const fn empty(session_id: SessionId) -> Self {
        Self {
            schema_version: TODO_SCHEMA_VERSION,
            session_id,
            revision: 0,
            next_seq: 1,
            items: Vec::new(),
        }
    }

    /// Return a reference to the item matching `id`, if present.
    pub fn find(&self, id: &TodoItemId) -> Option<&TodoItem> {
        self.items.iter().find(|item| &item.id == id)
    }

    /// Return direct children of `parent_id` in insertion order.
    pub fn children_of(&self, parent_id: &TodoItemId) -> Vec<&TodoItem> {
        self.items
            .iter()
            .filter(|item| item.parent_id.as_ref() == Some(parent_id))
            .collect()
    }

    /// Return all descendant IDs beneath `root_id` in deterministic pre-order DFS order.
    pub fn descendants_of(&self, root_id: &TodoItemId) -> Vec<TodoItemId> {
        let mut descendants = Vec::new();
        let mut stack: Vec<TodoItemId> = self
            .children_of(root_id)
            .into_iter()
            .rev()
            .map(|child| child.id.clone())
            .collect();
        let mut visited = BTreeSet::new();
        visited.insert(root_id.clone());

        while let Some(current_id) = stack.pop() {
            if !visited.insert(current_id.clone()) {
                continue;
            }
            for child in self.children_of(&current_id).into_iter().rev() {
                stack.push(child.id.clone());
            }
            descendants.push(current_id);
        }
        descendants
    }

    /// Flatten items into deterministic hierarchical pre-order `(depth, &TodoItem)` rows.
    pub fn hierarchical_order(&self) -> Vec<(usize, &TodoItem)> {
        let mut ordered = Vec::with_capacity(self.items.len());
        let mut visited = BTreeSet::new();

        for item in &self.items {
            if item.parent_id.is_none() {
                self.append_subtree(item, 0, &mut visited, &mut ordered);
            }
        }
        // Include any orphan defensively if state was constructed manually without validate().
        for item in &self.items {
            if !visited.contains(&item.id) {
                self.append_subtree(item, 0, &mut visited, &mut ordered);
            }
        }
        ordered
    }

    fn append_subtree<'state>(
        &'state self,
        item: &'state TodoItem,
        depth: usize,
        visited: &mut BTreeSet<TodoItemId>,
        out: &mut Vec<(usize, &'state TodoItem)>,
    ) {
        if depth > MAX_TODO_DEPTH || !visited.insert(item.id.clone()) {
            return;
        }
        out.push((depth, item));
        for child in self.children_of(&item.id) {
            self.append_subtree(child, depth.saturating_add(1), visited, out);
        }
    }
}
