//! Interactive prompt runner dispatching validated [`crate::AskField`] specs across
//! [`oms_contracts::HostUiRequest`] / [`oms_contracts::HostUiResponse`].

use std::{collections::BTreeSet, time::Duration};

use oms_contracts::{HostUiRequest, HostUiResponse, LogicalCallId, SessionId};
use oms_sdk::{CancelSignal, sanitize_terminal_text};

use crate::{
    ask::{
        channel::{HostUiChannel, request_id_of, response_id_of},
        schema::{
            AskAnswer, AskChoice, AskFieldId, AskRequestId, AskResult, ConfirmFieldSpec,
            DEFAULT_CONFIRM_NO_LABEL, DEFAULT_CONFIRM_YES_LABEL, MAX_ASK_ANSWER_BYTES,
            MultiSelectFieldSpec, OptionNote, SelectFieldSpec, TextFieldSpec,
        },
    },
    error::InteractError,
    redaction::{sanitize_single_line, truncate_utf8_bytes},
};

const OTHER_OPTION_LABEL: &str = "Other (type your own)";
const DONE_SELECTING_LABEL: &str = "Done selecting";

pub(super) struct AskPromptRunner<'runner> {
    pub(super) channel: &'runner dyn HostUiChannel,
    pub(super) session_id: SessionId,
    pub(super) logical_call_id: LogicalCallId,
    pub(super) step_counter: u32,
    pub(super) timeout_ms: u64,
    pub(super) max_text_retries: usize,
    pub(super) max_multi_select_toggles: usize,
    pub(super) cancel: &'runner mut CancelSignal,
}

