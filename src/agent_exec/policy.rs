//! The policy envelope, from the shared contract in `brok-sdk`
//! ([`brok_sdk::agent_execution::policy`]): what a caller must pass to run a
//! task, and [`authorize`], the only way to make an [`Authorized`].

pub use brok_sdk::agent_execution::policy::*;

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use crate::agent_exec::{CONTRACT_VERSION, Capabilities, Mode, Repository, Scope, ScopeSupport, Task, ToolClass};

    pub fn capabilities() -> Capabilities {
        Capabilities {
            contract: CONTRACT_VERSION,
            modes: BTreeSet::from([Mode::ReadOnly]),
            tools: BTreeSet::from([ToolClass::Read, ToolClass::Search]),
            structured_output: true,
            session_resume: false,
            reports_tokens: true,
            scope: ScopeSupport::Enforced,
            connectors: false,
        }
    }

    pub fn scope(dir: &std::path::Path) -> Scope {
        Scope {
            workspace: "meta-1".into(),
            repositories: vec![Repository { id: "api".into(), path: dir.to_path_buf() }],
        }
    }

    pub fn task() -> Task {
        Task {
            id: "t1".into(),
            prompt: "Explain the retry policy.".into(),
            resume: None,
            keep_session: false,
            model: None,
        }
    }
}
