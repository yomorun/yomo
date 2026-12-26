//! DeepSeek V4.1 Flash request behavior.
//!
//! Source: <https://ark.volcengine.com/region:cn-beijing/docs/deep-thinking>
//!
//! Binding: Volcengine Ark / Chat Completions deployment `deepseek-v4-1-flash-261017`.
//! Reasoning effort: none, low, high, max; `ultra` is a documented alias for
//! `max`. Other standard levels are rejected.
//! Thinking: enabled or disabled; conflicting explicit controls are rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{ReasoningEffort, ReasoningEffortLevel, UnifiedRequest};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{is_chat_binding, to_deepseek_v4_chat_request};

/// DeepSeek V4.1 Flash profile for its exact public model name.
pub struct DeepseekV41FlashProfile;

impl ModelProfile for DeepseekV41FlashProfile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::VolcengineArk)
            || !binding
                .upstream_model
                .eq_ignore_ascii_case("deepseek-v4-1-flash-261017")
        {
            return Ok(None);
        }

        let mut chat_request = to_deepseek_v4_chat_request(request, &binding.public_model)?;
        // Ark documents this as an alias, not a nearest-level fallback.
        if chat_request
            .reasoning_effort
            .as_ref()
            .and_then(|effort| effort.as_str())
            == Some("ultra")
        {
            chat_request.reasoning_effort = Some(ReasoningEffort::Named(ReasoningEffortLevel::Max));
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

    use super::DeepseekV41FlashProfile;

    #[test]
    fn maps_documented_effort_aliases_for_ark_v41_flash() {
        let binding = ModelBinding {
            public_model: "deepseek-v4.1-flash".to_owned(),
            model: "deepseek-v4.1-flash".to_owned(),
            provider: "volcengine.cn".to_owned(),
            upstream: Upstream::VolcengineArk,
            upstream_model: "deepseek-v4-1-flash-261017".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "volcengine.cn.deepseek-v4.1-flash".to_owned(),
        };
        for (input, expected) in [
            ("none", "none"),
            ("low", "low"),
            ("high", "high"),
            ("max", "max"),
            ("ultra", "max"),
            ("vendor-specific", "vendor-specific"),
        ] {
            let request = api::request_from_value(
                &json!({
                    "model":"deepseek-v4.1-flash",
                    "messages":[{"role":"user","content":"hello"}],
                    "reasoning_effort":input
                }),
                UnifiedSourceProtocol::ChatCompletions,
            )
            .expect("parse Chat request");
            let converted = DeepseekV41FlashProfile
                .to_openai_chat_request(&request, &binding)
                .expect("convert Ark request")
                .expect("profile handles Chat");
            assert_eq!(
                converted
                    .reasoning_effort
                    .as_ref()
                    .and_then(|effort| effort.as_str()),
                Some(expected)
            );
        }
    }
}
