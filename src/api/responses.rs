//! `/responses` API: OpenAI Responses parse / serialize / SSE state machine.
//!
//! parse: native request -> unified IR; unmodeled fields are
//! retained in source-tagged extensions and merged back upstream by the
//! dialect (codex fidelity). serialize: IR -> native response object and
//! `event:`/`data:` SSE frames (including reasoning events).

use serde_json::{Value, json};

use crate::openai_http_mapping::{empty_usage, map_usage_to_openai};
use crate::openai_responses_types::{
    ResponsesFunctionCallItem, ResponsesOutputItem, ResponsesStreamEvent,
};
use crate::provider::{
    UnifiedCacheControl, UnifiedCandidate, UnifiedContentPart, UnifiedContentPartKind,
    UnifiedEnding, UnifiedInputItem, UnifiedInputItemKind, UnifiedMediaSource,
    UnifiedMessageBoundary, UnifiedOutputItem, UnifiedResponseError, UnifiedRole, UnifiedTool,
    UnifiedToolChoice, UnifiedToolKind, UnifiedToolOutput, input_item_with_boundary,
    merge_extensions, output_from_input, parse_role, response_envelope, role_name,
    source_extensions, unsupported_messages_system_control, value_string,
};
use crate::provider::{
    UnifiedContentDelta, UnifiedEventKind, UnifiedItemDelta, UnifiedOutputItemKind, UnifiedRequest,
    UnifiedResponseStatus, UnifiedSourceProtocol,
};
use crate::provider::{UnifiedEvent, UnifiedResponse};
use crate::usage_handler::EndpointUsage;
use std::collections::HashMap;

/// API request parse failure (HTTP 400).
#[derive(Debug)]
pub struct ResponsesParseError {
    pub message: String,
}

/// Responses request bytes -> unified IR with source-tagged extensions.
pub fn parse_request(body: &[u8]) -> Result<UnifiedRequest, ResponsesParseError> {
    let value = serde_json::from_slice(body).map_err(|err| ResponsesParseError {
        message: format!("invalid request body: {err}"),
    })?;
    request_from_value(&value).map_err(|message| ResponsesParseError { message })
}

const PROTOCOL: UnifiedSourceProtocol = UnifiedSourceProtocol::Responses;
fn media_source(value: &Value) -> Result<UnifiedMediaSource, String> {
    if let Some(file_id) = value_string(value, "file_id") {
        return Ok(UnifiedMediaSource::FileId { file_id });
    }
    if let Some(url) = value_string(value, "image_url").or_else(|| value_string(value, "file_url"))
    {
        return Ok(if url.starts_with("data:") {
            UnifiedMediaSource::DataUrl { url }
        } else {
            UnifiedMediaSource::Url { url }
        });
    }
    let data = value_string(value, "file_data").ok_or("media requires URL, file ID or data")?;
    Ok(if data.starts_with("data:") {
        UnifiedMediaSource::DataUrl { url: data }
    } else {
        UnifiedMediaSource::Base64 {
            data,
            media_type: "application/octet-stream".into(),
        }
    })
}
fn source_value(source: &UnifiedMediaSource, image: bool) -> Value {
    match source {
        UnifiedMediaSource::FileId { file_id } => json!({"file_id":file_id}),
        UnifiedMediaSource::Url { url } => {
            if image {
                json!({"image_url":url})
            } else {
                json!({"file_url":url})
            }
        }
        UnifiedMediaSource::DataUrl { url } => {
            if image {
                json!({"image_url":url})
            } else {
                json!({"file_data":url})
            }
        }
        UnifiedMediaSource::Base64 { data, media_type } => {
            let url = format!("data:{media_type};base64,{data}");
            if image {
                json!({"image_url":url})
            } else {
                json!({"file_data":url})
            }
        }
    }
}
pub fn parse_content(value: &Value) -> Result<Vec<UnifiedContentPart>, String> {
    if let Some(text) = value.as_str() {
        return Ok(vec![UnifiedContentPart::text(text.into())]);
    }
    if value.is_null() {
        return Ok(vec![]);
    }
    value
        .as_array()
        .ok_or("content must be text or parts")?
        .iter()
        .map(|part| {
            let kind = match part["type"].as_str().unwrap_or("") {
                "input_text" | "output_text" => UnifiedContentPartKind::Text {
                    text: value_string(part, "text").unwrap_or_default(),
                    annotations: part["annotations"].as_array().cloned().unwrap_or_default(),
                    citations: None,
                    logprobs: part["logprobs"].as_array().cloned(),
                },
                "reasoning_text" => UnifiedContentPartKind::Thinking {
                    text: value_string(part, "text").unwrap_or_default(),
                    signature: None,
                },
                "refusal" => UnifiedContentPartKind::Refusal {
                    text: value_string(part, "refusal").unwrap_or_default(),
                },
                "input_image" => UnifiedContentPartKind::Image {
                    source: media_source(part)?,
                    detail: value_string(part, "detail"),
                    transformations: None,
                },
                "input_file" => UnifiedContentPartKind::File {
                    source: media_source(part)?,
                    filename: value_string(part, "filename"),
                    detail: value_string(part, "detail"),
                },
                kind => UnifiedContentPartKind::Other {
                    part_type: kind.into(),
                    payload: part.clone(),
                },
            };
            Ok(UnifiedContentPart {
                kind,
                cache_control: part
                    .get("prompt_cache_breakpoint")
                    .map(|value| UnifiedCacheControl::Responses(value.clone())),
                source_extensions: source_extensions(
                    part,
                    &[
                        "text",
                        "annotations",
                        "logprobs",
                        "refusal",
                        "detail",
                        "filename",
                        "prompt_cache_breakpoint",
                    ],
                    PROTOCOL,
                ),
            })
        })
        .collect()
}
pub fn content_value(part: &UnifiedContentPart, output: bool) -> Result<Value, String> {
    let mut value = match &part.kind {
        UnifiedContentPartKind::Text {
            text,
            annotations,
            logprobs,
            ..
        } => {
            let native_type = part
                .source_extensions
                .as_ref()
                .filter(|ext| ext.protocol == PROTOCOL)
                .and_then(|ext| ext.fields.get("type"))
                .and_then(Value::as_str);
            let kind = if output {
                "output_text"
            } else {
                native_type.unwrap_or("input_text")
            };
            let mut value = json!({"type":kind,"text":text});
            if kind == "output_text" {
                value["annotations"] = json!(annotations);
                if let Some(logprobs) = logprobs {
                    value["logprobs"] = json!(logprobs);
                }
            }
            value
        }
        UnifiedContentPartKind::Thinking {
            text,
            signature: None,
        } => json!({"type":"reasoning_text","text":text}),
        UnifiedContentPartKind::Refusal { text } => json!({"type":"refusal","refusal":text}),
        UnifiedContentPartKind::Image { source, detail, .. } => {
            let mut value = source_value(source, true);
            value["type"] = json!("input_image");
            if let Some(detail) = detail {
                value["detail"] = json!(detail);
            }
            value
        }
        UnifiedContentPartKind::File {
            source,
            filename,
            detail,
        } => {
            let mut value = source_value(source, false);
            value["type"] = json!("input_file");
            if let Some(filename) = filename {
                value["filename"] = json!(filename);
            }
            if let Some(detail) = detail {
                value["detail"] = json!(detail);
            }
            value
        }
        UnifiedContentPartKind::Other { payload, .. }
        | UnifiedContentPartKind::Audio { payload, .. } => payload.clone(),
        _ => return Err("content has no Responses representation".into()),
    };
    if let Some(UnifiedCacheControl::Responses(cache)) = &part.cache_control {
        value["prompt_cache_breakpoint"] = cache.clone();
    }
    merge_extensions(&mut value, part.source_extensions.as_ref(), PROTOCOL);
    Ok(value)
}
fn parse_output(value: &Value) -> Result<UnifiedToolOutput, String> {
    Ok(if let Some(text) = value.as_str() {
        UnifiedToolOutput::Text(text.into())
    } else if value.is_array() {
        UnifiedToolOutput::Content(parse_content(value)?)
    } else if value.is_null() {
        UnifiedToolOutput::Missing
    } else {
        UnifiedToolOutput::Json(value.clone())
    })
}
fn parse_item(value: &Value, index: usize) -> Result<UnifiedInputItem, String> {
    parse_item_with_boundary(value, index, None)
}

/// Parse one native item, attaching the conversational turn it belongs to.
///
/// OpenAI Responses exposes `input` as a flat, chronologically ordered item
/// list; membership of an item in an assistant turn (its `reasoning` and
/// `function_call` items) or in the single user turn that answers that turn's
/// tool calls is positional, so the caller derives the boundary and passes it
/// in here.
fn parse_item_with_boundary(
    value: &Value,
    index: usize,
    boundary: Option<UnifiedMessageBoundary>,
) -> Result<UnifiedInputItem, String> {
    let kind = match value["type"].as_str().unwrap_or("message") {
        "message" => UnifiedInputItemKind::Message {
            role: parse_role(value["role"].as_str().ok_or("message requires role")?)?,
            content: parse_content(&value["content"])?,
            phase: value_string(value, "phase"),
        },
        "function_call" => UnifiedInputItemKind::FunctionCall {
            call_id: value_string(value, "call_id").ok_or("function_call requires call_id")?,
            name: value_string(value, "name").ok_or("function_call requires name")?,
            arguments: value_string(value, "arguments").unwrap_or_default(),
            caller: None,
            cache_control: None,
        },
        "function_call_output" => UnifiedInputItemKind::FunctionCallOutput {
            call_id: value_string(value, "call_id")
                .ok_or("function_call_output requires call_id")?,
            output: parse_output(&value["output"])?,
            is_error: None,
            cache_control: None,
        },
        "reasoning" => UnifiedInputItemKind::Reasoning {
            summary: value["summary"].as_array().cloned().unwrap_or_default(),
            content: value
                .get("content")
                .filter(|value| !value.is_null())
                .map(parse_content)
                .transpose()?,
            encrypted_content: value_string(value, "encrypted_content"),
        },
        "item_reference" => UnifiedInputItemKind::ItemReference {
            id: value_string(value, "id").ok_or("item reference requires id")?,
        },
        kind => UnifiedInputItemKind::Other {
            item_type: kind.into(),
            payload: value.clone(),
        },
    };
    Ok(input_item_with_boundary(
        value,
        kind,
        index,
        &[
            "type",
            "id",
            "status",
            "role",
            "content",
            "phase",
            "call_id",
            "name",
            "arguments",
            "output",
            "summary",
            "encrypted_content",
        ],
        PROTOCOL,
        boundary,
    ))
}

/// The conversational turn a Responses input item belongs to.
///
/// `Assistant` groups a model turn (its `reasoning` items plus the
/// `function_call` items it emitted); `Tool` groups the single user turn that
/// answers those calls; `Standalone` marks an item that is a turn of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputTurn {
    Assistant(usize),
    Tool(usize),
    Standalone(usize),
}

fn turn_role(turn: InputTurn) -> UnifiedRole {
    match turn {
        InputTurn::Assistant(_) => UnifiedRole::Assistant,
        InputTurn::Tool(_) => UnifiedRole::User,
        InputTurn::Standalone(_) => UnifiedRole::User,
    }
}

