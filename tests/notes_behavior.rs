//! Behavior-named integration tests for [`oms_tool_interact::NotesTool`], bounds, pinning,
//! secret redaction, confined persistence, and [`oms_tool_interact::InteractPackRouter`].

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{
    BranchId, CapabilitySpec, ContentBlock, ContractError, LogicalCallId,
    MAX_SESSION_NOTE_BODY_BYTES, MAX_SESSION_NOTES, SessionId, SessionNote, SessionNoteId,
    ToolInvocation, TurnId,
};
use oms_sdk::{
    CancelSignal, DenyAllHostCapProxy, EarlierSettled, FixedClock, ProgressReporter, SdkError,
    Tool, ToolExecutionContext,
};
use oms_tool_interact::{
    AskTool, ConfinedFileNotesBackend, InMemoryNotesBackend, InteractError, InteractPackRouter,
    NOTES_TOOL_ID, NotesOp, NotesTool, NotesToolDetails, REDACTED_MARKER, SessionNotesBackend,
    TextRedactor, TodoTool, render_session_notes_markdown, session_notes_file_name,
};
use serde_json::json;

fn make_invocation(
    tool_id: &str,
    session_id: SessionId,
    arguments_json: serde_json::Value,
) -> ToolInvocation {
    ToolInvocation {
        logical_call_id: LogicalCallId::new(19),
        tool_id: tool_id.to_owned(),
        arguments_json,
        session_id,
        branch_id: BranchId::new(1),
        turn_id: TurnId::new(2),
        binding: None,
        granted_capabilities: Vec::new(),
    }
}

fn make_context() -> ToolExecutionContext {
    ToolExecutionContext {
        host_caps: Arc::new(DenyAllHostCapProxy::new("notes uses configured backend")),
        progress: ProgressReporter::noop(LogicalCallId::new(19)),
        cancel: CancelSignal::never(),
        earlier_settled: EarlierSettled::default(),
    }
}

