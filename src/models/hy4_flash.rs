//! Hy4 flash request behavior.
//!
//! Sources:
//! - <https://cloud.tencent.com/document/product/1823/132252>
//! - <https://cloud.tencent.com/document/product/1823/131208>
//! - <https://cloud.tencent.com/document/product/1823/133534>
//! - <https://cloud.tencent.com/document/product/1823/135872>
//!
//! Binding: TokenHub / Chat Completions deployment `hy4-flash`. Yomo registers
//! this profile under the public model `hy4-flash`; aliases can register the
//! same profile for that deployment.
//! Reasoning effort: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, and
//! `max` are accepted by the upstream; `none` is sent as `no_think`.
//! Thinking: `enabled` or `disabled`; bare `adaptive` means the model default
//! (enabled) and is omitted. Adaptive thinking with extra controls, conflicting
//! effort and thinking modes, and token budgets for disabled thinking are rejected.
//! Sampling: TokenHub silently ignores `top_k`, so it is removed before
//! forwarding; thinking-enabled requests require `n = 1`.
//! Input: text, thinking history, and image parts (PNG/JPEG/WEBP/static GIF,
//! at most 10 MB each and 600 images per request; Chat image detail is
//! `auto`/`low`/`high` — `original` is Responses-only).
//! Output: text only; the output-token cap is enforced by TokenHub (its docs
//! state 64k while the live API accepts more), request bodies capped at 100 MB.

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
    unsupported_capability, validate_named_effort,
};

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
// `none` and the native `no_think` spelling both disable reasoning.
const SUPPORTED_EFFORTS: &[ReasoningEffortLevel] = &[
    ReasoningEffortLevel::None,
    ReasoningEffortLevel::Minimal,
    ReasoningEffortLevel::Low,
    ReasoningEffortLevel::Medium,
    ReasoningEffortLevel::High,
    ReasoningEffortLevel::XHigh,
    ReasoningEffortLevel::Max,
];

/// Request profile for the `hy4-flash` TokenHub Chat Completions deployment.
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

        let display_model = binding.public_model.as_str();
        validate_named_effort(
            request.options.reasoning_effort.as_ref(),
            SUPPORTED_EFFORTS,
            display_model,
        )?;
        if let Some(ReasoningEffort::Other(effort)) = request.options.reasoning_effort.as_ref()
            && effort != NO_THINK_EFFORT
        {
            return Err(unsupported_capability(
                format!(
                    "{display_model} does not support reasoning_effort `{effort}`; supported levels: none, minimal, low, medium, high, xhigh, max"
                ),
                "reasoning_effort",
            ));
        }
        if let Some(fields) = request.options.thinking.as_ref().and_then(Value::as_object)
            && fields.get("type").and_then(Value::as_str) == Some("adaptive")
            && fields.len() > 1
        {
            return Err(unsupported_capability(
                format!("{display_model} cannot represent extra controls with adaptive thinking"),
                "thinking",
            ));
        }

        let mut request = request.clone();
        drop_adaptive_thinking(&mut request);
        validate_thinking(&request, display_model)?;
        validate_request(&request, display_model)?;

        let mut chat_request = to_chat_request(&request)?;
        chat_request.reasoning_effort = match request.options.reasoning_effort.take() {
            Some(effort) if effort.is_none() => Some(ReasoningEffort::from(NO_THINK_EFFORT)),
            effort => effort,
        };
        preserve_raw_thinking(&request, &mut chat_request);
        // The default Chat mapper can restore top_k from the original extensions.
        if chat_request.extra.remove("top_k").is_some() || request.options.top_k.is_some() {
            debug!("hy4-flash profile: removed ignored top_k parameter");
        }
        validate_serialized_request_size(&chat_request, display_model)?;
        Ok(Some(chat_request))
    }
}

fn validate_thinking(
    request: &UnifiedRequest,
    display_model: &str,
) -> Result<(), ModelProfileError> {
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
            format!("{display_model} does not support thinking.type `{mode}`"),
            "thinking.type",
        ));
    }
    if let Some(effort) = &request.options.reasoning_effort
        && (mode == "disabled") != effort_disables_thinking(effort)
    {
        return Err(ModelProfileError::InvalidRequest {
            message: format!(
                "reasoning_effort conflicts with thinking.type `{mode}` for {display_model}"
            ),
            param: Some("reasoning_effort".to_owned()),
        });
    }
    if let Some(budget) = fields.get("budget_tokens") {
        if mode == "disabled" {
            return Err(unsupported_capability(
                format!(
                    "{display_model} does not support a thinking budget when thinking is disabled"
                ),
                "thinking.budget_tokens",
            ));
        }
        if !budget.as_i64().is_some_and(|budget| budget > 0) {
            return Err(ModelProfileError::InvalidRequest {
                message: "thinking.budget_tokens must be a positive integer".to_owned(),
                param: Some("thinking.budget_tokens".to_owned()),
            });
        }
    }
    Ok(())
}

