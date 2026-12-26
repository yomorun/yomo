//! Claude Sonnet 4.6 request behavior.
//!
//! Source: <https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting>
//!
//! Binding: AWS Bedrock / Bedrock Converse, exact public model `claude-sonnet-4-6`.
//! Thinking: adaptive or extended (deprecated); `enabled` keeps its budget.
//! Reasoning effort: low, medium, high, max; other standard levels are rejected.
//! Sampling: With extended thinking, keep temperature 1.0 or unset; reject top-p and top-k.
//! Tool choice: forced `tool_choice` is accepted.

use crate::models::{ModelProfile, ModelProfileError};
use crate::provider::UnifiedRequest;
use crate::serve_config::ModelBinding;

use super::profile_support::{
    ClaudeEffort, ClaudeRules, ClaudeSampling, ClaudeThinking, apply_claude_rules,
};

const RULES: ClaudeRules = ClaudeRules {
    model: "claude-sonnet-4-6",
    deployment: "anthropic.claude-sonnet-4-6",
    thinking: ClaudeThinking::AdaptiveExtended,
    effort: ClaudeEffort::UpToMax,
    allow_disabled: true,
    disabled_effort_high_only: false,
    allow_between_tools: false,
    allow_forced_tool_choice: true,
    reject_prefill: false,
    sampling: ClaudeSampling::ExtendedThinking,
};

/// Claude Sonnet 4.6 request behavior.
pub struct ClaudeSonnet46Profile;

impl ModelProfile for ClaudeSonnet46Profile {
    fn adapt_bedrock_request(
        &self,
        request: &mut UnifiedRequest,
        binding: &ModelBinding,
    ) -> Result<(), ModelProfileError> {
        apply_claude_rules(request, binding, &RULES)
    }
}