/// Assign each input item the turn it belongs to, following Responses ordering.
///
/// A `reasoning` or `function_call` item continues the assistant turn opened by
/// the previous model item. A `function_call_output` answers the tool calls of
/// the most recent assistant turn, so consecutive outputs share one user turn —
/// this is what keeps parallel tool calls paired with the tool results that
/// answer them. A `message` item, or any unmodeled item, is its own turn.
fn assign_input_turns(items: &[Value]) -> Vec<InputTurn> {
    let mut turns = Vec::with_capacity(items.len());
    let mut next_id = 0usize;
    let mut assistant: Option<usize> = None;
    let mut tool: Option<usize> = None;
    for item in items {
        let turn = match item["type"].as_str().unwrap_or("message") {
            "reasoning" => {
                let id = *assistant.get_or_insert_with(|| {
                    let id = next_id;
                    next_id += 1;
                    id
                });
                InputTurn::Assistant(id)
            }
            "function_call" => {
                // A call block opens a model turn; outputs answer the calls that
                // precede them, so the previous user turn is closed here.
                tool = None;
                let id = *assistant.get_or_insert_with(|| {
                    let id = next_id;
                    next_id += 1;
                    id
                });
                InputTurn::Assistant(id)
            }
            "function_call_output" => {
                // Outputs answering a model turn close it, so a later call block
                // opens a new model turn rather than extending the answered one.
                assistant = None;
                let id = *tool.get_or_insert_with(|| {
                    let id = next_id;
                    next_id += 1;
                    id
                });
                InputTurn::Tool(id)
            }
            _ => {
                assistant = None;
                tool = None;
                let id = next_id;
                next_id += 1;
                InputTurn::Standalone(id)
            }
        };
        turns.push(turn);
    }
    turns
}
pub fn request_from_value(value: &Value) -> Result<UnifiedRequest, String> {
    let mut request = UnifiedRequest {
        model: value_string(value, "model").unwrap_or_default(),
        source_protocol: Some(PROTOCOL),
        ..Default::default()
    };
    if let Some(instructions) = value.get("instructions").filter(|value| !value.is_null()) {
        request.instructions = Some(if let Some(items) = instructions.as_array() {
            items
                .iter()
                .enumerate()
                .map(|(index, item)| parse_item(item, index))
                .collect::<Result<Vec<_>, _>>()?
        } else if instructions.is_object() {
            vec![parse_item(instructions, 0)?]
        } else {
            vec![UnifiedInputItem::new(UnifiedInputItemKind::Message {
                role: UnifiedRole::Developer,
                content: parse_content(instructions)?,
                phase: None,
            })]
        });
    }
    let input = value.get("input").ok_or("input is required")?;
    request.input = if input.is_string() {
        vec![UnifiedInputItem::new(UnifiedInputItemKind::Message {
            role: UnifiedRole::User,
            content: parse_content(input)?,
            phase: None,
        })]
    } else {
        let items = input.as_array().ok_or("input must be text or items")?;
        let turns = assign_input_turns(items);
        items
            .iter()
            .zip(turns)
            .enumerate()
            .map(|(index, (item, turn))| {
                let boundary = UnifiedMessageBoundary {
                    message_id: match turn {
                        InputTurn::Assistant(id) => format!("assistant-{id}"),
                        InputTurn::Tool(id) => format!("tool-{id}"),
                        InputTurn::Standalone(id) => format!("standalone-{id}"),
                    },
                    role: turn_role(turn),
                    block_index: None,
                };
                parse_item_with_boundary(item, index, Some(boundary))
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    request.tools = value["tools"].as_array().map(|tools| {
        tools
            .iter()
            .map(|tool| UnifiedTool {
                cache_control: None,
                source_extensions: source_extensions(
                    tool,
                    &["type", "name", "description", "parameters", "strict"],
                    PROTOCOL,
                ),
                kind: if tool["type"] == "function" {
                    UnifiedToolKind::Function {
                        name: value_string(tool, "name").unwrap_or_default(),
                        description: value_string(tool, "description"),
                        parameters: tool.get("parameters").cloned().unwrap_or_else(|| json!({})),
                        strict: tool["strict"].as_bool(),
                        allowed_callers: None,
                    }
                } else {
                    UnifiedToolKind::Server {
                        tool_type: tool["type"].as_str().unwrap_or("").into(),
                        name: value_string(tool, "name"),
                        configuration: tool.clone(),
                    }
                },
            })
            .collect()
    });
    request.tool_choice = value
        .get("tool_choice")
        .map(|choice| match choice.as_str() {
            Some("auto") => UnifiedToolChoice::Auto,
            Some("none") => UnifiedToolChoice::None,
            Some("required") => UnifiedToolChoice::Required,
            _ => {
                if choice["type"] == "function" {
                    UnifiedToolChoice::Function(value_string(choice, "name").unwrap_or_default())
                } else {
                    UnifiedToolChoice::Other(choice.clone())
                }
            }
        });
    request.options.temperature = value["temperature"].as_f64();
    request.options.top_p = value["top_p"].as_f64();
    request.options.max_output_tokens = value["max_output_tokens"].as_i64();
    request.options.parallel_tool_calls = value["parallel_tool_calls"].as_bool();
    request.options.reasoning_effort =
        serde_json::from_value(value["reasoning"]["effort"].clone()).ok();
    request.options.reasoning_summary = value["reasoning"].get("summary").cloned();
    request.options.reasoning_extensions =
        source_extensions(&value["reasoning"], &["effort", "summary"], PROTOCOL);
    request.options.response_format = value["text"].get("format").cloned();
    request.options.verbosity = value_string(&value["text"], "verbosity");
    request.options.thinking = value.get("thinking").cloned();
    request.options.metadata = value.get("metadata").cloned();
    request.options.truncation = value_string(value, "truncation");
    request.options.service_tier = value_string(value, "service_tier");
    request.context.previous_response_id = value_string(value, "previous_response_id");
    request.context.conversation_id =
        value_string(value, "conversation").or_else(|| value_string(&value["conversation"], "id"));
    request.controls.stream = value["stream"].as_bool();
    request.controls.stream_options = value.get("stream_options").cloned();
    request.controls.store = value["store"].as_bool();
    request.controls.background = value["background"].as_bool();
    request.controls.include = value["include"].as_array().map(|values| {
        values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    request.source_extensions = source_extensions(
        value,
        &[
            "model",
            "input",
            "instructions",
            "tools",
            "tool_choice",
            "temperature",
            "top_p",
            "max_output_tokens",
            "parallel_tool_calls",
            "reasoning",
            "text",
            "thinking",
            "metadata",
            "truncation",
            "service_tier",
            "previous_response_id",
            "conversation",
            "stream",
            "stream_options",
            "store",
            "background",
            "include",
        ],
        PROTOCOL,
    );
    if let Some(extra) = source_extensions(&value["text"], &["format", "verbosity"], PROTOCOL) {
        request
            .source_extensions
            .get_or_insert_with(|| crate::provider::UnifiedSourceExtensions {
                protocol: PROTOCOL,
                fields: HashMap::new(),
            })
            .fields
            .insert("text".into(), json!(extra.fields));
    }
    Ok(request)
}
fn responses_function_call_item_id(source_id: &str) -> String {
    if source_id.starts_with("fc") {
        source_id.to_owned()
    } else {
        format!("fc_{source_id}")
    }
}

fn item_value(item: &UnifiedInputItem) -> Result<Value, String> {
    let mut value = match &item.kind {
        UnifiedInputItemKind::Message {
            role,
            content,
            phase,
        } => {
            let mut value = json!({"type":"message","role":role_name(*role),"content":content.iter().map(|part|content_value(part,*role==UnifiedRole::Assistant)).collect::<Result<Vec<_>,_>>()?});
            if let Some(phase) = phase {
                value["phase"] = json!(phase);
            }
            value
        }
        UnifiedInputItemKind::FunctionCall {
            call_id,
            name,
            arguments,
            ..
        } => json!({"type":"function_call","call_id":call_id,"name":name,"arguments":arguments}),
        UnifiedInputItemKind::FunctionCallOutput {
            call_id, output, ..
        } => {
            let output = match output {
                UnifiedToolOutput::Missing => Value::Null,
                UnifiedToolOutput::Text(text) => json!(text),
                UnifiedToolOutput::Json(value) => value.clone(),
                UnifiedToolOutput::Content(parts) => json!(
                    parts
                        .iter()
                        .map(|part| content_value(part, false))
                        .collect::<Result<Vec<_>, _>>()?
                ),
            };
            json!({"type":"function_call_output","call_id":call_id,"output":output})
        }
        UnifiedInputItemKind::Reasoning {
            summary,
            content,
            encrypted_content,
        } => {
            let mut value = json!({"type":"reasoning","summary":summary});
            if let Some(content) = content {
                value["content"] = json!(
                    content
                        .iter()
                        .map(|part| content_value(part, false))
                        .collect::<Result<Vec<_>, _>>()?
                );
            }
            if let Some(data) = encrypted_content {
                value["encrypted_content"] = json!(data);
            }
            value
        }
        UnifiedInputItemKind::ItemReference { id } => json!({"type":"item_reference","id":id}),
        UnifiedInputItemKind::Other { payload, .. } => payload.clone(),
    };
    if let Some(id) = item
        .identity
        .as_ref()
        .and_then(|identity| identity.source_id.as_ref())
    {
        let id = if matches!(&item.kind, UnifiedInputItemKind::FunctionCall { .. }) {
            responses_function_call_item_id(id)
        } else {
            id.to_owned()
        };
        value["id"] = json!(id);
    }
    if let Some(status) = &item.status {
        value["status"] = json!(status);
    }
    merge_extensions(&mut value, item.source_extensions.as_ref(), PROTOCOL);
    Ok(value)
}

/// Drop empty text parts and message items that carry no content at all.
fn prune_empty_message_items(items: &mut Vec<Value>) {
    for item in items.iter_mut() {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
            parts.retain(|part| part.get("text").and_then(Value::as_str) != Some(""));
        }
    }
    items.retain(|item| {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            return true;
        }
        match item.get("content") {
            Some(Value::Array(parts)) => !parts.is_empty(),
            Some(_) => true,
            None => false,
        }
    });
}

pub fn request_to_value(request: &UnifiedRequest) -> Result<Value, String> {
    if let Some(control) = unsupported_messages_system_control(request) {
        return Err(format!("{control} has no Responses representation"));
    }
    let mut value = json!({"model":request.model,"input":request.input.iter().map(item_value).collect::<Result<Vec<_>,_>>()?});
    if let Some(instructions) = &request.instructions {
        let mut texts = Vec::new();
        let plain = instructions.iter().all(|item| {
            if item.identity.is_some()
                || item.status.is_some()
                || item.message.is_some()
                || item.source_extensions.is_some()
            {
                return false;
            }
            let UnifiedInputItemKind::Message {
                role: UnifiedRole::System | UnifiedRole::Developer,
                content,
                phase: None,
            } = &item.kind
            else {
                return false;
            };
            content.iter().all(|part| {
                if let UnifiedContentPartKind::Text {
                    text,
                    annotations,
                    citations: None,
                    logprobs: None,
                } = &part.kind
                {
                    if !annotations.is_empty()
                        || part.cache_control.is_some()
                        || part.source_extensions.is_some()
                    {
                        return false;
                    }
                    texts.push(text.as_str());
                    true
                } else {
                    false
                }
            })
        });
        if plain {
            let mut text = String::new();
            for part in texts {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(part);
            }
            value["instructions"] = json!(text);
        } else {
            value["input"] = json!(
                instructions
                    .iter()
                    .chain(&request.input)
                    .map(item_value)
                    .collect::<Result<Vec<_>, _>>()?
            );
        }
    }
    if let Some(input) = value.get_mut("input").and_then(Value::as_array_mut) {
        prune_empty_message_items(input);
    }
    if let Some(tools) = &request.tools {
        value["tools"] = json!(
            tools
                .iter()
                .map(|tool| {
                    let mut value = match &tool.kind {
                        UnifiedToolKind::Function {
                            name,
                            description,
                            parameters,
                            strict,
                            ..
                        } => {
                            let mut value =
                                json!({"type":"function","name":name,"parameters":parameters});
                            if let Some(description) = description {
                                value["description"] = json!(description);
                            }
                            if let Some(strict) = strict {
                                value["strict"] = json!(strict);
                            }
                            value
                        }
                        UnifiedToolKind::Server { configuration, .. }
                        | UnifiedToolKind::Other {
                            payload: configuration,
                            ..
                        } => configuration.clone(),
                    };
                    merge_extensions(&mut value, tool.source_extensions.as_ref(), PROTOCOL);
                    value
                })
                .collect::<Vec<_>>()
        );
    }
    if let Some(choice) = &request.tool_choice {
        value["tool_choice"] = match choice {
            UnifiedToolChoice::Auto => json!("auto"),
            UnifiedToolChoice::None => json!("none"),
            UnifiedToolChoice::Required => json!("required"),
            UnifiedToolChoice::Function(name) => json!({"type":"function","name":name}),
            UnifiedToolChoice::Other(value) => value.clone(),
            UnifiedToolChoice::Allowed { mode, tools } => {
                json!({"type":"allowed_tools","mode":mode,"tools":tools})
            }
        };
    }
    for (key, option) in [
        ("temperature", json!(request.options.temperature)),
        ("top_p", json!(request.options.top_p)),
        (
            "max_output_tokens",
            json!(request.options.max_output_tokens),
        ),
        (
            "parallel_tool_calls",
            json!(request.options.parallel_tool_calls),
        ),
        ("metadata", json!(request.options.metadata)),
        ("truncation", json!(request.options.truncation)),
        ("service_tier", json!(request.options.service_tier)),
        ("thinking", json!(request.options.thinking)),
        (
            "previous_response_id",
            json!(request.context.previous_response_id),
        ),
        ("conversation", json!(request.context.conversation_id)),
        ("stream", json!(request.controls.stream)),
        ("store", json!(request.controls.store)),
        ("background", json!(request.controls.background)),
        ("include", json!(request.controls.include)),
    ] {
        if !option.is_null() {
            value[key] = option;
        }
    }
    if request.options.reasoning_effort.is_some()
        || request.options.reasoning_summary.is_some()
        || request.options.reasoning_extensions.is_some()
    {
        let mut reasoning = json!({});
        if let Some(effort) = &request.options.reasoning_effort {
            reasoning["effort"] = json!(effort);
        }
        if let Some(summary) = &request.options.reasoning_summary {
            reasoning["summary"] = summary.clone();
        }
        merge_extensions(
            &mut reasoning,
            request.options.reasoning_extensions.as_ref(),
            PROTOCOL,
        );
        value["reasoning"] = reasoning;
    }
    if request.options.response_format.is_some() || request.options.verbosity.is_some() {
        let mut text = json!({});
        if let Some(format) = &request.options.response_format {
            text["format"] = format.clone();
        }
        if let Some(verbosity) = &request.options.verbosity {
            text["verbosity"] = json!(verbosity);
        }
        value["text"] = text;
    }
    merge_extensions(&mut value, request.source_extensions.as_ref(), PROTOCOL);
    Ok(value)
}
pub fn output_item_from_value(value: &Value, id: String) -> Result<UnifiedOutputItem, String> {
    Ok(output_from_input(parse_item(value, 0)?, id))
}
pub fn output_item_value(item: &UnifiedOutputItem) -> Result<Value, String> {
    let mut value = item_value(&item.as_input())?;
    if let UnifiedOutputItemKind::Message { content, .. } = &item.kind {
        value["content"] = json!(
            content
                .iter()
                .map(|part| content_value(part, true))
                .collect::<Result<Vec<_>, _>>()?
        );
    }
    value["id"] = json!(
        item.identity
            .source_id
            .as_ref()
            .unwrap_or(&item.identity.internal_id)
    );
    Ok(value)
}
pub fn error_from_value(value: &Value) -> UnifiedResponseError {
    UnifiedResponseError {
        code: value_string(value, "code"),
        error_type: value_string(value, "type"),
        param: value_string(value, "param"),
        message: value_string(value, "message").unwrap_or_default(),
        source_extensions: source_extensions(
            value,
            &["code", "type", "param", "message"],
            PROTOCOL,
        ),
    }
}
pub fn response_from_value(value: &Value) -> Result<UnifiedResponse, String> {
    let mut response = response_envelope(
        value,
        PROTOCOL,
        "/responses",
        &[
            "id",
            "model",
            "created_at",
            "completed_at",
            "status",
            "output",
            "usage",
            "error",
            "incomplete_details",
            "metadata",
            "service_tier",
        ],
    )?;
    response.created_at = value["created_at"].as_i64();
    response.completed_at = value["completed_at"].as_i64();
    response.status = match value["status"].as_str().unwrap_or("completed") {
        "queued" => UnifiedResponseStatus::Queued,
        "in_progress" => UnifiedResponseStatus::InProgress,
        "completed" => UnifiedResponseStatus::Completed,
        "incomplete" => UnifiedResponseStatus::Incomplete {
            reason: value_string(&value["incomplete_details"], "reason"),
        },
        "failed" => UnifiedResponseStatus::Failed {
            error: error_from_value(&value["error"]),
        },
        "cancelled" => UnifiedResponseStatus::Cancelled { reason: None },
        other => UnifiedResponseStatus::Other {
            value: other.into(),
        },
    };
    let output = value["output"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, item)| {
            output_item_from_value(
                item,
                value_string(item, "id").unwrap_or_else(|| format!("{}-item-{index}", response.id)),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let tool = output
        .iter()
        .any(|item| matches!(item.kind, UnifiedOutputItemKind::FunctionCall { .. }));
    let reason = if tool {
        "tool_calls"
    } else {
        value["incomplete_details"]["reason"]
            .as_str()
            .unwrap_or("stop")
    };
    response.candidates.push(UnifiedCandidate {
        index: 0,
        output,
        ending: Some(UnifiedEnding::from_source(reason)),
        logprobs: None,
        source_extensions: None,
    });
    Ok(response)
}

// ---------------------------------------------------------------------------
// serialize
// ---------------------------------------------------------------------------

fn serialize_usage(usage: &EndpointUsage) -> Value {
    let openai = map_usage_to_openai(usage);
    json!({
        "input_tokens": openai.prompt_tokens,
        "input_tokens_details": {"cached_tokens": openai.prompt_tokens_details.map_or(0, |details| details.cached_tokens)},
        "output_tokens": openai.completion_tokens,
        "output_tokens_details": {"reasoning_tokens": openai.completion_tokens_details.map_or(0, |details| details.reasoning_tokens)},
        "total_tokens": openai.total_tokens,
    })
}

/// IR unified response -> Responses response object.
pub fn serialize_non_stream(response: &UnifiedResponse) -> Value {
    let mut output = Vec::new();
    for item in response
        .candidates
        .first()
        .into_iter()
        .flat_map(|candidate| &candidate.output)
    {
        if let Ok(value) = output_item_value(item) {
            output.push(value);
        }
    }
    let incomplete = matches!(response.status, UnifiedResponseStatus::Incomplete { .. })
        || response
            .candidates
            .first()
            .and_then(|candidate| candidate.ending.as_ref())
            .is_some_and(|ending| ending.to_chat() == "length");
    let (status, incomplete_details) = if incomplete {
        ("incomplete", Some(json!({"reason":"max_output_tokens"})))
    } else {
        ("completed", None)
    };
    let usage = response
        .usage
        .as_ref()
        .map_or_else(|| serialize_usage(&empty_usage()), serialize_usage);

    let created_at = response
        .created_at
        .unwrap_or_else(|| chrono::Utc::now().timestamp());

    json!({
        "id": response.id,
        "object": "response",
        "created_at": created_at,
        "status": status,
        "error": null,
        "incomplete_details": incomplete_details,
        "model": response.model,
        "output": output,
        "parallel_tool_calls": true,
        "previous_response_id": null,
        "reasoning": null,
        "store": false,
        "temperature": null,
        "text": null,
        "tool_choice": "auto",
        "tools": [],
        "top_p": null,
        "truncation": null,
        "usage": usage,
        "user": null,
        "metadata": {},
    }
    )
}

// ---------------------------------------------------------------------------
// Streaming SSE state machine
// ---------------------------------------------------------------------------

/// IR stream events -> Responses SSE frame state machine.
///
/// Event order: response.created -> output_item.added -> content_part.added ->
/// deltas -> content_part.done -> output_item.done -> response.completed.
#[derive(Default)]
pub struct ResponsesSseState {
    request_id: String,
    model: String,
    created_at: i64,
    sequence: i64,
    /// item_id → (kind, name, output_index)
    items: std::collections::HashMap<String, (String, String, i64)>,
    /// message item state keyed by item_id.
    message_states: std::collections::HashMap<String, MessageStreamState>,
    /// reasoning summary state keyed by item_id.
    reasoning_states: std::collections::HashMap<String, ReasoningStreamState>,
    /// Upstream reasoning items keyed by item_id, so emitted items keep the
    /// provider's `encrypted_content` and native content instead of only the
    /// summary text. Stateless replay with `store: false` depends on it.
    reasoning_items: HashMap<String, UnifiedOutputItem>,
    /// Reasoning items already emitted in this response.
    closed_reasoning: std::collections::HashSet<String>,
    /// Function call state keyed by the IR item's internal ID.
    function_call_states: HashMap<String, FunctionCallStreamState>,
    next_output_index: i64,
    /// Whether response.created / response.in_progress were already emitted.
    created_emitted: bool,
    progress_emitted: bool,
    /// Internal IDs of calls whose lifecycle has already closed.
    closed_calls: std::collections::HashSet<String>,
    usage: Option<Value>,
    finished: bool,
    tool_items: std::collections::HashMap<String, crate::provider::UnifiedOutputItem>,
    finish_reason: Option<String>,
    incomplete_reason: Option<String>,
}

#[derive(Default)]
struct MessageStreamState {
    output_index: i64,
    text: String,
    content_part_started: bool,
}

#[derive(Default)]
struct ReasoningStreamState {
    item_id: String,
    output_index: i64,
    text: String,
    item_added: bool,
    part_started: bool,
}

struct FunctionCallStreamState {
    item_id: String,
    call_id: String,
    output_index: i64,
    name: String,
    arguments: String,
}

impl FunctionCallStreamState {
    fn output_item(&self, arguments: &str, status: &str) -> ResponsesOutputItem {
        ResponsesOutputItem::FunctionCall(ResponsesFunctionCallItem {
            r#type: Some("function_call".into()),
            id: Some(self.item_id.clone()),
            call_id: self.call_id.clone(),
            name: self.name.clone(),
            arguments: arguments.into(),
            extra: HashMap::from([("status".into(), json!(status))]),
        })
    }
}

impl ResponsesSseState {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_sequence(&mut self) -> i64 {
        let sequence = self.sequence;
        self.sequence += 1;
        sequence
    }

    /// Client-visible id for a reasoning item.
    ///
    /// A Responses upstream already issues `rs_`-prefixed item ids, and the
    /// client replays them verbatim: prefixing them again produces an id the
    /// upstream cannot verify when the replayed item carries no encrypted
    /// content. Other dialects have no reasoning id of their own and still need
    /// a distinct id so the reasoning item cannot collide with the message item
    /// that shares its id.
    fn emitted_reasoning_id(source_id: &str, output_index: i64) -> String {
        if source_id.is_empty() {
            format!("rs_reasoning_{output_index}")
        } else if source_id.starts_with("rs_") {
            source_id.to_owned()
        } else {
            format!("rs_{source_id}")
        }
    }

    /// Record a native reasoning item and open its lifecycle.
    ///
    /// The item is kept so the frames emitted when the item closes carry the
    /// provider's `encrypted_content` (stateless replay needs it) and start the
    /// lifecycle even when the provider reports no summary text at all.
    fn track_reasoning_item(&mut self, item: &UnifiedOutputItem, start: bool) {
        let UnifiedOutputItemKind::Reasoning {
            summary,
            content,
            encrypted_content,
        } = &item.kind
        else {
            return;
        };
        let has_payload = encrypted_content
            .as_deref()
            .is_some_and(|value| !value.is_empty())
            || !summary.is_empty()
            || content.as_ref().is_some_and(|parts| !parts.is_empty());
        if !has_payload {
            return;
        }
        let id = &item.identity.internal_id;
        if self.closed_reasoning.contains(id) {
            return;
        }
        if !self.reasoning_states.contains_key(id) {
            if !start {
                return;
            }
            let output_index = self.next_output_index;
            self.next_output_index += 1;
            self.reasoning_states.insert(
                id.clone(),
                ReasoningStreamState {
                    item_id: Self::emitted_reasoning_id(id, output_index),
                    output_index,
                    ..Default::default()
                },
            );
        }
        self.reasoning_items.insert(id.clone(), item.clone());
    }

    /// Native reasoning item emitted to the client.
    ///
    /// The recorded provider item wins so `encrypted_content` and native
    /// content survive; the summary text accumulated from deltas fills in when
    /// the provider reported the summary only through stream events.
    fn reasoning_item_value(
        stored: Option<&UnifiedOutputItem>,
        item_id: &str,
        summary_text: &str,
    ) -> Value {
        let mut value = stored
            .and_then(|item| item_value(&item.as_input()).ok())
            .unwrap_or_else(|| json!({"type": "reasoning"}));
        if let Some(object) = value.as_object_mut() {
            object.insert("id".to_string(), json!(item_id));
            object.insert("type".to_string(), json!("reasoning"));
            let has_summary = object
                .get("summary")
                .and_then(Value::as_array)
                .is_some_and(|parts| !parts.is_empty());
            if !has_summary {
                object.insert(
                    "summary".to_string(),
                    json!([{"type": "summary_text", "text": summary_text}]),
                );
            }
        }
        value
    }

    fn frame(event: &ResponsesStreamEvent) -> String {
        let event_name = event_type_name(event);
        let data = serde_json::to_string(event).unwrap_or_else(|_| "{}".to_string());
        format!("event: {event_name}\ndata: {data}\n\n")
    }

    fn response_skeleton(&self) -> Value {
        json!({
            "id": self.request_id,
            "object": "response",
            "created_at": self.created_at,
            "status": "in_progress",
            "error": null,
            "incomplete_details": null,
            "instructions": null,
            "max_output_tokens": null,
            "model": self.model,
            "output": [],
            "parallel_tool_calls": true,
            "previous_response_id": null,
            "reasoning": null,
            "store": false,
            "temperature": null,
            "text": null,
            "tool_choice": "auto",
            "tools": [],
            "top_p": null,
            "truncation": null,
            "usage": null,
            "user": null,
            "metadata": {},
        })
    }

    /// Process one IR event, producing 0..n SSE frames.
    pub fn on_event(&mut self, event: &UnifiedEvent) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut frames = Vec::new();

        let id = event
            .target
            .as_ref()
            .and_then(|target| target.item_id.as_ref())
            .or(event.response_id.as_ref())
            .cloned()
            .unwrap_or_default();
        match &event.kind {
            UnifiedEventKind::ResponseCreated { response } => {
                if !self.created_emitted {
                    self.set_response_identity(response);
                    self.ensure_started(&mut frames);
                }
            }
            UnifiedEventKind::ResponseInProgress { response } => {
                if !self.created_emitted
                    && let Some(response) = response
                {
                    self.set_response_identity(response);
                }
                self.ensure_started(&mut frames);
                if !self.progress_emitted {
                    self.emit_in_progress(&mut frames);
                }
            }
            UnifiedEventKind::OutputItemAdded { item }
                if matches!(item.kind, UnifiedOutputItemKind::Message { .. }) =>
            {
                let id = &item.identity.internal_id;
                if self.request_id.is_empty() {
                    self.request_id = id.clone();
                }
                self.ensure_started(&mut frames);
                self.close_open_items(&mut frames);
                let output_index = self.next_output_index;
                self.next_output_index += 1;
                self.items.insert(
                    id.clone(),
                    ("message".to_string(), String::new(), output_index),
                );
                self.message_states.insert(
                    id.clone(),
                    MessageStreamState {
                        output_index,
                        ..Default::default()
                    },
                );
                frames.push(Self::frame(&ResponsesStreamEvent::OutputItemAdded {
                    output_index,
                    item: serde_json::from_value(json!({
                        "id": id, "type": "message", "status": "in_progress",
                        "role": "assistant", "content": []
                    }))
                    .expect("message item"),
                    sequence_number: self.next_sequence(),
                    extra: Default::default(),
                }));
            }
            UnifiedEventKind::ContentPartDelta {
                delta: UnifiedContentDelta::Text(delta),
            }
            | UnifiedEventKind::ContentPartDelta {
                delta: UnifiedContentDelta::TextWithLogprobs { text: delta, .. },
            } => {
                let id = &id;
                self.ensure_started(&mut frames);
                let output_index = self.items.get(id).map(|(_, _, index)| *index).unwrap_or(0);
                let mut emit_content_part_added = false;
                let output_index = {
                    let message_state =
                        self.message_states.entry(id.clone()).or_insert_with(|| {
                            MessageStreamState {
                                output_index,
                                ..Default::default()
                            }
                        });
                    if !message_state.content_part_started {
                        message_state.content_part_started = true;
                        emit_content_part_added = true;
                    }
                    message_state.text.push_str(delta);
                    message_state.output_index
                };
                if emit_content_part_added {
                    frames.push(Self::frame(&ResponsesStreamEvent::ContentPartAdded {
                        item_id: id.clone(),
                        output_index,
                        content_index: 0,
                        part: serde_json::from_value(json!({
                            "type": "output_text", "text": "", "annotations": []
                        }))
                        .expect("output text part"),
                        sequence_number: self.next_sequence(),
                        extra: Default::default(),
                    }));
                }
                frames.push(Self::frame(&ResponsesStreamEvent::OutputTextDelta {
                    item_id: id.clone(),
                    output_index,
                    content_index: 0,
                    delta: delta.clone(),
                    sequence_number: self.next_sequence(),
                    logprobs: match &event.kind {
                        UnifiedEventKind::ContentPartDelta {
                            delta: UnifiedContentDelta::TextWithLogprobs { logprobs, .. },
                        } => Some(logprobs.clone()),
                        _ => None,
                    },
                    extra: Default::default(),
                }));
            }
            UnifiedEventKind::ContentPartDelta {
                delta: UnifiedContentDelta::Thinking(delta),
            }
            | UnifiedEventKind::ReasoningSummaryTextDelta { delta } => {
                let id = &id;
                // The Responses client requires sequential item lifecycles, so a
                // reasoning item is buffered while the message item stays open
                // and emitted once that message item is closed.
                let message_open = self.message_states.contains_key(id);
                let mut emit_reasoning_item_added = false;
                let mut emit_reasoning_part_added = false;
                let (reasoning_item_id, output_index) = {
                    let reasoning_state =
                        self.reasoning_states.entry(id.clone()).or_insert_with(|| {
                            let reasoning_output_index = self.next_output_index;
                            self.next_output_index += 1;
                            ReasoningStreamState {
                                item_id: Self::emitted_reasoning_id(id, reasoning_output_index),
                                output_index: reasoning_output_index,
                                ..Default::default()
                            }
                        });
                    reasoning_state.text.push_str(delta);
                    if !message_open {
                        if !reasoning_state.item_added {
                            reasoning_state.item_added = true;
                            emit_reasoning_item_added = true;
                        }
                        if !reasoning_state.part_started {
                            reasoning_state.part_started = true;
                            emit_reasoning_part_added = true;
                        }
                    }
                    (
                        reasoning_state.item_id.clone(),
                        reasoning_state.output_index,
                    )
                };
                if emit_reasoning_item_added {
                    self.ensure_started(&mut frames);
                    let mut item = Self::reasoning_item_value(
                        self.reasoning_items.get(id),
                        &reasoning_item_id,
                        "",
                    );
                    item["summary"] = json!([]);
                    frames.push(Self::frame(&ResponsesStreamEvent::OutputItemAdded {
                        output_index,
                        item: serde_json::from_value(item).expect("reasoning item"),
                        sequence_number: self.next_sequence(),
                        extra: Default::default(),
                    }));
                };
                if emit_reasoning_part_added {
                    frames.push(Self::frame(
                        &ResponsesStreamEvent::ReasoningSummaryPartAdded {
                            item_id: reasoning_item_id.clone(),
                            output_index,
                            summary_index: 0,
                            part: serde_json::from_value(
                                json!({"type": "summary_text", "text": ""}),
                            )
                            .expect("reasoning summary part"),
                            sequence_number: self.next_sequence(),
                            extra: Default::default(),
                        },
                    ));
                }
                if !message_open {
                    frames.push(Self::frame(
                        &ResponsesStreamEvent::ReasoningSummaryTextDelta {
                            item_id: reasoning_item_id,
                            output_index,
                            summary_index: 0,
                            delta: delta.clone(),
                            sequence_number: self.next_sequence(),
                            extra: Default::default(),
                        },
                    ));
                }
            }
            UnifiedEventKind::OutputItemAdded { item }
                if matches!(item.kind, UnifiedOutputItemKind::Reasoning { .. }) =>
            {
                self.track_reasoning_item(item, true);
            }
            UnifiedEventKind::OutputItemDone { item }
                if matches!(item.kind, UnifiedOutputItemKind::Reasoning { .. }) =>
            {
                self.track_reasoning_item(item, false);
            }
            UnifiedEventKind::OutputItemAdded { item }
                if matches!(item.kind, UnifiedOutputItemKind::FunctionCall { .. }) =>
            {
                let id = &item.identity.internal_id;
                if !self.closed_calls.contains(id) && !self.function_call_states.contains_key(id) {
                    self.tool_items.insert(id.clone(), item.clone());
                }
            }
            UnifiedEventKind::ItemDelta {
                delta: UnifiedItemDelta::FunctionArguments(arguments_delta),
            } => {
                if self.closed_calls.contains(&id) {
                    return frames;
                }
                let (item_id, output_index) =
                    if let Some(state) = self.function_call_states.get_mut(&id) {
                        state.arguments.push_str(arguments_delta);
                        (state.item_id.clone(), state.output_index)
                    } else {
                        let item = self.tool_items.remove(&id);
                        let state = self.start_function_call(
                            &id,
                            item.as_ref(),
                            arguments_delta.clone(),
                            &mut frames,
                        );
                        let identity = (state.item_id.clone(), state.output_index);
                        self.function_call_states.insert(id, state);
                        identity
                    };
                frames.push(Self::frame(
                    &ResponsesStreamEvent::FunctionCallArgumentsDelta {
                        item_id,
                        output_index,
                        content_index: None,
                        delta: arguments_delta.clone(),
                        sequence_number: self.next_sequence(),
                        extra: Default::default(),
                    },
                ));
            }
            UnifiedEventKind::OutputItemDone { item }
                if matches!(item.kind, UnifiedOutputItemKind::FunctionCall { .. }) =>
            {
                self.complete_function_call(item, &mut frames);
            }
            UnifiedEventKind::Usage { usage, .. } => {
                self.usage = Some(serialize_usage(usage));
            }
            UnifiedEventKind::OutputItemDone { item }
                if matches!(item.kind, UnifiedOutputItemKind::Message { .. }) =>
            {
                let id = &item.identity.internal_id;
                self.close_message_item(id, &mut frames);
                self.close_reasoning_item(id, &mut frames);
            }
            UnifiedEventKind::CandidateDone { ending } => {
                self.finish_reason = Some(ending.to_chat().to_string());
            }
            UnifiedEventKind::Incomplete { reason, .. } => {
                self.incomplete_reason = reason.clone();
                self.ensure_started(&mut frames);
                frames.extend(self.close_pending_messages());
                frames.extend(self.finish_frames(Some("length")));
            }
            UnifiedEventKind::Completed { response } => {
                let reason = response
                    .as_ref()
                    .and_then(|response| response.candidates.first())
                    .and_then(|candidate| candidate.ending.as_ref())
                    .map(|ending| ending.to_chat().to_string())
                    .or_else(|| self.finish_reason.clone());
                self.ensure_started(&mut frames);
                frames.extend(self.close_pending_messages());
                frames.extend(self.finish_frames(reason.as_deref()));
            }
            UnifiedEventKind::Failed { error, response } => {
                if !self.created_emitted {
                    if let Some(response) = response {
                        self.set_response_identity(response);
                    } else if let Some(id) = &event.response_id {
                        self.request_id.clone_from(id);
                    }
                }
                return self.fail(error);
            }
            _ => {}
        }
        frames
    }

    /// End this stream with `response.failed`, preserving its response identity
    /// and continuing its sequence numbers. If necessary, emit the start frames
    /// first. After any terminal event, return no frames.
    pub fn fail(&mut self, error: &UnifiedResponseError) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut frames = Vec::new();
        self.ensure_started(&mut frames);
        let mut response = self.response_skeleton();
        response["status"] = json!("failed");
        response["error"] = json!({"code": error.code, "message": error.message});
        frames.push(Self::frame(&ResponsesStreamEvent::ResponseFailed {
            response: serde_json::from_value(response).expect("failed response"),
            sequence_number: self.next_sequence(),
            extra: Default::default(),
        }));
        self.finished = true;
        frames
    }

    fn set_response_identity(&mut self, response: &UnifiedResponse) {
        self.request_id.clone_from(&response.id);
        self.model.clone_from(&response.model);
        self.created_at = response
            .created_at
            .unwrap_or_else(|| chrono::Utc::now().timestamp());
    }

    /// Emit response.created / response.in_progress exactly once, even when the
    /// provider stream starts with an item event.
    fn ensure_started(&mut self, frames: &mut Vec<String>) {
        if self.created_emitted {
            return;
        }
        self.created_emitted = true;
        if self.request_id.is_empty() {
            self.request_id = "response".to_string();
        }
        frames.push(Self::frame(&ResponsesStreamEvent::ResponseCreated {
            response: serde_json::from_value(self.response_skeleton()).expect("skeleton"),
            sequence_number: self.next_sequence(),
            extra: Default::default(),
        }));
        self.emit_in_progress(frames);
    }

    fn emit_in_progress(&mut self, frames: &mut Vec<String>) {
        self.progress_emitted = true;
        frames.push(Self::frame(&ResponsesStreamEvent::ResponseInProgress {
            response: serde_json::from_value(self.response_skeleton()).expect("skeleton"),
            sequence_number: self.next_sequence(),
            extra: Default::default(),
        }));
    }

    /// Close every open item in output-index order.
    fn close_open_items(&mut self, frames: &mut Vec<String>) {
        let mut open: Vec<(i64, String, u8)> = Vec::new();
        for (id, state) in &self.message_states {
            open.push((state.output_index, id.clone(), 0));
        }
        for (id, state) in &self.reasoning_states {
            open.push((state.output_index, id.clone(), 1));
        }
        for (id, state) in &self.function_call_states {
            open.push((state.output_index, id.clone(), 2));
        }
        open.sort_by_key(|(index, _, _)| *index);
        for (_, id, kind) in open {
            match kind {
                0 => {
                    self.close_message_item(&id, frames);
                    self.close_reasoning_item(&id, frames);
                }
                1 => self.close_reasoning_item(&id, frames),
                _ => self.close_function_call_item(&id, frames),
            }
        }
    }

    /// Close open message and reasoning items, leaving streaming calls untouched.
    fn close_open_content_items(&mut self, frames: &mut Vec<String>) {
        let mut open: Vec<(i64, String, u8)> = Vec::new();
        for (id, state) in &self.message_states {
            open.push((state.output_index, id.clone(), 0));
        }
        for (id, state) in &self.reasoning_states {
            open.push((state.output_index, id.clone(), 1));
        }
        open.sort_by_key(|(index, _, _)| *index);
        for (_, id, kind) in open {
            match kind {
                0 => {
                    self.close_message_item(&id, frames);
                    self.close_reasoning_item(&id, frames);
                }
                _ => self.close_reasoning_item(&id, frames),
            }
        }
    }

    fn close_message_item(&mut self, id: &str, frames: &mut Vec<String>) {
        let Some(state) = self.message_states.remove(id) else {
            return;
        };
        let output_index = state.output_index;
        let content = if state.content_part_started {
            json!([{"type": "output_text", "text": state.text, "annotations": []}])
        } else {
            json!([])
        };
        if state.content_part_started {
            frames.push(Self::frame(&ResponsesStreamEvent::OutputTextDone {
                item_id: id.to_string(),
                output_index,
                content_index: 0,
                text: state.text.clone(),
                sequence_number: self.next_sequence(),
                logprobs: None,
                extra: Default::default(),
            }));
            frames.push(Self::frame(&ResponsesStreamEvent::ContentPartDone {
                item_id: id.to_string(),
                output_index,
                content_index: 0,
                part: serde_json::from_value(
                    json!({"type": "output_text", "text": state.text, "annotations": []}),
                )
                .expect("output text part"),
                sequence_number: self.next_sequence(),
                extra: Default::default(),
            }));
        }
        frames.push(Self::frame(&ResponsesStreamEvent::OutputItemDone {
            output_index,
            item: serde_json::from_value(json!({
                "id": id, "type": "message", "status": "completed",
                "role": "assistant", "content": content
            }))
            .expect("message item"),
            sequence_number: self.next_sequence(),
            extra: Default::default(),
        }));
    }

    fn close_reasoning_item(&mut self, id: &str, frames: &mut Vec<String>) {
        let Some(state) = self.reasoning_states.remove(id) else {
            return;
        };
        self.closed_reasoning.insert(id.to_string());
        let stored = self.reasoning_items.remove(id);
        let output_index = state.output_index;
        let item_id = state.item_id;
        let text = state.text;
        if !state.item_added {
            let mut added = Self::reasoning_item_value(stored.as_ref(), &item_id, "");
            added["summary"] = json!([]);
            frames.push(Self::frame(&ResponsesStreamEvent::OutputItemAdded {
                output_index,
                item: serde_json::from_value(added).expect("reasoning item"),
                sequence_number: self.next_sequence(),
                extra: Default::default(),
            }));
            frames.push(Self::frame(
                &ResponsesStreamEvent::ReasoningSummaryPartAdded {
                    item_id: item_id.clone(),
                    output_index,
                    summary_index: 0,
                    part: serde_json::from_value(json!({"type": "summary_text", "text": ""}))
                        .expect("reasoning summary part"),
                    sequence_number: self.next_sequence(),
                    extra: Default::default(),
                },
            ));
            if !text.is_empty() {
                frames.push(Self::frame(
                    &ResponsesStreamEvent::ReasoningSummaryTextDelta {
                        item_id: item_id.clone(),
                        output_index,
                        summary_index: 0,
                        delta: text.clone(),
                        sequence_number: self.next_sequence(),
                        extra: Default::default(),
                    },
                ));
            }
        }
        frames.push(Self::frame(
            &ResponsesStreamEvent::ReasoningSummaryTextDone {
                item_id: item_id.clone(),
                output_index,
                summary_index: 0,
                text: text.clone(),
                sequence_number: self.next_sequence(),
                extra: Default::default(),
            },
        ));
        frames.push(Self::frame(
            &ResponsesStreamEvent::ReasoningSummaryPartDone {
                item_id: item_id.clone(),
                output_index,
                summary_index: 0,
                part: serde_json::from_value(json!({"type": "summary_text", "text": text}))
                    .expect("reasoning summary part"),
                sequence_number: self.next_sequence(),
                extra: Default::default(),
            },
        ));
        frames.push(Self::frame(&ResponsesStreamEvent::OutputItemDone {
            output_index,
            item: serde_json::from_value(Self::reasoning_item_value(
                stored.as_ref(),
                &item_id,
                &text,
            ))
            .expect("reasoning item"),
            sequence_number: self.next_sequence(),
            extra: Default::default(),
        }));
    }

    fn start_function_call(
        &mut self,
        id: &str,
        item: Option<&UnifiedOutputItem>,
        arguments: String,
        frames: &mut Vec<String>,
    ) -> FunctionCallStreamState {
        self.ensure_started(frames);
        self.close_open_content_items(frames);
        let (call_id, name) = match item.map(|item| &item.kind) {
            Some(UnifiedOutputItemKind::FunctionCall { call_id, name, .. }) => {
                (call_id.as_str(), name.as_str())
            }
            _ => (id, ""),
        };
        // Native Responses item IDs are replayable. Other dialects use the
        // historical synthetic ID, distinct from the tool result's call_id.
        let item_id = item
            .and_then(|item| item.identity.source_id.as_deref())
            .filter(|source_id| source_id.starts_with("fc") && *source_id != call_id)
            .map_or_else(|| format!("fc_{call_id}"), str::to_owned);
        let state = FunctionCallStreamState {
            item_id,
            call_id: call_id.to_owned(),
            output_index: self.next_output_index,
            name: name.to_owned(),
            arguments,
        };
        self.next_output_index += 1;
        frames.push(Self::frame(&ResponsesStreamEvent::OutputItemAdded {
            output_index: state.output_index,
            item: state.output_item("", "in_progress"),
            sequence_number: self.next_sequence(),
            extra: Default::default(),
        }));
        state
    }

    fn close_function_call_item(&mut self, id: &str, frames: &mut Vec<String>) {
        if let Some(state) = self.function_call_states.remove(id) {
            self.closed_calls.insert(id.to_owned());
            self.emit_function_call_done(state, frames);
        }
    }

    fn complete_function_call(&mut self, item: &UnifiedOutputItem, frames: &mut Vec<String>) {
        let UnifiedOutputItemKind::FunctionCall {
            name, arguments, ..
        } = &item.kind
        else {
            return;
        };
        let id = &item.identity.internal_id;
        if !self.closed_calls.insert(id.clone()) {
            return;
        }
        let mut state = if let Some(state) = self.function_call_states.remove(id) {
            state
        } else {
            let added = self.tool_items.remove(id);
            let item = if item.identity.source_id.is_none() {
                added.as_ref().unwrap_or(item)
            } else {
                item
            };
            self.start_function_call(id, Some(item), String::new(), frames)
        };
        if !name.is_empty() {
            state.name.clone_from(name);
        }
        if !arguments.is_empty() {
            state.arguments.clone_from(arguments);
        }
        self.emit_function_call_done(state, frames);
    }

    fn emit_function_call_done(
        &mut self,
        state: FunctionCallStreamState,
        frames: &mut Vec<String>,
    ) {
        let item = state.output_item(&state.arguments, "completed");
        frames.push(Self::frame(
            &ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: state.item_id,
                output_index: state.output_index,
                content_index: None,
                arguments: state.arguments,
                sequence_number: self.next_sequence(),
                extra: Default::default(),
            },
        ));
        frames.push(Self::frame(&ResponsesStreamEvent::OutputItemDone {
            output_index: state.output_index,
            item,
            sequence_number: self.next_sequence(),
            extra: Default::default(),
        }));
    }

    /// Close every open item; used by completion and stream teardown.
    fn close_pending_messages(&mut self) -> Vec<String> {
        let mut frames = Vec::new();
        self.close_open_items(&mut frames);
        frames
    }

    fn finish_frames(&mut self, finish_reason: Option<&str>) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut response = self.response_skeleton();
        response["status"] = json!("completed");
        if let Some(usage) = &self.usage {
            response["usage"] = usage.clone();
        }
        let incomplete = finish_reason.is_some_and(|reason| reason == "length");
        if incomplete {
            response["status"] = json!("incomplete");
            response["incomplete_details"] =
                json!({"reason": self.incomplete_reason.as_deref().unwrap_or("max_output_tokens")});
            vec![Self::frame(&ResponsesStreamEvent::ResponseIncomplete {
                response: serde_json::from_value(response).expect("incomplete response"),
                sequence_number: self.next_sequence(),
                extra: Default::default(),
            })]
        } else {
            vec![Self::frame(&ResponsesStreamEvent::ResponseCompleted {
                response: serde_json::from_value(response).expect("completed response"),
                sequence_number: self.next_sequence(),
                extra: Default::default(),
            })]
        }
    }

    /// Stream teardown fallback.
    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut frames = Vec::new();
        self.ensure_started(&mut frames);
        frames.extend(self.close_pending_messages());
        frames.extend(self.finish_frames(Some("stop")));
        frames
    }
}

