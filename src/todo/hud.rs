//! Summary snapshot projection for the TUI `TodoHud` surface.
//!
//! All user/model-supplied display text is sanitized with [`oms_sdk::sanitize_terminal_text`]
//! so terminal escape sequences and bidi controls can never reach the TUI (`R16`, `CS-55`).

use std::collections::{BTreeMap, BTreeSet};

use oms_contracts::SessionId;
use serde::{Deserialize, Serialize};

use crate::{
    redaction::sanitize_single_line,
    todo::model::{TodoItem, TodoItemId, TodoListState, TodoStatus},
};

/// Default maximum visible rows projected in [`TodoHudSnapshot`] (`CS-37`).
pub const DEFAULT_TODO_HUD_VISIBLE_ITEMS: usize = 8;

/// Hard upper bound on visible rows in a single [`TodoHudSnapshot`] (`CS-37`).
pub const MAX_TODO_HUD_VISIBLE_ITEMS: usize = 32;

/// One terminal-safe row projected for the TUI `TodoHud` widget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoHudItem {
    /// Stable task identifier.
    pub id: TodoItemId,
    /// Optional parent task identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<TodoItemId>,
    /// Optional sanitized group/phase name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Terminal-safe single-line task title.
    pub title: String,
    /// Current task lifecycle state.
    pub status: TodoStatus,
    /// Indentation depth (`0` for root tasks).
    pub depth: usize,
    /// Optional sanitized blocked explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Direct child count.
    pub child_count: usize,
    /// Completed direct child count.
    pub completed_child_count: usize,
}

/// Compact deterministic checklist snapshot tailored for TUI `TodoHud` rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoHudSnapshot {
    /// Owning session identifier.
    pub session_id: SessionId,
    /// Monotonic checklist revision corresponding to this projection.
    pub revision: u64,
    /// Total tasks in the checklist.
    pub total: usize,
    /// Count of [`TodoStatus::Pending`] tasks.
    pub pending: usize,
    /// Count of [`TodoStatus::InProgress`] tasks.
    pub in_progress: usize,
    /// Count of [`TodoStatus::Completed`] tasks.
    pub completed: usize,
    /// Count of [`TodoStatus::Blocked`] tasks.
    pub blocked: usize,
    /// Whole-number completion percentage (`0..=100`).
    pub completion_percent: u8,
    /// Highlighted current task (deepest active `InProgress`, else first `Pending`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_item: Option<TodoHudItem>,
    /// Bounded walking-viewport items in hierarchical DFS order.
    pub visible_items: Vec<TodoHudItem>,
    /// Number of items omitted from `visible_items` due to viewport cap.
    pub hidden_count: usize,
    /// Concise single-line HUD status summary (e.g. `"2/5 done (40%) · 1 active · 1 blocked"`).
    pub summary_line: String,
}

/// Project a [`TodoListState`] into a terminal-safe, bounded [`TodoHudSnapshot`].
pub fn project_todo_hud(state: &TodoListState, max_visible: usize) -> TodoHudSnapshot {
    let cap = max_visible.clamp(1, MAX_TODO_HUD_VISIBLE_ITEMS);
    let ordered = state.hierarchical_order();

    let mut pending = 0usize;
    let mut in_progress = 0usize;
    let mut completed = 0usize;
    let mut blocked = 0usize;

    let mut child_counts: BTreeMap<&TodoItemId, (usize, usize)> = BTreeMap::new();
    for item in &state.items {
        match item.status {
            TodoStatus::Pending => pending = pending.saturating_add(1),
            TodoStatus::InProgress => in_progress = in_progress.saturating_add(1),
            TodoStatus::Completed => completed = completed.saturating_add(1),
            TodoStatus::Blocked => blocked = blocked.saturating_add(1),
        }
        if let Some(parent_id) = &item.parent_id {
            let entry = child_counts.entry(parent_id).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(1);
            if item.status == TodoStatus::Completed {
                entry.1 = entry.1.saturating_add(1);
            }
        }
    }

    let total = ordered.len();
    let completion_percent = compute_completion_percent(completed, total);

    let hud_rows: Vec<TodoHudItem> = ordered
        .iter()
        .map(|&(depth, item)| {
            let (child_count, completed_child_count) =
                child_counts.get(&item.id).copied().unwrap_or((0, 0));
            to_hud_item(item, depth, child_count, completed_child_count)
        })
        .collect();

    let active_item = select_active_hud_item(&hud_rows);
    let visible_items = select_visible_rows(&hud_rows, cap);
    let hidden_count = total.saturating_sub(visible_items.len());
    let summary_line = format_hud_summary(
        total,
        completed,
        in_progress,
        pending,
        blocked,
        completion_percent,
    );

    TodoHudSnapshot {
        session_id: state.session_id,
        revision: state.revision,
        total,
        pending,
        in_progress,
        completed,
        blocked,
        completion_percent,
        active_item,
        visible_items,
        hidden_count,
        summary_line,
    }
}

