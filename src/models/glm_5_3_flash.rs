//! GLM-5.3-Flash request behavior.
//!
//! Source: <https://cloud.tencent.com/document/product/1823/132061>
//!
//! Binding: TokenHub / Chat Completions deployment `glm-5.3-flash`, registered
//! under the exact public model `glm-5.3-flash`.
//! Reasoning effort: `low`, `high`, and `max`; other standard levels are rejected.
//! Thinking: always on; `enabled` is the only accepted type, and
//! `clear_thinking` is the only supported optional control.
//! Sampling: explicit `top_k` is rejected.
//! Input: text, image, video, and file parts with documented MIME/extension limits.
//! Output: capped at 131,072 tokens; request bodies capped at 100 MB.

use std::io::{self, Write};

use serde_json::{Value, json};

use crate::dialects::openai_chat_completions::mapper::request_to_chat;
use crate::models::{ModelProfile, ModelProfileError, from_dialect_conversion_error};
use crate::openai_types::{ChatCompletionRequest, ThinkingConfig, ThinkingType};
use crate::provider::{
    ReasoningEffortLevel, UnifiedContentPart, UnifiedContentPartKind, UnifiedDocumentSource,
    UnifiedInputItem, UnifiedInputItemKind, UnifiedMediaSource, UnifiedRequest, UnifiedRole,
    UnifiedToolOutput,
};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{is_chat_binding, validate_named_effort};

// This profile follows Tencent Cloud's GLM guide for the TokenHub Chat route:
// https://cloud.tencent.com/document/product/1823/132061#62f5454e-cb70-4280-8c28-5a4b6a2f181b
// GLM-5.3-Flash does not support the `top_k` parameter, so it is never forwarded.
const MAX_OUTPUT_TOKENS: i64 = 131_072;
const MAX_REQUEST_BODY_BYTES: usize = 100_000_000;
const SUPPORTED_IMAGE_MIMES: &[&str] = &["image/jpeg", "image/jpg", "image/png", "image/webp"];
const SUPPORTED_IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];
const SUPPORTED_VIDEO_MIMES: &[&str] = &[
    "video/mp4",
    "video/mpeg",
    "video/quicktime",
    "video/x-msvideo",
    "video/webm",
    "video/x-ms-wmv",
    "video/3gpp",
];
const SUPPORTED_VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mpeg", "mpg", "mov", "avi", "webm", "wmv", "3gp", "3gpp",
];
const SUPPORTED_FILE_MIMES: &[&str] = &["application/pdf", "text/plain", "application/msword"];
const SUPPORTED_FILE_EXTENSIONS: &[&str] = &["pdf", "txt", "doc"];
/// GLM-5.3-Flash documents `low`, `high`, and `max` reasoning effort.
const SUPPORTED_EFFORTS: &[ReasoningEffortLevel] = &[
    ReasoningEffortLevel::Low,
    ReasoningEffortLevel::High,
    ReasoningEffortLevel::Max,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMediaKind {
    Image,
    Video,
    File,
}

/// GLM-5.3-Flash request behavior for the exact `glm-5.3-flash` public model.
pub struct Glm53FlashProfile;

impl ModelProfile for Glm53FlashProfile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::Tokenhub)
            || !binding.upstream_model.eq_ignore_ascii_case("glm-5.3-flash")
        {
            return Ok(None);
        }
        let display_model = binding.public_model.as_str();
        validate_named_effort(
            request.options.reasoning_effort.as_ref(),
            SUPPORTED_EFFORTS,
            display_model,
        )?;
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
        validate_thinking(request, display_model)?;
        validate_request(request)?;
        encode_chat_request(request.clone()).map(Some)
    }
}

fn encode_chat_request(
    mut request: UnifiedRequest,
) -> Result<ChatCompletionRequest, ModelProfileError> {
    let clear_thinking = clear_thinking_requested(&request);
    if let Some(instructions) = &mut request.instructions {
        normalize_items(instructions, clear_thinking)?;
    }
    normalize_items(&mut request.input, clear_thinking)?;
    let thinking = request.options.thinking.take();

    let mut chat_request = request_to_chat(&request).map_err(from_dialect_conversion_error)?;
    if let Some(Value::Object(fields)) = thinking {
        if fields.contains_key("type") {
            chat_request.thinking = Some(ThinkingConfig {
                kind: ThinkingType::Enabled,
                budget_tokens: None,
                clear_thinking: fields.get("clear_thinking").and_then(Value::as_bool),
            });
        } else {
            chat_request
                .extra
                .insert("thinking".to_owned(), Value::Object(fields));
        }
    }
    // A null top_k from the source extensions counts as omission.
    chat_request.extra.remove("top_k");
    validate_serialized_request_size(&chat_request)?;
    Ok(chat_request)
}

