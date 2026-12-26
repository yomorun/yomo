//! GPT-6.1 Terra Responses request behavior.
//!
//! Source: <https://developers.openai.com/api/docs/models/gpt-6.1-terra>
//!
//! Binding: Azure OpenAI / Responses.
//! Reasoning effort: none, low, medium, high, xhigh, max; other standard
//! levels are rejected. Omission retains the upstream default.

use crate::provider::ReasoningEffortLevel;
use crate::upstreams::Upstream;

use super::profile_support::EffortProfile;

/// GPT-6.1 Terra profile for its exact public model name.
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
