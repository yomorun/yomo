//! Hy4 flash request behavior.
//!
//! Sources:
//! - <https://cloud.tencent.com/document/product/1823/132252>
//! - <https://cloud.tencent.com/document/product/1823/131208>
//! - <https://cloud.tencent.com/document/product/1823/133534>
//! - <https://cloud.tencent.com/document/product/1823/135872>
//!
//! Binding: TokenHub / Chat Completions, exact public model `hy4-flash`.
//! Reasoning effort: `high` (default) and `no_think`; other named levels
//! normalize to `high`.
//! Thinking: `enabled` or `disabled`; `adaptive` means the model default
//! (enabled) and is dropped.
//! Sampling: TokenHub silently ignores `top_k`, so it is removed before
//! forwarding; thinking-enabled requests require `n = 1`.
//! Input: text, thinking history, and image parts (PNG/JPEG/WEBP/static GIF,
//! at most 10 MB each and 600 images per request; Chat image detail is
//! `auto`/`low`/`high` — `original` is Responses-only).
//! Output: text only, capped at 65,536 tokens; request bodies capped at 100 MB.

use std::io::{self, Write};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use log::debug;
use serde_json::Value;

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{
    ReasoningEffort, ReasoningEffortLevel, UnifiedContentPart, UnifiedContentPartKind,
    UnifiedInputItem, UnifiedInputItemKind, UnifiedMediaSource, UnifiedRequest, UnifiedRole,
    UnifiedToolOutput,
};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{
    drop_adaptive_thinking, is_chat_binding, preserve_raw_thinking, to_chat_request,
    unsupported_capability,
};

const MAX_OUTPUT_TOKENS: i64 = 65_536;
const MAX_REQUEST_BODY_BYTES: usize = 100_000_000;
const MAX_IMAGES_PER_REQUEST: usize = 600;
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const NO_THINK_EFFORT: &str = "no_think";
const SUPPORTED_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/webp",
    "image/gif",
];
const SUPPORTED_IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif"];
const SUPPORTED_IMAGE_DETAILS: &[&str] = &["auto", "low", "high"];
/// Hy4 flash documents `high` and `no_think`; named levels normalize to `high`.
const SUPPORTED_EFFORTS: &[ReasoningEffortLevel] = &[ReasoningEffortLevel::High];

/// Hy4 flash profile for its exact public model name.
pub struct Hy4FlashProfile;

impl ModelProfile for Hy4FlashProfile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::Tokenhub)
            || !binding.upstream_model.eq_ignore_ascii_case("hy4-flash")
        {
            return Ok(None);
        }

        let mut normalized_request = request.clone();
        normalized_request.options.reasoning_effort = normalize_effort(&normalized_request);
        normalize_thinking(&mut normalized_request)?;
        validate_request(&normalized_request)?;

        let mut chat_request = to_chat_request(&normalized_request)?;
        chat_request.reasoning_effort = normalized_request.options.reasoning_effort.clone();
        preserve_raw_thinking(&normalized_request, &mut chat_request);
        if chat_request.extra.remove("top_k").is_some() {
            debug!("hy4-flash profile: removed ignored top_k parameter");
        }
        validate_serialized_request_size(&chat_request)?;
        Ok(Some(chat_request))
    }
}

fn normalize_effort(request: &UnifiedRequest) -> Option<ReasoningEffort> {
    let effort = request.options.reasoning_effort.as_ref()?;
    let forwarded = match effort {
        ReasoningEffort::Named(ReasoningEffortLevel::None) => {
            ReasoningEffort::Other(NO_THINK_EFFORT.to_owned())
        }
        ReasoningEffort::Named(level) if SUPPORTED_EFFORTS.contains(level) => effort.clone(),
        ReasoningEffort::Named(_) => ReasoningEffort::Named(ReasoningEffortLevel::High),
        ReasoningEffort::Other(_) | ReasoningEffort::Numeric(_) => effort.clone(),
    };
    if &forwarded != effort {
        debug!(
            "reasoning_effort normalized for model `{}`: {effort:?} -> {forwarded:?}",
            request.model
        );
    }
    Some(forwarded)
}