fn validate_request(request: &UnifiedRequest) -> Result<(), ModelProfileError> {
    if let Some(max_output_tokens) = request.options.max_output_tokens {
        if max_output_tokens > MAX_OUTPUT_TOKENS {
            return Err(ModelProfileError::InvalidRequest {
                message: format!(
                    "glm-5.3-flash supports at most {MAX_OUTPUT_TOKENS} output tokens; requested {max_output_tokens}"
                ),
                param: Some("max_output_tokens".to_owned()),
            });
        }
    }

    if request.options.audio.is_some()
        || request
            .options
            .modalities
            .as_ref()
            .is_some_and(|modalities| {
                modalities
                    .iter()
                    .any(|modality| !modality.eq_ignore_ascii_case("text"))
            })
    {
        return Err(unsupported_capability(
            "glm-5.3-flash only supports text output",
            "modalities",
        ));
    }

    let mut input_modality = None;
    if let Some(instructions) = &request.instructions {
        validate_items(instructions, &mut input_modality)?;
    }
    validate_items(&request.input, &mut input_modality)
}

fn validate_thinking(
    request: &UnifiedRequest,
    display_model: &str,
) -> Result<(), ModelProfileError> {
    let Some(thinking) = &request.options.thinking else {
        return Ok(());
    };
    let Value::Object(fields) = thinking else {
        return Err(ModelProfileError::InvalidRequest {
            message: "thinking must be an object".to_owned(),
            param: Some("thinking".to_owned()),
        });
    };

    match fields.get("type") {
        None => {}
        Some(Value::String(value)) if value == "enabled" => {}
        Some(Value::String(value)) => {
            return Err(unsupported_capability(
                format!("{display_model} does not support thinking.type `{value}`"),
                "thinking.type",
            ));
        }
        Some(_) => {
            return Err(unsupported_capability(
                format!("{display_model} requires thinking.type to be `enabled` when specified"),
                "thinking.type",
            ));
        }
    }

    for (key, value) in fields {
        match key.as_str() {
            "type" => {}
            "clear_thinking" if value.is_boolean() => {}
            "clear_thinking" => {
                return Err(ModelProfileError::InvalidRequest {
                    message: "thinking.clear_thinking must be a boolean".to_owned(),
                    param: Some("thinking.clear_thinking".to_owned()),
                });
            }
            _ => {
                return Err(unsupported_capability(
                    format!("{display_model} cannot represent this thinking control"),
                    &format!("thinking.{key}"),
                ));
            }
        }
    }
    Ok(())
}

