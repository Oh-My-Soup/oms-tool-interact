//! Behavior-named integration tests for [`oms_tool_interact::TodoTool`], atomic persistence,
//! and TUI `TodoHud` snapshot projection.

use std::sync::Arc;

use oms_contracts::{BranchId, LogicalCallId, SessionId, ToolInvocation, TurnId};
use oms_sdk::{
    CancelSignal, DenyAllHostCapProxy, EarlierSettled, FixedClock, ProgressReporter, SdkError,
    Tool, ToolExecutionContext,
};
use oms_tool_interact::{
    FieldUpdate, InteractError, MAX_TODO_DEPTH, MAX_TODO_ITEMS_PER_SESSION, REDACTED_MARKER,
    TODO_TOOL_ID, TextRedactor, TodoInput, TodoItemId, TodoOp, TodoStatus, TodoTool,
    TodoToolDetails, project_todo_hud, session_todo_file_name,
};
use serde_json::json;

fn make_invocation(session_id: SessionId, arguments_json: serde_json::Value) -> ToolInvocation {
    ToolInvocation {
        logical_call_id: LogicalCallId::new(11),
        tool_id: TODO_TOOL_ID.to_owned(),
        arguments_json,
        session_id,
        branch_id: BranchId::new(1),
        turn_id: TurnId::new(1),
        binding: None,
        granted_capabilities: Vec::new(),
    }
}

fn make_context() -> ToolExecutionContext {
    ToolExecutionContext {
        host_caps: Arc::new(DenyAllHostCapProxy::new("todo uses configured TodoStore")),
        progress: ProgressReporter::noop(LogicalCallId::new(11)),
        cancel: CancelSignal::never(),
        earlier_settled: EarlierSettled::default(),
    }
}

