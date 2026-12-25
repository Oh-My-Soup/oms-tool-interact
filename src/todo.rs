//! Per-session structured task checklist tool ([`TodoTool`]) implementing [`oms_sdk::Tool`].
//!
//! Supports `add`, `update`, `complete`, `remove`, `list`, and `clear` operations with
//! parent/child grouping, strict status transitions (`Pending`, `InProgress`, `Completed`,
//! `Blocked`), atomic persistence, and [`TodoHudSnapshot`] projection for the TUI `TodoHud`.

pub mod hud;
pub mod model;
mod ops;
pub mod store;

use std::{collections::BTreeMap, fmt, path::Path, sync::Arc};

use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, CapabilitySpec, ConflictFootprint, ContentBlock, MountMode, SchedulingClass,
    SessionId, SpeculationClass, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{Clock, SdkError, SystemClock, Tool, ToolExecutionContext};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::ops::redact_todo_id;
pub use self::{
    hud::{
        DEFAULT_TODO_HUD_VISIBLE_ITEMS, MAX_TODO_HUD_VISIBLE_ITEMS, TodoHudItem, TodoHudSnapshot,
        project_todo_hud,
    },
    model::{
        AddTodoItem, FieldUpdate, MAX_TODO_BLOCKED_REASON_BYTES, MAX_TODO_DEPTH,
        MAX_TODO_GROUP_BYTES, MAX_TODO_ID_BYTES, MAX_TODO_ITEMS_PER_SESSION, MAX_TODO_NOTES_BYTES,
        MAX_TODO_TITLE_BYTES, TODO_SCHEMA_VERSION, TodoItem, TodoItemId, TodoListState, TodoStatus,
        UpdateTodoItem,
    },
    store::{
        ConfinedFileTodoStore, InMemoryTodoStore, MAX_TODO_FILE_BYTES, TodoMutation,
        TodoMutationOutcome, TodoStore, session_todo_file_name,
    },
};
use crate::{
    authorize_session_capabilities,
    error::InteractError,
    redaction::{TextRedactor, sanitize_single_line, truncate_utf8_bytes},
};

/// Canonical OMS tool identifier for [`TodoTool`].
pub const TODO_TOOL_ID: &str = "todo";

const TODO_LOCK_KEY: &str = "session_todo";

/// Operation kind executed by [`TodoTool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoOp {
    /// Add a new task.
    Add,
    /// Update an existing task's fields or status.
    Update,
    /// Mark a task (and optionally its subtree) completed.
    Complete,
    /// Remove a task (and optionally its subtree).
    Remove,
    /// List tasks with optional filters.
    List,
    /// Clear all tasks in the session.
    Clear,
}

