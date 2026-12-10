//! The contract for agent-execution providers (brokspace/brok-agent#28).
//!
//! Coding agents already call Brokspace (`brok mcp`, ADR 0006). This is the
//! other direction: Brokspace asks an installed coding agent to do one bounded
//! task. It is a different thing from a model backend (`kind: cli` providers
//! answer a prompt with their tools off), from a context provider
//! ([`crate::provider`]) and from a tool connector (an MCP "integration" a
//! Hub shard brings, [`connector`]).
//!
//! Nothing here is wired into the agent: no setting turns it on yet, no event
//! on the bus starts it, and `agent:ask`, runs and reviews behave exactly as
//! before. The `/work` lifecycle (brokspace/brok#77) is the caller it is built
//! for; until it exists the module is exercised by its tests only, which use
//! fake programs and never start a real agent.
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
//! The contract is versioned ([`CONTRACT_VERSION`]) and may move to `brok-sdk`
//! if shards must implement it; see `docs/adr/0001-agent-execution-providers.md`.

// Not used by the agent until `/work` calls it; the tests exercise it all.
#![allow(dead_code)]

pub mod adapters;
pub mod connector;
pub mod declaration;
pub mod event;
pub mod policy;
mod runner;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use tokio::sync::watch;

pub use event::{Event, TaskResult};
pub use policy::Authorized;

/// Version of this contract. It grows when a type or a rule changes in a way
/// an adapter has to follow.
pub const CONTRACT_VERSION: u32 = 1;

/// What a run may do to the repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mode {
    /// Reads and searches; changes nothing.
    ReadOnly,
    /// Reads and answers with a plan; changes nothing.
    Plan,
    /// May change files inside the scope.
    Edit,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::ReadOnly => "read-only",
            Mode::Plan => "plan",
            Mode::Edit => "edit",
        }
    }

    pub fn parse(text: &str) -> Option<Mode> {
        [Mode::ReadOnly, Mode::Plan, Mode::Edit].into_iter().find(|mode| mode.name() == text)
    }

    /// Whether the mode leaves the repositories as they are.
    pub fn is_read_only(self) -> bool {
        !matches!(self, Mode::Edit)
    }
}

/// A kind of tool an agent may use, the unit of the allowlist of a policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolClass {
    /// Reads files.
    Read,
    /// Searches files by name or content.
    Search,
    /// Creates, changes or deletes files.
    Write,
    /// Runs commands.
    Shell,
    /// Reaches the network.
    Web,
    /// Calls a tool of a connector.
    Connector,
    /// A tool the adapter does not know. No policy allows it, so a run that
    /// uses one fails.
    Other,
}

impl ToolClass {
    pub fn name(self) -> &'static str {
        match self {
            ToolClass::Read => "read",
            ToolClass::Search => "search",
            ToolClass::Write => "write",
            ToolClass::Shell => "shell",
            ToolClass::Web => "web",
            ToolClass::Connector => "connector",
            ToolClass::Other => "other",
        }
    }

    pub fn parse(text: &str) -> Option<ToolClass> {
        [ToolClass::Read, ToolClass::Search, ToolClass::Write, ToolClass::Shell, ToolClass::Web, ToolClass::Connector]
            .into_iter()
            .find(|class| class.name() == text)
    }
}

/// How well a provider keeps an agent inside the repositories of the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeSupport {
    /// The agent's own permission system confines it to the folders given.
    Enforced,
    /// The agent is only told where it may work: it could read elsewhere. A
    /// policy must say it accepts that.
    Advisory,
}

/// What an installed agent can do, as far as this adapter implements it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// [`CONTRACT_VERSION`] the adapter was written against.
    pub contract: u32,
    pub modes: BTreeSet<Mode>,
    /// Tool classes a run can be limited to.
    pub tools: BTreeSet<ToolClass>,
    /// Events are read from structured output, not scraped from text.
    pub structured_output: bool,
    /// A finished session can be continued ([`Task::resume`]).
    pub session_resume: bool,
    /// The agent reports the tokens it used.
    pub reports_tokens: bool,
    pub scope: ScopeSupport,
    /// Tools of connectors ([`connector`]) can be handed to the agent.
    pub connectors: bool,
}

