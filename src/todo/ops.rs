//! Mutation and hierarchy/transition validation operations for [`crate::TodoListState`].

use std::collections::{BTreeMap, BTreeSet};

use oms_sdk::sanitize_terminal_text;

use crate::{
    error::InteractError,
    redaction::{REDACTED_MARKER, TextRedactor, truncate_utf8_bytes},
    todo::model::{
        AddTodoItem, FieldUpdate, MAX_TODO_BLOCKED_REASON_BYTES, MAX_TODO_DEPTH,
        MAX_TODO_GROUP_BYTES, MAX_TODO_ID_BYTES, MAX_TODO_ITEMS_PER_SESSION, MAX_TODO_NOTES_BYTES,
        MAX_TODO_TITLE_BYTES, TODO_SCHEMA_VERSION, TodoItem, TodoItemId, TodoListState, TodoStatus,
        UpdateTodoItem,
    },
};

impl TodoListState {
    /// Verify all structural, bound, cycle, and depth invariants fail-closed (`CS-34`, `CS-37`).
    pub fn validate(&self) -> Result<(), InteractError> {
        if self.schema_version != TODO_SCHEMA_VERSION {
            return Err(InteractError::InvalidInput {
                field: "todo.schema_version",
                reason: format!(
                    "unsupported todo schema version {} (expected {TODO_SCHEMA_VERSION})",
                    self.schema_version
                ),
            });
        }
        if self.items.len() > MAX_TODO_ITEMS_PER_SESSION {
            return Err(InteractError::LimitExceeded {
                field: "todo.items",
                max: MAX_TODO_ITEMS_PER_SESSION,
                actual: self.items.len(),
            });
        }

        let mut index_by_id = BTreeMap::new();
        for (index, item) in self.items.iter().enumerate() {
            validate_non_blank_bounded("todo.title", &item.title, MAX_TODO_TITLE_BYTES)?;
            if let Some(group) = &item.group {
                validate_non_blank_bounded("todo.group", group, MAX_TODO_GROUP_BYTES)?;
            }
            if let Some(notes) = &item.notes {
                validate_optional_bounded("todo.notes", notes, MAX_TODO_NOTES_BYTES)?;
            }
            if let Some(reason) = &item.blocked_reason {
                validate_non_blank_bounded(
                    "todo.blocked_reason",
                    reason,
                    MAX_TODO_BLOCKED_REASON_BYTES,
                )?;
                if item.status != TodoStatus::Blocked {
                    return Err(InteractError::InvalidInput {
                        field: "todo.blocked_reason",
                        reason: format!(
                            "blocked_reason is only allowed when status is blocked (item `{}` is {})",
                            item.id, item.status
                        ),
                    });
                }
            }
            if index_by_id.insert(item.id.clone(), index).is_some() {
                return Err(InteractError::DuplicateId {
                    entity: "todo",
                    id: item.id.to_string(),
                });
            }
        }

        for item in &self.items {
            let depth = compute_item_depth(&item.id, &self.items, &index_by_id)?;
            if depth > MAX_TODO_DEPTH {
                return Err(InteractError::LimitExceeded {
                    field: "todo.depth",
                    max: MAX_TODO_DEPTH,
                    actual: depth,
                });
            }
            if item.status != TodoStatus::Completed {
                if let Some(parent_id) = &item.parent_id {
                    if let Some(&parent_idx) = index_by_id.get(parent_id) {
                        if let Some(parent) = self.items.get(parent_idx) {
                            if parent.status == TodoStatus::Completed {
                                return Err(InteractError::InvalidTransition {
                                    from: parent.status.as_str().to_owned(),
                                    to: item.status.as_str().to_owned(),
                                    reason: format!(
                                        "cannot have {} child `{}` under completed parent `{}`; reopen parent first",
                                        item.status, item.id, parent.id
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Return a copy of this checklist with every item's ID, parent link, title, group, notes,
    /// and blocked reason re-redacted through `redactor` (`CS-55`).
    pub(crate) fn redacted(&self, redactor: &TextRedactor) -> Self {
        let mut used_ids = BTreeSet::new();
        let mut id_map = BTreeMap::new();

        // Reserve unchanged non-secret IDs first so secret redaction never renames them.
        for item in &self.items {
            let base = redact_todo_id(&item.id, redactor);
            if base == item.id {
                used_ids.insert(item.id.clone());
                id_map.insert(item.id.clone(), item.id.clone());
            }
        }
        for item in &self.items {
            if id_map.contains_key(&item.id) {
                continue;
            }
            let base = redact_todo_id(&item.id, redactor);
            let unique = disambiguate_todo_id(&base, &used_ids);
            used_ids.insert(unique.clone());
            id_map.insert(item.id.clone(), unique);
        }

        let items =
            self.items
                .iter()
                .map(|item| {
                    let id = id_map
                        .get(&item.id)
                        .cloned()
                        .unwrap_or_else(|| redact_todo_id(&item.id, redactor));
                    let parent_id = item.parent_id.as_ref().map(|parent| {
                        id_map
                            .get(parent)
                            .cloned()
                            .unwrap_or_else(|| redact_todo_id(parent, redactor))
                    });
                    let title = redact_required_text(&item.title, MAX_TODO_TITLE_BYTES, redactor);
                    let group = item
                        .group
                        .as_deref()
                        .map(|raw| redact_required_text(raw, MAX_TODO_GROUP_BYTES, redactor));
                    let notes = item.notes.as_deref().map(|raw| {
                        truncate_utf8_bytes(&redactor.redact(raw), MAX_TODO_NOTES_BYTES)
                    });
                    let blocked_reason = item.blocked_reason.as_deref().map(|raw| {
                        redact_required_text(raw, MAX_TODO_BLOCKED_REASON_BYTES, redactor)
                    });
                    TodoItem {
                        id,
                        title,
                        status: item.status,
                        parent_id,
                        group,
                        notes,
                        blocked_reason,
                        created_at_ms: item.created_at_ms,
                        updated_at_ms: item.updated_at_ms,
                        completed_at_ms: item.completed_at_ms,
                    }
                })
                .collect();

        Self {
            schema_version: self.schema_version,
            session_id: self.session_id,
            revision: self.revision,
            next_seq: self.next_seq,
            items,
        }
    }

    /// Add one validated task, applying secret redaction and bumping `revision` atomically.
    pub fn add_item(
        &mut self,
        request: AddTodoItem,
        now_ms: u64,
        redactor: &TextRedactor,
    ) -> Result<TodoItem, InteractError> {
        if self.items.len() >= MAX_TODO_ITEMS_PER_SESSION {
            return Err(InteractError::LimitExceeded {
                field: "todo.items",
                max: MAX_TODO_ITEMS_PER_SESSION,
                actual: self.items.len().saturating_add(1),
            });
        }

        let mut candidate = self.clone();
        let item_id = match request.id {
            Some(explicit_id) => {
                let safe_id = redact_todo_id(&explicit_id, redactor);
                if candidate.find(&safe_id).is_some() {
                    return Err(InteractError::DuplicateId {
                        entity: "todo",
                        id: safe_id.to_string(),
                    });
                }
                safe_id
            }
            None => candidate.allocate_next_id()?,
        };

        let status = request.status.unwrap_or(TodoStatus::Pending);
        let title = sanitize_and_redact_required(
            "todo.title",
            &request.title,
            MAX_TODO_TITLE_BYTES,
            redactor,
        )?;
        let group = match request.group {
            Some(raw_group) => Some(sanitize_and_redact_required(
                "todo.group",
                &raw_group,
                MAX_TODO_GROUP_BYTES,
                redactor,
            )?),
            None => None,
        };
        let notes = match request.notes {
            Some(raw_notes) => Some(sanitize_and_redact_optional(
                "todo.notes",
                &raw_notes,
                MAX_TODO_NOTES_BYTES,
                redactor,
            )?),
            None => None,
        };
        let blocked_reason = match request.blocked_reason {
            Some(raw_reason) => {
                if status != TodoStatus::Blocked {
                    return Err(InteractError::InvalidInput {
                        field: "todo.blocked_reason",
                        reason: "blocked_reason requires status = blocked".to_owned(),
                    });
                }
                Some(sanitize_and_redact_required(
                    "todo.blocked_reason",
                    &raw_reason,
                    MAX_TODO_BLOCKED_REASON_BYTES,
                    redactor,
                )?)
            }
            None => None,
        };

        let safe_parent_id = request
            .parent_id
            .as_ref()
            .map(|parent_id| redact_todo_id(parent_id, redactor));
        if let Some(parent_id) = &safe_parent_id {
            if parent_id == &item_id {
                return Err(InteractError::InvalidTransition {
                    from: item_id.to_string(),
                    to: parent_id.to_string(),
                    reason: "a todo item cannot be its own parent".to_owned(),
                });
            }
            if candidate.find(parent_id).is_none() {
                return Err(InteractError::NotFound {
                    entity: "parent todo",
                    id: parent_id.to_string(),
                });
            }
        }

        let item = TodoItem {
            id: item_id,
            title,
            status,
            parent_id: safe_parent_id,
            group,
            notes,
            blocked_reason,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            completed_at_ms: (status == TodoStatus::Completed).then_some(now_ms),
        };

        candidate.items.push(item.clone());
        candidate.validate()?;
        candidate.bump_revision()?;
        *self = candidate;
        Ok(item)
    }

    /// Update an existing task with strict status transition, hierarchy, and redaction checks.
    pub fn update_item(
        &mut self,
        request: UpdateTodoItem,
        now_ms: u64,
        redactor: &TextRedactor,
    ) -> Result<TodoItem, InteractError> {
        let mut candidate = self.clone();
        let target_id = redact_todo_id(&request.id, redactor);
        let Some(position) = candidate
            .items
            .iter()
            .position(|existing| existing.id == target_id)
        else {
            return Err(InteractError::NotFound {
                entity: "todo",
                id: target_id.to_string(),
            });
        };

        let current_status = candidate
            .items
            .get(position)
            .map_or(TodoStatus::Pending, |item| item.status);

        if let Some(target_status) = request.status {
            if !current_status.can_transition_to(target_status) {
                return Err(InteractError::InvalidTransition {
                    from: current_status.as_str().to_owned(),
                    to: target_status.as_str().to_owned(),
                    reason: transition_rejection_reason(current_status, target_status),
                });
            }
            if target_status == TodoStatus::Completed {
                let open_children = candidate
                    .descendants_of(&target_id)
                    .into_iter()
                    .filter_map(|child_id| candidate.find(&child_id))
                    .filter(|child| child.status != TodoStatus::Completed)
                    .count();
                if open_children > 0 {
                    return Err(InteractError::InvalidTransition {
                        from: current_status.as_str().to_owned(),
                        to: target_status.as_str().to_owned(),
                        reason: format!(
                            "cannot complete parent `{target_id}` while {open_children} descendant task(s) remain open; complete children first or use op=complete with cascade=true"
                        ),
                    });
                }
            }
        }

        let parent_update = match request.parent_id {
            FieldUpdate::Unchanged => FieldUpdate::Unchanged,
            FieldUpdate::Clear => FieldUpdate::Clear,
            FieldUpdate::Set(new_parent) => {
                let safe_parent = redact_todo_id(&new_parent, redactor);
                if safe_parent == target_id {
                    return Err(InteractError::InvalidTransition {
                        from: target_id.to_string(),
                        to: safe_parent.to_string(),
                        reason: "a todo item cannot be its own parent".to_owned(),
                    });
                }
                if candidate.find(&safe_parent).is_none() {
                    return Err(InteractError::NotFound {
                        entity: "parent todo",
                        id: safe_parent.to_string(),
                    });
                }
                FieldUpdate::Set(safe_parent)
            }
        };

        let Some(item) = candidate.items.get_mut(position) else {
            return Err(InteractError::NotFound {
                entity: "todo",
                id: target_id.to_string(),
            });
        };

        if let Some(raw_title) = request.title {
            item.title = sanitize_and_redact_required(
                "todo.title",
                &raw_title,
                MAX_TODO_TITLE_BYTES,
                redactor,
            )?;
        }
        if let Some(target_status) = request.status {
            item.status = target_status;
            if target_status == TodoStatus::Completed {
                item.completed_at_ms = Some(now_ms);
            } else {
                item.completed_at_ms = None;
            }
            if target_status != TodoStatus::Blocked {
                item.blocked_reason = None;
            }
        }
        match parent_update {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => item.parent_id = None,
            FieldUpdate::Set(new_parent) => item.parent_id = Some(new_parent),
        }
        match request.group {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => item.group = None,
            FieldUpdate::Set(raw_group) => {
                item.group = Some(sanitize_and_redact_required(
                    "todo.group",
                    &raw_group,
                    MAX_TODO_GROUP_BYTES,
                    redactor,
                )?);
            }
        }
        match request.notes {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => item.notes = None,
            FieldUpdate::Set(raw_notes) => {
                item.notes = Some(sanitize_and_redact_optional(
                    "todo.notes",
                    &raw_notes,
                    MAX_TODO_NOTES_BYTES,
                    redactor,
                )?);
            }
        }
        match request.blocked_reason {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => item.blocked_reason = None,
            FieldUpdate::Set(raw_reason) => {
                if item.status != TodoStatus::Blocked {
                    return Err(InteractError::InvalidInput {
                        field: "todo.blocked_reason",
                        reason: "blocked_reason can only be set when task status is blocked"
                            .to_owned(),
                    });
                }
                item.blocked_reason = Some(sanitize_and_redact_required(
                    "todo.blocked_reason",
                    &raw_reason,
                    MAX_TODO_BLOCKED_REASON_BYTES,
                    redactor,
                )?);
            }
        }
        item.updated_at_ms = now_ms;
        let updated = item.clone();

        candidate.validate()?;
        candidate.bump_revision()?;
        *self = candidate;
        Ok(updated)
    }

    /// Complete `id` (and optionally all non-blocked descendants when `cascade == true`).
    ///
    /// Fails closed if `id` is `Blocked`, if any descendant is `Blocked`, or if open descendants
    /// remain while `cascade == false`.
    pub fn complete_item(
        &mut self,
        id: &TodoItemId,
        cascade: bool,
        now_ms: u64,
    ) -> Result<Vec<TodoItemId>, InteractError> {
        let mut candidate = self.clone();
        let Some(target) = candidate.find(id) else {
            return Err(InteractError::NotFound {
                entity: "todo",
                id: id.to_string(),
            });
        };
        if !target.status.can_transition_to(TodoStatus::Completed) {
            return Err(InteractError::InvalidTransition {
                from: target.status.as_str().to_owned(),
                to: TodoStatus::Completed.as_str().to_owned(),
                reason: transition_rejection_reason(target.status, TodoStatus::Completed),
            });
        }

        let descendants = candidate.descendants_of(id);
        let mut to_complete = Vec::new();
        for descendant_id in &descendants {
            if let Some(child) = candidate.find(descendant_id) {
                if child.status == TodoStatus::Blocked {
                    return Err(InteractError::InvalidTransition {
                        from: TodoStatus::Blocked.as_str().to_owned(),
                        to: TodoStatus::Completed.as_str().to_owned(),
                        reason: format!(
                            "cannot complete `{id}` while descendant `{descendant_id}` is blocked"
                        ),
                    });
                }
                if child.status != TodoStatus::Completed {
                    if !cascade {
                        return Err(InteractError::InvalidTransition {
                            from: target.status.as_str().to_owned(),
                            to: TodoStatus::Completed.as_str().to_owned(),
                            reason: format!(
                                "cannot complete parent `{id}` while descendant `{descendant_id}` is {}; complete children first or pass cascade=true",
                                child.status
                            ),
                        });
                    }
                    to_complete.push(descendant_id.clone());
                }
            }
        }
        to_complete.push(id.clone());

        let complete_set: BTreeSet<TodoItemId> = to_complete.iter().cloned().collect();
        for item in &mut candidate.items {
            if complete_set.contains(&item.id) {
                item.status = TodoStatus::Completed;
                item.blocked_reason = None;
                item.updated_at_ms = now_ms;
                item.completed_at_ms = Some(now_ms);
            }
        }

        candidate.validate()?;
        candidate.bump_revision()?;
        *self = candidate;
        Ok(to_complete)
    }

    /// Remove `id` (and all descendants when `cascade == true`).
    ///
    /// Fails closed if `id` has children and `cascade == false`.
    pub fn remove_item(
        &mut self,
        id: &TodoItemId,
        cascade: bool,
    ) -> Result<Vec<TodoItemId>, InteractError> {
        let mut candidate = self.clone();
        if candidate.find(id).is_none() {
            return Err(InteractError::NotFound {
                entity: "todo",
                id: id.to_string(),
            });
        }

        let descendants = candidate.descendants_of(id);
        if !descendants.is_empty() && !cascade {
            return Err(InteractError::InvalidTransition {
                from: "parent_with_children".to_owned(),
                to: "removed".to_owned(),
                reason: format!(
                    "cannot remove task `{id}` with {} descendant(s) unless cascade=true",
                    descendants.len()
                ),
            });
        }

        let mut removed = vec![id.clone()];
        removed.extend(descendants);
        let removed_set: BTreeSet<TodoItemId> = removed.iter().cloned().collect();
        candidate
            .items
            .retain(|item| !removed_set.contains(&item.id));
        candidate.validate()?;
        candidate.bump_revision()?;
        *self = candidate;
        Ok(removed)
    }

    /// Clear all items from the session checklist, returning the number removed.
    pub fn clear(&mut self) -> Result<usize, InteractError> {
        let count = self.items.len();
        self.items.clear();
        self.bump_revision()?;
        Ok(count)
    }

    fn allocate_next_id(&mut self) -> Result<TodoItemId, InteractError> {
        for _attempt in 0..=MAX_TODO_ITEMS_PER_SESSION {
            let seq = self.next_seq;
            self.next_seq = seq.checked_add(1).ok_or(InteractError::LimitExceeded {
                field: "todo.next_seq",
                max: usize::MAX,
                actual: usize::MAX,
            })?;
            let candidate = TodoItemId::new(format!("todo-{seq}"))?;
            if self.find(&candidate).is_none() {
                return Ok(candidate);
            }
        }
        Err(InteractError::LimitExceeded {
            field: "todo.items",
            max: MAX_TODO_ITEMS_PER_SESSION,
            actual: MAX_TODO_ITEMS_PER_SESSION.saturating_add(1),
        })
    }

    fn bump_revision(&mut self) -> Result<(), InteractError> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or(InteractError::LimitExceeded {
                field: "todo.revision",
                max: usize::MAX,
                actual: usize::MAX,
            })?;
        Ok(())
    }
}

fn compute_item_depth(
    start_id: &TodoItemId,
    items: &[TodoItem],
    index_by_id: &BTreeMap<TodoItemId, usize>,
) -> Result<usize, InteractError> {
    let mut visited = BTreeSet::new();
    visited.insert(start_id.clone());

    let mut depth = 0usize;
    let mut current_id = start_id;
    loop {
        let Some(&idx) = index_by_id.get(current_id) else {
            return Err(InteractError::NotFound {
                entity: "parent todo",
                id: current_id.to_string(),
            });
        };
        let Some(item) = items.get(idx) else {
            return Err(InteractError::NotFound {
                entity: "parent todo",
                id: current_id.to_string(),
            });
        };
        let Some(parent_id) = &item.parent_id else {
            return Ok(depth);
        };
        if !index_by_id.contains_key(parent_id) {
            return Err(InteractError::NotFound {
                entity: "parent todo",
                id: parent_id.to_string(),
            });
        }
        if !visited.insert(parent_id.clone()) {
            return Err(InteractError::InvalidTransition {
                from: current_id.to_string(),
                to: parent_id.to_string(),
                reason: "parent_id chain forms a cycle".to_owned(),
            });
        }
        depth = depth.checked_add(1).ok_or(InteractError::LimitExceeded {
            field: "todo.depth",
            max: MAX_TODO_DEPTH,
            actual: usize::MAX,
        })?;
        if depth > MAX_TODO_DEPTH {
            return Err(InteractError::LimitExceeded {
                field: "todo.depth",
                max: MAX_TODO_DEPTH,
                actual: depth,
            });
        }
        current_id = parent_id;
    }
}

fn transition_rejection_reason(from: TodoStatus, to: TodoStatus) -> String {
    match (from, to) {
        (TodoStatus::Blocked, TodoStatus::Completed) => {
            "blocked task must be unblocked (pending or in_progress) before completing".to_owned()
        }
        (TodoStatus::Completed, TodoStatus::Blocked) => {
            "completed task must be reopened (pending or in_progress) before marking blocked"
                .to_owned()
        }
        _ => format!("transition from {from} to {to} is not permitted"),
    }
}

fn validate_non_blank_bounded(
    field: &'static str,
    text: &str,
    max_bytes: usize,
) -> Result<(), InteractError> {
    validate_optional_bounded(field, text, max_bytes)?;
    if sanitize_terminal_text(text).trim().is_empty() {
        return Err(InteractError::InvalidInput {
            field,
            reason: "must not be empty or whitespace-only".to_owned(),
        });
    }
    Ok(())
}

fn validate_optional_bounded(
    field: &'static str,
    text: &str,
    max_bytes: usize,
) -> Result<(), InteractError> {
    if text.len() > max_bytes {
        return Err(InteractError::LimitExceeded {
            field,
            max: max_bytes,
            actual: text.len(),
        });
    }
    if text.bytes().any(|byte| byte == 0) {
        return Err(InteractError::InvalidInput {
            field,
            reason: "must not contain NUL bytes".to_owned(),
        });
    }
    Ok(())
}

fn sanitize_and_redact_required(
    field: &'static str,
    raw: &str,
    max_bytes: usize,
    redactor: &TextRedactor,
) -> Result<String, InteractError> {
    validate_non_blank_bounded(field, raw, max_bytes)?;
    let redacted = redactor.redact(raw.trim());
    let bounded = truncate_utf8_bytes(&redacted, max_bytes);
    validate_non_blank_bounded(field, &bounded, max_bytes)?;
    Ok(bounded)
}

fn sanitize_and_redact_optional(
    field: &'static str,
    raw: &str,
    max_bytes: usize,
    redactor: &TextRedactor,
) -> Result<String, InteractError> {
    validate_optional_bounded(field, raw, max_bytes)?;
    let redacted = redactor.redact(raw);
    Ok(truncate_utf8_bytes(&redacted, max_bytes))
}

pub(crate) fn redact_todo_id(id: &TodoItemId, redactor: &TextRedactor) -> TodoItemId {
    let redacted = redactor.redact(id.as_str());
    if redacted == id.as_str() {
        return id.clone();
    }
    let normalized = redacted.replace(REDACTED_MARKER, "REDACTED");
    let mut cleaned = String::with_capacity(normalized.len().min(MAX_TODO_ID_BYTES));
    for ch in normalized.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            ch
        } else {
            '_'
        };
        if cleaned.is_empty() && !mapped.is_ascii_alphanumeric() {
            continue;
        }
        if cleaned.len().saturating_add(1) > MAX_TODO_ID_BYTES {
            break;
        }
        cleaned.push(mapped);
    }
    if cleaned.is_empty() {
        return TodoItemId::redacted_fallback();
    }
    TodoItemId::new(cleaned).unwrap_or_else(|_| TodoItemId::redacted_fallback())
}

fn disambiguate_todo_id(base: &TodoItemId, used_ids: &BTreeSet<TodoItemId>) -> TodoItemId {
    if !used_ids.contains(base) {
        return base.clone();
    }
    for suffix in 2usize..=MAX_TODO_ITEMS_PER_SESSION.saturating_add(2) {
        let suffix_str = format!("-{suffix}");
        let max_prefix = MAX_TODO_ID_BYTES.saturating_sub(suffix_str.len());
        let prefix = truncate_utf8_bytes(base.as_str(), max_prefix);
        let candidate_str = if prefix.is_empty() {
            format!("REDACTED{suffix_str}")
        } else {
            format!("{prefix}{suffix_str}")
        };
        if let Ok(candidate) = TodoItemId::new(candidate_str) {
            if !used_ids.contains(&candidate) {
                return candidate;
            }
        }
    }
    base.clone()
}

fn redact_required_text(raw: &str, max_bytes: usize, redactor: &TextRedactor) -> String {
    let redacted = redactor.redact(raw.trim());
    let bounded = truncate_utf8_bytes(&redacted, max_bytes);
    if sanitize_terminal_text(&bounded).trim().is_empty() {
        REDACTED_MARKER.to_owned()
    } else {
        bounded
    }
}