#[tokio::test]
async fn notes_lifecycle_bridges_to_session_note_with_pinned_first_ordering() {
    let clock = Arc::new(FixedClock::new(1_735_000_000_000));
    let tool = NotesTool::in_memory().with_clock(clock.clone());
    let session = SessionId::new(14);

    // 1. Add unpinned note A at t=0, then unpinned note B at t+100, then pinned note C at t+200.
    tool.execute(
        make_invocation(
            NOTES_TOOL_ID,
            session,
            json!({
                "op": "add",
                "id": "note-alpha",
                "body": "Keep migration order deterministic."
            }),
        ),
        make_context(),
    )
    .await
    .unwrap();

    clock.advance_ms(100);
    tool.execute(
        make_invocation(
            NOTES_TOOL_ID,
            session,
            json!({
                "op": "add",
                "id": "note-beta",
                "body": "Temporary debug finding."
            }),
        ),
        make_context(),
    )
    .await
    .unwrap();

    clock.advance_ms(100);
    let add_pinned = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": "note-gamma",
                    "body": "Never drop audit table.",
                    "pinned": true
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    let details: NotesToolDetails = serde_json::from_value(add_pinned.details_json).unwrap();
    assert_eq!(details.op, NotesOp::Add);
    assert_eq!(details.note_count, 3);
    assert_eq!(details.pinned_count, 1);
    assert_eq!(details.max_notes, MAX_SESSION_NOTES);

    // Verify exact pinned-first ordering (`pinned DESC, created_at_unix_ms ASC, id ASC`) and direct
    // compatibility with `oms_contracts::SessionNote`.
    let ids: Vec<&str> = details
        .notes
        .iter()
        .map(|note: &SessionNote| note.id.as_str())
        .collect();
    assert_eq!(ids, vec!["note-gamma", "note-alpha", "note-beta"]);
    assert!(details.notes[0].pinned);
    assert!(!details.notes[1].pinned);

    // 2. Pin note-alpha via op=pin (default pinned = true), then list pinned_only = true.
    tool.execute(
        make_invocation(
            NOTES_TOOL_ID,
            session,
            json!({ "op": "pin", "id": "note-alpha" }),
        ),
        make_context(),
    )
    .await
    .unwrap();

    let pinned_only = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({ "op": "list", "pinned_only": true }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let pinned_details: NotesToolDetails =
        serde_json::from_value(pinned_only.details_json).unwrap();
    let pinned_ids: Vec<&str> = pinned_details
        .notes
        .iter()
        .map(|note| note.id.as_str())
        .collect();
    // Both note-alpha (t=0) and note-gamma (t=200) are pinned, so older note-alpha comes first.
    assert_eq!(pinned_ids, vec!["note-alpha", "note-gamma"]);

    // 3. Clear with preserve_pinned = true drops only unpinned note-beta.
    let partial_clear = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({ "op": "clear", "preserve_pinned": true }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let partial_details: NotesToolDetails =
        serde_json::from_value(partial_clear.details_json).unwrap();
    assert_eq!(partial_details.cleared_count, Some(1));
    assert_eq!(partial_details.note_count, 2);

    // 4. Unpin note-alpha, remove note-gamma, verify compaction markdown, then clear all.
    tool.execute(
        make_invocation(
            NOTES_TOOL_ID,
            session,
            json!({ "op": "pin", "id": "note-alpha", "pinned": false }),
        ),
        make_context(),
    )
    .await
    .unwrap();
    tool.execute(
        make_invocation(
            NOTES_TOOL_ID,
            session,
            json!({ "op": "remove", "id": "note-gamma" }),
        ),
        make_context(),
    )
    .await
    .unwrap();

    let markdown = tool
        .render_compaction_markdown(session)
        .await
        .unwrap()
        .expect("remaining note must render markdown");
    assert!(markdown.contains("# Session Notes"));
    assert!(markdown.contains("- (note-alpha): Keep migration order deterministic."));

    let full_clear = tool
        .execute(
            make_invocation(NOTES_TOOL_ID, session, json!({ "op": "clear" })),
            make_context(),
        )
        .await
        .unwrap();
    let full_details: NotesToolDetails = serde_json::from_value(full_clear.details_json).unwrap();
    assert_eq!(full_details.cleared_count, Some(1));
    assert_eq!(full_details.notes, Vec::<SessionNote>::new());
    assert_eq!(
        tool.render_compaction_markdown(session).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn notes_enforces_max_session_notes_and_body_byte_bounds_fail_closed() {
    let tool = NotesTool::in_memory();
    let session = SessionId::new(27);

    // Fill exactly MAX_SESSION_NOTES (64).
    for idx in 0..MAX_SESSION_NOTES {
        tool.execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": format!("note-{idx:02}"),
                    "body": format!("Body {idx}")
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    }

    // Updating an existing note at capacity MUST succeed.
    tool.execute(
        make_invocation(
            NOTES_TOOL_ID,
            session,
            json!({
                "op": "add",
                "id": "note-00",
                "body": "Updated body at capacity",
                "pinned": true
            }),
        ),
        make_context(),
    )
    .await
    .unwrap();

    // Inserting a 65th distinct note MUST fail closed with SchemaLimitExceeded.
    let overflow_err = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": "note-overflow",
                    "body": "Should fail"
                }),
            ),
            make_context(),
        )
        .await
        .expect_err("exceeding MAX_SESSION_NOTES must fail closed");
    assert!(matches!(
        overflow_err,
        SdkError::Contract(ContractError::SchemaLimitExceeded {
            field: "session_notes",
            max: MAX_SESSION_NOTES,
            ..
        })
    ));

    // Oversized body (> MAX_SESSION_NOTE_BODY_BYTES) fails closed with SchemaLimitExceeded.
    let oversized_body = "x".repeat(MAX_SESSION_NOTE_BODY_BYTES + 1);
    let body_err = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": "note-00",
                    "body": oversized_body
                }),
            ),
            make_context(),
        )
        .await
        .expect_err("oversized body must fail closed");
    assert!(matches!(
        body_err,
        SdkError::Contract(ContractError::SchemaLimitExceeded {
            field: "session_note.body",
            max: MAX_SESSION_NOTE_BODY_BYTES,
            ..
        })
    ));

    // Blank body, NUL byte body, invalid ID, and missing remove/pin targets fail closed.
    for bad_args in [
        json!({ "op": "add", "id": "note-00", "body": "   \t\n  " }),
        json!({ "op": "add", "id": "note-00", "body": "bad\u{0000}body" }),
        json!({ "op": "add", "id": " leading", "body": "ok" }),
        json!({ "op": "add", "id": "ok", "body": "ok", "extra": 1 }),
    ] {
        let err = tool
            .execute(
                make_invocation(NOTES_TOOL_ID, session, bad_args),
                make_context(),
            )
            .await
            .expect_err("invalid note input must fail closed");
        assert!(matches!(
            err,
            SdkError::InvalidArgument(_) | SdkError::Contract(_)
        ));
    }

    let missing_pin = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({ "op": "pin", "id": "absent" }),
            ),
            make_context(),
        )
        .await
        .expect_err("pinning unknown note must fail closed");
    assert!(matches!(missing_pin, SdkError::NotFound(_)));

    let missing_remove = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({ "op": "remove", "id": "absent" }),
            ),
            make_context(),
        )
        .await
        .expect_err("removing unknown note must fail closed");
    assert!(matches!(missing_remove, SdkError::NotFound(_)));
}

