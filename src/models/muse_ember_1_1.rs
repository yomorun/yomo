//! Muse Ember 1.1 request behavior.
//!
//! Binding: OpenAI-compatible Chat Completions, exact public model
//! `muse-ember-1.1`.
//! Tool choice: omitted or `auto` is supported; other explicit choices are
//! rejected because the upstream accepts only `auto`.

use crate::models::{ModelProfile, ModelProfileError};
use crate::openai_types::ChatCompletionRequest;
use crate::provider::{UnifiedRequest, UnifiedToolChoice};
use crate::serve_config::ModelBinding;
use crate::upstreams::Upstream;

use super::profile_support::{is_chat_binding, to_chat_request, unsupported_capability};

const PUBLIC_MODEL: &str = "muse-ember-1.1";

/// Muse Ember 1.1 profile for its exact public model name.
pub struct MuseEmber11Profile;

impl ModelProfile for MuseEmber11Profile {
    fn to_openai_chat_request(
        &self,
        request: &UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<Option<ChatCompletionRequest>, ModelProfileError> {
        if binding.public_model != PUBLIC_MODEL
            || !is_chat_binding(binding, Upstream::OpenaiCompatible)
        {
            return Ok(None);
        }

        if request
            .tool_choice
            .as_ref()
            .is_some_and(|choice| !matches!(choice, UnifiedToolChoice::Auto))
        {
            return Err(unsupported_capability(
                format!("{PUBLIC_MODEL} only supports tool_choice `auto`"),
                "tool_choice",
            ));
        }

        to_chat_request(request).map(Some)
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

    use super::MuseEmber11Profile;

    fn binding(public_model: &str) -> ModelBinding {
        ModelBinding {
            public_model: public_model.to_owned(),
            model: public_model.to_owned(),
            provider: "meta.global".to_owned(),
            upstream: Upstream::OpenaiCompatible,
            upstream_model: public_model.to_owned(),
            dialect: Some(Dialect::OpenAiChatCompletions),
            label: format!("meta.global.{public_model}"),
        }
    }

    fn request(tool_choice: Option<serde_json::Value>) -> crate::provider::UnifiedRequest {
        let mut body = json!({
            "model":"muse-ember-1.1",
            "messages":[{"role":"user","content":"hello"}]
        });
        if let Some(tool_choice) = tool_choice {
            body["tool_choice"] = tool_choice;
        }
        api::request_from_value(&body, UnifiedSourceProtocol::ChatCompletions)
            .expect("parse Muse Ember request")
    }

    #[test]
    fn allows_omitted_or_auto_tool_choice() {
        for choice in [None, Some(json!("auto"))] {
            let converted = MuseEmber11Profile
                .to_openai_chat_request(&request(choice), &binding("muse-ember-1.1"))
                .expect("convert supported tool choice")
                .expect("profile handles Muse Ember");
            let body = serde_json::to_value(converted).expect("serialize chat request");
            assert!(body.get("tool_choice").is_none() || body["tool_choice"] == "auto");
        }
    }

    #[test]
    fn rejects_explicit_tool_choices_other_than_auto() {
        for choice in [
            json!("none"),
            json!("required"),
            json!({"type":"function","function":{"name":"lookup"}}),
        ] {
            let result = MuseEmber11Profile
                .to_openai_chat_request(&request(Some(choice)), &binding("muse-ember-1.1"));
            assert!(matches!(
                result,
                Err(ModelProfileError::UnsupportedCapability {
                    param: Some(param),
                    ..
                }) if param == "tool_choice"
            ));
        }
    }

    #[test]
    fn declines_other_models_and_bindings() {
        let request = request(Some(json!("required")));
        assert!(
            MuseEmber11Profile
                .to_openai_chat_request(&request, &binding("other-model"))
                .expect("unmatched model uses default conversion")
                .is_none()
        );

        let mut different_upstream = binding("muse-ember-1.1");
        different_upstream.upstream = Upstream::Tokenhub;
        assert!(
            MuseEmber11Profile
                .to_openai_chat_request(&request, &different_upstream)
                .expect("unmatched upstream uses default conversion")
                .is_none()
        );
    }

    #[test]
    fn built_in_registry_applies_profile_only_to_muse_ember() {
        let profiles = ModelProfileRegistry::new();
        let request = request(Some(json!("required")));
        let muse_result = profiles
            .resolve("muse-ember-1.1")
            .to_openai_chat_request(&request, &binding("muse-ember-1.1"));
        assert!(matches!(
            muse_result,
            Err(ModelProfileError::UnsupportedCapability {
                param: Some(param),
                ..
            }) if param == "tool_choice"
        ));

        let other_result = profiles
            .resolve("other-model")
            .to_openai_chat_request(&request, &binding("other-model"))
            .expect("other model keeps default conversion")
            .expect("default profile converts Chat Completions");
        let body = serde_json::to_value(other_result).expect("serialize other model request");
        assert_eq!(body["tool_choice"], "required");
    }
}
