//! AWS Bedrock Converse request, response, and stream-event mapping.

use std::collections::HashMap;

use aws_sdk_bedrockruntime::primitives::Blob;
use aws_sdk_bedrockruntime::types::{
    AnyToolChoice, AutoToolChoice, CachePointBlock, CachePointType, CacheTtl, ContentBlock,
    ContentBlockDelta, ConversationRole, InferenceConfiguration, Message as ConverseMessage,
    ReasoningContentBlock, ReasoningTextBlock, SpecificToolChoice, StopReason, SystemContentBlock,
    TokenUsage, Tool as ConverseTool, ToolChoice as ConverseToolChoice, ToolConfiguration,
    ToolInputSchema, ToolResultBlock, ToolResultContentBlock, ToolResultStatus, ToolSpecification,
    ToolUseBlock,
};
use aws_smithy_types::Document;
use base64::Engine;
use serde_json::{Map, Value, json};

use crate::openai_types::{
    ChatCompletionRequest, Content, ContentPart, ReasoningBlock, Role, ToolChoice as IrToolChoice,
};
use crate::provider::{FinishReason, ProviderError, ToolCall, UnifiedEvent, UnifiedResponse};
use crate::provider::{
    UnifiedCacheControl, UnifiedContentPart, UnifiedContentPartKind, UnifiedInputItem,
    UnifiedInputItemKind, UnifiedMediaSource, UnifiedRequest, UnifiedRole, UnifiedSourceProtocol,
    UnifiedToolChoice, UnifiedToolKind, UnifiedToolOutput,
};
use crate::provider::{
    UnifiedContentDelta, UnifiedEnding, UnifiedEventKind, UnifiedEventTarget, UnifiedItemDelta,
    UnifiedOutputItem, UnifiedOutputItemKind, UnifiedPartLocation, UnifiedUsageUpdate,
};
use crate::usage_handler::EndpointUsage;
use crate::usage_types::{MessagesCacheCreation, MessagesUsage};

// ---------------------------------------------------------------------------
// IR -> Converse request
// ---------------------------------------------------------------------------

/// Yomo-owned Bedrock Converse request shape exposed to model profiles.
#[derive(Debug, Clone, Default)]
pub struct BedrockConverseRequest {
    /// Bedrock `messages` array in wire-compatible JSON form.
    pub messages: Vec<Value>,
    /// Optional Bedrock `system` blocks in wire-compatible JSON form.
    pub system: Option<Vec<Value>>,
    /// Optional Bedrock `toolConfig` object in wire-compatible JSON form.
    pub tool_config: Option<Value>,
    /// Bedrock `inferenceConfig` object in wire-compatible JSON form.
    pub inference_config: Value,
    /// Optional additional model-specific fields in wire-compatible JSON form.
    pub additional_model_request_fields: Option<Value>,
}

/// SDK request values used only inside the Bedrock dialect implementation.
#[derive(Debug)]
pub struct ConverseRequestParts {
    pub(super) messages: Vec<ConverseMessage>,
    pub(super) system: Option<Vec<SystemContentBlock>>,
    pub(super) tool_config: Option<ToolConfiguration>,
    pub(super) inference: InferenceConfiguration,
    pub(super) additional_model_request_fields: Option<Document>,
}

