//! Behavior-named integration tests for [`oms_tool_interact::AskTool`].

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{
    BranchId, HostUiRequest, HostUiResponse, LogicalCallId, SessionId, ToolInvocation, TurnId,
};
use oms_sdk::{
    CancelSignal, DenyAllHostCapProxy, EarlierSettled, ProgressReporter, SdkError, Tool,
    ToolExecutionContext,
};
use oms_tool_interact::{
    ASK_TOOL_ID, AskAnswer, AskChoice, AskConfig, AskField, AskFieldId, AskInput, AskKind,
    AskResult, AskTool, ChannelHostUiBridge, ConfirmFieldSpec, HostUiChannel, InteractError,
    MAX_ASK_ANSWER_BYTES, MAX_ASK_CHOICES, MAX_ASK_FIELDS, MultiSelectFieldSpec, SelectFieldSpec,
    TextFieldSpec,
};
use serde_json::json;

fn make_invocation(arguments_json: serde_json::Value) -> ToolInvocation {
    ToolInvocation {
        logical_call_id: LogicalCallId::new(42),
        tool_id: ASK_TOOL_ID.to_owned(),
        arguments_json,
        session_id: SessionId::new(7),
        branch_id: BranchId::new(1),
        turn_id: TurnId::new(3),
        binding: None,
        granted_capabilities: Vec::new(),
    }
}

fn make_context(cancel: CancelSignal) -> ToolExecutionContext {
    ToolExecutionContext {
        host_caps: Arc::new(DenyAllHostCapProxy::new("no fs needed for ask")),
        progress: ProgressReporter::noop(LogicalCallId::new(42)),
        cancel,
        earlier_settled: EarlierSettled::default(),
    }
}

struct MismatchedIdChannel;

#[async_trait]
impl HostUiChannel for MismatchedIdChannel {
    fn is_interactive(&self) -> bool {
        true
    }

    async fn request(&self, _request: HostUiRequest) -> Result<HostUiResponse, SdkError> {
        Ok(HostUiResponse::InputProvided {
            request_id: "spoofed-request-id".to_owned(),
            value: "spoofed".to_owned(),
        })
    }
}

struct WrongVariantChannel;

#[async_trait]
impl HostUiChannel for WrongVariantChannel {
    fn is_interactive(&self) -> bool {
        true
    }

    async fn request(&self, request: HostUiRequest) -> Result<HostUiResponse, SdkError> {
        let request_id = oms_tool_interact::request_id_of(&request).to_owned();
        Ok(HostUiResponse::Acknowledged { request_id })
    }
}

struct OutOfBoundsIndexChannel;

#[async_trait]
impl HostUiChannel for OutOfBoundsIndexChannel {
    fn is_interactive(&self) -> bool {
        true
    }

    async fn request(&self, request: HostUiRequest) -> Result<HostUiResponse, SdkError> {
        let request_id = oms_tool_interact::request_id_of(&request).to_owned();
        Ok(HostUiResponse::OptionSelected {
            request_id,
            index: 99,
        })
    }
}

#[tokio::test]
async fn headless_ask_fails_closed_without_prompting() {
    let tool = AskTool::headless();
    assert!(!tool.is_interactive());
    assert_eq!(tool.descriptor().required_capabilities.len(), 0);

    let args = json!({
        "kind": "confirm",
        "prompt": "Deploy release?"
    });
    let err = tool
        .execute(
            make_invocation(args.clone()),
            make_context(CancelSignal::never()),
        )
        .await
        .expect_err("headless ask must fail closed");
    assert!(
        matches!(err, SdkError::CapabilityDenied(_)),
        "expected CapabilityDenied for headless ask, got {err:?}"
    );

    // Closed bridge also reports non-interactive and fails closed.
    let (bridge, mut handle) = ChannelHostUiBridge::pair(4);
    handle.close();
    let closed_tool = AskTool::new(Arc::new(bridge));
    assert!(!closed_tool.is_interactive());
    let closed_err = closed_tool
        .execute(make_invocation(args), make_context(CancelSignal::never()))
        .await
        .expect_err("closed host UI bridge must fail closed");
    assert!(
        matches!(closed_err, SdkError::CapabilityDenied(_)),
        "expected CapabilityDenied for closed bridge, got {closed_err:?}"
    );
}