fn event_type_name(event: &ResponsesStreamEvent) -> &'static str {
    match event {
        ResponsesStreamEvent::ResponseQueued { .. } => "response.queued",
        ResponsesStreamEvent::ResponseCreated { .. } => "response.created",
        ResponsesStreamEvent::ResponseInProgress { .. } => "response.in_progress",
        ResponsesStreamEvent::ResponseCompleted { .. } => "response.completed",
        ResponsesStreamEvent::ResponseFailed { .. } => "response.failed",
        ResponsesStreamEvent::ResponseIncomplete { .. } => "response.incomplete",
        ResponsesStreamEvent::OutputItemAdded { .. } => "response.output_item.added",
        ResponsesStreamEvent::OutputItemDone { .. } => "response.output_item.done",
        ResponsesStreamEvent::ContentPartAdded { .. } => "response.content_part.added",
        ResponsesStreamEvent::ContentPartDone { .. } => "response.content_part.done",
        ResponsesStreamEvent::OutputTextDelta { .. } => "response.output_text.delta",
        ResponsesStreamEvent::OutputTextDone { .. } => "response.output_text.done",
        ResponsesStreamEvent::OutputTextAnnotationAdded { .. } => {
            "response.output_text.annotation.added"
        }
        ResponsesStreamEvent::RefusalDelta { .. } => "response.refusal.delta",
        ResponsesStreamEvent::RefusalDone { .. } => "response.refusal.done",
        ResponsesStreamEvent::FunctionCallArgumentsDelta { .. } => {
            "response.function_call_arguments.delta"
        }
        ResponsesStreamEvent::FunctionCallArgumentsDone { .. } => {
            "response.function_call_arguments.done"
        }
        ResponsesStreamEvent::ReasoningSummaryPartAdded { .. } => {
            "response.reasoning_summary_part.added"
        }
        ResponsesStreamEvent::ReasoningSummaryPartDone { .. } => {
            "response.reasoning_summary_part.done"
        }
        ResponsesStreamEvent::ReasoningSummaryTextDelta { .. } => {
            "response.reasoning_summary_text.delta"
        }
        ResponsesStreamEvent::ReasoningSummaryTextDone { .. } => {
            "response.reasoning_summary_text.done"
        }
        ResponsesStreamEvent::ReasoningTextDelta { .. } => "response.reasoning_text.delta",
        ResponsesStreamEvent::ReasoningTextDone { .. } => "response.reasoning_text.done",
        ResponsesStreamEvent::ResponseError { .. } => "response.error",
        ResponsesStreamEvent::Error { .. } => "error",
        ResponsesStreamEvent::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boundaries(items: &[Value]) -> Vec<Option<String>> {
        let request = request_from_value(&json!({"model": "m", "input": items})).expect("request");
        request
            .input
            .iter()
            .map(|item| {
                item.message
                    .as_ref()
                    .map(|boundary| boundary.message_id.clone())
            })
            .collect()
    }

    /// Parallel tool calls and the outputs answering them are one assistant turn
    /// plus one user turn, so a Converse encoder can keep them paired.
    #[test]
    fn parallel_tool_outputs_share_a_single_user_turn() {
        let boundaries = boundaries(&[
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]}),
            json!({"type":"function_call","call_id":"c1","name":"a","arguments":"{}"}),
            json!({"type":"function_call","call_id":"c2","name":"b","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"c1","output":"r1"}),
            json!({"type":"function_call_output","call_id":"c2","output":"r2"}),
        ]);
        assert_eq!(
            boundaries,
            vec![
                Some("standalone-0".to_string()),
                Some("assistant-1".to_string()),
                Some("assistant-1".to_string()),
                Some("tool-2".to_string()),
                Some("tool-2".to_string()),
            ]
        );
    }

    /// A second call block answers the previous outputs, so it opens a new
    /// assistant turn and the results that follow open a new user turn.
    #[test]
    fn consecutive_tool_rounds_stay_in_separate_turns() {
        let boundaries = boundaries(&[
            json!({"type":"function_call","call_id":"c1","name":"a","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"c1","output":"r1"}),
            json!({"type":"function_call","call_id":"c2","name":"a","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"c2","output":"r2"}),
        ]);
        assert_eq!(
            boundaries,
            vec![
                Some("assistant-0".to_string()),
                Some("tool-1".to_string()),
                Some("assistant-2".to_string()),
                Some("tool-3".to_string()),
            ]
        );
    }

    /// Reasoning items belong to the assistant turn their calls belong to.
    #[test]
    fn reasoning_joins_the_assistant_turn_of_its_calls() {
        let boundaries = boundaries(&[
            json!({"type":"reasoning","id":"rs","summary":[{"type":"summary_text","text":"plan"}]}),
            json!({"type":"function_call","call_id":"c1","name":"a","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"c1","output":"r1"}),
        ]);
        assert_eq!(
            boundaries,
            vec![
                Some("assistant-0".to_string()),
                Some("assistant-0".to_string()),
                Some("tool-1".to_string()),
            ]
        );
    }

    /// A user message between the calls and their results is its own turn, so it
    /// cannot absorb tool results that belong to the earlier assistant turn.
    #[test]
    fn user_message_between_calls_and_results_is_its_own_turn() {
        let boundaries = boundaries(&[
            json!({"type":"function_call","call_id":"c1","name":"a","arguments":"{}"}),
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"stop"}]}),
            json!({"type":"function_call_output","call_id":"c1","output":"r1"}),
        ]);
        assert_eq!(
            boundaries,
            vec![
                Some("assistant-0".to_string()),
                Some("standalone-1".to_string()),
                Some("tool-2".to_string()),
            ]
        );
    }

    /// Turn boundaries carry the role of the turn they describe.
    #[test]
    fn turn_boundaries_carry_their_role() {
        let request = request_from_value(&json!({"model":"m","input":[
            {"type":"function_call","call_id":"c1","name":"a","arguments":"{}"},
            {"type":"function_call_output","call_id":"c1","output":"r1"}
        ]}))
        .expect("request");
        assert_eq!(
            request.input[0].message.as_ref().map(|b| b.role),
            Some(UnifiedRole::Assistant)
        );
        assert_eq!(
            request.input[1].message.as_ref().map(|b| b.role),
            Some(UnifiedRole::User)
        );
    }

    #[test]
    fn string_instructions_remain_native_text() {
        let request =
            request_from_value(&json!({"model":"m","instructions":"be terse","input":"hello"}))
                .expect("request");
        assert_eq!(
            request_to_value(&request).expect("native")["instructions"],
            "be terse"
        );
    }

    #[test]
    fn structured_instructions_preserve_identity_in_input() {
        let request = request_from_value(&json!({"model":"m","instructions":[{"type":"message","id":"instruction","role":"developer","content":[{"type":"input_text","text":"policy"}]}],"input":"hello"})).expect("request");
        let native = request_to_value(&request).expect("native");
        assert!(native.get("instructions").is_none());
        assert_eq!(native["input"][0]["id"], "instruction");
        assert_eq!(native["input"][0]["role"], "developer");
        assert_eq!(native["input"].as_array().expect("input").len(), 2);
    }

    #[test]
    fn logprob_text_closes_before_incomplete_terminal() {
        let mut state = ResponsesSseState::new();
        state.on_event(&created("r", "m"));
        state.on_event(&message("msg", false));
        let event = UnifiedEvent::new(UnifiedEventKind::ContentPartDelta {
            delta: UnifiedContentDelta::TextWithLogprobs {
                text: "answer".into(),
                logprobs: vec![json!({"token":"answer","logprob":-0.1})],
            },
        })
        .located(0, "msg".into(), 0, Some(UnifiedPartLocation::Content(0)));
        let frames = state.on_event(&event).join("");
        assert!(frames.contains("answer"));
        assert!(frames.contains("logprob"));
        let frames = state
            .on_event(&UnifiedEvent::new(UnifiedEventKind::Incomplete {
                reason: Some("model_context_window_exceeded".into()),
                response: None,
            }))
            .join("");
        assert!(
            frames.find("response.output_text.done").expect("text done")
                < frames.find("response.incomplete").expect("incomplete")
        );
        assert!(frames.contains("model_context_window_exceeded"));
        assert!(!frames.contains("response.completed"));
        assert!(state.finish().is_empty());
    }

    #[test]
    fn completed_closes_message_once_without_native_done() {
        let mut state = ResponsesSseState::new();
        state.on_event(&created("r", "m"));
        state.on_event(&message("msg", false));
        state.on_event(&text("msg", "answer", false));
        let frames = state.on_event(&completed("stop")).join("");
        assert!(frames.contains("response.output_text.done"));
        assert!(frames.contains("response.content_part.done"));
        assert!(
            frames.find("response.output_item.done").expect("item done")
                < frames.find("response.completed").expect("completed")
        );
        assert!(state.finish().is_empty());
    }
    #[test]
    fn response_stream_keeps_streaming_but_omits_chat_usage_options() {
        let mut request = UnifiedRequest::default();
        request.controls.stream = Some(true);
        request.controls.stream_options = Some(json!({"include_usage": true}));

        let native = request_to_value(&request).expect("native Responses request");
        assert_eq!(native["stream"], true);
        assert!(native.get("stream_options").is_none());
    }

    #[test]
    fn assistant_history_and_function_call_ids_use_responses_shapes() {
        let mut function_call = UnifiedInputItem::new(UnifiedInputItemKind::FunctionCall {
            call_id: "call_client_id".into(),
            name: "read".into(),
            arguments: "{}".into(),
            caller: None,
            cache_control: None,
        });
        function_call.identity = Some(UnifiedItemIdentity {
            internal_id: "internal-call".into(),
            source_id: Some("call_client_id".into()),
        });
        let request = UnifiedRequest {
            model: "gpt-6-luna".into(),
            input: vec![
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::Assistant,
                    content: vec![UnifiedContentPart::text("reading".into())],
                    phase: None,
                }),
                function_call,
            ],
            ..Default::default()
        };

        let native = request_to_value(&request).expect("native Responses request");
        assert_eq!(native["input"][0]["content"][0]["type"], "output_text");
        assert_eq!(native["input"][1]["id"], "fc_call_client_id");
        assert_eq!(native["input"][1]["call_id"], "call_client_id");
        assert_eq!(
            responses_function_call_item_id("fc_existing"),
            "fc_existing"
        );
        assert_eq!(responses_function_call_item_id("fc"), "fc");
    }

    #[test]
    fn request_roundtrip_preserves_phase_reasoning_references_and_extensions() {
        let raw = json!({"model":"codex","input":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"working","annotations":[]}],"phase":"commentary"},{"type":"reasoning","id":"rs","summary":[{"type":"summary_text","text":"plan"}],"content":[{"type":"reasoning_text","text":"reason"}],"encrypted_content":"opaque"},{"type":"function_call","id":"fc","call_id":"call","name":"lookup","arguments":"{}"},{"type":"function_call_output","call_id":"call","output":[{"type":"input_image","file_id":"file","detail":"high"}]},{"type":"item_reference","id":"historical"}],"previous_response_id":"prev","reasoning":{"effort":"high","summary":"auto","future":true},"text":{"verbosity":"low","future":1},"include":["reasoning.encrypted_content"],"store":false});
        let request = request_from_value(&raw).expect("request");
        assert_eq!(request_to_value(&request).expect("native"), raw);
        assert!(super::super::chat_completions::request_to_value(&request).is_err());
    }

    /// Mirrors a real agent request on the Responses `input` shape: developer
    /// instructions, consecutive user turns, and assistant message, function
    /// call, and function call output items, with reasoning and include controls.
    #[test]
    fn request_roundtrip_preserves_agent_tool_loop_request() {
        let raw = json!({
            "model": "claude-haiku-5-5",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are a coding agent."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "first user turn"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "second user turn with context"}]},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "I will list the files.", "annotations": []}
                ], "status": "completed", "id": "msg_1"},
                {"type": "function_call", "id": "fc_call_a1", "call_id": "call_a1", "name": "bash", "status": "completed",
                 "arguments": "{\"command\":\"ls -la\",\"description\":\"List files\"}"},
                {"type": "function_call_output", "call_id": "call_a1", "output": "file-list"},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "Checking the build.", "annotations": []}
                ], "status": "completed", "id": "msg_2"},
                {"type": "function_call", "id": "fc_call_b2", "call_id": "call_b2", "name": "bash", "status": "completed",
                 "arguments": "{\"command\":\"cargo check\",\"description\":\"Run cargo check\",\"timeoutMs\":600000}"},
                {"type": "function_call_output", "call_id": "call_b2", "output": "Finished"},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "All checks pass.", "annotations": []}
                ], "status": "completed", "id": "msg_3"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "thanks"}]}
            ],
            "stream": true,
            "store": false,
            "max_output_tokens": 128000,
            "tools": [
                {"type": "function", "name": "bash",
                 "description": "Run a shell command.",
                 "parameters": {
                     "type": "object",
                     "properties": {
                         "command": {"type": "string"},
                         "description": {"type": "string"},
                         "timeoutMs": {"type": "number"}
                     },
                     "required": ["description", "command"]
                 }}
            ],
            "reasoning": {"effort": "high", "summary": "auto"},
            "include": ["reasoning.encrypted_content"]
        });
        let request = request_from_value(&raw).expect("request");
        assert_eq!(request_to_value(&request).expect("native"), raw);
    }
    use crate::provider::{
        UnifiedCandidate, UnifiedEnding, UnifiedItemIdentity, UnifiedOutputItem,
        UnifiedPartLocation, UnifiedRole, UnifiedUsageUpdate,
    };
    fn created(id: &str, model: &str) -> UnifiedEvent {
        UnifiedEvent::new(UnifiedEventKind::ResponseCreated {
            response: UnifiedResponse::new(id.into(), model.into()),
        })
    }
    fn message(id: &str, done: bool) -> UnifiedEvent {
        let item = UnifiedOutputItem::new(
            id.into(),
            UnifiedOutputItemKind::Message {
                role: UnifiedRole::Assistant,
                content: vec![],
                phase: None,
            },
        );
        UnifiedEvent::new(if done {
            UnifiedEventKind::OutputItemDone { item }
        } else {
            UnifiedEventKind::OutputItemAdded { item }
        })
        .located(0, id.into(), 0, None)
    }
    fn text(id: &str, delta: &str, thinking: bool) -> UnifiedEvent {
        UnifiedEvent::new(UnifiedEventKind::ContentPartDelta {
            delta: if thinking {
                UnifiedContentDelta::Thinking(delta.into())
            } else {
                UnifiedContentDelta::Text(delta.into())
            },
        })
        .located(0, id.into(), 0, Some(UnifiedPartLocation::Content(0)))
    }
    fn completed(reason: &str) -> UnifiedEvent {
        let mut response = UnifiedResponse::new(String::new(), String::new());
        response.candidates.push(UnifiedCandidate {
            index: 0,
            output: vec![],
            ending: Some(UnifiedEnding::from_source(reason)),
            logprobs: None,
            source_extensions: None,
        });
        UnifiedEvent::new(UnifiedEventKind::Completed {
            response: Some(response),
        })
    }
    fn tool(id: &str, args: &str, done: bool) -> Vec<UnifiedEvent> {
        let item = UnifiedOutputItem::new(
            id.into(),
            UnifiedOutputItemKind::FunctionCall {
                call_id: id.into(),
                name: "shell".into(),
                arguments: if done { args.into() } else { String::new() },
                caller: None,
            },
        );
        if done {
            vec![
                UnifiedEvent::new(UnifiedEventKind::OutputItemDone { item }).located(
                    0,
                    id.into(),
                    0,
                    None,
                ),
            ]
        } else {
            vec![
                UnifiedEvent::new(UnifiedEventKind::OutputItemAdded { item }).located(
                    0,
                    id.into(),
                    0,
                    None,
                ),
                UnifiedEvent::new(UnifiedEventKind::ItemDelta {
                    delta: UnifiedItemDelta::FunctionArguments(args.into()),
                })
                .located(0, id.into(), 0, None),
            ]
        }
    }

    /// codex fidelity golden: reasoning encrypted passthrough + function_call/output loop + extra stash.
    #[test]
    fn parse_codex_request_preserves_reasoning_and_tools() {
        let request = parse_request(
            br#"{
                "model": "gpt-5.3-codex",
                "instructions": "you are codex",
                "input": [
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "run"}]},
                    {"type": "reasoning", "id": "rs_1", "summary": [
                        {"type": "summary_text", "text": "thinking"}
                    ], "encrypted_content": "enc-blob"},
                    {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                     "name": "shell", "arguments": "{\"cmd\":\"ls\"}"},
                    {"type": "function_call_output", "call_id": "call_1", "output": "{\"out\":\"ok\"}"}
                ],
                "tools": [
                    {"type": "function", "name": "shell", "parameters": {"type": "object"}, "strict": false},
                    {"type": "local_shell", "extra_field": 1}
                ],
                "tool_choice": "auto",
                "parallel_tool_calls": false,
                "reasoning": {"effort": "high", "summary": "auto"},
                "include": ["reasoning.encrypted_content"],
                "store": false,
                "prompt_cache_key": "conv-1",
                "stream": true
            }"#,
        )
        .expect("parse codex request");

        // instructions → system message
        assert!(matches!(
            &request.instructions.as_ref().expect("instructions")[0].kind,
            crate::provider::UnifiedInputItemKind::Message {role:UnifiedRole::Developer,content,..} if matches!(&content[0].kind,crate::provider::UnifiedContentPartKind::Text {text,..} if text=="you are codex")
        ));
        // reasoning item -> reasoning_blocks (encrypted passthrough)
        assert_eq!(
            request.input[1]
                .identity
                .as_ref()
                .expect("identity")
                .source_id
                .as_deref(),
            Some("rs_1")
        );
        assert!(
            matches!(&request.input[1].kind,crate::provider::UnifiedInputItemKind::Reasoning {encrypted_content:Some(data),..} if data=="enc-blob")
        );
        // function_call → assistant tool_calls
        assert!(
            matches!(&request.input[2].kind,crate::provider::UnifiedInputItemKind::FunctionCall {call_id,name,..} if call_id=="call_1" && name=="shell")
        );
        // function_call_output → Role::Tool
        assert!(matches!(
            &request.input[3].kind,
            crate::provider::UnifiedInputItemKind::FunctionCallOutput {call_id,..} if call_id=="call_1"
        ));
        // tools: function goes through the IR struct; non-function stays in extra
        let tools = request.tools.as_ref().expect("tools");
        assert_eq!(tools.len(), 2);
        assert!(
            matches!(&tools[0].kind,crate::provider::UnifiedToolKind::Function {name,..} if name=="shell")
        );
        assert!(
            matches!(&tools[1].kind,crate::provider::UnifiedToolKind::Server {tool_type,..} if tool_type=="local_shell")
        );
        assert_eq!(
            tools[1]
                .source_extensions
                .as_ref()
                .expect("extensions")
                .fields
                .get("extra_field"),
            Some(&serde_json::json!(1))
        );
        // reasoning effort
        assert_eq!(
            request
                .options
                .reasoning_effort
                .as_ref()
                .and_then(|effort| effort.as_str()),
            Some("high")
        );
        assert_eq!(request.options.parallel_tool_calls, Some(false));
        assert_eq!(request.controls.stream, Some(true));
        // unmodeled fields stashed into extra
        let extra = &request
            .source_extensions
            .as_ref()
            .expect("extensions")
            .fields;
        assert_eq!(request.controls.store, Some(false));
        assert_eq!(
            request.controls.include.as_deref(),
            Some(["reasoning.encrypted_content".to_string()].as_slice())
        );
        assert!(extra.get("store").is_none());
        assert!(extra.get("include").is_none());
        assert_eq!(
            extra.get("prompt_cache_key"),
            Some(&serde_json::json!("conv-1"))
        );
        // modeled keys never enter extra
        assert!(extra.get("model").is_none());
        assert!(extra.get("input").is_none());
    }

    #[test]
    fn parse_request_maps_empty_content_parts_to_empty_text() {
        let request = parse_request(
            br#"{
                "model": "glm-5.3-flash",
                "input": [
                    {"type": "message", "role": "assistant", "content": []}
                ]
            }"#,
        )
        .expect("parse request with empty content parts");

        assert_eq!(request.input.len(), 1);
        assert!(matches!(
            &request.input[0].kind,
            crate::provider::UnifiedInputItemKind::Message {role:UnifiedRole::Assistant,content,..} if content.is_empty()
        ));
    }

    /// golden: non-stream IR -> Responses response object (with reasoning output and function_call).
    #[test]
    fn non_stream_response_golden() {
        let response=super::super::response_from_value(&json!({"id":"resp_1","created_at":1767225600,"model":"gpt-5.3-codex","status":"completed","output":[{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"t"}],"encrypted_content":"enc-blob"},{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"done","annotations":[]}]},{"type":"function_call","id":"fc","call_id":"call_1","name":"shell","arguments":"{\"cmd\":\"ls\"}"}],"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}),UnifiedSourceProtocol::Responses).expect("response");

        let value = serialize_non_stream(&response);
        assert_eq!(value["object"], "response");
        assert_eq!(value["status"], "completed");
        assert_eq!(value["model"], "gpt-5.3-codex");
        let output = value["output"].as_array().expect("output");
        assert_eq!(output.len(), 3);
        assert_eq!(output[0]["type"], "reasoning");
        assert_eq!(output[0]["encrypted_content"], "enc-blob");
        assert_eq!(output[1]["type"], "message");
        assert_eq!(output[1]["content"][0]["text"], "done");
        assert_eq!(output[2]["type"], "function_call");
        assert_eq!(output[2]["call_id"], "call_1");
        assert_eq!(
            value["usage"],
            json!({
                "input_tokens": 10,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 5,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 15,
            })
        );
    }

    #[test]
    fn non_stream_preserves_reported_responses_usage_details() {
        let usage = json!({
            "input_tokens": 18,
            "input_tokens_details": {"cached_tokens": 7},
            "output_tokens": 9,
            "output_tokens_details": {"reasoning_tokens": 4},
            "total_tokens": 27,
        });
        let response = response_from_value(&json!({
            "id": "resp_usage", "model": "m", "status": "completed", "output": [],
            "usage": usage,
        }))
        .expect("parse upstream response");

        assert_eq!(serialize_non_stream(&response)["usage"], usage);
    }

    #[test]
    fn stream_terminal_frames_preserve_usage_details_from_chat() {
        let usage = EndpointUsage::from_endpoint_payload(
            "/chat/completions",
            json!({
                "prompt_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 8},
                "completion_tokens": 10,
                "completion_tokens_details": {"reasoning_tokens": 3},
                "total_tokens": 30,
            }),
        )
        .expect("parse Chat usage");
        let usage_event = UnifiedEvent::new(UnifiedEventKind::Usage {
            usage,
            update: UnifiedUsageUpdate::Snapshot,
            source_usage: None,
        });

        for (terminal, event_type) in [
            (completed("stop"), "response.completed"),
            (completed("length"), "response.incomplete"),
        ] {
            let mut state = ResponsesSseState::new();
            state.on_event(&created("resp_usage", "m"));
            state.on_event(&usage_event);
            let frames = state.on_event(&terminal);
            let frame = frame_data(frames.last().expect("terminal frame"));
            assert_eq!(frame["type"], event_type);
            assert_eq!(
                frame["response"]["usage"],
                json!({
                    "input_tokens": 20,
                    "input_tokens_details": {"cached_tokens": 8},
                    "output_tokens": 10,
                    "output_tokens_details": {"reasoning_tokens": 3},
                    "total_tokens": 30,
                }),
                "{event_type}"
            );
        }
    }

    #[test]
    fn usage_fallback_does_not_change_the_existing_response_shapes() {
        let response = UnifiedResponse::new("resp_no_usage".into(), "m".into());
        assert_eq!(
            serialize_non_stream(&response)["usage"],
            json!({
                "input_tokens": 0,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 0,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 0,
            })
        );
        let mut state = ResponsesSseState::new();
        state.on_event(&created("resp_no_usage", "m"));
        let frames = state.on_event(&completed("stop"));
        let frame = frame_data(frames.last().expect("terminal frame"));
        assert_eq!(frame["response"].get("usage"), Some(&Value::Null));
    }

    /// golden: stream events -> SSE frame sequence (created -> item.added -> text delta -> completed).
    #[test]
    fn stream_state_machine_golden() {
        let mut state = ResponsesSseState::new();
        let mut frames = Vec::new();
        let events = vec![
            created("resp_1", "gpt-5.3-codex"),
            message("msg_1", false),
            text("msg_1", "he", false),
            text("msg_1", "llo", false),
            message("msg_1", true),
            UnifiedEvent::new(UnifiedEventKind::Usage {
                usage: EndpointUsage::from_endpoint_payload(
                    "/chat/completions",
                    json!({"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}),
                )
                .expect("usage"),
                update: UnifiedUsageUpdate::Snapshot,
                source_usage: None,
            }),
            completed("stop"),
        ];
        for event in &events {
            frames.extend(state.on_event(event));
        }
        frames.extend(state.finish());
        let joined = frames.join("");

        for name in [
            "response.created",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.completed",
        ] {
            assert!(
                joined.contains(&format!("event: {name}\n")),
                "missing {name}"
            );
        }
        assert!(joined.contains("\"delta\":\"he\""));
        assert!(joined.contains("\"delta\":\"llo\""));
        assert!(joined.contains("\"text\":\"hello\""));
        // the completed frame carries usage
        let completed_frame = frames
            .iter()
            .find(|frame| frame.contains("response.completed"))
            .expect("completed frame");
        assert_eq!(
            frame_data(completed_frame)["response"]["usage"],
            json!({
                "input_tokens": 1,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 2,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 3,
            })
        );
        assert!(joined.ends_with("\n\n"));

        // nothing emitted after completion
        assert!(state.on_event(&text("msg_1", "late", false)).is_empty());
    }

    /// Two agent-loop rounds in one response: the client requires every item to be
    /// done before the next one is added, including interleaved thinking.
    #[test]
    fn stream_item_lifecycles_stay_sequential_across_rounds() {
        let mut state = ResponsesSseState::new();
        let mut frames = Vec::new();
        // The agent loop suppresses the round's Completed event on tool rounds,
        // so the next round starts while the previous items are still open.
        for id in ["msg_1", "msg_2"] {
            for event in [
                created("resp_1", "claude-haiku-5-5"),
                message(id, false),
                text(id, "answer", false),
                text(id, "thinking", true),
            ] {
                frames.extend(state.on_event(&event));
            }
        }
        frames.extend(state.finish());

        // response.created appears once, first.
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame.contains("event: response.created\n"))
                .count(),
            1
        );
        assert!(frames[0].contains("event: response.created\n"));

        // Every item is closed before the next one starts.
        let mut open = false;
        for frame in &frames {
            if frame.contains("event: response.output_item.added\n") {
                assert!(!open, "added while another item is still open: {frame}");
                open = true;
            }
            if frame.contains("event: response.output_item.done\n") {
                assert!(open, "done without an open item: {frame}");
                open = false;
            }
        }
        assert!(!open, "stream ended with an open item");
        let joined = frames.join("");
        assert!(joined.contains("reasoning_summary_text.delta"));
        assert!(joined.contains("\"text\":\"thinking\""));
    }

    fn frame_data(frame: &str) -> Value {
        let data = frame.lines().find_map(|line| line.strip_prefix("data: "));
        serde_json::from_str(data.expect("SSE data line")).expect("SSE JSON")
    }

    #[test]
    fn stream_function_call_sequence() {
        let mut state = ResponsesSseState::new();
        state.on_event(&created("resp_1", "m"));
        let mut events = tool("call_1", r#"{"cmd""#, false);
        events.push(tool("call_1", r#":"ls"}"#, false).remove(1));
        events.extend(tool("call_1", r#"{"cmd":"ls"}"#, true));
        let frames: Vec<_> = events
            .iter()
            .flat_map(|event| state.on_event(event))
            .map(|frame| frame_data(&frame))
            .collect();
        let [added, delta, second_delta, arguments_done, item_done] = frames.as_slice() else {
            panic!("unexpected frames: {frames:?}");
        };
        assert_eq!(added["type"], "response.output_item.added");
        assert_eq!(delta["type"], "response.function_call_arguments.delta");
        assert_eq!(
            second_delta["type"],
            "response.function_call_arguments.delta"
        );
        assert_eq!(
            arguments_done["type"],
            "response.function_call_arguments.done"
        );
        assert_eq!(item_done["type"], "response.output_item.done");
        assert_eq!(
            added["item"],
            json!({
                "type": "function_call", "id": "fc_call_1", "call_id": "call_1",
                "name": "shell", "arguments": "", "status": "in_progress"
            })
        );
        for frame in [delta, second_delta, arguments_done] {
            assert_eq!(frame["item_id"], added["item"]["id"]);
        }
        assert_eq!(item_done["item"]["id"], added["item"]["id"]);
        assert_eq!(item_done["item"]["call_id"], "call_1");
        assert_eq!(item_done["item"]["status"], "completed");
        assert_eq!(arguments_done["arguments"], r#"{"cmd":"ls"}"#);
        assert_eq!(item_done["item"]["arguments"], arguments_done["arguments"]);
    }

    #[test]
    fn stream_native_function_call_preserves_source_item_id() {
        let mut state = ResponsesSseState::new();
        state.on_event(&created("resp_1", "m"));
        let item_id = "fc_upstream";
        let item = output_item_from_value(
            &json!({
                "type": "function_call", "id": item_id, "call_id": "call_upstream",
                "name": "shell", "arguments": ""
            }),
            item_id.into(),
        )
        .expect("native item");
        state.on_event(&UnifiedEvent::new(UnifiedEventKind::OutputItemAdded {
            item: item.clone(),
        }));
        let delta = UnifiedEvent::new(UnifiedEventKind::ItemDelta {
            delta: UnifiedItemDelta::FunctionArguments("{}".into()),
        })
        .located(0, item_id.into(), 0, None);
        let mut frames = state.on_event(&delta);
        frames.extend(
            state.on_event(&UnifiedEvent::new(UnifiedEventKind::OutputItemDone {
                item,
            })),
        );
        let [added, delta, arguments_done, item_done] = frames.as_slice() else {
            panic!("unexpected frames: {frames:?}");
        };
        assert_eq!(frame_data(added)["item"]["id"], item_id);
        assert_eq!(frame_data(delta)["item_id"], item_id);
        assert_eq!(frame_data(arguments_done)["item_id"], item_id);
        let done = frame_data(item_done);
        assert_eq!(done["item"]["id"], item_id);
        assert_eq!(done["item"]["call_id"], "call_upstream");
        assert_eq!(done["item"]["arguments"], "{}");
    }

    #[test]
    fn stream_function_call_done_without_delta_emits_consistent_item_id() {
        let mut state = ResponsesSseState::new();
        state.on_event(&created("resp_1", "m"));
        let frames = state.on_event(&tool("call_1", "{}", true).remove(0));
        let [added, arguments_done, item_done] = frames.as_slice() else {
            panic!("unexpected frames: {frames:?}");
        };
        let added = frame_data(added);
        let arguments_done = frame_data(arguments_done);
        let item_done = frame_data(item_done);
        assert_eq!(added["type"], "response.output_item.added");
        assert_eq!(
            arguments_done["type"],
            "response.function_call_arguments.done"
        );
        assert_eq!(item_done["type"], "response.output_item.done");
        assert_eq!(added["item"]["id"], "fc_call_1");
        assert_eq!(arguments_done["item_id"], added["item"]["id"]);
        assert_eq!(item_done["item"]["id"], added["item"]["id"]);
        assert_eq!(item_done["item"]["call_id"], "call_1");
    }

    #[test]
    fn stream_forced_function_call_close_keeps_the_item_id() {
        let mut state = ResponsesSseState::new();
        state.on_event(&created("resp_1", "m"));
        let added_and_delta = tool("call_1", "{}", false)
            .iter()
            .flat_map(|event| state.on_event(event))
            .collect::<Vec<_>>();
        let item_id = frame_data(&added_and_delta[0])["item"]["id"].clone();
        let frames = state.on_event(&message("msg_next", false));
        let [arguments_done, item_done, next_item] = frames.as_slice() else {
            panic!("unexpected frames: {frames:?}");
        };
        assert_eq!(frame_data(arguments_done)["item_id"], item_id);
        assert_eq!(frame_data(item_done)["item"]["id"], item_id);
        assert_eq!(frame_data(item_done)["item"]["call_id"], "call_1");
        assert_eq!(frame_data(next_item)["item"]["id"], "msg_next");
        assert!(
            state
                .on_event(&tool("call_1", "{}", true).remove(0))
                .is_empty()
        );
    }

    fn response_error() -> UnifiedResponseError {
        UnifiedResponseError {
            code: Some("upstream_error".into()),
            error_type: None,
            param: None,
            message: "connection lost".into(),
            source_extensions: None,
        }
    }

    #[test]
    fn stream_fail_uses_current_identity_and_next_sequence_without_completing_items() {
        let mut state = ResponsesSseState::new();
        let started = state.on_event(&created("resp_1", "public-model"));
        state.on_event(&message("msg_1", false));
        let delta = state.on_event(&text("msg_1", "partial", false));
        let frames = state.fail(&response_error());
        let [failed] = frames.as_slice() else {
            panic!("unexpected frames: {frames:?}");
        };
        let failed = frame_data(failed);
        let started = frame_data(&started[0]);
        assert_eq!(failed["type"], "response.failed");
        for field in ["id", "model", "created_at"] {
            assert_eq!(failed["response"][field], started["response"][field]);
        }
        let prior_sequence = frame_data(delta.last().expect("delta"))["sequence_number"]
            .as_i64()
            .expect("sequence number");
        assert_eq!(failed["sequence_number"], prior_sequence + 1);
        assert_eq!(failed["response"]["status"], "failed");
        assert_eq!(
            failed["response"]["error"],
            json!({
                "code": "upstream_error", "message": "connection lost"
            })
        );
        assert!(state.fail(&response_error()).is_empty());
        assert!(state.finish().is_empty());
    }

    #[test]
    fn stream_initial_failed_event_emits_start_frames_with_the_same_identity() {
        let mut state = ResponsesSseState::new();
        let frames = state.on_event(&UnifiedEvent::new(UnifiedEventKind::Failed {
            error: response_error(),
            response: Some(UnifiedResponse::new("resp_failed".into(), "m".into())),
        }));
        let [created, in_progress, failed] = frames.as_slice() else {
            panic!("unexpected frames: {frames:?}");
        };
        for (sequence, (frame, event_type)) in [
            (created, "response.created"),
            (in_progress, "response.in_progress"),
            (failed, "response.failed"),
        ]
        .into_iter()
        .enumerate()
        {
            let frame = frame_data(frame);
            assert_eq!(frame["type"], event_type);
            assert_eq!(frame["response"]["id"], "resp_failed");
            assert_eq!(frame["response"]["model"], "m");
            assert_eq!(frame["sequence_number"], sequence as i64);
        }
    }

    #[test]
    fn stream_fail_after_completion_emits_no_second_terminal() {
        let mut state = ResponsesSseState::new();
        state.on_event(&created("resp_1", "m"));
        state.on_event(&completed("stop"));
        assert!(state.fail(&response_error()).is_empty());
    }

    #[test]
    fn stream_reasoning_sequence_emits_part_lifecycle() {
        let mut state = ResponsesSseState::new();
        let mut frames = Vec::new();
        let events = vec![
            created("resp_1", "glm-5.3-flash"),
            message("msg_1", false),
            text("msg_1", "think", true),
            text("msg_1", "answer", false),
            message("msg_1", true),
            completed("stop"),
        ];
        for event in &events {
            frames.extend(state.on_event(event));
        }

        let joined = frames.join("");
        for name in [
            "response.reasoning_summary_part.added",
            "response.reasoning_summary_text.delta",
            "response.reasoning_summary_text.done",
            "response.reasoning_summary_part.done",
        ] {
            assert!(
                joined.contains(&format!("event: {name}\n")),
                "missing {name}"
            );
        }

        let added_pos = joined
            .find("event: response.reasoning_summary_part.added")
            .expect("added frame");
        let delta_pos = joined
            .find("event: response.reasoning_summary_text.delta")
            .expect("delta frame");
        let text_done_pos = joined
            .find("event: response.reasoning_summary_text.done")
            .expect("text done frame");
        let part_done_pos = joined
            .find("event: response.reasoning_summary_part.done")
            .expect("part done frame");
        assert!(added_pos < delta_pos);
        assert!(delta_pos < text_done_pos);
        assert!(text_done_pos < part_done_pos);
        assert!(joined.contains("\"text\":\"think\""));
    }

    #[test]
    fn stream_reasoning_keeps_upstream_id_and_encrypted_content() {
        let mut state = ResponsesSseState::new();
        let mut frames = Vec::new();
        let reasoning = UnifiedOutputItem::new(
            "rs_upstream".into(),
            UnifiedOutputItemKind::Reasoning {
                summary: vec![],
                content: None,
                encrypted_content: Some("enc-blob".into()),
            },
        );
        let events = vec![
            created("resp_1", "gpt-6.2-sol"),
            UnifiedEvent::new(UnifiedEventKind::OutputItemAdded {
                item: reasoning.clone(),
            })
            .located(0, "rs_upstream".into(), 0, None),
            UnifiedEvent::new(UnifiedEventKind::ReasoningSummaryTextDelta {
                delta: "plan".into(),
            })
            .located(
                0,
                "rs_upstream".into(),
                0,
                Some(UnifiedPartLocation::ReasoningSummary(0)),
            ),
            message("msg_1", false),
            text("msg_1", "answer", false),
            message("msg_1", true),
            completed("stop"),
        ];
        for event in &events {
            frames.extend(state.on_event(event));
        }
        let joined = frames.join("");

        assert!(!joined.contains("rs_rs_"), "{joined}");
        assert!(!joined.contains("rs_rs_upstream"), "{joined}");
        let done = frames
            .iter()
            .find(|frame| {
                frame.contains("event: response.output_item.done")
                    && frame.contains("\"type\":\"reasoning\"")
            })
            .expect("reasoning item done frame");
        assert!(done.contains("\"id\":\"rs_upstream\""), "{done}");
        assert!(
            done.contains("\"encrypted_content\":\"enc-blob\""),
            "{done}"
        );
        assert!(done.contains("\"text\":\"plan\""), "{done}");
    }

    /// Providers such as Azure report reasoning only as encrypted content; the
    /// item still has to reach the client so it can replay it statelessly.
    #[test]
    fn stream_reasoning_with_only_encrypted_content_is_emitted() {
        let mut state = ResponsesSseState::new();
        let mut frames = Vec::new();
        let reasoning = UnifiedOutputItem::new(
            "rs_enc_only".into(),
            UnifiedOutputItemKind::Reasoning {
                summary: vec![],
                content: None,
                encrypted_content: Some("enc-only".into()),
            },
        );
        let events = vec![
            created("resp_1", "gpt-6.2-sol"),
            UnifiedEvent::new(UnifiedEventKind::OutputItemAdded {
                item: reasoning.clone(),
            })
            .located(0, "rs_enc_only".into(), 0, None),
            UnifiedEvent::new(UnifiedEventKind::OutputItemDone { item: reasoning }).located(
                0,
                "rs_enc_only".into(),
                0,
                None,
            ),
            message("msg_1", false),
            text("msg_1", "answer", false),
            message("msg_1", true),
            completed("stop"),
        ];
        for event in &events {
            frames.extend(state.on_event(event));
        }
        let joined = frames.join("");

        assert!(!joined.contains("rs_rs_"), "{joined}");
        assert!(joined.contains("\"id\":\"rs_enc_only\""), "{joined}");
        assert!(
            joined.contains("\"encrypted_content\":\"enc-only\""),
            "{joined}"
        );
    }

    #[test]
    fn upstream_request_drops_empty_message_content() {
        let request = UnifiedRequest {
            model: "gpt-5.3-codex".to_string(),
            input: vec![
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::User,
                    content: vec![UnifiedContentPart::text("hi".to_string())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::Assistant,
                    content: vec![UnifiedContentPart::text(String::new())],
                    phase: None,
                }),
                UnifiedInputItem::new(UnifiedInputItemKind::Message {
                    role: UnifiedRole::Assistant,
                    content: vec![
                        UnifiedContentPart::text(String::new()),
                        UnifiedContentPart::text("answer".to_string()),
                    ],
                    phase: None,
                }),
            ],
            ..Default::default()
        };

        let value = request_to_value(&request).expect("encode request");
        let input = value["input"].as_array().expect("input");

        assert_eq!(input.len(), 2, "contentless message dropped: {value}");
        assert!(
            input.iter().all(|item| item["content"]
                .as_array()
                .is_some_and(|parts| !parts.is_empty())),
            "no message keeps empty content: {value}"
        );
        assert_eq!(input[1]["content"][0]["text"], "answer");
    }

    /// IR extra channel: unmodeled fields merged back upstream by the dialect (providers/openai_responses).
    #[test]
    fn extra_channel_merges_into_native_request() {
        let request = parse_request(
            br#"{
                "model": "gpt-5.3-codex",
                "input": "hello",
                "store": false,
                "prompt_cache_key": "conv-1"
            }"#,
        )
        .expect("parse");

        let body = super::super::request_to_value(&request, UnifiedSourceProtocol::Responses)
            .expect("body");
        assert_eq!(body["store"], serde_json::json!(false));
        assert_eq!(body["prompt_cache_key"], serde_json::json!("conv-1"));
        assert_eq!(body["model"], serde_json::json!("gpt-5.3-codex"));
    }
}
