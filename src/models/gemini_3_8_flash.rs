//! Gemini 3.8 Flash request behavior.
//!
//! Sources:
//! - <https://cloud.google.com/vertex-ai/generative-ai/docs/thinking>
//! - <https://docs.cloud.google.com/gemini-enterprise-agent-platform/models/gemini/3-8-flash>
//!
//! Binding: Google Vertex / Gemini generateContent.
//! Reasoning effort: low, medium, high; other levels are rejected.
//! Thinking: only `thinkingLevel`; `thinking.budget_tokens` maps by range (0..=2048 LOW,
//! 2049..=8192 MEDIUM, above that HIGH, since 3.8 Flash has no XHIGH). Negative budgets
//! and disabled thinking are rejected.
//! Output: capped at 65,536 tokens.
//! Conversation: assistant-message prefill is rejected.
//! Aliases: registered for every Gemini text alias routed to `gemini-3.8-flash`.

use crate::dialects::Dialect;
use crate::dialects::google_vertex::types::VertexGenerateContentRequest;
use crate::models::{ModelProfile, ModelProfileError};
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{
    apply_gemini_reasoning_controls, ends_with_assistant_prefill, validate_gemini_output_tokens,
};

const GEMINI_38_FLASH_MODEL: &str = "gemini-3.8-flash";
const MAX_OUTPUT_TOKENS: i32 = 65_536;

/// Gemini 3.8 Flash request behavior.
///
/// The registry also applies this profile to the public aliases routed to
/// `gemini-3.8-flash`; the profile only claims a binding whose upstream model is
/// 3.8 Flash.
pub struct Gemini38FlashProfile;

impl ModelProfile for Gemini38FlashProfile {
    fn adapt_gemini_generate_content_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
        dialect_request: &mut VertexGenerateContentRequest,
    ) -> Result<(), ModelProfileError> {
        if !is_gemini_binding(binding) {
            return Ok(());
        }
        if ends_with_assistant_prefill(request) {
            return Err(ModelProfileError::InvalidRequest {
                message: format!(
                    "{GEMINI_38_FLASH_MODEL} does not support prefilled model turns; the conversation must end with a user or tool-result turn"
                ),
                param: Some("messages".to_owned()),
            });
        }

        validate_gemini_output_tokens(
            dialect_request.generation_config.as_ref(),
            MAX_OUTPUT_TOKENS,
            &binding.public_model,
        )?;
        apply_gemini_reasoning_controls(
            request,
            &mut dialect_request.generation_config,
            &binding.public_model,
            false,
        )
    }
}

