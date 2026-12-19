//! GLM-5.2 request behavior.
//!
//! Source: <https://cloud.tencent.com/document/product/1823/132061>
//!
//! Binding: TokenHub / Chat Completions deployment `glm-5.2`.
//! Reasoning effort: none, high, max; other standard levels are rejected.
//! Thinking: enabled or disabled; conflicting effort or a disabled budget is
//! rejected. Input and output are text-only.
//! Sampling: top-k is forwarded as a source extension.

use serde_json::Value;

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{ReasoningEffortLevel, UnifiedRequest};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{
    has_non_text_content, is_chat_binding, preserve_raw_thinking, set_top_k_field, to_chat_request,
    unsupported_capability, validate_named_effort, validate_thinking_modes,
};

/// GLM-5.2 documents `none`, `high`, and `max` reasoning effort.
const SUPPORTED_EFFORTS: &[ReasoningEffortLevel] = &[
    ReasoningEffortLevel::None,
    ReasoningEffortLevel::High,
    ReasoningEffortLevel::Max,
];

/// GLM-5.2 profile for its exact public model name.
pub struct Glm52Profile;

impl ModelProfile for Glm52Profile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::Tokenhub)
            || !binding.upstream_model.eq_ignore_ascii_case("glm-5.2")
        {
            return Ok(None);
        }

        let model = &binding.public_model;
        validate_named_effort(
            request.options.reasoning_effort.as_ref(),
            SUPPORTED_EFFORTS,
            model,
        )?;
        validate_thinking(request, model)?;
        if has_non_text_content(request) {
            return Err(unsupported_capability(
                "GLM-5.2 accepts text-only input",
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
                "GLM-5.2 only supports text output",
                "modalities",
            ));
        }

        // Responses can carry vendor top_k as an extension, which the generic
        // Chat mapper cannot forward across protocols.
        let top_k = requested_top_k(request)?;
        let mut chat_request = to_chat_request(request)?;
        preserve_raw_thinking(request, &mut chat_request);
        set_top_k_field(&mut chat_request, top_k);
        Ok(Some(chat_request))
    }
}

fn requested_top_k(request: &UnifiedRequest) -> Result<Option<i64>, ModelProfileError> {
    let extension = request
        .source_extensions
        .as_ref()
        .and_then(|extra| extra.fields.get("top_k"))
        .filter(|value| !value.is_null());
    if request.options.top_k.is_none() && extension.is_none() {
        return Ok(None);
    }
    request
        .options
        .top_k
        .or_else(|| extension.and_then(Value::as_i64))
        .filter(|top_k| *top_k >= 0)
        .map(Some)
        .ok_or_else(|| ModelProfileError::InvalidRequest {
            message: "top_k must be a non-negative integer".to_owned(),
            param: Some("top_k".to_owned()),
        })
}