impl AskPromptRunner<'_> {
    fn next_request_id(&mut self) -> Result<AskRequestId, InteractError> {
        let next_step = self
            .step_counter
            .checked_add(1)
            .ok_or(InteractError::LimitExceeded {
                field: "ask.step_counter",
                max: usize::try_from(u32::MAX).unwrap_or(usize::MAX),
                actual: usize::MAX,
            })?;
        self.step_counter = next_step;
        Ok(AskRequestId::for_step(
            self.session_id,
            self.logical_call_id,
            next_step,
        ))
    }

    async fn dispatch(&mut self, request: HostUiRequest) -> Result<HostUiResponse, InteractError> {
        let expected_id = request_id_of(&request).to_owned();
        if self.cancel.is_cancelled() {
            return Err(InteractError::Cancelled {
                reason: "ask cancelled before dispatching host UI request".to_owned(),
            });
        }
        let duration = Duration::from_millis(self.timeout_ms);
        let outcome = tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                return Err(InteractError::Cancelled {
                    reason: "ask cancelled while waiting for user input".to_owned(),
                });
            }
            timed = tokio::time::timeout(duration, self.channel.request(request)) => {
                match timed {
                    Ok(result) => result.map_err(InteractError::from)?,
                    Err(_) => {
                        return Err(InteractError::TimedOut {
                            timeout_ms: self.timeout_ms,
                        });
                    }
                }
            }
        };

        let observed_id = response_id_of(&outcome);
        if observed_id != expected_id {
            return Err(InteractError::HostUiProtocolViolation {
                reason: format!(
                    "mismatched HostUiResponse request_id: expected `{expected_id}`, got `{observed_id}`"
                ),
            });
        }
        Ok(outcome)
    }

    pub(super) async fn ask_text(
        &mut self,
        spec: &TextFieldSpec,
        context_prefix: Option<&str>,
    ) -> Result<AskAnswer, InteractError> {
        let base_prompt = compose_prompt(context_prefix, &spec.prompt);
        let placeholder = spec
            .placeholder
            .as_deref()
            .map(sanitize_single_line)
            .or_else(|| {
                spec.default_value
                    .as_deref()
                    .map(|default_val| format!("default: {}", sanitize_single_line(default_val)))
            });

        let mut last_error: Option<String> = None;
        for _attempt in 0..self.max_text_retries {
            let prompt_text = match &last_error {
                Some(err_msg) => format!("{base_prompt}\n(Invalid input: {err_msg})"),
                None => base_prompt.clone(),
            };
            let request_id = self.next_request_id()?;
            let response = self
                .dispatch(HostUiRequest::PromptInput {
                    request_id: request_id.as_str().to_owned(),
                    prompt: prompt_text,
                    placeholder: placeholder.clone(),
                })
                .await?;

            match response {
                HostUiResponse::InputProvided { value, .. } => {
                    let effective = if value.is_empty() {
                        spec.default_value.clone().unwrap_or_default()
                    } else {
                        value
                    };
                    match validate_text_answer(spec, &effective) {
                        Ok(()) => return Ok(AskAnswer::Text { value: effective }),
                        Err(reason) => last_error = Some(reason),
                    }
                }
                HostUiResponse::Dismissed { .. } => {
                    return Err(InteractError::Cancelled {
                        reason: format!("user dismissed text prompt `{}`", spec.id),
                    });
                }
                HostUiResponse::OptionSelected { .. } | HostUiResponse::Acknowledged { .. } => {
                    return Err(InteractError::HostUiProtocolViolation {
                        reason: format!(
                            "unexpected HostUiResponse variant for PromptInput `{}`",
                            spec.id
                        ),
                    });
                }
            }
        }

        Err(InteractError::InvalidInput {
            field: "text.answer",
            reason: last_error.unwrap_or_else(|| "exceeded validation retry limit".to_owned()),
        })
    }

    pub(super) async fn ask_confirm(
        &mut self,
        spec: &ConfirmFieldSpec,
        context_prefix: Option<&str>,
    ) -> Result<AskAnswer, InteractError> {
        let yes_base = sanitize_single_line(
            spec.confirm_label
                .as_deref()
                .unwrap_or(DEFAULT_CONFIRM_YES_LABEL),
        );
        let no_base = sanitize_single_line(
            spec.cancel_label
                .as_deref()
                .unwrap_or(DEFAULT_CONFIRM_NO_LABEL),
        );
        let yes_display = if spec.default_value == Some(true) {
            format!("{yes_base} (default)")
        } else {
            yes_base.clone()
        };
        let no_display = if spec.default_value == Some(false) {
            format!("{no_base} (default)")
        } else {
            no_base.clone()
        };

        let request_id = self.next_request_id()?;
        let response = self
            .dispatch(HostUiRequest::SelectOption {
                request_id: request_id.as_str().to_owned(),
                prompt: compose_prompt(context_prefix, &spec.prompt),
                options: vec![yes_display.clone(), no_display.clone()],
            })
            .await?;

        match response {
            HostUiResponse::OptionSelected { index: 0, .. } => Ok(AskAnswer::Confirm {
                confirmed: true,
                label: yes_base,
            }),
            HostUiResponse::OptionSelected { index: 1, .. } => Ok(AskAnswer::Confirm {
                confirmed: false,
                label: no_base,
            }),
            HostUiResponse::OptionSelected { index, .. } => {
                Err(InteractError::HostUiProtocolViolation {
                    reason: format!("confirm option index {index} out of bounds (expected 0 or 1)"),
                })
            }
            HostUiResponse::InputProvided { value, .. } => {
                validate_input_provided_raw("confirm.answer", &value)?;
                let (selected_text, _note) = split_option_note(value.trim());
                if selected_text == yes_display || selected_text.eq_ignore_ascii_case(&yes_base) {
                    Ok(AskAnswer::Confirm {
                        confirmed: true,
                        label: yes_base,
                    })
                } else if selected_text == no_display
                    || selected_text.eq_ignore_ascii_case(&no_base)
                {
                    Ok(AskAnswer::Confirm {
                        confirmed: false,
                        label: no_base,
                    })
                } else {
                    let preview = preview_for_error(selected_text);
                    Err(InteractError::HostUiProtocolViolation {
                        reason: format!(
                            "unrecognized confirm selection `{preview}` for `{}`",
                            spec.id
                        ),
                    })
                }
            }
            HostUiResponse::Dismissed { .. } => Err(InteractError::Cancelled {
                reason: format!("user dismissed confirm prompt `{}`", spec.id),
            }),
            HostUiResponse::Acknowledged { .. } => Err(InteractError::HostUiProtocolViolation {
                reason: format!(
                    "unexpected Acknowledged response for confirm prompt `{}`",
                    spec.id
                ),
            }),
        }
    }

    pub(super) async fn ask_select(
        &mut self,
        spec: &SelectFieldSpec,
        context_prefix: Option<&str>,
    ) -> Result<AskAnswer, InteractError> {
        let display_labels: Vec<String> = spec
            .choices
            .iter()
            .map(|choice| format_choice_display(choice, spec.default_value.as_deref()))
            .collect();
        let mut options = display_labels.clone();
        if spec.allow_other {
            options.push(OTHER_OPTION_LABEL.to_owned());
        }

        let prompt_text = compose_prompt(context_prefix, &spec.prompt);
        let request_id = self.next_request_id()?;
        let response = self
            .dispatch(HostUiRequest::SelectOption {
                request_id: request_id.as_str().to_owned(),
                prompt: prompt_text.clone(),
                options,
            })
            .await?;

        match response {
            HostUiResponse::OptionSelected { index, .. } => {
                if let Some(choice) = spec.choices.get(index) {
                    return Ok(AskAnswer::Select {
                        value: choice.value.clone(),
                        label: sanitize_single_line(&choice.label),
                        custom: false,
                        note: None,
                    });
                }
                if spec.allow_other && index == spec.choices.len() {
                    let custom_text = self
                        .prompt_custom_other(&spec.id, &prompt_text, spec.required)
                        .await?;
                    return Ok(AskAnswer::Select {
                        label: sanitize_single_line(&custom_text),
                        value: custom_text,
                        custom: true,
                        note: None,
                    });
                }
                Err(InteractError::HostUiProtocolViolation {
                    reason: format!(
                        "select option index {index} out of bounds for `{}`",
                        spec.id
                    ),
                })
            }
            HostUiResponse::InputProvided { value, .. } => {
                validate_input_provided_raw("select.answer", &value)?;
                let trimmed = value.trim();
                let (selected_token, note) = split_option_note(trimmed);
                if spec.allow_other && selected_token == OTHER_OPTION_LABEL {
                    let custom_text = self
                        .prompt_custom_other(&spec.id, &prompt_text, spec.required)
                        .await?;
                    return Ok(AskAnswer::Select {
                        label: sanitize_single_line(&custom_text),
                        value: custom_text,
                        custom: true,
                        note,
                    });
                }
                if let Some(idx) =
                    match_choice_token(&spec.choices, &display_labels, selected_token)
                {
                    if let Some(choice) = spec.choices.get(idx) {
                        return Ok(AskAnswer::Select {
                            value: choice.value.clone(),
                            label: sanitize_single_line(&choice.label),
                            custom: false,
                            note,
                        });
                    }
                }
                let preview = preview_for_error(trimmed);
                Err(InteractError::HostUiProtocolViolation {
                    reason: format!(
                        "select response `{preview}` did not match any declared choice for `{}`",
                        spec.id
                    ),
                })
            }
            HostUiResponse::Dismissed { .. } => Err(InteractError::Cancelled {
                reason: format!("user dismissed select prompt `{}`", spec.id),
            }),
            HostUiResponse::Acknowledged { .. } => Err(InteractError::HostUiProtocolViolation {
                reason: format!(
                    "unexpected Acknowledged response for select prompt `{}`",
                    spec.id
                ),
            }),
        }
    }

    pub(super) async fn ask_multi_select(
        &mut self,
        spec: &MultiSelectFieldSpec,
        context_prefix: Option<&str>,
    ) -> Result<AskAnswer, InteractError> {
        let base_labels: Vec<String> = spec
            .choices
            .iter()
            .map(|choice| format_choice_display(choice, None))
            .collect();
        let min_sel = spec.min_selections.unwrap_or(0);
        let max_sel = spec.max_selections.unwrap_or(
            spec.choices
                .len()
                .saturating_add(usize::from(spec.allow_other)),
        );

        let mut selected: BTreeSet<usize> = spec
            .choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| spec.default_values.iter().any(|val| val == &choice.value))
            .map(|(index, _)| index)
            .collect();
        let mut custom_other: Option<String> = None;
        let prompt_base = compose_prompt(context_prefix, &spec.prompt);

        for _iteration in 0..self.max_multi_select_toggles {
            let selected_count = selected
                .len()
                .saturating_add(usize::from(custom_other.is_some()));
            let can_finish = selected_count >= min_sel && selected_count <= max_sel;

            let mut options = Vec::with_capacity(spec.choices.len().saturating_add(2));
            for (index, label) in base_labels.iter().enumerate() {
                let marker = if selected.contains(&index) {
                    "[x]"
                } else {
                    "[ ]"
                };
                options.push(format!("{marker} {label}"));
            }
            let other_row_index = if spec.allow_other {
                let idx = options.len();
                let marker = if custom_other.is_some() { "[x]" } else { "[ ]" };
                options.push(format!("{marker} {OTHER_OPTION_LABEL}"));
                Some(idx)
            } else {
                None
            };
            let done_row_index = if can_finish {
                let idx = options.len();
                options.push(DONE_SELECTING_LABEL.to_owned());
                Some(idx)
            } else {
                None
            };

            let prompt_text = format!("{prompt_base} ({selected_count} selected)");
            let request_id = self.next_request_id()?;
            let response = self
                .dispatch(HostUiRequest::SelectOption {
                    request_id: request_id.as_str().to_owned(),
                    prompt: prompt_text,
                    options,
                })
                .await?;

            match response {
                HostUiResponse::InputProvided { value, .. } => {
                    return self
                        .resolve_multi_select_input_provided(
                            spec,
                            &base_labels,
                            &prompt_base,
                            &value,
                            custom_other.as_deref(),
                        )
                        .await;
                }
                HostUiResponse::OptionSelected { index, .. } => {
                    if Some(index) == done_row_index {
                        return Ok(build_multi_select_answer(
                            spec,
                            &selected,
                            custom_other,
                            Vec::new(),
                        ));
                    }
                    if Some(index) == other_row_index {
                        if custom_other.is_some() {
                            custom_other = None;
                        } else if selected_count < max_sel {
                            let custom_text = self
                                .prompt_custom_other(&spec.id, &prompt_base, true)
                                .await?;
                            custom_other = Some(custom_text);
                        }
                        continue;
                    }
                    if index < spec.choices.len() {
                        if !selected.remove(&index) && selected_count < max_sel {
                            selected.insert(index);
                        }
                        continue;
                    }
                    return Err(InteractError::HostUiProtocolViolation {
                        reason: format!(
                            "multi_select option index {index} out of bounds for `{}`",
                            spec.id
                        ),
                    });
                }
                HostUiResponse::Dismissed { .. } => {
                    return Err(InteractError::Cancelled {
                        reason: format!("user dismissed multi_select prompt `{}`", spec.id),
                    });
                }
                HostUiResponse::Acknowledged { .. } => {
                    return Err(InteractError::HostUiProtocolViolation {
                        reason: format!(
                            "unexpected Acknowledged response for multi_select prompt `{}`",
                            spec.id
                        ),
                    });
                }
            }
        }

        Err(InteractError::LimitExceeded {
            field: "multi_select.toggles",
            max: self.max_multi_select_toggles,
            actual: self.max_multi_select_toggles.saturating_add(1),
        })
    }

    async fn prompt_custom_other(
        &mut self,
        field_id: &AskFieldId,
        prompt_text: &str,
        required: bool,
    ) -> Result<String, InteractError> {
        let request_id = self.next_request_id()?;
        let response = self
            .dispatch(HostUiRequest::PromptInput {
                request_id: request_id.as_str().to_owned(),
                prompt: format!("{prompt_text}\nSpecify custom answer:"),
                placeholder: Some("Enter custom value".to_owned()),
            })
            .await?;

        match response {
            HostUiResponse::InputProvided { value, .. } => {
                validate_input_provided_raw("other.answer", &value)?;
                let trimmed = value.trim().to_owned();
                if required && sanitize_terminal_text(&trimmed).trim().is_empty() {
                    return Err(InteractError::InvalidInput {
                        field: "other.answer",
                        reason: format!("custom answer for `{field_id}` must not be empty"),
                    });
                }
                Ok(trimmed)
            }
            HostUiResponse::Dismissed { .. } => Err(InteractError::Cancelled {
                reason: format!("user dismissed custom answer prompt for `{field_id}`"),
            }),
            HostUiResponse::OptionSelected { .. } | HostUiResponse::Acknowledged { .. } => {
                Err(InteractError::HostUiProtocolViolation {
                    reason: format!(
                        "unexpected HostUiResponse variant for custom answer prompt `{field_id}`"
                    ),
                })
            }
        }
    }

    async fn resolve_multi_select_input_provided(
        &mut self,
        spec: &MultiSelectFieldSpec,
        base_labels: &[String],
        prompt_base: &str,
        raw_value: &str,
        existing_custom_other: Option<&str>,
    ) -> Result<AskAnswer, InteractError> {
        let min_sel = spec.min_selections.unwrap_or(0);
        let max_sel = spec.max_selections.unwrap_or(
            spec.choices
                .len()
                .saturating_add(usize::from(spec.allow_other)),
        );
        validate_input_provided_raw("multi_select.answer", raw_value)?;
        let trimmed = raw_value.trim();
        let raw_items: Vec<String> = if trimmed.is_empty() {
            Vec::new()
        } else if trimmed.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) {
                parsed
            } else if match_choice_token(&spec.choices, base_labels, trimmed).is_none()
                && matches!(
                    serde_json::from_str::<serde_json::Value>(trimmed),
                    Ok(serde_json::Value::Array(_))
                )
            {
                return Err(InteractError::HostUiProtocolViolation {
                    reason: format!(
                        "malformed JSON array in multi_select response for `{}`: expected array of strings",
                        spec.id
                    ),
                });
            } else {
                split_multi_select_tokens(trimmed, &spec.choices, base_labels, spec.allow_other)
            }
        } else {
            split_multi_select_tokens(trimmed, &spec.choices, base_labels, spec.allow_other)
        };

        let mut selected = BTreeSet::new();
        let mut notes = Vec::new();
        let mut custom_other: Option<String> = None;
        let mut needs_custom_other_prompt = false;
        let mut other_note: Option<String> = None;

        for raw_item in raw_items {
            if raw_item.bytes().any(|byte| byte == 0) {
                return Err(InteractError::InvalidInput {
                    field: "multi_select.answer",
                    reason: "answer must not contain NUL bytes".to_owned(),
                });
            }
            let (base_token, maybe_note) = split_option_note(raw_item.trim());
            let is_checked_prefix =
                base_token.starts_with("[x] ") || base_token.starts_with("[X] ");
            let clean_token = strip_checkbox_prefix(base_token).trim();
            if clean_token.is_empty() || clean_token == DONE_SELECTING_LABEL {
                continue;
            }
            if let Some(idx) = match_choice_token(&spec.choices, base_labels, base_token) {
                selected.insert(idx);
                if let Some(note_text) = maybe_note {
                    if let Some(choice) = spec.choices.get(idx) {
                        notes.push(OptionNote {
                            choice: choice.value.clone(),
                            note: note_text,
                        });
                    }
                }
            } else if spec.allow_other && clean_token == OTHER_OPTION_LABEL {
                if is_checked_prefix {
                    if let Some(existing) = existing_custom_other {
                        if custom_other.is_none() && !needs_custom_other_prompt {
                            custom_other = Some(existing.to_owned());
                            if let Some(note_text) = maybe_note {
                                notes.push(OptionNote {
                                    choice: existing.to_owned(),
                                    note: note_text,
                                });
                            }
                            continue;
                        }
                    }
                }
                if custom_other.is_some() {
                    let preview = preview_for_error(clean_token);
                    return Err(InteractError::HostUiProtocolViolation {
                        reason: format!(
                            "conflicting multi_select custom item `{preview}` for `{}`",
                            spec.id
                        ),
                    });
                }
                needs_custom_other_prompt = true;
                if let Some(note_text) = maybe_note {
                    other_note = Some(note_text);
                }
            } else if spec.allow_other && custom_other.is_none() && !needs_custom_other_prompt {
                if sanitize_terminal_text(clean_token).trim().is_empty() {
                    return Err(InteractError::InvalidInput {
                        field: "multi_select.answer",
                        reason: format!("custom answer for `{}` must not be empty", spec.id),
                    });
                }
                custom_other = Some(clean_token.to_owned());
                if let Some(note_text) = maybe_note {
                    notes.push(OptionNote {
                        choice: clean_token.to_owned(),
                        note: note_text,
                    });
                }
            } else {
                let preview = preview_for_error(clean_token);
                return Err(InteractError::HostUiProtocolViolation {
                    reason: format!(
                        "unrecognized multi_select item `{preview}` for `{}`",
                        spec.id
                    ),
                });
            }
        }

        let total_selected = selected.len().saturating_add(usize::from(
            custom_other.is_some() || needs_custom_other_prompt,
        ));
        if total_selected < min_sel {
            return Err(InteractError::InvalidInput {
                field: "multi_select.answer",
                reason: format!(
                    "expected at least {min_sel} selections for `{}`, got {total_selected}",
                    spec.id
                ),
            });
        }
        if total_selected > max_sel {
            return Err(InteractError::InvalidInput {
                field: "multi_select.answer",
                reason: format!(
                    "expected at most {max_sel} selections for `{}`, got {total_selected}",
                    spec.id
                ),
            });
        }

        if needs_custom_other_prompt {
            let custom_text = self
                .prompt_custom_other(&spec.id, prompt_base, true)
                .await?;
            if let Some(note_text) = other_note {
                notes.push(OptionNote {
                    choice: custom_text.clone(),
                    note: note_text,
                });
            }
            custom_other = Some(custom_text);
        }

        Ok(build_multi_select_answer(
            spec,
            &selected,
            custom_other,
            notes,
        ))
    }
}

