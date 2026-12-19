//! MiniMax M2.7 request behavior.
//!
//! Source: <https://cloud.tencent.com/document/product/1823/132246>
//!
//! Binding: TokenHub / Chat Completions deployment `minimax-m2.7`.
//! Reasoning effort: forwarded unchanged except `none`, which is rejected.
//! Thinking: always on; explicit disabling is rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{ReasoningEffort, UnifiedRequest};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use serde_json::Value;

use super::profile_support::{
    is_chat_binding, preserve_raw_thinking, to_chat_request, unsupported_capability,
};

/// MiniMax M2.7 profile for its exact public model name.
pub struct MinimaxM27Profile;

impl ModelProfile for MinimaxM27Profile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if !is_chat_binding(binding, Upstream::Tokenhub)
            || !binding.upstream_model.eq_ignore_ascii_case("minimax-m2.7")
        {
            return Ok(None);
        }
        if request.options.thinking.as_ref().is_some_and(|thinking| {
            thinking == &Value::Bool(false)
                || thinking.get("type").and_then(Value::as_str) == Some("disabled")
        }) {
            return Err(unsupported_capability(
                "MiniMax M2.7 cannot disable thinking",
                "thinking.type",
            ));
        }
        if request
            .options
            .reasoning_effort
            .as_ref()
            .is_some_and(ReasoningEffort::is_none)
        {
            return Err(unsupported_capability(
                "MiniMax M2.7 cannot disable thinking with reasoning_effort `none`",
                "reasoning_effort",
            ));
        }
        let mut chat = to_chat_request(request)?;
        preserve_raw_thinking(request, &mut chat);
        Ok(Some(chat))
    }
}

#[cfg(test)]
mod tests {
    use crate::api;
    use crate::dialects::Dialect;
    use crate::models::{ModelProfile, ModelProfileError};
    use crate::provider::UnifiedSourceProtocol;
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;
    use serde_json::json;

    use super::MinimaxM27Profile;

    #[test]
    fn rejects_either_way_to_disable_always_on_m2_7_thinking() {
        let binding = ModelBinding {
            public_model: "minimax-m2.7".to_owned(),
            model: "minimax-m2.7".to_owned(),
            provider: "qcloud.cn".to_owned(),
            upstream: Upstream::Tokenhub,
            upstream_model: "minimax-m2.7".to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: "qcloud.cn.minimax-m2.7".to_owned(),
        };
        for (control, field, param) in [
            (json!({"type":"disabled"}), "thinking", "thinking.type"),
            (json!(false), "thinking", "thinking.type"),
            (json!("none"), "reasoning_effort", "reasoning_effort"),
        ] {
            let mut body = json!({
                "model":"minimax-m2.7",
                "messages":[{"role":"user","content":"hello"}]
            });
            body[field] = control;
            let request = api::request_from_value(&body, UnifiedSourceProtocol::ChatCompletions)
                .expect("parse MiniMax request");
            let result = MinimaxM27Profile.to_openai_chat_request(&request, &binding);
            assert!(
                matches!(result, Err(ModelProfileError::UnsupportedCapability { param: Some(actual), .. }) if actual == param)
            );
        }
    }
}
