//! The contract for agent-execution providers (brokspace/brok-agent#28).
//!
//! Coding agents already call Brokspace (`brok mcp`, ADR 0006). This is the
//! other direction: Brokspace asks an installed coding agent to do one bounded
//! task. It is a different thing from a model backend (`kind: cli` providers
//! answer a prompt with their tools off), from a context provider
//! ([`crate::provider`]) and from a tool connector (an MCP "integration" a
//! Hub shard brings, [`connector`]).
//!
//! Wired to the bus by [`service`], and only when the user enabled a provider
//! in their own `agent-exec.json`; otherwise `agent:ask`, runs and reviews
//! behave exactly as before. The `/work` lifecycle (brokspace/brok#77) is the
//! caller it is built for.
//!
//! The rules every provider lives under:
//!
//! - **Capability based.** [`AgentProvider::detect`] reports what an installed
//!   agent can do ([`Capabilities`]); a request for anything else is refused by
//!   [`policy::authorize`], never silently downgraded or widened.
//! - **A policy envelope the caller must pass.** [`AgentProvider::run`] takes an
//!   [`Authorized`], which only [`policy::authorize`] can make: level, mode,
//!   repositories of one Meta Workspace, allowed tool classes, budget and the
//!   approvals already given. A level never grants a permission.
//! - **Approval boundaries.** Writes, commands, network access and connector
//!   tools need an approval the level does not waive; a destructive action is
//!   never pre-approved. A non-interactive agent cannot ask in the middle of a
//!   run, so it stops and reports [`event::Status::NeedsApproval`].
//! - **No success the provider did not confirm.** [`event::Recorder`] turns the
//!   events and the exit of the process into a [`event::TaskResult`]; a run that
//!   ended without a completion signal is `Unconfirmed`, and a tool call outside
//!   the policy fails the run.
//! - **Secrets stay out.** The process gets a clean environment (an allowlist
//!   of locations, plus the variable names the user declared), the prompt and
//!   everything recorded go through [`crate::guardrails::redact_secrets`], and
//!   manifests and logs carry names, never values.
//! - **Summaries, not transcripts.** A result keeps a bounded summary, counts,
//!   tool names with a short target and the usage, not the conversation.
//!
//! The contract is versioned ([`CONTRACT_VERSION`]) and lives in `brok-sdk`
//! (`brok_sdk::agent_execution`), so a shard can implement a provider; see `docs/adr/0001-agent-execution-providers.md`.

// Not used by the agent until `/work` calls it; the tests exercise it all.
#![allow(dead_code)]

pub mod adapters;
pub mod connector;
pub mod declaration;
pub mod edit;
pub mod event;
pub mod integration;
pub mod policy;
mod runner;
pub mod service;

// The whole contract stays reachable at its old paths, used or not.
#[allow(unused_imports)]
pub use brok_sdk::agent_execution::{
    AgentProvider, Availability, CONTRACT_VERSION, Cancel, CancelHandle, Capabilities, Mode, ProviderRegistry,
    Repository, Scope, ScopeSupport, Sink, Task, ToolClass,
};
#[allow(unused_imports)]
pub use event::{Event, TaskResult};
#[allow(unused_imports)]
pub use policy::Authorized;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_and_tool_classes_round_trip_their_names() {
        for mode in [Mode::ReadOnly, Mode::Plan, Mode::Edit] {
            assert_eq!(Mode::parse(mode.name()), Some(mode));
        }
        assert!(Mode::ReadOnly.is_read_only() && Mode::Plan.is_read_only() && !Mode::Edit.is_read_only());
        assert_eq!(Mode::parse("yolo"), None);
        for class in [ToolClass::Read, ToolClass::Search, ToolClass::Write, ToolClass::Shell, ToolClass::Web] {
            assert_eq!(ToolClass::parse(class.name()), Some(class));
        }
        assert_eq!(ToolClass::parse("everything"), None);
    }

    #[tokio::test]
    async fn a_cancel_token_fires_once_and_never_by_itself() {
        let (handle, mut cancel) = Cancel::new();
        assert!(!cancel.is_cancelled());
        handle.cancel();
        cancel.cancelled().await;
        assert!(cancel.is_cancelled());
        let mut never = Cancel::never();
        let waited = tokio::time::timeout(std::time::Duration::from_millis(30), never.cancelled()).await;
        assert!(waited.is_err(), "a never token must not fire");
        // A dropped handle does not cancel either.
        let (handle, mut cancel) = Cancel::new();
        drop(handle);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(30), cancel.cancelled()).await.is_err());
    }

    #[test]
    fn an_empty_registry_has_no_providers() {
        let registry = ProviderRegistry::empty();
        assert!(registry.is_empty() && registry.ids().is_empty() && registry.get("claude").is_none());
    }
}