fn normalize_thinking(request: &mut UnifiedRequest) -> Result<(), ModelProfileError> {
    // Adaptive means "let the provider decide", which is the Hy4 default
    // (thinking enabled); the control has no separate wire representation.
    drop_adaptive_thinking(request);

    let Some(thinking) = &request.options.thinking else {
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
    if !matches!(mode, "enabled" | "disabled") {
        return Err(unsupported_capability(
            format!("hy4-flash does not support thinking.type `{mode}`"),
            "thinking.type",
        ));
    }
    if let Some(budget) = fields.get("budget_tokens")
        && !budget.as_i64().is_some_and(|budget| budget > 0)
    {
        return Err(ModelProfileError::InvalidRequest {
            message: "thinking.budget_tokens must be a positive integer".to_owned(),
            param: Some("thinking.budget_tokens".to_owned()),
        });
    }
    Ok(())
}

fn validate_request(request: &UnifiedRequest) -> Result<(), ModelProfileError> {
    if let Some(max_output_tokens) = request.options.max_output_tokens
        && max_output_tokens > MAX_OUTPUT_TOKENS
    {
        return Err(ModelProfileError::InvalidRequest {
            message: format!(
                "hy4-flash supports at most {MAX_OUTPUT_TOKENS} output tokens; requested {max_output_tokens}"
            ),
            param: Some("max_output_tokens".to_owned()),
        });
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
            "hy4-flash only supports text output",
            "modalities",
        ));
    }

    // Hy4 flash enables thinking by default; `disabled` is the only mode that
    // permits multiple candidates.
    let thinking_disabled = request
        .options
        .thinking
        .as_ref()
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        == Some("disabled");
    if !thinking_disabled && request.options.n.is_some_and(|n| n > 1) {
        return Err(ModelProfileError::InvalidRequest {
            message: "hy4-flash requires n = 1 when thinking is enabled".to_owned(),
            param: Some("n".to_owned()),
        });
    }

    let mut media = MediaValidation::default();
    if let Some(instructions) = &request.instructions {
        validate_items(instructions, &mut media)?;
    }
    validate_items(&request.input, &mut media)
}

#[derive(Default)]
struct MediaValidation {
    images: usize,
}

fn validate_items(
    items: &[UnifiedInputItem],
    media: &mut MediaValidation,
) -> Result<(), ModelProfileError> {
    for item in items {
        match &item.kind {
            UnifiedInputItemKind::Message { role, content, .. } => {
                validate_content_parts(content, media, *role == UnifiedRole::Assistant)?;
            }
            UnifiedInputItemKind::FunctionCallOutput {
                output: UnifiedToolOutput::Content(content),
                ..
            } => validate_content_parts(content, media, false)?,
            _ => {}
        }
    }
    Ok(())
}

fn validate_content_parts(
    parts: &[UnifiedContentPart],
    media: &mut MediaValidation,
    skip_assistant_reasoning: bool,
) -> Result<(), ModelProfileError> {
    for part in parts {
        match &part.kind {
            UnifiedContentPartKind::Text { .. } | UnifiedContentPartKind::Refusal { .. } => {}
            UnifiedContentPartKind::Thinking { .. } if skip_assistant_reasoning => {}
            UnifiedContentPartKind::Thinking { .. } => {}
            UnifiedContentPartKind::RedactedThinking { .. } => {
                return Err(ModelProfileError::UnsupportedConversion {
                    message: "provider-specific redacted thinking cannot be converted to hy4-flash"
                        .to_owned(),
                    param: Some("messages".to_owned()),
                });
            }
            UnifiedContentPartKind::Image { source, detail, .. } => {
                media.images = media.images.saturating_add(1);
                if media.images > MAX_IMAGES_PER_REQUEST {
                    return Err(ModelProfileError::InvalidRequest {
                        message: format!(
                            "hy4-flash accepts at most {MAX_IMAGES_PER_REQUEST} images per request"
                        ),
                        param: Some("messages".to_owned()),
                    });
                }
                if let Some(detail) = detail
                    && !SUPPORTED_IMAGE_DETAILS
                        .iter()
                        .any(|supported| supported.eq_ignore_ascii_case(detail))
                {
                    return Err(unsupported_capability(
                        format!("hy4-flash does not support image detail `{detail}`"),
                        "messages",
                    ));
                }
                validate_image_source(source)?;
            }
            UnifiedContentPartKind::File { .. }
            | UnifiedContentPartKind::Document { .. }
            | UnifiedContentPartKind::Audio { .. }
            | UnifiedContentPartKind::Other { .. } => {
                return Err(unsupported_capability(
                    "hy4-flash only supports text, thinking, and image inputs",
                    "messages",
                ));
            }
        }
    }
    Ok(())
}