/// Structured input payload accepted by [`TodoTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum TodoInput {
    /// Add a new task to the session checklist.
    Add {
        /// Optional explicit task identifier.
        #[serde(default)]
        id: Option<TodoItemId>,
        /// Task description text.
        title: String,
        /// Optional parent task identifier.
        #[serde(default)]
        parent_id: Option<TodoItemId>,
        /// Optional group/phase label.
        #[serde(default)]
        group: Option<String>,
        /// Optional task notes.
        #[serde(default)]
        notes: Option<String>,
        /// Optional initial status (defaults to `pending`).
        #[serde(default)]
        status: Option<TodoStatus>,
        /// Optional blocked explanation (only valid when `status == blocked`).
        #[serde(default)]
        blocked_reason: Option<String>,
    },
    /// Update an existing task's title, status, parent, group, notes, or blocked reason.
    Update {
        /// Target task identifier.
        id: TodoItemId,
        /// Optional replacement title.
        #[serde(default)]
        title: Option<String>,
        /// Optional replacement status.
        #[serde(default)]
        status: Option<TodoStatus>,
        /// Optional parent link update (`null` clears parent).
        #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
        parent_id: FieldUpdate<TodoItemId>,
        /// Optional group label update (`null` clears group).
        #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
        group: FieldUpdate<String>,
        /// Optional notes update (`null` clears notes).
        #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
        notes: FieldUpdate<String>,
        /// Optional blocked reason update (`null` clears blocked reason).
        #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
        blocked_reason: FieldUpdate<String>,
    },
    /// Mark a task completed (optionally cascading across open descendants).
    Complete {
        /// Target task identifier.
        id: TodoItemId,
        /// Complete all non-blocked descendants before completing the parent.
        #[serde(default)]
        cascade: bool,
    },
    /// Remove a task (optionally cascading across descendants).
    Remove {
        /// Target task identifier.
        id: TodoItemId,
        /// Remove descendants alongside the parent task.
        #[serde(default)]
        cascade: bool,
    },
    /// List tasks with optional filtering by status, group, or parent.
    List {
        /// Filter by lifecycle status.
        #[serde(default)]
        status: Option<TodoStatus>,
        /// Filter by exact group/phase label.
        #[serde(default)]
        group: Option<String>,
        /// Filter by direct parent identifier.
        #[serde(default)]
        parent_id: Option<TodoItemId>,
    },
    /// Clear all tasks in the current session.
    Clear {},
}

/// Structured details payload returned in `ToolOutput::details_json` by [`TodoTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoToolDetails {
    /// Executed operation.
    pub op: TodoOp,
    /// Owning session identifier.
    pub session_id: SessionId,
    /// Monotonic checklist revision after the operation.
    pub revision: u64,
    /// Ordered matching/current items in hierarchical DFS order.
    pub items: Vec<TodoItem>,
    /// Affected task identifiers (added, updated, completed, or removed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_ids: Vec<TodoItemId>,
    /// Number of items removed by `clear`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_count: Option<usize>,
    /// Fresh TUI `TodoHud` summary snapshot.
    pub hud: TodoHudSnapshot,
}

/// Per-session checklist tool (`todo`) implementing [`oms_sdk::Tool`].
#[derive(Clone)]
pub struct TodoTool {
    store: Arc<dyn TodoStore>,
    clock: Arc<dyn Clock>,
    redactor: TextRedactor,
    hud_visible_limit: usize,
}

impl fmt::Debug for TodoTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TodoTool")
            .field("hud_visible_limit", &self.hud_visible_limit)
            .field("redactor", &self.redactor)
            .finish_non_exhaustive()
    }
}

impl TodoTool {
    /// Construct a [`TodoTool`] backed by `store`.
    pub fn new(store: Arc<dyn TodoStore>) -> Self {
        Self {
            store,
            clock: Arc::new(SystemClock),
            redactor: TextRedactor::new(),
            hud_visible_limit: DEFAULT_TODO_HUD_VISIBLE_ITEMS,
        }
    }

    /// Construct a [`TodoTool`] backed by an in-memory store.
    pub fn in_memory() -> Self {
        Self::new(Arc::new(InMemoryTodoStore::new()))
    }

    /// Construct a [`TodoTool`] persisting atomically beneath `root_dir` via `oms-platform-fs-safe`.
    pub fn with_confined_dir(root_dir: &Path) -> Result<Self, InteractError> {
        let file_store = ConfinedFileTodoStore::open(root_dir)?;
        Ok(Self::new(Arc::new(file_store)))
    }