fn is_gemini_binding(binding: &ModelBinding) -> bool {
    binding.upstream == Upstream::GoogleVertex
        && binding.dialect == Some(Dialect::GeminiGenerateContent)
        && binding.upstream_model == GEMINI_38_FLASH_MODEL
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::api;
    use crate::dialects::google_vertex::types::{
        VertexGenerateContentRequest, VertexGenerationConfig, VertexThinkingConfig,
        VertexThinkingLevel,
    };
    use crate::models::{ModelProfile, ModelProfileError};
    use crate::provider::{UnifiedRequest, UnifiedSourceProtocol};
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;

    use super::Gemini38FlashProfile;

    fn binding(upstream_model: &str) -> ModelBinding {
        ModelBinding {
            public_model: "gemini-3.8-flash".to_owned(),
            model: "gemini-3.8-flash".to_owned(),
            provider: "google.global".to_owned(),
            upstream: Upstream::GoogleVertex,
            upstream_model: upstream_model.to_owned(),
            dialect: Some(crate::dialects::Dialect::GeminiGenerateContent),
            label: format!("google.global.{upstream_model}"),
        }
    }

    fn chat_request(value: serde_json::Value) -> UnifiedRequest {
        api::request_from_value(&value, UnifiedSourceProtocol::ChatCompletions)
            .expect("parse Chat request")
    }

    fn base_body(max_output_tokens: Option<i32>) -> VertexGenerateContentRequest {
        VertexGenerateContentRequest {
            contents: Vec::new(),
            system_instruction: None,
            generation_config: Some(VertexGenerationConfig {
                max_output_tokens,
                ..Default::default()
            }),
            tools: None,
            tool_config: None,
        }
    }

    fn adapt_38(
        request: &UnifiedRequest,
    ) -> Result<VertexGenerateContentRequest, ModelProfileError> {
        let mut body = base_body(None);
        Gemini38FlashProfile.adapt_gemini_generate_content_request(
            request,
            &binding("gemini-3.8-flash"),
            &mut body,
        )?;
        Ok(body)
    }

    fn thinking(body: VertexGenerateContentRequest) -> Option<VertexThinkingConfig> {
        body.generation_config
            .and_then(|config| config.thinking_config)
    }

    #[test]
    fn maps_documented_effort_levels_to_thinking_levels() {
        for (effort, expected) in [
            ("low", VertexThinkingLevel::Low),
            ("medium", VertexThinkingLevel::Medium),
            ("high", VertexThinkingLevel::High),
        ] {
            let request = chat_request(json!({
                "model": "gemini-3.8-flash",
                "messages": [{"role": "user", "content": "hello"}],
                "reasoning_effort": effort
            }));
            let config = thinking(adapt_38(&request).expect("convert effort")).expect("level");
            assert_eq!(config.thinking_level, Some(expected), "{effort}");
            assert_eq!(config.thinking_budget, None, "{effort}");
        }
    }

    #[test]
    fn maps_thinking_budget_ranges_to_levels() {
        for (budget, expected) in [
            (0, VertexThinkingLevel::Low),
            (2048, VertexThinkingLevel::Low),
            (2049, VertexThinkingLevel::Medium),
            (8192, VertexThinkingLevel::Medium),
            (8193, VertexThinkingLevel::High),
            (16384, VertexThinkingLevel::High),
            (16385, VertexThinkingLevel::High),
            (100_000, VertexThinkingLevel::High),
        ] {
            let request = chat_request(json!({
                "model": "gemini-3.8-flash",
                "messages": [{"role": "user", "content": "hello"}],
                "thinking": {"type": "enabled", "budget_tokens": budget}
            }));
            let config =
                thinking(adapt_38(&request).expect("budget maps to a level")).expect("level");
            assert_eq!(config.thinking_level, Some(expected), "{budget}");
        }
    }

    #[test]
    fn rejects_unsupported_thinking_and_effort() {
        for (controls, expected_param) in [
            (json!({"reasoning_effort":"none"}), "reasoning_effort"),
            (json!({"reasoning_effort":"minimal"}), "reasoning_effort"),
            (json!({"reasoning_effort":"xhigh"}), "reasoning_effort"),
            (json!({"thinking":{"type":"disabled"}}), "thinking.type"),
            (
                json!({"reasoning_effort":"high","thinking":{"type":"adaptive","display":"hologram"}}),
                "thinking.display",
            ),
        ] {
            let mut value =
                json!({"model":"gemini-3.8-flash", "messages":[{"role":"user","content":"hello"}]});
            value
                .as_object_mut()
                .expect("object")
                .extend(controls.as_object().expect("controls").clone());
            assert!(
                matches!(adapt_38(&chat_request(value)), Err(ModelProfileError::UnsupportedCapability { param: Some(param), .. }) if param == expected_param)
            );
        }
    }

    #[test]
    fn rejects_excess_output_tokens_without_modifying_the_request() {
        let request = chat_request(
            json!({"model":"gemini-3.8-flash","messages":[{"role":"user","content":"hello"}],"max_tokens":128000}),
        );
        let mut body = base_body(Some(128_000));
        let result = Gemini38FlashProfile.adapt_gemini_generate_content_request(
            &request,
            &binding("gemini-3.8-flash"),
            &mut body,
        );
        assert!(
            matches!(result, Err(ModelProfileError::InvalidRequest { param: Some(param), .. }) if param == "max_output_tokens")
        );
        assert_eq!(
            body.generation_config.expect("config").max_output_tokens,
            Some(128_000)
        );
    }

    #[test]
    fn rejects_a_prefilled_assistant_turn() {
        let request = chat_request(json!({
            "model": "gemini-3.8-flash",
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "prefill"}
            ]
        }));
        assert!(matches!(
            adapt_38(&request),
            Err(ModelProfileError::InvalidRequest { .. })
        ));
    }

    #[test]
    fn adaptive_thinking_defers_to_an_explicit_effort() {
        let request = chat_request(json!({
            "model": "gemini-3.8-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": "high",
            "thinking": {"type": "adaptive"}
        }));
        let config = thinking(adapt_38(&request).expect("adaptive must not conflict with effort"))
            .expect("effort carries a level");
        assert_eq!(config.thinking_level, Some(VertexThinkingLevel::High));
    }

    #[test]
    fn ignores_bindings_that_are_not_the_claimed_upstream() {
        let request = chat_request(json!({
            "model": "gemini-3.7-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": "minimal"
        }));
        let mut body = base_body(Some(128_000));
        Gemini38FlashProfile
            .adapt_gemini_generate_content_request(
                &request,
                &binding("gemini-3.7-flash"),
                &mut body,
            )
            .expect("foreign binding falls back");
        assert_eq!(
            body.generation_config
                .as_ref()
                .expect("config")
                .max_output_tokens,
            Some(128_000)
        );
        assert!(thinking(body).is_none());
    }
}