/// What [`AgentProvider::detect`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    Available {
        version: String,
        capabilities: Capabilities,
    },
    /// Not installed, not runnable or not declared.
    Unavailable(String),
    /// Installed, but a version the adapter has not been checked against.
    Unsupported {
        version: String,
        reason: String,
    },
}

/// One repository of the scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    /// Its stable Brokspace id (not a path, so a Meta Workspace with several
    /// checkouts maps each to its own).
    pub id: String,
    /// Its folder on this machine.
    pub path: PathBuf,
}

/// Where a task may work: repositories of one Meta Workspace, named one by
/// one. A task is never given "the machine".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The Meta Workspace the task belongs to.
    pub workspace: String,
    pub repositories: Vec<Repository>,
}

/// One bounded task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    /// Brokspace's id of the task, echoed in the result.
    pub id: String,
    pub prompt: String,
    /// A session of the same provider to continue.
    pub resume: Option<String>,
    /// Let the agent keep the session so it can be resumed. Off: the agent is
    /// asked not to store it.
    pub keep_session: bool,
    /// A model of the agent; empty or `None` keeps its own default.
    pub model: Option<String>,
}

/// Stops a run. The handle is the caller's, the receiver goes to the provider.
#[derive(Debug, Clone)]
pub struct Cancel {
    receiver: watch::Receiver<bool>,
    // Keeps the channel open for a `never` token.
    _keep: Option<Arc<watch::Sender<bool>>>,
}

/// The caller's end of a [`Cancel`].
#[derive(Debug)]
pub struct CancelHandle(watch::Sender<bool>);

impl CancelHandle {
    pub fn cancel(&self) {
        let _ = self.0.send(true);
    }
}

impl Cancel {
    pub fn new() -> (CancelHandle, Cancel) {
        let (sender, receiver) = watch::channel(false);
        (CancelHandle(sender), Cancel { receiver, _keep: None })
    }

    /// A token that is never cancelled.
    pub fn never() -> Cancel {
        let (sender, receiver) = watch::channel(false);
        Cancel { receiver, _keep: Some(Arc::new(sender)) }
    }

    pub fn is_cancelled(&self) -> bool {
        *self.receiver.borrow()
    }

    /// Completes when cancelled; never when the handle is dropped unused.
    pub async fn cancelled(&mut self) {
        loop {
            if *self.receiver.borrow() {
                return;
            }
            if self.receiver.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Receives the events of a run as they happen.
pub type Sink<'a> = &'a mut (dyn FnMut(Event) + Send);

/// An external coding agent Brokspace can hand a bounded task to.
pub trait AgentProvider: Send + Sync {
    /// Its stable id (`claude`, `codex`, or the name of a declared command).
    fn id(&self) -> &str;

    /// Finds out whether the agent is installed and what it can do. Reads its
    /// version only: it never starts a task.
    fn detect(&self) -> BoxFuture<'_, Availability>;

    /// Runs the task under the envelope. The result says what the provider
    /// confirmed; a failure of any kind is a [`event::Status`], not a panic or
    /// an error that could be read as success.
    fn run<'a>(&'a self, authorized: &'a Authorized, events: Sink<'a>, cancel: Cancel) -> BoxFuture<'a, TaskResult>;
}

/// The providers the user declared and switched on. Empty unless they did.
#[derive(Default)]
pub struct ProviderRegistry {
    providers: std::collections::BTreeMap<String, Arc<dyn AgentProvider>>,
}

impl ProviderRegistry {
    pub fn empty() -> ProviderRegistry {
        ProviderRegistry::default()
    }

    /// Adds a provider; a second one with the same id is refused.
    pub fn register(&mut self, provider: Arc<dyn AgentProvider>) -> Result<(), String> {
        let id = provider.id().to_owned();
        if self.providers.contains_key(&id) {
            return Err(format!("an agent provider called `{id}` is already registered"));
        }
        self.providers.insert(id, provider);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn AgentProvider>> {
        self.providers.get(id).cloned()
    }

    pub fn ids(&self) -> Vec<String> {
        self.providers.keys().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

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