fn clear_thinking_requested(request: &UnifiedRequest) -> bool {
    request
        .options
        .thinking
        .as_ref()
        .and_then(|thinking| thinking.get("clear_thinking"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn validate_items(
    items: &[UnifiedInputItem],
    modality: &mut Option<InputMediaKind>,
) -> Result<(), ModelProfileError> {
    for item in items {
        match &item.kind {
            UnifiedInputItemKind::Message { role, content, .. } => {
                validate_content_parts(content, modality, *role == UnifiedRole::Assistant)?;
            }
            UnifiedInputItemKind::FunctionCallOutput {
                output: UnifiedToolOutput::Content(content),
                ..
            } => validate_content_parts(content, modality, false)?,
            _ => {}
        }
    }
    Ok(())
}

fn validate_content_parts(
    parts: &[UnifiedContentPart],
    modality: &mut Option<InputMediaKind>,
    skip_assistant_reasoning: bool,
) -> Result<(), ModelProfileError> {
    for part in parts {
        match &part.kind {
            UnifiedContentPartKind::Text { .. } | UnifiedContentPartKind::Refusal { .. } => {}
            UnifiedContentPartKind::Thinking { .. } if skip_assistant_reasoning => {}
            UnifiedContentPartKind::RedactedThinking { .. } if skip_assistant_reasoning => {}
            UnifiedContentPartKind::Thinking { .. } => {}
            UnifiedContentPartKind::Image { source, .. } => {
                register_input_modality(modality, InputMediaKind::Image)?;
                validate_image_source(source)?;
            }
            UnifiedContentPartKind::File {
                source, filename, ..
            } => {
                register_input_modality(modality, InputMediaKind::File)?;
                validate_file_source(source, filename.as_deref())?;
            }
            UnifiedContentPartKind::Document { source, title, .. } => {
                validate_document_source(source, title.as_deref(), modality)?;
            }
            UnifiedContentPartKind::Audio { .. } => {
                return Err(unsupported_capability(
                    "glm-5.3-flash does not support audio input",
                    "messages",
                ));
            }
            UnifiedContentPartKind::Other { part_type, payload } if part_type == "video_url" => {
                register_input_modality(modality, InputMediaKind::Video)?;
                validate_video_url(payload)?;
            }
            UnifiedContentPartKind::Other { part_type, payload } if part_type == "file_url" => {
                register_input_modality(modality, InputMediaKind::File)?;
                validate_file_url_payload(payload)?;
            }
            UnifiedContentPartKind::Other { part_type, .. } => {
                return Err(unsupported_capability(
                    format!("glm-5.3-flash does not support input content type `{part_type}`"),
                    "messages",
                ));
            }
            UnifiedContentPartKind::RedactedThinking { .. } => {
                return Err(ModelProfileError::UnsupportedConversion {
                    message:
                        "provider-specific redacted thinking cannot be converted to glm-5.3-flash"
                            .to_owned(),
                    param: Some("messages".to_owned()),
                });
            }
        }
    }
    Ok(())
}

fn register_input_modality(
    current: &mut Option<InputMediaKind>,
    incoming: InputMediaKind,
) -> Result<(), ModelProfileError> {
    if current.is_some_and(|current| current != incoming) {
        return Err(ModelProfileError::InvalidRequest {
            message: "GLM-5.3-Flash does not allow image, video, and file inputs to be mixed in one request".to_owned(),
            param: Some("messages".to_owned()),
        });
    }
    *current = Some(incoming);
    Ok(())
}

fn validate_document_source(
    source: &UnifiedDocumentSource,
    filename: Option<&str>,
    modality: &mut Option<InputMediaKind>,
) -> Result<(), ModelProfileError> {
    match source {
        UnifiedDocumentSource::Media { source } => {
            register_input_modality(modality, InputMediaKind::File)?;
            validate_file_source(source, filename)
        }
        UnifiedDocumentSource::Text { media_type, .. } => {
            if normalize_mime(media_type).starts_with("text/") {
                Ok(())
            } else {
                Err(unsupported_capability(
                    format!(
                        "glm-5.3-flash does not support inline document MIME type `{media_type}`"
                    ),
                    "messages",
                ))
            }
        }
        UnifiedDocumentSource::Content { content } => {
            validate_content_parts(content, modality, false)
        }
    }
}

fn validate_image_source(source: &UnifiedMediaSource) -> Result<(), ModelProfileError> {
    let mime = media_mime(source);
    if let Some(mime) = mime.as_deref() {
        if SUPPORTED_IMAGE_MIMES.contains(&mime) {
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("glm-5.3-flash does not support image MIME type `{mime}`"),
            "messages",
        ));
    }

    if let Some(extension) = media_extension(source, None) {
        if SUPPORTED_IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("glm-5.3-flash does not support image extension `.{extension}`"),
            "messages",
        ));
    }

    if matches!(source, UnifiedMediaSource::FileId { .. }) {
        return Err(unsupported_capability(
            "glm-5.3-flash image inputs require an image URL or inline image data",
            "messages",
        ));
    }
    Ok(())
}

fn validate_file_source(
    source: &UnifiedMediaSource,
    filename: Option<&str>,
) -> Result<(), ModelProfileError> {
    let UnifiedMediaSource::Url { url } = source else {
        return Err(unsupported_capability(
            "glm-5.3-flash file inputs require a URL; Base64, Data URI and file IDs are unsupported",
            "messages",
        ));
    };
    validate_file_url(url, filename, None)
}

fn validate_file_url_payload(payload: &Value) -> Result<(), ModelProfileError> {
    let file_url = &payload["file_url"];
    let url = file_url
        .get("url")
        .and_then(Value::as_str)
        .or_else(|| file_url.as_str())
        .or_else(|| payload.get("url").and_then(Value::as_str))
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| ModelProfileError::InvalidRequest {
            message: "file_url requires a non-empty URL".to_owned(),
            param: Some("messages".to_owned()),
        })?;
    let mime = file_url
        .get("mime_type")
        .and_then(Value::as_str)
        .or_else(|| payload.get("mime_type").and_then(Value::as_str));
    validate_file_url(url, None, mime)
}