#[tokio::test]
async fn todo_full_lifecycle_supports_parent_child_grouping_and_status_transitions() {
    let clock = Arc::new(FixedClock::new(1_700_000_000_000));
    let tool = TodoTool::in_memory().with_clock(clock.clone());
    let session = SessionId::new(5);

    // 1. Add parent task in group "Architecture"
    let out_parent = tool
        .execute(
            make_invocation(
                session,
                json!({
                    "op": "add",
                    "id": "epic-auth",
                    "title": "Harden auth pipeline",
                    "group": "Architecture",
                    "status": "in_progress"
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let parent_details: TodoToolDetails = serde_json::from_value(out_parent.details_json).unwrap();
    assert_eq!(parent_details.op, TodoOp::Add);
    assert_eq!(parent_details.revision, 1);
    assert_eq!(parent_details.items.len(), 1);
    assert_eq!(parent_details.items[0].created_at_ms, 1_700_000_000_000);

    // 2. Add two child tasks (one blocked, one pending)
    clock.advance_ms(500);
    tool.execute(
        make_invocation(
            session,
            json!({
                "op": "add",
                "id": "child-keys",
                "parent_id": "epic-auth",
                "title": "Rotate signing keys",
                "group": "Architecture",
                "status": "blocked",
                "blocked_reason": "Awaiting security review"
            }),
        ),
        make_context(),
    )
    .await
    .unwrap();

    clock.advance_ms(500);
    let out_auto = tool
        .execute(
            make_invocation(
                session,
                json!({
                    "op": "add",
                    "parent_id": "epic-auth",
                    "title": "Add token expiry test",
                    "group": "Verification"
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let auto_details: TodoToolDetails = serde_json::from_value(out_auto.details_json).unwrap();
    assert_eq!(
        auto_details.affected_ids,
        vec![TodoItemId::new("todo-1").unwrap()]
    );

    // 3. List filtered by status = blocked
    let listed_blocked = tool
        .execute(
            make_invocation(session, json!({ "op": "list", "status": "blocked" })),
            make_context(),
        )
        .await
        .unwrap();
    let blocked_details: TodoToolDetails =
        serde_json::from_value(listed_blocked.details_json).unwrap();
    assert_eq!(blocked_details.items.len(), 1);
    assert_eq!(blocked_details.items[0].id.as_str(), "child-keys");
    assert_eq!(
        blocked_details.items[0].blocked_reason.as_deref(),
        Some("Awaiting security review")
    );

    // 4. Unblock child-keys -> clears blocked_reason automatically; also clear group via null patch
    clock.advance_ms(500);
    let unblocked = tool
        .execute(
            make_invocation(
                session,
                json!({
                    "op": "update",
                    "id": "child-keys",
                    "status": "in_progress",
                    "group": null,
                    "notes": "Security approved"
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let unblocked_details: TodoToolDetails =
        serde_json::from_value(unblocked.details_json).unwrap();
    let updated_child = unblocked_details
        .items
        .iter()
        .find(|item| item.id.as_str() == "child-keys")
        .unwrap();
    assert_eq!(updated_child.status, TodoStatus::InProgress);
    assert_eq!(updated_child.blocked_reason, None);
    assert_eq!(updated_child.group, None);
    assert_eq!(updated_child.notes.as_deref(), Some("Security approved"));

    // 5. Cascade-complete epic-auth (now that no child is blocked)
    clock.advance_ms(500);
    let completed = tool
        .execute(
            make_invocation(
                session,
                json!({
                    "op": "complete",
                    "id": "epic-auth",
                    "cascade": true
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let comp_details: TodoToolDetails = serde_json::from_value(completed.details_json).unwrap();
    assert_eq!(comp_details.affected_ids.len(), 3);
    assert_eq!(comp_details.hud.completed, 3);
    assert_eq!(comp_details.hud.completion_percent, 100);

    // 6. Remove one leaf and then clear remaining
    tool.execute(
        make_invocation(session, json!({ "op": "remove", "id": "todo-1" })),
        make_context(),
    )
    .await
    .unwrap();
    let cleared = tool
        .execute(
            make_invocation(session, json!({ "op": "clear" })),
            make_context(),
        )
        .await
        .unwrap();
    let cleared_details: TodoToolDetails = serde_json::from_value(cleared.details_json).unwrap();
    assert_eq!(cleared_details.cleared_count, Some(2));
    assert_eq!(cleared_details.items.len(), 0);
    assert_eq!(cleared_details.hud.summary_line, "0 tasks");
}

#[test]
fn todo_rejects_invalid_status_transitions_cycles_depth_and_parent_removal() {
    let tool = TodoTool::in_memory();
    let session = SessionId::new(9);

    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("root").unwrap()),
            title: "Root task".to_owned(),
            parent_id: None,
            group: None,
            notes: None,
            status: Some(TodoStatus::InProgress),
            blocked_reason: None,
        },
    )
    .unwrap();

    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("blocker").unwrap()),
            title: "Blocked leaf".to_owned(),
            parent_id: Some(TodoItemId::new("root").unwrap()),
            group: None,
            notes: None,
            status: Some(TodoStatus::Blocked),
            blocked_reason: Some("Waiting on upstream".to_owned()),
        },
    )
    .unwrap();

    // Blocked -> Completed directly is rejected.
    let blocked_complete_err = tool
        .execute_input(
            session,
            TodoInput::Complete {
                id: TodoItemId::new("blocker").unwrap(),
                cascade: false,
            },
        )
        .expect_err("blocked task cannot complete directly");
    assert!(matches!(
        blocked_complete_err,
        InteractError::InvalidTransition { .. }
    ));

    // Parent completion with blocked descendant fails even with cascade = true.
    let cascade_blocked_err = tool
        .execute_input(
            session,
            TodoInput::Complete {
                id: TodoItemId::new("root").unwrap(),
                cascade: true,
            },
        )
        .expect_err("parent with blocked descendant must refuse cascade complete");
    assert!(matches!(
        cascade_blocked_err,
        InteractError::InvalidTransition { .. }
    ));

    // Unblock child -> parent non-cascade complete still fails while child is open.
    tool.execute_input(
        session,
        TodoInput::Update {
            id: TodoItemId::new("blocker").unwrap(),
            title: None,
            status: Some(TodoStatus::Pending),
            parent_id: FieldUpdate::Unchanged,
            group: FieldUpdate::Unchanged,
            notes: FieldUpdate::Unchanged,
            blocked_reason: FieldUpdate::Unchanged,
        },
    )
    .unwrap();
    let open_child_err = tool
        .execute_input(
            session,
            TodoInput::Complete {
                id: TodoItemId::new("root").unwrap(),
                cascade: false,
            },
        )
        .expect_err("parent with open child must fail without cascade");
    assert!(matches!(
        open_child_err,
        InteractError::InvalidTransition { .. }
    ));

    // Removing parent with children fails closed unless cascade = true.
    let remove_parent_err = tool
        .execute_input(
            session,
            TodoInput::Remove {
                id: TodoItemId::new("root").unwrap(),
                cascade: false,
            },
        )
        .expect_err("removing parent with children must fail without cascade");
    assert!(matches!(
        remove_parent_err,
        InteractError::InvalidTransition { .. }
    ));

    // Cycle detection: root cannot become child of its own child.
    let cycle_err = tool
        .execute_input(
            session,
            TodoInput::Update {
                id: TodoItemId::new("root").unwrap(),
                title: None,
                status: None,
                parent_id: FieldUpdate::Set(TodoItemId::new("blocker").unwrap()),
                group: FieldUpdate::Unchanged,
                notes: FieldUpdate::Unchanged,
                blocked_reason: FieldUpdate::Unchanged,
            },
        )
        .expect_err("parent cycle must be rejected");
    assert!(matches!(cycle_err, InteractError::InvalidTransition { .. }));

    // Completed -> Blocked directly is rejected (must reopen first).
    tool.execute_input(
        session,
        TodoInput::Complete {
            id: TodoItemId::new("blocker").unwrap(),
            cascade: false,
        },
    )
    .unwrap();
    let completed_to_blocked = tool
        .execute_input(
            session,
            TodoInput::Update {
                id: TodoItemId::new("blocker").unwrap(),
                title: None,
                status: Some(TodoStatus::Blocked),
                parent_id: FieldUpdate::Unchanged,
                group: FieldUpdate::Unchanged,
                notes: FieldUpdate::Unchanged,
                blocked_reason: FieldUpdate::Set("Nope".to_owned()),
            },
        )
        .expect_err("completed -> blocked without reopening must fail");
    assert!(matches!(
        completed_to_blocked,
        InteractError::InvalidTransition { .. }
    ));

    // Depth cap enforced strictly (`MAX_TODO_DEPTH`).
    let mut parent = TodoItemId::new("root").unwrap();
    for level in 1..=MAX_TODO_DEPTH {
        let next = TodoItemId::new(format!("lvl-{level}")).unwrap();
        tool.execute_input(
            session,
            TodoInput::Add {
                id: Some(next.clone()),
                title: format!("Level {level}"),
                parent_id: Some(parent),
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
        )
        .unwrap();
        parent = next;
    }
    let too_deep_err = tool
        .execute_input(
            session,
            TodoInput::Add {
                id: Some(TodoItemId::new("lvl-overflow").unwrap()),
                title: "Too deep".to_owned(),
                parent_id: Some(parent),
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
        )
        .expect_err("exceeding MAX_TODO_DEPTH must fail closed");
    assert!(matches!(
        too_deep_err,
        InteractError::LimitExceeded {
            field: "todo.depth",
            max: MAX_TODO_DEPTH,
            ..
        }
    ));
}

#[test]
fn todo_hud_projection_computes_progress_active_item_viewport_and_sanitizes_terminal_text() {
    let tool = TodoTool::in_memory().with_hud_visible_limit(3);
    let session = SessionId::new(22);

    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("done-first").unwrap()),
            title: "Completed setup".to_owned(),
            parent_id: None,
            group: Some("Phase A".to_owned()),
            notes: None,
            status: Some(TodoStatus::Completed),
            blocked_reason: None,
        },
    )
    .unwrap();
    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("parent-active").unwrap()),
            title: "Build \x1b[31mUI\x1b[0m\u{202E} layer".to_owned(),
            parent_id: None,
            group: Some("Phase B".to_owned()),
            notes: None,
            status: Some(TodoStatus::InProgress),
            blocked_reason: None,
        },
    )
    .unwrap();
    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("leaf-active").unwrap()),
            title: "Render\tTodoHud\nwidget".to_owned(),
            parent_id: Some(TodoItemId::new("parent-active").unwrap()),
            group: None,
            notes: None,
            status: Some(TodoStatus::InProgress),
            blocked_reason: None,
        },
    )
    .unwrap();
    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("leaf-done").unwrap()),
            title: "Define HUD DTOs".to_owned(),
            parent_id: Some(TodoItemId::new("parent-active").unwrap()),
            group: None,
            notes: None,
            status: Some(TodoStatus::Completed),
            blocked_reason: None,
        },
    )
    .unwrap();
    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("blocked-later").unwrap()),
            title: "Ship docs".to_owned(),
            parent_id: None,
            group: None,
            notes: None,
            status: Some(TodoStatus::Blocked),
            blocked_reason: Some("Need\x1b]0;title\x07 review".to_owned()),
        },
    )
    .unwrap();

    let hud = tool.hud_snapshot(session).unwrap();
    assert_eq!(hud.total, 5);
    assert_eq!(hud.completed, 2);
    assert_eq!(hud.in_progress, 2);
    assert_eq!(hud.blocked, 1);
    assert_eq!(hud.pending, 0);
    assert_eq!(hud.completion_percent, 40);
    assert_eq!(hud.visible_items.len(), 3);
    assert_eq!(hud.hidden_count, 2);
    assert_eq!(hud.summary_line, "2/5 done (40%) · 2 active · 1 blocked");

    // Active item picks deepest in-progress leaf with sanitized single-line title.
    let active = hud.active_item.expect("active item must be chosen");
    assert_eq!(active.id.as_str(), "leaf-active");
    assert_eq!(active.depth, 1);
    assert_eq!(active.title, "Render TodoHud widget");

    // Full projection verifies child counts and ANSI/OSC/bidi sanitization on every field.
    let state = tool.load_state(session).unwrap();
    let full_hud = project_todo_hud(&state, 16);
    let parent_row = full_hud
        .visible_items
        .iter()
        .find(|row| row.id.as_str() == "parent-active")
        .unwrap();
    assert_eq!(parent_row.title, "Build UI layer");
    assert_eq!(parent_row.child_count, 2);
    assert_eq!(parent_row.completed_child_count, 1);

    let blocked_row = full_hud
        .visible_items
        .iter()
        .find(|row| row.id.as_str() == "blocked-later")
        .unwrap();
    assert_eq!(blocked_row.blocked_reason.as_deref(), Some("Need review"));
}

