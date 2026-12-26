//! GPT-5.4 Nano Chat Completions request behavior.
//!
//! Source: <https://developers.openai.com/api/docs/models/gpt-5.4-nano>
//!
//! Binding: Azure OpenAI / Chat Completions.
//! Reasoning effort: none, low, medium, high, xhigh; other standard levels are
//! rejected. Omission retains the upstream default. Only thinking controls
//! equivalent to a reasoning effort can be translated.

use crate::provider::ReasoningEffortLevel;

use super::profile_support::EffortProfile;

/// GPT-5.4 Nano profile for its exact public model name.
pub(super) const PROFILE: EffortProfile = EffortProfile::azure_chat(&[
    ReasoningEffortLevel::None,
    ReasoningEffortLevel::Low,
    ReasoningEffortLevel::Medium,
    ReasoningEffortLevel::High,
    ReasoningEffortLevel::XHigh,
]);