fn validate_file_url(
    url: &str,
    filename: Option<&str>,
    mime: Option<&str>,
) -> Result<(), ModelProfileError> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(unsupported_capability(
            "glm-5.3-flash file inputs require a remote URL",
            "messages",
        ));
    }
    if let Some(mime) = mime.map(normalize_mime) {
        if !SUPPORTED_FILE_MIMES.contains(&mime.as_str()) {
            return Err(unsupported_capability(
                format!("glm-5.3-flash does not support file MIME type `{mime}`"),
                "messages",
            ));
        }
    }
    if let Some(extension) = filename
        .and_then(path_extension)
        .or_else(|| path_extension(url))
    {
        if !SUPPORTED_FILE_EXTENSIONS.contains(&extension.as_str()) {
            return Err(unsupported_capability(
                format!("glm-5.3-flash does not support file extension `.{extension}`"),
                "messages",
            ));
        }
    }
    Ok(())
}

fn validate_video_url(payload: &Value) -> Result<(), ModelProfileError> {
    let video = &payload["video_url"];
    let url = video
        .get("url")
        .and_then(Value::as_str)
        .or_else(|| video.as_str())
        .or_else(|| payload.get("url").and_then(Value::as_str))
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| ModelProfileError::InvalidRequest {
            message: "video_url requires a non-empty URL".to_owned(),
            param: Some("messages".to_owned()),
        })?;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(unsupported_capability(
            "glm-5.3-flash video inputs require a remote URL",
            "messages",
        ));
    }
    let mime = video
        .get("mime_type")
        .and_then(Value::as_str)
        .or_else(|| payload.get("mime_type").and_then(Value::as_str))
        .map(normalize_mime);
    if let Some(mime) = mime {
        if SUPPORTED_VIDEO_MIMES.contains(&mime.as_str()) {
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("glm-5.3-flash does not support video MIME type `{mime}`"),
            "messages",
        ));
    }
    if let Some(extension) = path_extension(url) {
        if SUPPORTED_VIDEO_EXTENSIONS.contains(&extension.as_str()) {
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("glm-5.3-flash does not support video extension `.{extension}`"),
            "messages",
        ));
    }
    Ok(())
}

fn media_mime(source: &UnifiedMediaSource) -> Option<String> {
    match source {
        UnifiedMediaSource::Base64 { media_type, .. } => Some(normalize_mime(media_type)),
        UnifiedMediaSource::DataUrl { url } => url
            .strip_prefix("data:")
            .and_then(|data| data.split_once(',').map(|(metadata, _)| metadata))
            .map(|metadata| normalize_mime(metadata.split(';').next().unwrap_or(metadata))),
        UnifiedMediaSource::Url { .. } | UnifiedMediaSource::FileId { .. } => None,
    }
}

fn media_extension(source: &UnifiedMediaSource, filename: Option<&str>) -> Option<String> {
    filename.and_then(path_extension).or_else(|| match source {
        UnifiedMediaSource::Url { url } => path_extension(url),
        UnifiedMediaSource::DataUrl { .. }
        | UnifiedMediaSource::Base64 { .. }
        | UnifiedMediaSource::FileId { .. } => None,
    })
}

fn path_extension(value: &str) -> Option<String> {
    let path = value
        .split(|character| character == '?' || character == '#')
        .next()?;
    let name = path.rsplit('/').next()?;
    name.rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .filter(|extension| !extension.is_empty())
}

fn normalize_mime(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or(value)
        .trim()
        .to_ascii_lowercase()
}

fn validate_serialized_request_size(
    request: &ChatCompletionRequest,
) -> Result<(), ModelProfileError> {
    let mut counter = JsonByteCounter::default();
    serde_json::to_writer(&mut counter, request).map_err(|error| ModelProfileError::Internal {
        message: format!("serialize glm-5.3-flash request for size validation: {error}"),
    })?;
    validate_request_body_size(counter.bytes)
}

fn validate_request_body_size(size: usize) -> Result<(), ModelProfileError> {
    if size > MAX_REQUEST_BODY_BYTES {
        return Err(ModelProfileError::InvalidRequest {
            message: format!(
                "glm-5.3-flash request body exceeds the 100 MB limit ({} bytes)",
                size
            ),
            param: Some("messages".to_owned()),
        });
    }
    Ok(())
}

#[derive(Default)]
struct JsonByteCounter {
    bytes: usize,
}

impl Write for JsonByteCounter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn normalize_items(
    items: &mut Vec<UnifiedInputItem>,
    clear_thinking: bool,
) -> Result<(), ModelProfileError> {
    for item in items.iter_mut() {
        match &mut item.kind {
            UnifiedInputItemKind::Message { role, content, .. } => {
                if clear_thinking && *role == UnifiedRole::Assistant {
                    content.retain(|part| {
                        !matches!(
                            &part.kind,
                            UnifiedContentPartKind::Thinking { .. }
                                | UnifiedContentPartKind::RedactedThinking { .. }
                        )
                    });
                }
                normalize_content_parts(content)?;
            }
            UnifiedInputItemKind::FunctionCallOutput {
                output: UnifiedToolOutput::Content(content),
                ..
            } => normalize_content_parts(content)?,
            _ => {}
        }
    }
    if clear_thinking {
        items.retain(|item| match &item.kind {
            UnifiedInputItemKind::Reasoning { .. } => false,
            UnifiedInputItemKind::Message {
                role: UnifiedRole::Assistant,
                content,
                ..
            } => !content.is_empty(),
            _ => true,
        });
    }
    Ok(())
}

