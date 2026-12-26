//! Shared helpers for model-specific profiles.
//!
//! General profile policy lives in `src/models/README.md`; each model's supported
//! set and constraints live in its own `src/models/<model>.rs` header.

use std::borrow::Cow;

use serde_json::{Map, Value, json};

use crate::dialects::Dialect;
use crate::dialects::google_vertex::types::{
    VertexGenerationConfig, VertexThinkingConfig, VertexThinkingLevel,
};
use crate::dialects::openai_chat_completions::mapper::request_to_chat;
use crate::dialects::openai_responses::mapper::ir_to_responses_request;
use crate::models::{ModelProfile, ModelProfileError, from_dialect_conversion_error};
use crate::openai_responses_types::ResponsesRequest;
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{
    ReasoningEffort, ReasoningEffortLevel, UnifiedContentPart, UnifiedContentPartKind,
    UnifiedInputItemKind, UnifiedRequest, UnifiedRole, UnifiedToolChoice, UnifiedToolOutput,
};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

pub(super) fn is_chat_binding(binding: &ModelBinding, upstream: Upstream) -> bool {
    binding.upstream == upstream && binding.dialect == Some(Dialect::OpenAiChatCompletions)
}

pub(super) fn is_responses_binding(binding: &ModelBinding, upstream: Upstream) -> bool {
    binding.upstream == upstream && binding.dialect == Some(Dialect::OpenAiResponses)
}

/// Return true when the client asks the provider to decide how much to think.
pub(super) fn is_adaptive_thinking(thinking: Option<&Value>) -> bool {
    thinking
        .and_then(Value::as_object)
        .and_then(|fields| fields.get("type"))
        .and_then(Value::as_str)
        == Some("adaptive")
}

/// Drop an adaptive thinking control for a target without an adaptive mode.
///
/// Adaptive means "let the provider decide", which is the target's default
/// behavior, so the control has no equivalent to forward; an explicit
/// reasoning effort is kept. Returns true when the control was removed.
pub(super) fn drop_adaptive_thinking(request: &mut UnifiedRequest) -> bool {
    if is_adaptive_thinking(request.options.thinking.as_ref()) {
        request.options.thinking = None;
        true
    } else {
        false
    }
}

pub(super) fn to_chat_request(
    request: &UnifiedRequest,
) -> Result<ChatCompletionRequest, ModelProfileError> {
    request_to_chat(request).map_err(from_dialect_conversion_error)
}

/// Encode matched DeepSeek V4 bindings without letting the upstream encoder
/// discard an explicit effort or budget that conflicts with disabled thinking.
pub(super) fn to_deepseek_v4_chat_request(
    request: &UnifiedRequest,
    public_model: &str,
) -> Result<ChatCompletionRequest, ModelProfileError> {
    const SUPPORTED_EFFORTS: &[ReasoningEffortLevel] = &[
        ReasoningEffortLevel::None,
        ReasoningEffortLevel::Low,
        ReasoningEffortLevel::High,
        ReasoningEffortLevel::Max,
    ];
    to_deepseek_v4_chat_request_with_efforts(request, public_model, SUPPORTED_EFFORTS)
}

pub(super) fn to_deepseek_v4_chat_request_with_efforts(
    request: &UnifiedRequest,
    public_model: &str,
    supported_efforts: &[ReasoningEffortLevel],
) -> Result<ChatCompletionRequest, ModelProfileError> {
    let effort = request.options.reasoning_effort.as_ref();
    validate_named_effort(effort, supported_efforts, public_model)?;

    validate_thinking_modes(
        request.options.thinking.as_ref(),
        &["enabled", "disabled"],
        public_model,
    )?;
    validate_thinking_effort_conflicts(request, public_model)?;

    let mut chat_request = to_chat_request(request)?;
    preserve_raw_thinking(request, &mut chat_request);
    Ok(chat_request)
}

/// Reject combinations the TokenHub and Ark Chat encoders would silently strip.
/// Call after validating the model's accepted thinking modes.
pub(super) fn validate_thinking_effort_conflicts(
    request: &UnifiedRequest,
    public_model: &str,
) -> Result<(), ModelProfileError> {
    if let Some(thinking) = request.options.thinking.as_ref() {
        let disabled = thinking["type"].as_str() == Some("disabled");
        if request
            .options
            .reasoning_effort
            .as_ref()
            .is_some_and(|effort| disabled != effort.is_none())
        {
            return Err(ModelProfileError::InvalidRequest {
                message: format!(
                    "reasoning_effort conflicts with thinking.type for {public_model}"
                ),
                param: Some("reasoning_effort".to_owned()),
            });
        }
        if disabled && thinking.get("budget_tokens").is_some() {
            return Err(unsupported_capability(
                format!(
                    "{public_model} does not support a thinking budget when thinking is disabled"
                ),
                "thinking.budget_tokens",
            ));
        }
    }
    Ok(())
}