#[tokio::test]
async fn ask_dispatches_multi_field_form_across_host_ui_requests() {
    let (bridge, mut handle) = ChannelHostUiBridge::pair(8);
    let tool = AskTool::new(Arc::new(bridge));

    let form_args = json!({
        "kind": "form",
        "title": "Release \x1b[31mChecklist\x1b[0m",
        "description": "Confirm target parameters\u{202E} safely.",
        "fields": [
            {
                "kind": "text",
                "id": "version",
                "prompt": "Target semver tag?",
                "placeholder": "v1.2.3",
                "min_length": 3,
                "max_length": 32
            },
            {
                "kind": "select",
                "id": "channel",
                "prompt": "Release channel?",
                "allow_other": true,
                "default_value": "stable",
                "choices": [
                    { "value": "stable", "label": "Stable", "description": "Production users" },
                    { "value": "beta", "label": "Beta", "description": "Opt-in testers" }
                ]
            },
            {
                "kind": "multi_select",
                "id": "checks",
                "prompt": "Checks to run?",
                "min_selections": 1,
                "max_selections": 3,
                "choices": [
                    { "value": "fmt", "label": "Format" },
                    { "value": "clippy", "label": "Clippy" },
                    { "value": "test", "label": "Tests" }
                ]
            },
            {
                "kind": "confirm",
                "id": "publish",
                "prompt": "Publish artifacts now?",
                "confirm_label": "Ship it",
                "cancel_label": "Hold",
                "default_value": false
            }
        ]
    });

    let frontend_task = tokio::spawn(async move {
        // 1. Text field
        let step_one = handle.next_request().await.expect("text prompt");
        let req_id_one = match step_one.request() {
            HostUiRequest::PromptInput {
                request_id,
                prompt,
                placeholder,
            } => {
                assert_eq!(request_id, "ask:s7:c42:1");
                assert!(prompt.contains("[1/4] Release Checklist"));
                assert!(!prompt.contains('\x1b'));
                assert!(!prompt.contains('\u{202E}'));
                assert_eq!(placeholder.as_deref(), Some("v1.2.3"));
                request_id.clone()
            }
            other => panic!("expected PromptInput, got {other:?}"),
        };
        step_one
            .respond(HostUiResponse::InputProvided {
                request_id: req_id_one,
                value: "v2.0.0".to_owned(),
            })
            .unwrap();

        // 2. Select field -> pick "Other" (index 2) -> follow-up PromptInput
        let step_two = handle.next_request().await.expect("select prompt");
        let req_id_two = match step_two.request() {
            HostUiRequest::SelectOption {
                request_id,
                options,
                ..
            } => {
                assert_eq!(request_id, "ask:s7:c42:2");
                assert_eq!(options.len(), 3);
                assert!(options[0].contains("(default)"));
                request_id.clone()
            }
            other => panic!("expected SelectOption, got {other:?}"),
        };
        step_two
            .respond(HostUiResponse::OptionSelected {
                request_id: req_id_two,
                index: 2,
            })
            .unwrap();

        let step_two_other = handle.next_request().await.expect("custom other prompt");
        let req_id_other = match step_two_other.request() {
            HostUiRequest::PromptInput { request_id, .. } => {
                assert_eq!(request_id, "ask:s7:c42:3");
                request_id.clone()
            }
            other => panic!("expected PromptInput for Other, got {other:?}"),
        };
        step_two_other
            .respond(HostUiResponse::InputProvided {
                request_id: req_id_other,
                value: "canary".to_owned(),
            })
            .unwrap();

        // 3. MultiSelect field -> real TUI HostUiDialogState reply preserving "[ ] " prefixes
        let step_three = handle.next_request().await.expect("multi_select prompt");
        let req_id_three = match step_three.request() {
            HostUiRequest::SelectOption {
                request_id,
                options,
                ..
            } => {
                assert_eq!(request_id, "ask:s7:c42:4");
                assert_eq!(options[1], "[ ] Clippy");
                assert_eq!(options[2], "[ ] Tests");
                request_id.clone()
            }
            other => panic!("expected SelectOption for multi_select, got {other:?}"),
        };
        step_three
            .respond(HostUiResponse::InputProvided {
                request_id: req_id_three,
                value: "[ ] Clippy (note: deny warnings), [ ] Tests".to_owned(),
            })
            .unwrap();

        // 4. Confirm field -> pick index 0 ("Ship it")
        let step_four = handle.next_request().await.expect("confirm prompt");
        let req_id_four = match step_four.request() {
            HostUiRequest::SelectOption {
                request_id,
                options,
                ..
            } => {
                assert_eq!(request_id, "ask:s7:c42:5");
                assert_eq!(options, &["Ship it", "Hold (default)"]);
                request_id.clone()
            }
            other => panic!("expected SelectOption for confirm, got {other:?}"),
        };
        step_four
            .respond(HostUiResponse::OptionSelected {
                request_id: req_id_four,
                index: 0,
            })
            .unwrap();
    });

    let output = tool
        .execute(
            make_invocation(form_args),
            make_context(CancelSignal::never()),
        )
        .await
        .expect("form execution must succeed");
    frontend_task.await.unwrap();

    assert!(!output.is_error);
    let parsed: AskResult = serde_json::from_value(output.details_json).unwrap();
    assert_eq!(parsed.kind, AskKind::Form);
    assert_eq!(parsed.field_count, 4);

    assert_eq!(
        parsed.answers.get(&AskFieldId::new("version").unwrap()),
        Some(&AskAnswer::Text {
            value: "v2.0.0".to_owned()
        })
    );
    assert_eq!(
        parsed.answers.get(&AskFieldId::new("channel").unwrap()),
        Some(&AskAnswer::Select {
            value: "canary".to_owned(),
            label: "canary".to_owned(),
            custom: true,
            note: None,
        })
    );
    match parsed.answers.get(&AskFieldId::new("checks").unwrap()) {
        Some(AskAnswer::MultiSelect {
            values,
            notes,
            custom,
            ..
        }) => {
            assert_eq!(values, &["clippy", "test"]);
            assert_eq!(custom, &None);
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].choice, "clippy");
            assert_eq!(notes[0].note, "deny warnings");
        }
        other => panic!("expected MultiSelect answer, got {other:?}"),
    }
    assert_eq!(
        parsed.answers.get(&AskFieldId::new("publish").unwrap()),
        Some(&AskAnswer::Confirm {
            confirmed: true,
            label: "Ship it".to_owned(),
        })
    );
}

