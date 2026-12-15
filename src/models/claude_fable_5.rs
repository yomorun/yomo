//! Claude Fable 5 request behavior.
//!
//! Source: <https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting>
//! Sampling source: <https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-claude-fable-5.html>
//!
//! Binding: AWS Bedrock / Bedrock Converse, exact public model `claude-fable-5`.
//! Thinking: adaptive only and always on; explicit `enabled` and `disabled` are rejected.
//! Reasoning effort: low, medium, high, xhigh, max; other standard levels are rejected.
//! Sampling: Temperature 1.0 and top-p in [0.99, 1.0) are accepted; top-k is rejected.
//! Tool choice: forced `tool_choice` is accepted.

use crate::models::{ModelProfile, ModelProfileError};
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;

use super::profile_support::{
    ClaudeEffort, ClaudeRules, ClaudeSampling, ClaudeThinking, apply_claude_rules,
};

const RULES: ClaudeRules = ClaudeRules {
    model: "claude-fable-5",
    deployment: "anthropic.claude-fable-5",
    thinking: ClaudeThinking::AdaptiveOnly,
    effort: ClaudeEffort::Full,
    allow_disabled: false,
    disabled_effort_high_only: false,
    allow_between_tools: false,
    allow_forced_tool_choice: true,
    reject_prefill: false,
    sampling: ClaudeSampling::Fable5,
};

/// Claude Fable 5 request behavior.
pub struct ClaudeFable5Profile;

impl ModelProfile for ClaudeFable5Profile {
    fn adapt_bedrock_request(
        &self,
        request: &mut UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<(), ModelProfileError> {
        apply_claude_rules(request, binding, &RULES)
    }
}
