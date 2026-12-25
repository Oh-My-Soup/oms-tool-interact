//! Strict schema, typed identifiers, bounds (`CS-37`), and result DTOs for [`crate::AskTool`].

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use oms_contracts::{LogicalCallId, SessionId};
use serde::{Deserialize, Deserializer, Serialize, de};

use super::validate::{
    validate_choice, validate_field, validate_non_blank_text, validate_optional_text,
};
use crate::error::InteractError;

/// Maximum number of fields permitted in a single `ask` form (`CS-37`).
pub const MAX_ASK_FIELDS: usize = 16;

/// Maximum number of choices permitted in a `select` or `multi_select` question (`CS-37`).
pub const MAX_ASK_CHOICES: usize = 32;

/// Maximum UTF-8 byte length of an [`AskFieldId`] (`CS-37`).
pub const MAX_ASK_FIELD_ID_BYTES: usize = 64;

/// Maximum UTF-8 byte length of a prompt, form title, or form description (`CS-37`).
pub const MAX_ASK_PROMPT_BYTES: usize = 4 * 1024;

/// Maximum UTF-8 byte length of a choice label (`CS-37`).
pub const MAX_ASK_CHOICE_LABEL_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a choice value (`CS-37`).
pub const MAX_ASK_CHOICE_VALUE_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a choice description (`CS-37`).
pub const MAX_ASK_CHOICE_DESCRIPTION_BYTES: usize = 512;

/// Maximum UTF-8 byte length of a text placeholder (`CS-37`).
pub const MAX_ASK_PLACEHOLDER_BYTES: usize = 256;

/// Maximum UTF-8 byte length accepted for a user-supplied text answer (`CS-37`).
pub const MAX_ASK_ANSWER_BYTES: usize = 16 * 1024;

/// Maximum re-ask validation attempts for an invalid text answer (`CS-37`).
pub const MAX_ASK_TEXT_RETRIES: usize = 5;

/// Maximum interactive toggle iterations for a single `multi_select` field (`CS-37`).
pub const MAX_ASK_MULTI_SELECT_TOGGLES: usize = 64;

/// Default interactive timeout in milliseconds (5 minutes).
pub const DEFAULT_ASK_TIMEOUT_MS: u64 = 300_000;

/// Minimum allowed interactive timeout in milliseconds.
pub const MIN_ASK_TIMEOUT_MS: u64 = 100;

/// Maximum allowed interactive timeout in milliseconds (15 minutes).
pub const MAX_ASK_TIMEOUT_MS: u64 = 900_000;

/// Default confirm button label for `confirm` questions.
pub const DEFAULT_CONFIRM_YES_LABEL: &str = "Yes";

/// Default cancel button label for `confirm` questions.
pub const DEFAULT_CONFIRM_NO_LABEL: &str = "No";

/// Validated bounded field identifier for an `ask` question or form field (`CS-27`).
///
/// Must be non-empty, at most [`MAX_ASK_FIELD_ID_BYTES`] bytes, start with an ASCII
/// alphanumeric character, and contain only ASCII alphanumeric characters, `_`, `-`, or `.`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AskFieldId(String);

impl AskFieldId {
    /// Validate and construct an [`AskFieldId`].
    pub fn new(raw: impl Into<String>) -> Result<Self, InteractError> {
        let value = raw.into();
        if value.is_empty() {
            return Err(InteractError::InvalidInput {
                field: "field.id",
                reason: "field id must not be empty".to_owned(),
            });
        }
        if value.len() > MAX_ASK_FIELD_ID_BYTES {
            return Err(InteractError::LimitExceeded {
                field: "field.id",
                max: MAX_ASK_FIELD_ID_BYTES,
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
                field: "field.id",
                reason:
                    "field id must start with ASCII alphanumeric and contain only [A-Za-z0-9_.-]"
                        .to_owned(),
            });
        }
        Ok(Self(value))
    }

    /// Canonical fallback identifier used for standalone single-field questions when `id` is omitted.
    pub fn default_answer() -> Self {
        Self("answer".to_owned())
    }

    /// Borrow the underlying field identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for AskFieldId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AskFieldId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for AskFieldId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(de::Error::custom)
    }
}

/// Deterministic correlation identifier attached to each outbound [`oms_contracts::HostUiRequest`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AskRequestId(String);