fn effort_disables_thinking(effort: &ReasoningEffort) -> bool {
    effort.is_none() || effort.as_str() == Some(NO_THINK_EFFORT)
}

fn validate_request(
    request: &UnifiedRequest,
    display_model: &str,
) -> Result<(), ModelProfileError> {
    // Output-token limits are enforced by TokenHub, which accepts values above
    // its documented 64k and truncates server-side, so rejecting them locally
    // would fail requests the upstream serves.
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
            format!("{display_model} only supports text output"),
            "modalities",
        ));
    }

    // Hy4 Flash enables thinking by default. Either supported disabling
    // control permits multiple candidates.
    let thinking_disabled = request
        .options
        .thinking
        .as_ref()
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        == Some("disabled")
        || request
            .options
            .reasoning_effort
            .as_ref()
            .is_some_and(effort_disables_thinking);
    if !thinking_disabled && request.options.n.is_some_and(|n| n > 1) {
        return Err(ModelProfileError::InvalidRequest {
            message: format!("{display_model} requires n = 1 when thinking is enabled"),
            param: Some("n".to_owned()),
        });
    }

    let mut media = MediaValidation::default();
    if let Some(instructions) = &request.instructions {
        validate_items(instructions, &mut media, display_model)?;
    }
    validate_items(&request.input, &mut media, display_model)
}

#[derive(Default)]
struct MediaValidation {
    images: usize,
}

fn validate_items(
    items: &[UnifiedInputItem],
    media: &mut MediaValidation,
    display_model: &str,
) -> Result<(), ModelProfileError> {
    for item in items {
        match &item.kind {
            UnifiedInputItemKind::Message { role, content, .. } => {
                validate_content_parts(
                    content,
                    media,
                    *role == UnifiedRole::Assistant,
                    display_model,
                )?;
            }
            UnifiedInputItemKind::FunctionCallOutput {
                output: UnifiedToolOutput::Content(content),
                ..
            } => validate_content_parts(content, media, false, display_model)?,
            _ => {}
        }
    }
    Ok(())
}

fn validate_content_parts(
    parts: &[UnifiedContentPart],
    media: &mut MediaValidation,
    skip_assistant_reasoning: bool,
    display_model: &str,
) -> Result<(), ModelProfileError> {
    for part in parts {
        match &part.kind {
            UnifiedContentPartKind::Text { .. } | UnifiedContentPartKind::Refusal { .. } => {}
            UnifiedContentPartKind::Thinking { .. } if skip_assistant_reasoning => {}
            UnifiedContentPartKind::Thinking { .. } => {}
            UnifiedContentPartKind::RedactedThinking { .. } => {
                return Err(ModelProfileError::UnsupportedConversion {
                    message: format!(
                        "provider-specific redacted thinking cannot be converted to {display_model}"
                    ),
                    param: Some("messages".to_owned()),
                });
            }
            UnifiedContentPartKind::Image { source, detail, .. } => {
                media.images = media.images.saturating_add(1);
                if media.images > MAX_IMAGES_PER_REQUEST {
                    return Err(ModelProfileError::InvalidRequest {
                        message: format!(
                            "{display_model} accepts at most {MAX_IMAGES_PER_REQUEST} images per request"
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
                        format!("{display_model} does not support image detail `{detail}`"),
                        "messages",
                    ));
                }
                validate_image_source(source, display_model)?;
            }
            UnifiedContentPartKind::File { .. }
            | UnifiedContentPartKind::Document { .. }
            | UnifiedContentPartKind::Audio { .. }
            | UnifiedContentPartKind::Other { .. } => {
                return Err(unsupported_capability(
                    format!("{display_model} only supports text, thinking, and image inputs"),
                    "messages",
                ));
            }
        }
    }
    Ok(())
}

fn validate_image_source(
    source: &UnifiedMediaSource,
    display_model: &str,
) -> Result<(), ModelProfileError> {
    if let Some(mime) = media_mime(source) {
        if SUPPORTED_IMAGE_MIMES.contains(&mime.as_str()) {
            validate_image_size(source, display_model)?;
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("{display_model} does not support image MIME type `{mime}`"),
            "messages",
        ));
    }

    if let Some(extension) = media_extension(source) {
        if SUPPORTED_IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            validate_image_size(source, display_model)?;
            return Ok(());
        }
        return Err(unsupported_capability(
            format!("{display_model} does not support image extension `.{extension}`"),
            "messages",
        ));
    }

    if matches!(source, UnifiedMediaSource::FileId { .. }) {
        return Err(unsupported_capability(
            format!("{display_model} image inputs require an image URL or inline image data"),
            "messages",
        ));
    }
    validate_image_size(source, display_model)
}

