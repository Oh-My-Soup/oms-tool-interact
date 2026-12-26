//! Behavior-named integration tests for [`oms_tool_interact::TodoTool`], atomic persistence,
//! and TUI `TodoHud` snapshot projection.

use std::sync::Arc;

use oms_contracts::{
    BranchId, CapabilitySpec, ContentBlock, LogicalCallId, SessionId, ToolInvocation, TurnId,
};
use oms_sdk::{
    CancelSignal, DenyAllHostCapProxy, EarlierSettled, FixedClock, ProgressReporter, SdkError,
    Tool, ToolExecutionContext,
};
use oms_tool_interact::{
    AddTodoItem, FieldUpdate, InteractError, MAX_TODO_DEPTH, MAX_TODO_ITEMS_PER_SESSION,
    REDACTED_MARKER, TODO_TOOL_ID, TextRedactor, TodoInput, TodoItemId, TodoListState, TodoOp,
    TodoStatus, TodoTool, TodoToolDetails, project_todo_hud, session_todo_file_name,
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

#[tokio::test]
async fn todo_redacts_secret_ids_and_reredacts_persisted_state_on_read() {
    let temp = tempfile::TempDir::new().unwrap();
    let session = SessionId::new(515);
    let generic_secret_id = "sk-test-fake-0123456789abcdef";
    let rotated_secret = "rotated-session-secret-87654321";

    // 1. Add item whose ID itself is a generic secret token -> redacted on write & disk.
    let initial_tool = TodoTool::with_confined_dir(temp.path()).unwrap();
    let added = initial_tool
        .execute_input(
            session,
            TodoInput::Add {
                id: Some(TodoItemId::new(generic_secret_id).unwrap()),
                title: format!("Carry {rotated_secret} before rotation"),
                parent_id: None,
                group: Some(format!("grp-{rotated_secret}")),
                notes: Some(format!("note {rotated_secret}")),
                status: Some(TodoStatus::Blocked),
                blocked_reason: Some(format!("waiting on {rotated_secret}")),
            },
        )
        .unwrap();
    assert_eq!(added.items.len(), 1);
    assert!(!added.items[0].id.as_str().contains(generic_secret_id));
    assert_eq!(added.items[0].id.as_str(), "REDACTED");

    let on_disk =
        std::fs::read_to_string(temp.path().join(session_todo_file_name(session))).unwrap();
    assert!(!on_disk.contains(generic_secret_id));

    // Also store a pre-rotation item whose ID contains the rotated literal.
    initial_tool
        .execute_input(
            session,
            TodoInput::Add {
                id: Some(TodoItemId::new(rotated_secret).unwrap()),
                title: "Legacy task".to_owned(),
                parent_id: None,
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
        )
        .unwrap();

    // 2. Reopen with a redactor carrying the newly registered/rotated secret.
    let rotated_tool = TodoTool::with_confined_dir(temp.path())
        .unwrap()
        .with_redactor(TextRedactor::new().with_literal(rotated_secret));

    let loaded = rotated_tool.load_state(session).unwrap();
    for item in &loaded.items {
        assert!(!item.id.as_str().contains(rotated_secret));
        assert!(!item.title.contains(rotated_secret));
        assert!(!item.group.as_deref().unwrap_or("").contains(rotated_secret));
        assert!(!item.notes.as_deref().unwrap_or("").contains(rotated_secret));
        assert!(
            !item
                .blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains(rotated_secret)
        );
    }

    let hud = rotated_tool.hud_snapshot(session).unwrap();
    for row in &hud.visible_items {
        assert!(!row.id.as_str().contains(rotated_secret));
        assert!(!row.title.contains(rotated_secret));
        assert!(!row.group.as_deref().unwrap_or("").contains(rotated_secret));
        assert!(
            !row.blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains(rotated_secret)
        );
    }

    let listed = rotated_tool
        .execute_input(
            session,
            TodoInput::List {
                status: None,
                group: None,
                parent_id: None,
            },
        )
        .unwrap();
    let listed_json = serde_json::to_string(&listed).unwrap();
    assert!(!listed_json.contains(rotated_secret));
    assert!(!listed_json.contains(generic_secret_id));

    // NotFound errors for secret IDs must never echo the raw secret.
    let missing_err = rotated_tool
        .execute_input(
            session,
            TodoInput::Remove {
                id: TodoItemId::new("missing-sk-test-secret-0123456789").unwrap(),
                cascade: false,
            },
        )
        .expect_err("missing item must fail with NotFound");
    assert!(matches!(missing_err, InteractError::NotFound { .. }));
    assert!(!missing_err.to_string().contains("sk-test-secret"));
    assert!(missing_err.to_string().contains("missing-REDACTED"));

    // Updating/removing a secret-ID task using its raw ID matches the redacted stored ID.
    let removed = rotated_tool
        .execute_input(
            session,
            TodoInput::Remove {
                id: TodoItemId::new(generic_secret_id).unwrap(),
                cascade: false,
            },
        )
        .unwrap();
    assert_eq!(
        removed.affected_ids,
        vec![TodoItemId::new("REDACTED").unwrap()]
    );
}

#[tokio::test]
async fn todo_enforces_granted_capabilities_and_invocation_capabilities_validation() {
    let tool = TodoTool::in_memory();
    let session_a = SessionId::new(71);
    let session_b = SessionId::new(72);

    // Malformed arguments must be rejected by invocation_capabilities with InvalidArgument.
    for malformed in [
        json!({}),
        json!({ "op": "bogus" }),
        json!({ "op": "list", "unexpected": true }),
        json!({ "op": "add" }),
        json!("not-an-object"),
    ] {
        let err = tool
            .invocation_capabilities(&malformed)
            .expect_err("malformed arguments must fail invocation_capabilities");
        assert!(
            matches!(err, SdkError::InvalidArgument(_)),
            "expected InvalidArgument for {malformed}, got {err:?}"
        );
    }

    // Seed one task in session_a with matching SessionRead + SessionAppend grants.
    let mut write_inv = make_invocation(
        session_a,
        json!({ "op": "add", "id": "task-1", "title": "Authorized write" }),
    );
    write_inv.granted_capabilities = vec![
        CapabilitySpec::SessionRead {
            session_scope: Some(session_a),
        },
        CapabilitySpec::SessionAppend {
            session_scope: Some(session_a),
        },
    ];
    tool.execute(write_inv, make_context()).await.unwrap();

    // Read-only SessionRead grant permits List on session_a, denies every mutating op.
    let mut read_list = make_invocation(session_a, json!({ "op": "list" }));
    read_list.granted_capabilities = vec![CapabilitySpec::SessionRead {
        session_scope: Some(session_a),
    }];
    tool.execute(read_list, make_context()).await.unwrap();

    for mutating_args in [
        json!({ "op": "add", "title": "Should fail" }),
        json!({ "op": "update", "id": "task-1", "title": "Nope" }),
        json!({ "op": "complete", "id": "task-1" }),
        json!({ "op": "remove", "id": "task-1" }),
        json!({ "op": "clear" }),
    ] {
        let mut denied_inv = make_invocation(session_a, mutating_args.clone());
        denied_inv.granted_capabilities = vec![CapabilitySpec::SessionRead {
            session_scope: None,
        }];
        let err = tool
            .execute(denied_inv, make_context())
            .await
            .expect_err("mutating todo op must fail under read-only SessionRead grant");
        assert!(
            matches!(err, SdkError::CapabilityDenied(_)),
            "expected CapabilityDenied for {mutating_args}, got {err:?}"
        );
    }

    // Cross-session access under session_scope-restricted grants fails closed.
    let mut cross_read = make_invocation(session_b, json!({ "op": "list" }));
    cross_read.granted_capabilities = vec![CapabilitySpec::SessionRead {
        session_scope: Some(session_a),
    }];
    assert!(matches!(
        tool.execute(cross_read, make_context()).await,
        Err(SdkError::CapabilityDenied(_))
    ));

    let mut cross_write = make_invocation(
        session_b,
        json!({ "op": "add", "title": "Cross-session write" }),
    );
    cross_write.granted_capabilities = vec![
        CapabilitySpec::SessionRead {
            session_scope: Some(session_b),
        },
        CapabilitySpec::SessionAppend {
            session_scope: Some(session_a),
        },
    ];
    assert!(matches!(
        tool.execute(cross_write, make_context()).await,
        Err(SdkError::CapabilityDenied(_))
    ));
}

#[tokio::test]
async fn todo_atomically_rolls_back_next_seq_blocks_completed_parent_mutations_and_indents_deep_hidden_items()
 {
    // 1. Failed add_item must NOT increment next_seq.
    let mut state = TodoListState::empty(SessionId::new(81));
    let redactor = TextRedactor::new();
    assert_eq!(state.next_seq, 1);

    let blank_err = state
        .add_item(
            AddTodoItem {
                id: None,
                title: "   ".to_owned(),
                parent_id: None,
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
            100,
            &redactor,
        )
        .expect_err("blank title must fail");
    assert!(matches!(blank_err, InteractError::InvalidInput { .. }));
    assert_eq!(state.next_seq, 1);
    assert_eq!(state.revision, 0);

    let missing_parent_err = state
        .add_item(
            AddTodoItem {
                id: None,
                title: "Valid title".to_owned(),
                parent_id: Some(TodoItemId::new("missing").unwrap()),
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
            100,
            &redactor,
        )
        .expect_err("missing parent must fail");
    assert!(matches!(missing_parent_err, InteractError::NotFound { .. }));
    assert_eq!(state.next_seq, 1);

    let first = state
        .add_item(
            AddTodoItem {
                id: None,
                title: "First real task".to_owned(),
                parent_id: None,
                group: None,
                notes: None,
                status: None,
                blocked_reason: None,
            },
            100,
            &redactor,
        )
        .unwrap();
    assert_eq!(first.id.as_str(), "todo-1");
    assert_eq!(state.next_seq, 2);

    // 2. Completed parent forbids attaching or reopening open/blocked children.
    let tool = TodoTool::in_memory().with_hud_visible_limit(2);
    let session = SessionId::new(82);
    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("done-parent").unwrap()),
            title: "Completed epic".to_owned(),
            parent_id: None,
            group: None,
            notes: None,
            status: Some(TodoStatus::Completed),
            blocked_reason: None,
        },
    )
    .unwrap();

    for bad_status in [
        TodoStatus::Pending,
        TodoStatus::InProgress,
        TodoStatus::Blocked,
    ] {
        let attach_err = tool
            .execute_input(
                session,
                TodoInput::Add {
                    id: None,
                    title: "Open child".to_owned(),
                    parent_id: Some(TodoItemId::new("done-parent").unwrap()),
                    group: None,
                    notes: None,
                    status: Some(bad_status),
                    blocked_reason: (bad_status == TodoStatus::Blocked)
                        .then(|| "Blocked".to_owned()),
                },
            )
            .expect_err("attaching non-completed child under completed parent must fail");
        assert!(matches!(
            attach_err,
            InteractError::InvalidTransition { .. }
        ));
    }

    // Attaching a Completed child succeeds, but reopening it while parent is Completed fails.
    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("done-child").unwrap()),
            title: "Completed subtask".to_owned(),
            parent_id: Some(TodoItemId::new("done-parent").unwrap()),
            group: None,
            notes: None,
            status: Some(TodoStatus::Completed),
            blocked_reason: None,
        },
    )
    .unwrap();
    let reopen_child_err = tool
        .execute_input(
            session,
            TodoInput::Update {
                id: TodoItemId::new("done-child").unwrap(),
                title: None,
                status: Some(TodoStatus::InProgress),
                parent_id: FieldUpdate::Unchanged,
                group: FieldUpdate::Unchanged,
                notes: FieldUpdate::Unchanged,
                blocked_reason: FieldUpdate::Unchanged,
            },
        )
        .expect_err("reopening child under completed parent must fail");
    assert!(matches!(
        reopen_child_err,
        InteractError::InvalidTransition { .. }
    ));

    // Reparenting an open task under a Completed parent also fails.
    tool.execute_input(
        session,
        TodoInput::Add {
            id: Some(TodoItemId::new("open-root").unwrap()),
            title: "Open root".to_owned(),
            parent_id: None,
            group: None,
            notes: None,
            status: Some(TodoStatus::Pending),
            blocked_reason: None,
        },
    )
    .unwrap();
    let reparent_err = tool
        .execute_input(
            session,
            TodoInput::Update {
                id: TodoItemId::new("open-root").unwrap(),
                title: None,
                status: None,
                parent_id: FieldUpdate::Set(TodoItemId::new("done-parent").unwrap()),
                group: FieldUpdate::Unchanged,
                notes: FieldUpdate::Unchanged,
                blocked_reason: FieldUpdate::Unchanged,
            },
        )
        .expect_err("reparenting open item under completed parent must fail");
    assert!(matches!(
        reparent_err,
        InteractError::InvalidTransition { .. }
    ));

    // 3. format_todo_output_text preserves true indentation at depths 2..=4 even for hidden items.
    let mut parent_id = TodoItemId::new("open-root").unwrap();
    for depth in 1..=MAX_TODO_DEPTH {
        let next_id = TodoItemId::new(format!("deep-{depth}")).unwrap();
        tool.execute_input(
            session,
            TodoInput::Add {
                id: Some(next_id.clone()),
                title: format!("Nested depth {depth}"),
                parent_id: Some(parent_id),
                group: None,
                notes: None,
                status: Some(TodoStatus::Pending),
                blocked_reason: None,
            },
        )
        .unwrap();
        parent_id = next_id;
    }

    let output = tool
        .execute(
            make_invocation(session, json!({ "op": "list" })),
            make_context(),
        )
        .await
        .unwrap();
    let details: TodoToolDetails = serde_json::from_value(output.details_json).unwrap();
    assert!(details.hud.hidden_count > 0);
    let Some(ContentBlock::Text { text }) = output.content_blocks.first() else {
        panic!("expected text content block");
    };
    for depth in 2..=MAX_TODO_DEPTH {
        let expected_prefix = format!(
            "{}[ ] (deep-{depth}) Nested depth {depth}",
            "  ".repeat(depth)
        );
        assert!(
            text.lines().any(|line| line == expected_prefix),
            "expected exact depth-{depth} indentation `{expected_prefix}` in:\n{text}"
        );
    }
}