pub(super) fn to_responses_request(
    request: &UnifiedRequest,
    binding: &ModelBinding,
) -> Result<ResponsesRequest, ModelProfileError> {
    ir_to_responses_request(request, &binding.upstream_model).map_err(from_dialect_conversion_error)
}

/// Check that omitting a thinking object does not lose an explicit control.
fn validate_bare_thinking(thinking: &Map<String, Value>) -> Result<(), ModelProfileError> {
    if let Some(field) = thinking
        .keys()
        .filter(|field| field.as_str() != "type")
        .min()
    {
        let param = format!("thinking.{field}");
        return Err(unsupported_capability(
            format!("{param} cannot be represented by the selected model"),
            &param,
        ));
    }
    Ok(())
}

/// Resolve thinking controls that can be expressed by a GPT reasoning effort.
fn azure_gpt_effort(
    request: &UnifiedRequest,
    effort_param: &str,
) -> Result<Option<ReasoningEffort>, ModelProfileError> {
    let effort = request.options.reasoning_effort.as_ref();
    let Some(thinking) = &request.options.thinking else {
        return Ok(effort.cloned());
    };
    let mode = match thinking {
        Value::Bool(true) => Some("enabled"),
        Value::Bool(false) => Some("disabled"),
        Value::Object(fields) => {
            validate_bare_thinking(fields)?;
            fields.get("type").and_then(Value::as_str)
        }
        _ => None,
    };
    match (mode, effort) {
        (Some("adaptive"), _) => Ok(effort.cloned()),
        (Some("disabled"), None | Some(ReasoningEffort::Named(ReasoningEffortLevel::None))) => {
            Ok(Some(ReasoningEffort::Named(ReasoningEffortLevel::None)))
        }
        (Some("enabled"), Some(ReasoningEffort::Named(level)))
            if *level != ReasoningEffortLevel::None =>
        {
            Ok(effort.cloned())
        }
        (Some("disabled"), Some(_))
        | (Some("enabled"), Some(ReasoningEffort::Named(ReasoningEffortLevel::None))) => {
            Err(ModelProfileError::InvalidRequest {
                message: format!("{effort_param} conflicts with thinking.type"),
                param: Some(effort_param.to_owned()),
            })
        }
        _ => Err(unsupported_capability(
            "thinking.type cannot be represented without an equivalent reasoning_effort",
            "thinking.type",
        )),
    }
}

/// A profile for models whose only special handling is reasoning effort.
#[derive(Clone, Copy)]
pub(super) struct EffortProfile {
    endpoint: EffortEndpoint,
    upstream: Upstream,
    supported: &'static [ReasoningEffortLevel],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EffortEndpoint {
    Chat,
    Responses,
}

impl EffortProfile {
    /// Profile for a GPT model served through Azure Chat Completions.
    pub(super) const fn azure_chat(supported: &'static [ReasoningEffortLevel]) -> Self {
        Self {
            endpoint: EffortEndpoint::Chat,
            upstream: Upstream::AzureOpenai,
            supported,
        }
    }

    /// Profile for a model served through the Responses API.
    pub(super) const fn responses(
        upstream: Upstream,
        supported: &'static [ReasoningEffortLevel],
    ) -> Self {
        Self {
            endpoint: EffortEndpoint::Responses,
            upstream,
            supported,
        }
    }
}

impl ModelProfile for EffortProfile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if self.endpoint != EffortEndpoint::Chat || !is_chat_binding(binding, self.upstream) {
            return Ok(None);
        }
        let mut request = Cow::Borrowed(request);
        if matches!(
            request.options.reasoning_effort,
            Some(ReasoningEffort::Numeric(_))
        ) {
            return Err(unsupported_capability(
                "reasoning_effort must be a string for this model",
                "reasoning_effort",
            ));
        }
        if let Some(field) = request
            .options
            .chat_template_kwargs
            .as_ref()
            .and_then(|kwargs| kwargs.keys().min())
        {
            let param = format!("chat_template_kwargs.{field}");
            return Err(unsupported_capability(
                format!("{param} cannot be represented by the selected model"),
                &param,
            ));
        }
        if request.options.thinking.is_some() {
            let effort = azure_gpt_effort(&request, "reasoning_effort")?;
            let options = &mut request.to_mut().options;
            options.reasoning_effort = effort;
            options.thinking = None;
        }
        validate_named_effort(
            request.options.reasoning_effort.as_ref(),
            self.supported,
            &binding.public_model,
        )?;
        to_chat_request(&request).map(Some)
    }

    fn to_openai_responses_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ResponsesRequest>, ModelProfileError> {
        if self.endpoint != EffortEndpoint::Responses
            || !is_responses_binding(binding, self.upstream)
        {
            return Ok(None);
        }
        let mut request = Cow::Borrowed(request);
        if binding.upstream == Upstream::AzureOpenai && request.options.thinking.is_some() {
            let effort = azure_gpt_effort(&request, "reasoning.effort")?;
            let options = &mut request.to_mut().options;
            options.reasoning_effort = effort;
            options.thinking = None;
        }
        validate_named_effort_at(
            request.options.reasoning_effort.as_ref(),
            self.supported,
            &binding.public_model,
            "reasoning.effort",
        )?;
        to_responses_request(&request, binding).map(Some)
    }
}

