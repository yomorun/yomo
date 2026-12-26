//! DeepSeek V4 Flash Vision request behavior.
//!
//! Source: <https://cloud.tencent.com/document/product/1823/132248>
//!
//! Binding: TokenHub / Chat Completions deployment `deepseek/deepseek-v4-flash-vision-exp`.
//! Reasoning effort: none, low, high, max; other standard levels are rejected.
//! Thinking: `none` is encoded as `thinking.type=disabled`; conflicting
//! explicit controls are rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{ReasoningEffort, UnifiedRequest};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use serde_json::json;

use super::profile_support::{is_chat_binding, to_deepseek_v4_chat_request};

/// DeepSeek V4 Flash Vision profile for its exact public model name.
pub struct DeepseekV4FlashVisionExpProfile;

impl ModelProfile for DeepseekV4FlashVisionExpProfile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::Tokenhub)
            || !binding
                .upstream_model
                .eq_ignore_ascii_case("deepseek/deepseek-v4-flash-vision-exp")
        {
            return Ok(None);
        }

        let mut chat_request = to_deepseek_v4_chat_request(request, &binding.public_model)?;
        if chat_request
            .reasoning_effort
            .as_ref()
            .is_some_and(ReasoningEffort::is_none)
        {
            chat_request.reasoning_effort = None;
            if request.options.thinking.is_none() {
                chat_request.thinking = None;
                chat_request
                    .extra
                    .insert("thinking".to_owned(), json!({"type": "disabled"}));
            }
        }
        Ok(Some(chat_request))
    }
}

#[cfg(test)]
mod tests {
    use crate::api;
    use crate::dialects::Dialect;
    use crate::models::ModelProfile;
    use crate::provider::UnifiedSourceProtocol;
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;
    use serde_json::json;

    use super::DeepseekV4FlashVisionExpProfile;

    #[test]
    fn retains_supported_effort_and_represents_none_with_thinking_disabled() {
        let binding = ModelBinding {
            public_model: "deepseek-v4-flash-vision-exp".to_owned(),
            model: "deepseek-v4-flash-vision-exp".to_owned(),
            provider: "qcloud.cn".to_owned(),
            upstream: Upstream::Tokenhub,
            upstream_model: "deepseek/deepseek-v4-flash-vision-exp".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "qcloud.cn.deepseek-v4-flash-vision-exp".to_owned(),
        };

        for input in ["low", "high", "max"] {
            let request = api::request_from_value(
                &json!({
                    "model":"deepseek-v4-flash-vision-exp",
                    "messages":[{"role":"user","content":"hello"}],
                    "reasoning_effort":input
                }),
                UnifiedSourceProtocol::ChatCompletions,
            )
            .expect("parse effort request");
            let converted = DeepseekV4FlashVisionExpProfile
                .to_openai_chat_request(&request, &binding)
                .expect("convert effort request")
                .expect("profile handles Chat");
            assert_eq!(
                converted
                    .reasoning_effort
                    .as_ref()
                    .and_then(|effort| effort.as_str()),
                Some(input),
                "unexpected effort for {input}"
            );
        }

        let none = api::request_from_value(
            &json!({
                "model":"deepseek-v4-flash-vision-exp",
                "messages":[{"role":"user","content":"hello"}],
                "reasoning_effort":"none"
            }),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse no-thinking request");
        let converted = DeepseekV4FlashVisionExpProfile
            .to_openai_chat_request(&none, &binding)
            .expect("convert no-thinking request")
            .expect("profile handles Chat");
        assert_eq!(converted.reasoning_effort, None);
        assert_eq!(
            converted.extra.get("thinking"),
            Some(&json!({"type":"disabled"}))
        );
    }
}
