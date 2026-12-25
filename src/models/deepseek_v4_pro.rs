//! DeepSeek V4 Pro request behavior.
//!
//! Source: <https://ark.volcengine.com/region:cn-beijing/docs/deep-thinking>
//!
//! Binding: Volcengine Ark / Chat Completions deployment `deepseek-v4-pro-ga-260813`.
//! Reasoning effort: none, minimal, low, medium, high, xhigh, and max.
//! Thinking: enabled or disabled; conflicting explicit controls are rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{ReasoningEffortLevel, UnifiedRequest};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{is_chat_binding, to_deepseek_v4_chat_request_with_efforts};

const SUPPORTED_EFFORTS: &[ReasoningEffortLevel] = &[
    ReasoningEffortLevel::None,
    ReasoningEffortLevel::Minimal,
    ReasoningEffortLevel::Low,
    ReasoningEffortLevel::Medium,
    ReasoningEffortLevel::High,
    ReasoningEffortLevel::XHigh,
    ReasoningEffortLevel::Max,
];

/// DeepSeek V4 Pro profile shared by its public aliases.
pub struct DeepseekV4ProProfile;

impl ModelProfile for DeepseekV4ProProfile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::VolcengineArk)
            || !binding
                .upstream_model
                .eq_ignore_ascii_case("deepseek-v4-pro-ga-260813")
        {
            return Ok(None);
        }

        to_deepseek_v4_chat_request_with_efforts(request, &binding.public_model, SUPPORTED_EFFORTS)
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use crate::dialects::Dialect;
    use crate::models::ModelProfile;
    use crate::provider::{
        UnifiedContentPart, UnifiedInputItem, UnifiedInputItemKind, UnifiedRequest, UnifiedRole,
    };
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;

    use super::DeepseekV4ProProfile;

    fn binding(public_model: &str) -> ModelBinding {
        ModelBinding {
            public_model: public_model.to_owned(),
            model: public_model.to_owned(),
            provider: "volcengine.cn".to_owned(),
            upstream: Upstream::VolcengineArk,
            upstream_model: "deepseek-v4-pro-ga-260813".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "volcengine.cn.deepseek-v4-pro-0813".to_owned(),
        }
    }

    fn request(effort: &str) -> UnifiedRequest {
        let mut request = UnifiedRequest {
            input: vec![UnifiedInputItem::new(UnifiedInputItemKind::Message {
                role: UnifiedRole::User,
                content: vec![UnifiedContentPart::text("hello".into())],
                phase: None,
            })],
            ..Default::default()
        };
        request.options.reasoning_effort = Some(effort.into());
        request
    }

    #[test]
    fn pro_aliases_preserve_all_upstream_accepted_effort_levels() {
        for public_model in ["deepseek-v4-pro", "deepseek-v4-pro-0813"] {
            for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
                let converted = DeepseekV4ProProfile
                    .to_openai_chat_request(&request(effort), &binding(public_model))
                    .expect("convert supported effort")
                    .expect("profile handles the Ark Pro deployment");
                assert_eq!(
                    converted
                        .reasoning_effort
                        .as_ref()
                        .and_then(|value| value.as_str()),
                    Some(effort),
                    "{public_model} should preserve {effort}"
                );
            }
        }
    }
}