/// Reject unsupported standard levels without rewriting them. Leave other
/// strings and numeric values to the upstream when the dialect can carry them.
pub(super) fn validate_named_effort(
    effort: Option<&ReasoningEffort>,
    supported: &[ReasoningEffortLevel],
    display_model: &str,
) -> Result<(), ModelProfileError> {
    validate_named_effort_at(effort, supported, display_model, "reasoning_effort")
}

fn validate_named_effort_at(
    effort: Option<&ReasoningEffort>,
    supported: &[ReasoningEffortLevel],
    display_model: &str,
    param: &str,
) -> Result<(), ModelProfileError> {
    let Some(ReasoningEffort::Named(requested)) = effort else {
        return Ok(());
    };
    if supported.contains(requested) {
        return Ok(());
    }
    let allowed = supported
        .iter()
        .copied()
        .map(effort_name)
        .collect::<Vec<_>>();
    Err(unsupported_capability(
        format!(
            "{display_model} does not support {param} `{}`; supported levels: {}",
            effort_name(*requested),
            allowed.join(", "),
        ),
        param,
    ))
}

fn effort_name(effort: ReasoningEffortLevel) -> &'static str {
    match effort {
        ReasoningEffortLevel::None => "none",
        ReasoningEffortLevel::Minimal => "minimal",
        ReasoningEffortLevel::Low => "low",
        ReasoningEffortLevel::Medium => "medium",
        ReasoningEffortLevel::High => "high",
        ReasoningEffortLevel::XHigh => "xhigh",
        ReasoningEffortLevel::Max => "max",
    }
}

pub(super) fn preserve_raw_thinking(
    request: &UnifiedRequest,
    chat_request: &mut ChatCompletionRequest,
) {
    if let Some(thinking) = &request.options.thinking {
        chat_request.thinking = None;
        chat_request
            .extra
            .insert("thinking".to_owned(), thinking.clone());
    }
}

pub(super) fn set_max_tokens_field(chat_request: &mut ChatCompletionRequest) {
    if let Some(max_tokens) = chat_request.max_completion_tokens.take() {
        chat_request
            .extra
            .insert("max_tokens".to_owned(), json!(max_tokens));
    }
}

pub(super) fn set_top_k_field(chat_request: &mut ChatCompletionRequest, top_k: Option<i64>) {
    if let Some(top_k) = top_k {
        chat_request.extra.insert("top_k".to_owned(), json!(top_k));
    }
}

/// Reject sampling that this model cannot honor, including source extensions.
pub(super) fn reject_top_k(
    request: &UnifiedRequest,
    display_model: &str,
) -> Result<(), ModelProfileError> {
    if request.options.top_k.is_some()
        || request
            .source_extensions
            .as_ref()
            .and_then(|extra| extra.fields.get("top_k"))
            .is_some_and(|value| !value.is_null())
    {
        return Err(unsupported_capability(
            format!("{display_model} does not support top_k"),
            "top_k",
        ));
    }
    Ok(())
}

pub(super) fn unsupported_capability(
    message: impl Into<String>,
    parameter: &str,
) -> ModelProfileError {
    ModelProfileError::UnsupportedCapability {
        message: message.into(),
        param: Some(parameter.to_owned()),
    }
}

pub(super) fn validate_thinking_modes(
    thinking: Option<&Value>,
    supported: &[&str],
    model_name: &str,
) -> Result<(), ModelProfileError> {
    let Some(thinking) = thinking else {
        return Ok(());
    };
    let Some(fields) = thinking.as_object() else {
        return Err(ModelProfileError::InvalidRequest {
            message: "thinking must be an object".to_owned(),
            param: Some("thinking".to_owned()),
        });
    };
    let Some(mode) = fields.get("type").and_then(Value::as_str) else {
        return Err(ModelProfileError::InvalidRequest {
            message: "thinking.type is required when thinking is specified".to_owned(),
            param: Some("thinking.type".to_owned()),
        });
    };
    if supported.contains(&mode) {
        return Ok(());
    }
    Err(unsupported_capability(
        format!("{model_name} does not support thinking.type `{mode}`"),
        "thinking.type",
    ))
}