/// Convert a public yomo Bedrock request shape to AWS SDK structures.
pub(crate) fn bedrock_request_to_sdk_parts(
    request: BedrockConverseRequest,
) -> Result<ConverseRequestParts, String> {
    let messages = request
        .messages
        .iter()
        .map(bedrock_message_from_value)
        .collect::<Result<Vec<_>, _>>()?;
    if messages.is_empty() {
        return Err("Bedrock Converse requires at least one message".into());
    }
    let system = request
        .system
        .map(|blocks| {
            blocks
                .iter()
                .map(|block| {
                    block["text"]
                        .as_str()
                        .map(|text| SystemContentBlock::Text(text.to_owned()))
                        .ok_or_else(|| "Bedrock system block requires text".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let tool_config = request
        .tool_config
        .as_ref()
        .map(bedrock_tool_config_from_value)
        .transpose()?;
    let inference = bedrock_inference_from_value(&request.inference_config)?;
    let additional_model_request_fields = request
        .additional_model_request_fields
        .as_ref()
        .map(json_value_to_document);

    Ok(ConverseRequestParts {
        messages,
        system,
        tool_config,
        inference,
        additional_model_request_fields,
    })
}

fn bedrock_message_from_value(value: &Value) -> Result<ConverseMessage, String> {
    let role = match value["role"].as_str() {
        Some("user") => ConversationRole::User,
        Some("assistant") => ConversationRole::Assistant,
        _ => return Err("Bedrock message role must be user or assistant".into()),
    };
    let content = value["content"]
        .as_array()
        .ok_or_else(|| "Bedrock message requires a content array".to_owned())?
        .iter()
        .map(bedrock_content_block_from_value)
        .collect::<Result<Vec<_>, _>>()?;
    converse_message(role, content)
}

fn bedrock_content_block_from_value(value: &Value) -> Result<ContentBlock, String> {
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        return Ok(ContentBlock::Text(text.to_owned()));
    }
    if let Some(image) = value.get("image") {
        let format = image["format"]
            .as_str()
            .ok_or_else(|| "Bedrock image requires a format".to_owned())?;
        let data = image["source"]["bytes"]
            .as_str()
            .ok_or_else(|| "Bedrock image requires base64 source bytes".to_owned())?;
        return image_url_to_block(&format!("data:image/{format};base64,{data}"));
    }
    if let Some(reasoning) = value.get("reasoningContent") {
        if let Some(text) = reasoning.get("reasoningText") {
            let reasoning_text = text["text"]
                .as_str()
                .ok_or_else(|| "Bedrock reasoningText requires text".to_owned())?;
            let signature = text_value(text, "signature")
                .ok_or_else(|| "Bedrock reasoningText requires signature".to_owned())?;
            let block = ReasoningTextBlock::builder()
                .text(reasoning_text)
                .signature(signature)
                .build()
                .map_err(|error| error.to_string())?;
            return Ok(ContentBlock::ReasoningContent(
                ReasoningContentBlock::ReasoningText(block),
            ));
        }
        if let Some(data) = reasoning.get("redactedContent").and_then(Value::as_str) {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|error| error.to_string())?;
            return Ok(ContentBlock::ReasoningContent(
                ReasoningContentBlock::RedactedContent(Blob::new(bytes)),
            ));
        }
        return Err("Bedrock reasoningContent has no supported block".into());
    }
    if let Some(tool_use) = value.get("toolUse") {
        let call_id = text_value(tool_use, "toolUseId")
            .ok_or_else(|| "Bedrock toolUse requires toolUseId".to_owned())?;
        let name = text_value(tool_use, "name")
            .ok_or_else(|| "Bedrock toolUse requires name".to_owned())?;
        let input = tool_use.get("input").cloned().unwrap_or_else(|| json!({}));
        let block = ToolUseBlock::builder()
            .tool_use_id(call_id)
            .name(name)
            .input(json_value_to_document(&input))
            .build()
            .map_err(|error| error.to_string())?;
        return Ok(ContentBlock::ToolUse(block));
    }
    if let Some(tool_result) = value.get("toolResult") {
        let tool_use_id = text_value(tool_result, "toolUseId")
            .ok_or_else(|| "Bedrock toolResult requires toolUseId".to_owned())?;
        let content = tool_result["content"]
            .as_array()
            .ok_or_else(|| "Bedrock toolResult requires a content array".to_owned())?
            .iter()
            .map(|part| {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    Ok(ToolResultContentBlock::Text(text.to_owned()))
                } else if let Some(value) = part.get("json") {
                    Ok(ToolResultContentBlock::Json(json_value_to_document(value)))
                } else {
                    Err("Bedrock toolResult supports text and json content".to_owned())
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let status = match tool_result.get("status") {
            None | Some(Value::Null) => Some(ToolResultStatus::Success),
            Some(value) => match value.as_str() {
                Some("error") => Some(ToolResultStatus::Error),
                Some("success") => Some(ToolResultStatus::Success),
                _ => return Err("Bedrock toolResult status must be error or success".into()),
            },
        };
        let block = ToolResultBlock::builder()
            .tool_use_id(tool_use_id)
            .set_content(Some(content))
            .set_status(status)
            .build()
            .map_err(|error| error.to_string())?;
        return Ok(ContentBlock::ToolResult(block));
    }
    Err("unsupported Bedrock content block".into())
}

fn bedrock_tool_config_from_value(value: &Value) -> Result<ToolConfiguration, String> {
    let tools = value["tools"]
        .as_array()
        .ok_or_else(|| "Bedrock toolConfig requires tools".to_owned())?
        .iter()
        .map(|tool| {
            let spec = &tool["toolSpec"];
            let name = text_value(spec, "name")
                .ok_or_else(|| "Bedrock toolSpec requires name".to_owned())?;
            let input = spec
                .get("inputSchema")
                .and_then(|schema| schema.get("json"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let description = match spec.get("description") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_str()
                        .ok_or_else(|| "Bedrock toolSpec description must be a string".to_owned())?
                        .to_owned(),
                ),
            };
            let specification = ToolSpecification::builder()
                .name(name)
                .set_description(description)
                .input_schema(ToolInputSchema::Json(json_value_to_document(&input)))
                .build()
                .map_err(|error| error.to_string())?;
            Ok(ConverseTool::ToolSpec(specification))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let choice = value
        .get("toolChoice")
        .map(bedrock_tool_choice_from_value)
        .transpose()?;
    let mut builder = ToolConfiguration::builder().set_tools(Some(tools));
    if let Some(choice) = choice {
        builder = builder.tool_choice(choice);
    }
    builder.build().map_err(|error| error.to_string())
}

fn bedrock_tool_choice_from_value(value: &Value) -> Result<ConverseToolChoice, String> {
    if value.get("auto").is_some() {
        return Ok(ConverseToolChoice::Auto(AutoToolChoice::builder().build()));
    }
    if value.get("any").is_some() {
        return Ok(ConverseToolChoice::Any(AnyToolChoice::builder().build()));
    }
    if let Some(tool) = value.get("tool") {
        let name = text_value(tool, "name")
            .ok_or_else(|| "Bedrock toolChoice.tool requires name".to_owned())?;
        return SpecificToolChoice::builder()
            .name(name)
            .build()
            .map(ConverseToolChoice::Tool)
            .map_err(|error| error.to_string());
    }
    Err("unsupported Bedrock toolChoice".into())
}

fn bedrock_inference_from_value(value: &Value) -> Result<InferenceConfiguration, String> {
    let max_tokens = match value.get("maxTokens") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let value = value
                .as_i64()
                .ok_or_else(|| "Bedrock maxTokens must be an integer".to_owned())?;
            Some(i32::try_from(value).map_err(|error| error.to_string())?)
        }
    };
    let temperature = optional_bedrock_float(value, "temperature")?;
    let top_p = optional_bedrock_float(value, "topP")?;
    let stop_sequences = value
        .get("stopSequences")
        .map(|value| {
            value
                .as_array()
                .ok_or_else(|| "Bedrock stopSequences must be an array".to_owned())?
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "Bedrock stopSequences values must be strings".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    Ok(InferenceConfiguration::builder()
        .set_max_tokens(max_tokens)
        .set_temperature(temperature)
        .set_top_p(top_p)
        .set_stop_sequences(stop_sequences)
        .build())
}

fn optional_bedrock_float(value: &Value, key: &str) -> Result<Option<f32>, String> {
    let Some(value) = value.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let value = value
        .as_f64()
        .ok_or_else(|| format!("Bedrock {key} must be a number"))? as f32;
    if !value.is_finite() {
        return Err(format!("Bedrock {key} must be finite"));
    }
    Ok(Some(value))
}

fn text_value(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

const BEDROCK_THINKING_BLOCK_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const BEDROCK_THINKING_BLOCK_BINDING_MODELS: [&str; 7] = [
    "claude-fable-5-1",
    "claude-fable-5-2",
    "claude-haiku-5-5",
    "claude-mythos-5-1",
    "claude-mythos-5-2",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
];

const DEFAULT_CLAUDE_MAX_TOKENS: i32 = 65_536;

// Amazon Bedrock documents these capabilities separately. Match the actual
// deployment ID, including AWS system inference profiles, not the public alias.
// https://docs.aws.amazon.com/bedrock/latest/userguide/prompt-caching.html
const CLAUDE_AUTOMATIC_CACHE_MODELS: &[&str] = &[
    "claude-haiku-4-5-20251001-v1:0",
    "claude-sonnet-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-opus-5-5",
    "claude-sonnet-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
];
const CLAUDE_EXPLICIT_ONLY_CACHE_MODELS: &[&str] = &[
    "claude-opus-4-5-20251101-v1:0",
    "claude-opus-4-6-v1",
    "claude-fable-5",
    "claude-fable-5-1",
    "claude-fable-5-2",
    "claude-mythos-5",
    "claude-mythos-5-1",
    "claude-mythos-5-2",
];

fn claude_model_name(model: &str) -> Option<&str> {
    let id = if model.starts_with("arn:") {
        let (resource, id) = model.rsplit_once('/')?;
        if !(resource.ends_with(":foundation-model") || resource.ends_with(":inference-profile")) {
            return None;
        }
        id
    } else {
        model
    };
    if id.starts_with("claude-") {
        return Some(id);
    }
    let id = id.strip_prefix("anthropic.").or_else(|| {
        let (scope, id) = id.split_once('.')?;
        matches!(
            scope,
            "global" | "us" | "eu" | "apac" | "au" | "jp" | "ca" | "us-gov"
        )
        .then_some(id)?
        .strip_prefix("anthropic.")
    })?;
    id.starts_with("claude-").then_some(id)
}

fn is_opaque_inference_target(model: &str) -> bool {
    if model.starts_with("arn:") {
        return model
            .rsplit_once('/')
            .is_some_and(|(resource, _)| resource.ends_with(":application-inference-profile"));
    }
    // Application profiles can also be invoked by their bare ID.
    !model.contains('.') && claude_model_name(model).is_none()
}

fn supports_cache_points(model: &str) -> bool {
    claude_model_name(model).is_some_and(|name| {
        CLAUDE_AUTOMATIC_CACHE_MODELS.contains(&name)
            || CLAUDE_EXPLICIT_ONLY_CACHE_MODELS.contains(&name)
    })
}

// Claude supports a system role in conversation history on Opus 4.8 and
// later releases. Do not hoist it: that changes what earlier turns saw.
fn supports_history_system_messages(model: &str) -> bool {
    matches!(
        claude_model_name(model),
        Some(
            "claude-opus-4-8"
                | "claude-opus-5"
                | "claude-opus-5-5"
                | "claude-sonnet-5"
                | "claude-sonnet-5-5"
                | "claude-haiku-5-5"
                | "claude-fable-5"
                | "claude-fable-5-1"
                | "claude-fable-5-2"
                | "claude-mythos-5"
                | "claude-mythos-5-1"
                | "claude-mythos-5-2"
        )
    )
}

fn top_level_cache_control(request: &UnifiedRequest) -> Option<&Value> {
    request
        .source_extensions
        .as_ref()
        .and_then(|extensions| extensions.fields.get("cache_control"))
        .filter(|value| !value.is_null())
}

/// Build Claude extension fields for Bedrock Converse.
///
/// Profiles validate model-specific constraints before encoding. Bedrock
/// inference config carries temperature and top-p, while top-k is an extension.
pub fn additional_model_request_fields(
    request: &UnifiedRequest,
    bedrock_model: &str,
) -> Result<Option<Document>, String> {
    let messages_cache = (request.source_protocol == Some(UnifiedSourceProtocol::Messages))
        .then(|| top_level_cache_control(request))
        .flatten();
    if messages_cache.is_some()
        && claude_model_name(bedrock_model).map_or_else(
            || !is_opaque_inference_target(bedrock_model),
            |name| CLAUDE_EXPLICIT_ONLY_CACHE_MODELS.contains(&name),
        )
    {
        return Err("top-level cache_control is not supported by this Bedrock model; use block-level cache_control instead".into());
    }
    // An application inference profile can hide its model. Do not add our own
    // controls for it, but let upstream validate a native caller's request.
    if !bedrock_model.to_ascii_lowercase().contains("claude") {
        return Ok(messages_cache.map(|cache| {
            Document::Object(HashMap::from([(
                "cache_control".into(),
                json_value_to_document(cache),
            )]))
        }));
    }
    passthrough_claude_fields(request, bedrock_model, messages_cache)
}

fn passthrough_claude_fields(
    request: &UnifiedRequest,
    bedrock_model: &str,
    messages_cache: Option<&Value>,
) -> Result<Option<Document>, String> {
    let mut fields = Map::new();
    if let Some(cache) = messages_cache {
        fields.insert("cache_control".into(), cache.clone());
    }
    let extension_top_k = request
        .source_extensions
        .as_ref()
        .and_then(|extensions| extensions.fields.get("top_k"))
        .filter(|value| !value.is_null());
    if let Some(value) = request
        .options
        .top_k
        .or_else(|| extension_top_k.and_then(Value::as_i64))
    {
        if value < 0 {
            return Err("top_k must be a non-negative integer".to_owned());
        }
        fields.insert("top_k".into(), json!(value));
    } else if extension_top_k.is_some() {
        return Err("top_k must be a non-negative integer".to_owned());
    }
    if let Some(effort) = request
        .options
        .reasoning_effort
        .as_ref()
        .map(|effort| {
            effort.as_str().ok_or_else(|| {
                "numeric reasoning_effort is not supported by Bedrock Converse".to_owned()
            })
        })
        .transpose()?
    {
        fields.insert("output_config".into(), json!({"effort": effort}));
    }
    if let Some(betas) = request
        .source_extensions
        .as_ref()
        .filter(|extensions| extensions.protocol == UnifiedSourceProtocol::Messages)
        .and_then(|extensions| extensions.fields.get("anthropic_beta"))
    {
        fields.insert("anthropic_beta".into(), betas.clone());
    }
    if let Some(thinking) = &request.options.thinking {
        let mut thinking = thinking.clone();
        let add_binding_beta =
            normalize_bedrock_thinking_block_binding(&mut thinking, bedrock_model);
        fields.insert("thinking".into(), thinking);
        if add_binding_beta {
            let betas = fields
                .entry("anthropic_beta")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(betas) = betas.as_array_mut()
                && !betas
                    .iter()
                    .any(|beta| beta.as_str() == Some(BEDROCK_THINKING_BLOCK_BINDING_BETA))
            {
                betas.push(Value::String(
                    BEDROCK_THINKING_BLOCK_BINDING_BETA.to_owned(),
                ));
            }
        }
    }
    claude_fields_to_document(fields)
}

/// Preserve `thinking.block_binding` only for Bedrock models that accept the
/// beta; return true when the required beta must be present upstream.
fn normalize_bedrock_thinking_block_binding(thinking: &mut Value, bedrock_model: &str) -> bool {
    let Some(fields) = thinking.as_object_mut() else {
        return false;
    };
    if !fields.contains_key("block_binding") {
        return false;
    }

    let model_name = bedrock_model.rsplit('.').next().unwrap_or(bedrock_model);
    let supported = BEDROCK_THINKING_BLOCK_BINDING_MODELS.contains(&model_name)
        && (!matches!(model_name, "claude-haiku-5-5" | "claude-sonnet-5-5")
            || fields.get("type").and_then(Value::as_str) == Some("adaptive"));
    if supported {
        return true;
    }

    fields.remove("block_binding");
    false
}

fn claude_fields_to_document(fields: Map<String, Value>) -> Result<Option<Document>, String> {
    if fields.is_empty() {
        Ok(None)
    } else {
        Ok(Some(json_value_to_document(&Value::Object(fields))))
    }
}

fn is_empty_reasoning_placeholder(
    summary: &[Value],
    content: Option<&[UnifiedContentPart]>,
    encrypted_content: Option<&str>,
) -> bool {
    encrypted_content.is_none()
        && content.is_none_or(|parts| {
            parts.iter().all(|part| match &part.kind {
                UnifiedContentPartKind::Text { text, .. }
                | UnifiedContentPartKind::Thinking { text, .. } => text.is_empty(),
                _ => false,
            })
        })
        && summary.iter().all(|part| {
            part.get("text").and_then(Value::as_str) == Some("")
                && part
                    .as_object()
                    .is_some_and(|fields| fields.keys().all(|key| key == "type" || key == "text"))
        })
}

fn new_cache_point(ttl: Option<CacheTtl>) -> CachePointBlock {
    CachePointBlock::builder()
        .r#type(CachePointType::Default)
        .set_ttl(ttl)
        .build()
        .expect("cache point block carries its required type")
}

const UNSUPPORTED_OPENAI_CACHE_BREAKPOINT: &str = "prompt_cache_breakpoint is not supported by Bedrock Converse; omit it to use automatic prefix caching";

/// Converse cache checkpoint for a native or compatible Anthropic cache hint.
///
/// Anthropic and OpenAI-compatible clients mark the end of a cacheable prefix
/// with `cache_control`; Converse instead requires an explicit `cachePoint`
/// element placed right after the marked block. OpenAI breakpoints have a
/// different retention contract and cannot be translated the same way.
fn cache_point_block(
    cache: Option<&UnifiedCacheControl>,
) -> Result<Option<CachePointBlock>, String> {
    match cache {
        Some(UnifiedCacheControl::Responses(value)) if !value.is_null() => {
            Err(UNSUPPORTED_OPENAI_CACHE_BREAKPOINT.into())
        }
        Some(
            UnifiedCacheControl::Messages(value) | UnifiedCacheControl::ChatCompletions(value),
        ) => anthropic_cache_point(value),
        _ => Ok(None),
    }
}

fn anthropic_cache_point(value: &Value) -> Result<Option<CachePointBlock>, String> {
    if value.is_null() {
        return Ok(None);
    }
    if value.get("type").and_then(Value::as_str) != Some("ephemeral") {
        return Err("Bedrock Converse cache_control.type must be ephemeral".into());
    }
    let ttl = match value
        .get("ttl")
        .filter(|value| !value.is_null())
        .map(Value::as_str)
    {
        Some(Some("5m")) => Some(CacheTtl::FiveMinutes),
        Some(Some("1h")) => Some(CacheTtl::OneHour),
        None => None,
        _ => return Err("Bedrock Converse cache_control.ttl must be 5m or 1h".into()),
    };
    Ok(Some(new_cache_point(ttl)))
}

fn is_native_system_message(request: &UnifiedRequest, item: &UnifiedInputItem) -> bool {
    request.source_protocol == Some(UnifiedSourceProtocol::Messages)
        && item
            .message
            .as_ref()
            .is_some_and(|message| message.role == UnifiedRole::System)
        && matches!(
            item.kind,
            UnifiedInputItemKind::Message {
                role: UnifiedRole::System,
                ..
            }
        )
}

fn history_system_cache_point(item: &UnifiedInputItem) -> Result<Option<CachePointBlock>, String> {
    let Some(extensions) = item
        .source_extensions
        .as_ref()
        .filter(|extensions| extensions.protocol == UnifiedSourceProtocol::Messages)
    else {
        return Ok(None);
    };
    let fields = &extensions.fields;
    if fields
        .get("clear_at")
        .is_some_and(|value| !value.is_null() && value != "never")
    {
        return Err("mid-conversation system clear_at is not supported by Bedrock Converse".into());
    }
    if fields
        .get("output_config")
        .is_some_and(|value| !value.is_null() && !value.as_object().is_some_and(Map::is_empty))
    {
        return Err(
            "mid-conversation system output_config is not supported by Bedrock Converse".into(),
        );
    }
    fields
        .get("cache_control")
        .map_or(Ok(None), anthropic_cache_point)
}

fn reject_openai_breakpoints(request: &UnifiedRequest) -> Result<(), String> {
    for item in request.instructions.iter().flatten().chain(&request.input) {
        let parts = match &item.kind {
            UnifiedInputItemKind::Message { content, .. } => content.as_slice(),
            UnifiedInputItemKind::FunctionCallOutput {
                output: UnifiedToolOutput::Content(content),
                ..
            } => content.as_slice(),
            UnifiedInputItemKind::Reasoning { content, .. } => {
                content.as_deref().unwrap_or_default()
            }
            _ => &[],
        };
        for part in parts {
            // The Chat parser keeps this OpenAI extension on the original block.
            if matches!(&part.cache_control, Some(UnifiedCacheControl::Responses(value)) if !value.is_null())
                || part.source_extensions.as_ref().is_some_and(|extensions| {
                    extensions.protocol == UnifiedSourceProtocol::ChatCompletions
                        && extensions
                            .fields
                            .get("prompt_cache_breakpoint")
                            .is_some_and(|value| !value.is_null())
                })
            {
                return Err(UNSUPPORTED_OPENAI_CACHE_BREAKPOINT.into());
            }
        }
    }
    Ok(())
}

fn allows_openai_auto_caching(request: &UnifiedRequest) -> Result<bool, String> {
    if !matches!(
        request.source_protocol,
        Some(UnifiedSourceProtocol::ChatCompletions | UnifiedSourceProtocol::Responses)
    ) {
        return Ok(false);
    }
    if top_level_cache_control(request).is_some() {
        return Err(
            "top-level cache_control requires the Messages protocol on Bedrock Converse".into(),
        );
    }
    let options = request
        .source_extensions
        .as_ref()
        .and_then(|extensions| extensions.fields.get("prompt_cache_options"))
        .filter(|options| !options.is_null());
    if let Some(options) = options {
        if !options.is_object() {
            return Err("prompt_cache_options must be an object".into());
        }
        if options.get("ttl").is_some_and(|ttl| !ttl.is_null()) {
            return Err("prompt_cache_options.ttl is not supported by Bedrock Converse; omit it to use the default cache TTL".into());
        }
    }
    let mode = options
        .and_then(|options| options.get("mode"))
        .filter(|mode| !mode.is_null());
    reject_openai_breakpoints(request)?;
    match mode.map(Value::as_str) {
        None | Some(Some("implicit")) => Ok(true),
        Some(Some("explicit")) => Ok(false),
        _ => Err("prompt_cache_options.mode must be implicit or explicit".into()),
    }
}

/// Encode a request for a concrete Bedrock deployment, including its caching policy.
pub(super) fn unified_to_model_converse_request(
    request: &UnifiedRequest,
    bedrock_model: &str,
) -> Result<ConverseRequestParts, String> {
    let supports_cache = supports_cache_points(bedrock_model);
    let auto_cache = allows_openai_auto_caching(request)? && supports_cache;
    let default_max_tokens = claude_model_name(bedrock_model).map(|_| DEFAULT_CLAUDE_MAX_TOKENS);
    let mut parts =
        unified_to_converse_request_with_default_max_tokens(request, default_max_tokens)?;
    if supports_cache
        && !supports_history_system_messages(bedrock_model)
        && parts
            .messages
            .iter()
            .any(|message| message.role().as_str() == "system")
    {
        return Err("Unexpected role \"system\" in messages: this Bedrock model does not support mid-conversation system messages".into());
    }
    parts.additional_model_request_fields =
        additional_model_request_fields(request, bedrock_model)?;
    if auto_cache && !has_encoded_cache_points(&parts) {
        add_openai_cache_points(&mut parts);
    }
    Ok(parts)
}

fn has_encoded_cache_points(parts: &ConverseRequestParts) -> bool {
    parts
        .system
        .iter()
        .flatten()
        .any(|block| matches!(block, SystemContentBlock::CachePoint(_)))
        || parts.tool_config.as_ref().is_some_and(|config| {
            config
                .tools()
                .iter()
                .any(|tool| matches!(tool, ConverseTool::CachePoint(_)))
        })
        || parts
            .messages
            .iter()
            .flat_map(ConverseMessage::content)
            .any(|block| matches!(block, ContentBlock::CachePoint(_)))
}

fn add_openai_cache_points(parts: &mut ConverseRequestParts) {
    // Bedrock evaluates tools before system, so the system point covers both.
    if let Some(system) = parts.system.as_mut().filter(|system| !system.is_empty()) {
        system.push(SystemContentBlock::CachePoint(new_cache_point(None)));
    } else if let Some(tools) = parts
        .tool_config
        .as_mut()
        .filter(|config| !config.tools.is_empty())
    {
        tools
            .tools
            .push(ConverseTool::CachePoint(new_cache_point(None)));
    }

    // Append after the whole user message, including a batch of tool results.
    // Do not move the point back across an assistant prefill or its reasoning.
    if let Some(message) = parts.messages.last_mut()
        && message.role == ConversationRole::User
        && matches!(
            message.content.last(),
            Some(ContentBlock::Text(_) | ContentBlock::Image(_) | ContentBlock::ToolResult(_))
        )
    {
        message
            .content
            .push(ContentBlock::CachePoint(new_cache_point(None)));
    }
}

/// Encode ordered unified items directly, preserving thinking signatures and
/// interleaved function calls rather than projecting through a Chat request.
pub fn unified_to_converse_request(
    request: &UnifiedRequest,
) -> Result<ConverseRequestParts, String> {
    unified_to_converse_request_with_default_max_tokens(request, None)
}

fn unified_to_converse_request_with_default_max_tokens(
    request: &UnifiedRequest,
    default_max_tokens: Option<i32>,
) -> Result<ConverseRequestParts, String> {
    let mut messages: Vec<ConverseMessage> = Vec::new();
    let mut system = Vec::new();
    let mut current: Option<ConverseMessageParts<'_>> = None;
    let native_messages = request.source_protocol == Some(UnifiedSourceProtocol::Messages);
    for item in request.instructions.iter().flatten().chain(&request.input) {
        let boundary = item
            .message
            .as_ref()
            .map(|message| message.message_id.as_str());
        if let UnifiedInputItemKind::Reasoning {
            summary,
            content,
            encrypted_content,
        } = &item.kind
        {
            if is_empty_reasoning_placeholder(
                summary,
                content.as_deref(),
                encrypted_content.as_deref(),
            ) {
                continue;
            }
            return Err("provider reasoning history cannot be represented".into());
        }
        let (role, blocks) = match &item.kind {
            UnifiedInputItemKind::Message { content, .. }
                if is_native_system_message(request, item) =>
            {
                let mut blocks = Vec::new();
                let message_point = history_system_cache_point(item)?;
                for part in content {
                    let UnifiedContentPartKind::Text { text, .. } = &part.kind else {
                        return Err("mid-conversation system content requires text".into());
                    };
                    append_message_text(&mut blocks, text, part.cache_control.as_ref())?;
                }
                append_message_cache_point(&mut blocks, message_point)?;
                if blocks.is_empty() {
                    return Err(
                        "mid-conversation system content must contain at least one text block"
                            .into(),
                    );
                }
                // Older SDKs encode this role via their forward-compatible enum value.
                (ConversationRole::from("system"), blocks)
            }
            UnifiedInputItemKind::Message {
                role: UnifiedRole::System | UnifiedRole::Developer,
                content,
                ..
            } => {
                for part in content {
                    let UnifiedContentPartKind::Text { text, .. } = &part.kind else {
                        return Err("system content requires text".into());
                    };
                    if !text.is_empty() {
                        system.push(SystemContentBlock::Text(text.clone()));
                    }
                    if let Some(point) = cache_point_block(part.cache_control.as_ref())? {
                        match system.last() {
                            Some(SystemContentBlock::CachePoint(existing)) => {
                                check_checkpoint_ttl(existing, &point)?;
                            }
                            Some(_) => system.push(SystemContentBlock::CachePoint(point)),
                            None => return Err("cache_control on empty system text has no preceding system content in Bedrock Converse".into()),
                        }
                    }
                }
                continue;
            }
            UnifiedInputItemKind::Message { role, content, .. } => {
                let role = match role {
                    UnifiedRole::Assistant => ConversationRole::Assistant,
                    UnifiedRole::User => ConversationRole::User,
                    _ => {
                        return Err("tool results require function_call_output items".into());
                    }
                };
                let blocks =
                    conversation_content(&mut current, &role, boundary, content, native_messages)?;
                (role, blocks)
            }
            UnifiedInputItemKind::FunctionCall {
                call_id,
                name,
                arguments,
                cache_control,
                ..
            } => {
                let input: Value = serde_json::from_str(arguments)
                    .map_err(|error| format!("invalid function arguments: {error}"))?;
                let block = ToolUseBlock::builder()
                    .tool_use_id(call_id)
                    .name(name)
                    .input(json_value_to_document(&input))
                    .build()
                    .map_err(|error| error.to_string())?;
                (
                    ConversationRole::Assistant,
                    block_with_cache_point(
                        ContentBlock::ToolUse(block),
                        cache_point_block(cache_control.as_ref())?,
                    ),
                )
            }
            UnifiedInputItemKind::FunctionCallOutput {
                call_id,
                output,
                is_error,
                cache_control,
                ..
            } => {
                let (content, tail_point) = tool_result_content(output)?;
                let outer_point = cache_point_block(cache_control.as_ref())?;
                if let (Some(outer), Some(tail)) = (&outer_point, &tail_point) {
                    check_checkpoint_ttl(outer, tail)?;
                }
                let block = ToolResultBlock::builder()
                    .tool_use_id(call_id)
                    .set_content(Some(content))
                    .set_status(is_error.map(|error| {
                        if error {
                            ToolResultStatus::Error
                        } else {
                            ToolResultStatus::Success
                        }
                    }))
                    .build()
                    .map_err(|error| error.to_string())?;
                (
                    ConversationRole::User,
                    block_with_cache_point(
                        ContentBlock::ToolResult(block),
                        outer_point.or(tail_point),
                    ),
                )
            }
            _ => return Err("input item cannot be represented".into()),
        };
        if !same_converse_message(current.as_ref(), &role, boundary) {
            if let Some((role, _, blocks)) = current.take() {
                if !blocks.is_empty() {
                    messages.push(converse_message(role, blocks)?);
                }
            }
            current = Some((role, boundary, Vec::new()));
        }
        if let Some((_, _, content)) = &mut current {
            content.extend(blocks);
        }
    }
    if let Some((role, _, blocks)) = current {
        if !blocks.is_empty() {
            messages.push(converse_message(role, blocks)?);
        }
    }
    if messages.is_empty() {
        return Err("request has no convertible messages".into());
    }
    if messages[0].role().as_str() == "system" {
        return Err("Unexpected role \"system\" as the first Bedrock Converse message after empty content was removed; use top-level system for opening instructions".into());
    }
    let mut tools = Vec::new();
    for tool in request.tools.iter().flatten() {
        let UnifiedToolKind::Function {
            name,
            description,
            parameters,
            ..
        } = &tool.kind
        else {
            return Err("cannot encode non-function tools".into());
        };
        let spec = ToolSpecification::builder()
            .name(name)
            .set_description(description.clone())
            .input_schema(ToolInputSchema::Json(json_value_to_document(parameters)))
            .build()
            .map_err(|error| error.to_string())?;
        tools.push(ConverseTool::ToolSpec(spec));
        if let Some(cache_point) = cache_point_block(tool.cache_control.as_ref())? {
            tools.push(ConverseTool::CachePoint(cache_point));
        }
    }
    let tool_config =
        if tools.is_empty() || matches!(request.tool_choice, Some(UnifiedToolChoice::None)) {
            None
        } else {
            let choice = match &request.tool_choice {
                None | Some(UnifiedToolChoice::Auto) => {
                    ConverseToolChoice::Auto(AutoToolChoice::builder().build())
                }
                Some(UnifiedToolChoice::Required) => {
                    ConverseToolChoice::Any(AnyToolChoice::builder().build())
                }
                Some(UnifiedToolChoice::Function(name)) => ConverseToolChoice::Tool(
                    SpecificToolChoice::builder()
                        .name(name)
                        .build()
                        .map_err(|error| error.to_string())?,
                ),
                _ => return Err("tool-choice mapping is not established".into()),
            };
            Some(
                ToolConfiguration::builder()
                    .set_tools(Some(tools))
                    .tool_choice(choice)
                    .build()
                    .map_err(|error| error.to_string())?,
            )
        };
    let max_tokens = request
        .options
        .max_output_tokens
        .map(i32::try_from)
        .transpose()
        .map_err(|error| error.to_string())?
        .or(default_max_tokens);
    let inference = InferenceConfiguration::builder()
        .set_max_tokens(max_tokens)
        .set_temperature(request.options.temperature.map(|value| value as f32))
        .set_top_p(request.options.top_p.map(|value| value as f32))
        .set_stop_sequences(request.options.stop_sequences.clone())
        .build();
    Ok(ConverseRequestParts {
        messages,
        system: (!system.is_empty()).then_some(system),
        tool_config,
        inference,
        additional_model_request_fields: None,
    })
}

type ConverseMessageParts<'a> = (ConversationRole, Option<&'a str>, Vec<ContentBlock>);

fn same_converse_message(
    current: Option<&ConverseMessageParts<'_>>,
    role: &ConversationRole,
    boundary: Option<&str>,
) -> bool {
    current.is_some_and(|(previous_role, previous_boundary, _)| {
        previous_role == role
            && (*role == ConversationRole::Assistant
                || (boundary.is_some() && *previous_boundary == boundary))
    })
}

fn conversation_content(
    current: &mut Option<ConverseMessageParts<'_>>,
    role: &ConversationRole,
    boundary: Option<&str>,
    parts: &[UnifiedContentPart],
    native_messages: bool,
) -> Result<Vec<ContentBlock>, String> {
    let joins_current = same_converse_message(current.as_ref(), role, boundary);
    let mut blocks = Vec::new();
    for part in parts {
        match &part.kind {
            UnifiedContentPartKind::Text { text, .. } => {
                if text.is_empty()
                    && blocks.is_empty()
                    && joins_current
                    && let Some((_, _, previous)) = current.as_mut()
                {
                    // Messages parsing can split the same wire message into multiple IR items.
                    append_message_text(previous, text, part.cache_control.as_ref())?;
                } else {
                    append_message_text(&mut blocks, text, part.cache_control.as_ref())?;
                }
            }
            UnifiedContentPartKind::Thinking { text, signature }
                if text.is_empty()
                    && (!native_messages || signature.as_deref().is_none_or(str::is_empty)) => {}
            UnifiedContentPartKind::Other { part_type, .. } if part_type == "pending" => {}
            _ => blocks.extend(block_with_cache_point(
                unified_content_block(part)?,
                cache_point_block(part.cache_control.as_ref())?,
            )),
        }
    }
    Ok(blocks)
}

fn append_message_text(
    blocks: &mut Vec<ContentBlock>,
    text: &str,
    cache: Option<&UnifiedCacheControl>,
) -> Result<(), String> {
    if !text.is_empty() {
        blocks.push(ContentBlock::Text(text.to_owned()));
    }
    append_message_cache_point(blocks, cache_point_block(cache)?)
}

fn append_message_cache_point(
    blocks: &mut Vec<ContentBlock>,
    point: Option<CachePointBlock>,
) -> Result<(), String> {
    if let Some(point) = point {
        match blocks.last() {
            Some(ContentBlock::CachePoint(existing)) => check_checkpoint_ttl(existing, &point)?,
            Some(_) => blocks.push(ContentBlock::CachePoint(point)),
            None => {
                return Err(
                    "cache_control has no preceding content in the same Bedrock Converse message"
                        .into(),
                );
            }
        }
    }
    Ok(())
}

fn check_checkpoint_ttl(left: &CachePointBlock, right: &CachePointBlock) -> Result<(), String> {
    if left.ttl().unwrap_or(&CacheTtl::FiveMinutes) != right.ttl().unwrap_or(&CacheTtl::FiveMinutes)
    {
        return Err("conflicting cache_control TTLs at the same prefix boundary".into());
    }
    Ok(())
}

/// Append the Converse cache checkpoint that closes the prefix a block marks.
fn block_with_cache_point(
    block: ContentBlock,
    cache: Option<CachePointBlock>,
) -> Vec<ContentBlock> {
    let mut blocks = vec![block];
    if let Some(cache_point) = cache {
        blocks.push(ContentBlock::CachePoint(cache_point));
    }
    blocks
}

fn tool_result_content(
    output: &UnifiedToolOutput,
) -> Result<(Vec<ToolResultContentBlock>, Option<CachePointBlock>), String> {
    let mut content = Vec::new();
    let mut tail_point = None;
    match output {
        UnifiedToolOutput::Text(text) if text.is_empty() => {}
        UnifiedToolOutput::Text(text) => content.push(ToolResultContentBlock::Text(text.clone())),
        UnifiedToolOutput::Json(value) => {
            content.push(ToolResultContentBlock::Json(json_value_to_document(value)));
        }
        UnifiedToolOutput::Content(parts) => {
            for part in parts {
                let UnifiedContentPartKind::Text { text, .. } = &part.kind else {
                    return Err("tool-result content mapping is not established".into());
                };
                let point = cache_point_block(part.cache_control.as_ref())?;
                if text.is_empty() {
                    if let Some(point) = point {
                        if content.is_empty() {
                            return Err("cache_control on empty tool-result text has no preceding tool-result content in Bedrock Converse".into());
                        }
                        if let Some(existing) = &tail_point {
                            check_checkpoint_ttl(existing, &point)?;
                        } else {
                            tail_point = Some(point);
                        }
                    }
                    continue;
                }
                // Converse only allows the checkpoint after the complete toolResult.
                if tail_point.is_some() {
                    return Err("cache_control inside a tool result is only supported on its last non-empty content block".into());
                }
                content.push(ToolResultContentBlock::Text(text.clone()));
                tail_point = point;
            }
        }
        UnifiedToolOutput::Missing => return Err("tool output is required".into()),
    }
    Ok((content, tail_point))
}

fn unified_content_block(part: &UnifiedContentPart) -> Result<ContentBlock, String> {
    match &part.kind {
        UnifiedContentPartKind::Text { text, .. } => Ok(ContentBlock::Text(text.clone())),
        UnifiedContentPartKind::Thinking {
            text,
            signature: Some(signature),
        } => {
            let block = ReasoningTextBlock::builder()
                .text(text)
                .signature(signature)
                .build()
                .map_err(|error| error.to_string())?;
            Ok(ContentBlock::ReasoningContent(
                ReasoningContentBlock::ReasoningText(block),
            ))
        }
        UnifiedContentPartKind::Thinking {
            signature: None, ..
        } => Err("reasoning history requires a signature".into()),
        UnifiedContentPartKind::RedactedThinking { data } => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|error| error.to_string())?;
            Ok(ContentBlock::ReasoningContent(
                ReasoningContentBlock::RedactedContent(Blob::new(bytes)),
            ))
        }
        UnifiedContentPartKind::Image {
            source: UnifiedMediaSource::DataUrl { url },
            ..
        }
        | UnifiedContentPartKind::Image {
            source: UnifiedMediaSource::Url { url },
            ..
        } => image_url_to_block(url),
        UnifiedContentPartKind::Image {
            source: UnifiedMediaSource::Base64 { data, media_type },
            ..
        } => image_url_to_block(&format!("data:{media_type};base64,{data}")),
        _ => Err("content part cannot be represented".into()),
    }
}

/// IR request -> Converse structures (messages / system / tools / inference config).
pub fn ir_to_converse_request(
    request: &ChatCompletionRequest,
) -> Result<ConverseRequestParts, String> {
    let mut messages: Vec<ConverseMessage> = Vec::new();
    let mut system_blocks: Vec<SystemContentBlock> = Vec::new();

    for message in &request.messages {
        match message.role {
            Role::System | Role::Developer => {
                let text = content_to_text(&message.content);
                if !text.is_empty() {
                    system_blocks.push(SystemContentBlock::Text(text));
                }
            }
            Role::User => {
                let mut blocks = Vec::new();
                match &message.content {
                    Content::Text(text) => {
                        if !text.is_empty() {
                            blocks.push(ContentBlock::Text(text.clone()));
                        }
                    }
                    Content::Parts(parts) => {
                        for part in parts {
                            blocks.push(content_part_to_block(part)?);
                        }
                    }
                }
                messages.push(converse_message(ConversationRole::User, blocks)?);
            }
            Role::Tool => {
                let tool_use_id = message
                    .tool_call_id
                    .clone()
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| "tool message requires tool_call_id".to_string())?;
                let text = content_to_text(&message.content);
                let block = ContentBlock::ToolResult(
                    ToolResultBlock::builder()
                        .tool_use_id(tool_use_id)
                        .content(ToolResultContentBlock::Text(text))
                        .build()
                        .map_err(|err| format!("invalid tool result block: {err}"))?,
                );
                messages.push(converse_message(ConversationRole::User, vec![block])?);
            }
            Role::Assistant => {
                let mut blocks = Vec::new();
                if let Some(blocks_ir) = &message.reasoning_blocks {
                    for block in blocks_ir {
                        blocks.push(reasoning_block_to_content_block(block)?);
                    }
                }
                match &message.content {
                    Content::Text(text) => {
                        if !text.is_empty() {
                            blocks.push(ContentBlock::Text(text.clone()));
                        }
                    }
                    Content::Parts(parts) => {
                        for part in parts {
                            if let ContentPart::Text { text } = part {
                                blocks.push(ContentBlock::Text(text.clone()));
                            }
                        }
                    }
                }
                for call in message.tool_calls.iter().flatten() {
                    let input = json_value_to_document(
                        &serde_json::from_str::<Value>(&call.function.arguments)
                            .unwrap_or(Value::Object(Default::default())),
                    );
                    blocks.push(ContentBlock::ToolUse(
                        ToolUseBlock::builder()
                            .tool_use_id(
                                call.id
                                    .clone()
                                    .unwrap_or_else(|| format!("call_{}", call.function.name)),
                            )
                            .name(call.function.name.clone())
                            .input(input)
                            .build()
                            .map_err(|err| format!("invalid tool use block: {err}"))?,
                    ));
                }
                if blocks.is_empty() {
                    blocks.push(ContentBlock::Text(String::new()));
                }
                messages.push(converse_message(ConversationRole::Assistant, blocks)?);
            }
        }
    }

    if messages.is_empty() {
        return Err("request has no convertible messages".to_string());
    }

    let tool_config = request.tools.as_ref().map(|tools| {
        let specs = tools
            .iter()
            .map(|tool| {
                ConverseTool::ToolSpec(
                    ToolSpecification::builder()
                        .name(tool.function.name.clone())
                        .set_description(tool.function.description.clone())
                        .input_schema(ToolInputSchema::Json(json_value_to_document(
                            &tool.function.parameters,
                        )))
                        .build()
                        .expect("tool spec with name and schema must build"),
                )
            })
            .collect::<Vec<_>>();
        let mut builder = ToolConfiguration::builder().set_tools(Some(specs));
        if let Some(choice) = &request.tool_choice {
            builder = builder.tool_choice(ir_tool_choice_to_converse(choice));
        }
        builder.build().expect("tool config with tools must build")
    });

    let inference = InferenceConfiguration::builder()
        .set_max_tokens(request.max_completion_tokens.map(i32::from))
        .set_temperature(request.temperature.map(f32::from))
        .set_top_p(request.top_p.map(f32::from))
        .set_stop_sequences(request.stop.clone())
        .build();

    let system = (!system_blocks.is_empty()).then_some(system_blocks);
    Ok(ConverseRequestParts {
        messages,
        system,
        tool_config,
        inference,
        additional_model_request_fields: None,
    })
}

fn converse_message(
    role: ConversationRole,
    content: Vec<ContentBlock>,
) -> Result<ConverseMessage, String> {
    ConverseMessage::builder()
        .role(role)
        .set_content(Some(content))
        .build()
        .map_err(|err| format!("invalid converse message: {err}"))
}

fn content_part_to_block(part: &ContentPart) -> Result<ContentBlock, String> {
    match part {
        ContentPart::Text { text } => Ok(ContentBlock::Text(text.clone())),
        ContentPart::Image { image_url } => image_url_to_block(&image_url.url),
        other => Err(format!(
            "bedrock converse does not support content part: {other:?}"
        )),
    }
}

/// image_url -> Converse Image block; supports base64 data URLs.
fn image_url_to_block(url: &str) -> Result<ContentBlock, String> {
    let Some((meta, data)) = url.split_once(",") else {
        return Err("bedrock converse image requires a base64 data URL".to_string());
    };
    let format = meta
        .strip_prefix("data:image/")
        .and_then(|meta| meta.split(';').next())
        .unwrap_or("png")
        .to_string();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|err| format!("invalid base64 image: {err}"))?;
    let source = aws_sdk_bedrockruntime::types::ImageSource::Bytes(Blob::new(bytes));
    let block = aws_sdk_bedrockruntime::types::ImageBlock::builder()
        .format(aws_sdk_bedrockruntime::types::ImageFormat::from(
            format.as_str(),
        ))
        .set_source(Some(source))
        .build()
        .map_err(|err| format!("invalid image block: {err}"))?;
    Ok(ContentBlock::Image(block))
}

/// IR reasoning block → Converse ReasoningContent content block。
///
/// Redacted (encrypted) payloads are stored base64-encoded in `encrypted_content`
/// and decoded back into a Blob on the way out, keeping the round trip lossless.
fn reasoning_block_to_content_block(block: &ReasoningBlock) -> Result<ContentBlock, String> {
    if let Some(encrypted) = &block.encrypted_content {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encrypted)
            .map_err(|err| format!("invalid redacted thinking payload: {err}"))?;
        return Ok(ContentBlock::ReasoningContent(
            ReasoningContentBlock::RedactedContent(Blob::new(bytes)),
        ));
    }
    let reasoning_text = ReasoningTextBlock::builder()
        .text(block.thinking.clone().unwrap_or_default())
        .set_signature(block.signature.clone())
        .build()
        .map_err(|err| format!("invalid reasoning block: {err}"))?;
    Ok(ContentBlock::ReasoningContent(
        ReasoningContentBlock::ReasoningText(reasoning_text),
    ))
}

fn ir_tool_choice_to_converse(choice: &IrToolChoice) -> ConverseToolChoice {
    match choice {
        IrToolChoice::Name(name) => match name.as_str() {
            "any" | "required" => ConverseToolChoice::Any(
                aws_sdk_bedrockruntime::types::AnyToolChoice::builder().build(),
            ),
            _ => ConverseToolChoice::Auto(
                aws_sdk_bedrockruntime::types::AutoToolChoice::builder().build(),
            ),
        },
        IrToolChoice::Object { function, .. } => ConverseToolChoice::Tool(
            aws_sdk_bedrockruntime::types::SpecificToolChoice::builder()
                .name(function.name.clone())
                .build()
                .expect("specific tool choice with name must build"),
        ),
    }
}

fn content_to_text(content: &Content) -> String {
    match content {
        Content::Text(text) => text.clone(),
        Content::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
    }
}

// ---------------------------------------------------------------------------
// Document ↔ JSON
// ---------------------------------------------------------------------------

fn json_value_to_document(value: &Value) -> Document {
    match value {
        Value::Null => Document::Null,
        Value::Bool(flag) => Document::Bool(*flag),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                if int >= 0 {
                    Document::Number(aws_smithy_types::Number::PosInt(int as u64))
                } else {
                    Document::Number(aws_smithy_types::Number::NegInt(int))
                }
            } else {
                Document::Number(aws_smithy_types::Number::Float(
                    number.as_f64().unwrap_or(0.0),
                ))
            }
        }
        Value::String(text) => Document::String(text.clone()),
        Value::Array(items) => Document::Array(items.iter().map(json_value_to_document).collect()),
        Value::Object(map) => Document::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), json_value_to_document(value)))
                .collect(),
        ),
    }
}

