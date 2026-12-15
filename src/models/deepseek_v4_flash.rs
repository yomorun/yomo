//! DeepSeek V4 Flash request behavior.
//!
//! Source: <https://ark.volcengine.com/region:cn-beijing/docs/deep-thinking>
//!
//! Binding: Volcengine Ark / Chat Completions deployment `deepseek-v4-flash-ga-260731`.
//! Reasoning effort: none, low, high, max; other standard levels are rejected.
//! Thinking: enabled or disabled; conflicting explicit controls are rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{is_chat_binding, to_deepseek_v4_chat_request};

/// DeepSeek V4 Flash profile for its exact public model name.
pub struct DeepseekV4FlashProfile;

impl ModelProfile for DeepseekV4FlashProfile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::VolcengineArk)
            || !binding
                .upstream_model
                .eq_ignore_ascii_case("deepseek-v4-flash-ga-260731")
        {
            return Ok(None);
        }

        to_deepseek_v4_chat_request(request, &binding.public_model).map(Some)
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

    use super::DeepseekV4FlashProfile;

    #[test]
    fn preserves_supported_omitted_and_unclassified_effort() {
        let binding = ModelBinding {
            public_model: "deepseek-v4-flash".to_owned(),
            model: "deepseek-v4-flash".to_owned(),
            provider: "volcengine.cn".to_owned(),
            upstream: Upstream::VolcengineArk,
            upstream_model: "deepseek-v4-flash-ga-260731".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "volcengine.cn.deepseek-v4-flash".to_owned(),
        };
        for input in [
            None,
            Some("none"),
            Some("low"),
            Some("high"),
            Some("max"),
            Some("vendor-specific"),
        ] {
            let request = api::request_from_value(
                &json!({
                    "model":"deepseek-v4-flash",
                    "messages":[{"role":"user","content":"hello"}],
                    "reasoning_effort":input
                }),
                UnifiedSourceProtocol::ChatCompletions,
            )
            .expect("parse Chat request");
            let converted = DeepseekV4FlashProfile
                .to_openai_chat_request(&request, &binding)
                .expect("convert Ark request")
                .expect("profile handles Chat");
            assert_eq!(
                converted
                    .reasoning_effort
                    .as_ref()
                    .and_then(|effort| effort.as_str()),
                input
            );
        }
    }
}
