//! Claude Opus 5.5 request behavior.
//!
//! Source: <https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting>
//!
//! Binding: AWS Bedrock / Bedrock Converse, exact public model `claude-opus-5-5`.
//! Thinking: adaptive only and always on; explicit `enabled` and `disabled` are rejected.
//! Reasoning effort: low, medium, high, xhigh, max; other standard levels are rejected.
//! Sampling: Preserved for upstream validation.
//! Tool choice: forced `tool_choice` is rejected.

use crate::models::{ModelProfile, ModelProfileError};
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;

use super::profile_support::{
    ClaudeEffort, ClaudeRules, ClaudeSampling, ClaudeThinking, apply_claude_rules,
};

const RULES: ClaudeRules = ClaudeRules {
    model: "claude-opus-5-5",
    deployment: "anthropic.claude-opus-5-5",
    thinking: ClaudeThinking::AdaptiveOnly,
    effort: ClaudeEffort::Full,
    allow_disabled: false,
    disabled_effort_high_only: false,
    allow_between_tools: false,
    allow_forced_tool_choice: false,
    reject_prefill: false,
    sampling: ClaudeSampling::Upstream,
};

/// Claude Opus 5.5 request behavior.
pub struct ClaudeOpus55Profile;

impl ModelProfile for ClaudeOpus55Profile {
    fn adapt_bedrock_request(
        &self,
        request: &mut UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<(), ModelProfileError> {
        apply_claude_rules(request, binding, &RULES)
    }
}