pub(crate) fn document_to_json_value(document: &Document) -> Value {
    match document {
        Document::Null => Value::Null,
        Document::Bool(flag) => Value::Bool(*flag),
        Document::Number(number) => match number {
            aws_smithy_types::Number::PosInt(value) => Value::Number((*value).into()),
            aws_smithy_types::Number::NegInt(value) => Value::Number((*value).into()),
            aws_smithy_types::Number::Float(value) => Value::Number(
                serde_json::Number::from_f64(*value).unwrap_or(serde_json::Number::from(0)),
            ),
        },
        Document::String(text) => Value::String(text.clone()),
        Document::Array(items) => Value::Array(items.iter().map(document_to_json_value).collect()),
        Document::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), document_to_json_value(value)))
                .collect(),
        ),
    }
}

// ---------------------------------------------------------------------------
// Converse response -> IR
// ---------------------------------------------------------------------------

/// Build the usage event for a Bedrock Converse response.
///
/// The Converse dialect reports Anthropic-native metrics: input and output
/// tokens plus prompt-cache reads and writes. Usage therefore keeps the
/// Messages shape, which is also the shape Allegro records and bills, instead of
/// the OpenAI chat-completions shape that cannot express cache writes.
pub(super) fn converse_usage_to_endpoint_usage(usage: &TokenUsage) -> EndpointUsage {
    EndpointUsage::Messages(MessagesUsage {
        input_tokens: Some(i64::from(usage.input_tokens)),
        output_tokens: Some(i64::from(usage.output_tokens)),
        cache_creation_input_tokens: Some(i64::from(usage.cache_write_input_tokens.unwrap_or(0))),
        cache_read_input_tokens: Some(i64::from(usage.cache_read_input_tokens.unwrap_or(0))),
        cache_creation: Some(converse_cache_creation(usage)),
        inference_geo: None,
        service_tier: None,
        server_tool_use: None,
    })
}