fn validate_thinking(request: &UnifiedRequest, model: &str) -> Result<(), ModelProfileError> {
    let Some(thinking) = &request.options.thinking else {
        return Ok(());
    };
    validate_thinking_modes(Some(thinking), &["enabled", "disabled"], model)?;
    let disabled = thinking["type"].as_str() == Some("disabled");
    if let Some(effort) = &request.options.reasoning_effort
        && disabled != effort.is_none()
    {
        return Err(ModelProfileError::InvalidRequest {
            message: format!("reasoning_effort conflicts with thinking.type for {model}"),
            param: Some("reasoning_effort".to_owned()),
        });
    }
    if disabled && thinking.get("budget_tokens").is_some() {
        return Err(unsupported_capability(
            format!("{model} does not support a thinking budget when thinking is disabled"),
            "thinking.budget_tokens",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::api;
    use crate::dialects::Dialect;
    use crate::models::{ModelProfile, ModelProfileError};
    use crate::openai_types::ChatCompletionRequest;
    use crate::provider::UnifiedSourceProtocol;
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;
    use serde_json::{Value, json};

    use super::Glm52Profile;

    fn convert(value: &Value) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        let request = api::request_from_value(value, UnifiedSourceProtocol::ChatCompletions)
            .expect("parse Chat request");
        Glm52Profile.to_openai_chat_request(&request, &binding())
    }

    fn binding() -> ModelBinding {
        ModelBinding {
            public_model: "glm-5.2".to_owned(),
            model: "glm-5.2".to_owned(),
            provider: "qcloud.cn".to_owned(),
            upstream: Upstream::Tokenhub,
            upstream_model: "glm-5.2".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "qcloud.cn.glm-5.2".to_owned(),
        }
    }

    #[test]
    fn preserves_supported_and_omitted_effort() {
        for effort in [
            None,
            Some("none"),
            Some("high"),
            Some("max"),
            Some("vendor-specific"),
        ] {
            let value = json!({"model":"glm-5.2","messages":[{"role":"user","content":"hello"}],"reasoning_effort":effort});
            let body = convert(&value)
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
        for effort in ["minimal", "low", "medium", "xhigh"] {
            let value = json!({"model":"glm-5.2","messages":[{"role":"user","content":"hello"}],"reasoning_effort":effort});
            let error = convert(&value).expect_err("unsupported reasoning effort");
            assert!(
                matches!(error, ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == "reasoning_effort")
            );
        }
    }

    #[test]
    fn rejects_documented_unsupported_multimodal_input() {
        let result = convert(&json!({
            "model":"glm-5.2",
            "messages":[{
                "role":"user",
                "content":[
                    {"type":"text","text":"describe this"},
                    {"type":"image_url","image_url":{"url":"https://example.com/image.png"}}
                ]
            }]
        }));
        assert!(matches!(
            result,
            Err(ModelProfileError::UnsupportedCapability { .. })
        ));
    }

    #[test]
    fn rejects_controls_that_would_be_dropped_by_tokenhub() {
        for (effort, thinking, field) in [
            (Some("high"), json!({"type":"disabled"}), "reasoning_effort"),
            (Some("none"), json!({"type":"enabled"}), "reasoning_effort"),
            (
                None,
                json!({"type":"disabled","budget_tokens":2048}),
                "thinking.budget_tokens",
            ),
        ] {
            let error = convert(&json!({
                "model":"glm-5.2", "reasoning_effort":effort, "thinking":thinking,
                "messages":[{"role":"user","content":"hello"}]
            }))
            .expect_err("conflicting controls must fail before encoding");
            assert!(
                matches!(&error, ModelProfileError::InvalidRequest { param: Some(param), .. } | ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == field),
                "{error:?}"
            );
        }
    }

    #[test]
    fn delegates_to_default_when_deployment_changes() {
        let mut other_deployment = binding();
        other_deployment.upstream_model = "glm-5.3-flash".to_owned();
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.2", "reasoning_effort":"medium",
                "messages":[{"role":"user","content":"hello"}]
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse request");
        assert!(
            Glm52Profile
                .to_openai_chat_request(&request, &other_deployment)
                .expect("not this binding")
                .is_none()
        );
    }

    #[test]
    fn validates_and_preserves_top_k_from_responses_extensions() {
        let parse = |top_k| {
            api::request_from_value(
                &json!({"model":"glm-5.2", "input":"hello", "top_k":top_k}),
                UnifiedSourceProtocol::Responses,
            )
            .expect("parse Responses request")
        };
        let converted = Glm52Profile
            .to_openai_chat_request(&parse(json!(40)), &binding())
            .expect("convert supported top_k")
            .expect("profile handles binding");
        assert_eq!(converted.extra.get("top_k"), Some(&json!(40)));
        let error = Glm52Profile
            .to_openai_chat_request(&parse(json!("40")), &binding())
            .expect_err("invalid extension must not be dropped");
        assert!(
            matches!(error, ModelProfileError::InvalidRequest { param: Some(param), .. } if param == "top_k")
        );
    }

    #[test]
    fn preserves_supported_top_k_sampling() {
        let request = api::request_from_value(
            &json!({
                "model":"glm-5.2",
                "max_tokens":100,
                "messages":[{"role":"user","content":"hello"}],
                "top_k":40
            }),
            UnifiedSourceProtocol::Messages,
        )
        .expect("parse Messages request");
        let converted = Glm52Profile
            .to_openai_chat_request(&request, &binding())
            .expect("convert GLM-5.2 request")
            .expect("profile handles Chat");
        assert_eq!(converted.extra.get("top_k"), Some(&json!(40)));
    }
}