#[tokio::test]
async fn todo_redacts_multibyte_utf8_assignments_and_non_authorization_bearer_basic_credentials() {
    let temp = tempfile::TempDir::new().unwrap();
    let tool = TodoTool::with_confined_dir(temp.path()).unwrap();
    let session = SessionId::new(612);

    let output = tool
        .execute(
            make_invocation(
                session,
                json!({
                    "op": "add",
                    "id": "scrub-creds",
                    "title": "Verify token=secret — done and OPENAI_API_KEY=secret1234 — ok",
                    "group": "password=pässword1234",
                    "notes": "X-Auth-Token: Bearer fake_bearer_token_12345\ntoken=Basic ZmFrZTpzZWNyZXQ=",
                    "status": "blocked",
                    "blocked_reason": "Waiting on api_key=fake_key_12 — ok"
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    let Some(ContentBlock::Text { text }) = output.content_blocks.first() else {
        panic!("expected text content block");
    };
    let details_json = serde_json::to_string(&output.details_json).unwrap();
    let hud_json = serde_json::to_string(&tool.hud_snapshot(session).unwrap()).unwrap();
    let on_disk =
        std::fs::read_to_string(temp.path().join(session_todo_file_name(session))).unwrap();

    for forbidden in [
        "token=secret",
        "secret1234",
        "pässword1234",
        "fake_bearer_token_12345",
        "ZmFrZTpzZWNyZXQ=",
        "fake_key_12",
    ] {
        assert!(!text.contains(forbidden), "output text leaked {forbidden}");
        assert!(
            !details_json.contains(forbidden),
            "details JSON leaked {forbidden}"
        );
        assert!(!hud_json.contains(forbidden), "HUD JSON leaked {forbidden}");
        assert!(
            !on_disk.contains(forbidden),
            "persisted file leaked {forbidden}"
        );
    }
    assert!(text.contains(REDACTED_MARKER));
    assert!(on_disk.contains(REDACTED_MARKER));
}

#[tokio::test]
async fn todo_rejects_ansi_osc_and_bidi_only_blank_fields_and_sanitizes_tool_output_text() {
    let tool = TodoTool::in_memory();
    let session = SessionId::new(613);

    // ANSI/OSC/bidi-only blank fields must be rejected on add without mutating state.
    for blank_control in [
        "\x1b[31m   \x1b[0m",
        "\x1b]0;spoofed title\x07   ",
        "\u{202E}\u{2066}\t\n\u{2069}",
    ] {
        let title_err = tool
            .execute_input(
                session,
                TodoInput::Add {
                    id: None,
                    title: blank_control.to_owned(),
                    parent_id: None,
                    group: None,
                    notes: None,
                    status: None,
                    blocked_reason: None,
                },
            )
            .expect_err("control-only blank title must fail closed");
        assert!(matches!(
            title_err,
            InteractError::InvalidInput {
                field: "todo.title",
                ..
            }
        ));

        let group_err = tool
            .execute_input(
                session,
                TodoInput::Add {
                    id: None,
                    title: "Valid task".to_owned(),
                    parent_id: None,
                    group: Some(blank_control.to_owned()),
                    notes: None,
                    status: None,
                    blocked_reason: None,
                },
            )
            .expect_err("control-only blank group must fail closed");
        assert!(matches!(
            group_err,
            InteractError::InvalidInput {
                field: "todo.group",
                ..
            }
        ));

        let blocked_err = tool
            .execute_input(
                session,
                TodoInput::Add {
                    id: None,
                    title: "Valid blocked task".to_owned(),
                    parent_id: None,
                    group: None,
                    notes: None,
                    status: Some(TodoStatus::Blocked),
                    blocked_reason: Some(blank_control.to_owned()),
                },
            )
            .expect_err("control-only blank blocked_reason must fail closed");
        assert!(matches!(
            blocked_err,
            InteractError::InvalidInput {
                field: "todo.blocked_reason",
                ..
            }
        ));
    }

    let empty_state = tool.load_state(session).unwrap();
    assert_eq!(empty_state.revision, 0);
    assert_eq!(empty_state.next_seq, 1);
    assert_eq!(empty_state.items.len(), 0);

    // Add a valid task containing printable text plus ANSI/OSC/bidi sequences and newlines.
    let add_out = tool
        .execute(
            make_invocation(
                session,
                json!({
                    "op": "add",
                    "id": "sanitized-task",
                    "title": "Build \x1b[31mUI\x1b[0m\u{202E}\nlayer",
                    "group": "Phase\x1b]0;window\x07\tB",
                    "status": "blocked",
                    "blocked_reason": "Need\x1b[33m\u{2066}\nreview\x1b[0m"
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    let list_out = tool
        .execute(
            make_invocation(session, json!({ "op": "list" })),
            make_context(),
        )
        .await
        .unwrap();

    for output in [add_out, list_out] {
        let Some(ContentBlock::Text { text }) = output.content_blocks.first() else {
            panic!("expected text content block");
        };
        assert!(!text.contains('\x1b'), "output leaked ESC: {text:?}");
        assert!(!text.contains('\x07'), "output leaked BEL: {text:?}");
        assert!(!text.contains('\u{202E}'), "output leaked RLO: {text:?}");
        assert!(!text.contains('\u{2066}'), "output leaked LRI: {text:?}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "embedded newlines must not split item row: {text:?}"
        );
        assert_eq!(
            lines[1],
            "[!] (sanitized-task) Build UI layer [Phase B] (blocked: Need review)"
        );
    }

    // Updating an existing task with ANSI/bidi-only blank fields also fails closed.
    let update_title_err = tool
        .execute_input(
            session,
            TodoInput::Update {
                id: TodoItemId::new("sanitized-task").unwrap(),
                title: Some("\x1b[31m  \x1b[0m".to_owned()),
                status: None,
                parent_id: FieldUpdate::Unchanged,
                group: FieldUpdate::Unchanged,
                notes: FieldUpdate::Unchanged,
                blocked_reason: FieldUpdate::Unchanged,
            },
        )
        .expect_err("control-only blank title update must fail closed");
    assert!(matches!(
        update_title_err,
        InteractError::InvalidInput {
            field: "todo.title",
            ..
        }
    ));

    let update_group_err = tool
        .execute_input(
            session,
            TodoInput::Update {
                id: TodoItemId::new("sanitized-task").unwrap(),
                title: None,
                status: None,
                parent_id: FieldUpdate::Unchanged,
                group: FieldUpdate::Set("\u{202E}   ".to_owned()),
                notes: FieldUpdate::Unchanged,
                blocked_reason: FieldUpdate::Unchanged,
            },
        )
        .expect_err("control-only blank group update must fail closed");
    assert!(matches!(
        update_group_err,
        InteractError::InvalidInput {
            field: "todo.group",
            ..
        }
    ));

    let update_reason_err = tool
        .execute_input(
            session,
            TodoInput::Update {
                id: TodoItemId::new("sanitized-task").unwrap(),
                title: None,
                status: None,
                parent_id: FieldUpdate::Unchanged,
                group: FieldUpdate::Unchanged,
                notes: FieldUpdate::Unchanged,
                blocked_reason: FieldUpdate::Set("\x1b]0;hidden\x07\t".to_owned()),
            },
        )
        .expect_err("control-only blank blocked_reason update must fail closed");
    assert!(matches!(
        update_reason_err,
        InteractError::InvalidInput {
            field: "todo.blocked_reason",
            ..
        }
    ));

    // Direct TodoListState::validate rejects control-only blank persisted records.
    let mut forged = tool.load_state(session).unwrap();
    forged.items[0].title = "\x1b[31m   \x1b[0m".to_owned();
    assert!(matches!(
        forged.validate(),
        Err(InteractError::InvalidInput {
            field: "todo.title",
            ..
        })
    ));
}