    /// Attach a custom [`Clock`] (e.g. [`oms_sdk::FixedClock`] in deterministic tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Attach a [`TextRedactor`] so registered session secrets are scrubbed before persistence.
    pub fn with_redactor(mut self, redactor: TextRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Configure the default visible row cap used when projecting [`TodoHudSnapshot`].
    pub fn with_hud_visible_limit(mut self, limit: usize) -> Self {
        self.hud_visible_limit = limit.clamp(1, MAX_TODO_HUD_VISIBLE_ITEMS);
        self
    }

    /// Load the full canonical [`TodoListState`] for `session_id`, re-redacted through this tool's
    /// [`TextRedactor`] (`CS-55`).
    pub fn load_state(&self, session_id: SessionId) -> Result<TodoListState, InteractError> {
        Ok(self.store.load(session_id)?.redacted(&self.redactor))
    }

    /// Project the current TUI [`TodoHudSnapshot`] for `session_id`, re-redacted through this
    /// tool's [`TextRedactor`] (`CS-55`).
    pub fn hud_snapshot(&self, session_id: SessionId) -> Result<TodoHudSnapshot, InteractError> {
        let state = self.load_state(session_id)?;
        Ok(project_todo_hud(&state, self.hud_visible_limit))
    }

    /// Execute one structured [`TodoInput`] against `session_id`.
    pub fn execute_input(
        &self,
        session_id: SessionId,
        input: TodoInput,
    ) -> Result<TodoToolDetails, InteractError> {
        self.execute_input_with_depths(session_id, input)
            .map(|(details, _)| details)
    }

    fn execute_input_with_depths(
        &self,
        session_id: SessionId,
        input: TodoInput,
    ) -> Result<(TodoToolDetails, BTreeMap<TodoItemId, usize>), InteractError> {
        let now_ms = self.clock.now_unix_ms();
        match input {
            TodoInput::Add {
                id,
                title,
                parent_id,
                group,
                notes,
                status,
                blocked_reason,
            } => {
                let (state, outcome) = self.store.apply_mutation(
                    session_id,
                    TodoMutation::Add(AddTodoItem {
                        id,
                        title,
                        parent_id,
                        group,
                        notes,
                        status,
                        blocked_reason,
                    }),
                    now_ms,
                    &self.redactor,
                )?;
                let safe_state = state.redacted(&self.redactor);
                let affected = match outcome {
                    TodoMutationOutcome::Added(item) => {
                        vec![redact_todo_id(&item.id, &self.redactor)]
                    }
                    _ => Vec::new(),
                };
                Ok(self.build_details(TodoOp::Add, &safe_state, None, affected, None))
            }
            TodoInput::Update {
                id,
                title,
                status,
                parent_id,
                group,
                notes,
                blocked_reason,
            } => {
                let (state, outcome) = self.store.apply_mutation(
                    session_id,
                    TodoMutation::Update(UpdateTodoItem {
                        id,
                        title,
                        status,
                        parent_id,
                        group,
                        notes,
                        blocked_reason,
                    }),
                    now_ms,
                    &self.redactor,
                )?;
                let safe_state = state.redacted(&self.redactor);
                let affected = match outcome {
                    TodoMutationOutcome::Updated(item) => {
                        vec![redact_todo_id(&item.id, &self.redactor)]
                    }
                    _ => Vec::new(),
                };
                Ok(self.build_details(TodoOp::Update, &safe_state, None, affected, None))
            }
            TodoInput::Complete { id, cascade } => {
                let safe_id = redact_todo_id(&id, &self.redactor);
                let (state, outcome) = self.store.apply_mutation(
                    session_id,
                    TodoMutation::Complete {
                        id: safe_id,
                        cascade,
                    },
                    now_ms,
                    &self.redactor,
                )?;
                let safe_state = state.redacted(&self.redactor);
                let affected = match outcome {
                    TodoMutationOutcome::Completed(ids) => ids
                        .iter()
                        .map(|item_id| redact_todo_id(item_id, &self.redactor))
                        .collect(),
                    _ => Vec::new(),
                };
                Ok(self.build_details(TodoOp::Complete, &safe_state, None, affected, None))
            }
            TodoInput::Remove { id, cascade } => {
                let safe_id = redact_todo_id(&id, &self.redactor);
                let (state, outcome) = self.store.apply_mutation(
                    session_id,
                    TodoMutation::Remove {
                        id: safe_id,
                        cascade,
                    },
                    now_ms,
                    &self.redactor,
                )?;
                let safe_state = state.redacted(&self.redactor);
                let affected = match outcome {
                    TodoMutationOutcome::Removed(ids) => ids
                        .iter()
                        .map(|item_id| redact_todo_id(item_id, &self.redactor))
                        .collect(),
                    _ => Vec::new(),
                };
                Ok(self.build_details(TodoOp::Remove, &safe_state, None, affected, None))
            }
            TodoInput::List {
                status,
                group,
                parent_id,
            } => {
                let state = self.load_state(session_id)?;
                let redacted_group = group.as_deref().map(|raw| {
                    truncate_utf8_bytes(&self.redactor.redact(raw.trim()), MAX_TODO_GROUP_BYTES)
                });
                let safe_parent = parent_id
                    .as_ref()
                    .map(|raw| redact_todo_id(raw, &self.redactor));
                let filter = ListFilter {
                    status,
                    group: redacted_group,
                    parent_id: safe_parent,
                };
                Ok(self.build_details(TodoOp::List, &state, Some(&filter), Vec::new(), None))
            }
            TodoInput::Clear {} => {
                let (state, outcome) = self.store.apply_mutation(
                    session_id,
                    TodoMutation::Clear,
                    now_ms,
                    &self.redactor,
                )?;
                let safe_state = state.redacted(&self.redactor);
                let cleared = match outcome {
                    TodoMutationOutcome::Cleared(count) => Some(count),
                    _ => Some(0),
                };
                Ok(self.build_details(TodoOp::Clear, &safe_state, None, Vec::new(), cleared))
            }
        }
    }

    fn build_details(
        &self,
        op: TodoOp,
        state: &TodoListState,
        filter: Option<&ListFilter>,
        affected_ids: Vec<TodoItemId>,
        cleared_count: Option<usize>,
    ) -> (TodoToolDetails, BTreeMap<TodoItemId, usize>) {
        let ordered = state.hierarchical_order();
        let depth_by_id: BTreeMap<TodoItemId, usize> = ordered
            .iter()
            .map(|(depth, item)| (item.id.clone(), *depth))
            .collect();
        let items = ordered
            .into_iter()
            .map(|(_, item)| item)
            .filter(|item| match filter {
                None => true,
                Some(active_filter) => active_filter.matches(item),
            })
            .cloned()
            .collect();
        let hud = project_todo_hud(state, self.hud_visible_limit);
        let details = TodoToolDetails {
            op,
            session_id: state.session_id,
            revision: state.revision,
            items,
            affected_ids,
            cleared_count,
            hud,
        };
        (details, depth_by_id)
    }
}

#[async_trait]
impl Tool for TodoTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            tool_id: TODO_TOOL_ID.to_owned(),
            description: "Manage a per-session structured task checklist (add, update, complete, remove, list, clear) with parent/child hierarchy, status transitions, atomic persistence, and TodoHud snapshots.".to_owned(),
            input_schema_json: todo_input_schema_json(),
            scheduling_class: SchedulingClass::Write,
            conflict_footprint: Some(ConflictFootprint {
                read_resources: Vec::new(),
                write_resources: Vec::new(),
                exclusive_lock_keys: vec![TODO_LOCK_KEY.to_owned()],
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
        let input: TodoInput = serde_json::from_value(arguments.clone()).map_err(|error| {
            SdkError::InvalidArgument(format!("invalid todo arguments: {error}"))
        })?;
        match input {
            TodoInput::List { .. } => Ok(vec![CapabilitySpec::SessionRead {
                session_scope: None,
            }]),
            TodoInput::Add { .. }
            | TodoInput::Update { .. }
            | TodoInput::Complete { .. }
            | TodoInput::Remove { .. }
            | TodoInput::Clear {} => Ok(self.descriptor().required_capabilities),
        }
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        if matches!(
            serde_json::from_value::<TodoInput>(arguments.clone()),
            Ok(TodoInput::List { .. })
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
                "todo invocation cancelled before execution".to_owned(),
            ));
        }