/// Whether any request item carries a non-text content part.
pub(super) fn has_non_text_content(request: &UnifiedRequest) -> bool {
    let has_non_text_part = |parts: &[UnifiedContentPart]| {
        parts.iter().any(|part| {
            !matches!(
                &part.kind,
                UnifiedContentPartKind::Text { .. }
                    | UnifiedContentPartKind::Refusal { .. }
                    | UnifiedContentPartKind::Thinking { .. }
                    | UnifiedContentPartKind::RedactedThinking { .. }
            )
        })
    };

    request
        .instructions
        .iter()
        .flatten()
        .chain(&request.input)
        .any(|item| match &item.kind {
            UnifiedInputItemKind::Message { content, .. } => has_non_text_part(content),
            UnifiedInputItemKind::FunctionCallOutput {
                output: UnifiedToolOutput::Content(content),
                ..
            } => has_non_text_part(content),
            UnifiedInputItemKind::Reasoning {
                content: Some(content),
                ..
            } => has_non_text_part(content),
            UnifiedInputItemKind::Other { .. } => true,
            _ => false,
        })
}

/// Apply the level-only reasoning rules shared by the migrated Gemini bindings.
/// Keep the rest of the encoded request, including conversation signatures, intact.
pub(super) fn apply_gemini_reasoning_controls(
    request: &UnifiedRequest,
    generation: &mut Option<VertexGenerationConfig>,
    public_model: &str,
    supports_xhigh: bool,
) -> Result<(), ModelProfileError> {
    let effort = request.options.reasoning_effort.as_ref();
    let thinking = request
        .options
        .thinking
        .as_ref()
        .filter(|value| !value.is_null());
    if effort.is_none() && thinking.is_none() {
        return Ok(());
    }

    let effort_level = effort
        .map(|value| match value.as_str() {
            Some("low") => Ok(VertexThinkingLevel::Low),
            Some("medium") => Ok(VertexThinkingLevel::Medium),
            Some("high") => Ok(VertexThinkingLevel::High),
            Some("xhigh") if supports_xhigh => Ok(VertexThinkingLevel::Xhigh),
            Some(other) => Err(unsupported_capability(
                format!("{public_model} does not support reasoning_effort `{other}`"),
                "reasoning_effort",
            )),
            None => Err(unsupported_capability(
                "reasoning_effort must be a supported string",
                "reasoning_effort",
            )),
        })
        .transpose()?;

    let mut budget_level: Option<VertexThinkingLevel> = None;
    let mut display_include: Option<bool> = None;
    let mut include_thoughts = generation
        .as_ref()
        .and_then(|config| config.thinking_config.as_ref())
        .and_then(|config| config.include_thoughts);
    if let Some(thinking) = thinking {
        validate_thinking_modes(Some(thinking), &["enabled", "adaptive"], public_model)?;
        if effort_level.is_some() && !is_adaptive_thinking(Some(thinking)) {
            return Err(ModelProfileError::InvalidRequest {
                message: format!(
                    "{public_model} cannot combine reasoning_effort with explicit thinking"
                ),
                param: Some("reasoning_effort".to_owned()),
            });
        }
        for (key, value) in thinking.as_object().into_iter().flatten() {
            match key.as_str() {
                "type" => {}
                "budget_tokens" => {
                    let budget =
                        value
                            .as_i64()
                            .ok_or_else(|| ModelProfileError::InvalidRequest {
                                message: "thinking.budget_tokens must be an integer".to_owned(),
                                param: Some("thinking.budget_tokens".to_owned()),
                            })?;
                    budget_level = Some(gemini_budget_to_level(
                        budget,
                        supports_xhigh,
                        public_model,
                    )?);
                }
                "display" => {
                    // Gemini has no display modes. `summarized` and `omitted` map onto
                    // include_thoughts; `updates` is accepted and ignored (see below).
                    let mode = value
                        .as_str()
                        .ok_or_else(|| ModelProfileError::InvalidRequest {
                            message: "thinking.display must be a string".to_owned(),
                            param: Some("thinking.display".to_owned()),
                        })?;
                    display_include = match mode {
                        "summarized" => Some(true),
                        "omitted" => Some(false),
                        // `updates` only changes Anthropic's status-line output; Gemini has
                        // no equivalent, so it is accepted and ignored.
                        "updates" => None,
                        other => {
                            return Err(unsupported_capability(
                                format!(
                                    "{public_model} does not support thinking.display `{other}`"
                                ),
                                "thinking.display",
                            ));
                        }
                    };
                }
                "include_thoughts" | "includeThoughts" => {
                    let param = format!("thinking.{key}");
                    let flag =
                        value
                            .as_bool()
                            .ok_or_else(|| ModelProfileError::InvalidRequest {
                                message: format!("{param} must be a boolean"),
                                param: Some(param.clone()),
                            })?;
                    if let Some(other) = thinking.get(if key == "include_thoughts" {
                        "includeThoughts"
                    } else {
                        "include_thoughts"
                    }) && other.as_bool().is_some_and(|other| other != flag)
                    {
                        return Err(ModelProfileError::InvalidRequest {
                            message: "thinking include-thoughts flags conflict".to_owned(),
                            param: Some("thinking.include_thoughts".to_owned()),
                        });
                    }
                    include_thoughts = Some(flag);
                }
                _ => {
                    let param = format!("thinking.{key}");
                    return Err(unsupported_capability(
                        format!("{public_model} cannot represent {param}"),
                        &param,
                    ));
                }
            }
        }
    }

    // An explicit effort wins; otherwise the budget range selects the level.
    let level = effort_level.or(budget_level);
    // An explicit include_thoughts wins over display; display only fills an unset flag.
    let include_thoughts = include_thoughts.or(display_include);
    if level.is_some() || include_thoughts.is_some() {
        let include_thoughts = include_thoughts.or_else(|| level.is_some().then_some(true));
        generation
            .get_or_insert_with(VertexGenerationConfig::default)
            .thinking_config = Some(VertexThinkingConfig {
            thinking_budget: None,
            thinking_level: level,
            include_thoughts,
        });
    }
    Ok(())
}