pub(super) fn format_field_context(
    title: Option<&str>,
    description: Option<&str>,
    field_index: usize,
    total_fields: usize,
) -> Option<String> {
    let title = title?;
    let clean_title = sanitize_single_line(title);
    let step_num = field_index.saturating_add(1);
    let mut header = format!("[{step_num}/{total_fields}] {clean_title}");
    if let Some(desc) = description {
        let clean_desc = sanitize_terminal_text(desc);
        let trimmed_desc = clean_desc.trim();
        if !trimmed_desc.is_empty() {
            header.push('\n');
            header.push_str(trimmed_desc);
        }
    }
    Some(header)
}

pub(super) fn format_ask_result_text(result: &AskResult) -> String {
    let mut lines = Vec::new();
    if let Some(title) = &result.title {
        lines.push(format!(
            "User answered form \"{}\":",
            sanitize_single_line(title)
        ));
    } else {
        lines.push("User answered:".to_owned());
    }
    for (field_id, answer) in &result.answers {
        match answer {
            AskAnswer::Text { value } => {
                lines.push(format!("- {field_id}: {}", sanitize_single_line(value)));
            }
            AskAnswer::Select {
                value,
                label,
                custom,
                note,
            } => {
                let safe_value = sanitize_single_line(value);
                let safe_label = sanitize_single_line(label);
                let custom_tag = if *custom { " [custom]" } else { "" };
                let note_tag = note.as_deref().map_or_else(String::new, |text| {
                    let safe_note = sanitize_single_line(text);
                    if safe_note.is_empty() {
                        String::new()
                    } else {
                        format!(" (note: {safe_note})")
                    }
                });
                lines.push(format!(
                    "- {field_id}: {safe_value} ({safe_label}){custom_tag}{note_tag}"
                ));
            }
            AskAnswer::MultiSelect {
                values,
                custom,
                notes,
                ..
            } => {
                let mut entries: Vec<String> =
                    values.iter().map(|val| sanitize_single_line(val)).collect();
                if let Some(other) = custom {
                    entries.push(format!("{} [custom]", sanitize_single_line(other)));
                }
                let joined = if entries.is_empty() {
                    "(none)".to_owned()
                } else {
                    entries.join(", ")
                };
                lines.push(format!("- {field_id}: [{joined}]"));
                for note in notes {
                    lines.push(format!(
                        "  note ({}): {}",
                        sanitize_single_line(&note.choice),
                        sanitize_single_line(&note.note)
                    ));
                }
            }
            AskAnswer::Confirm { confirmed, label } => {
                lines.push(format!(
                    "- {field_id}: {confirmed} ({})",
                    sanitize_single_line(label)
                ));
            }
        }
    }
    lines.join("\n")
}