fn to_hud_item(
    item: &TodoItem,
    depth: usize,
    child_count: usize,
    completed_child_count: usize,
) -> TodoHudItem {
    TodoHudItem {
        id: item.id.clone(),
        parent_id: item.parent_id.clone(),
        group: item.group.as_deref().map(sanitize_single_line),
        title: sanitize_single_line(&item.title),
        status: item.status,
        depth,
        blocked_reason: item.blocked_reason.as_deref().map(sanitize_single_line),
        child_count,
        completed_child_count,
    }
}

fn select_active_hud_item(rows: &[TodoHudItem]) -> Option<TodoHudItem> {
    let mut deepest_in_progress: Option<&TodoHudItem> = None;
    for row in rows {
        if row.status == TodoStatus::InProgress {
            let take = match deepest_in_progress {
                None => true,
                Some(best) => row.depth > best.depth,
            };
            if take {
                deepest_in_progress = Some(row);
            }
        }
    }
    if let Some(active) = deepest_in_progress {
        return Some(active.clone());
    }
    rows.iter()
        .find(|row| row.status == TodoStatus::Pending)
        .cloned()
}

fn select_visible_rows(rows: &[TodoHudItem], cap: usize) -> Vec<TodoHudItem> {
    if rows.len() <= cap {
        return rows.to_vec();
    }

    let mut chosen_indices = BTreeSet::new();

    // 1. Always prioritize in-progress tasks.
    for (index, row) in rows.iter().enumerate() {
        if chosen_indices.len() >= cap {
            break;
        }
        if row.status == TodoStatus::InProgress {
            chosen_indices.insert(index);
        }
    }

    // 2. Include up to one completed context row if open work remains and room allows.
    let has_open = rows.iter().any(|row| row.status != TodoStatus::Completed);
    if has_open && chosen_indices.len() < cap {
        if let Some((last_done_idx, _)) = rows
            .iter()
            .enumerate()
            .rev()
            .find(|(_, row)| row.status == TodoStatus::Completed)
        {
            chosen_indices.insert(last_done_idx);
        }
    }

    // 3. Fill with blocked and pending tasks in hierarchical DFS order.
    for (index, row) in rows.iter().enumerate() {
        if chosen_indices.len() >= cap {
            break;
        }
        if matches!(row.status, TodoStatus::Blocked | TodoStatus::Pending) {
            chosen_indices.insert(index);
        }
    }

    // 4. If every task is completed, fill remaining slots with the trailing completed tasks.
    for (index, _) in rows.iter().enumerate().rev() {
        if chosen_indices.len() >= cap {
            break;
        }
        chosen_indices.insert(index);
    }

    chosen_indices
        .into_iter()
        .filter_map(|index| rows.get(index).cloned())
        .collect()
}

fn compute_completion_percent(completed: usize, total: usize) -> u8 {
    if total == 0 {
        return 0;
    }
    let numerator = u128::try_from(completed).unwrap_or(0).saturating_mul(100);
    let denominator = u128::try_from(total).unwrap_or(1);
    let percent = numerator.checked_div(denominator).unwrap_or(0).min(100);
    u8::try_from(percent).unwrap_or(100)
}

fn format_hud_summary(
    total: usize,
    completed: usize,
    in_progress: usize,
    pending: usize,
    blocked: usize,
    completion_percent: u8,
) -> String {
    if total == 0 {
        return "0 tasks".to_owned();
    }
    let mut parts = vec![format!("{completed}/{total} done ({completion_percent}%)")];
    if in_progress > 0 {
        parts.push(format!("{in_progress} active"));
    }
    if pending > 0 {
        parts.push(format!("{pending} pending"));
    }
    if blocked > 0 {
        parts.push(format!("{blocked} blocked"));
    }
    parts.join(" · ")
}
