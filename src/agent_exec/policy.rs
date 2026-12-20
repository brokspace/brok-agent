//! The policy envelope: what a caller must pass to run a task, and the one
//! function ([`authorize`]) that turns it into an [`Authorized`] a provider
//! accepts.

use std::collections::BTreeSet;
use std::time::Duration;

use super::connector::{ConnectorRegistry, Handed};
use super::{Capabilities, Mode, Repository, Scope, ScopeSupport, Task, ToolClass};
use crate::guardrails::{redact_secrets, validate_prompt};

/// How much autonomy the user gave agents (brok `docs/levels.md`). A level
/// changes when a run stops for approval; it never grants a permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// No level set. Agent runs are new, so it is as careful as Guided.
    Default,
    Guided,
    Copilot,
    Autonomous,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Default => "default",
            Level::Guided => "guided",
            Level::Copilot => "copilot",
            Level::Autonomous => "autonomous",
        }
    }

    /// Accepts the names of `brok level` (`1`, `2` and `3` too).
    pub fn parse(text: &str) -> Option<Level> {
        match text.trim().to_lowercase().as_str() {
            "default" => Some(Level::Default),
            "guided" | "1" => Some(Level::Guided),
            "copilot" | "2" => Some(Level::Copilot),
            "autonomous" | "3" => Some(Level::Autonomous),
            _ => None,
        }
    }

    /// What the level asks of an agent, in a sentence for its prompt.
    fn instruction(self) -> &'static str {
        match self {
            Level::Default | Level::Guided => {
                "Work in small steps, explain what you do, and stop to ask before any change."
            }
            Level::Copilot => {
                "Agree a plan first, then pause at checkpoints: before a risky or wide change and before finishing."
            }
            Level::Autonomous => "Carry the task out end to end inside the scope and report at the end.",
        }
    }

    /// What this level asks before an action behind `gate`.
    pub fn requirement(self, gate: Gate) -> Requirement {
        match (gate, self) {
            (Gate::Write | Gate::Command, Level::Default | Level::Guided) => Requirement::Ask,
            (Gate::Write | Gate::Command, Level::Copilot) => Requirement::UnlessPlanApproved,
            (Gate::Write | Gate::Command, Level::Autonomous) => Requirement::Proceed,
            // Leaving the machine, a third party's tools and anything
            // destructive are never waived by a level.
            (Gate::Network | Gate::Connector | Gate::Destructive, _) => Requirement::Ask,
        }
    }
}

/// An action that needs the user's go-ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Gate {
    /// Changing files.
    Write,
    /// Running commands.
    Command,
    /// External network access.
    Network,
    /// A tool of a connector (a third party's code and data).
    Connector,
    /// Deleting or overwriting what cannot be restored. Always per action:
    /// a policy cannot approve it in advance.
    Destructive,
}

impl Gate {
    pub fn name(self) -> &'static str {
        match self {
            Gate::Write => "write",
            Gate::Command => "command",
            Gate::Network => "network",
            Gate::Connector => "connector",
            Gate::Destructive => "destructive",
        }
    }
}

/// What a [`Level`] asks before a [`Gate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requirement {
    /// An approval of its own.
    Ask,
    /// An approval, which an approved plan covers.
    UnlessPlanApproved,
    /// None: the action stays inside what the policy allows.
    Proceed,
}

/// Limits of one run. The caller always sets them: there is no unlimited run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Wall-clock time. The process is killed when it runs out.
    pub wall: Duration,
    /// Bytes of output read from the process; more stops it.
    pub max_output_bytes: usize,
    /// Tokens (input and output). Checked against what the provider reports,
    /// so only a provider that reports tokens accepts it.
    pub max_tokens: Option<u64>,
}

impl Default for Budget {
    fn default() -> Budget {
        Budget { wall: Duration::from_secs(15 * 60), max_output_bytes: 4 << 20, max_tokens: None }
    }
}

const MAX_WALL: Duration = Duration::from_secs(4 * 3600);
const MAX_OUTPUT: usize = 64 << 20;