fn validate_text_answer(spec: &TextFieldSpec, value: &str) -> Result<(), String> {
    if value.len() > MAX_ASK_ANSWER_BYTES {
        return Err(format!(
            "answer exceeds maximum {MAX_ASK_ANSWER_BYTES} bytes"
        ));
    }
    if value.bytes().any(|byte| byte == 0) {
        return Err("answer must not contain NUL bytes".to_owned());
    }
    if spec.required && sanitize_terminal_text(value).trim().is_empty() {
        return Err("a non-empty answer is required".to_owned());
    }
    let char_count = value.chars().count();
    if let Some(min_len) = spec.min_length {
        if char_count < min_len {
            return Err(format!(
                "answer must be at least {min_len} characters (got {char_count})"
            ));
        }
    }
    if let Some(max_len) = spec.max_length {
        if char_count > max_len {
            return Err(format!(
                "answer must be at most {max_len} characters (got {char_count})"
            ));
        }
    }
    Ok(())
}

fn compose_prompt(context_prefix: Option<&str>, prompt: &str) -> String {
    let clean_prompt = sanitize_terminal_text(prompt);
    match context_prefix {
        Some(prefix) if !prefix.is_empty() => format!("{prefix}\n\n{clean_prompt}"),
        _ => clean_prompt,
    }
}