/// Usage for an upstream response that reports no metrics at all.
pub(super) fn empty_converse_usage() -> EndpointUsage {
    EndpointUsage::Messages(MessagesUsage {
        input_tokens: None,
        output_tokens: None,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
        cache_creation: None,
        inference_geo: None,
        service_tier: None,
        server_tool_use: None,
    })
}

/// Cache writes split by TTL, mirroring Anthropic `cache_creation`.
///
/// Converse reports the same breakdown as Anthropic ephemeral cache buckets, so
/// `5m`/`1h` map straight onto `ephemeral_5m_input_tokens`/`ephemeral_1h_input_tokens`.
fn converse_cache_creation(usage: &TokenUsage) -> MessagesCacheCreation {
    let mut creation = MessagesCacheCreation {
        ephemeral_5m_input_tokens: Some(0),
        ephemeral_1h_input_tokens: Some(0),
    };
    for detail in usage.cache_details() {
        let tokens = Some(i64::from(detail.input_tokens()));
        match detail.ttl() {
            CacheTtl::FiveMinutes => creation.ephemeral_5m_input_tokens = tokens,
            CacheTtl::OneHour => creation.ephemeral_1h_input_tokens = tokens,
            _ => {}
        }
    }
    creation
}

pub(super) fn converse_output_to_unified(
    output: aws_sdk_bedrockruntime::operation::converse::ConverseOutput,
    model: &str,
) -> Result<UnifiedResponse, ProviderError> {
    let mut output_text = String::new();
    let mut tool_calls = Vec::new();
    let mut reasoning_blocks = Vec::new();

    if let aws_sdk_bedrockruntime::types::ConverseOutput::Message(message) = output
        .output
        .as_ref()
        .unwrap_or_else(|| panic!("converse output must carry a message"))
    {
        for block in message.content() {
            match block {
                ContentBlock::Text(text) => output_text.push_str(text),
                ContentBlock::ToolUse(use_block) => {
                    tool_calls.push(ToolCall {
                        id: Some(use_block.tool_use_id.clone()),
                        name: use_block.name.clone(),
                        description: String::new(),
                        arguments: document_to_json_value(&use_block.input).to_string(),
                    });
                }
                ContentBlock::ReasoningContent(reasoning) => {
                    reasoning_blocks.push(converse_reasoning_to_block(reasoning));
                }
                _ => {}
            }
        }
    }

    let finish_reason = converse_stop_reason_to_finish(output.stop_reason.as_str());
    let usage = output
        .usage
        .as_ref()
        .map(converse_usage_to_endpoint_usage)
        .unwrap_or_else(empty_converse_usage);

    let request_id = format!(
        "bedrock-{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let mut response = UnifiedResponse::from_completion(
        request_id.clone(),
        chrono::Utc::now().to_rfc3339(),
        model.into(),
        output_text,
        None,
        (!tool_calls.is_empty()).then_some(tool_calls),
        finish_reason,
        usage,
    );
    for block in reasoning_blocks {
        let part = crate::provider::UnifiedContentPart {
            kind: if let Some(data) = block.encrypted_content {
                crate::provider::UnifiedContentPartKind::RedactedThinking { data }
            } else {
                crate::provider::UnifiedContentPartKind::Thinking {
                    text: block.thinking.unwrap_or_default(),
                    signature: block.signature,
                }
            },
            cache_control: None,
            source_extensions: None,
        };
        if let Some(candidate) = response.candidates.first_mut() {
            if let Some(item) = candidate.output.first_mut() {
                if let UnifiedOutputItemKind::Message { content, .. } = &mut item.kind {
                    content.insert(0, part);
                }
            }
        }
    }
    Ok(response)
}

/// Converse reasoning block -> IR reasoning block.
pub(super) fn converse_reasoning_to_block(reasoning: &ReasoningContentBlock) -> ReasoningBlock {
    match reasoning {
        aws_sdk_bedrockruntime::types::ReasoningContentBlock::ReasoningText(text) => {
            ReasoningBlock {
                id: None,
                summary: None,
                thinking: Some(text.text.clone()),
                signature: text.signature.clone(),
                encrypted_content: None,
                extra: HashMap::new(),
            }
        }
        aws_sdk_bedrockruntime::types::ReasoningContentBlock::RedactedContent(blob) => {
            ReasoningBlock {
                id: None,
                summary: None,
                thinking: None,
                signature: None,
                encrypted_content: Some(
                    base64::engine::general_purpose::STANDARD.encode(blob.as_ref()),
                ),
                extra: HashMap::new(),
            }
        }
        _ => ReasoningBlock::default(),
    }
}