#[tokio::test]
async fn ask_multi_select_supports_interactive_toggle_loop_fallback() {
    let (bridge, mut handle) = ChannelHostUiBridge::pair(8);
    let tool = AskTool::new(Arc::new(bridge));

    let args = json!({
        "kind": "multi_select",
        "id": "targets",
        "prompt": "Select build targets",
        "default_values": ["linux"],
        "min_selections": 1,
        "allow_other": true,
        "choices": [
            { "value": "linux", "label": "Linux" },
            { "value": "macos", "label": "macOS" },
            { "value": "windows", "label": "Windows" }
        ]
    });

    let frontend_task = tokio::spawn(async move {
        // Round 1: linux is preselected; toggle macos (index 1).
        let round_one = handle.next_request().await.unwrap();
        let id_one = oms_tool_interact::request_id_of(round_one.request()).to_owned();
        if let HostUiRequest::SelectOption { options, .. } = round_one.request() {
            assert!(options[0].starts_with("[x] Linux"));
            assert!(options[1].starts_with("[ ] macOS"));
            assert_eq!(options.last().map(String::as_str), Some("Done selecting"));
        }
        round_one
            .respond(HostUiResponse::OptionSelected {
                request_id: id_one,
                index: 1,
            })
            .unwrap();

        // Round 2: select "Other" (index 3) and provide custom target.
        let round_two = handle.next_request().await.unwrap();
        let id_two = oms_tool_interact::request_id_of(round_two.request()).to_owned();
        round_two
            .respond(HostUiResponse::OptionSelected {
                request_id: id_two,
                index: 3,
            })
            .unwrap();

        let other_prompt = handle.next_request().await.unwrap();
        let id_other = oms_tool_interact::request_id_of(other_prompt.request()).to_owned();
        other_prompt
            .respond(HostUiResponse::InputProvided {
                request_id: id_other,
                value: "freebsd".to_owned(),
            })
            .unwrap();

        // Round 3: press "Done selecting" (index 4).
        let round_three = handle.next_request().await.unwrap();
        let id_three = oms_tool_interact::request_id_of(round_three.request()).to_owned();
        round_three
            .respond(HostUiResponse::OptionSelected {
                request_id: id_three,
                index: 4,
            })
            .unwrap();
    });

    let output = tool
        .execute(make_invocation(args), make_context(CancelSignal::never()))
        .await
        .expect("toggle loop multi_select must succeed");
    frontend_task.await.unwrap();

    let parsed: AskResult = serde_json::from_value(output.details_json).unwrap();
    assert_eq!(
        parsed.answers.get(&AskFieldId::new("targets").unwrap()),
        Some(&AskAnswer::MultiSelect {
            values: vec!["linux".to_owned(), "macos".to_owned()],
            labels: vec!["Linux".to_owned(), "macOS".to_owned()],
            custom: Some("freebsd".to_owned()),
            notes: Vec::new(),
        })
    );
}

#[tokio::test]
async fn ask_text_reprompts_on_validation_error_and_applies_default_value() {
    let (bridge, mut handle) = ChannelHostUiBridge::pair(4);
    let tool = AskTool::new(Arc::new(bridge)).with_config(AskConfig {
        max_text_retries: 2,
        ..AskConfig::default()
    });

    let args = json!({
        "kind": "text",
        "prompt": "Enter module slug",
        "min_length": 4,
        "max_length": 10
    });

    let frontend_task = tokio::spawn(async move {
        let first = handle.next_request().await.unwrap();
        let first_id = oms_tool_interact::request_id_of(first.request()).to_owned();
        first
            .respond(HostUiResponse::InputProvided {
                request_id: first_id,
                value: "ab".to_owned(),
            })
            .unwrap();

        let retry = handle.next_request().await.unwrap();
        let retry_id = oms_tool_interact::request_id_of(retry.request()).to_owned();
        if let HostUiRequest::PromptInput { prompt, .. } = retry.request() {
            assert!(prompt.contains("at least 4 characters"));
        }
        retry
            .respond(HostUiResponse::InputProvided {
                request_id: retry_id,
                value: "interact".to_owned(),
            })
            .unwrap();
    });

    let output = tool
        .execute(make_invocation(args), make_context(CancelSignal::never()))
        .await
        .expect("valid second attempt must succeed");
    frontend_task.await.unwrap();
    let parsed: AskResult = serde_json::from_value(output.details_json).unwrap();
    assert_eq!(
        parsed.answers.get(&AskFieldId::default_answer()),
        Some(&AskAnswer::Text {
            value: "interact".to_owned()
        })
    );

    // Empty reply uses default_value when configured.
    let (bridge_def, mut handle_def) = ChannelHostUiBridge::pair(2);
    let tool_def = AskTool::new(Arc::new(bridge_def));
    let def_task = tokio::spawn(async move {
        let req = handle_def.next_request().await.unwrap();
        let req_id = oms_tool_interact::request_id_of(req.request()).to_owned();
        req.respond(HostUiResponse::InputProvided {
            request_id: req_id,
            value: String::new(),
        })
        .unwrap();
    });
    let default_out = tool_def
        .execute(
            make_invocation(json!({
                "kind": "text",
                "prompt": "Region?",
                "default_value": "us-east"
            })),
            make_context(CancelSignal::never()),
        )
        .await
        .unwrap();
    def_task.await.unwrap();
    let default_parsed: AskResult = serde_json::from_value(default_out.details_json).unwrap();
    assert_eq!(
        default_parsed.answers.get(&AskFieldId::default_answer()),
        Some(&AskAnswer::Text {
            value: "us-east".to_owned()
        })
    );
}