fn validate_image_source(source: &UnifiedMediaSource) -> Result<(), ModelProfileError> {
    if let Some(mime) = media_mime(source) {
        if SUPPORTED_IMAGE_MIMES.contains(&mime.as_str()) {
            validate_image_size(source)?;
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("hy4-flash does not support image MIME type `{mime}`"),
            "messages",
        ));
    }

    if let Some(extension) = media_extension(source) {
        if SUPPORTED_IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            validate_image_size(source)?;
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("hy4-flash does not support image extension `.{extension}`"),
            "messages",
        ));
    }

    if matches!(source, UnifiedMediaSource::FileId { .. }) {
        return Err(unsupported_capability(
            "hy4-flash image inputs require an image URL or inline image data",
            "messages",
        ));
    }
    validate_image_size(source)
}

fn validate_image_size(source: &UnifiedMediaSource) -> Result<(), ModelProfileError> {
    let Some(encoded) = media_base64_data(source) else {
        return Ok(());
    };
    let bytes =
        BASE64_STANDARD
            .decode(encoded)
            .map_err(|error| ModelProfileError::InvalidRequest {
                message: format!("invalid base64 image data: {error}"),
                param: Some("messages".to_owned()),
            })?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ModelProfileError::InvalidRequest {
            message: format!(
                "hy4-flash image inputs are limited to 10 MB ({} bytes)",
                bytes.len()
            ),
            param: Some("messages".to_owned()),
        });
    }
    Ok(())
}

fn media_base64_data(source: &UnifiedMediaSource) -> Option<&str> {
    match source {
        UnifiedMediaSource::Base64 { data, .. } => Some(data),
        UnifiedMediaSource::DataUrl { url } => url.split_once(',').map(|(_, data)| data),
        UnifiedMediaSource::Url { .. } | UnifiedMediaSource::FileId { .. } => None,
    }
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

fn media_extension(source: &UnifiedMediaSource) -> Option<String> {
    match source {
        UnifiedMediaSource::Url { url } => path_extension(url),
        UnifiedMediaSource::DataUrl { .. }
        | UnifiedMediaSource::Base64 { .. }
        | UnifiedMediaSource::FileId { .. } => None,
    }
}

fn path_extension(value: &str) -> Option<String> {
    let path = value.split(['?', '#']).next()?;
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
        message: format!("serialize hy4-flash request for size validation: {error}"),
    })?;
    validate_request_body_size(counter.bytes)
}