impl AskRequestId {
    /// Derive a deterministic `request_id` bound to session, tool call, and step index.
    pub fn for_step(session_id: SessionId, logical_call_id: LogicalCallId, step: u32) -> Self {
        Self(format!(
            "ask:s{}:c{}:{step}",
            session_id.as_u64(),
            logical_call_id.as_u64()
        ))
    }

    /// Borrow the underlying request identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AskRequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// High-level question kind accepted by [`crate::AskTool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskKind {
    /// Single free-text input prompt.
    Text,
    /// Single choice from a bounded option list.
    Select,
    /// Multiple choices from a bounded option list.
    MultiSelect,
    /// Binary confirmation prompt.
    Confirm,
    /// Ordered multi-field structured form.
    Form,
}

/// One selectable choice inside a `Select` or `MultiSelect` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskChoice {
    /// Machine-readable value returned in [`AskAnswer`].
    pub value: String,
    /// Human-readable option label shown in the host UI.
    pub label: String,
    /// Optional clarifying description displayed alongside `label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl AskChoice {
    /// Validate a single choice fail-closed (`CS-34`, `CS-37`).
    pub fn validate(&self) -> Result<(), InteractError> {
        validate_choice(self)
    }
}

/// Free-text field specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextFieldSpec {
    /// Unique field identifier.
    pub id: AskFieldId,
    /// Question prompt displayed to the user.
    pub prompt: String,
    /// Optional placeholder hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Optional default answer used when the user submits empty text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    /// Whether a non-blank answer is required (defaults to `true`).
    #[serde(default = "default_true")]
    pub required: bool,
    /// Optional minimum character count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<usize>,
    /// Optional maximum character count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
}

/// Single-choice selection field specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectFieldSpec {
    /// Unique field identifier.
    pub id: AskFieldId,
    /// Question prompt displayed to the user.
    pub prompt: String,
    /// Bounded non-empty list of choices (`1..=MAX_ASK_CHOICES`).
    pub choices: Vec<AskChoice>,
    /// Optional preselected default choice `value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    /// Whether to append an `"Other (type your own)"` free-text choice.
    #[serde(default)]
    pub allow_other: bool,
    /// Whether a selection is required (defaults to `true`).
    #[serde(default = "default_true")]
    pub required: bool,
}

/// Multi-choice selection field specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiSelectFieldSpec {
    /// Unique field identifier.
    pub id: AskFieldId,
    /// Question prompt displayed to the user.
    pub prompt: String,
    /// Bounded non-empty list of choices (`1..=MAX_ASK_CHOICES`).
    pub choices: Vec<AskChoice>,
    /// Optional default selected choice values.
    #[serde(default)]
    pub default_values: Vec<String>,
    /// Optional minimum number of selected items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_selections: Option<usize>,
    /// Optional maximum number of selected items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_selections: Option<usize>,
    /// Whether to allow a custom `"Other"` entry in addition to listed choices.
    #[serde(default)]
    pub allow_other: bool,
}

/// Binary confirmation field specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmFieldSpec {
    /// Unique field identifier.
    pub id: AskFieldId,
    /// Confirmation question displayed to the user.
    pub prompt: String,
    /// Optional label for the affirmative choice (defaults to `"Yes"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_label: Option<String>,
    /// Optional label for the negative choice (defaults to `"No"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_label: Option<String>,
    /// Optional default boolean hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<bool>,
}

/// One validated non-recursive field inside an `ask` form (`CS-83`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskField {
    /// Free-text field.
    Text(TextFieldSpec),
    /// Single-selection field.
    Select(SelectFieldSpec),
    /// Multi-selection field.
    MultiSelect(MultiSelectFieldSpec),
    /// Binary confirmation field.
    Confirm(ConfirmFieldSpec),
}

impl AskField {
    /// Borrow the unique [`AskFieldId`] of this field.
    pub fn id(&self) -> &AskFieldId {
        match self {
            Self::Text(spec) => &spec.id,
            Self::Select(spec) => &spec.id,
            Self::MultiSelect(spec) => &spec.id,
            Self::Confirm(spec) => &spec.id,
        }
    }

    /// Validate all field constraints fail-closed (`CS-34`, `CS-37`).
    pub fn validate(&self) -> Result<(), InteractError> {
        validate_field(self)
    }
}