        let input: TodoInput =
            serde_json::from_value(invocation.arguments_json).map_err(|error| {
                InteractError::InvalidInput {
                    field: "arguments",
                    reason: error.to_string(),
                }
            })?;

        let require_append = !matches!(input, TodoInput::List { .. });
        authorize_session_capabilities(
            TODO_TOOL_ID,
            invocation.session_id,
            &invocation.granted_capabilities,
            require_append,
        )?;

        let (details, depth_by_id) =
            self.execute_input_with_depths(invocation.session_id, input)?;
        let summary_text = format_todo_output_text(&details, &depth_by_id);
        let details_json =
            serde_json::to_value(&details).map_err(|error| InteractError::Storage {
                context: "serialize todo result",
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

/// JSON Schema advertised in [`TodoTool`]'s [`oms_contracts::ToolDescriptor`].
pub fn todo_input_schema_json() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["op"],
        "properties": {
            "op": {
                "type": "string",
                "enum": ["add", "update", "complete", "remove", "list", "clear"]
            },
            "id": { "type": "string", "minLength": 1, "maxLength": MAX_TODO_ID_BYTES },
            "title": { "type": "string", "minLength": 1, "maxLength": MAX_TODO_TITLE_BYTES },
            "parent_id": { "type": ["string", "null"], "maxLength": MAX_TODO_ID_BYTES },
            "group": { "type": ["string", "null"], "maxLength": MAX_TODO_GROUP_BYTES },
            "notes": { "type": ["string", "null"], "maxLength": MAX_TODO_NOTES_BYTES },
            "status": {
                "type": "string",
                "enum": ["pending", "in_progress", "completed", "blocked"]
            },
            "blocked_reason": { "type": ["string", "null"], "maxLength": MAX_TODO_BLOCKED_REASON_BYTES },
            "cascade": { "type": "boolean" }
        }
    })
}

