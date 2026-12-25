//! Fail-closed validation and JSON Schema generation for [`crate::AskTool`].

use std::collections::BTreeSet;

use oms_sdk::sanitize_terminal_text;
use serde_json::{Value, json};

use crate::{
    ask::schema::{
        AskChoice, AskField, ConfirmFieldSpec, DEFAULT_CONFIRM_NO_LABEL, DEFAULT_CONFIRM_YES_LABEL,
        MAX_ASK_ANSWER_BYTES, MAX_ASK_CHOICE_DESCRIPTION_BYTES, MAX_ASK_CHOICE_LABEL_BYTES,
        MAX_ASK_CHOICE_VALUE_BYTES, MAX_ASK_CHOICES, MAX_ASK_FIELD_ID_BYTES, MAX_ASK_FIELDS,
        MAX_ASK_PLACEHOLDER_BYTES, MAX_ASK_PROMPT_BYTES, MAX_ASK_TIMEOUT_MS, MIN_ASK_TIMEOUT_MS,
        MultiSelectFieldSpec, SelectFieldSpec, TextFieldSpec,
    },
    error::InteractError,
    redaction::sanitize_single_line,
};

/// JSON Schema advertised in [`crate::AskTool`]'s [`oms_contracts::ToolDescriptor`].
pub fn ask_input_schema_json() -> Value {
    let choice_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["value", "label"],
        "properties": {
            "value": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_CHOICE_VALUE_BYTES },
            "label": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_CHOICE_LABEL_BYTES },
            "description": { "type": "string", "maxLength": MAX_ASK_CHOICE_DESCRIPTION_BYTES }
        }
    });
    json!({
        "type": "object",
        "required": ["kind"],
        "properties": {
            "kind": {
                "type": "string",
                "enum": ["text", "select", "multi_select", "confirm", "form"]
            },
            "id": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_FIELD_ID_BYTES },
            "prompt": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_PROMPT_BYTES },
            "title": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_PROMPT_BYTES },
            "description": { "type": "string", "maxLength": MAX_ASK_PROMPT_BYTES },
            "placeholder": { "type": "string", "maxLength": MAX_ASK_PLACEHOLDER_BYTES },
            "default_value": {},
            "default_values": { "type": "array", "items": { "type": "string" }, "maxItems": MAX_ASK_CHOICES },
            "required": { "type": "boolean" },
            "min_length": { "type": "integer", "minimum": 0, "maximum": MAX_ASK_ANSWER_BYTES },
            "max_length": { "type": "integer", "minimum": 1, "maximum": MAX_ASK_ANSWER_BYTES },
            "choices": { "type": "array", "minItems": 1, "maxItems": MAX_ASK_CHOICES, "items": choice_schema },
            "allow_other": { "type": "boolean" },
            "min_selections": { "type": "integer", "minimum": 0, "maximum": MAX_ASK_CHOICES },
            "max_selections": { "type": "integer", "minimum": 1, "maximum": MAX_ASK_CHOICES },
            "confirm_label": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_CHOICE_LABEL_BYTES },
            "cancel_label": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_CHOICE_LABEL_BYTES },
            "fields": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_ASK_FIELDS,
                "items": {
                    "type": "object",
                    "required": ["kind", "id", "prompt"],
                    "properties": {
                        "kind": { "type": "string", "enum": ["text", "select", "multi_select", "confirm"] },
                        "id": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_FIELD_ID_BYTES },
                        "prompt": { "type": "string", "minLength": 1, "maxLength": MAX_ASK_PROMPT_BYTES }
                    }
                }
            },
            "timeout_ms": { "type": "integer", "minimum": MIN_ASK_TIMEOUT_MS, "maximum": MAX_ASK_TIMEOUT_MS }
        }
    })
}