/// Map a `thinking.budget_tokens` value to a Gemini thinking level by range.
///
/// The upper bounds are the pi-ai default budgets (low 2048, medium 8192,
/// high 16384), so every budget pi-ai produces lands on its own level. Budgets
/// above the highest range use the model's maximum level: XHIGH when the model
/// supports it, HIGH otherwise. Negative budgets are rejected.
pub(super) fn gemini_budget_to_level(
    budget: i64,
    supports_xhigh: bool,
    public_model: &str,
) -> Result<VertexThinkingLevel, ModelProfileError> {
    if budget < 0 {
        return Err(ModelProfileError::InvalidRequest {
            message: format!("{public_model} requires thinking.budget_tokens to be 0 or greater"),
            param: Some("thinking.budget_tokens".to_owned()),
        });
    }
    Ok(match budget {
        0..=2048 => VertexThinkingLevel::Low,
        2049..=8192 => VertexThinkingLevel::Medium,
        8193..=16384 => VertexThinkingLevel::High,
        _ if supports_xhigh => VertexThinkingLevel::Xhigh,
        _ => VertexThinkingLevel::High,
    })
}

/// Reject a caller-specified output limit above a verified model cap.
pub(super) fn validate_gemini_output_tokens(
    generation: Option<&VertexGenerationConfig>,
    cap: i32,
    public_model: &str,
) -> Result<(), ModelProfileError> {
    if let Some(tokens) = generation.and_then(|config| config.max_output_tokens)
        && tokens > cap
    {
        return Err(ModelProfileError::InvalidRequest {
            message: format!(
                "{public_model} supports at most {cap} output tokens for this request; requested {tokens}"
            ),
            param: Some("max_output_tokens".to_owned()),
        });
    }
    Ok(())
}

/// Whether the conversation ends with a prefilled assistant message.
pub(super) fn ends_with_assistant_prefill(request: &UnifiedRequest) -> bool {
    let Some(last) = request.input.last() else {
        return false;
    };
    let UnifiedInputItemKind::Message {
        role: UnifiedRole::Assistant,
        content,
        ..
    } = &last.kind
    else {
        return false;
    };
    content.iter().any(|part| match &part.kind {
        UnifiedContentPartKind::Text { text, .. } => !text.trim().is_empty(),
        _ => false,
    })
}

/// Thinking modes supported by a Claude Bedrock route.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaudeThinking {
    /// Budget-based extended thinking only (Haiku 4.5).
    ExtendedOnly,
    /// Extended thinking (deprecated) or adaptive thinking (Claude 4.6).
    AdaptiveExtended,
    /// Adaptive thinking only (Claude 4.7 and later).
    AdaptiveOnly,
}

/// Effort levels accepted by a Claude Bedrock route.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaudeEffort {
    /// The model does not support `output_config.effort` (Haiku 4.5).
    None,
    /// low / medium / high / max (Claude 4.6).
    UpToMax,
    /// low / medium / high / xhigh / max (Claude 4.7 and later).
    Full,
}

/// Verified sampling rules for a Claude Bedrock binding.
#[derive(Clone, Copy)]
pub(super) enum ClaudeSampling {
    /// No additional sampling constraints are enforced here.
    Upstream,
    /// Extended thinking does not allow sampling changes.
    ExtendedThinking,
    /// The model no longer accepts explicit sampling controls.
    Unsupported,
    /// Fable 5 accepts temperature 1.0 and top_p in [0.99, 1.0).
    Fable5,
    /// Fable 5.1/5.2 accept temperature 1.0 or top_p 0.99, but not both.
    Fable51Plus,
}

