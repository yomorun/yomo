//! GLM-5.3 request behavior.
//!
//! Sources:
//! - <https://docs.bigmodel.cn/cn/guide/models/text/glm-5.3>
//! - <https://ark.volcengine.com/region:cn-beijing/docs/chat-api>
//!
//! Binding: Volcengine Ark / Chat Completions deployment `glm-5-3-260814`.
//! Reasoning effort: low, high, max; other standard levels are rejected.
//! Thinking: always on; only `enabled` is accepted.
//! Sampling: explicit top-k is rejected. Image and inline file input are supported; output is text-only.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{
    ReasoningEffortLevel, UnifiedContentPart, UnifiedContentPartKind, UnifiedInputItemKind,
    UnifiedRequest, UnifiedToolOutput,
};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{
    is_chat_binding, preserve_raw_thinking, reject_top_k, to_chat_request, unsupported_capability,
    validate_named_effort, validate_thinking_modes,
};

/// GLM-5.3 documents `low`, `high`, and `max` reasoning effort.
const SUPPORTED_EFFORTS: &[ReasoningEffortLevel] = &[
    ReasoningEffortLevel::Low,
    ReasoningEffortLevel::High,
    ReasoningEffortLevel::Max,
];

fn has_unsupported_non_text_content(request: &UnifiedRequest) -> bool {
    let has_unsupported_part = |parts: &[UnifiedContentPart]| {
        parts.iter().any(|part| {
            !matches!(
                &part.kind,
                UnifiedContentPartKind::Text { .. }
                    | UnifiedContentPartKind::Refusal { .. }
                    | UnifiedContentPartKind::Thinking { .. }
                    | UnifiedContentPartKind::RedactedThinking { .. }
                    | UnifiedContentPartKind::Image { .. }
                    | UnifiedContentPartKind::File { .. }
            )
        })
    };

    request
        .instructions
        .iter()
        .flatten()
        .chain(&request.input)
        .any(|item| match &item.kind {
            UnifiedInputItemKind::Message { content, .. } => has_unsupported_part(content),
            UnifiedInputItemKind::FunctionCallOutput {
                output: UnifiedToolOutput::Content(content),
                ..
            } => has_unsupported_part(content),
            UnifiedInputItemKind::Reasoning {
                content: Some(content),
                ..
            } => has_unsupported_part(content),
            UnifiedInputItemKind::Other { .. } => true,
            _ => false,
        })
}

/// GLM-5.3 profile for its exact public model name.
pub struct Glm53Profile;

impl ModelProfile for Glm53Profile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::VolcengineArk)
            || !binding
                .upstream_model
                .eq_ignore_ascii_case("glm-5-3-260814")
        {
            return Ok(None);
        }

        let model = &binding.public_model;
        validate_named_effort(
            request.options.reasoning_effort.as_ref(),
            SUPPORTED_EFFORTS,
            model,
        )?;
        validate_thinking_modes(request.options.thinking.as_ref(), &["enabled"], model)?;
        reject_top_k(request, model)?;
        if has_unsupported_non_text_content(request) {
            return Err(unsupported_capability(
                "GLM-5.3 supports text, image, and inline file input",
                "messages",
            ));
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
                "GLM-5.3 only supports text output",
                "modalities",
            ));
        }

        let mut chat_request = to_chat_request(request)?;
        preserve_raw_thinking(request, &mut chat_request);
        // A null top_k from the source extensions counts as omission.
        chat_request.extra.remove("top_k");
        Ok(Some(chat_request))
    }
}

#[cfg(test)]
mod tests {
    use crate::api;
    use crate::dialects::Dialect;
    use crate::models::{ModelProfile, ModelProfileError, ModelProfileRegistry};
    use crate::provider::UnifiedSourceProtocol;
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;
    use serde_json::json;

    use super::Glm53Profile;

    fn binding(upstream: Upstream) -> ModelBinding {
        ModelBinding {
            public_model: "glm-5.3".to_owned(),
            model: "glm-5.3".to_owned(),
            provider: match upstream {
                Upstream::VolcengineArk => "volcengine.cn",
                Upstream::Tokenhub => "qcloud.cn",
                _ => "other",
            }
            .to_owned(),
            upstream,
            upstream_model: "glm-5-3-260814".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "glm-5.3".to_owned(),
        }
    }

    #[test]
    fn yomo_registry_selects_glm53_profile_for_its_exact_public_name() {
        let profiles = ModelProfileRegistry::default();
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.3",
                "messages":[{"role":"user","content":"hello"}],
                "thinking":{"type":"enabled"},
                "reasoning_effort":"max"
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse GLM-5.3 request");

        let converted = profiles
            .resolve("glm-5.3")
            .to_openai_chat_request(&request, &binding(Upstream::VolcengineArk))
            .expect("convert GLM-5.3 request")
            .expect("Yomo registers the model-specific profile");
        assert_eq!(
            converted
                .reasoning_effort
                .as_ref()
                .and_then(|effort| effort.as_str()),
            Some("max")
        );
    }

