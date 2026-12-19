//! DeepSeek V4 Pro request behavior.
//!
//! Source: <https://ark.volcengine.com/region:cn-beijing/docs/deep-thinking>
//!
//! Binding: Volcengine Ark / Chat Completions deployment `deepseek-v4-pro-ga-260813`.
//! Reasoning effort: none, low, high, max; other standard levels are rejected.
//! Thinking: enabled or disabled; conflicting explicit controls are rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{is_chat_binding, to_deepseek_v4_chat_request};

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

        to_deepseek_v4_chat_request(request, &binding.public_model).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use crate::dialects::Dialect;
    use crate::models::{ModelProfile, ModelProfileError};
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
    fn pro_aliases_reject_unknown_standard_levels_using_the_public_name() {
        for public_model in ["deepseek-v4-pro", "deepseek-v4-pro-0813"] {
            let error = DeepseekV4ProProfile
                .to_openai_chat_request(&request("medium"), &binding(public_model))
                .expect_err("unsupported effort must not be changed");
            assert!(
                matches!(error, ModelProfileError::UnsupportedCapability { message, param: Some(param) }
                    if param == "reasoning_effort" && message.starts_with(&format!("{public_model} does not support")))
            );
        }
    }
}
