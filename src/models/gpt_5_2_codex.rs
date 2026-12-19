//! GPT-5.2 Codex Responses request behavior.
//!
//! Sources:
//! - <https://developers.openai.com/api/docs/models/gpt-5.2-codex>
//! - <https://learn.microsoft.com/en-us/azure/foundry/openai/how-to/reasoning>
//!
//! Binding: Azure OpenAI / Responses.
//! Reasoning effort: low, medium, high, xhigh; other standard
//! levels are rejected. Omission retains the upstream default.

use crate::provider::ReasoningEffortLevel;
use crate::upstreams::Upstream;

use super::profile_support::EffortProfile;

/// GPT-5.2 Codex profile for its exact public model name.
pub(super) const PROFILE: EffortProfile = EffortProfile::responses(
    Upstream::AzureOpenai,
    &[
        ReasoningEffortLevel::Low,
        ReasoningEffortLevel::Medium,
        ReasoningEffortLevel::High,
        ReasoningEffortLevel::XHigh,
    ],
);
