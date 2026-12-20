//! Events and results, from the shared contract in `brok-sdk`
//! ([`brok_sdk::agent_execution::event`]). brok-agent passes
//! [`redact`] wherever the contract takes a [`Redactor`].

pub use brok_sdk::agent_execution::event::*;

/// The [`Redactor`] brok-agent hands the contract: its own secret masking.
pub fn redact(text: &str) -> (String, usize) {
    crate::guardrails::redact_secrets(text)
}