/// Top-level input payload accepted by [`crate::AskTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AskInput {
    /// Ask a single free-text question.
    Text {
        /// Optional field id (defaults to `"answer"`).
        #[serde(default)]
        id: Option<AskFieldId>,
        /// Question prompt text.
        prompt: String,
        /// Optional placeholder hint.
        #[serde(default)]
        placeholder: Option<String>,
        /// Optional default value.
        #[serde(default)]
        default_value: Option<String>,
        /// Whether a non-blank answer is required (default `true`).
        #[serde(default = "default_true")]
        required: bool,
        /// Optional minimum character length.
        #[serde(default)]
        min_length: Option<usize>,
        /// Optional maximum character length.
        #[serde(default)]
        max_length: Option<usize>,
        /// Optional timeout override in milliseconds.
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Ask the user to select one option.
    Select {
        /// Optional field id (defaults to `"answer"`).
        #[serde(default)]
        id: Option<AskFieldId>,
        /// Question prompt text.
        prompt: String,
        /// Bounded choice list.
        choices: Vec<AskChoice>,
        /// Optional default choice value.
        #[serde(default)]
        default_value: Option<String>,
        /// Whether to allow a free-text `"Other"` answer.
        #[serde(default)]
        allow_other: bool,
        /// Whether a selection is required (default `true`).
        #[serde(default = "default_true")]
        required: bool,
        /// Optional timeout override in milliseconds.
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Ask the user to select multiple options.
    MultiSelect {
        /// Optional field id (defaults to `"answer"`).
        #[serde(default)]
        id: Option<AskFieldId>,
        /// Question prompt text.
        prompt: String,
        /// Bounded choice list.
        choices: Vec<AskChoice>,
        /// Optional default selected choice values.
        #[serde(default)]
        default_values: Vec<String>,
        /// Optional minimum selection count.
        #[serde(default)]
        min_selections: Option<usize>,
        /// Optional maximum selection count.
        #[serde(default)]
        max_selections: Option<usize>,
        /// Whether to allow a custom `"Other"` entry.
        #[serde(default)]
        allow_other: bool,
        /// Optional timeout override in milliseconds.
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Ask the user a yes/no confirmation question.
    Confirm {
        /// Optional field id (defaults to `"answer"`).
        #[serde(default)]
        id: Option<AskFieldId>,
        /// Question prompt text.
        prompt: String,
        /// Optional affirmative option label (defaults to `"Yes"`).
        #[serde(default)]
        confirm_label: Option<String>,
        /// Optional negative option label (defaults to `"No"`).
        #[serde(default)]
        cancel_label: Option<String>,
        /// Optional default boolean hint.
        #[serde(default)]
        default_value: Option<bool>,
        /// Optional timeout override in milliseconds.
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Ask a bounded multi-field structured form.
    Form {
        /// Title describing the form.
        title: String,
        /// Optional introductory context rendered ahead of the fields.
        #[serde(default)]
        description: Option<String>,
        /// Non-empty bounded list of fields (`1..=MAX_ASK_FIELDS`) with unique IDs.
        fields: Vec<AskField>,
        /// Optional timeout override in milliseconds.
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
}

/// Validated, normalized plan ready for host UI dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedAskPlan {
    /// Original top-level question kind.
    pub kind: AskKind,
    /// Optional form title.
    pub title: Option<String>,
    /// Optional form description.
    pub description: Option<String>,
    /// Ordered non-empty validated fields (`1..=MAX_ASK_FIELDS`).
    pub fields: Vec<AskField>,
    /// Optional validated timeout override in milliseconds.
    pub timeout_ms: Option<u64>,
}

impl AskInput {
    /// Validate the full request fail-closed and normalize it into a [`ValidatedAskPlan`].
    pub fn validate(self) -> Result<ValidatedAskPlan, InteractError> {
        let (kind, title, description, fields, timeout_ms) = match self {
            Self::Text {
                id,
                prompt,
                placeholder,
                default_value,
                required,
                min_length,
                max_length,
                timeout_ms,
            } => (
                AskKind::Text,
                None,
                None,
                vec![AskField::Text(TextFieldSpec {
                    id: id.unwrap_or_else(AskFieldId::default_answer),
                    prompt,
                    placeholder,
                    default_value,
                    required,
                    min_length,
                    max_length,
                })],
                timeout_ms,
            ),
            Self::Select {
                id,
                prompt,
                choices,
                default_value,
                allow_other,
                required,
                timeout_ms,
            } => (
                AskKind::Select,
                None,
                None,
                vec![AskField::Select(SelectFieldSpec {
                    id: id.unwrap_or_else(AskFieldId::default_answer),
                    prompt,
                    choices,
                    default_value,
                    allow_other,
                    required,
                })],
                timeout_ms,
            ),
            Self::MultiSelect {
                id,
                prompt,
                choices,
                default_values,
                min_selections,
                max_selections,
                allow_other,
                timeout_ms,
            } => (
                AskKind::MultiSelect,
                None,
                None,
                vec![AskField::MultiSelect(MultiSelectFieldSpec {
                    id: id.unwrap_or_else(AskFieldId::default_answer),
                    prompt,
                    choices,
                    default_values,
                    min_selections,
                    max_selections,
                    allow_other,
                })],
                timeout_ms,
            ),
            Self::Confirm {
                id,
                prompt,
                confirm_label,
                cancel_label,
                default_value,
                timeout_ms,
            } => (
                AskKind::Confirm,
                None,
                None,
                vec![AskField::Confirm(ConfirmFieldSpec {
                    id: id.unwrap_or_else(AskFieldId::default_answer),
                    prompt,
                    confirm_label,
                    cancel_label,
                    default_value,
                })],
                timeout_ms,
            ),
            Self::Form {
                title,
                description,
                fields,
                timeout_ms,
            } => {
                validate_non_blank_text("form.title", &title, MAX_ASK_PROMPT_BYTES)?;
                if let Some(desc) = &description {
                    validate_optional_text("form.description", desc, MAX_ASK_PROMPT_BYTES)?;
                }
                (AskKind::Form, Some(title), description, fields, timeout_ms)
            }
        };

        if let Some(timeout) = timeout_ms {
            if !(MIN_ASK_TIMEOUT_MS..=MAX_ASK_TIMEOUT_MS).contains(&timeout) {
                return Err(InteractError::InvalidInput {
                    field: "timeout_ms",
                    reason: format!(
                        "timeout_ms must be between {MIN_ASK_TIMEOUT_MS} and {MAX_ASK_TIMEOUT_MS}, got {timeout}"
                    ),
                });
            }
        }

        if fields.is_empty() {
            return Err(InteractError::InvalidInput {
                field: "form.fields",
                reason: "form must contain at least one field".to_owned(),
            });
        }
        if fields.len() > MAX_ASK_FIELDS {
            return Err(InteractError::LimitExceeded {
                field: "form.fields",
                max: MAX_ASK_FIELDS,
                actual: fields.len(),
            });
        }

        let mut seen_ids = BTreeSet::new();
        for field in &fields {
            if !seen_ids.insert(field.id().clone()) {
                return Err(InteractError::DuplicateId {
                    entity: "form field",
                    id: field.id().to_string(),
                });
            }
            field.validate()?;
        }

        Ok(ValidatedAskPlan {
            kind,
            title,
            description,
            fields,
            timeout_ms,
        })
    }
}

/// Optional per-option note attached by the user in TUI dialogs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionNote {
    /// Choice value or label the note applies to.
    pub choice: String,
    /// Sanitized user note text.
    pub note: String,
}

/// Typed answer collected for a single [`AskField`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskAnswer {
    /// Free-text answer.
    Text {
        /// Submitted text value.
        value: String,
    },
    /// Single selected choice (or custom `"Other"` answer).
    Select {
        /// Selected choice value (or custom text when `custom == true`).
        value: String,
        /// Human-readable label of the selection.
        label: String,
        /// `true` when the user entered a free-text `"Other"` response.
        custom: bool,
        /// Optional custom note attached to the selection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Multiple selected choices.
    MultiSelect {
        /// Selected choice values in deterministic order.
        values: Vec<String>,
        /// Human-readable labels matching `values`.
        labels: Vec<String>,
        /// Optional custom `"Other"` value when enabled and supplied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom: Option<String>,
        /// Optional custom notes attached to selected options.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notes: Vec<OptionNote>,
    },
    /// Binary confirmation answer.
    Confirm {
        /// `true` for affirmative, `false` for negative.
        confirmed: bool,
        /// Label of the chosen option.
        label: String,
    },
}

/// Structured result emitted in `ToolOutput::details_json` by [`crate::AskTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskResult {
    /// Top-level question kind executed.
    pub kind: AskKind,
    /// Form title when `kind == AskKind::Form`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Collected answers keyed by validated [`AskFieldId`].
    pub answers: BTreeMap<AskFieldId, AskAnswer>,
    /// Total number of fields answered.
    pub field_count: usize,
}

const fn default_true() -> bool {
    true
}
