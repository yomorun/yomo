//! Claude Opus 5 request behavior.
//!
//! Source: <https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting>
//!
//! Binding: AWS Bedrock / Bedrock Converse, exact public model `claude-opus-5`.
//! Thinking: adaptive only; `enabled` is rejected; `disabled` is
//! accepted only at effort high or below.
//! Reasoning effort: low, medium, high, xhigh, max; other standard levels are rejected.
//! Sampling: Preserved for upstream validation.
//! Tool choice: forced `tool_choice` is accepted.

use crate::models::{ModelProfile, ModelProfileError};
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;

use super::profile_support::{
    ClaudeEffort, ClaudeRules, ClaudeSampling, ClaudeThinking, apply_claude_rules,
};

const RULES: ClaudeRules = ClaudeRules {
    model: "claude-opus-5",
    deployment: "anthropic.claude-opus-5",
    thinking: ClaudeThinking::AdaptiveOnly,
    effort: ClaudeEffort::Full,
    allow_disabled: true,
    disabled_effort_high_only: true,
    allow_between_tools: false,
    allow_forced_tool_choice: true,
    reject_prefill: false,
    sampling: ClaudeSampling::Upstream,
};

/// Claude Opus 5 request behavior.
pub struct ClaudeOpus5Profile;

impl ModelProfile for ClaudeOpus5Profile {
    fn adapt_bedrock_request(
        &self,
        request: &mut UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<(), ModelProfileError> {
        apply_claude_rules(request, binding, &RULES)
    }
}