/// The envelope of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub level: Level,
    pub mode: Mode,
    pub scope: Scope,
    /// Classes of tools the agent may use. Read-only modes allow only
    /// `read`, `search` and `web`.
    pub allowed_tools: BTreeSet<ToolClass>,
    /// Connectors whose tools the agent may call, by id (see
    /// [`ConnectorRegistry`]). Needs [`ToolClass::Connector`] too.
    pub connectors: Vec<String>,
    pub budget: Budget,
    /// Approvals the user already gave for this task.
    pub approved: BTreeSet<Gate>,
    /// The user approved the plan of the task (what [`Requirement::UnlessPlanApproved`] waits for).
    pub plan_approved: bool,
    /// Accept a provider that is only told where to work
    /// ([`ScopeSupport::Advisory`]).
    pub accept_advisory_scope: bool,
    /// Connector tools that change things, approved one by one for this task
    /// as `connector/tool`. Only in edit mode; read-only tools need no entry.
    pub approved_tools: BTreeSet<String>,
}

impl Policy {
    /// The narrowest useful envelope: read-only, reading and searching only,
    /// the default budget, nothing approved.
    pub fn read_only(level: Level, scope: Scope) -> Policy {
        Policy {
            level,
            mode: Mode::ReadOnly,
            scope,
            allowed_tools: BTreeSet::from([ToolClass::Read, ToolClass::Search]),
            connectors: Vec::new(),
            budget: Budget::default(),
            approved: BTreeSet::new(),
            plan_approved: false,
            accept_advisory_scope: false,
            approved_tools: BTreeSet::new(),
        }
    }

    /// The approvals the policy needs before it can run.
    fn gates(&self) -> BTreeSet<Gate> {
        let mut gates = BTreeSet::new();
        if self.mode == Mode::Edit || self.allowed_tools.contains(&ToolClass::Write) {
            gates.insert(Gate::Write);
        }
        if self.allowed_tools.contains(&ToolClass::Shell) {
            gates.insert(Gate::Command);
        }
        if self.allowed_tools.contains(&ToolClass::Web) {
            gates.insert(Gate::Network);
        }
        if self.allowed_tools.contains(&ToolClass::Connector) || !self.connectors.is_empty() {
            gates.insert(Gate::Connector);
        }
        gates
    }
}

/// Why a task cannot run as asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("invalid scope: {0}")]
    InvalidScope(String),
    #[error("invalid policy: {0}")]
    InvalidPolicy(String),
    #[error("invalid task: {0}")]
    InvalidTask(String),
    /// The provider cannot do it. The request is refused, never changed into
    /// a narrower or a broader one.
    #[error("not supported by this provider: {0}")]
    Unsupported(String),
    /// Ask the user for these, then call again with them in `approved`.
    #[error("needs approval for: {}", .0.iter().map(|gate| gate.name()).collect::<Vec<_>>().join(", "))]
    NeedsApproval(Vec<Gate>),
}

/// A task a provider may run: the policy and the task, both checked against
/// what the provider can do. Only [`authorize`] builds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authorized {
    provider: String,
    policy: Policy,
    task: Task,
    scope_support: ScopeSupport,
    /// The connectors handed to the agent, with their read-only tools.
    connectors: Vec<Handed>,
}

impl Authorized {
    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn task(&self) -> &Task {
        &self.task
    }

    pub fn scope_support(&self) -> ScopeSupport {
        self.scope_support
    }

    /// The connectors the agent is given, each with only its read-only tools.
    pub fn connectors(&self) -> &[Handed] {
        &self.connectors
    }

    /// The repositories, with canonical folders.
    pub fn repositories(&self) -> &[Repository] {
        &self.policy.scope.repositories
    }

    /// Whether a tool of `class` may be used under this policy.
    pub fn allows(&self, class: ToolClass) -> bool {
        self.policy.allowed_tools.contains(&class)
    }