fn validate_request_body_size(size: usize) -> Result<(), ModelProfileError> {
    if size > MAX_REQUEST_BODY_BYTES {
        return Err(ModelProfileError::InvalidRequest {
            message: format!(
                "hy4-flash request body exceeds the 100 MB limit ({} bytes)",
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

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use serde_json::json;

    use crate::api;
    use crate::dialects::Dialect;
    use crate::models::{ModelProfile, ModelProfileError, ModelProfileRegistry};
    use crate::provider::{ReasoningEffortLevel, UnifiedSourceProtocol};
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;

    use super::{
        Hy4FlashProfile, MAX_IMAGE_BYTES, MAX_IMAGES_PER_REQUEST, MAX_OUTPUT_TOKENS,
        MAX_REQUEST_BODY_BYTES, SUPPORTED_EFFORTS, validate_request_body_size,
    };

    fn binding(upstream: Upstream, upstream_model: &str, dialect: Dialect) -> ModelBinding {
        ModelBinding {
            public_model: "hy4-flash".to_owned(),
            model: "hy4-flash".to_owned(),
            provider: "qcloud.cn".to_owned(),
            upstream,
            upstream_model: upstream_model.to_owned(),
            dialect: Some(dialect),
            label: "qcloud.cn.hy4-flash".to_owned(),
        }
    }

    fn chat_request(body: serde_json::Value) -> crate::provider::UnifiedRequest {
        api::request_from_value(&body, UnifiedSourceProtocol::ChatCompletions)
            .expect("parse Chat request")
    }

    fn converted_effort(input: &str) -> Option<String> {
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": input
        }));
        let converted = Hy4FlashProfile
            .to_openai_chat_request(
                &request,
                &binding(
                    Upstream::Tokenhub,
                    "hy4-flash",
                    Dialect::OpenAiChatCompletions,
                ),
            )
            .expect("convert request")
            .expect("profile handles Chat");
        converted
            .reasoning_effort
            .as_ref()
            .and_then(|effort| effort.as_str())
            .map(str::to_owned)
    }

    #[test]
    fn register_hy4_flash_for_chat_binding() {
        let registry = ModelProfileRegistry::new();
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}]
        }));
        let converted = registry
            .resolve("hy4-flash")
            .to_openai_chat_request(
                &request,
                &binding(
                    Upstream::Tokenhub,
                    "hy4-flash",
                    Dialect::OpenAiChatCompletions,
                ),
            )
            .expect("convert registered request")
            .expect("registered profile handles Chat");
        assert_eq!(converted.model, "hy4-flash");
    }

    #[test]
    fn normalizes_documented_reasoning_effort_levels() {
        for (input, expected) in [
            ("high", "high"),
            ("low", "high"),
            ("medium", "high"),
            ("max", "high"),
            ("none", "no_think"),
            ("no_think", "no_think"),
            ("vendor-specific", "vendor-specific"),
        ] {
            assert_eq!(
                converted_effort(input).as_deref(),
                Some(expected),
                "reasoning_effort={input}"
            );
        }

        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}]
        }));
        let converted = Hy4FlashProfile
            .to_openai_chat_request(
                &request,
                &binding(
                    Upstream::Tokenhub,
                    "hy4-flash",
                    Dialect::OpenAiChatCompletions,
                ),
            )
            .expect("convert request")
            .expect("profile handles Chat");
        assert!(converted.reasoning_effort.is_none());
    }

    #[test]
    fn accepts_enabled_and_disabled_thinking_and_drops_adaptive() {
        for (mode, expected) in [
            ("enabled", Some("enabled")),
            ("disabled", Some("disabled")),
            ("adaptive", None),
        ] {
            let request = chat_request(json!({
                "model": "hy4-flash",
                "messages": [{"role": "user", "content": "hello"}],
                "thinking": {"type": mode}
            }));
            let converted = Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions,
                    ),
                )
                .expect("convert request")
                .expect("profile handles Chat");
            let kind = converted
                .extra
                .get("thinking")
                .and_then(|thinking| thinking.get("type"))
                .and_then(serde_json::Value::as_str);
            assert_eq!(kind, expected, "thinking.type={mode}");
        }
    }

    #[test]
    fn rejects_unknown_thinking_modes_and_invalid_budgets() {
        for thinking in [
            json!({"type": "always"}),
            json!({"type": "enabled", "budget_tokens": 0}),
            json!({"type": "enabled", "budget_tokens": "8192"}),
        ] {
            let request = chat_request(json!({
                "model": "hy4-flash",
                "messages": [{"role": "user", "content": "hello"}],
                "thinking": thinking
            }));
            let error = Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions,
                    ),
                )
                .expect_err("invalid thinking must fail");
            assert!(
                matches!(
                    error,
                    ModelProfileError::UnsupportedCapability { .. }
                        | ModelProfileError::InvalidRequest { .. }
                ),
                "unexpected error: {error:?}"
            );
        }
    }

    #[test]
    fn requires_single_candidate_when_thinking_is_enabled() {
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "n": 2
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_err(),
            "thinking defaults to enabled, so n > 1 is rejected"
        );

        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "enabled"},
            "n": 2
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_err()
        );

        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "disabled"},
            "n": 2
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_ok()
        );
    }

    #[test]
    fn enforces_output_and_body_limits() {
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": MAX_OUTPUT_TOKENS + 1
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_err()
        );

        assert!(validate_request_body_size(MAX_REQUEST_BODY_BYTES + 1).is_err());
        assert!(validate_request_body_size(MAX_REQUEST_BODY_BYTES).is_ok());
    }

    #[test]
    fn accepts_supported_image_sources_and_detail() {
        let png = BASE64_STANDARD.encode([0_u8; 16]);
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{png}"), "detail": "high"}},
                    {"type": "text", "text": "describe"}
                ]
            }]
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_ok()
        );

        for url in [
            "https://example.com/image.jpg",
            "https://example.com/image.webp?version=1",
            "https://example.com/image.gif#fragment",
        ] {
            let request = chat_request(json!({
                "model": "hy4-flash",
                "messages": [{
                    "role": "user",
                    "content": [{"type": "image_url", "image_url": {"url": url}}]
                }]
            }));
            assert!(
                Hy4FlashProfile
                    .to_openai_chat_request(
                        &request,
                        &binding(
                            Upstream::Tokenhub,
                            "hy4-flash",
                            Dialect::OpenAiChatCompletions
                        ),
                    )
                    .is_ok(),
                "image URL {url}"
            );
        }
    }

    #[test]
    fn rejects_unsupported_image_mime_size_detail_and_count() {
        let oversized = BASE64_STANDARD.encode(vec![0_u8; MAX_IMAGE_BYTES + 1]);
        for url in [
            format!(
                "data:image/svg+xml;base64,{}",
                BASE64_STANDARD.encode("<svg/>")
            ),
            format!("data:image/png;base64,{oversized}"),
        ] {
            let request = chat_request(json!({
                "model": "hy4-flash",
                "messages": [{
                    "role": "user",
                    "content": [{"type": "image_url", "image_url": {"url": url}}]
                }]
            }));
            assert!(
                Hy4FlashProfile
                    .to_openai_chat_request(
                        &request,
                        &binding(
                            Upstream::Tokenhub,
                            "hy4-flash",
                            Dialect::OpenAiChatCompletions
                        ),
                    )
                    .is_err()
            );
        }

        for detail in ["huge", "original"] {
            let request = chat_request(json!({
                "model": "hy4-flash",
                "messages": [{
                    "role": "user",
                    "content": [{"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": detail}}]
                }]
            }));
            assert!(
                Hy4FlashProfile
                    .to_openai_chat_request(
                        &request,
                        &binding(
                            Upstream::Tokenhub,
                            "hy4-flash",
                            Dialect::OpenAiChatCompletions
                        ),
                    )
                    .is_err(),
                "detail={detail}"
            );
        }

        let content = (0..=MAX_IMAGES_PER_REQUEST)
            .map(|index| {
                json!({
                    "type": "image_url",
                    "image_url": {"url": format!("https://example.com/{index}.png")}
                })
            })
            .collect::<Vec<_>>();
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": content}]
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_err()
        );
    }

    #[test]
    fn rejects_non_image_inputs_and_non_text_output() {
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{
                "role": "user",
                "content": [{"type": "file_url", "file_url": {"url": "https://example.com/a.pdf"}}]
            }]
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_err()
        );

        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "modalities": ["audio"]
        }));
        assert!(
            Hy4FlashProfile
                .to_openai_chat_request(
                    &request,
                    &binding(
                        Upstream::Tokenhub,
                        "hy4-flash",
                        Dialect::OpenAiChatCompletions
                    ),
                )
                .is_err()
        );
    }

    #[test]
    fn preserves_preserved_thinking_and_reasoning_history() {
        let request = chat_request(json!({
            "model": "hy4-flash",
            "preserved_thinking": true,
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi", "reasoning_content": "previous reasoning"}
            ]
        }));
        let converted = Hy4FlashProfile
            .to_openai_chat_request(
                &request,
                &binding(
                    Upstream::Tokenhub,
                    "hy4-flash",
                    Dialect::OpenAiChatCompletions,
                ),
            )
            .expect("convert request")
            .expect("profile handles Chat");
        assert_eq!(
            converted.extra.get("preserved_thinking"),
            Some(&json!(true))
        );
        assert_eq!(
            converted.messages[1].reasoning_content.as_deref(),
            Some("previous reasoning")
        );
    }

    #[test]
    fn removes_ignored_top_k() {
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "top_k": 32
        }));
        let converted = Hy4FlashProfile
            .to_openai_chat_request(
                &request,
                &binding(
                    Upstream::Tokenhub,
                    "hy4-flash",
                    Dialect::OpenAiChatCompletions,
                ),
            )
            .expect("convert request")
            .expect("profile handles Chat");
        assert!(!converted.extra.contains_key("top_k"));
    }

    #[test]
    fn ignores_foreign_bindings() {
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}]
        }));
        for binding in [
            binding(
                Upstream::VolcengineArk,
                "hy4-flash",
                Dialect::OpenAiChatCompletions,
            ),
            binding(Upstream::Tokenhub, "hy4", Dialect::OpenAiChatCompletions),
            binding(Upstream::Tokenhub, "hy4-flash", Dialect::OpenAiResponses),
        ] {
            assert!(
                Hy4FlashProfile
                    .to_openai_chat_request(&request, &binding)
                    .expect("foreign binding conversion")
                    .is_none()
            );
        }
        assert_eq!(SUPPORTED_EFFORTS, &[ReasoningEffortLevel::High]);
    }
}