fn validate_image_size(
    source: &UnifiedMediaSource,
    display_model: &str,
) -> Result<(), ModelProfileError> {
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
                "{display_model} image inputs are limited to 10 MB ({} bytes)",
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
    display_model: &str,
) -> Result<(), ModelProfileError> {
    let mut counter = JsonByteCounter::default();
    serde_json::to_writer(&mut counter, request).map_err(|error| ModelProfileError::Internal {
        message: format!("serialize hy4-flash request for size validation: {error}"),
    })?;
    validate_request_body_size(counter.bytes, display_model)
}

fn validate_request_body_size(size: usize, display_model: &str) -> Result<(), ModelProfileError> {
    if size > MAX_REQUEST_BODY_BYTES {
        return Err(ModelProfileError::InvalidRequest {
            message: format!(
                "{display_model} request body exceeds the 100 MB limit ({} bytes)",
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
    use crate::provider::UnifiedSourceProtocol;
    use crate::serve_config::ModelBinding;
    use crate::upstreams::{Upstream, tokenhub::encode_chat_reasoning};

    use super::{
        Hy4FlashProfile, MAX_IMAGE_BYTES, MAX_IMAGES_PER_REQUEST, MAX_REQUEST_BODY_BYTES,
        validate_request_body_size,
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
    fn forwards_large_output_limits_and_enforces_body_limit() {
        // TokenHub accepts output limits above its documented 64k and truncates
        // server-side, so the profile forwards them instead of rejecting.
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 128_000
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
        assert_eq!(converted.max_completion_tokens, Some(128_000));

        assert!(validate_request_body_size(MAX_REQUEST_BODY_BYTES + 1, "hy4-flash").is_err());
        assert!(validate_request_body_size(MAX_REQUEST_BODY_BYTES, "hy4-flash").is_ok());
    }

    #[test]
    fn error_messages_name_the_public_model_for_aliases() {
        let mut alias_binding = binding(
            Upstream::Tokenhub,
            "hy4-flash",
            Dialect::OpenAiChatCompletions,
        );
        alias_binding.public_model = "viv-fast".to_owned();
        alias_binding.model = "viv-fast".to_owned();

        let request = chat_request(json!({
            "model": "viv-fast",
            "messages": [{"role": "user", "content": "hello"}],
            "n": 2
        }));
        let error = Hy4FlashProfile
            .to_openai_chat_request(&request, &alias_binding)
            .expect_err("multiple candidates with thinking enabled are rejected");
        assert_eq!(
            error,
            ModelProfileError::InvalidRequest {
                message: "viv-fast requires n = 1 when thinking is enabled".to_owned(),
                param: Some("n".to_owned()),
            }
        );

        let request = chat_request(json!({
            "model": "viv-fast",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "auto"},
            "n": 2
        }));
        let error = Hy4FlashProfile
            .to_openai_chat_request(&request, &alias_binding)
            .expect_err("unsupported thinking mode is rejected");
        assert_eq!(
            error,
            ModelProfileError::UnsupportedCapability {
                message: "viv-fast does not support thinking.type `auto`".to_owned(),
                param: Some("thinking.type".to_owned()),
            }
        );

        assert!(
            validate_request_body_size(MAX_REQUEST_BODY_BYTES + 1, "viv-fast")
                .expect_err("over-limit body is rejected")
                .to_string()
                .starts_with("viv-fast ")
        );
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
    fn rejects_unrecognized_efforts_and_names_the_public_alias() {
        let mut binding = binding(
            Upstream::Tokenhub,
            "hy4-flash",
            Dialect::OpenAiChatCompletions,
        );
        binding.public_model = "public-alias".to_owned();
        let effort = "not-a-real-effort";
        let request = chat_request(json!({
            "model": "public-alias",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": effort
        }));
        let error = Hy4FlashProfile
            .to_openai_chat_request(&request, &binding)
            .expect_err("unsupported effort must not be replaced");
        assert_eq!(
            error,
            ModelProfileError::UnsupportedCapability {
                message: format!(
                    "public-alias does not support reasoning_effort `{effort}`; supported levels: none, minimal, low, medium, high, xhigh, max"
                ),
                param: Some("reasoning_effort".to_owned()),
            }
        );
    }

    #[test]
    fn registered_profile_preserves_effective_chat_controls() {
        let profile = ModelProfileRegistry::new().resolve("hy4-flash");
        let binding = binding(
            Upstream::Tokenhub,
            "hy4-flash",
            Dialect::OpenAiChatCompletions,
        );
        for (input, expected) in [
            (None, None),
            (Some(json!("minimal")), Some(json!("minimal"))),
            (Some(json!("low")), Some(json!("low"))),
            (Some(json!("high")), Some(json!("high"))),
            (Some(json!("medium")), Some(json!("medium"))),
            (Some(json!("xhigh")), Some(json!("xhigh"))),
            (Some(json!("max")), Some(json!("max"))),
            (Some(json!("none")), Some(json!("no_think"))),
            (Some(json!("no_think")), Some(json!("no_think"))),
            (Some(json!(7)), Some(json!(7))),
        ] {
            let request = chat_request(json!({
                "model": "hy4-flash",
                "messages": [{"role": "user", "content": "hello"}],
                "reasoning_effort": input,
                "thinking": {"type": "adaptive"},
                "temperature": 0.5,
                "top_k": 32,
                "provider_flag": true
            }));
            let converted = profile
                .to_openai_chat_request(&request, &binding)
                .expect("registered profile converts")
                .expect("Hy4 binding matches");
            let body = serde_json::to_value(converted).expect("serialize outgoing request");
            assert_eq!(body.get("reasoning_effort"), expected.as_ref());
            assert!(
                !body
                    .as_object()
                    .expect("request object")
                    .contains_key("top_k")
            );
            assert!(body.get("thinking").is_none());
            assert_eq!(body["temperature"], 0.5);
            assert_eq!(body["provider_flag"], true);
        }
    }

    #[test]
    fn rejects_hy4_controls_that_would_conflict_or_be_discarded() {
        let binding = binding(
            Upstream::Tokenhub,
            "hy4-flash",
            Dialect::OpenAiChatCompletions,
        );
        let profile = ModelProfileRegistry::new().resolve(&binding.public_model);
        for (mode, effort, budget, param) in [
            ("disabled", json!("high"), None, "reasoning_effort"),
            ("disabled", json!("vendor"), None, "reasoning_effort"),
            ("disabled", json!(7), None, "reasoning_effort"),
            ("enabled", json!("none"), None, "reasoning_effort"),
            ("enabled", json!("no_think"), None, "reasoning_effort"),
            (
                "disabled",
                json!(null),
                Some(2048),
                "thinking.budget_tokens",
            ),
        ] {
            let mut thinking = json!({"type": mode});
            if let Some(budget) = budget {
                thinking["budget_tokens"] = json!(budget);
            }
            let request = chat_request(json!({
                "model":"hy4-flash",
                "messages":[{"role":"user", "content":"hello"}],
                "thinking":thinking,
                "reasoning_effort":effort
            }));
            let error = profile
                .to_openai_chat_request(&request, &binding)
                .expect_err("conflicting controls must not be silently discarded");
            assert!(
                matches!(&error, ModelProfileError::UnsupportedCapability { param: Some(field), .. }
                    | ModelProfileError::InvalidRequest { param: Some(field), .. } if field == param),
                "{error:?}"
            );
        }
    }

    #[test]
    fn preserves_disabled_thinking_with_either_effort_spelling() {
        let binding = binding(
            Upstream::Tokenhub,
            "hy4-flash",
            Dialect::OpenAiChatCompletions,
        );
        let profile = ModelProfileRegistry::new().resolve(&binding.public_model);
        for effort in ["none", "no_think"] {
            for thinking in [None, Some(json!({"type":"disabled"}))] {
                let request = chat_request(json!({
                    "model":"hy4-flash",
                    "messages":[{"role":"user", "content":"hello"}],
                    "thinking":thinking,
                    "reasoning_effort":effort,
                    "n":2
                }));
                let mut converted = profile
                    .to_openai_chat_request(&request, &binding)
                    .expect("disabled thinking permits multiple candidates")
                    .expect("profile handles binding");
                converted.normalize_reasoning_compat_fields();
                let mut body = serde_json::to_value(converted).expect("serialize outgoing request");
                encode_chat_reasoning(&mut body);
                assert_eq!(body.get("thinking"), thinking.as_ref());
                let expected_effort = thinking.is_none().then(|| json!("no_think"));
                assert_eq!(body.get("reasoning_effort"), expected_effort.as_ref());
                assert_eq!(body["n"], 2);
            }
        }
    }

    #[test]
    fn rejects_adaptive_thinking_with_extra_controls() {
        let binding = binding(
            Upstream::Tokenhub,
            "hy4-flash",
            Dialect::OpenAiChatCompletions,
        );
        let request = chat_request(json!({
            "model": "hy4-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "adaptive", "budget_tokens": 2048}
        }));
        let error = ModelProfileRegistry::new()
            .resolve(&binding.public_model)
            .to_openai_chat_request(&request, &binding)
            .expect_err("budget cannot be preserved in adaptive mode");
        assert!(
            matches!(error, ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == "thinking")
        );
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
    }
}