fn normalize_content_parts(parts: &mut Vec<UnifiedContentPart>) -> Result<(), ModelProfileError> {
    let mut normalized = Vec::with_capacity(parts.len());
    for part in std::mem::take(parts) {
        let UnifiedContentPart {
            cache_control,
            source_extensions,
            kind,
        } = part;
        match kind {
            UnifiedContentPartKind::Document {
                source,
                title,
                context,
                citations,
            } => {
                let note = document_note(title.as_deref(), context.as_deref(), citations.as_ref());
                match source {
                    UnifiedDocumentSource::Media { source } => {
                        if let Some(note) = note {
                            normalized.push(UnifiedContentPart::text(note));
                        }
                        let UnifiedMediaSource::Url { url } = source else {
                            return Err(unsupported_capability(
                                "glm-5.3-flash file inputs require a URL",
                                "messages",
                            ));
                        };
                        normalized.push(file_url_part(url, cache_control, source_extensions));
                    }
                    UnifiedDocumentSource::Text { text, .. } => {
                        let text = match note {
                            Some(note) => format!("{note}\n{text}"),
                            None => text,
                        };
                        normalized.push(UnifiedContentPart {
                            cache_control,
                            source_extensions,
                            kind: UnifiedContentPartKind::Text {
                                text,
                                annotations: Vec::new(),
                                citations: None,
                                logprobs: None,
                            },
                        });
                    }
                    UnifiedDocumentSource::Content { mut content } => {
                        if let Some(note) = note {
                            normalized.push(UnifiedContentPart::text(note));
                        }
                        normalize_content_parts(&mut content)?;
                        normalized.extend(content);
                    }
                }
            }
            UnifiedContentPartKind::File {
                source: UnifiedMediaSource::Url { url },
                ..
            } => normalized.push(file_url_part(url, cache_control, source_extensions)),
            kind => normalized.push(UnifiedContentPart {
                cache_control,
                source_extensions,
                kind,
            }),
        }
    }
    *parts = normalized;
    Ok(())
}

fn file_url_part(
    url: String,
    cache_control: Option<crate::provider::UnifiedCacheControl>,
    source_extensions: Option<crate::provider::UnifiedSourceExtensions>,
) -> UnifiedContentPart {
    UnifiedContentPart {
        cache_control,
        source_extensions,
        kind: UnifiedContentPartKind::Other {
            part_type: "file_url".to_owned(),
            payload: json!({"type":"file_url", "file_url":{"url":url}}),
        },
    }
}

fn document_note(
    title: Option<&str>,
    context: Option<&str>,
    citations: Option<&Value>,
) -> Option<String> {
    let mut note = Vec::new();
    if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
        note.push(format!("Document title: {title}"));
    }
    if let Some(context) = context.filter(|context| !context.trim().is_empty()) {
        note.push(format!("Document context: {context}"));
    }
    if let Some(citations) = citations.filter(|citations| !citations.is_null()) {
        note.push(format!("Document citations: {citations}"));
    }
    (!note.is_empty()).then(|| note.join("\n"))
}