#[test]
fn ask_schema_validation_rejects_oversized_fields_choices_duplicates_and_unknown_keys() {
    // Unknown field rejected fail-closed.
    assert!(
        serde_json::from_value::<AskInput>(json!({
            "kind": "confirm",
            "prompt": "Proceed?",
            "unexpected": true
        }))
        .is_err()
    );

    // Invalid AskFieldId rejected.
    for bad_id in [
        "",
        "-leading-dash",
        "has space",
        "bad/slash",
        &"a".repeat(65),
    ] {
        assert!(
            AskFieldId::new(bad_id).is_err(),
            "expected error for {bad_id:?}"
        );
    }

    // Empty form rejected.
    let empty_form = AskInput::Form {
        title: "Empty".to_owned(),
        description: None,
        fields: Vec::new(),
        timeout_ms: None,
    };
    assert!(matches!(
        empty_form.validate(),
        Err(InteractError::InvalidInput {
            field: "form.fields",
            ..
        })
    ));

    // Exceeding MAX_ASK_FIELDS rejected.
    let too_many_fields: Vec<AskField> = (0..=MAX_ASK_FIELDS)
        .map(|idx| {
            AskField::Confirm(ConfirmFieldSpec {
                id: AskFieldId::new(format!("field_{idx}")).unwrap(),
                prompt: format!("Confirm {idx}?"),
                confirm_label: None,
                cancel_label: None,
                default_value: None,
            })
        })
        .collect();
    let oversized_form = AskInput::Form {
        title: "Too big".to_owned(),
        description: None,
        fields: too_many_fields,
        timeout_ms: None,
    };
    assert!(matches!(
        oversized_form.validate(),
        Err(InteractError::LimitExceeded {
            field: "form.fields",
            max: MAX_ASK_FIELDS,
            ..
        })
    ));

    // Duplicate field IDs rejected.
    let dup_form = AskInput::Form {
        title: "Dup".to_owned(),
        description: None,
        fields: vec![
            AskField::Text(TextFieldSpec {
                id: AskFieldId::new("same").unwrap(),
                prompt: "First".to_owned(),
                placeholder: None,
                default_value: None,
                required: true,
                min_length: None,
                max_length: None,
            }),
            AskField::Confirm(ConfirmFieldSpec {
                id: AskFieldId::new("same").unwrap(),
                prompt: "Second".to_owned(),
                confirm_label: None,
                cancel_label: None,
                default_value: None,
            }),
        ],
        timeout_ms: None,
    };
    assert!(matches!(
        dup_form.validate(),
        Err(InteractError::DuplicateId {
            entity: "form field",
            ..
        })
    ));

    // Exceeding MAX_ASK_CHOICES rejected.
    let too_many_choices: Vec<AskChoice> = (0..=MAX_ASK_CHOICES)
        .map(|idx| AskChoice {
            value: format!("opt-{idx}"),
            label: format!("Option {idx}"),
            description: None,
        })
        .collect();
    let oversized_select = AskInput::Select {
        id: None,
        prompt: "Pick".to_owned(),
        choices: too_many_choices,
        default_value: None,
        allow_other: false,
        required: true,
        timeout_ms: None,
    };
    assert!(matches!(
        oversized_select.validate(),
        Err(InteractError::LimitExceeded {
            field: "select.choices",
            max: MAX_ASK_CHOICES,
            ..
        })
    ));

    // Invalid default_value, invalid min/max, identical confirm/cancel labels, bad timeout_ms.
    let bad_default = AskField::Select(SelectFieldSpec {
        id: AskFieldId::new("sel").unwrap(),
        prompt: "Pick".to_owned(),
        choices: vec![AskChoice {
            value: "a".to_owned(),
            label: "A".to_owned(),
            description: None,
        }],
        default_value: Some("missing".to_owned()),
        allow_other: false,
        required: true,
    });
    assert!(matches!(
        bad_default.validate(),
        Err(InteractError::InvalidInput {
            field: "select.default_value",
            ..
        })
    ));

    let bad_multi_bounds = AskField::MultiSelect(MultiSelectFieldSpec {
        id: AskFieldId::new("ms").unwrap(),
        prompt: "Pick".to_owned(),
        choices: vec![
            AskChoice {
                value: "a".to_owned(),
                label: "A".to_owned(),
                description: None,
            },
            AskChoice {
                value: "b".to_owned(),
                label: "B".to_owned(),
                description: None,
            },
        ],
        default_values: Vec::new(),
        min_selections: Some(2),
        max_selections: Some(1),
        allow_other: false,
    });
    assert!(matches!(
        bad_multi_bounds.validate(),
        Err(InteractError::InvalidInput {
            field: "multi_select.min_selections",
            ..
        })
    ));

    let identical_confirm = AskField::Confirm(ConfirmFieldSpec {
        id: AskFieldId::new("ok").unwrap(),
        prompt: "Same?".to_owned(),
        confirm_label: Some("Yes".to_owned()),
        cancel_label: Some("yes".to_owned()),
        default_value: None,
    });
    assert!(matches!(
        identical_confirm.validate(),
        Err(InteractError::InvalidInput {
            field: "confirm.cancel_label",
            ..
        })
    ));

    let bad_timeout = AskInput::Confirm {
        id: None,
        prompt: "Fast?".to_owned(),
        confirm_label: None,
        cancel_label: None,
        default_value: None,
        timeout_ms: Some(10),
    };
    assert!(matches!(
        bad_timeout.validate(),
        Err(InteractError::InvalidInput {
            field: "timeout_ms",
            ..
        })
    ));
}