    /// The text sent to the agent on stdin: the envelope in words, then the
    /// task, with secrets masked. Words are only a second line of defence: the
    /// provider is also started with the matching limits.
    pub fn prompt(&self) -> String {
        let policy = &self.policy;
        let mut text = String::from("You are doing one bounded task for Brokspace.\n");
        text.push_str(&format!("Mode: {}. ", policy.mode.name()));
        text.push_str(if policy.mode.is_read_only() {
            "Do not create, change or delete any file, and run nothing that changes anything.\n"
        } else {
            "You may change files inside the scope only. Your changes are a proposal: \
             the user reviews the diff and nothing is applied without their approval.\n"
        });
        if policy.mode == Mode::Plan {
            text.push_str(
                "Read and search the repositories below as much as you need (that is allowed and expected), \
                 then answer with a numbered plan of the changes you would make, file by file; make none of them.\n",
            );
        }
        text.push_str(&format!("Meta Workspace: {}. Work only in these repositories:\n", policy.scope.workspace));
        for repository in &policy.scope.repositories {
            text.push_str(&format!("- {}: {}\n", repository.id, repository.path.display()));
        }
        text.push_str(&format!("Collaboration level ({}): {}\n", policy.level.name(), policy.level.instruction()));
        text.push_str(
            "If you need an action you were not allowed, stop and say which one; do not look for another way.\n\n",
        );
        text.push_str(&self.task.prompt);
        redact_secrets(&text).0
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

fn check_scope(scope: &Scope) -> Result<Scope, Refusal> {
    let bad = Refusal::InvalidScope;
    if !valid_id(&scope.workspace) {
        return Err(bad("the Meta Workspace id is empty or has characters outside letters, digits and -_.:".into()));
    }
    if scope.repositories.is_empty() {
        return Err(bad("name at least one repository: a task is never given the whole machine".into()));
    }
    let mut seen = BTreeSet::new();
    let mut canonical = Vec::new();
    for repository in &scope.repositories {
        if !valid_id(&repository.id) || !seen.insert(repository.id.clone()) {
            return Err(bad(format!("repository id `{}` is empty, invalid or repeated", repository.id)));
        }
        if !repository.path.is_absolute() {
            return Err(bad(format!("the folder of `{}` must be absolute", repository.id)));
        }
        let path = std::fs::canonicalize(&repository.path)
            .map_err(|e| bad(format!("the folder of `{}` cannot be used: {e}", repository.id)))?;
        if !path.is_dir() {
            return Err(bad(format!("the folder of `{}` is not a directory", repository.id)));
        }
        if path.parent().is_none()
            || std::env::var_os("HOME").is_some_and(|home| std::fs::canonicalize(home).is_ok_and(|home| home == path))
        {
            return Err(bad(format!("`{}` is the root or the home folder, not a repository", repository.id)));
        }
        canonical.push(Repository { id: repository.id.clone(), path });
    }
    Ok(Scope { workspace: scope.workspace.clone(), repositories: canonical })
}

fn check_task(task: &Task) -> Result<(), Refusal> {
    let bad = Refusal::InvalidTask;
    if !valid_id(&task.id) {
        return Err(bad("the task id is empty or has invalid characters".into()));
    }
    validate_prompt(&task.prompt).map_err(|e| bad(e.to_string()))?;
    for (what, value) in [("resume", task.resume.as_deref()), ("model", task.model.as_deref())] {
        if let Some(value) = value {
            // These end up on a command line: a value that starts with `-`
            // would be read as an option of the agent.
            if value.is_empty() || value.starts_with('-') || value.chars().any(char::is_control) || value.len() > 200 {
                return Err(bad(format!("`{what}` is empty, starts with `-`, is too long or has control characters")));
            }
        }
    }
    Ok(())
}

/// Checks `policy` and `task` against what the provider can do and what the
/// level asks, and returns the envelope the provider runs under.
///
/// Order of the answers: a malformed request is invalid; one the provider
/// cannot do is unsupported (so the user is not asked to approve something
/// that could not run); only then are missing approvals listed.
pub fn authorize(
    provider: &str,
    capabilities: &Capabilities,
    policy: &Policy,
    task: &Task,
    connectors: &ConnectorRegistry,
) -> Result<Authorized, Refusal> {
    let scope = check_scope(&policy.scope)?;
    check_task(task)?;
    let invalid = Refusal::InvalidPolicy;
    let unsupported = Refusal::Unsupported;
    if policy.budget.wall.is_zero() || policy.budget.wall > MAX_WALL {
        return Err(invalid("the time budget must be between 1 second and 4 hours".into()));
    }
    if policy.budget.max_output_bytes == 0 || policy.budget.max_output_bytes > MAX_OUTPUT {
        return Err(invalid("the output budget must be between 1 byte and 64 MiB".into()));
    }
    if policy.budget.max_tokens == Some(0) {
        return Err(invalid("the token budget must be more than 0".into()));
    }
    if policy.approved.contains(&Gate::Destructive) {
        return Err(invalid("destructive actions are approved one at a time, never in advance".into()));
    }
    if policy.mode.is_read_only() {
        for class in [ToolClass::Write, ToolClass::Shell] {
            if policy.allowed_tools.contains(&class) {
                return Err(invalid(format!("{} tools are not allowed in {} mode", class.name(), policy.mode.name())));
            }
        }
    }
    if !policy.connectors.is_empty() && !policy.allowed_tools.contains(&ToolClass::Connector) {
        return Err(invalid("connectors need the `connector` tool class".into()));
    }
    let mut writes: std::collections::BTreeMap<&str, Vec<String>> = std::collections::BTreeMap::new();
    for entry in &policy.approved_tools {
        let (connector, tool) = entry
            .split_once('/')
            .filter(|(c, t)| !c.is_empty() && !t.is_empty())
            .ok_or_else(|| invalid(format!("`{entry}` is not `connector/tool`")))?;
        if policy.mode != Mode::Edit {
            return Err(invalid(format!("`{entry}` changes things: connector tools that write need edit mode")));
        }
        if !policy.connectors.iter().any(|id| id == connector) {
            return Err(invalid(format!("`{entry}` names a connector the policy does not hand over")));
        }
        writes.entry(connector).or_default().push(tool.to_owned());
    }
    let mut handed = Vec::new();
    for id in &policy.connectors {
        let approved = writes.get(id.as_str()).map(Vec::as_slice).unwrap_or_default();
        handed.push(connectors.hand_with(id, approved).map_err(invalid)?);
    }

    if !capabilities.modes.contains(&policy.mode) {
        return Err(unsupported(format!("the {} mode", policy.mode.name())));
    }
    for class in &policy.allowed_tools {
        if !capabilities.tools.contains(class) {
            return Err(unsupported(format!("limiting the agent to the `{}` tool class", class.name())));
        }
    }
    if !policy.connectors.is_empty() && !capabilities.connectors {
        return Err(unsupported("tools from connectors".into()));
    }
    if task.resume.is_some() && !capabilities.session_resume {
        return Err(unsupported("resuming a session".into()));
    }
    if task.keep_session && !capabilities.session_resume {
        return Err(unsupported("keeping a session to resume later".into()));
    }
    if policy.budget.max_tokens.is_some() && !capabilities.reports_tokens {
        return Err(unsupported("a token budget (the agent reports no token usage to check it against)".into()));
    }
    if capabilities.scope == ScopeSupport::Advisory && !policy.accept_advisory_scope {
        return Err(unsupported(
            "a confined scope (this agent is only told which repositories to use; set `accept_advisory_scope` to accept that)"
                .into(),
        ));
    }

    let missing: Vec<Gate> = policy
        .gates()
        .into_iter()
        .filter(|gate| {
            !policy.approved.contains(gate)
                && match policy.level.requirement(*gate) {
                    Requirement::Ask => true,
                    Requirement::UnlessPlanApproved => !policy.plan_approved,
                    Requirement::Proceed => false,
                }
        })
        .collect();
    if !missing.is_empty() {
        return Err(Refusal::NeedsApproval(missing));
    }
    Ok(Authorized {
        provider: provider.to_owned(),
        policy: Policy { scope, ..policy.clone() },
        task: task.clone(),
        scope_support: capabilities.scope,
        connectors: handed,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agent_exec::CONTRACT_VERSION;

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

    fn authorize_with(policy: &Policy, capabilities: &Capabilities) -> Result<Authorized, Refusal> {
        authorize("fake", capabilities, policy, &task(), &ConnectorRegistry::empty())
    }

    #[test]
    fn a_read_only_task_runs_at_every_level_without_approvals() {
        let dir = tempfile::tempdir().unwrap();
        for level in [Level::Default, Level::Guided, Level::Copilot, Level::Autonomous] {
            let policy = Policy::read_only(level, scope(dir.path()));
            let authorized = authorize_with(&policy, &capabilities()).unwrap();
            assert_eq!(authorized.policy().scope.repositories[0].path, std::fs::canonicalize(dir.path()).unwrap());
        }
    }

    #[test]
    fn levels_map_to_approvals_and_never_waive_network_connectors_or_destructive_actions() {
        use Requirement::*;
        let table = [
            (Gate::Write, [Ask, Ask, UnlessPlanApproved, Proceed]),
            (Gate::Command, [Ask, Ask, UnlessPlanApproved, Proceed]),
            (Gate::Network, [Ask; 4]),
            (Gate::Connector, [Ask; 4]),
            (Gate::Destructive, [Ask; 4]),
        ];
        let levels = [Level::Default, Level::Guided, Level::Copilot, Level::Autonomous];
        for (gate, expected) in table {
            for (level, want) in levels.iter().zip(expected) {
                assert_eq!(level.requirement(gate), want, "{} at {}", gate.name(), level.name());
            }
        }
        for (text, level) in [("1", Level::Guided), ("copilot", Level::Copilot), (" Autonomous ", Level::Autonomous)] {
            assert_eq!(Level::parse(text), Some(level));
        }
        assert_eq!(Level::parse("senior"), None);
    }

    #[test]
    fn edit_mode_needs_approval_by_level_and_a_plan_covers_copilot_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut caps = capabilities();
        caps.modes.insert(Mode::Edit);
        caps.tools.insert(ToolClass::Write);
        let edit = |level| {
            let mut policy = Policy::read_only(level, scope(dir.path()));
            policy.mode = Mode::Edit;
            policy.allowed_tools.insert(ToolClass::Write);
            policy
        };
        for level in [Level::Default, Level::Guided, Level::Copilot] {
            assert_eq!(
                authorize_with(&edit(level), &caps),
                Err(Refusal::NeedsApproval(vec![Gate::Write])),
                "{}",
                level.name()
            );
        }
        let mut copilot = edit(Level::Copilot);
        copilot.plan_approved = true;
        assert!(authorize_with(&copilot, &caps).is_ok());
        let mut guided = edit(Level::Guided);
        guided.plan_approved = true;
        assert!(authorize_with(&guided, &caps).is_err(), "a plan does not waive guided approvals");
        guided.approved.insert(Gate::Write);
        assert!(authorize_with(&guided, &caps).is_ok());
        assert!(authorize_with(&edit(Level::Autonomous), &caps).is_ok());
    }

    #[test]
    fn network_always_asks_and_destructive_cannot_be_approved_in_advance() {
        let dir = tempfile::tempdir().unwrap();
        let mut caps = capabilities();
        caps.tools.insert(ToolClass::Web);
        let mut policy = Policy::read_only(Level::Autonomous, scope(dir.path()));
        policy.allowed_tools.insert(ToolClass::Web);
        assert_eq!(authorize_with(&policy, &caps), Err(Refusal::NeedsApproval(vec![Gate::Network])));
        policy.approved.insert(Gate::Network);
        assert!(authorize_with(&policy, &caps).is_ok());
        policy.approved.insert(Gate::Destructive);
        assert!(matches!(authorize_with(&policy, &caps), Err(Refusal::InvalidPolicy(_))));
    }

    #[test]
    fn what_the_provider_cannot_do_is_refused_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let caps = capabilities();
        let mut plan = Policy::read_only(Level::Guided, scope(dir.path()));
        plan.mode = Mode::Plan;
        assert!(matches!(authorize_with(&plan, &caps), Err(Refusal::Unsupported(m)) if m.contains("plan")));
        let mut shell = Policy::read_only(Level::Autonomous, scope(dir.path()));
        shell.mode = Mode::Edit;
        shell.allowed_tools.insert(ToolClass::Shell);
        assert!(matches!(authorize_with(&shell, &caps), Err(Refusal::Unsupported(_))));
        let policy = Policy::read_only(Level::Guided, scope(dir.path()));
        let mut resume = task();
        resume.resume = Some("abc".into());
        let result = authorize("fake", &caps, &policy, &resume, &ConnectorRegistry::empty());
        assert!(matches!(result, Err(Refusal::Unsupported(m)) if m.contains("resuming")));
        let mut tokens = policy.clone();
        tokens.budget.max_tokens = Some(1000);
        assert!(authorize_with(&tokens, &caps).is_ok());
        let mut silent = caps.clone();
        silent.reports_tokens = false;
        assert!(matches!(authorize_with(&tokens, &silent), Err(Refusal::Unsupported(m)) if m.contains("token")));
        let mut connectors = policy.clone();
        connectors.allowed_tools.insert(ToolClass::Connector);
        connectors.connectors.push("github".into());
        assert!(matches!(authorize_with(&connectors, &caps), Err(Refusal::InvalidPolicy(_))), "none registered");
    }

    #[test]
    fn an_advisory_scope_must_be_accepted_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut caps = capabilities();
        caps.scope = ScopeSupport::Advisory;
        let mut policy = Policy::read_only(Level::Guided, scope(dir.path()));
        assert!(
            matches!(authorize_with(&policy, &caps), Err(Refusal::Unsupported(m)) if m.contains("accept_advisory_scope"))
        );
        policy.accept_advisory_scope = true;
        assert_eq!(authorize_with(&policy, &caps).unwrap().scope_support(), ScopeSupport::Advisory);
    }

    #[test]
    fn read_only_modes_refuse_write_and_shell_classes() {
        let dir = tempfile::tempdir().unwrap();
        for class in [ToolClass::Write, ToolClass::Shell] {
            let mut policy = Policy::read_only(Level::Autonomous, scope(dir.path()));
            policy.allowed_tools.insert(class);
            assert!(matches!(authorize_with(&policy, &capabilities()), Err(Refusal::InvalidPolicy(_))));
        }
    }

    #[test]
    fn scope_and_task_are_validated() {
        let dir = tempfile::tempdir().unwrap();
        let ok = scope(dir.path());
        let check = |scope: Scope| authorize_with(&Policy::read_only(Level::Guided, scope), &capabilities());
        assert!(matches!(check(Scope { repositories: vec![], ..ok.clone() }), Err(Refusal::InvalidScope(_))));
        assert!(matches!(check(Scope { workspace: String::new(), ..ok.clone() }), Err(Refusal::InvalidScope(_))));
        let relative = Repository { id: "a".into(), path: "relative/dir".into() };
        assert!(matches!(check(Scope { repositories: vec![relative], ..ok.clone() }), Err(Refusal::InvalidScope(_))));
        let missing = Repository { id: "a".into(), path: dir.path().join("nope") };
        assert!(matches!(check(Scope { repositories: vec![missing], ..ok.clone() }), Err(Refusal::InvalidScope(_))));
        let root = Repository { id: "a".into(), path: dir.path().ancestors().last().unwrap().to_path_buf() };
        assert!(
            matches!(check(Scope { repositories: vec![root], ..ok.clone() }), Err(Refusal::InvalidScope(m)) if m.contains("root"))
        );
        let twice = vec![ok.repositories[0].clone(), ok.repositories[0].clone()];
        assert!(matches!(check(Scope { repositories: twice, ..ok.clone() }), Err(Refusal::InvalidScope(_))));

        let policy = Policy::read_only(Level::Guided, ok);
        let ask = |task: Task| authorize("fake", &capabilities(), &policy, &task, &ConnectorRegistry::empty());
        assert!(matches!(ask(Task { prompt: "  ".into(), ..task() }), Err(Refusal::InvalidTask(_))));
        assert!(matches!(ask(Task { model: Some("--yolo".into()), ..task() }), Err(Refusal::InvalidTask(_))));
        assert!(matches!(ask(Task { id: "a b".into(), ..task() }), Err(Refusal::InvalidTask(_))));
        let mut zero = policy.clone();
        zero.budget.wall = Duration::ZERO;
        assert!(matches!(authorize_with(&zero, &capabilities()), Err(Refusal::InvalidPolicy(_))));
    }

    #[test]
    fn the_prompt_states_the_envelope_and_masks_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let policy = Policy::read_only(Level::Copilot, scope(dir.path()));
        let mut asked = task();
        asked.prompt = "Use key sk-abcdefghijklmnopqrstuvwxyz123456 to check.".into();
        let authorized = authorize("fake", &capabilities(), &policy, &asked, &ConnectorRegistry::empty()).unwrap();
        let prompt = authorized.prompt();
        assert!(prompt.contains("Mode: read-only") && prompt.contains("Meta Workspace: meta-1"), "{prompt}");
        assert!(prompt.contains("- api: ") && prompt.contains("(copilot)"), "{prompt}");
        assert!(!prompt.contains("sk-abcdefghijklmnopqrstuvwxyz123456"), "{prompt}");
        // Regression (#194): a plan run is told it may read, or Codex answered
        // without reading the repository.
        let mut plan = policy.clone();
        plan.mode = Mode::Plan;
        let mut caps = capabilities();
        caps.modes.insert(Mode::Plan);
        let prompt = authorize("fake", &caps, &plan, &task(), &ConnectorRegistry::empty()).unwrap().prompt();
        assert!(prompt.contains("Read and search the repositories") && prompt.contains("numbered plan"), "{prompt}");
    }
}
