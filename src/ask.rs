//! Interactive `ask` structured forms tool ([`AskTool`]) implementing [`oms_sdk::Tool`].
//!
//! Dispatches structured `Text`, `Select`, `MultiSelect`, `Confirm`, and multi-field `Form`
//! prompts strictly across the non-security [`oms_contracts::HostUiRequest`] boundary
//! (`RFC-0001 R16`) with fail-closed headless denial (`CS-34`) and bounded schemas (`CS-37`).

pub mod channel;
mod runner;
pub mod schema;
mod validate;

use std::{collections::BTreeMap, fmt, sync::Arc};

use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, ConflictFootprint, ContentBlock, LogicalCallId, MountMode, SchedulingClass,
    SessionId, SpeculationClass, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{CancelSignal, SdkError, Tool, ToolExecutionContext};

use self::runner::{AskPromptRunner, format_ask_result_text, format_field_context};
pub use self::{
    channel::{
        ChannelHostUiBridge, HeadlessHostUiChannel, HostUiBridgeHandle, HostUiChannel,
        MAX_HOST_UI_QUEUE_CAPACITY, PendingHostUiInteraction, request_id_of, response_id_of,
    },
    schema::{
        AskAnswer, AskChoice, AskField, AskFieldId, AskInput, AskKind, AskRequestId, AskResult,
        ConfirmFieldSpec, DEFAULT_ASK_TIMEOUT_MS, DEFAULT_CONFIRM_NO_LABEL,
        DEFAULT_CONFIRM_YES_LABEL, MAX_ASK_ANSWER_BYTES, MAX_ASK_CHOICE_DESCRIPTION_BYTES,
        MAX_ASK_CHOICE_LABEL_BYTES, MAX_ASK_CHOICE_VALUE_BYTES, MAX_ASK_CHOICES,
        MAX_ASK_FIELD_ID_BYTES, MAX_ASK_FIELDS, MAX_ASK_MULTI_SELECT_TOGGLES,
        MAX_ASK_PLACEHOLDER_BYTES, MAX_ASK_PROMPT_BYTES, MAX_ASK_TEXT_RETRIES, MAX_ASK_TIMEOUT_MS,
        MIN_ASK_TIMEOUT_MS, MultiSelectFieldSpec, OptionNote, SelectFieldSpec, TextFieldSpec,
        ValidatedAskPlan,
    },
    validate::ask_input_schema_json,
};
use crate::error::InteractError;

/// Canonical OMS tool identifier for [`AskTool`].
pub const ASK_TOOL_ID: &str = "ask";

const ASK_LOCK_KEY: &str = "host_ui:ask";

/// Configuration governing [`AskTool`] timeouts and bounded retry/toggle caps (`CS-37`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AskConfig {
    /// Default prompt timeout in milliseconds when the invocation omits `timeout_ms`.
    pub default_timeout_ms: u64,
    /// Maximum validation retries for a single text field.
    pub max_text_retries: usize,
    /// Maximum interactive toggle iterations for a single multi-select field.
    pub max_multi_select_toggles: usize,
}

impl Default for AskConfig {
    fn default() -> Self {
        Self {
            default_timeout_ms: DEFAULT_ASK_TIMEOUT_MS,
            max_text_retries: MAX_ASK_TEXT_RETRIES,
            max_multi_select_toggles: MAX_ASK_MULTI_SELECT_TOGGLES,
        }
    }
}

/// Structured user-question tool (`ask`) isolated to [`oms_contracts::HostUiRequest`]
/// (`RFC-0001 R16`).
#[derive(Clone)]
pub struct AskTool {
    channel: Arc<dyn HostUiChannel>,
    config: AskConfig,
}

impl fmt::Debug for AskTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AskTool")
            .field("interactive", &self.channel.is_interactive())
            .field("config", &self.config)
            .finish()
    }
}

impl AskTool {
    /// Create an [`AskTool`] backed by `channel`.
    pub fn new(channel: Arc<dyn HostUiChannel>) -> Self {
        Self {
            channel,
            config: AskConfig::default(),
        }
    }

    /// Create a fail-closed headless [`AskTool`] that refuses all interactive prompts (`CS-34`).
    pub fn headless() -> Self {
        Self::new(Arc::new(HeadlessHostUiChannel))
    }

    /// Override timeout and retry bounds (clamped to hard security caps).
    pub fn with_config(mut self, mut config: AskConfig) -> Self {
        config.default_timeout_ms = config
            .default_timeout_ms
            .clamp(MIN_ASK_TIMEOUT_MS, MAX_ASK_TIMEOUT_MS);
        config.max_text_retries = config.max_text_retries.clamp(1, MAX_ASK_TEXT_RETRIES);
        config.max_multi_select_toggles = config
            .max_multi_select_toggles
            .clamp(1, MAX_ASK_MULTI_SELECT_TOGGLES);
        self.config = config;
        self
    }