#[tokio::test]
async fn ask_rejects_mismatched_request_id_out_of_range_index_and_wrong_variant_fail_closed() {
    let mismatch_tool = AskTool::new(Arc::new(MismatchedIdChannel));
    let mismatch_err = mismatch_tool
        .ask_structured(
            SessionId::new(1),
            LogicalCallId::new(2),
            AskInput::Text {
                id: None,
                prompt: "Name?".to_owned(),
                placeholder: None,
                default_value: None,
                required: true,
                min_length: None,
                max_length: None,
                timeout_ms: None,
            },
            CancelSignal::never(),
        )
        .await
        .expect_err("mismatched request_id must fail closed");
    assert!(matches!(
        mismatch_err,
        InteractError::HostUiProtocolViolation { .. }
    ));

    let wrong_variant_tool = AskTool::new(Arc::new(WrongVariantChannel));
    let wrong_variant_err = wrong_variant_tool
        .ask_structured(
            SessionId::new(1),
            LogicalCallId::new(2),
            AskInput::Text {
                id: None,
                prompt: "Name?".to_owned(),
                placeholder: None,
                default_value: None,
                required: true,
                min_length: None,
                max_length: None,
                timeout_ms: None,
            },
            CancelSignal::never(),
        )
        .await
        .expect_err("wrong HostUiResponse variant must fail closed");
    assert!(matches!(
        wrong_variant_err,
        InteractError::HostUiProtocolViolation { .. }
    ));

    let oob_tool = AskTool::new(Arc::new(OutOfBoundsIndexChannel));
    let oob_err = oob_tool
        .ask_structured(
            SessionId::new(1),
            LogicalCallId::new(2),
            AskInput::Confirm {
                id: None,
                prompt: "Proceed?".to_owned(),
                confirm_label: None,
                cancel_label: None,
                default_value: None,
                timeout_ms: None,
            },
            CancelSignal::never(),
        )
        .await
        .expect_err("out-of-bounds option index must fail closed");
    assert!(matches!(
        oob_err,
        InteractError::HostUiProtocolViolation { .. }
    ));
}