#[test]
fn todo_confined_file_store_persists_atomically_across_reopens_and_isolates_sessions() {
    let temp = tempfile::TempDir::new().unwrap();
    let session_alpha = SessionId::new(101);
    let session_beta = SessionId::new(202);

    let tool = TodoTool::with_confined_dir(temp.path()).unwrap();
    tool.execute_input(
        session_alpha,
        TodoInput::Add {
            id: Some(TodoItemId::new("alpha-task").unwrap()),
            title: "Alpha persistent task".to_owned(),
            parent_id: None,
            group: None,
            notes: None,
            status: None,
            blocked_reason: None,
        },
    )
    .unwrap();
    tool.execute_input(
        session_beta,
        TodoInput::Add {
            id: Some(TodoItemId::new("beta-task").unwrap()),
            title: "Beta isolated task".to_owned(),
            parent_id: None,
            group: None,
            notes: None,
            status: None,
            blocked_reason: None,
        },
    )
    .unwrap();

    // Failed mutation must NOT mutate persisted revision or file contents.
    let err = tool
        .execute_input(
            session_alpha,
            TodoInput::Add {
                id: Some(TodoItemId::new("alpha-task").unwrap()),
                title: "Duplicate".to_owned(),
                parent_id: None,
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
        )
        .expect_err("duplicate id must fail atomically");
    assert!(matches!(err, InteractError::DuplicateId { .. }));

    // Reopen fresh TodoTool over the same confined directory.
    let reopened = TodoTool::with_confined_dir(temp.path()).unwrap();
    let alpha_state = reopened.load_state(session_alpha).unwrap();
    let beta_state = reopened.load_state(session_beta).unwrap();
    assert_eq!(alpha_state.revision, 1);
    assert_eq!(alpha_state.items.len(), 1);
    assert_eq!(alpha_state.items[0].id.as_str(), "alpha-task");
    assert_eq!(beta_state.items.len(), 1);
    assert_eq!(beta_state.items[0].id.as_str(), "beta-task");
    assert!(
        temp.path()
            .join(session_todo_file_name(session_alpha))
            .is_file()
    );

    // Enforce MAX_TODO_ITEMS_PER_SESSION capacity cap fail-closed.
    let mem_tool = TodoTool::in_memory();
    let full_session = SessionId::new(303);
    for idx in 0..MAX_TODO_ITEMS_PER_SESSION {
        mem_tool
            .execute_input(
                full_session,
                TodoInput::Add {
                    id: None,
                    title: format!("Item {idx}"),
                    parent_id: None,
                    group: None,
                    notes: None,
                    status: None,
                    blocked_reason: None,
                },
            )
            .unwrap();
    }
    let cap_err = mem_tool
        .execute_input(
            full_session,
            TodoInput::Add {
                id: None,
                title: "Overflow".to_owned(),
                parent_id: None,
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
        )
        .expect_err("exceeding MAX_TODO_ITEMS_PER_SESSION must fail closed");
    assert!(matches!(
        cap_err,
        InteractError::LimitExceeded {
            field: "todo.items",
            max: MAX_TODO_ITEMS_PER_SESSION,
            ..
        }
    ));
}

#[tokio::test]
async fn todo_redacts_secrets_before_persistence_and_in_debug() {
    let temp = tempfile::TempDir::new().unwrap();
    let fake_secret = "custom-fake-todo-secret-0123456";
    let tool = TodoTool::with_confined_dir(temp.path())
        .unwrap()
        .with_redactor(TextRedactor::new().with_literal(fake_secret));
    assert!(!format!("{tool:?}").contains(fake_secret));

    let session = SessionId::new(404);
    let output = tool
        .execute(
            make_invocation(
                session,
                json!({
                    "op": "add",
                    "id": "rotate",
                    "title": format!("Rotate {fake_secret} and sk-test-fake-0123456789abcdef"),
                    "notes": "Authorization: Bearer fake_bearer_secret_987654"
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    let details: TodoToolDetails = serde_json::from_value(output.details_json).unwrap();
    let saved = &details.items[0];
    assert!(!saved.title.contains(fake_secret));
    assert!(!saved.title.contains("sk-test-fake-0123456789abcdef"));
    assert!(saved.title.contains(REDACTED_MARKER));
    let notes = saved.notes.as_deref().unwrap();
    assert!(!notes.contains("fake_bearer_secret_987654"));
    assert!(notes.contains(REDACTED_MARKER));

    let on_disk =
        std::fs::read_to_string(temp.path().join(session_todo_file_name(session))).unwrap();
    assert!(!on_disk.contains(fake_secret));
    assert!(!on_disk.contains("sk-test-fake-0123456789abcdef"));
    assert!(!on_disk.contains("fake_bearer_secret_987654"));

    // Invalid invocation arguments map to SdkError::InvalidArgument cleanly.
    let bad_args_err = tool
        .execute(
            make_invocation(session, json!({ "op": "clear", "unknown": 1 })),
            make_context(),
        )
        .await
        .expect_err("unknown fields must fail closed");
    assert!(matches!(bad_args_err, SdkError::InvalidArgument(_)));
}