pub(super) fn validate_choice(choice: &AskChoice) -> Result<(), InteractError> {
    validate_non_blank_text("choice.value", &choice.value, MAX_ASK_CHOICE_VALUE_BYTES)?;
    validate_non_blank_text("choice.label", &choice.label, MAX_ASK_CHOICE_LABEL_BYTES)?;
    if let Some(description) = &choice.description {
        validate_optional_text(
            "choice.description",
            description,
            MAX_ASK_CHOICE_DESCRIPTION_BYTES,
        )?;
    }
    Ok(())
}

pub(super) fn validate_field(field: &AskField) -> Result<(), InteractError> {
    match field {
        AskField::Text(spec) => validate_text_spec(spec),
        AskField::Select(spec) => validate_select_spec(spec),
        AskField::MultiSelect(spec) => validate_multi_select_spec(spec),
        AskField::Confirm(spec) => validate_confirm_spec(spec),
    }
}

pub(super) fn validate_non_blank_text(
    field: &'static str,
    text: &str,
    max_bytes: usize,
) -> Result<(), InteractError> {
    validate_optional_text(field, text, max_bytes)?;
    let sanitized = sanitize_terminal_text(text);
    if sanitized.trim().is_empty() {
        return Err(InteractError::InvalidInput {
            field,
            reason: "must not be empty or whitespace-only".to_owned(),
        });
    }
    Ok(())
}