fn unsupported_capability(message: impl Into<String>, param: &str) -> ModelProfileError {
    ModelProfileError::UnsupportedCapability {
        message: message.into(),
        param: Some(param.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{Glm53FlashProfile, MAX_REQUEST_BODY_BYTES, validate_request_body_size};
    use crate::api;
    use crate::dialects::Dialect;
    use crate::models::{ModelProfile, ModelProfileError, ModelProfileRegistry};
    use crate::openai_types::{ChatCompletionRequest, Content, ContentPart};
    use crate::provider::{UnifiedRequest, UnifiedSourceProtocol};
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;

    fn binding(upstream: Upstream) -> ModelBinding {
        ModelBinding {
            public_model: "glm-5.3-flash".to_owned(),
            model: "glm-5.3-flash".to_owned(),
            provider: "qcloud.cn".to_owned(),
            upstream,
            upstream_model: "glm-5.3-flash".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "qcloud.cn.glm-5.3-flash".to_owned(),
        }
    }

    fn chat_request(value: &Value) -> UnifiedRequest {
        api::request_from_value(value, UnifiedSourceProtocol::ChatCompletions)
            .expect("parse Chat Completions request")
    }

    fn convert(value: &Value) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        let binding = binding(Upstream::Tokenhub);
        ModelProfileRegistry::new()
            .resolve(&binding.public_model)
            .to_openai_chat_request(&chat_request(value), &binding)
    }

    #[test]
    fn builtin_registry_selects_profile_by_exact_public_model() {
        let registry = ModelProfileRegistry::new();
        let request = chat_request(&json!({
            "model":"glm-5.3-flash",
            "messages":[{"role":"user", "content":"hello"}],
            "reasoning_effort":"medium"
        }));
        let mut binding = binding(Upstream::Tokenhub);
        assert!(matches!(
            registry
                .resolve(&binding.public_model)
                .to_openai_chat_request(&request, &binding),
            Err(ModelProfileError::UnsupportedCapability { param: Some(param), .. })
                if param == "reasoning_effort"
        ));

        binding.public_model = "glm-alias".to_owned();
        let fallback = registry
            .resolve(&binding.public_model)
            .to_openai_chat_request(&request, &binding)
            .expect("unregistered alias uses default conversion")
            .expect("default conversion produces a Chat request");
        assert_eq!(
            serde_json::to_value(fallback).expect("serialize outgoing request")["reasoning_effort"],
            "medium"
        );
    }

    #[test]
    fn leaves_unspecified_controls_unset_and_preserves_tools_and_extensions() {
        let request = json!({
            "model":"glm-5.3-flash",
            "messages":[{"role":"user", "content":"hello"}],
            "tools":[{"type":"function", "function":{"name":"lookup", "parameters":{"type":"object"}}}],
            "tool_stream":true
        });
        let converted = convert(&request)
            .expect("convert request")
            .expect("TokenHub profile handles request");

        assert_eq!(converted.temperature, None);
        assert_eq!(converted.top_p, None);
        assert_eq!(converted.reasoning_effort, None);
        assert!(converted.thinking.is_none());
        assert_eq!(converted.tools.as_ref().map(Vec::len), Some(1));
        assert_eq!(converted.extra.get("tool_stream"), Some(&json!(true)));
    }

    #[test]
    fn preserves_supported_and_unclassified_effort_and_sampling_controls() {
        for effort in [
            None,
            Some(json!("low")),
            Some(json!("high")),
            Some(json!("max")),
            Some(json!("vendor-level")),
            Some(json!(7)),
        ] {
            let request = json!({
                "model":"glm-5.3-flash",
                "messages":[{"role":"user", "content":"hello"}],
                "temperature":0.5,
                "top_p":0.75,
                "reasoning_effort":effort,
                "top_k":null
            });
            let converted = convert(&request)
                .expect("registered profile converts")
                .expect("GLM binding matches");
            let body = serde_json::to_value(converted).expect("serialize outgoing request");
            assert_eq!(body.get("reasoning_effort"), effort.as_ref());
            assert_eq!(body["temperature"], 0.5);
            assert_eq!(body["top_p"], 0.75);
            assert!(body.get("thinking").is_none());
            assert!(body.get("top_k").is_none());
        }
    }

    #[test]
    fn rejects_unsupported_named_efforts_and_thinking_controls() {
        for (options, param) in [
            (json!({"reasoning_effort":"none"}), "reasoning_effort"),
            (json!({"reasoning_effort":"minimal"}), "reasoning_effort"),
            (json!({"reasoning_effort":"medium"}), "reasoning_effort"),
            (json!({"reasoning_effort":"xhigh"}), "reasoning_effort"),
            (
                json!({"thinking":{"type":"enabled","budget_tokens":2048}}),
                "thinking.budget_tokens",
            ),
            (
                json!({"thinking":{"future_option":true}}),
                "thinking.future_option",
            ),
            (json!({"thinking":{"type":"disabled"}}), "thinking.type"),
            (json!({"thinking":{"type":"adaptive"}}), "thinking.type"),
        ] {
            let mut value =
                json!({"model":"glm-5.3-flash", "messages":[{"role":"user", "content":"hello"}]});
            value
                .as_object_mut()
                .expect("request object")
                .extend(options.as_object().expect("options object").clone());
            let error = convert(&value).expect_err("unsupported control cannot be rewritten");
            assert!(
                matches!(error, ModelProfileError::UnsupportedCapability { param: Some(ref field), .. } if field == param),
                "{error:?}"
            );
        }
    }

    #[test]
    fn rejects_typed_top_k_from_messages() {
        let request = api::request_from_value(
            &json!({
                "model": "glm-5.3-flash",
                "max_tokens": 256,
                "messages": [{"role":"user", "content":"hello"}],
                "top_k": 40
            }),
            UnifiedSourceProtocol::Messages,
        )
        .expect("parse Messages request");
        let binding = binding(Upstream::Tokenhub);
        let error = ModelProfileRegistry::new()
            .resolve(&binding.public_model)
            .to_openai_chat_request(&request, &binding)
            .expect_err("typed top_k cannot be silently lost in Chat encoding");
        assert!(
            matches!(error, ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == "top_k")
        );
    }

    #[test]
    fn rejects_extension_only_top_k() {
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.3-flash",
                "input":"hello",
                "top_k":40
            }),
            UnifiedSourceProtocol::Responses,
        )
        .expect("parse Responses request");
        assert!(request.options.top_k.is_none());
        let binding = binding(Upstream::Tokenhub);
        let error = ModelProfileRegistry::new()
            .resolve(&binding.public_model)
            .to_openai_chat_request(&request, &binding)
            .expect_err("reject top_k even when it is not a typed field");
        assert!(
            matches!(error, ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == "top_k")
        );
    }

    #[test]
    fn rejects_explicit_top_k_from_chat() {
        let error = convert(&json!({
            "model":"glm-5.3-flash",
            "messages":[{"role":"user", "content":"hello"}],
            "top_k":0
        }))
        .expect_err("zero is still an explicit sampling control");
        assert!(
            matches!(error, ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == "top_k")
        );
    }

    #[test]
    fn delegates_foreign_bindings_to_default_conversion() {
        let request = chat_request(&json!({
            "model":"glm-5.3-flash",
            "messages":[{"role":"user", "content":"hello"}],
            "reasoning_effort":"medium"
        }));
        let mut other_deployment = binding(Upstream::Tokenhub);
        other_deployment.upstream_model = "glm-5.3-flashx".to_owned();
        let mut other_dialect = binding(Upstream::Tokenhub);
        other_dialect.dialect = Some(Dialect::OpenAiResponses);
        for binding in [
            binding(Upstream::VolcengineArk),
            other_deployment,
            other_dialect,
        ] {
            assert!(
                Glm53FlashProfile
                    .to_openai_chat_request(&request, &binding)
                    .expect("profile declines foreign binding")
                    .is_none()
            );
            let fallback = ModelProfileRegistry::new()
                .resolve(&binding.public_model)
                .to_openai_chat_request(&request, &binding)
                .expect("registry delegates to default conversion")
                .expect("default conversion produces a Chat request");
            assert_eq!(
                serde_json::to_value(fallback).expect("serialize outgoing request")["reasoning_effort"],
                "medium"
            );
        }
    }

    #[test]
    fn preserves_reasoning_history_unless_clear_thinking_is_requested() {
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.3-flash",
                "input":[
                    {"type":"reasoning", "id":"rs_1", "summary":[], "content":[{"type":"reasoning_text", "text":"private"}]},
                    {"type":"message", "role":"assistant", "content":[{"type":"reasoning_text", "text":"private"}, {"type":"output_text", "text":"previous answer"}]},
                    {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"continue"}]}
                ]
            }),
            UnifiedSourceProtocol::Responses,
        )
        .expect("parse Responses history");
        let converted = Glm53FlashProfile
            .to_openai_chat_request(&request, &binding(Upstream::Tokenhub))
            .expect("convert history")
            .expect("profile handles request");

        assert_eq!(converted.messages.len(), 3);
        assert_eq!(
            converted.messages[0].reasoning_content.as_deref(),
            Some("private")
        );
        assert_eq!(
            converted.messages[1].reasoning_content.as_deref(),
            Some("private")
        );

        let mut keep_request = request.clone();
        keep_request.options.thinking = Some(json!({"clear_thinking":false}));
        let kept = Glm53FlashProfile
            .to_openai_chat_request(&keep_request, &binding(Upstream::Tokenhub))
            .expect("convert retained history")
            .expect("profile handles request");
        assert_eq!(kept.messages.len(), 3);
        assert_eq!(
            kept.messages[0].reasoning_content.as_deref(),
            Some("private")
        );

        let clear_request = api::request_from_value(
            &json!({
                "model":"glm-5.3-flash",
                "thinking":{"type":"enabled", "clear_thinking":true},
                "input":[
                    {"type":"reasoning", "id":"rs_1", "summary":[], "content":[{"type":"reasoning_text", "text":"private"}], "encrypted_content":"opaque"},
                    {"type":"message", "role":"assistant", "content":[{"type":"reasoning_text", "text":"private"}, {"type":"output_text", "text":"previous answer"}]},
                    {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"continue"}]}
                ]
            }),
            UnifiedSourceProtocol::Responses,
        )
        .expect("parse clear-thinking history");
        let cleared = Glm53FlashProfile
            .to_openai_chat_request(&clear_request, &binding(Upstream::Tokenhub))
            .expect("convert cleared history")
            .expect("profile handles request");
        assert_eq!(cleared.messages.len(), 2);
        assert_eq!(cleared.messages[0].reasoning_content, None);
        let Content::Parts(parts) = &cleared.messages[0].content else {
            panic!("expected assistant message parts");
        };
        assert!(matches!(&parts[0], ContentPart::Text { text } if text == "previous answer"));
    }

    #[test]
    fn preserves_enabled_thinking_and_boolean_clear_flag_without_injecting_type() {
        for thinking in [
            json!({"type":"enabled"}),
            json!({"type":"enabled", "clear_thinking":false}),
            json!({"clear_thinking":true}),
        ] {
            let converted = convert(&json!({
                "model":"glm-5.3-flash",
                "messages":[{"role":"user", "content":"hello"}],
                "thinking":thinking
            }))
            .expect("convert supported thinking config")
            .expect("profile handles request");
            assert_eq!(
                serde_json::to_value(converted).expect("serialize converted request")["thinking"],
                thinking
            );
        }
    }

    #[test]
    fn rejects_invalid_clear_thinking_flag() {
        let error = convert(&json!({
            "model":"glm-5.3-flash",
            "messages":[{"role":"user", "content":"hello"}],
            "thinking":{"type":"enabled", "clear_thinking":"invalid"}
        }))
        .expect_err("clear_thinking must be a boolean");
        assert!(
            matches!(error, ModelProfileError::InvalidRequest { param: Some(param), .. } if param == "thinking.clear_thinking")
        );
    }

    #[test]
    fn preserves_glm_image_video_and_file_url_blocks() {
        for content in [
            json!({"type":"image_url", "image_url":{"url":"data:image/webp;base64,aGVsbG8="}}),
            json!({"type":"video_url", "video_url":{"url":"https://example.com/clip.webm"}}),
            json!({"type":"file_url", "file_url":{"url":"https://example.com/report.pdf"}}),
        ] {
            let request = json!({
                "model":"glm-5.3-flash",
                "messages":[{"role":"user", "content":[content]}]
            });
            let converted = convert(&request)
                .expect("convert multimodal request")
                .expect("profile handles request");
            assert!(matches!(converted.messages[0].content, Content::Parts(_)));
        }
    }

    #[test]
    fn rejects_mixed_modalities_base64_files_and_audio() {
        for value in [
            json!({
                "model":"glm-5.3-flash",
                "messages":[{"role":"user", "content":[
                    {"type":"image_url", "image_url":{"url":"https://example.com/a.png"}},
                    {"type":"video_url", "video_url":{"url":"https://example.com/a.mp4"}}
                ]}]
            }),
            json!({"model":"glm-5.3-flash", "messages":[{"role":"user", "content":[{"type":"file", "file":{"file_data":"data:application/pdf;base64,JVBERi0x", "mime_type":"application/pdf"}}]}]}),
            json!({"model":"glm-5.3-flash", "messages":[{"role":"user", "content":[{"type":"input_audio", "input_audio":{"data":"aGVsbG8=", "format":"wav"}}]}]}),
        ] {
            assert!(matches!(
                convert(&value),
                Err(ModelProfileError::InvalidRequest { .. })
                    | Err(ModelProfileError::UnsupportedCapability { .. })
            ));
        }
    }

    #[test]
    fn enforces_output_and_body_limits_but_leaves_context_to_upstream() {
        let request = json!({
            "model":"glm-5.3-flash",
            "messages":[{"role":"user", "content":"hello"}],
            "max_tokens":131_072
        });
        let converted = convert(&request)
            .expect("maximum output accepted")
            .expect("profile handles request");
        assert_eq!(converted.max_completion_tokens, Some(131_072));

        let too_many_output_tokens = json!({
            "model":"glm-5.3-flash",
            "messages":[{"role":"user", "content":"hello"}],
            "max_tokens":131_073
        });
        assert!(matches!(
            convert(&too_many_output_tokens),
            Err(ModelProfileError::InvalidRequest { .. })
        ));

        assert!(validate_request_body_size(MAX_REQUEST_BODY_BYTES).is_ok());
        assert!(matches!(
            validate_request_body_size(MAX_REQUEST_BODY_BYTES + 1),
            Err(ModelProfileError::InvalidRequest { .. })
        ));
    }
}
