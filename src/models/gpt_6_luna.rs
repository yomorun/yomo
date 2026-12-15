//! GPT-6 Luna Responses request behavior.
//!
//! Source: <https://developers.openai.com/api/docs/models/gpt-6-luna>
//!
//! Binding: Azure OpenAI / Responses.
//! Reasoning effort: none, low, medium, high, xhigh, max; other standard levels
//! are rejected. Omission retains the upstream default.
//! Uses the shared Azure GPT Responses thinking conversion.

use crate::provider::ReasoningEffortLevel;
use crate::upstreams::Upstream;

use super::profile_support::EffortProfile;

/// GPT-6 Luna profile for its exact public model name.
pub(super) const PROFILE: EffortProfile = EffortProfile::responses(
    Upstream::AzureOpenai,
    &[
        ReasoningEffortLevel::None,
        ReasoningEffortLevel::Low,
        ReasoningEffortLevel::Medium,
        ReasoningEffortLevel::High,
        ReasoningEffortLevel::XHigh,
        ReasoningEffortLevel::Max,
    ],
);

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::api;
    use crate::dialects::Dialect;
    use crate::models::{ModelProfile, ModelProfileError};
    use crate::provider::{UnifiedRequest, UnifiedSourceProtocol};
    use crate::serve_config::ModelBinding;
    use crate::upstreams::Upstream;

    use super::PROFILE;

    fn binding() -> ModelBinding {
        ModelBinding {
            public_model: "gpt-6-luna".to_owned(),
            model: "gpt-6-luna".to_owned(),
            provider: "azure.jpn".to_owned(),
            upstream: Upstream::AzureOpenai,
            upstream_model: "gpt-6-luna".to_owned(),
            dialect: Some(Dialect::OpenAiResponses),
            label: "azure.jpn.gpt-6-luna".to_owned(),
        }
    }

    fn request(thinking: Value) -> UnifiedRequest {
        let mut request = api::request_from_value(
            &json!({"model": "gpt-6-luna", "messages": [{"role": "user", "content": "hi"}]}),
            UnifiedSourceProtocol::ChatCompletions,
        )
        .expect("parse request");
        request.options.thinking = Some(thinking);
        request.options.reasoning_effort = Some("high".into());
        request
    }

    #[test]
    fn adaptive_thinking_is_dropped_and_effort_kept() {
        let request = PROFILE
            .to_openai_responses_request(&request(json!({"type": "adaptive"})), &binding())
            .expect("profile conversion")
            .expect("gpt-6-luna handles Responses");
        let body = serde_json::to_value(request).expect("serialize");
        assert!(
            body.get("thinking").is_none(),
            "adaptive thinking must not reach Azure"
        );
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[test]
    fn disabled_thinking_without_effort_encodes_none() {
        let mut request = request(json!({"type":"disabled"}));
        request.options.reasoning_effort = None;
        let converted = PROFILE
            .to_openai_responses_request(&request, &binding())
            .expect("profile conversion")
            .expect("gpt-6-luna handles Responses");
        let body = serde_json::to_value(converted).expect("serialize");
        assert!(body.get("thinking").is_none());
        assert_eq!(body["reasoning"]["effort"], "none");
    }

    #[test]
    fn extra_thinking_controls_are_rejected() {
        for (thinking, expected) in [
            (
                json!({"type":"adaptive", "display":"updates"}),
                "thinking.display",
            ),
            (
                json!({"type":"enabled", "budget_tokens":2048}),
                "thinking.budget_tokens",
            ),
        ] {
            let error = PROFILE
                .to_openai_responses_request(&request(thinking), &binding())
                .expect_err("an explicit control cannot be dropped");
            assert!(matches!(
                error,
                ModelProfileError::UnsupportedCapability { param: Some(param), .. } if param == expected
            ));
        }
    }

    #[test]
    fn disabled_thinking_with_explicit_high_effort_is_a_conflict() {
        let error = PROFILE
            .to_openai_responses_request(&request(json!({"type":"disabled"})), &binding())
            .expect_err("a conflict must not override explicit effort");
        assert!(matches!(
            error,
            ModelProfileError::InvalidRequest { param: Some(param), .. } if param == "reasoning.effort"
        ));
    }

    #[test]
    fn foreign_binding_falls_back_to_the_default_conversion() {
        let mut foreign = binding();
        foreign.upstream = Upstream::GoogleVertex;
        assert!(
            PROFILE
                .to_openai_responses_request(&request(json!({"type": "adaptive"})), &foreign,)
                .expect("profile conversion")
                .is_none()
        );
    }
}