fn format_choice_display(choice: &AskChoice, default_value: Option<&str>) -> String {
    let label = sanitize_single_line(&choice.label);
    let mut display = match &choice.description {
        Some(description) => {
            let clean_desc = sanitize_single_line(description);
            if clean_desc.is_empty() {
                label
            } else {
                format!("{label} — {clean_desc}")
            }
        }
        None => label,
    };
    if default_value == Some(choice.value.as_str()) {
        display.push_str(" (default)");
    }
    display
}

fn strip_checkbox_prefix(token: &str) -> &str {
    token
        .strip_prefix("[x] ")
        .or_else(|| token.strip_prefix("[X] "))
        .or_else(|| token.strip_prefix("[ ] "))
        .unwrap_or(token)
}

fn split_option_note(raw: &str) -> (&str, Option<String>) {
    const NOTE_PREFIX: &str = " (note: ";
    if let Some(without_close) = raw.strip_suffix(')') {
        if let Some(pos) = without_close.rfind(NOTE_PREFIX) {
            if let (Some(base), Some(note_part)) = (
                without_close.get(..pos),
                without_close.get(pos.saturating_add(NOTE_PREFIX.len())..),
            ) {
                let clean_note = sanitize_single_line(note_part);
                if !clean_note.is_empty() {
                    return (base.trim(), Some(clean_note));
                }
            }
        }
    }
    (raw.trim(), None)
}