    #[test]
    fn profile_is_scoped_by_upstream_and_rejects_disabled_thinking() {
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.3",
                "messages":[{"role":"user","content":"hello"}],
                "thinking":{"type":"enabled"}
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse GLM-5.3 request");
        assert!(
            Glm53Profile
                .to_openai_chat_request(&request, &binding(Upstream::Tokenhub))
                .expect("other upstream uses fallback")
                .is_none()
        );

        let mut other_deployment = binding(Upstream::VolcengineArk);
        other_deployment.upstream_model = "glm-5-4-261123".to_owned();
        assert!(
            Glm53Profile
                .to_openai_chat_request(&request, &other_deployment)
                .expect("not this deployment")
                .is_none()
        );

        let disabled = api::request_from_value(
            &json!({
                "model":"glm-5.3",
                "messages":[{"role":"user","content":"hello"}],
                "thinking":{"type":"disabled"}
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse GLM-5.3 request");
        assert!(matches!(
            Glm53Profile.to_openai_chat_request(&disabled, &binding(Upstream::VolcengineArk)),
            Err(ModelProfileError::UnsupportedCapability { .. })
        ));
    }

    #[test]
    fn preserves_image_input_for_volcengine_deployment() {
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.3",
                "messages":[{
                    "role":"user",
                    "content":[
                        {"type":"text","text":"describe"},
                        {"type":"image_url","image_url":{"url":"https://example.com/image.png"}}
                    ]
                }]
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse GLM-5.3 request");
        let converted = Glm53Profile
            .to_openai_chat_request(&request, &binding(Upstream::VolcengineArk))
            .expect("convert GLM-5.3 image request")
            .expect("profile handles the Volcengine deployment");
        let converted = serde_json::to_value(converted).expect("serialize converted request");
        assert_eq!(converted["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(
            converted["messages"][0]["content"][1]["image_url"]["url"],
            "https://example.com/image.png"
        );
    }

    #[test]
    fn preserves_file_input_for_volcengine_deployment() {
        let file_data = "data:text/plain;base64,SGVsbG8gZnJvbSBhIGZpbGUu";
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.3",
                "messages":[{
                    "role":"user",
                    "content":[
                        {"type":"text","text":"read this file"},
                        {
                            "type":"file",
                            "file":{
                                "filename":"probe.txt",
                                "mime_type":"text/plain",
                                "file_data":file_data
                            }
                        }
                    ]
                }]
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse GLM-5.3 file request");
        let converted = Glm53Profile
            .to_openai_chat_request(&request, &binding(Upstream::VolcengineArk))
            .expect("convert GLM-5.3 file request")
            .expect("profile handles the Volcengine deployment");
        let converted = serde_json::to_value(converted).expect("serialize converted request");
        assert_eq!(converted["messages"][0]["content"][1]["type"], "file");
        assert_eq!(
            converted["messages"][0]["content"][1]["file"]["file_data"],
            file_data
        );
    }

    #[test]
    fn rejects_unverified_remote_file_url_input() {
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.3",
                "messages":[{
                    "role":"user",
                    "content":[{
                        "type":"file_url",
                        "file_url":{"url":"https://example.com/report.pdf"}
                    }]
                }]
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse GLM-5.3 file URL request");
        assert!(matches!(
            Glm53Profile.to_openai_chat_request(&request, &binding(Upstream::VolcengineArk)),
            Err(ModelProfileError::UnsupportedCapability { .. })
        ));
    }

    #[test]
    fn preserves_supported_and_omitted_effort() {
        for effort in [
            None,
            Some("low"),
            Some("high"),
            Some("max"),
            Some("vendor-specific"),
        ] {
            let value = json!({"model":"glm-5.3","messages":[{"role":"user","content":"hello"}],"reasoning_effort":effort});
            let body = Glm53Profile
                .to_openai_chat_request(
                    &api::request_from_value(&value, UnifiedSourceProtocol::ChatCompletions)
                        .expect("parse request"),
                    &binding(Upstream::VolcengineArk),
                )
                .expect("convert GLM request")
                .expect("profile handles Chat");
            assert_eq!(
                body.reasoning_effort
                    .as_ref()
                    .and_then(|value| value.as_str()),
                effort
            );
        }
    }

    #[test]
    fn rejects_unsupported_effort_without_rewriting() {
        for effort in ["none", "minimal", "medium", "xhigh"] {
            let value = json!({"model":"glm-5.3","messages":[{"role":"user","content":"hello"}],"reasoning_effort":effort});
            let error = Glm53Profile
                .to_openai_chat_request(
                    &api::request_from_value(&value, UnifiedSourceProtocol::ChatCompletions)
                        .expect("parse request"),
                    &binding(Upstream::VolcengineArk),
                )
                .expect_err("unsupported reasoning effort");
            assert!(
                matches!(error, ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == "reasoning_effort")
            );
        }
    }

    #[test]
    fn rejects_explicit_top_k_from_client_protocols() {
        for (protocol, value) in [
            (
                UnifiedSourceProtocol::ChatCompletions,
                json!({
                    "model":"glm-5.3",
                    "messages":[{"role":"user","content":"hello"}],
                    "thinking":{"type":"enabled"},
                    "top_k":40
                }),
            ),
            (
                UnifiedSourceProtocol::Messages,
                json!({
                    "model":"glm-5.3",
                    "max_tokens":100,
                    "messages":[{"role":"user","content":"hello"}],
                    "thinking":{"type":"enabled"},
                    "top_k":40
                }),
            ),
        ] {
            let request =
                api::request_from_value(&value, protocol).expect("parse GLM-5.3 client request");
            let error = Glm53Profile
                .to_openai_chat_request(&request, &binding(Upstream::VolcengineArk))
                .expect_err("unsupported top_k must not be silently dropped");
            assert!(
                matches!(error, ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == "top_k")
            );
        }
    }
}