/// Model-specific Claude rules checked before Bedrock Converse encoding.
pub(super) struct ClaudeRules {
    /// Exact public model name used for registry selection and diagnostics.
    pub model: &'static str,
    /// Canonical upstream model ID (without an inference-profile region prefix).
    pub deployment: &'static str,
    /// Thinking modes the model accepts.
    pub thinking: ClaudeThinking,
    /// Effort levels the model accepts.
    pub effort: ClaudeEffort,
    /// Whether `thinking.type=disabled` is accepted.
    pub allow_disabled: bool,
    /// Whether disabled thinking is accepted only at effort high or below.
    pub disabled_effort_high_only: bool,
    /// Whether `thinking.type=between_tools` is accepted at high effort or below.
    pub allow_between_tools: bool,
    /// Whether forced tool choice is accepted.
    pub allow_forced_tool_choice: bool,
    /// Whether assistant-message prefill is rejected.
    pub reject_prefill: bool,
    /// Model-specific sampling validation.
    pub sampling: ClaudeSampling,
}

/// Validate model-specific Claude controls without rewriting explicit values.
pub(super) fn apply_claude_rules(
    request: &UnifiedRequest,
    binding: &ModelBinding,
    rules: &ClaudeRules,
) -> Result<(), ModelProfileError> {
    let deployment = binding
        .upstream_model
        .rsplit('/')
        .next()
        .unwrap_or(&binding.upstream_model);
    let deployment = ["global.", "us.", "eu.", "apac.", "jp.", "au."]
        .iter()
        .find_map(|prefix| deployment.strip_prefix(prefix))
        .unwrap_or(deployment);
    if binding.upstream != Upstream::AwsBedrock
        || binding.dialect != Some(Dialect::BedrockConverse)
        || binding.public_model != rules.model
        || deployment != rules.deployment
    {
        return Ok(());
    }

    if rules.reject_prefill && ends_with_assistant_prefill(request) {
        return Err(unsupported_capability(
            format!(
                "{} does not support assistant message prefill; the conversation must end with a user turn",
                rules.model
            ),
            "messages",
        ));
    }

    validate_claude_effort(request, rules)?;
    validate_claude_thinking(request, rules)?;
    validate_claude_sampling(request, rules)?;
    validate_claude_tool_choice(request, rules)?;
    Ok(())
}

fn validate_claude_effort(
    request: &UnifiedRequest,
    rules: &ClaudeRules,
) -> Result<(), ModelProfileError> {
    use ReasoningEffortLevel::{High, Low, Max, Medium, XHigh};

    let Some(effort) = request.options.reasoning_effort.as_ref() else {
        return Ok(());
    };
    let supported: &[ReasoningEffortLevel] = match rules.effort {
        ClaudeEffort::None => {
            return Err(unsupported_capability(
                format!("{} does not support reasoning_effort", rules.model),
                "reasoning_effort",
            ));
        }
        ClaudeEffort::UpToMax => &[Low, Medium, High, Max],
        ClaudeEffort::Full => &[Low, Medium, High, XHigh, Max],
    };
    if matches!(effort, ReasoningEffort::Numeric(_)) {
        return Err(claude_invalid(
            "numeric reasoning_effort is not supported by Bedrock Converse",
            "reasoning_effort",
        ));
    }
    validate_named_effort(Some(effort), supported, rules.model)
}

fn validate_claude_thinking(
    request: &UnifiedRequest,
    rules: &ClaudeRules,
) -> Result<(), ModelProfileError> {
    let Some(thinking) = request.options.thinking.as_ref() else {
        return Ok(());
    };
    let Some(fields) = thinking.as_object() else {
        return Err(claude_invalid("thinking must be an object", "thinking"));
    };
    let Some(mode) = fields.get("type").and_then(Value::as_str) else {
        return Err(claude_invalid("thinking.type is required", "thinking.type"));
    };
    match mode {
        "enabled" if rules.thinking != ClaudeThinking::AdaptiveOnly => {
            claude_budget(fields, request.options.max_output_tokens)?
        }
        "adaptive" if rules.thinking != ClaudeThinking::ExtendedOnly => {
            reject_claude_budget(fields, rules)?
        }
        "disabled" if rules.allow_disabled => {
            reject_claude_budget(fields, rules)?;
            if rules.disabled_effort_high_only && claude_effort_exceeds_high(request) {
                return Err(unsupported_capability(
                    format!(
                        "{} accepts thinking.type=disabled only at effort high or below",
                        rules.model
                    ),
                    "thinking.type",
                ));
            }
        }
        "between_tools" if rules.allow_between_tools => {
            if claude_effort_exceeds_high(request) {
                return Err(unsupported_capability(
                    format!(
                        "{} accepts thinking.type=between_tools only at effort high or below",
                        rules.model
                    ),
                    "thinking.type",
                ));
            }
            if let Some(field) = fields.keys().filter(|key| key.as_str() != "type").min() {
                let param = format!("thinking.{field}");
                return Err(unsupported_capability(
                    format!(
                        "{} does not support {param} with thinking.type=between_tools",
                        rules.model
                    ),
                    &param,
                ));
            }
        }
        "enabled" | "adaptive" | "disabled" | "between_tools" => {
            return Err(unsupported_capability(
                format!("{} does not support thinking.type `{mode}`", rules.model),
                "thinking.type",
            ));
        }
        other => {
            return Err(claude_invalid(
                format!("unsupported thinking.type {other} for {}", rules.model),
                "thinking.type",
            ));
        }
    }
    if fields.contains_key("display") && mode == "disabled" {
        return Err(unsupported_capability(
            "thinking.display is not available when thinking is disabled",
            "thinking.display",
        ));
    }
    // The Bedrock dialect handles model-scoped thinking block binding and betas.
    // Other native fields are passed unchanged for the upstream to validate.
    Ok(())
}