fn validate_input_provided_raw(field: &'static str, value: &str) -> Result<(), InteractError> {
    if value.len() > MAX_ASK_ANSWER_BYTES {
        return Err(InteractError::LimitExceeded {
            field,
            max: MAX_ASK_ANSWER_BYTES,
            actual: value.len(),
        });
    }
    if value.bytes().any(|byte| byte == 0) {
        return Err(InteractError::InvalidInput {
            field,
            reason: "answer must not contain NUL bytes".to_owned(),
        });
    }
    Ok(())
}

fn preview_for_error(raw: &str) -> String {
    const MAX_ERROR_PREVIEW_BYTES: usize = 128;
    truncate_utf8_bytes(&sanitize_single_line(raw), MAX_ERROR_PREVIEW_BYTES)
}

fn match_choice_token(
    choices: &[AskChoice],
    display_labels: &[String],
    token: &str,
) -> Option<usize> {
    let raw_trimmed = token.trim();
    let stripped = strip_checkbox_prefix(raw_trimmed).trim();
    for candidate in [raw_trimmed, stripped] {
        for (index, display) in display_labels.iter().enumerate() {
            if candidate == display.as_str() {
                return Some(index);
            }
        }
        for (index, choice) in choices.iter().enumerate() {
            let clean_label = sanitize_single_line(&choice.label);
            if candidate == choice.value || candidate == clean_label {
                return Some(index);
            }
        }
    }
    None
}