    /// Returns `true` when the backing [`HostUiChannel`] reports an active interactive UI.
    pub fn is_interactive(&self) -> bool {
        self.channel.is_interactive()
    }

    /// Validate and execute a structured [`AskInput`] directly through the [`HostUiChannel`].
    pub async fn ask_structured(
        &self,
        session_id: SessionId,
        logical_call_id: LogicalCallId,
        input: AskInput,
        mut cancel: CancelSignal,
    ) -> Result<AskResult, InteractError> {
        if cancel.is_cancelled() {
            return Err(InteractError::Cancelled {
                reason: "ask invocation cancelled before prompting".to_owned(),
            });
        }
        if !self.channel.is_interactive() {
            return Err(InteractError::NonInteractiveDenied {
                reason: "ask tool requires an interactive host UI; headless/non-interactive execution is denied".to_owned(),
            });
        }

        let plan = input.validate()?;
        let timeout_ms = plan.timeout_ms.unwrap_or(self.config.default_timeout_ms);
        let mut runner = AskPromptRunner {
            channel: &*self.channel,
            session_id,
            logical_call_id,
            step_counter: 0,
            timeout_ms,
            max_text_retries: self.config.max_text_retries,
            max_multi_select_toggles: self.config.max_multi_select_toggles,
            cancel: &mut cancel,
        };

        let mut answers = BTreeMap::new();
        let total_fields = plan.fields.len();
        for (field_index, field) in plan.fields.iter().enumerate() {
            let prefix = format_field_context(
                plan.title.as_deref(),
                if field_index == 0 {
                    plan.description.as_deref()
                } else {
                    None
                },
                field_index,
                total_fields,
            );
            let answer = match field {
                AskField::Text(spec) => runner.ask_text(spec, prefix.as_deref()).await?,
                AskField::Select(spec) => runner.ask_select(spec, prefix.as_deref()).await?,
                AskField::MultiSelect(spec) => {
                    runner.ask_multi_select(spec, prefix.as_deref()).await?
                }
                AskField::Confirm(spec) => runner.ask_confirm(spec, prefix.as_deref()).await?,
            };
            answers.insert(field.id().clone(), answer);
        }

        Ok(AskResult {
            kind: plan.kind,
            title: plan.title,
            field_count: answers.len(),
            answers,
        })
    }
}

#[async_trait]
impl Tool for AskTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            tool_id: ASK_TOOL_ID.to_owned(),
            description: "Ask the user a structured question (text, select, multi_select, confirm, or multi-field form) via the isolated non-security HostUiRequest surface.".to_owned(),
            input_schema_json: ask_input_schema_json(),
            scheduling_class: SchedulingClass::Read,
            conflict_footprint: Some(ConflictFootprint {
                read_resources: Vec::new(),
                write_resources: Vec::new(),
                exclusive_lock_keys: vec![ASK_LOCK_KEY.to_owned()],
            }),
            approval_severity: ApprovalSeverity::Low,
            speculation_class: SpeculationClass::None,
            mount_mode: MountMode::TopLevel,
            required_capabilities: Vec::new(),
        }
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        mut ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        if ctx.cancel.is_cancelled() {
            return Err(SdkError::Cancelled(
                "ask invocation cancelled before execution".to_owned(),
            ));
        }
        if ctx.earlier_settled.is_settled() == Some(false) {
            tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => {
                    return Err(SdkError::Cancelled(
                        "ask invocation cancelled while waiting for earlier calls to settle".to_owned(),
                    ));
                }
                settled = ctx.earlier_settled.wait() => {
                    settled?;
                }
            }
        }
        if !self.channel.is_interactive() {
            return Err(InteractError::NonInteractiveDenied {
                reason: "ask tool requires an interactive host UI; headless/non-interactive execution is denied".to_owned(),
            }
            .into());
        }

        let input: AskInput =
            serde_json::from_value(invocation.arguments_json).map_err(|error| {
                InteractError::InvalidInput {
                    field: "arguments",
                    reason: error.to_string(),
                }
            })?;

        let result = self
            .ask_structured(
                invocation.session_id,
                invocation.logical_call_id,
                input,
                ctx.cancel,
            )
            .await?;

        let details_json =
            serde_json::to_value(&result).map_err(|error| InteractError::Storage {
                context: "serialize ask result",
                reason: error.to_string(),
            })?;
        let summary_text = format_ask_result_text(&result);
        Ok(ToolOutput {
            content_blocks: vec![ContentBlock::Text { text: summary_text }],
            details_json,
            is_error: false,
            artifacts: Vec::new(),
        })
    }
}