fn validate_claude_sampling(
    request: &UnifiedRequest,
    rules: &ClaudeRules,
) -> Result<(), ModelProfileError> {
    let temperature = request.options.temperature;
    let top_p = request.options.top_p;
    let unsupported = |param| {
        unsupported_capability(
            format!("{} does not support {param} for this request", rules.model),
            param,
        )
    };
    match rules.sampling {
        ClaudeSampling::Upstream => {}
        ClaudeSampling::ExtendedThinking => {
            let mode = request
                .options
                .thinking
                .as_ref()
                .and_then(|thinking| thinking.get("type"))
                .and_then(Value::as_str);
            if mode == Some("enabled") {
                if temperature.is_some_and(|value| value != 1.0) {
                    return Err(unsupported("temperature"));
                }
                if top_p.is_some() {
                    return Err(unsupported("top_p"));
                }
                reject_top_k(request, rules.model)?;
            }
        }
        ClaudeSampling::Unsupported => {
            if temperature.is_some() {
                return Err(unsupported("temperature"));
            }
            if top_p.is_some() {
                return Err(unsupported("top_p"));
            }
            reject_top_k(request, rules.model)?;
        }
        ClaudeSampling::Fable5 | ClaudeSampling::Fable51Plus => {
            if temperature.is_some_and(|value| value != 1.0) {
                return Err(unsupported("temperature"));
            }
            let valid_top_p = |value| match rules.sampling {
                ClaudeSampling::Fable5 => (0.99..1.0).contains(&value),
                _ => value == 0.99,
            };
            if top_p.is_some_and(|value| !valid_top_p(value)) {
                return Err(unsupported("top_p"));
            }
            if matches!(rules.sampling, ClaudeSampling::Fable51Plus)
                && temperature.is_some()
                && top_p.is_some()
            {
                return Err(claude_invalid(
                    format!(
                        "{} does not accept temperature and top_p together",
                        rules.model
                    ),
                    "top_p",
                ));
            }
            reject_top_k(request, rules.model)?;
        }
    }
    Ok(())
}

fn validate_claude_tool_choice(
    request: &UnifiedRequest,
    rules: &ClaudeRules,
) -> Result<(), ModelProfileError> {
    if rules.allow_forced_tool_choice {
        return Ok(());
    }
    if matches!(
        request.tool_choice.as_ref(),
        Some(UnifiedToolChoice::Required | UnifiedToolChoice::Function(_))
    ) {
        return Err(unsupported_capability(
            format!("{} rejects forced tool_choice", rules.model),
            "tool_choice",
        ));
    }
    Ok(())
}

fn claude_budget(
    fields: &Map<String, Value>,
    max_output_tokens: Option<i64>,
) -> Result<(), ModelProfileError> {
    let budget = fields
        .get("budget_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            claude_invalid(
                "thinking.budget_tokens is required for enabled thinking",
                "thinking.budget_tokens",
            )
        })?;
    if budget < 1024 {
        return Err(claude_invalid(
            "thinking.budget_tokens must be at least 1024",
            "thinking.budget_tokens",
        ));
    }
    if let Some(max) = max_output_tokens.filter(|max| budget >= *max as u64) {
        return Err(claude_invalid(
            format!("thinking.budget_tokens must be below max_tokens ({max})"),
            "thinking.budget_tokens",
        ));
    }
    Ok(())
}

fn reject_claude_budget(
    fields: &Map<String, Value>,
    rules: &ClaudeRules,
) -> Result<(), ModelProfileError> {
    if fields.get("budget_tokens").is_some() {
        return Err(claude_invalid(
            format!(
                "{} accepts no thinking budget for this thinking type",
                rules.model
            ),
            "thinking.budget_tokens",
        ));
    }
    Ok(())
}

fn claude_effort_exceeds_high(request: &UnifiedRequest) -> bool {
    request
        .options
        .reasoning_effort
        .as_ref()
        .and_then(|effort| effort.as_str())
        .is_some_and(|effort| matches!(effort, "xhigh" | "max"))
}