fn is_known_multi_select_token(
    choices: &[AskChoice],
    base_labels: &[String],
    allow_other: bool,
    token: &str,
) -> bool {
    if match_choice_token(choices, base_labels, token).is_some() {
        return true;
    }
    let stripped = strip_checkbox_prefix(token.trim()).trim();
    stripped == DONE_SELECTING_LABEL || (allow_other && stripped == OTHER_OPTION_LABEL)
}

fn split_multi_select_tokens(
    trimmed: &str,
    choices: &[AskChoice],
    base_labels: &[String],
    allow_other: bool,
) -> Vec<String> {
    let raw_parts: Vec<&str> = trimmed.split(", ").collect();
    let mut combined = Vec::new();
    let mut index = 0usize;
    while index < raw_parts.len() {
        let mut matched_span = None;
        let max_end = raw_parts.len().min(index.saturating_add(4));
        for end in (index.saturating_add(1)..=max_end).rev() {
            if let Some(slice) = raw_parts.get(index..end) {
                let candidate = slice.join(", ");
                let (base_token, _) = split_option_note(candidate.trim());
                if is_known_multi_select_token(choices, base_labels, allow_other, base_token) {
                    matched_span = Some((end, candidate));
                    break;
                }
            }
        }
        if let Some((end, candidate)) = matched_span {
            combined.push(candidate);
            index = end;
        } else {
            if let Some(part) = raw_parts.get(index) {
                combined.push((*part).to_owned());
            }
            index = index.saturating_add(1);
        }
    }
    combined
}

fn build_multi_select_answer(
    spec: &MultiSelectFieldSpec,
    selected: &BTreeSet<usize>,
    custom_other: Option<String>,
    notes: Vec<OptionNote>,
) -> AskAnswer {
    let mut values = Vec::with_capacity(selected.len());
    let mut labels = Vec::with_capacity(selected.len());
    for &idx in selected {
        if let Some(choice) = spec.choices.get(idx) {
            values.push(choice.value.clone());
            labels.push(sanitize_single_line(&choice.label));
        }
    }
    AskAnswer::MultiSelect {
        values,
        labels,
        custom: custom_other,
        notes,
    }
}
