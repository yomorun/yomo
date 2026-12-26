//! Claude Fable 5.2 request behavior.
//!
//! Source: <https://platform.claude.com/docs/en/models/fable-5-2/overview>
//! Sampling source: <https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-claude-fable-5-2.html>
//!
//! Binding: AWS Bedrock / Bedrock Converse, exact public model `claude-fable-5-2`.
//! Thinking: adaptive only and always on; explicit `enabled` and `disabled` are rejected. Reasoning effort: low, medium, high, xhigh, max.
//! Sampling: Accept temperature 1.0 or top-p 0.99, not both; reject top-k.
//! Tool choice: forced `tool_choice` is rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;

use super::profile_support::{
    ClaudeEffort, ClaudeRules, ClaudeSampling, ClaudeThinking, apply_claude_rules,
};

const RULES: ClaudeRules = ClaudeRules {
    model: "claude-fable-5-2",
    deployment: "anthropic.claude-fable-5-2",
    thinking: ClaudeThinking::AdaptiveOnly,
    effort: ClaudeEffort::Full,
    allow_disabled: false,
    disabled_effort_high_only: false,
    allow_between_tools: false,
    allow_forced_tool_choice: false,
    reject_prefill: false,
    sampling: ClaudeSampling::Fable51Plus,
};

/// Claude Fable 5.2 request behavior.
pub struct ClaudeFable52Profile;

impl ModelProfile for ClaudeFable52Profile {
    fn adapt_bedrock_request(
        &self,
        request: &mut UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<(), ModelProfileError> {
        apply_claude_rules(request, binding, &RULES)
    }
}