#[tokio::test]
async fn ask_respects_user_dismissal_cooperative_cancel_and_timeout() {
    // 1. User dismissal -> Cancelled
    let (bridge_dismiss, mut handle_dismiss) = ChannelHostUiBridge::pair(2);
    let dismiss_tool = AskTool::new(Arc::new(bridge_dismiss));
    let dismiss_task = tokio::spawn(async move {
        let req = handle_dismiss.next_request().await.unwrap();
        let req_id = oms_tool_interact::request_id_of(req.request()).to_owned();
        req.respond(HostUiResponse::Dismissed { request_id: req_id })
            .unwrap();
    });
    let dismiss_err = dismiss_tool
        .execute(
            make_invocation(json!({ "kind": "confirm", "prompt": "Continue?" })),
            make_context(CancelSignal::never()),
        )
        .await
        .expect_err("dismissal must cancel");
    dismiss_task.await.unwrap();
    assert!(matches!(dismiss_err, SdkError::Cancelled(_)));

    // 2. Cooperative cancellation -> Cancelled (hold pending until execute returns)
    let (bridge_cancel, mut handle_cancel) = ChannelHostUiBridge::pair(2);
    let cancel_tool = AskTool::new(Arc::new(bridge_cancel));
    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    let (release_cancel_tx, release_cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let cancel_task = tokio::spawn(async move {
        let pending = handle_cancel.next_request().await.unwrap();
        cancel_tx.send(true).unwrap();
        release_cancel_rx.await.unwrap();
        drop(pending);
    });
    let cancel_err = cancel_tool
        .execute(
            make_invocation(json!({ "kind": "text", "prompt": "Wait?" })),
            make_context(cancel_signal),
        )
        .await
        .expect_err("cooperative cancel must stop prompt");
    release_cancel_tx.send(()).unwrap();
    cancel_task.await.unwrap();
    assert!(
        matches!(&cancel_err, SdkError::Cancelled(msg) if msg.contains("waiting for user input")),
        "expected cooperative cancel error rather than channel drop, got {cancel_err:?}"
    );

    // 3. Timeout expiry -> TimedOut (hold pending until execute returns)
    let (bridge_timeout, mut handle_timeout) = ChannelHostUiBridge::pair(2);
    let timeout_tool = AskTool::new(Arc::new(bridge_timeout));
    let (release_timeout_tx, release_timeout_rx) = tokio::sync::oneshot::channel::<()>();
    let timeout_task = tokio::spawn(async move {
        let pending = handle_timeout.next_request().await.unwrap();
        release_timeout_rx.await.unwrap();
        drop(pending);
    });
    let timeout_err = timeout_tool
        .execute(
            make_invocation(json!({
                "kind": "text",
                "prompt": "Slow prompt?",
                "timeout_ms": 100
            })),
            make_context(CancelSignal::never()),
        )
        .await
        .expect_err("timeout must fail with TimedOut");
    release_timeout_tx.send(()).unwrap();
    timeout_task.await.unwrap();
    assert!(matches!(timeout_err, SdkError::TimedOut(_)));
}

#[tokio::test]
async fn ask_handles_json_array_multi_select_comma_labels_notes_and_retry_exhaustion() {
    // 1. JSON array reply + comma-containing choice labels + option notes.
    let (bridge, mut handle) = ChannelHostUiBridge::pair(4);
    let tool = AskTool::new(Arc::new(bridge));
    let args = json!({
        "kind": "form",
        "title": "Edge cases",
        "fields": [
            {
                "kind": "multi_select",
                "id": "comma_opts",
                "prompt": "Choose pairs",
                "choices": [
                    { "value": "ab", "label": "Alpha, Beta" },
                    { "value": "cd", "label": "Gamma, Delta" }
                ]
            },
            {
                "kind": "multi_select",
                "id": "json_opts",
                "prompt": "Choose via JSON array",
                "min_selections": 1,
                "max_selections": 2,
                "choices": [
                    { "value": "fmt", "label": "Format" },
                    { "value": "lint", "label": "Lint" }
                ]
            },
            {
                "kind": "select",
                "id": "noted_pick",
                "prompt": "Pick with note",
                "choices": [
                    { "value": "fast", "label": "Fast", "description": "Low latency" }
                ]
            }
        ]
    });

    let frontend_task = tokio::spawn(async move {
        let req_one = handle.next_request().await.unwrap();
        let id_one = oms_tool_interact::request_id_of(req_one.request()).to_owned();
        req_one
            .respond(HostUiResponse::InputProvided {
                request_id: id_one,
                value: "Alpha, Beta, Gamma, Delta".to_owned(),
            })
            .unwrap();

        let req_two = handle.next_request().await.unwrap();
        let id_two = oms_tool_interact::request_id_of(req_two.request()).to_owned();
        req_two
            .respond(HostUiResponse::InputProvided {
                request_id: id_two,
                value: r#"["fmt", "lint"]"#.to_owned(),
            })
            .unwrap();

        let req_three = handle.next_request().await.unwrap();
        let id_three = oms_tool_interact::request_id_of(req_three.request()).to_owned();
        req_three
            .respond(HostUiResponse::InputProvided {
                request_id: id_three,
                value: "Fast — Low latency (note: preferred)".to_owned(),
            })
            .unwrap();
    });

    let output = tool
        .execute(make_invocation(args), make_context(CancelSignal::never()))
        .await
        .expect("comma labels, JSON array, and noted select must succeed");
    frontend_task.await.unwrap();

    let parsed: AskResult = serde_json::from_value(output.details_json).unwrap();
    assert_eq!(
        parsed.answers.get(&AskFieldId::new("comma_opts").unwrap()),
        Some(&AskAnswer::MultiSelect {
            values: vec!["ab".to_owned(), "cd".to_owned()],
            labels: vec!["Alpha, Beta".to_owned(), "Gamma, Delta".to_owned()],
            custom: None,
            notes: Vec::new(),
        })
    );
    assert_eq!(
        parsed.answers.get(&AskFieldId::new("json_opts").unwrap()),
        Some(&AskAnswer::MultiSelect {
            values: vec!["fmt".to_owned(), "lint".to_owned()],
            labels: vec!["Format".to_owned(), "Lint".to_owned()],
            custom: None,
            notes: Vec::new(),
        })
    );
    assert_eq!(
        parsed.answers.get(&AskFieldId::new("noted_pick").unwrap()),
        Some(&AskAnswer::Select {
            value: "fast".to_owned(),
            label: "Fast".to_owned(),
            custom: false,
            note: Some("preferred".to_owned()),
        })
    );

    // 2. Retry exhaustion fails closed with InvalidArgument.
    let (bridge_retry, mut handle_retry) = ChannelHostUiBridge::pair(4);
    let retry_tool = AskTool::new(Arc::new(bridge_retry)).with_config(AskConfig {
        max_text_retries: 2,
        ..AskConfig::default()
    });
    let retry_task = tokio::spawn(async move {
        for _ in 0..2 {
            let req = handle_retry.next_request().await.unwrap();
            let req_id = oms_tool_interact::request_id_of(req.request()).to_owned();
            req.respond(HostUiResponse::InputProvided {
                request_id: req_id,
                value: "   ".to_owned(),
            })
            .unwrap();
        }
    });
    let retry_err = retry_tool
        .execute(
            make_invocation(json!({
                "kind": "text",
                "prompt": "Required value",
                "required": true
            })),
            make_context(CancelSignal::never()),
        )
        .await
        .expect_err("exhausted retries must fail closed");
    retry_task.await.unwrap();
    assert!(matches!(retry_err, SdkError::InvalidArgument(_)));
}

#[tokio::test]
async fn ask_multi_select_handles_bracket_labels_tui_prefixes_and_other_follow_up_prompt() {
    let (bridge, mut handle) = ChannelHostUiBridge::pair(8);
    let tool = AskTool::new(Arc::new(bridge));

    let args = json!({
        "kind": "form",
        "title": "TUI multi-select integration",
        "fields": [
            {
                "kind": "multi_select",
                "id": "priorities",
                "prompt": "Pick priorities",
                "choices": [
                    { "value": "p0", "label": "[P0] Critical" },
                    { "value": "p1", "label": "[P1] High" }
                ]
            },
            {
                "kind": "multi_select",
                "id": "targets",
                "prompt": "Pick targets",
                "allow_other": true,
                "min_selections": 1,
                "choices": [
                    { "value": "clippy", "label": "Clippy" },
                    { "value": "tests", "label": "Tests" }
                ]
            }
        ]
    });

    let frontend_task = tokio::spawn(async move {
        // 1. Choice labels starting with '[' work both with and without "[ ] " TUI prefix.
        let req_one = handle.next_request().await.unwrap();
        let id_one = oms_tool_interact::request_id_of(req_one.request()).to_owned();
        req_one
            .respond(HostUiResponse::InputProvided {
                request_id: id_one,
                value: "[P0] Critical, [ ] [P1] High".to_owned(),
            })
            .unwrap();

        // 2. Selecting "[ ] Other (type your own)" in InputProvided must prompt for custom value
        // rather than recording the literal placeholder string.
        let req_two = handle.next_request().await.unwrap();
        let id_two = oms_tool_interact::request_id_of(req_two.request()).to_owned();
        req_two
            .respond(HostUiResponse::InputProvided {
                request_id: id_two,
                value: "[ ] Clippy, [ ] Other (type your own) (note: custom target)".to_owned(),
            })
            .unwrap();

        let req_other = handle.next_request().await.unwrap();
        let id_other = match req_other.request() {
            HostUiRequest::PromptInput {
                request_id, prompt, ..
            } => {
                assert!(prompt.contains("Specify custom answer"));
                request_id.clone()
            }
            other => panic!("expected follow-up PromptInput for Other, got {other:?}"),
        };
        req_other
            .respond(HostUiResponse::InputProvided {
                request_id: id_other,
                value: "miri".to_owned(),
            })
            .unwrap();
    });

    let output = tool
        .execute(make_invocation(args), make_context(CancelSignal::never()))
        .await
        .expect("bracket labels and multi_select Other follow-up must succeed");
    frontend_task.await.unwrap();

    let parsed: AskResult = serde_json::from_value(output.details_json).unwrap();
    assert_eq!(
        parsed.answers.get(&AskFieldId::new("priorities").unwrap()),
        Some(&AskAnswer::MultiSelect {
            values: vec!["p0".to_owned(), "p1".to_owned()],
            labels: vec!["[P0] Critical".to_owned(), "[P1] High".to_owned()],
            custom: None,
            notes: Vec::new(),
        })
    );
    match parsed.answers.get(&AskFieldId::new("targets").unwrap()) {
        Some(AskAnswer::MultiSelect {
            values,
            custom,
            notes,
            ..
        }) => {
            assert_eq!(values, &["clippy"]);
            assert_eq!(custom.as_deref(), Some("miri"));
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].choice, "miri");
            assert_eq!(notes[0].note, "custom target");
        }
        other => panic!("expected MultiSelect with custom follow-up, got {other:?}"),
    }
}