#[tokio::test]
async fn notes_confined_file_backend_persists_across_compaction_and_isolates_sessions() {
    let temp = tempfile::TempDir::new().unwrap();
    let session_one = SessionId::new(10);
    let session_two = SessionId::new(20);

    let notes_tool = Arc::new(NotesTool::with_confined_dir(temp.path()).unwrap());
    let router = InteractPackRouter::new(
        Arc::new(AskTool::headless()),
        Arc::new(TodoTool::in_memory()),
        Arc::clone(&notes_tool),
    );
    assert_eq!(router.descriptors().len(), 3);

    router
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session_one,
                json!({
                    "op": "add",
                    "id": "architecture",
                    "body": "Always enforce R16 isolation.",
                    "pinned": true
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    router
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session_two,
                json!({
                    "op": "add",
                    "id": "other-session",
                    "body": "Session two isolated note."
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    // Unknown tool fails closed with NotFound.
    let unknown_err = router
        .execute(
            make_invocation("unknown_tool", session_one, json!({})),
            make_context(),
        )
        .await
        .expect_err("unknown tool_id must fail closed");
    assert!(matches!(unknown_err, SdkError::NotFound(_)));

    // Reopen fresh NotesTool on the same confined directory to verify persistence.
    let reopened = NotesTool::with_confined_dir(temp.path()).unwrap();
    let s1_notes = reopened.list_notes(session_one).await.unwrap();
    let s2_notes = reopened.list_notes(session_two).await.unwrap();
    assert_eq!(s1_notes.len(), 1);
    assert_eq!(s1_notes[0].id, SessionNoteId::new("architecture").unwrap());
    assert!(s1_notes[0].pinned);
    assert_eq!(s2_notes.len(), 1);
    assert_eq!(s2_notes[0].id, SessionNoteId::new("other-session").unwrap());
    assert!(
        temp.path()
            .join(session_notes_file_name(session_one))
            .is_file()
    );
}

#[tokio::test]
async fn notes_redacts_secrets_on_write_read_and_markdown_rendering() {
    let temp = tempfile::TempDir::new().unwrap();
    let fake_literal = "custom-fake-note-secret-1234567";
    let tool = NotesTool::with_confined_dir(temp.path())
        .unwrap()
        .with_redactor(TextRedactor::new().with_literal(fake_literal));
    assert!(!format!("{tool:?}").contains(fake_literal));

    let session = SessionId::new(88);
    let output = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": "deploy-env",
                    "body": format!("API key sk-test-fake-0123456789abcdef and {fake_literal}"),
                    "pinned": true
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    let details: NotesToolDetails = serde_json::from_value(output.details_json).unwrap();
    let saved = &details.notes[0];
    assert!(!saved.body.contains(fake_literal));
    assert!(!saved.body.contains("sk-test-fake-0123456789abcdef"));
    assert!(saved.body.contains(REDACTED_MARKER));

    let markdown = render_session_notes_markdown(&details.notes).unwrap();
    assert!(markdown.contains("[pinned]"));
    assert!(!markdown.contains(fake_literal));

    let raw_file =
        std::fs::read_to_string(temp.path().join(session_notes_file_name(session))).unwrap();
    assert!(!raw_file.contains(fake_literal));
    assert!(!raw_file.contains("sk-test-fake-0123456789abcdef"));
}

#[test]
fn read_only_list_ops_require_only_session_read_without_exclusive_lock() {
    let notes_tool = NotesTool::in_memory();
    let todo_tool = TodoTool::in_memory();

    let list_notes_caps = notes_tool
        .invocation_capabilities(&json!({ "op": "list" }))
        .unwrap();
    assert_eq!(
        list_notes_caps,
        vec![CapabilitySpec::SessionRead {
            session_scope: None
        }]
    );
    assert_eq!(
        notes_tool.invocation_footprint(&json!({ "op": "list" })),
        None
    );
    assert!(
        notes_tool
            .invocation_footprint(&json!({ "op": "add" }))
            .is_some()
    );

    let list_todo_caps = todo_tool
        .invocation_capabilities(&json!({ "op": "list" }))
        .unwrap();
    assert_eq!(
        list_todo_caps,
        vec![CapabilitySpec::SessionRead {
            session_scope: None
        }]
    );
    assert_eq!(
        todo_tool.invocation_footprint(&json!({ "op": "list" })),
        None
    );
    assert!(
        todo_tool
            .invocation_footprint(&json!({ "op": "add" }))
            .is_some()
    );
}

#[tokio::test]
async fn notes_pin_remove_and_not_found_match_redacted_ids_without_leaking_secrets() {
    let secret_id = "sk-test-noteid-0123456789abcdef";
    let literal_secret_id = "custom-note-secret-id-987654321";
    let tool =
        NotesTool::in_memory().with_redactor(TextRedactor::new().with_literal(literal_secret_id));
    let session = SessionId::new(91);

    // 1. Add note whose ID embeds a secret -> stored under redacted ID.
    let added = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": format!("env-{secret_id}"),
                    "body": "Keep deployment settings"
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let add_details: NotesToolDetails = serde_json::from_value(added.details_json).unwrap();
    let stored_id = add_details.affected_id.unwrap();
    assert_eq!(stored_id.as_str(), "env-[REDACTED]");

    // 2. Pin using the raw ID must match the stored redacted ID and never leak raw ID.
    let pinned = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "pin",
                    "id": format!("env-{secret_id}"),
                    "pinned": true
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let pin_details: NotesToolDetails = serde_json::from_value(pinned.details_json).unwrap();
    assert_eq!(pin_details.affected_id.unwrap().as_str(), "env-[REDACTED]");
    assert_eq!(pin_details.pinned_count, 1);

    // 3. Remove using the raw ID must match the stored redacted ID and return redacted affected_id.
    let removed = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "remove",
                    "id": format!("env-{secret_id}")
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();
    let remove_details: NotesToolDetails = serde_json::from_value(removed.details_json).unwrap();
    assert_eq!(
        remove_details.affected_id.unwrap().as_str(),
        "env-[REDACTED]"
    );
    assert_eq!(remove_details.note_count, 0);

    // 4. NotFound for List, Pin, and Remove must NEVER leak raw secret IDs.
    for args in [
        json!({ "op": "list", "id": literal_secret_id }),
        json!({ "op": "pin", "id": literal_secret_id }),
        json!({ "op": "remove", "id": literal_secret_id }),
    ] {
        let err = tool
            .execute(
                make_invocation(NOTES_TOOL_ID, session, args.clone()),
                make_context(),
            )
            .await
            .expect_err("missing note must fail with NotFound");
        assert!(matches!(err, SdkError::NotFound(_)));
        let rendered = err.to_string();
        assert!(
            !rendered.contains(literal_secret_id),
            "NotFound leaked raw secret id for {args}: {rendered}"
        );
        assert!(rendered.contains(REDACTED_MARKER));
    }
}

#[tokio::test]
async fn notes_enforces_granted_capabilities_and_invocation_capabilities_validation() {
    let tool = NotesTool::in_memory();
    let session_a = SessionId::new(111);
    let session_b = SessionId::new(112);

    // Malformed arguments must be rejected by invocation_capabilities with InvalidArgument.
    for malformed in [
        json!({}),
        json!({ "op": "bogus" }),
        json!({ "op": "list", "extra": 1 }),
        json!({ "op": "add", "id": "n1" }),
        json!("bad"),
    ] {
        let err = tool
            .invocation_capabilities(&malformed)
            .expect_err("malformed arguments must fail invocation_capabilities");
        assert!(
            matches!(err, SdkError::InvalidArgument(_)),
            "expected InvalidArgument for {malformed}, got {err:?}"
        );
    }

    // Matching session-scoped Read + Append allows Add.
    let mut add_inv = make_invocation(
        NOTES_TOOL_ID,
        session_a,
        json!({ "op": "add", "id": "note-1", "body": "Authorized note" }),
    );
    add_inv.granted_capabilities = vec![
        CapabilitySpec::SessionRead {
            session_scope: Some(session_a),
        },
        CapabilitySpec::SessionAppend {
            session_scope: Some(session_a),
        },
    ];
    tool.execute(add_inv, make_context()).await.unwrap();

    // Read-only SessionRead allows List on session_a, denies every mutating op.
    let mut read_inv = make_invocation(NOTES_TOOL_ID, session_a, json!({ "op": "list" }));
    read_inv.granted_capabilities = vec![CapabilitySpec::SessionRead {
        session_scope: Some(session_a),
    }];
    tool.execute(read_inv, make_context()).await.unwrap();

    for mutating_args in [
        json!({ "op": "add", "id": "note-2", "body": "Denied" }),
        json!({ "op": "pin", "id": "note-1", "pinned": true }),
        json!({ "op": "remove", "id": "note-1" }),
        json!({ "op": "clear" }),
    ] {
        let mut denied = make_invocation(NOTES_TOOL_ID, session_a, mutating_args.clone());
        denied.granted_capabilities = vec![CapabilitySpec::SessionRead {
            session_scope: None,
        }];
        let err = tool
            .execute(denied, make_context())
            .await
            .expect_err("mutating notes op must fail under read-only SessionRead grant");
        assert!(
            matches!(err, SdkError::CapabilityDenied(_)),
            "expected CapabilityDenied for {mutating_args}, got {err:?}"
        );
    }

    // Cross-session access under session_scope-restricted grants fails closed.
    let mut cross_read = make_invocation(NOTES_TOOL_ID, session_b, json!({ "op": "list" }));
    cross_read.granted_capabilities = vec![CapabilitySpec::SessionRead {
        session_scope: Some(session_a),
    }];
    assert!(matches!(
        tool.execute(cross_read, make_context()).await,
        Err(SdkError::CapabilityDenied(_))
    ));

    let mut cross_write = make_invocation(
        NOTES_TOOL_ID,
        session_b,
        json!({ "op": "add", "id": "x", "body": "cross session" }),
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
async fn notes_redacts_multibyte_utf8_assignments_and_non_authorization_bearer_basic_credentials() {
    let temp = tempfile::TempDir::new().unwrap();
    let tool = NotesTool::with_confined_dir(temp.path()).unwrap();
    let session = SessionId::new(119);

    let output = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": "auth-debug",
                    "body": "token=secret — done\npassword=pässword1234\nX-Auth-Token: Bearer fake_bearer_token_12345\ntoken=Basic ZmFrZTpzZWNyZXQ=",
                    "pinned": true
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    let details_json = serde_json::to_string(&output.details_json).unwrap();
    let markdown = tool
        .render_compaction_markdown(session)
        .await
        .unwrap()
        .expect("note markdown must exist");
    let raw_file =
        std::fs::read_to_string(temp.path().join(session_notes_file_name(session))).unwrap();

    for forbidden in [
        "token=secret",
        "pässword1234",
        "fake_bearer_token_12345",
        "ZmFrZTpzZWNyZXQ=",
    ] {
        assert!(
            !details_json.contains(forbidden),
            "details JSON leaked {forbidden}"
        );
        assert!(!markdown.contains(forbidden), "markdown leaked {forbidden}");
        assert!(
            !raw_file.contains(forbidden),
            "persisted notes file leaked {forbidden}"
        );
    }
    assert!(markdown.contains("token=[REDACTED] — done"));
    assert!(markdown.contains("password=[REDACTED]"));
    assert!(markdown.contains("X-Auth-Token: [REDACTED]"));
    assert!(markdown.contains("token=[REDACTED]"));
}

#[tokio::test]
async fn notes_rejects_control_only_bodies_and_bidi_or_c1_note_ids_fail_closed() {
    let tool = NotesTool::in_memory();
    let session = SessionId::new(125);

    // ANSI, OSC, APC, C1, and bidi-only blank bodies must be rejected fail-closed.
    for blank_control_body in [
        "\x1b[31m   \x1b[0m",
        "\x1b]0;spoofed title\x07   ",
        "\x1b_apc;payload\x1b\\",
        "\u{009B}31m   \u{009B}0m",
        "\u{202E}\u{2066}\t\n\u{2069}",
    ] {
        let err = tool
            .execute(
                make_invocation(
                    NOTES_TOOL_ID,
                    session,
                    json!({
                        "op": "add",
                        "id": "valid-id",
                        "body": blank_control_body
                    }),
                ),
                make_context(),
            )
            .await
            .expect_err("control-only blank note body must fail closed");
        assert!(
            matches!(err, SdkError::InvalidArgument(_)),
            "expected InvalidArgument for control-only body {blank_control_body:?}, got {err:?}"
        );
    }

    // Bidi overrides/isolates and C1 controls in SessionNoteId must fail closed across ops.
    for bad_id in [
        "note-\u{202E}spoof",
        "note-\u{2066}rtl\u{2069}",
        "note-\u{009B}31m",
        "note-\u{009D}0;title\u{009C}",
        "note-\u{0085}nel",
        "\u{202E}",
    ] {
        for args in [
            json!({ "op": "add", "id": bad_id, "body": "Valid body" }),
            json!({ "op": "list", "id": bad_id }),
            json!({ "op": "pin", "id": bad_id }),
            json!({ "op": "remove", "id": bad_id }),
        ] {
            let err = tool
                .execute(
                    make_invocation(NOTES_TOOL_ID, session, args),
                    make_context(),
                )
                .await
                .expect_err("bidi/C1 note id must fail closed");
            assert!(
                matches!(err, SdkError::InvalidArgument(_)),
                "expected InvalidArgument for id {bad_id:?}, got {err:?}"
            );
            let rendered = err.to_string();
            assert!(!rendered.contains('\u{202E}'));
            assert!(!rendered.contains('\u{009B}'));
        }
    }

    assert_eq!(
        tool.list_notes(session).await.unwrap(),
        Vec::<SessionNote>::new()
    );

    // Direct store upsert and confined file load also fail closed on forged notes.
    let mem_backend = InMemoryNotesBackend::new();
    let control_body_note = SessionNote::new(
        SessionNoteId::new("direct-id").unwrap(),
        "\x1b[31m   \x1b[0m",
        10,
        false,
    )
    .unwrap();
    assert!(matches!(
        mem_backend.upsert_note(session, control_body_note).await,
        Err(InteractError::InvalidInput {
            field: "session_note.body",
            ..
        })
    ));

    let bidi_id_note = SessionNote::new(
        SessionNoteId::new("bad-\u{202E}id").unwrap(),
        "Valid body",
        10,
        false,
    )
    .unwrap();
    assert!(matches!(
        mem_backend.upsert_note(session, bidi_id_note).await,
        Err(InteractError::InvalidInput {
            field: "session_note.id",
            ..
        })
    ));

    let temp = tempfile::TempDir::new().unwrap();
    let file_path = temp.path().join(session_notes_file_name(session));
    std::fs::write(
        &file_path,
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "session_id": session.as_u64(),
            "notes": [{
                "id": "tampered-\u{009B}31m",
                "body": "Valid body",
                "created_at_unix_ms": 1,
                "pinned": false
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let file_backend = ConfinedFileNotesBackend::open(temp.path()).unwrap();
    assert!(matches!(
        file_backend.list_notes(session).await,
        Err(InteractError::InvalidInput {
            field: "session_note.id",
            ..
        })
    ));
}

struct LegacyUnsanitizedBackend {
    notes: Vec<SessionNote>,
}

#[async_trait]
impl SessionNotesBackend for LegacyUnsanitizedBackend {
    async fn upsert_note(
        &self,
        _session_id: SessionId,
        note: SessionNote,
    ) -> Result<SessionNote, InteractError> {
        Ok(note)
    }

    async fn list_notes(&self, _session_id: SessionId) -> Result<Vec<SessionNote>, InteractError> {
        Ok(self.notes.clone())
    }

    async fn set_pinned(
        &self,
        _session_id: SessionId,
        note_id: &SessionNoteId,
        _pinned: bool,
    ) -> Result<SessionNote, InteractError> {
        Err(InteractError::NotFound {
            entity: "session_note",
            id: note_id.to_string(),
        })
    }

    async fn remove_note(
        &self,
        _session_id: SessionId,
        _note_id: &SessionNoteId,
    ) -> Result<bool, InteractError> {
        Ok(false)
    }

    async fn clear_notes(
        &self,
        _session_id: SessionId,
        _preserve_pinned: bool,
    ) -> Result<usize, InteractError> {
        Ok(0)
    }
}

#[tokio::test]
async fn notes_sanitizes_terminal_controls_in_tool_output_and_compaction_markdown() {
    let tool = NotesTool::in_memory();
    let session = SessionId::new(126);

    let add_out = tool
        .execute(
            make_invocation(
                NOTES_TOOL_ID,
                session,
                json!({
                    "op": "add",
                    "id": "release-note",
                    "body": "Keep \x1b[31mbold\x1b[0m\x1b]0;spoof\x07\u{202E} safe\nLine \u{009B}32mtwo\u{2066}",
                    "pinned": true
                }),
            ),
            make_context(),
        )
        .await
        .unwrap();

    let list_out = tool
        .execute(
            make_invocation(NOTES_TOOL_ID, session, json!({ "op": "list" })),
            make_context(),
        )
        .await
        .unwrap();

    let compaction_md = tool
        .render_compaction_markdown(session)
        .await
        .unwrap()
        .expect("compaction markdown must be present");

    for rendered in [
        match add_out.content_blocks.first() {
            Some(ContentBlock::Text { text }) => text.as_str(),
            other => panic!("expected text block, got {other:?}"),
        },
        match list_out.content_blocks.first() {
            Some(ContentBlock::Text { text }) => text.as_str(),
            other => panic!("expected text block, got {other:?}"),
        },
        compaction_md.as_str(),
    ] {
        assert!(!rendered.contains('\x1b'), "leaked ESC: {rendered:?}");
        assert!(!rendered.contains('\x07'), "leaked BEL: {rendered:?}");
        assert!(
            !rendered.contains('\u{009B}'),
            "leaked C1 CSI: {rendered:?}"
        );
        assert!(!rendered.contains('\u{202E}'), "leaked RLO: {rendered:?}");
        assert!(!rendered.contains('\u{2066}'), "leaked LRI: {rendered:?}");
        assert!(
            rendered.contains("- (release-note) [pinned]: Keep bold safe\nLine two"),
            "unexpected sanitized rendering: {rendered:?}"
        );
    }

    // Direct render_session_notes_markdown and legacy backend reads must sanitize bidi/C1 IDs too.
    let legacy_note = SessionNote::new(
        SessionNoteId::new("legacy-\u{202E}id\u{009B}31m").unwrap(),
        "Body \x1b]52;c;eA==\x07\u{202E}text",
        42,
        false,
    )
    .unwrap();
    let direct_md = render_session_notes_markdown(std::slice::from_ref(&legacy_note)).unwrap();
    assert_eq!(direct_md, "# Session Notes\n- (legacy-id): Body text\n");

    let legacy_control_only_body = SessionNote::new(
        SessionNoteId::new("\u{202E}").unwrap(),
        "\x1b[31m   \x1b[0m",
        43,
        false,
    )
    .unwrap();
    let legacy_tool = NotesTool::new(Arc::new(LegacyUnsanitizedBackend {
        notes: vec![legacy_note, legacy_control_only_body],
    }));
    let legacy_notes = legacy_tool.list_notes(session).await.unwrap();
    assert_eq!(legacy_notes[0].id.as_str(), "legacy-id");
    assert_eq!(legacy_notes[1].id.as_str(), REDACTED_MARKER);
    assert_eq!(legacy_notes[1].body, REDACTED_MARKER);
    let legacy_md = legacy_tool
        .render_compaction_markdown(session)
        .await
        .unwrap()
        .unwrap();
    assert!(!legacy_md.contains('\x1b'));
    assert!(!legacy_md.contains('\u{202E}'));
    assert!(!legacy_md.contains('\u{009B}'));
}