struct ListFilter {
    status: Option<TodoStatus>,
    group: Option<String>,
    parent_id: Option<TodoItemId>,
}

impl ListFilter {
    fn matches(&self, item: &TodoItem) -> bool {
        if let Some(expected_status) = self.status {
            if item.status != expected_status {
                return false;
            }
        }
        if let Some(expected_group) = &self.group {
            if item.group.as_deref() != Some(expected_group.as_str()) {
                return false;
            }
        }
        if let Some(expected_parent) = &self.parent_id {
            if item.parent_id.as_ref() != Some(expected_parent) {
                return false;
            }
        }
        true
    }
}

fn format_todo_output_text(
    details: &TodoToolDetails,
    depth_by_id: &BTreeMap<TodoItemId, usize>,
) -> String {
    let mut lines = vec![format!("Todo HUD: {}", details.hud.summary_line)];
    if let Some(cleared) = details.cleared_count {
        lines.push(format!("Cleared {cleared} task(s)."));
    }
    if details.items.is_empty() {
        lines.push("No tasks.".to_owned());
        return lines.join("\n");
    }

    for item in &details.items {
        let depth = depth_by_id
            .get(&item.id)
            .copied()
            .unwrap_or_else(|| usize::from(item.parent_id.is_some()));
        let indent = "  ".repeat(depth);
        let title = sanitize_single_line(&item.title);
        let group_tag = item.group.as_deref().map_or_else(String::new, |group| {
            format!(" [{}]", sanitize_single_line(group))
        });
        let blocked_tag = item
            .blocked_reason
            .as_deref()
            .map_or_else(String::new, |reason| {
                format!(" (blocked: {})", sanitize_single_line(reason))
            });
        lines.push(format!(
            "{indent}{} ({}) {title}{group_tag}{blocked_tag}",
            item.status.marker(),
            item.id
        ));
    }
    lines.join("\n")
}