pub(super) fn converse_stop_reason_to_finish(stop_reason: &str) -> FinishReason {
    match StopReason::from(stop_reason) {
        StopReason::MaxTokens => FinishReason::Length,
        StopReason::ToolUse => FinishReason::ToolCalls,
        StopReason::ContentFiltered => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

// ---------------------------------------------------------------------------
// ConverseStream events -> IR
// ---------------------------------------------------------------------------

/// Stream event aggregation state.
#[derive(Default)]
pub(super) struct ConverseStreamState {
    model: String,
    started: bool,
    request_id: String,
    /// content block index → (tool_use_id, name)
    tool_use_blocks: HashMap<i32, (String, String)>,
    tool_arguments: HashMap<i32, String>,
    tool_output_indexes: HashMap<i32, u32>,
    /// Stop reason from `messageStop`, emitted only after the trailing usage metadata.
    pending_ending: Option<UnifiedEnding>,
}

impl ConverseStreamState {
    pub(super) fn new(model: String) -> Self {
        Self {
            model,
            ..Default::default()
        }
    }

    fn request_id(&mut self) -> String {
        if self.request_id.is_empty() {
            self.request_id = format!(
                "bedrock-{}",
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
        }
        self.request_id.clone()
    }

    /// Emit the buffered stop reason and the single terminal completion event.
    ///
    /// Called once the SDK stream is exhausted so that the trailing usage
    /// metadata is already mapped to a `Usage` event before `Completed`.
    pub(super) fn finish(&mut self) -> Vec<UnifiedEvent> {
        let mut out = Vec::new();
        if let Some(ending) = self.pending_ending.take() {
            let mut event = UnifiedEvent::new(UnifiedEventKind::CandidateDone { ending });
            event.target = Some(UnifiedEventTarget {
                candidate_index: 0,
                item_id: None,
                output_index: None,
                part: None,
            });
            out.push(event);
        }
        out.push(UnifiedEvent::new(UnifiedEventKind::Completed {
            response: None,
        }));
        out
    }

    pub(super) fn on_event(
        &mut self,
        event: aws_sdk_bedrockruntime::types::ConverseStreamOutput,
    ) -> Vec<UnifiedEvent> {
        use aws_sdk_bedrockruntime::types::ConverseStreamOutput as StreamEvent;
        let mut out = Vec::new();

        if !self.started {
            self.started = true;
            let request_id = self.request_id();
            let mut response = UnifiedResponse::new(request_id.clone(), self.model.clone());
            response.created_at = Some(chrono::Utc::now().timestamp());
            out.push(UnifiedEvent::new(UnifiedEventKind::ResponseCreated {
                response,
            }));
            out.push(
                UnifiedEvent::new(UnifiedEventKind::OutputItemAdded {
                    item: UnifiedOutputItem::new(
                        request_id.clone(),
                        UnifiedOutputItemKind::Message {
                            role: crate::provider::UnifiedRole::Assistant,
                            content: vec![],
                            phase: None,
                        },
                    ),
                })
                .located(0, request_id, 0, None),
            );
        }

        match event {
            StreamEvent::MessageStart(_) => {}
            StreamEvent::ContentBlockStart(start) => {
                let index = start.content_block_index;
                if let Some(aws_sdk_bedrockruntime::types::ContentBlockStart::ToolUse(use_block)) =
                    start.start.as_ref()
                {
                    self.tool_use_blocks.insert(
                        index,
                        (use_block.tool_use_id.clone(), use_block.name.clone()),
                    );
                    self.tool_arguments.insert(index, String::new());
                    let output_index = self.tool_output_indexes.len() as u32 + 1;
                    self.tool_output_indexes.insert(index, output_index);
                    let id = use_block.tool_use_id.clone();
                    let item = UnifiedOutputItem::new(
                        id.clone(),
                        UnifiedOutputItemKind::FunctionCall {
                            call_id: id.clone(),
                            name: use_block.name.clone(),
                            arguments: String::new(),
                            caller: None,
                        },
                    );
                    out.push(
                        UnifiedEvent::new(UnifiedEventKind::OutputItemAdded { item }).located(
                            0,
                            id,
                            output_index,
                            None,
                        ),
                    );
                }
            }
            StreamEvent::ContentBlockDelta(delta) => {
                let index = delta.content_block_index;
                if let Some(delta_block) = delta.delta.as_ref() {
                    match delta_block {
                        ContentBlockDelta::Text(text) => {
                            out.push(
                                UnifiedEvent::new(UnifiedEventKind::ContentPartDelta {
                                    delta: UnifiedContentDelta::Text(text.clone()),
                                })
                                .located(
                                    0,
                                    self.request_id(),
                                    0,
                                    Some(UnifiedPartLocation::Content(index as u32)),
                                ),
                            );
                        }
                        ContentBlockDelta::ToolUse(use_delta) => {
                            let (tool_use_id, _name) = self
                                .tool_use_blocks
                                .get(&index)
                                .cloned()
                                .unwrap_or_default();
                            self.tool_arguments
                                .entry(index)
                                .or_default()
                                .push_str(&use_delta.input);
                            out.push(
                                UnifiedEvent::new(UnifiedEventKind::ItemDelta {
                                    delta: UnifiedItemDelta::FunctionArguments(
                                        use_delta.input.clone(),
                                    ),
                                })
                                .located(
                                    0,
                                    tool_use_id,
                                    self.tool_output_indexes[&index],
                                    None,
                                ),
                            );
                        }
                        ContentBlockDelta::ReasoningContent(reasoning_delta) => match reasoning_delta
                        {
                            aws_sdk_bedrockruntime::types::ReasoningContentBlockDelta::Text(
                                text,
                            ) if !text.is_empty() => {
                                out.push(
                                    UnifiedEvent::new(UnifiedEventKind::ContentPartDelta {
                                        delta: UnifiedContentDelta::Thinking(text.clone()),
                                    })
                                    .located(
                                        0,
                                        self.request_id(),
                                        0,
                                        Some(UnifiedPartLocation::Content(index as u32)),
                                    ),
                                );
                            }
                            aws_sdk_bedrockruntime::types::ReasoningContentBlockDelta::Signature(
                                signature,
                            ) if !signature.is_empty() => {
                                out.push(
                                    UnifiedEvent::new(UnifiedEventKind::ContentPartDelta {
                                        delta: UnifiedContentDelta::Signature(signature.clone()),
                                    })
                                    .located(
                                        0,
                                        self.request_id(),
                                        0,
                                        Some(UnifiedPartLocation::Content(index as u32)),
                                    ),
                                );
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
            }
            StreamEvent::ContentBlockStop(stop) => {
                if let Some((tool_use_id, name)) =
                    self.tool_use_blocks.remove(&stop.content_block_index)
                {
                    let arguments = self
                        .tool_arguments
                        .remove(&stop.content_block_index)
                        .unwrap_or_default();
                    let item = UnifiedOutputItem::new(
                        tool_use_id.clone(),
                        UnifiedOutputItemKind::FunctionCall {
                            call_id: tool_use_id.clone(),
                            name,
                            arguments,
                            caller: None,
                        },
                    );
                    out.push(
                        UnifiedEvent::new(UnifiedEventKind::OutputItemDone { item }).located(
                            0,
                            tool_use_id,
                            self.tool_output_indexes[&stop.content_block_index],
                            None,
                        ),
                    );
                }
            }
            StreamEvent::MessageStop(stop) => {
                // Bedrock sends the usage metadata after `messageStop`; buffer the
                // stop reason so terminal events follow the usage event.
                self.pending_ending = Some(UnifiedEnding::from_source(
                    &converse_stop_reason_to_finish(stop.stop_reason.as_str()).to_snake(),
                ));
            }
            StreamEvent::Metadata(metadata) => {
                if let Some(usage) = metadata.usage.as_ref() {
                    out.push(UnifiedEvent::new(UnifiedEventKind::Usage {
                        usage: converse_usage_to_endpoint_usage(usage),
                        update: UnifiedUsageUpdate::Snapshot,
                        source_usage: None,
                    }));
                }
            }
            _ => {}
        }
        out
    }
}

impl FinishReason {
    fn to_snake(self) -> String {
        match self {
            FinishReason::Stop => "stop".to_string(),
            FinishReason::Length => "length".to_string(),
            FinishReason::ToolCalls => "tool_calls".to_string(),
            FinishReason::ContentFilter => "content_filter".to_string(),
            FinishReason::Other => "other".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::api::request_from_value;
    use crate::provider::{
        UnifiedInputItem, UnifiedMessageBoundary, UnifiedSourceExtensions, UnifiedSourceProtocol,
        UnifiedTool,
    };

    #[test]
    fn shared_claude_profiles_encode_explicit_sampling_and_reasoning_without_rewriting() {
        use crate::api::request_from_value;
        use crate::dialects::Dialect;
        use crate::models::ModelProfileRegistry;
        use crate::serve_config::ModelBinding;
        use crate::upstreams::Upstream;

        let profiles = ModelProfileRegistry::default();
        for (model, temperature, top_p, top_k) in [
            ("claude-fable-5-2", Some(1.0), None, None),
            ("claude-fable-5-2", None, Some(0.99), None),
            ("claude-fable-5", None, Some(0.995), None),
            ("claude-opus-5-5", None, None, Some(40)),
        ] {
            let mut request = request_from_value(
                &json!({"model":model, "messages":[{"role":"user","content":"hello"}],
                   "temperature":temperature, "top_p":top_p, "top_k":top_k,
                   "thinking":{"type":"adaptive","display":"summarized"}, "reasoning_effort":"high"}),
                UnifiedSourceProtocol::ChatCompletions,
            ).expect("parse Chat request");
            let binding = ModelBinding {
                public_model: model.to_owned(),
                model: model.to_owned(),
                provider: "bedrock".to_owned(),
                upstream: Upstream::AwsBedrock,
                upstream_model: format!("global.anthropic.{model}"),
                dialect: Some(Dialect::BedrockConverse),
                label: model.to_owned(),
            };
            profiles
                .resolve(model)
                .adapt_bedrock_request(&mut request, &binding)
                .expect("accept documented or upstream-validated sampling");
            let inference = unified_to_converse_request(&request)
                .expect("encode Converse request")
                .inference;
            assert_eq!(
                inference.temperature(),
                temperature.map(|value| value as f32)
            );
            assert_eq!(inference.top_p(), top_p.map(|value| value as f32));
            let fields = additional_model_request_fields(&request, &binding.upstream_model)
                .expect("encode additional fields")
                .expect("thinking and effort are present");
            let body = document_to_json_value(&fields);
            assert_eq!(body["output_config"]["effort"], "high");
            assert_eq!(
                body["thinking"],
                json!({"type":"adaptive","display":"summarized"})
            );
            assert_eq!(body.get("top_k").and_then(Value::as_i64), top_k);
        }
    }

    #[test]
    fn unmapped_claude_routes_strip_unsupported_binding_but_pass_other_controls() {
        let mut request = UnifiedRequest::default();
        request.options.reasoning_effort = Some("ultra".into());
        request.options.thinking = Some(json!({
            "type": "enabled",
            "budget_tokens": 512,
            "display": "updates",
            "block_binding": {"prefix_mismatch_behavior": "error"}
        }));
        let fields = additional_model_request_fields(&request, "global.anthropic.claude-opus-9")
            .expect("unmapped routes pass controls through")
            .expect("additional fields");
        assert_eq!(
            document_to_json_value(&fields),
            json!({
                "thinking": {
                    "type": "enabled",
                    "budget_tokens": 512,
                    "display": "updates"
                },
                "output_config": {"effort": "ultra"}
            })
        );

        let empty = UnifiedRequest::default();
        assert!(
            additional_model_request_fields(&empty, "global.anthropic.claude-opus-9")
                .expect("nothing to forward")
                .is_none()
        );
    }

    #[test]
    fn supported_models_receive_the_binding_beta() {
        for model in BEDROCK_THINKING_BLOCK_BINDING_MODELS {
            let mut request = UnifiedRequest::default();
            request.options.thinking = Some(json!({
                "type": "adaptive",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"}
            }));

            let fields =
                additional_model_request_fields(&request, &format!("global.anthropic.{model}"))
                    .expect("supported model should convert")
                    .expect("Claude request should contain model extension fields");

            assert_eq!(
                document_to_json_value(&fields),
                json!({
                    "anthropic_beta": [BEDROCK_THINKING_BLOCK_BINDING_BETA],
                    "thinking": {
                        "type": "adaptive",
                        "block_binding": {"prefix_mismatch_behavior": "drop_block"}
                    }
                }),
                "{model} should receive the Bedrock beta"
            );
        }
    }

    #[test]
    fn existing_anthropic_betas_are_preserved_and_binding_beta_is_deduplicated() {
        let mut request = UnifiedRequest::default();
        request.source_extensions = Some(UnifiedSourceExtensions {
            protocol: UnifiedSourceProtocol::Messages,
            fields: HashMap::from([(
                "anthropic_beta".to_owned(),
                json!([
                    "interleaved-thinking-2025-05-14",
                    BEDROCK_THINKING_BLOCK_BINDING_BETA
                ]),
            )]),
        });
        request.options.thinking = Some(json!({
            "type": "adaptive",
            "block_binding": {"prefix_mismatch_behavior": "drop_block"}
        }));

        let fields = additional_model_request_fields(&request, "claude-opus-5-5")
            .expect("supported model should convert")
            .expect("Claude request should contain model extension fields");

        assert_eq!(
            document_to_json_value(&fields)["anthropic_beta"],
            json!([
                "interleaved-thinking-2025-05-14",
                BEDROCK_THINKING_BLOCK_BINDING_BETA
            ])
        );
    }

    #[test]
    fn unsupported_models_strip_binding_without_adding_beta() {
        let mut request = UnifiedRequest::default();
        request.options.thinking = Some(json!({
            "type": "adaptive",
            "block_binding": {"prefix_mismatch_behavior": "drop_block"}
        }));

        let fields = additional_model_request_fields(&request, "claude-opus-5")
            .expect("unsupported model should be safely normalized")
            .expect("Claude request should contain thinking fields");
        let fields = document_to_json_value(&fields);

        assert_eq!(fields["thinking"], json!({"type": "adaptive"}));
        assert!(fields.get("anthropic_beta").is_none());
    }

    #[test]
    fn haiku_and_sonnet_binding_beta_requires_adaptive_thinking() {
        for model in ["claude-haiku-5-5", "claude-sonnet-5-5"] {
            let mut request = UnifiedRequest::default();
            request.options.thinking = Some(json!({
                "type": "enabled",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"}
            }));

            let fields = additional_model_request_fields(&request, model)
                .expect("non-adaptive control should be safely normalized")
                .expect("Claude request should contain thinking fields");
            let fields = document_to_json_value(&fields);

            assert_eq!(fields["thinking"], json!({"type": "enabled"}), "{model}");
            assert!(fields.get("anthropic_beta").is_none(), "{model}");
        }
    }

    #[test]
    fn non_claude_routes_emit_no_additional_fields() {
        let mut request = UnifiedRequest::default();
        request.options.reasoning_effort = Some("high".into());
        request.options.thinking = Some(json!({"type": "enabled"}));
        assert!(
            additional_model_request_fields(&request, "amazon.nova-pro")
                .expect("non-Claude routes forward nothing")
                .is_none()
        );
    }

    #[test]
    fn unified_converse_drops_empty_text_but_preserves_assistant_tool_use() {
        let mut assistant = UnifiedInputItem::new(UnifiedInputItemKind::Message {
            role: UnifiedRole::Assistant,
            content: vec![
                UnifiedContentPart {
                    kind: UnifiedContentPartKind::Text {
                        text: String::new(),
                        annotations: Vec::new(),
                        citations: None,
                        logprobs: None,
                    },
                    cache_control: None,
                    source_extensions: None,
                },
                UnifiedContentPart {
                    kind: UnifiedContentPartKind::Thinking {
                        text: String::new(),
                        signature: None,
                    },
                    cache_control: None,
                    source_extensions: None,
                },
            ],
            phase: None,
        });
        let boundary = UnifiedMessageBoundary {
            message_id: "assistant-tool-call".into(),
            role: UnifiedRole::Assistant,
            block_index: None,
        };
        assistant.message = Some(boundary.clone());
        let mut tool_call = UnifiedInputItem::new(UnifiedInputItemKind::FunctionCall {
            call_id: "call-1".into(),
            name: "read".into(),
            arguments: "{}".into(),
            caller: None,
            cache_control: None,
        });
        tool_call.message = Some(boundary);

        let mut request = UnifiedRequest::default();
        request.instructions = Some(vec![UnifiedInputItem::new(UnifiedInputItemKind::Message {
            role: UnifiedRole::System,
            content: vec![UnifiedContentPart {
                kind: UnifiedContentPartKind::Text {
                    text: String::new(),
                    annotations: Vec::new(),
                    citations: None,
                    logprobs: None,
                },
                cache_control: None,
                source_extensions: None,
            }],
            phase: None,
        })]);
        request.input = vec![
            UnifiedInputItem::new(UnifiedInputItemKind::Message {
                role: UnifiedRole::User,
                content: vec![UnifiedContentPart::text("read the file".into())],
                phase: None,
            }),
            UnifiedInputItem::new(UnifiedInputItemKind::Reasoning {
                summary: vec![json!({"type":"summary_text","text":""})],
                content: None,
                encrypted_content: None,
            }),
            assistant,
            tool_call,
        ];

        let bedrock_request = unified_to_converse_request(&request).expect("Converse");
        let messages = bedrock_request.messages;
        let system = bedrock_request.system;
        assert!(system.is_none());
        assert_eq!(messages.len(), 2);
        let blocks = messages[1].content();
        assert_eq!(blocks.len(), 1);
        assert!(matches!(
            blocks.first(),
            Some(ContentBlock::ToolUse(call)) if call.tool_use_id == "call-1"
        ));
    }

    #[test]
    fn unified_converse_merges_consecutive_assistant_items_for_tool_results() {
        let request = UnifiedRequest {
            input: vec![
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::User,
                    content: vec![UnifiedContentPart::text("read file".into())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::FunctionCall {
                    call_id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                    caller: None,
                    cache_control: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::Assistant,
                    content: vec![UnifiedContentPart::text("I read the file.".into())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::FunctionCallOutput {
                    call_id: "call-1".into(),
                    output: UnifiedToolOutput::Text("file contents".into()),
                    is_error: None,
                    cache_control: None,
                }),
            ],
            ..Default::default()
        };

        let messages = unified_to_converse_request(&request)
            .expect("Converse")
            .messages;
        assert_eq!(messages.len(), 3);
        let assistant_blocks = messages[1].content();
        assert_eq!(assistant_blocks.len(), 2);
        assert!(matches!(&assistant_blocks[0], ContentBlock::ToolUse(_)));
        assert!(
            matches!(&assistant_blocks[1], ContentBlock::Text(text) if text == "I read the file.")
        );
        assert!(matches!(
            messages[2].content().first(),
            Some(ContentBlock::ToolResult(result)) if result.tool_use_id == "call-1"
        ));
    }

    #[test]
    fn unified_converse_groups_chat_tool_results_without_merging_turns() {
        use crate::api::chat_completions::request_from_value;

        let request = request_from_value(&json!({
            "messages": [
                {"role":"user","content":"go"},
                {"role":"assistant","tool_calls":[
                    {"id":"c1","function":{"name":"lookup","arguments":"{}"}},
                    {"id":"c2","function":{"name":"lookup","arguments":"{}"}}
                ]},
                {"role":"tool","tool_call_id":"c2","content":"r2"},
                {"role":"tool","tool_call_id":"c1","content":"r1"},
                {"role":"assistant","tool_calls":[
                    {"id":"c3","function":{"name":"lookup","arguments":"{}"}},
                    {"id":"c4","function":{"name":"lookup","arguments":"{}"}}
                ]},
                {"role":"tool","tool_call_id":"c3","content":"r3"},
                {"role":"tool","tool_call_id":"c4","content":"r4"}
            ]
        }))
        .expect("parse Chat request");

        let messages = unified_to_converse_request(&request)
            .expect("Converse")
            .messages;
        assert_eq!(messages.len(), 5);
        for (index, expected) in [(2, ["c2", "c1"]), (4, ["c3", "c4"])] {
            let message = &messages[index];
            assert_eq!(*message.role(), ConversationRole::User);
            assert!(matches!(
                message.content(),
                [ContentBlock::ToolResult(first), ContentBlock::ToolResult(second)]
                    if [first.tool_use_id.as_str(), second.tool_use_id.as_str()] == expected
            ));
        }
    }

    /// Parallel tool calls from a Responses request must be answered by a single
    /// user message. Anthropic rejects a turn whose `tool_use` blocks are not all
    /// answered by the next message, so splitting the results would fail upstream.
    #[test]
    fn unified_converse_groups_parallel_responses_tool_results_into_one_message() {
        let request = crate::api::responses::request_from_value(&json!({
            "model": "claude-haiku-5-5",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]},
                {"type":"function_call","call_id":"tooluse_1","name":"a","arguments":"{}"},
                {"type":"function_call","call_id":"tooluse_2","name":"b","arguments":"{}"},
                {"type":"function_call","call_id":"tooluse_3","name":"c","arguments":"{}"},
                {"type":"function_call_output","call_id":"tooluse_1","output":"r1"},
                {"type":"function_call_output","call_id":"tooluse_2","output":"r2"},
                {"type":"function_call_output","call_id":"tooluse_3","output":"r3"}
            ],
            "tools": [
                {"type":"function","name":"a","parameters":{"type":"object"}},
                {"type":"function","name":"b","parameters":{"type":"object"}},
                {"type":"function","name":"c","parameters":{"type":"object"}}
            ]
        }))
        .expect("parse Responses request");

        let messages = unified_to_converse_request(&request)
            .expect("Converse")
            .messages;
        assert_eq!(messages.len(), 3);
        assert!(matches!(
            messages[1].content(),
            [
                ContentBlock::ToolUse(first),
                ContentBlock::ToolUse(second),
                ContentBlock::ToolUse(third)
            ] if first.tool_use_id == "tooluse_1"
                && second.tool_use_id == "tooluse_2"
                && third.tool_use_id == "tooluse_3"
        ));
        assert!(matches!(
            messages[2].content(),
            [
                ContentBlock::ToolResult(first),
                ContentBlock::ToolResult(second),
                ContentBlock::ToolResult(third)
            ] if first.tool_use_id == "tooluse_1"
                && second.tool_use_id == "tooluse_2"
                && third.tool_use_id == "tooluse_3"
        ));
    }

    /// Tool results listed in a different order than their calls still share the
    /// message that answers the assistant turn.
    #[test]
    fn unified_converse_groups_out_of_order_responses_tool_results() {
        let request = crate::api::responses::request_from_value(&json!({
            "model": "claude-haiku-5-5",
            "input": [
                {"type":"function_call","call_id":"c1","name":"a","arguments":"{}"},
                {"type":"function_call","call_id":"c2","name":"a","arguments":"{}"},
                {"type":"function_call_output","call_id":"c2","output":"r2"},
                {"type":"function_call_output","call_id":"c1","output":"r1"}
            ],
            "tools": [{"type":"function","name":"a","parameters":{"type":"object"}}]
        }))
        .expect("parse Responses request");

        let messages = unified_to_converse_request(&request)
            .expect("Converse")
            .messages;
        assert_eq!(messages.len(), 2);
        assert!(matches!(
            messages[1].content(),
            [ContentBlock::ToolResult(first), ContentBlock::ToolResult(second)]
                if first.tool_use_id == "c2" && second.tool_use_id == "c1"
        ));
    }

    #[test]
    fn unified_converse_omits_empty_tool_result_text() {
        let request = UnifiedRequest {
            input: vec![
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::User,
                    content: vec![UnifiedContentPart::text("read the file".into())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::FunctionCall {
                    call_id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                    caller: None,
                    cache_control: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::FunctionCallOutput {
                    call_id: "call-1".into(),
                    output: UnifiedToolOutput::Text(String::new()),
                    is_error: None,
                    cache_control: None,
                }),
            ],
            ..Default::default()
        };

        let messages = unified_to_converse_request(&request)
            .expect("Converse")
            .messages;
        let result = messages.last().expect("tool result message").content();
        let ContentBlock::ToolResult(block) = &result[0] else {
            panic!("expected a tool result block");
        };
        assert!(
            block.content().is_empty(),
            "an empty tool output carries no content blocks"
        );
    }

    #[test]
    fn unified_converse_rejects_unsigned_nonempty_thinking_history() {
        let request = UnifiedRequest {
            input: vec![
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::User,
                    content: vec![UnifiedContentPart::text("continue".into())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::Assistant,
                    content: vec![UnifiedContentPart {
                        kind: UnifiedContentPartKind::Thinking {
                            text: "prior thought".into(),
                            signature: None,
                        },
                        cache_control: None,
                        source_extensions: None,
                    }],
                    phase: None,
                }),
            ],
            ..Default::default()
        };
        let error =
            unified_to_converse_request(&request).expect_err("unsigned thought cannot be replayed");
        assert!(error.contains("requires a signature"));
        assert!(!error.contains("Bedrock"));
        assert!(!error.contains("Converse"));
    }

    #[test]
    fn unified_converse_drops_empty_thinking_history() {
        let request = UnifiedRequest {
            input: vec![
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::User,
                    content: vec![UnifiedContentPart::text("continue".into())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::Assistant,
                    content: vec![UnifiedContentPart {
                        kind: UnifiedContentPartKind::Thinking {
                            text: String::new(),
                            signature: Some(String::new()),
                        },
                        cache_control: None,
                        source_extensions: None,
                    }],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::FunctionCall {
                    call_id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                    caller: None,
                    cache_control: None,
                }),
            ],
            ..Default::default()
        };

        let messages = unified_to_converse_request(&request)
            .expect("empty thinking blocks are dropped instead of replayed")
            .messages;
        assert_eq!(messages.len(), 2);
        let assistant_blocks = messages[1].content();
        assert!(
            assistant_blocks
                .iter()
                .all(|block| !matches!(block, ContentBlock::ReasoningContent(_))),
            "empty thinking history must not reach Bedrock"
        );
        assert!(matches!(&assistant_blocks[0], ContentBlock::ToolUse(call) if call.name == "read"));
    }

    #[test]
    fn unified_converse_drops_pending_content_placeholders() {
        let request = UnifiedRequest {
            input: vec![
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::User,
                    content: vec![UnifiedContentPart::text("continue".into())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::Assistant,
                    content: vec![
                        UnifiedContentPart {
                            kind: UnifiedContentPartKind::Other {
                                part_type: "pending".into(),
                                payload: serde_json::Value::Null,
                            },
                            cache_control: None,
                            source_extensions: None,
                        },
                        UnifiedContentPart::text("done".into()),
                    ],
                    phase: None,
                }),
            ],
            ..Default::default()
        };

        let messages = unified_to_converse_request(&request)
            .expect("pending placeholders are internal and must not fail conversion")
            .messages;
        assert_eq!(messages.len(), 2);
        let assistant_blocks = messages[1].content();
        assert_eq!(assistant_blocks.len(), 1);
        assert!(matches!(&assistant_blocks[0], ContentBlock::Text(text) if text == "done"));
    }

    #[test]
    fn unified_converse_rejects_request_with_only_empty_text() {
        let request = UnifiedRequest {
            input: vec![UnifiedInputItem::new(UnifiedInputItemKind::Message {
                role: UnifiedRole::User,
                content: vec![UnifiedContentPart {
                    kind: UnifiedContentPartKind::Text {
                        text: String::new(),
                        annotations: Vec::new(),
                        citations: None,
                        logprobs: None,
                    },
                    cache_control: None,
                    source_extensions: None,
                }],
                phase: None,
            })],
            ..Default::default()
        };
        assert_eq!(
            unified_to_converse_request(&request).expect_err("empty input must be rejected"),
            "request has no convertible messages"
        );
    }

    #[test]
    fn unified_converse_preserves_interleaved_thinking_text_and_calls() {
        let request = crate::api::request_from_value(&serde_json::json!({
            "model":"claude-sonnet-4-6", "max_tokens":8192,
            "messages":[
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"plan","signature":"opaque-signature"},
                    {"type":"text","text":"before"},
                    {"type":"tool_use","id":"call-1","name":"lookup","input":{"x":1}},
                    {"type":"text","text":"after"}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"done"}]}
            ]
        }), crate::provider::UnifiedSourceProtocol::Messages).expect("unified request");
        let bedrock_request = unified_to_converse_request(&request).expect("Converse");
        let messages = bedrock_request.messages;
        let inference = bedrock_request.inference;
        assert_eq!(messages.len(), 2);
        let blocks = &messages[0].content;
        assert_eq!(blocks.len(), 4);
        let ContentBlock::ReasoningContent(ReasoningContentBlock::ReasoningText(thinking)) =
            &blocks[0]
        else {
            panic!("thinking block");
        };
        assert_eq!(thinking.text, "plan");
        assert_eq!(thinking.signature.as_deref(), Some("opaque-signature"));
        assert!(matches!(&blocks[1], ContentBlock::Text(text) if text == "before"));
        assert!(matches!(&blocks[2], ContentBlock::ToolUse(call) if call.tool_use_id == "call-1"));
        assert!(matches!(&blocks[3], ContentBlock::Text(text) if text == "after"));
        assert_eq!(inference.max_tokens, Some(8192));
    }

    #[test]
    fn unified_converse_rejects_invalid_function_arguments_without_replacing_them() {
        let mut request = UnifiedRequest::default();
        request.input.push(crate::provider::UnifiedInputItem::new(
            UnifiedInputItemKind::FunctionCall {
                call_id: "call-1".into(),
                name: "lookup".into(),
                arguments: "invalid-json".into(),
                caller: None,
                cache_control: None,
            },
        ));
        assert!(unified_to_converse_request(&request).is_err());
    }
    use crate::openai_types::Message;
    use aws_sdk_bedrockruntime::types::{
        CacheDetail, ContentBlockDeltaEvent, ContentBlockStartEvent, ContentBlockStopEvent,
        ConverseOutput, ConverseStreamMetadataEvent, ConverseStreamOutput, MessageStopEvent,
        ReasoningContentBlockDelta, TokenUsage, ToolUseBlockDelta,
    };
    use serde_json::json;

    fn ir_request() -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "client-model".to_string(),
            messages: vec![
                Message {
                    role: Role::System,
                    content: Content::Text("be terse".to_string()),
                    reasoning_content: None,
                    reasoning_blocks: None,
                    cache_control: None,
                    tool_call_id: None,
                    tool_calls: None,
                },
                Message {
                    role: Role::User,
                    content: Content::Text("run shell".to_string()),
                    reasoning_content: None,
                    reasoning_blocks: None,
                    cache_control: None,
                    tool_call_id: None,
                    tool_calls: None,
                },
                Message {
                    role: Role::Assistant,
                    content: Content::Text(String::new()),
                    reasoning_content: None,
                    reasoning_blocks: None,
                    cache_control: None,
                    tool_call_id: None,
                    tool_calls: Some(vec![crate::openai_types::ToolCall {
                        id: Some("call_1".to_string()),
                        r#type: Some("function".to_string()),
                        function: crate::openai_types::ToolCallFunction {
                            name: "shell".to_string(),
                            arguments: r#"{"cmd":"ls"}"#.to_string(),
                            description: None,
                        },
                    }]),
                },
                Message {
                    role: Role::Tool,
                    content: Content::Text(r#"{"out":"ok"}"#.to_string()),
                    reasoning_content: None,
                    reasoning_blocks: None,
                    cache_control: None,
                    tool_call_id: Some("call_1".to_string()),
                    tool_calls: None,
                },
            ],
            tools: Some(vec![crate::openai_types::ToolDefinition {
                r#type: "function".to_string(),
                function: crate::openai_types::FunctionDefinition {
                    name: "shell".to_string(),
                    description: Some("run shell".to_string()),
                    strict: None,
                    parameters: json!({"type": "object"}),
                },

                extra: Default::default(),
            }]),
            max_completion_tokens: Some(512),
            temperature: Some(0.3),
            stop: Some(vec!["END".to_string()]),
            ..Default::default()
        }
    }

    #[test]
    fn ir_to_converse_maps_roles_tools_and_inference() {
        let bedrock_request = ir_to_converse_request(&ir_request()).expect("convert");
        let messages = bedrock_request.messages;
        let system = bedrock_request.system;
        let tool_config = bedrock_request.tool_config;
        let inference = bedrock_request.inference;

        assert_eq!(messages.len(), 3);
        // user message text
        assert_eq!(*messages[0].role(), ConversationRole::User);
        assert!(matches!(
            messages[0].content().first(),
            Some(ContentBlock::Text(text)) if text == "run shell"
        ));
        // assistant message with tool use
        assert_eq!(*messages[1].role(), ConversationRole::Assistant);
        assert!(messages[1].content().iter().any(|block| matches!(
            block,
            ContentBlock::ToolUse(use_block)
                if use_block.tool_use_id == "call_1" && use_block.name == "shell"
        )));
        // tool result message (role User + ToolResult block)
        assert!(messages[2].content().iter().any(|block| matches!(
            block,
            ContentBlock::ToolResult(result) if result.tool_use_id == "call_1"
        )));
        // system
        let system = system.expect("system blocks");
        assert!(matches!(&system[0], SystemContentBlock::Text(text) if text == "be terse"));
        // tools
        let tool_config = tool_config.expect("tool config");
        assert_eq!(tool_config.tools().len(), 1);
        assert!(matches!(
            tool_config.tools().first(),
            Some(ConverseTool::ToolSpec(spec)) if spec.name() == "shell"
        ));
        // inference
        assert_eq!(inference.max_tokens(), Some(512));
        assert_eq!(inference.stop_sequences(), ["END"]);
    }

    #[test]
    fn tool_message_requires_tool_call_id() {
        let mut request = ir_request();
        request.messages[3].tool_call_id = None;
        let err = ir_to_converse_request(&request).expect_err("missing id must be rejected");
        assert!(err.contains("tool_call_id"));
    }

    #[test]
    fn document_json_roundtrip() {
        let value = json!({"a": 1, "b": [true, "x", 1.5], "c": null});
        let document = json_value_to_document(&value);
        assert_eq!(document_to_json_value(&document), value);
    }

    #[test]
    fn public_bedrock_request_converts_json_to_sdk_parts() {
        let request = BedrockConverseRequest {
            messages: vec![json!({
                "role":"user",
                "content":[{"text":"hello"}]
            })],
            system: Some(vec![json!({"text":"be concise"})]),
            tool_config: Some(json!({
                "tools":[{
                    "toolSpec": {
                        "name":"lookup",
                        "inputSchema":{"json":{"type":"object"}}
                    }
                }],
                "toolChoice":{"auto":{}}
            })),
            inference_config: json!({
                "maxTokens": 256,
                "temperature": 0.2,
                "stopSequences": ["END"]
            }),
            additional_model_request_fields: Some(json!({"thinking":{"type":"adaptive"}})),
        };

        let parts = bedrock_request_to_sdk_parts(request).expect("SDK conversion");
        assert_eq!(parts.messages.len(), 1);
        assert_eq!(*parts.messages[0].role(), ConversationRole::User);
        assert!(matches!(
            parts.messages[0].content().first(),
            Some(ContentBlock::Text(text)) if text == "hello"
        ));
        assert_eq!(parts.inference.max_tokens(), Some(256));
        assert_eq!(parts.inference.temperature(), Some(0.2));
        assert_eq!(
            parts
                .additional_model_request_fields
                .as_ref()
                .map(document_to_json_value),
            Some(json!({"thinking":{"type":"adaptive"}}))
        );
    }

    #[test]
    fn stop_reason_maps_to_finish_reason() {
        assert_eq!(
            converse_stop_reason_to_finish("end_turn"),
            FinishReason::Stop
        );
        assert_eq!(
            converse_stop_reason_to_finish("max_tokens"),
            FinishReason::Length
        );
        assert_eq!(
            converse_stop_reason_to_finish("tool_use"),
            FinishReason::ToolCalls
        );
        assert_eq!(
            converse_stop_reason_to_finish("content_filtered"),
            FinishReason::ContentFilter
        );
    }

    #[test]
    fn converse_reasoning_roundtrips_through_ir_block() {
        // text + signature
        let text_block = ReasoningContentBlock::ReasoningText(
            ReasoningTextBlock::builder()
                .text("thinking")
                .signature("sig")
                .build()
                .expect("reasoning text"),
        );
        let block = converse_reasoning_to_block(&text_block);
        assert_eq!(block.thinking.as_deref(), Some("thinking"));
        assert_eq!(block.signature.as_deref(), Some("sig"));

        // redacted (encrypted) payload base64 round trip
        let blob_block = ReasoningContentBlock::RedactedContent(Blob::new(b"opaque".to_vec()));
        let block = converse_reasoning_to_block(&blob_block);
        let encoded = block.encrypted_content.as_deref().expect("encoded");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("decode");
        assert_eq!(decoded, b"opaque");

        // reverse: IR block -> content block
        let content_block = reasoning_block_to_content_block(&block).expect("rebuild");
        assert!(matches!(
            content_block,
            ContentBlock::ReasoningContent(ReasoningContentBlock::RedactedContent(_))
        ));
    }

    #[test]
    fn converse_stream_state_maps_event_sequence() {
        let mut state = ConverseStreamState::new("global.anthropic.claude-opus-5".to_string());

        let events = state.on_event(ConverseStreamOutput::MessageStart(
            aws_sdk_bedrockruntime::types::MessageStartEvent::builder()
                .role(ConversationRole::Assistant)
                .build()
                .expect("message start event"),
        ));
        assert!(matches!(
            &events[0].kind,
            UnifiedEventKind::ResponseCreated { .. }
        ));
        assert!(matches!(
            &events[1].kind,
            UnifiedEventKind::OutputItemAdded { .. }
        ));

        // toolUse block start
        let events = state.on_event(ConverseStreamOutput::ContentBlockStart(
            ContentBlockStartEvent::builder()
                .content_block_index(1)
                .start(aws_sdk_bedrockruntime::types::ContentBlockStart::ToolUse(
                    aws_sdk_bedrockruntime::types::ToolUseBlockStart::builder()
                        .tool_use_id("call_1")
                        .name("shell")
                        .build()
                        .expect("tool use block start"),
                ))
                .build()
                .expect("block start event"),
        ));
        assert!(matches!(
            events[0].kind,
            UnifiedEventKind::OutputItemAdded { .. }
        ));

        // text delta
        let events = state.on_event(ConverseStreamOutput::ContentBlockDelta(
            ContentBlockDeltaEvent::builder()
                .content_block_index(0)
                .delta(ContentBlockDelta::Text("hi".to_string()))
                .build()
                .expect("text delta event"),
        ));
        assert!(matches!(
            &events[0].kind,
            UnifiedEventKind::ContentPartDelta { delta: UnifiedContentDelta::Text(delta) } if delta == "hi"
        ));

        // toolUse input delta
        let events = state.on_event(ConverseStreamOutput::ContentBlockDelta(
            ContentBlockDeltaEvent::builder()
                .content_block_index(1)
                .delta(ContentBlockDelta::ToolUse(
                    ToolUseBlockDelta::builder()
                        .input(r#"{"cmd""#.to_string())
                        .build()
                        .expect("tool use delta"),
                ))
                .build()
                .expect("tool delta event"),
        ));
        match &events[0].kind {
            UnifiedEventKind::ItemDelta {
                delta: UnifiedItemDelta::FunctionArguments(arguments_delta),
            } => {
                let target = events[0].target.as_ref().expect("target");
                assert_eq!(target.item_id.as_deref(), Some("call_1"));
                assert_eq!(arguments_delta, r#"{"cmd""#);
                assert_eq!(target.output_index, Some(1));
            }
            other => panic!("expected tool call delta: {other:?}"),
        }

        // toolUse block stop → ToolCallDone
        let events = state.on_event(ConverseStreamOutput::ContentBlockStop(
            ContentBlockStopEvent::builder()
                .content_block_index(1)
                .build()
                .expect("block stop event"),
        ));
        assert!(matches!(
            &events[0].kind,
            UnifiedEventKind::OutputItemDone { item } if matches!(&item.kind, UnifiedOutputItemKind::FunctionCall { name, .. } if name == "shell")
        ));

        // messageStop → stop reason buffered until the trailing usage metadata
        let events = state.on_event(ConverseStreamOutput::MessageStop(
            MessageStopEvent::builder()
                .stop_reason(aws_sdk_bedrockruntime::types::StopReason::ToolUse)
                .build()
                .expect("message stop event"),
        ));
        assert!(
            events.is_empty(),
            "messageStop must not emit terminal events before usage metadata"
        );

        // metadata → Usage
        let events = state.on_event(ConverseStreamOutput::Metadata(
            ConverseStreamMetadataEvent::builder()
                .usage(
                    TokenUsage::builder()
                        .input_tokens(10)
                        .output_tokens(5)
                        .total_tokens(15)
                        .cache_read_input_tokens(3)
                        .cache_write_input_tokens(2)
                        .build()
                        .expect("token usage"),
                )
                .build(),
        ));
        assert!(matches!(
            &events[0].kind,
            UnifiedEventKind::Usage { usage, .. } if matches!(
                usage,
                EndpointUsage::Messages(MessagesUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cache_read_input_tokens: Some(3),
                    cache_creation_input_tokens: Some(2),
                    ..
                })
            )
        ));

        // stream end → CandidateDone then exactly one Completed
        let events = state.finish();
        assert_eq!(
            events.len(),
            2,
            "finish emits the stop reason and one completion"
        );
        assert!(matches!(
            &events[0].kind,
            UnifiedEventKind::CandidateDone { ending } if ending.to_chat() == "tool_calls"
        ));
        assert!(matches!(
            &events[1].kind,
            UnifiedEventKind::Completed { response: None }
        ));
    }

    #[test]
    fn converse_stream_skips_empty_reasoning_deltas() {
        let mut state = ConverseStreamState::new("m".into());

        let events = state.on_event(ConverseStreamOutput::ContentBlockDelta(
            ContentBlockDeltaEvent::builder()
                .content_block_index(0)
                .delta(ContentBlockDelta::ReasoningContent(
                    ReasoningContentBlockDelta::Text(String::new()),
                ))
                .build()
                .expect("empty reasoning delta"),
        ));
        assert!(
            !events.iter().any(|event| matches!(
                &event.kind,
                UnifiedEventKind::ContentPartDelta {
                    delta: UnifiedContentDelta::Thinking(_)
                }
            )),
            "empty reasoning deltas must not open a thinking block"
        );

        let events = state.on_event(ConverseStreamOutput::ContentBlockDelta(
            ContentBlockDeltaEvent::builder()
                .content_block_index(0)
                .delta(ContentBlockDelta::ReasoningContent(
                    ReasoningContentBlockDelta::Text("plan".into()),
                ))
                .build()
                .expect("reasoning delta"),
        ));
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            UnifiedEventKind::ContentPartDelta { delta: UnifiedContentDelta::Thinking(delta) } if delta == "plan"
        )));
    }

    #[test]
    fn converse_stream_forwards_reasoning_signature_as_signature_delta() {
        let mut state = ConverseStreamState::new("m".into());

        let events = state.on_event(ConverseStreamOutput::ContentBlockDelta(
            ContentBlockDeltaEvent::builder()
                .content_block_index(0)
                .delta(ContentBlockDelta::ReasoningContent(
                    ReasoningContentBlockDelta::Text("plan".into()),
                ))
                .build()
                .expect("reasoning delta"),
        ));
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            UnifiedEventKind::ContentPartDelta { delta: UnifiedContentDelta::Thinking(delta) } if delta == "plan"
        )));

        let events = state.on_event(ConverseStreamOutput::ContentBlockDelta(
            ContentBlockDeltaEvent::builder()
                .content_block_index(0)
                .delta(ContentBlockDelta::ReasoningContent(
                    ReasoningContentBlockDelta::Signature("sig-abc".into()),
                ))
                .build()
                .expect("signature delta"),
        ));
        assert!(
            events.iter().any(|event| matches!(
                &event.kind,
                UnifiedEventKind::ContentPartDelta { delta: UnifiedContentDelta::Signature(value) } if value == "sig-abc"
            )),
            "Bedrock reasoning signature must reach the unified stream"
        );
        assert!(
            events.iter().all(|event| !matches!(
                &event.kind,
                UnifiedEventKind::ContentPartDelta {
                    delta: UnifiedContentDelta::Thinking(_)
                }
            )),
            "a signature delta must not be emitted as thinking text"
        );
    }

    #[test]
    fn first_tool_block_has_distinct_output_index() {
        let mut state = ConverseStreamState::new("m".into());
        let events = state.on_event(ConverseStreamOutput::ContentBlockStart(
            ContentBlockStartEvent::builder()
                .content_block_index(0)
                .start(aws_sdk_bedrockruntime::types::ContentBlockStart::ToolUse(
                    aws_sdk_bedrockruntime::types::ToolUseBlockStart::builder()
                        .tool_use_id("call")
                        .name("lookup")
                        .build()
                        .expect("tool"),
                ))
                .build()
                .expect("start"),
        ));
        let mut response = UnifiedResponse::new(String::new(), "m".into());
        for event in &events {
            crate::provider::apply_event(&mut response, event).expect("aggregate");
        }
        assert_eq!(response.candidates[0].output.len(), 2);
        let events = state.on_event(ConverseStreamOutput::ContentBlockStop(
            ContentBlockStopEvent::builder()
                .content_block_index(0)
                .build()
                .expect("stop"),
        ));
        for event in &events {
            crate::provider::apply_event(&mut response, event).expect("aggregate done");
        }
        assert!(
            matches!(&response.candidates[0].output[1].kind, UnifiedOutputItemKind::FunctionCall { call_id, .. } if call_id == "call")
        );
    }

    #[test]
    fn converse_output_message_maps_to_unified() {
        let message = ConverseMessage::builder()
            .role(ConversationRole::Assistant)
            .content(ContentBlock::Text("answer".to_string()))
            .content(ContentBlock::ToolUse(
                ToolUseBlock::builder()
                    .tool_use_id("call_1")
                    .name("shell")
                    .input(json_value_to_document(&json!({"cmd": "ls"})))
                    .build()
                    .expect("tool use"),
            ))
            .build()
            .expect("message");
        let output = aws_sdk_bedrockruntime::operation::converse::ConverseOutput::builder()
            .output(ConverseOutput::Message(message))
            .stop_reason(StopReason::ToolUse)
            .usage(
                aws_sdk_bedrockruntime::types::TokenUsage::builder()
                    .input_tokens(10)
                    .output_tokens(4)
                    .total_tokens(14)
                    .build()
                    .expect("token usage"),
            )
            .build()
            .expect("converse output");

        let unified = converse_output_to_unified(output, "global.anthropic.claude-opus-5")
            .expect("map output");
        let chat = crate::openai_http_mapping::map_openai_response(unified.clone());
        assert_eq!(
            chat.choices[0].message.content,
            Some(Content::Text("answer".into()))
        );
        let calls = chat.choices[0]
            .message
            .tool_calls
            .as_ref()
            .expect("tool calls");
        assert_eq!(calls[0].function.name, "shell");
        assert_eq!(calls[0].function.arguments, r#"{"cmd":"ls"}"#);
        assert_eq!(chat.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        assert!(matches!(unified.usage, Some(EndpointUsage::Messages(_))));
    }

    #[test]
    fn converse_usage_keeps_anthropic_cache_buckets() {
        let usage = TokenUsage::builder()
            .input_tokens(11)
            .output_tokens(7)
            .total_tokens(18)
            .cache_read_input_tokens(13)
            .cache_write_input_tokens(17)
            .cache_details(
                CacheDetail::builder()
                    .ttl(CacheTtl::FiveMinutes)
                    .input_tokens(5)
                    .build()
                    .expect("5m cache detail"),
            )
            .cache_details(
                CacheDetail::builder()
                    .ttl(CacheTtl::OneHour)
                    .input_tokens(12)
                    .build()
                    .expect("1h cache detail"),
            )
            .build()
            .expect("token usage");

        let EndpointUsage::Messages(messages) = converse_usage_to_endpoint_usage(&usage) else {
            panic!("converse usage must keep the messages shape");
        };
        assert_eq!(messages.input_tokens, Some(11));
        assert_eq!(messages.output_tokens, Some(7));
        assert_eq!(messages.cache_read_input_tokens, Some(13));
        assert_eq!(messages.cache_creation_input_tokens, Some(17));
        let cache_creation = messages
            .cache_creation
            .as_ref()
            .expect("cache creation buckets");
        assert_eq!(cache_creation.ephemeral_5m_input_tokens, Some(5));
        assert_eq!(cache_creation.ephemeral_1h_input_tokens, Some(12));
        assert_eq!(
            serde_json::to_value(EndpointUsage::Messages(messages)).expect("serialize usage"),
            json!({
                "type": "messages",
                "payload": {
                    "input_tokens": 11,
                    "output_tokens": 7,
                    "cache_creation_input_tokens": 17,
                    "cache_read_input_tokens": 13,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": 5,
                        "ephemeral_1h_input_tokens": 12
                    },
                    "inference_geo": null,
                    "service_tier": null,
                    "server_tool_use": null
                }
            })
        );
    }

    #[test]
    fn converse_usage_without_cache_metrics_defaults_cache_buckets_to_zero() {
        let usage = TokenUsage::builder()
            .input_tokens(4)
            .output_tokens(2)
            .total_tokens(6)
            .build()
            .expect("token usage");

        let EndpointUsage::Messages(messages) = converse_usage_to_endpoint_usage(&usage) else {
            panic!("converse usage must keep the messages shape");
        };
        assert_eq!(messages.cache_read_input_tokens, Some(0));
        assert_eq!(messages.cache_creation_input_tokens, Some(0));
        let cache_creation = messages.cache_creation.expect("cache creation buckets");
        assert_eq!(cache_creation.ephemeral_5m_input_tokens, Some(0));
        assert_eq!(cache_creation.ephemeral_1h_input_tokens, Some(0));
    }

    #[test]
    fn empty_converse_usage_reports_no_quantities() {
        let EndpointUsage::Messages(messages) = empty_converse_usage() else {
            panic!("empty converse usage must keep the messages shape");
        };
        assert!(
            crate::usage_handler::flatten_usage_quantities_for_usage(&EndpointUsage::Messages(
                messages
            ))
            .is_empty()
        );
    }

    const SONNET: &str = "global.anthropic.claude-sonnet-5-5";

    #[test]
    fn claude_uses_default_max_tokens_when_client_omits_budget() {
        let request = request_from_value(
            &json!({"model":"alias","messages":[{"role":"user","content":"ask"}]}),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("Chat request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert_eq!(
            parts.inference.max_tokens(),
            Some(DEFAULT_CLAUDE_MAX_TOKENS)
        );
    }

    #[test]
    fn claude_client_max_tokens_overrides_default_budget() {
        let request = request_from_value(
            &json!({"model":"alias","max_completion_tokens":8192,
                "messages":[{"role":"user","content":"ask"}]}),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("Chat request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert_eq!(parts.inference.max_tokens(), Some(8192));
    }

    #[test]
    fn non_claude_bedrock_model_keeps_its_unspecified_budget() {
        let request = request_from_value(
            &json!({"model":"alias","messages":[{"role":"user","content":"ask"}]}),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("Chat request");
        let parts = unified_to_model_converse_request(&request, "amazon.nova-pro")
            .expect("Converse request");
        assert_eq!(parts.inference.max_tokens(), None);
    }

    #[test]
    fn system_checkpoint_on_empty_text_preserves_the_prefix_boundary() {
        let request = request_from_value(
            &json!({"model":"alias","system":[
            {"type":"text","text":"fixed"},
            {"type":"text","text":"","cache_control":{"type":"ephemeral","ttl":"1h"}},
            {"type":"text","text":"variable"}
        ],"messages":[{"role":"user","content":"ask"}]}),
            UnifiedSourceProtocol::Messages,
        )
        .expect("Messages request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert!(matches!(parts.system.as_deref(),
            Some([SystemContentBlock::Text(fixed), SystemContentBlock::CachePoint(point), SystemContentBlock::Text(variable)])
             if fixed == "fixed" && variable == "variable" && point.ttl() == Some(&CacheTtl::OneHour)));
    }

    #[test]
    fn message_checkpoint_on_empty_text_preserves_the_boundary_in_both_ingress_formats() {
        let message = json!({"role":"user","content":[
            {"type":"text","text":"fixed"},
            {"type":"text","text":"","cache_control":{"type":"ephemeral"}},
            {"type":"text","text":"variable"}
        ]});
        for protocol in [
            UnifiedSourceProtocol::ChatCompletions,
            UnifiedSourceProtocol::Messages,
        ] {
            let request =
                request_from_value(&json!({"model":"alias","messages":[message]}), protocol)
                    .expect("ingress request");
            let parts =
                unified_to_model_converse_request(&request, SONNET).expect("Converse request");
            assert!(matches!(parts.messages[0].content(),
                [ContentBlock::Text(fixed), ContentBlock::CachePoint(_), ContentBlock::Text(variable)]
                if fixed == "fixed" && variable == "variable"));
        }
    }

    #[test]
    fn openai_auto_caching_ignores_markers_on_disabled_tools() {
        for (mode, expected_checkpoint) in [("implicit", true), ("explicit", false)] {
            let raw = json!({"model":"alias","messages":[{"role":"user","content":"ask"}],
                "prompt_cache_options":{"mode":mode},"tool_choice":"none",
                "tools":[{"type":"function","cache_control":{"type":"ephemeral"},
                    "function":{"name":"lookup","parameters":{"type":"object"}}}]});
            let request = request_from_value(&raw, UnifiedSourceProtocol::ChatCompletions)
                .expect("Chat request");
            let parts =
                unified_to_model_converse_request(&request, SONNET).expect("Converse request");
            assert!(parts.tool_config.is_none());
            assert_eq!(has_encoded_cache_points(&parts), expected_checkpoint);
        }
    }

    #[test]
    fn conversation_rejects_cache_control_without_a_representable_boundary() {
        let messages = request_from_value(&json!({"model":"alias","system":"base","messages":[
            {"role":"user","content":[{"type":"text","text":"","cache_control":{"type":"ephemeral","ttl":"1h"}}]},
            {"role":"system","content":"policy"},
            {"role":"user","content":"ask"}
        ]}), UnifiedSourceProtocol::Messages).expect("Messages request");
        for model in [SONNET, "global.anthropic.claude-sonnet-4-6"] {
            let err = unified_to_model_converse_request(&messages, model)
                .expect_err("unplaceable checkpoint");
            assert!(
                err.contains("cache_control has no preceding content"),
                "{err}"
            );
        }

        for mode in ["implicit", "explicit"] {
            let chat = request_from_value(
                &json!({"model":"alias","prompt_cache_options":{"mode":mode},"messages":[
                    {"role":"user","content":[
                        {"type":"text","text":"","cache_control":{"type":"ephemeral"}},
                        {"type":"text","text":"ask"}
                    ]}
                ]}),
                UnifiedSourceProtocol::ChatCompletions,
            )
            .expect("Chat request");
            let err = unified_to_model_converse_request(&chat, SONNET)
                .expect_err("unplaceable checkpoint");
            assert!(
                err.contains("cache_control has no preceding content"),
                "{err}"
            );
        }
    }

    #[test]
    fn converse_checks_the_first_encoded_message_after_filtering_empty_turns() {
        let request = request_from_value(
            &json!({"model":"alias","messages":[
                {"role":"user","content":[{"type":"text","text":"","custom_marker":true}]},
                {"role":"system","content":"policy"},
                {"role":"user","content":"ask"}
            ]}),
            UnifiedSourceProtocol::Messages,
        )
        .expect("Messages request");
        for model in [SONNET, "global.anthropic.claude-sonnet-4-6"] {
            let err = unified_to_model_converse_request(&request, model)
                .expect_err("leading system is illegal");
            assert!(err.contains("first Bedrock Converse message"), "{err}");
        }
    }

    #[test]
    fn converse_rejects_empty_system_and_tool_result_boundaries_without_content() {
        let marked_empty = json!({"type":"text","text":"","cache_control":{"type":"ephemeral"}});
        let system = request_from_value(
            &json!({"model":"alias","system":[marked_empty],
                "messages":[{"role":"user","content":"ask"}]
            }),
            UnifiedSourceProtocol::Messages,
        )
        .expect("Messages request");
        assert!(
            unified_to_model_converse_request(&system, SONNET)
                .expect_err("empty system boundary")
                .contains("cache_control on empty system text")
        );

        let tool = request_from_value(
            &chat_request_with_tool_result(json!([marked_empty])),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("Chat request");
        assert!(
            unified_to_model_converse_request(&tool, SONNET)
                .expect_err("empty tool result boundary")
                .contains("cache_control on empty tool-result text")
        );
    }

    #[test]
    fn native_system_message_cache_control_sets_a_checkpoint_at_the_end() {
        let request = request_from_value(&json!({"model":"alias","messages":[
            {"role":"user","content":"ask"},
            {"role":"system","content":"update","clear_at":"never","cache_control":{"type":"ephemeral","ttl":"1h"}}
        ]}), UnifiedSourceProtocol::Messages).expect("Messages request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert_eq!(parts.messages[1].role().as_str(), "system");
        assert!(
            matches!(parts.messages[1].content(), [ContentBlock::Text(text), ContentBlock::CachePoint(point)]
            if text == "update" && point.ttl() == Some(&CacheTtl::OneHour))
        );
    }

    #[test]
    fn converse_rejects_system_controls_it_cannot_honor() {
        let cases = [
            ("clear_at", json!("next_user_message"), json!("temporary")),
            ("output_config", json!({"effort":"low"}), json!([])),
        ];
        for (field, value, content) in cases {
            let mut system = json!({"role":"system","content":content});
            system[field] = value;
            let request = request_from_value(
                &json!({"model":"alias","messages":[
                    {"role":"user","content":"ask"},system
                ]}),
                UnifiedSourceProtocol::Messages,
            )
            .expect("Messages request");
            assert!(
                unified_to_model_converse_request(&request, SONNET)
                    .expect_err("unsupported system control")
                    .contains(field)
            );
        }
    }

    #[test]
    fn openai_fixed_checkpoint_is_shared_when_only_the_question_changes() {
        let system = "Keep the output short.";
        for protocol in [
            UnifiedSourceProtocol::ChatCompletions,
            UnifiedSourceProtocol::Responses,
        ] {
            let encode = |question| {
                let raw = match protocol {
                    UnifiedSourceProtocol::ChatCompletions => json!({
                        "model":"public-alias", "messages":[
                            {"role":"system","content":system},{"role":"user","content":question}
                        ], "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]
                    }),
                    UnifiedSourceProtocol::Responses => json!({
                        "model":"public-alias", "instructions":system, "input":question,
                        "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]
                    }),
                    UnifiedSourceProtocol::Messages => unreachable!(),
                };
                let request = request_from_value(&raw, protocol).expect("OpenAI request");
                assert!(request.source_extensions.is_none());
                unified_to_model_converse_request(&request, SONNET).expect("Converse request")
            };
            let first = encode("first question");
            let next = encode("other question");
            assert_eq!(first.system, next.system);
            assert_eq!(first.tool_config, next.tool_config);
            assert_ne!(first.messages, next.messages);
            assert!(
                matches!(first.system.as_deref(), Some([SystemContentBlock::Text(text), SystemContentBlock::CachePoint(point)])
                if text == system && point.ttl().is_none())
            );
            assert!(matches!(
                first.tool_config.expect("tools").tools.as_slice(),
                [ConverseTool::ToolSpec(_)]
            ));
            assert!(
                matches!(next.messages[0].content(), [ContentBlock::Text(text), ContentBlock::CachePoint(point)]
                if text == "other question" && point.ttl().is_none())
            );
            assert!(next.additional_model_request_fields.is_none());
        }
    }

    #[test]
    fn rolling_checkpoint_moves_after_each_complete_tool_result_batch() {
        let mut input = vec![json!({"type":"message","role":"user","content":"start"})];
        let mut previous = Vec::new();
        for turn in 0..3 {
            if turn > 0 {
                for id in ['a', 'b'] {
                    input.push(json!({"type":"function_call","call_id":format!("{id}-{turn}"),"name":"lookup","arguments":"{}"}));
                }
                for id in ['a', 'b'] {
                    input.push(json!({"type":"function_call_output","call_id":format!("{id}-{turn}"),"output":format!("result {id}-{turn}")}));
                }
            }
            let request = request_from_value(
                &json!({"model":"alias", "input":input}),
                UnifiedSourceProtocol::Responses,
            )
            .expect("Responses request");
            let mut parts =
                unified_to_model_converse_request(&request, SONNET).expect("Converse request");
            let last = parts.messages.last_mut().expect("user message");
            assert!(
                matches!(last.content.pop(), Some(ContentBlock::CachePoint(point)) if point.ttl().is_none())
            );
            if turn > 0 {
                assert!(
                    matches!(last.content(), [ContentBlock::ToolResult(a), ContentBlock::ToolResult(b)]
                    if a.tool_use_id == format!("a-{turn}") && b.tool_use_id == format!("b-{turn}"))
                );
            }
            assert!(parts.messages.starts_with(&previous));
            assert_eq!(
                parts.messages,
                unified_to_converse_request(&request)
                    .expect("unmarked request")
                    .messages
            );
            previous = parts.messages;
        }
    }

    #[test]
    fn openai_tools_only_anchor_and_no_rolling_checkpoint_on_assistant_prefill() {
        let request = request_from_value(&json!({
            "model":"alias", "messages":[{"role":"user","content":"ask"},{"role":"assistant","content":"prefill"}],
            "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]
        }), UnifiedSourceProtocol::ChatCompletions).expect("Chat request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert!(
            matches!(parts.tool_config.expect("tools").tools.as_slice(), [ConverseTool::ToolSpec(_), ConverseTool::CachePoint(point)] if point.ttl().is_none())
        );
        assert!(parts.system.is_none());
        assert_eq!(
            parts.messages,
            unified_to_converse_request(&request)
                .expect("unmarked request")
                .messages
        );
    }

    #[test]
    fn openai_uses_actual_supported_bedrock_model_not_public_alias() {
        let request = request_from_value(
            &json!({"model":"claude-fable-5", "input":"ask"}),
            UnifiedSourceProtocol::Responses,
        )
        .expect("Responses request");
        for model in [
            "amazon.nova-pro",
            "global.anthropic.claude-unknown",
            "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/claude-fable-5",
        ] {
            let parts =
                unified_to_model_converse_request(&request, model).expect("Converse request");
            assert!(
                matches!(parts.messages[0].content(), [ContentBlock::Text(_)]),
                "{model}"
            );
        }
        for model in [
            "global.anthropic.claude-fable-5",
            "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-5-5",
            "global.anthropic.claude-haiku-4-5-20251001-v1:0",
        ] {
            let parts =
                unified_to_model_converse_request(&request, model).expect("Converse request");
            assert!(
                matches!(
                    parts.messages[0].content(),
                    [ContentBlock::Text(_), ContentBlock::CachePoint(_)]
                ),
                "{model}"
            );
        }
    }

    #[test]
    fn chat_manual_checkpoint_is_not_supplemented() {
        let request = request_from_value(&json!({
            "model":"alias","messages":[
                {"role":"system","content":"system"}, {"role":"user","content":[
                    {"type":"text","text":"fixed","cache_control":{"type":"ephemeral","ttl":"1h"}},
                    {"type":"text","text":"variable"}
                ]}
            ]
        }), UnifiedSourceProtocol::ChatCompletions).expect("Chat request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert!(matches!(
            parts.system.as_deref(),
            Some([SystemContentBlock::Text(_)])
        ));
        assert!(
            matches!(parts.messages[0].content(), [ContentBlock::Text(a), ContentBlock::CachePoint(point), ContentBlock::Text(b)]
            if a == "fixed" && point.ttl() == Some(&CacheTtl::OneHour) && b == "variable")
        );
    }

    #[test]
    fn responses_explicit_mode_does_not_enable_automatic_cache_or_drop_explicit_breakpoints() {
        let explicit_mode = request_from_value(&json!({
            "model":"alias","instructions":"system","input":"ask","prompt_cache_options":{"mode":"explicit"}
        }), UnifiedSourceProtocol::Responses).expect("Responses request");
        let parts =
            unified_to_model_converse_request(&explicit_mode, SONNET).expect("Converse request");
        assert!(matches!(
            parts.system.as_deref(),
            Some([SystemContentBlock::Text(_)])
        ));
        assert!(matches!(
            parts.messages[0].content(),
            [ContentBlock::Text(_)]
        ));

        let explicit_breakpoint = request_from_value(&json!({"model":"alias","input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"ask","prompt_cache_breakpoint":{"mode":"explicit"}}]}
        ]}), UnifiedSourceProtocol::Responses).expect("Responses request");
        assert!(
            unified_to_model_converse_request(&explicit_breakpoint, SONNET)
                .expect_err("unsupported breakpoint")
                .contains("prompt_cache_breakpoint")
        );
    }

    #[test]
    fn chat_rejects_openai_breakpoints_instead_of_silently_replacing_them() {
        let mut raw = json!({"model":"alias","messages":[{"role":"user","content":[
            {"type":"text","text":"ask","prompt_cache_breakpoint":{"mode":"explicit"}}
        ]}]});
        let request =
            request_from_value(&raw, UnifiedSourceProtocol::ChatCompletions).expect("Chat request");
        assert_eq!(
            unified_to_model_converse_request(&request, SONNET)
                .expect_err("unsupported breakpoint"),
            UNSUPPORTED_OPENAI_CACHE_BREAKPOINT
        );

        let text = &mut raw["messages"][0]["content"][0];
        text["prompt_cache_breakpoint"] = Value::Null;
        text["cache_control"] = Value::Null;
        let request = request_from_value(&raw, UnifiedSourceProtocol::ChatCompletions)
            .expect("Chat request with null cache hints");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert!(matches!(
            parts.messages[0].content(),
            [ContentBlock::Text(_), ContentBlock::CachePoint(_)]
        ));
    }

    #[test]
    fn converse_rejects_untranslatable_explicit_ttl() {
        let request = request_from_value(
            &json!({
                "model":"alias", "input":"ask", "prompt_cache_options":{"ttl":"30m"}
            }),
            UnifiedSourceProtocol::Responses,
        )
        .expect("Responses request");
        assert!(
            unified_to_model_converse_request(&request, SONNET)
                .expect_err("cannot honor a 30-minute TTL")
                .contains("prompt_cache_options.ttl")
        );

        let request = request_from_value(
            &json!({"model":"alias","messages":[{"role":"user","content":[
                {"type":"text","text":"ask","cache_control":{"type":"ephemeral","ttl":"30m"}}
            ]}]}),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("Chat request");
        assert!(
            unified_to_model_converse_request(&request, SONNET)
                .expect_err("cannot shorten an explicit block TTL")
                .contains("cache_control.ttl")
        );
    }

    fn chat_request_with_tool_result(content: Value) -> Value {
        json!({"model":"alias", "messages":[
            {"role":"system","content":"system"},
            {"role":"user","content":"ask"},
            {"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call_1","content":content}
        ], "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]})
    }

    #[test]
    fn chat_tool_result_tail_marker_becomes_one_explicit_checkpoint() {
        let raw = chat_request_with_tool_result(json!([
            {"type":"text","text":"first"},
            {"type":"text","text":"last","cache_control":{"type":"ephemeral","ttl":"1h"}}
        ]));
        let request =
            request_from_value(&raw, UnifiedSourceProtocol::ChatCompletions).expect("Chat request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert!(matches!(
            parts.system.as_deref(),
            Some([SystemContentBlock::Text(_)])
        ));
        assert!(
            matches!(parts.messages.last().expect("result message").content(),
            [ContentBlock::ToolResult(result), ContentBlock::CachePoint(point)]
                if matches!(result.content(), [ToolResultContentBlock::Text(first), ToolResultContentBlock::Text(last)] if first == "first" && last == "last")
                    && point.ttl() == Some(&CacheTtl::OneHour))
        );
    }

    #[test]
    fn chat_tool_result_inner_marker_cannot_move_past_later_content() {
        let raw = chat_request_with_tool_result(json!([
            {"type":"text","text":"first","cache_control":{"type":"ephemeral"}},
            {"type":"text","text":"last"}
        ]));
        let request =
            request_from_value(&raw, UnifiedSourceProtocol::ChatCompletions).expect("Chat request");
        assert!(
            unified_to_model_converse_request(&request, SONNET)
                .expect_err("Converse cannot cache a partial tool result")
                .contains("last non-empty content block")
        );
    }

    #[test]
    fn messages_leading_system_markers_are_encoded_at_the_start_for_both_model_generations() {
        let request = request_from_value(&json!({"model":"alias","system":"base","messages":[
            {"role":"system","content":[{"type":"text","text":"extra","cache_control":{"type":"ephemeral","ttl":"1h"}}]},
            {"role":"user","content":"ask"}
        ]}), UnifiedSourceProtocol::Messages).expect("Messages request");
        for model in [SONNET, "global.anthropic.claude-sonnet-4-6"] {
            let parts =
                unified_to_model_converse_request(&request, model).expect("Converse request");
            assert!(
                matches!(parts.system.as_deref(), Some([SystemContentBlock::Text(base), SystemContentBlock::Text(extra), SystemContentBlock::CachePoint(point)])
                if base == "base" && extra == "extra" && point.ttl() == Some(&CacheTtl::OneHour))
            );
            assert_eq!(parts.messages.len(), 1);
            assert_eq!(parts.messages[0].role(), &ConversationRole::User);
        }
    }

    #[test]
    fn messages_empty_user_placeholders_do_not_send_a_leading_system_turn_to_bedrock() {
        for content in [
            Value::Null,
            json!([]),
            json!(""),
            json!([{"type":"text","text":""}]),
            json!([{"type":"text","text":"","cache_control":null}]),
            json!([{"type":"text","text":"","citations":null}]),
            json!([{"type":"text","text":"","citations":[]}]),
        ] {
            let request = request_from_value(
                &json!({"model":"alias","messages":[
                    {"role":"user","content":content},
                    {"role":"system","content":"policy"},
                    {"role":"user","content":"ask"}
                ]}),
                UnifiedSourceProtocol::Messages,
            )
            .expect("Messages request");
            for model in [SONNET, "global.anthropic.claude-sonnet-4-6"] {
                let parts =
                    unified_to_model_converse_request(&request, model).expect("Converse request");
                assert!(
                    matches!(parts.system.as_deref(), Some([SystemContentBlock::Text(text)]) if text == "policy")
                );
                let [first] = parts.messages.as_slice() else {
                    panic!("an empty user placeholder must not become a Converse history entry");
                };
                assert_eq!(first.role(), &ConversationRole::User);
                assert!(matches!(first.content(), [ContentBlock::Text(text)] if text == "ask"));
            }
        }
    }

    #[test]
    fn messages_explicit_cache_markers_remain_in_place_in_history() {
        let request = request_from_value(&json!({"model":"alias","system":"base policy","messages":[
            {"role":"user","content":"start"},
            {"role":"system","content":[{"type":"text","text":"context","cache_control":{"type":"ephemeral"}}]},
            {"role":"assistant","content":[{"type":"thinking","thinking":"","signature":"opaque"},{"type":"text","text":"ready"}]},
            {"role":"user","content":"continue"}
        ]}), UnifiedSourceProtocol::Messages).expect("Messages request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert!(
            matches!(parts.system.as_deref(), Some([SystemContentBlock::Text(text)]) if text == "base policy")
        );
        assert_eq!(
            parts
                .messages
                .iter()
                .map(|message| message.role())
                .collect::<Vec<_>>(),
            [
                &ConversationRole::User,
                &ConversationRole::from("system"),
                &ConversationRole::Assistant,
                &ConversationRole::User
            ]
        );
        assert!(
            matches!(parts.messages[1].content(), [ContentBlock::Text(text), ContentBlock::CachePoint(_)] if text == "context")
        );
        assert!(
            matches!(parts.messages[2].content(), [ContentBlock::ReasoningContent(ReasoningContentBlock::ReasoningText(thought)), ContentBlock::Text(_)]
            if thought.text.is_empty() && thought.signature.as_deref() == Some("opaque"))
        );
        assert!(matches!(
            parts.messages[3].content(),
            [ContentBlock::Text(_)]
        ));
        assert!(
            unified_to_model_converse_request(&request, "global.anthropic.claude-sonnet-4-6")
                .expect_err("older model does not support system history")
                .contains("Unexpected role \"system\"")
        );
    }

    #[test]
    fn messages_only_uses_top_level_cache_when_requested_and_supported() {
        let mut raw =
            json!({"model":"alias","system":"system","messages":[{"role":"user","content":"ask"}]});
        let request =
            request_from_value(&raw, UnifiedSourceProtocol::Messages).expect("Messages request");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert!(parts.additional_model_request_fields.is_none());
        assert!(matches!(
            parts.system.as_deref(),
            Some([SystemContentBlock::Text(_)])
        ));
        assert!(matches!(
            parts.messages[0].content(),
            [ContentBlock::Text(_)]
        ));

        let control = json!({"type":"ephemeral","ttl":"1h"});
        raw["cache_control"] = control.clone();
        let request = request_from_value(&raw, UnifiedSourceProtocol::Messages)
            .expect("Messages request with auto-cache");
        let parts = unified_to_model_converse_request(&request, SONNET).expect("Converse request");
        assert_eq!(
            document_to_json_value(
                parts
                    .additional_model_request_fields
                    .as_ref()
                    .expect("Claude fields")
            ),
            json!({"cache_control":control})
        );
        assert!(
            unified_to_model_converse_request(&request, "global.anthropic.claude-fable-5")
                .expect_err("explicit-checkpoint-only model")
                .contains("top-level cache_control")
        );
    }

    #[test]
    fn messages_delegates_explicit_cache_and_history_validation_for_opaque_inference_targets() {
        let control = json!({"type":"ephemeral","ttl":"1h"});
        let request = request_from_value(
            &json!({"model":"alias", "cache_control":control,
                "messages":[{"role":"user","content":"ask"},{"role":"system","content":"update"}]
            }),
            UnifiedSourceProtocol::Messages,
        )
        .expect("Messages request");
        for model in [
            "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/opaque123",
            "opaque123",
        ] {
            let parts = unified_to_model_converse_request(&request, model)
                .expect("explicit caller controls reach the upstream");
            assert_eq!(
                document_to_json_value(
                    parts
                        .additional_model_request_fields
                        .as_ref()
                        .expect("cache control")
                ),
                json!({"cache_control":control})
            );
            assert_eq!(parts.messages[1].role().as_str(), "system");
        }
        assert!(
            unified_to_model_converse_request(&request, "amazon.nova-pro")
                .expect_err("a known non-Claude model cannot use native cache_control")
                .contains("top-level cache_control")
        );
    }

    /// Content part that marks the end of a cacheable prefix.
    fn cached_text(text: &str, cache: Value) -> UnifiedContentPart {
        UnifiedContentPart {
            cache_control: Some(UnifiedCacheControl::Messages(cache)),
            ..UnifiedContentPart::text(text.to_string())
        }
    }

    fn cache_point_ttl(block: &ContentBlock) -> Option<CacheTtl> {
        let ContentBlock::CachePoint(point) = block else {
            panic!("expected a cache point block");
        };
        point.ttl().cloned()
    }

    #[test]
    fn converse_request_places_cache_points_after_marked_blocks() {
        let mut request = UnifiedRequest::default();
        request.instructions = Some(vec![UnifiedInputItem::new(UnifiedInputItemKind::Message {
            role: UnifiedRole::System,
            content: vec![
                UnifiedContentPart::text("policy".to_string()),
                cached_text("long context", json!({"type": "ephemeral", "ttl": "1h"})),
            ],
            phase: None,
        })]);
        request
            .input
            .push(UnifiedInputItem::new(UnifiedInputItemKind::Message {
                role: UnifiedRole::User,
                content: vec![cached_text("hi", json!({"type": "ephemeral"}))],
                phase: None,
            }));
        request
            .input
            .push(UnifiedInputItem::new(UnifiedInputItemKind::FunctionCall {
                call_id: "call_1".to_string(),
                name: "shell".to_string(),
                arguments: json!({"cmd": "ls"}).to_string(),
                caller: None,
                cache_control: Some(UnifiedCacheControl::ChatCompletions(
                    json!({"type": "ephemeral", "ttl": "5m"}),
                )),
            }));
        request.input.push(UnifiedInputItem::new(
            UnifiedInputItemKind::FunctionCallOutput {
                call_id: "call_1".to_string(),
                output: UnifiedToolOutput::Text("listing".to_string()),
                is_error: None,
                cache_control: Some(UnifiedCacheControl::Messages(json!({"type": "ephemeral"}))),
            },
        ));
        request.tools = Some(vec![UnifiedTool {
            cache_control: Some(UnifiedCacheControl::Messages(json!({"type": "ephemeral"}))),
            source_extensions: None,
            kind: UnifiedToolKind::Function {
                name: "shell".to_string(),
                description: Some("run a command".to_string()),
                parameters: json!({"type": "object"}),
                strict: None,
                allowed_callers: None,
            },
        }]);

        let parts = unified_to_converse_request(&request).expect("converse request");

        let system = parts.system.expect("system blocks");
        assert_eq!(system.len(), 3);
        assert!(matches!(&system[0], SystemContentBlock::Text(text) if text == "policy"));
        assert!(matches!(&system[1], SystemContentBlock::Text(text) if text == "long context"));
        let SystemContentBlock::CachePoint(point) = &system[2] else {
            panic!("system cache point must follow the marked text");
        };
        assert_eq!(point.ttl(), Some(&CacheTtl::OneHour));

        assert_eq!(parts.messages.len(), 3);
        let user = parts.messages[0].content();
        assert!(matches!(&user[0], ContentBlock::Text(text) if text == "hi"));
        assert_eq!(cache_point_ttl(&user[1]), None);

        let assistant = parts.messages[1].content();
        assert!(matches!(&assistant[0], ContentBlock::ToolUse(_)));
        assert_eq!(cache_point_ttl(&assistant[1]), Some(CacheTtl::FiveMinutes));

        let tool_result = parts.messages[2].content();
        assert!(matches!(&tool_result[0], ContentBlock::ToolResult(_)));
        assert_eq!(cache_point_ttl(&tool_result[1]), None);

        let tools = parts.tool_config.expect("tool config").tools;
        assert_eq!(tools.len(), 2);
        assert!(matches!(&tools[0], ConverseTool::ToolSpec(_)));
        assert!(matches!(&tools[1], ConverseTool::CachePoint(_)));
    }

    #[test]
    fn converse_request_without_cache_control_has_no_cache_points() {
        let mut request = UnifiedRequest::default();
        request.instructions = Some(vec![UnifiedInputItem::new(UnifiedInputItemKind::Message {
            role: UnifiedRole::System,
            content: vec![UnifiedContentPart::text("policy".to_string())],
            phase: None,
        })]);
        request
            .input
            .push(UnifiedInputItem::new(UnifiedInputItemKind::Message {
                role: UnifiedRole::User,
                content: vec![UnifiedContentPart::text("hi".to_string())],
                phase: None,
            }));
        request.tools = Some(vec![UnifiedTool {
            cache_control: None,
            source_extensions: None,
            kind: UnifiedToolKind::Function {
                name: "shell".to_string(),
                description: None,
                parameters: json!({"type": "object"}),
                strict: None,
                allowed_callers: None,
            },
        }]);

        let parts = unified_to_converse_request(&request).expect("converse request");

        let system = parts.system.expect("system blocks");
        assert!(
            system
                .iter()
                .all(|block| matches!(block, SystemContentBlock::Text(_)))
        );
        assert!(parts.messages.iter().all(|message| {
            message
                .content()
                .iter()
                .all(|block| !matches!(block, ContentBlock::CachePoint(_)))
        }));
        let tools = parts.tool_config.expect("tool config").tools;
        assert!(
            tools
                .iter()
                .all(|tool| matches!(tool, ConverseTool::ToolSpec(_)))
        );
    }
}