#[tokio::test]
async fn ask_enforces_input_provided_size_nul_and_ansi_sanitized_validation_bounds() {
    // 1. ANSI/bidi-only blank prompts, titles, labels, and identical sanitized confirm labels fail closed.
    let ansi_blank_prompt = AskInput::Text {
        id: None,
        prompt: "\x1b[31m   \x1b[0m\u{202E}".to_owned(),
        placeholder: None,
        default_value: None,
        required: true,
        min_length: None,
        max_length: None,
        timeout_ms: None,
    };
    assert!(matches!(
        ansi_blank_prompt.validate(),
        Err(InteractError::InvalidInput {
            field: "text.prompt",
            ..
        })
    ));

    let ansi_blank_choice = AskField::Select(SelectFieldSpec {
        id: AskFieldId::new("sel").unwrap(),
        prompt: "Pick one".to_owned(),
        choices: vec![AskChoice {
            value: "a".to_owned(),
            label: "\x1b]0;hidden\x07".to_owned(),
            description: None,
        }],
        default_value: None,
        allow_other: false,
        required: true,
    });
    assert!(matches!(
        ansi_blank_choice.validate(),
        Err(InteractError::InvalidInput {
            field: "choice.label",
            ..
        })
    ));

    let identical_ansi_confirm = AskField::Confirm(ConfirmFieldSpec {
        id: AskFieldId::new("ok").unwrap(),
        prompt: "Proceed?".to_owned(),
        confirm_label: Some("\x1b[31mYes\x1b[0m".to_owned()),
        cancel_label: Some("Yes".to_owned()),
        default_value: None,
    });
    assert!(matches!(
        identical_ansi_confirm.validate(),
        Err(InteractError::InvalidInput {
            field: "confirm.cancel_label",
            ..
        })
    ));

    // 2. Oversized InputProvided rejected fail-closed for select and confirm (CS-37).
    let oversized = "x".repeat(MAX_ASK_ANSWER_BYTES + 1);
    for input in [
        AskInput::Confirm {
            id: None,
            prompt: "Proceed?".to_owned(),
            confirm_label: None,
            cancel_label: None,
            default_value: None,
            timeout_ms: None,
        },
        AskInput::Select {
            id: None,
            prompt: "Choose".to_owned(),
            choices: vec![AskChoice {
                value: "a".to_owned(),
                label: "A".to_owned(),
                description: None,
            }],
            default_value: None,
            allow_other: false,
            required: true,
            timeout_ms: None,
        },
    ] {
        let (bridge, mut handle) = ChannelHostUiBridge::pair(2);
        let tool = AskTool::new(Arc::new(bridge));
        let payload = oversized.clone();
        let responder = tokio::spawn(async move {
            let req = handle.next_request().await.unwrap();
            let req_id = oms_tool_interact::request_id_of(req.request()).to_owned();
            req.respond(HostUiResponse::InputProvided {
                request_id: req_id,
                value: payload,
            })
            .unwrap();
        });
        let err = tool
            .ask_structured(
                SessionId::new(1),
                LogicalCallId::new(1),
                input,
                CancelSignal::never(),
            )
            .await
            .expect_err("oversized InputProvided must fail closed");
        responder.await.unwrap();
        assert!(matches!(
            err,
            InteractError::LimitExceeded {
                max: MAX_ASK_ANSWER_BYTES,
                ..
            }
        ));
    }

    // 3. NUL bytes (raw and JSON-escaped) rejected fail-closed in multi_select InputProvided.
    for nul_payload in [
        "[ ] Clippy\0".to_owned(),
        r#"["clippy", "bad\u0000val"]"#.to_owned(),
    ] {
        let (bridge, mut handle) = ChannelHostUiBridge::pair(2);
        let tool = AskTool::new(Arc::new(bridge));
        let responder = tokio::spawn(async move {
            let req = handle.next_request().await.unwrap();
            let req_id = oms_tool_interact::request_id_of(req.request()).to_owned();
            req.respond(HostUiResponse::InputProvided {
                request_id: req_id,
                value: nul_payload,
            })
            .unwrap();
        });
        let err = tool
            .ask_structured(
                SessionId::new(1),
                LogicalCallId::new(2),
                AskInput::MultiSelect {
                    id: None,
                    prompt: "Checks".to_owned(),
                    choices: vec![AskChoice {
                        value: "clippy".to_owned(),
                        label: "Clippy".to_owned(),
                        description: None,
                    }],
                    default_values: Vec::new(),
                    min_selections: None,
                    max_selections: None,
                    allow_other: true,
                    timeout_ms: None,
                },
                CancelSignal::never(),
            )
            .await
            .expect_err("NUL bytes in multi_select reply must fail closed");
        responder.await.unwrap();
        assert!(matches!(
            err,
            InteractError::InvalidInput {
                field: "multi_select.answer",
                ..
            }
        ));
    }

    // 4. Non-string JSON array in multi_select InputProvided fails with HostUiProtocolViolation.
    let (bridge_json, mut handle_json) = ChannelHostUiBridge::pair(2);
    let json_tool = AskTool::new(Arc::new(bridge_json));
    let json_responder = tokio::spawn(async move {
        let req = handle_json.next_request().await.unwrap();
        let req_id = oms_tool_interact::request_id_of(req.request()).to_owned();
        req.respond(HostUiResponse::InputProvided {
            request_id: req_id,
            value: r#"["clippy", 123]"#.to_owned(),
        })
        .unwrap();
    });
    let json_err = json_tool
        .ask_structured(
            SessionId::new(1),
            LogicalCallId::new(3),
            AskInput::MultiSelect {
                id: None,
                prompt: "Checks".to_owned(),
                choices: vec![AskChoice {
                    value: "clippy".to_owned(),
                    label: "Clippy".to_owned(),
                    description: None,
                }],
                default_values: Vec::new(),
                min_selections: None,
                max_selections: None,
                allow_other: true,
                timeout_ms: None,
            },
            CancelSignal::never(),
        )
        .await
        .expect_err("non-string JSON array must fail closed");
    json_responder.await.unwrap();
    assert!(matches!(
        json_err,
        InteractError::HostUiProtocolViolation { .. }
    ));
}