pub(super) fn validate_optional_text(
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

fn validate_text_spec(spec: &TextFieldSpec) -> Result<(), InteractError> {
    validate_non_blank_text("text.prompt", &spec.prompt, MAX_ASK_PROMPT_BYTES)?;
    if let Some(placeholder) = &spec.placeholder {
        validate_optional_text("text.placeholder", placeholder, MAX_ASK_PLACEHOLDER_BYTES)?;
    }
    if let Some(default_val) = &spec.default_value {
        validate_optional_text("text.default_value", default_val, MAX_ASK_ANSWER_BYTES)?;
    }
    if let Some(min_len) = spec.min_length {
        if min_len > MAX_ASK_ANSWER_BYTES {
            return Err(InteractError::LimitExceeded {
                field: "text.min_length",
                max: MAX_ASK_ANSWER_BYTES,
                actual: min_len,
            });
        }
    }
    if let Some(max_len) = spec.max_length {
        if max_len == 0 {
            return Err(InteractError::InvalidInput {
                field: "text.max_length",
                reason: "max_length must be at least 1".to_owned(),
            });
        }
        if max_len > MAX_ASK_ANSWER_BYTES {
            return Err(InteractError::LimitExceeded {
                field: "text.max_length",
                max: MAX_ASK_ANSWER_BYTES,
                actual: max_len,
            });
        }
        if let Some(min_len) = spec.min_length {
            if min_len > max_len {
                return Err(InteractError::InvalidInput {
                    field: "text.min_length",
                    reason: format!("min_length ({min_len}) exceeds max_length ({max_len})"),
                });
            }
        }
    }
    Ok(())
}

fn validate_select_spec(spec: &SelectFieldSpec) -> Result<(), InteractError> {
    validate_non_blank_text("select.prompt", &spec.prompt, MAX_ASK_PROMPT_BYTES)?;
    let choice_values = validate_choice_list("select.choices", &spec.choices)?;
    if let Some(default_val) = &spec.default_value {
        if !choice_values.contains(default_val.as_str()) {
            return Err(InteractError::InvalidInput {
                field: "select.default_value",
                reason: format!(
                    "default_value `{default_val}` does not match any declared choice value"
                ),
            });
        }
    }
    Ok(())
}

fn validate_multi_select_spec(spec: &MultiSelectFieldSpec) -> Result<(), InteractError> {
    validate_non_blank_text("multi_select.prompt", &spec.prompt, MAX_ASK_PROMPT_BYTES)?;
    let choice_values = validate_choice_list("multi_select.choices", &spec.choices)?;
    let max_possible = spec
        .choices
        .len()
        .checked_add(usize::from(spec.allow_other))
        .ok_or(InteractError::LimitExceeded {
            field: "multi_select.choices",
            max: MAX_ASK_CHOICES,
            actual: usize::MAX,
        })?;

    let mut seen_defaults = BTreeSet::new();
    for default_val in &spec.default_values {
        if !choice_values.contains(default_val.as_str()) {
            return Err(InteractError::InvalidInput {
                field: "multi_select.default_values",
                reason: format!(
                    "default value `{default_val}` does not match any declared choice value"
                ),
            });
        }
        if !seen_defaults.insert(default_val.as_str()) {
            return Err(InteractError::DuplicateId {
                entity: "multi_select default_value",
                id: default_val.clone(),
            });
        }
    }

    if let Some(min_sel) = spec.min_selections {
        if min_sel > max_possible {
            return Err(InteractError::InvalidInput {
                field: "multi_select.min_selections",
                reason: format!(
                    "min_selections ({min_sel}) exceeds selectable options ({max_possible})"
                ),
            });
        }
    }
    if let Some(max_sel) = spec.max_selections {
        if max_sel == 0 {
            return Err(InteractError::InvalidInput {
                field: "multi_select.max_selections",
                reason: "max_selections must be at least 1".to_owned(),
            });
        }
        if max_sel > max_possible {
            return Err(InteractError::InvalidInput {
                field: "multi_select.max_selections",
                reason: format!(
                    "max_selections ({max_sel}) exceeds selectable options ({max_possible})"
                ),
            });
        }
        if let Some(min_sel) = spec.min_selections {
            if min_sel > max_sel {
                return Err(InteractError::InvalidInput {
                    field: "multi_select.min_selections",
                    reason: format!(
                        "min_selections ({min_sel}) exceeds max_selections ({max_sel})"
                    ),
                });
            }
        }
    }
    Ok(())
}

fn validate_confirm_spec(spec: &ConfirmFieldSpec) -> Result<(), InteractError> {
    validate_non_blank_text("confirm.prompt", &spec.prompt, MAX_ASK_PROMPT_BYTES)?;
    let yes_label = match &spec.confirm_label {
        Some(label) => {
            validate_non_blank_text("confirm.confirm_label", label, MAX_ASK_CHOICE_LABEL_BYTES)?;
            sanitize_single_line(label)
        }
        None => DEFAULT_CONFIRM_YES_LABEL.to_owned(),
    };
    let no_label = match &spec.cancel_label {
        Some(label) => {
            validate_non_blank_text("confirm.cancel_label", label, MAX_ASK_CHOICE_LABEL_BYTES)?;
            sanitize_single_line(label)
        }
        None => DEFAULT_CONFIRM_NO_LABEL.to_owned(),
    };
    if yes_label.trim().eq_ignore_ascii_case(no_label.trim()) {
        return Err(InteractError::InvalidInput {
            field: "confirm.cancel_label",
            reason: "confirm_label and cancel_label must be distinct".to_owned(),
        });
    }
    Ok(())
}

fn validate_choice_list<'choices>(
    field: &'static str,
    choices: &'choices [AskChoice],
) -> Result<BTreeSet<&'choices str>, InteractError> {
    if choices.is_empty() {
        return Err(InteractError::InvalidInput {
            field,
            reason: "choices must contain at least one option".to_owned(),
        });
    }
    if choices.len() > MAX_ASK_CHOICES {
        return Err(InteractError::LimitExceeded {
            field,
            max: MAX_ASK_CHOICES,
            actual: choices.len(),
        });
    }
    let mut values = BTreeSet::new();
    for choice in choices {
        validate_choice(choice)?;
        if !values.insert(choice.value.as_str()) {
            return Err(InteractError::DuplicateId {
                entity: "choice value",
                id: choice.value.clone(),
            });
        }
    }
    Ok(values)
}