fn claude_invalid(message: impl Into<String>, param: &str) -> ModelProfileError {
    ModelProfileError::InvalidRequest {
        message: message.into(),
        param: Some(param.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use crate::models::ModelProfileError;
    use crate::provider::{ReasoningEffort, ReasoningEffortLevel};

    use serde_json::json;

    use super::{apply_gemini_reasoning_controls, gemini_budget_to_level, validate_named_effort};
    use crate::dialects::google_vertex::types::VertexThinkingLevel;

    #[test]
    fn gemini_budget_maps_each_range_to_its_level() {
        for (budget, expected) in [
            (0, VertexThinkingLevel::Low),
            (1, VertexThinkingLevel::Low),
            (2048, VertexThinkingLevel::Low),
            (2049, VertexThinkingLevel::Medium),
            (8192, VertexThinkingLevel::Medium),
            (8193, VertexThinkingLevel::High),
            (16384, VertexThinkingLevel::High),
        ] {
            assert_eq!(
                gemini_budget_to_level(budget, true, "m").expect("in range"),
                expected,
                "budget {budget}"
            );
        }
    }

    #[test]
    fn gemini_budget_above_the_top_range_uses_the_model_maximum() {
        assert_eq!(
            gemini_budget_to_level(16385, true, "m").expect("overflow"),
            VertexThinkingLevel::Xhigh
        );
        assert_eq!(
            gemini_budget_to_level(16385, false, "m").expect("overflow"),
            VertexThinkingLevel::High
        );
    }

    #[test]
    fn gemini_budget_rejects_only_negative_values() {
        for budget in [-1, -16384, i64::MIN] {
            assert!(
                matches!(
                    gemini_budget_to_level(budget, true, "m"),
                    Err(ModelProfileError::InvalidRequest { param: Some(param), .. })
                        if param == "thinking.budget_tokens"
                ),
                "budget {budget}"
            );
        }
    }

    fn gemini_include_thoughts(
        thinking: serde_json::Value,
    ) -> Result<Option<bool>, ModelProfileError> {
        use crate::api;
        use crate::provider::UnifiedSourceProtocol;
        let request = api::request_from_value(
            &serde_json::json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hello"}],
                "thinking": thinking
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse Chat request");
        let mut generation = None;
        apply_gemini_reasoning_controls(&request, &mut generation, "m", true)?;
        Ok(generation
            .and_then(|config| config.thinking_config)
            .and_then(|config| config.include_thoughts))
    }

    #[test]
    fn gemini_display_maps_to_include_thoughts() {
        assert_eq!(
            gemini_include_thoughts(json!({"type":"enabled","display":"summarized"})).expect("ok"),
            Some(true)
        );
        assert_eq!(
            gemini_include_thoughts(json!({"type":"enabled","display":"omitted"})).expect("ok"),
            Some(false)
        );
    }

    #[test]
    fn gemini_explicit_include_thoughts_wins_over_display() {
        assert_eq!(
            gemini_include_thoughts(
                json!({"type":"enabled","display":"omitted","include_thoughts":true})
            )
            .expect("ok"),
            Some(true)
        );
    }

    #[test]
    fn gemini_accepts_updates_display_and_ignores_it() {
        assert_eq!(
            gemini_include_thoughts(json!({"type":"enabled","display":"updates"})).expect("ok"),
            None
        );
    }

    #[test]
    fn gemini_rejects_unknown_display_values() {
        for display in ["unknown", ""] {
            assert!(
                matches!(
                    gemini_include_thoughts(json!({"type":"enabled","display":display})),
                    Err(ModelProfileError::UnsupportedCapability { param: Some(param), .. })
                        if param == "thinking.display"
                ),
                "display {display}"
            );
        }
    }

    #[test]
    fn validate_named_effort_accepts_supported_or_unclassified_values() {
        let supported = [ReasoningEffortLevel::Low, ReasoningEffortLevel::High];
        for effort in [
            None,
            Some(ReasoningEffort::Named(ReasoningEffortLevel::Low)),
            Some(ReasoningEffort::Other("provider-specific".to_owned())),
            Some(ReasoningEffort::Numeric(7.into())),
        ] {
            assert_eq!(
                validate_named_effort(effort.as_ref(), &supported, "public-model"),
                Ok(()),
                "effort: {effort:?}"
            );
        }
    }

    #[test]
    fn validate_named_effort_rejects_unsupported_level_with_public_diagnostic() {
        let supported = [ReasoningEffortLevel::Low, ReasoningEffortLevel::High];
        let effort = ReasoningEffort::Named(ReasoningEffortLevel::Medium);
        assert_eq!(
            validate_named_effort(Some(&effort), &supported, "public-model"),
            Err(ModelProfileError::UnsupportedCapability {
                message: "public-model does not support reasoning_effort `medium`; supported levels: low, high"
                    .to_owned(),
                param: Some("reasoning_effort".to_owned()),
            })
        );
    }
}