#[tokio::test]
async fn ask_execute_cancels_while_waiting_for_earlier_settled() {
    let (bridge, _handle) = ChannelHostUiBridge::pair(2);
    let tool = AskTool::new(Arc::new(bridge));
    let (_settled_tx, settled_rx) = tokio::sync::watch::channel(0usize);
    let (cancel_tx, cancel_signal) = CancelSignal::channel();

    let ctx = ToolExecutionContext {
        host_caps: Arc::new(DenyAllHostCapProxy::new("no fs needed for ask")),
        progress: ProgressReporter::noop(LogicalCallId::new(42)),
        cancel: cancel_signal,
        earlier_settled: EarlierSettled::new(settled_rx, 1),
    };

    let cancel_task = tokio::spawn(async move {
        tokio::task::yield_now().await;
        cancel_tx.send(true).unwrap();
    });

    let err = tool
        .execute(
            make_invocation(json!({ "kind": "confirm", "prompt": "Continue?" })),
            ctx,
        )
        .await
        .expect_err("cancellation must interrupt earlier_settled.wait()");
    cancel_task.await.unwrap();
    assert!(
        matches!(&err, SdkError::Cancelled(msg) if msg.contains("earlier calls")),
        "expected Cancelled while awaiting earlier_settled, got {err:?}"
    );
}
