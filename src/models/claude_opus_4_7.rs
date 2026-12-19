//! Claude Opus 4.7 request behavior.
//!
//! Source: <https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting>
//! Sampling source: <https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-claude-opus-4-7.html>
//!
//! Binding: AWS Bedrock / Bedrock Converse, exact public model `claude-opus-4-7`.
//! Thinking: adaptive only; `enabled` is rejected; `disabled` is
//! accepted.
//! Reasoning effort: low, medium, high, xhigh, max; other standard levels are rejected.
//! Sampling: Explicit temperature, top-p, and top-k are rejected.
//! Tool choice: forced `tool_choice` is accepted.

use crate::models::{ModelProfile, ModelProfileError};
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;

use super::profile_support::{
    ClaudeEffort, ClaudeRules, ClaudeSampling, ClaudeThinking, apply_claude_rules,
};

const RULES: ClaudeRules = ClaudeRules {
    model: "claude-opus-4-7",
    deployment: "anthropic.claude-opus-4-7",
    thinking: ClaudeThinking::AdaptiveOnly,
    effort: ClaudeEffort::Full,
    allow_disabled: true,
    disabled_effort_high_only: false,
    allow_between_tools: false,
    allow_forced_tool_choice: true,
    reject_prefill: false,
    sampling: ClaudeSampling::Unsupported,
};

/// Claude Opus 4.7 request behavior.
pub struct ClaudeOpus47Profile;

impl ModelProfile for ClaudeOpus47Profile {
    fn adapt_bedrock_request(
        &self,
        request: &mut UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<(), ModelProfileError> {
        apply_claude_rules(request, binding, &RULES)
    }
}
