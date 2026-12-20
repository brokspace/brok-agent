//! Adapters: Claude Code and Codex in their documented read-only,
//! non-interactive, structured modes, and a generic provider driven by a
//! declared command template. All of them are subprocess providers sharing one
//! [`CliProvider`]; what differs is the [`Dialect`]: the command line they
//! build and the parser of their output.
//!
//! Where each flag comes from (checked on 2026-12-10 against `claude 2.1.337`
//! and `codex-cli 0.169.0`, and the vendors' non-interactive docs; no agent was
//! run):
//!
//! - Claude Code: `-p`, `--output-format stream-json` (with `--verbose`),
//!   `--tools`, `--permission-mode dontAsk`, `--permission-prompts none`,
//!   `--setting-sources`, `--strict-mcp-config`, `--add-dir`,
//!   `--disable-slash-commands`, `--no-session-persistence`, `--resume`,
//!   `--model`. The `result` message has `result`, `is_error`, `subtype`,
//!   `session_id`, `total_cost_usd`, `usage` and `permission_denials`.
//! - Codex: `exec --json`, `--sandbox read-only`, `--ephemeral`,
//!   `--ignore-user-config`, `--ignore-rules`, `--skip-git-repo-check`, `-c`,
//!   `--model`, prompt on stdin with `-`. JSONL events: `thread.started`,
//!   `item.started`, `item.completed`, `turn.completed` with `usage`; the
//!   vendor does not document `turn.failed`, `error` or most item fields, so
//!   those are read defensively and never decide success alone.
//!
//! Gemini CLI and Qwen Code (added 2026-12-19) run in their own `plan`
//! approval mode; see their dialects below.
//!
//! `edit` mode (#194) is offered by Claude Code and Codex only, and only when
//! the user turned it on for the provider (`edit: true`). The agent then works
//! in isolated git worktrees ([`super::edit`]), never in the user's checkout:
//!
//! - Claude Code gets `Edit,Write` in `--tools` and, in `dontAsk` mode, an
//!   `--allowedTools` rule `Edit(//<worktree>/**)` per worktree (the rule
//!   covers every built-in tool that edits files); an edit anywhere else is
//!   denied by its own permission system.
//! - Codex runs `--sandbox workspace-write` with `--add-dir <worktree>`, no
//!   network and `/tmp` not writable.
//!
//! Both run in a fresh, empty folder of their own; a file left there fails the
//! run, since only the worktrees may change.
//!
//! Connectors (#194): every built-in adapter takes the read-only tools of the
//! connectors it is handed, each through the agent's own MCP mechanism and its
//! own per-tool allowlist (see the dialects and ADR 0001).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::event::{Event, Outcome, Recorder, Usage};
use super::policy::{Authorized, Gate};
use super::runner::{self, Invocation};
use super::{
    AgentProvider, Availability, CONTRACT_VERSION, Cancel, Capabilities, Mode, ScopeSupport, Sink, TaskResult,
    ToolClass,
};
use crate::agent_exec::event::End;

/// A version of a program, `major.minor.patch`.
pub type Version = (u32, u32, u32);

/// The first `x.y.z` in `text` (`2.1.337 (Claude Code)`, `codex-cli 0.169.0`).
pub fn parse_version(text: &str) -> Option<Version> {
    text.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',').find_map(|word| {
        let mut parts = word.trim_start_matches('v').split('.');
        let version = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.split(['-', '+']).next()?.parse().ok()?,
        );
        Some(version)
    })
}

/// Reads the output of an agent, line by line, into events.
pub(super) trait LineParser: Send {
    fn line(&mut self, line: &str) -> Vec<Event>;

    /// Events at the end of the output.
    fn end(&mut self) -> Vec<Event> {
        Vec::new()
    }
}

/// How one kind of agent is started and read.
pub(super) trait Dialect: Send + Sync {
    /// Arguments for the task. The prompt is never one of them: it goes to stdin.
    fn args(&self, authorized: &Authorized) -> Vec<OsString>;

    fn parser(&self) -> Box<dyn LineParser>;

    /// A clean exit alone confirms the task (the program prints plain text).
    fn exit_confirms(&self) -> bool {
        false
    }

    fn env_set(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Refuses a run whose connectors this agent cannot be given safely.
    fn check_connectors(&self, _authorized: &Authorized) -> Result<(), String> {
        Ok(())
    }

    /// Writes the files a run with connectors needs into `dir`, a folder of
    /// this run only, and returns the variables that point the agent at them.
    fn prepare(&self, _authorized: &Authorized, _dir: &Path) -> Result<Vec<(String, String)>, String> {
        Ok(Vec::new())
    }
}

/// An MCP server entry of a connector, as [`super::connector::ToolConnector::mcp_server`] gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Server {
    Stdio { command: String, args: Vec<String> },
    Remote { sse: bool, url: String, token_env: Option<String> },
}

impl Server {
    fn parse(value: &Value) -> Result<Server, String> {
        let strings = |key: &str| -> Vec<String> {
            value
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        match text(value, "type") {
            Some("stdio") => Ok(Server::Stdio {
                command: text(value, "command").ok_or("a stdio server with no command")?.to_owned(),
                args: strings("args"),
            }),
            Some(kind @ ("http" | "sse")) => {
                let token_env = match value.pointer("/headers/Authorization").and_then(Value::as_str) {
                    None => None,
                    Some(header) => Some(
                        header
                            .strip_prefix("Bearer ${")
                            .and_then(|rest| rest.strip_suffix('}'))
                            .filter(|var| !var.is_empty() && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                            .ok_or("only a `Bearer ${VAR}` header can be passed on")?
                            .to_owned(),
                    ),
                };
                Ok(Server::Remote {
                    sse: kind == "sse",
                    url: text(value, "url").ok_or("a remote server with no URL")?.to_owned(),
                    token_env,
                })
            }
            _ => Err("an MCP server of an unknown type".into()),
        }
    }
}

/// A connector id usable as a key and in tool names.
fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 48 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Shared check for agents that read MCP servers from a JSON settings shape
/// (Gemini CLI, Qwen Code): ids usable in tool names, and no token header,
/// because neither expands `${VAR}` in a header the way Claude Code does.
fn check_json_connectors(authorized: &Authorized, agent: &str) -> Result<(), String> {
    for connector in authorized.connectors() {
        if !plain_id(&connector.id) {
            return Err(format!("connector `{}`: {agent} needs an id of letters, digits, - and _", connector.id));
        }
        if let Server::Remote { token_env: Some(_), .. } =
            Server::parse(&connector.server).map_err(|e| format!("connector `{}`: {e}", connector.id))?
        {
            return Err(format!(
                "connector `{}` needs a token header, which {agent} cannot read from a variable: \
                 use a stdio integration (`brok integration exec` resolves the secret)",
                connector.id
            ));
        }
    }
    Ok(())
}

/// The `mcpServers` object of Gemini CLI and Qwen Code (the same format):
/// each connector with only its read-only tools (`includeTools`), never trusted
/// (`trust: false`, so no confirmation is skipped by the server's own setting).
fn json_servers(authorized: &Authorized) -> serde_json::Map<String, Value> {
    authorized
        .connectors()
        .iter()
        .filter_map(|connector| {
            let mut entry = match Server::parse(&connector.server).ok()? {
                Server::Stdio { command, args } => serde_json::json!({ "command": command, "args": args }),
                Server::Remote { sse: false, url, .. } => serde_json::json!({ "httpUrl": url }),
                Server::Remote { sse: true, url, .. } => serde_json::json!({ "url": url }),
            };
            entry["trust"] = Value::Bool(false);
            entry["includeTools"] = serde_json::json!(connector.tools);
            Some((connector.id.clone(), entry))
        })
        .collect()
}

/// The prompt for the agent. A plan run is also told that reading is allowed:
/// without it a real Codex plan run answered without reading the repository
/// (#194). brok-sdk 0.10.0 does not say it yet.
fn plan_prompt(authorized: &Authorized) -> String {
    let text = authorized.prompt(super::event::redact);
    if authorized.policy().mode != Mode::Plan || text.contains("Read and search the repositories") {
        return text;
    }
    text.replacen(
        "Answer with a numbered plan",
        "Read and search the repositories below as much as you need (that is allowed and expected), then answer with a numbered plan",
        1,
    )
}

/// A provider that runs a program.
pub struct CliProvider {
    id: String,
    name: String,
    program: PathBuf,
    version_args: Vec<OsString>,
    /// The oldest version the flags were checked against.
    minimum: Option<Version>,
    allow_untested_version: bool,
    capabilities: Capabilities,
    dialect: Box<dyn Dialect>,
    env_pass: Vec<String>,
    /// The folder the agent runs in; `None`: an empty one in the user's cache.
    folder: Option<PathBuf>,
}

/// Turns `edit` mode on for a built-in adapter: the mode and the `write` class.
fn with_edit(mut capabilities: Capabilities, edit: bool) -> Capabilities {
    if edit {
        capabilities.modes.insert(Mode::Edit);
        capabilities.tools.insert(ToolClass::Write);
    }
    capabilities
}

impl CliProvider {
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Where the agent runs: an empty folder of the user's, never a repository
    /// (a repository's own settings could start commands as the user; see
    /// GHSA-86m2-wmrp-w75g). The repositories are reached through the scope.
    fn run_folder(&self) -> Result<PathBuf, String> {
        let folder = match &self.folder {
            Some(folder) => folder.clone(),
            None => crate::cli::run_folder().ok_or("no cache folder to run the agent in: set HOME")?.join("exec"),
        };
        std::fs::create_dir_all(&folder).map_err(|e| format!("cannot prepare {}: {e}", folder.display()))?;
        let root = crate::cli::canonical(&crate::cli::workspace());
        let holds_home =
            std::env::var_os("HOME").is_some_and(|home| crate::cli::canonical(Path::new(&home)).starts_with(&root));
        if crate::cli::canonical(&folder).starts_with(&root) && !holds_home {
            return Err(format!("{} is inside the workspace: the agent must run outside it", folder.display()));
        }
        Ok(folder)
    }

    fn check_program(&self, authorized: &Authorized) -> Result<(), String> {
        let program = crate::cli::canonical(&self.program);
        if !program.is_file() {
            return Err(format!("{} is not a file", self.program.display()));
        }
        if authorized.repositories().iter().any(|repository| program.starts_with(&repository.path)) {
            return Err(format!(
                "{} is inside a repository of the scope: only an agent installed outside it is run",
                self.program.display()
            ));
        }
        Ok(())
    }

    fn invocation(&self, authorized: &Authorized, folder: PathBuf) -> Invocation {
        Invocation {
            program: self.program.clone(),
            args: self.dialect.args(authorized),
            cwd: folder,
            env_pass: self.env_pass.clone(),
            env_set: self.dialect.env_set(),
            stdin: Some(plan_prompt(authorized)),
        }
    }
}

impl AgentProvider for CliProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn detect(&self) -> BoxFuture<'_, Availability> {
        Box::pin(async move {
            if !crate::cli::canonical(&self.program).is_file() {
                return Availability::Unavailable(format!("{} is not an installed program", self.program.display()));
            }
            let capabilities = self.capabilities.clone();
            if self.version_args.is_empty() {
                return Availability::Available { version: "unknown".into(), capabilities };
            }
            let folder = match self.run_folder() {
                Ok(folder) => folder,
                Err(why) => return Availability::Unavailable(why),
            };
            let invocation = Invocation {
                program: self.program.clone(),
                args: self.version_args.clone(),
                cwd: folder,
                env_pass: Vec::new(),
                env_set: Vec::new(),
                stdin: None,
            };
            let text = match runner::capture(&invocation).await {
                Ok(text) => text,
                Err(why) => {
                    return Availability::Unavailable(format!("{} did not report its version: {why}", self.name));
                }
            };
            let Some(version) = parse_version(&text) else {
                return Availability::Unsupported {
                    version: "unknown".into(),
                    reason: format!("{} printed no version number, so its flags cannot be matched", self.name),
                };
            };
            let shown = format!("{}.{}.{}", version.0, version.1, version.2);
            match self.minimum {
                Some(minimum) if version < minimum && !self.allow_untested_version => Availability::Unsupported {
                    reason: format!(
                        "{} {shown} is older than {}.{}.{}, the oldest version this adapter was checked against \
                         (set `allow_untested_version` to try it anyway)",
                        self.name, minimum.0, minimum.1, minimum.2
                    ),
                    version: shown,
                },
                _ => Availability::Available { version: shown, capabilities },
            }
        })
    }

    fn run<'a>(&'a self, authorized: &'a Authorized, events: Sink<'a>, cancel: Cancel) -> BoxFuture<'a, TaskResult> {
        Box::pin(async move {
            let recorder = Recorder::new(authorized, super::event::redact);
            if authorized.provider() != self.id {
                let why = format!("this authorization is for `{}`, not `{}`", authorized.provider(), self.id);
                return recorder.finish(End::Unavailable(why), false, "");
            }
            if let Err(why) = self.dialect.check_connectors(authorized) {
                return recorder.finish(End::Unavailable(why), false, "");
            }
            let edit = authorized.policy().mode == Mode::Edit;
            let folder = match self.check_program(authorized).and_then(|()| self.run_folder()) {
                // An edit run gets a fresh folder of its own, checked after.
                Ok(folder) if edit => {
                    let own = folder.join(format!("edit-{}", uuid::Uuid::new_v4()));
                    match std::fs::create_dir(&own) {
                        Ok(()) => own,
                        Err(e) => {
                            return recorder.finish(
                                End::Unavailable(format!("cannot prepare a folder: {e}")),
                                false,
                                "",
                            );
                        }
                    }
                }
                Ok(folder) => folder,
                Err(why) => return recorder.finish(End::Unavailable(why), false, ""),
            };
            let mut invocation = self.invocation(authorized, folder.clone());
            // A folder of this run only, for the files of its connectors.
            let run_dir = if authorized.connectors().is_empty() {
                None
            } else {
                static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let dir = folder.join(format!("run-{}-{n}", std::process::id()));
                let prepared = std::fs::create_dir_all(&dir)
                    .map_err(|e| format!("cannot prepare {}: {e}", dir.display()))
                    .and_then(|()| self.dialect.prepare(authorized, &dir));
                match prepared {
                    Ok(env) => invocation.env_set.extend(env),
                    Err(why) => {
                        let _ = std::fs::remove_dir_all(&dir);
                        return recorder.finish(End::Unavailable(why), false, "");
                    }
                }
                Some(dir)
            };
            let mut parser = self.dialect.parser();
            let mut recorder = recorder;
            let policy = authorized.policy();
            let (end, stderr) =
                runner::run(&invocation, policy.budget.wall, policy.budget.max_output_bytes, cancel, |line| {
                    for event in parser.line(line) {
                        events(recorder.push(event));
                    }
                })
                .await;
            for event in parser.end() {
                events(recorder.push(event));
            }
            if let Some(dir) = run_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            let mut result = recorder.finish(end, self.dialect.exit_confirms(), &stderr);
            if edit {
                let left = std::fs::read_dir(&invocation.cwd).map(|entries| entries.count()).unwrap_or(0);
                let _ = std::fs::remove_dir_all(&invocation.cwd);
                if left > 0 {
                    let violation = format!("{left} file(s) written outside the worktrees");
                    result.violations.push(violation.clone());
                    result.status = super::event::Status::Failed;
                    result.confirmation = None;
                    result.reason = Some(violation);
                }
            }
            result
        })
    }
}

fn capabilities(
    tools: &[ToolClass],
    structured: bool,
    resume: bool,
    tokens: bool,
    scope: ScopeSupport,
) -> Capabilities {
    Capabilities {
        contract: CONTRACT_VERSION,
        // Plan runs with the same read-only limits: only the instruction differs.
        modes: BTreeSet::from([Mode::ReadOnly, Mode::Plan]),
        tools: tools.iter().copied().collect(),
        structured_output: structured,
        session_resume: resume,
        reports_tokens: tokens,
        scope,
        connectors: false,
    }
}

/// Takes the read-only tools of connectors too.
fn with_connectors(capabilities: Capabilities) -> Capabilities {
    let mut capabilities = capabilities;
    capabilities.connectors = true;
    capabilities.tools.insert(ToolClass::Connector);
    capabilities
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn number(value: &Value, key: &str) -> Option<u64> {
    value.get(key)?.as_u64()
}

fn gate_for(class: ToolClass) -> Gate {
    match class {
        ToolClass::Write => Gate::Write,
        ToolClass::Web => Gate::Network,
        ToolClass::Connector => Gate::Connector,
        _ => Gate::Command,
    }
}

// ---------------------------------------------------------------- Claude Code

/// Oldest `claude` the flags below were checked against.
const CLAUDE_MINIMUM: Version = (2, 1, 337);

struct Claude;

impl Claude {
    fn tool_names(authorized: &Authorized) -> String {
        let mut names = Vec::new();
        if authorized.allows(ToolClass::Read) {
            names.push("Read");
        }
        if authorized.allows(ToolClass::Search) {
            names.extend(["Grep", "Glob"]);
        }
        if authorized.policy().mode == Mode::Edit && authorized.allows(ToolClass::Write) {
            names.extend(["Edit", "Write"]);
        }
        names.join(",")
    }
}

impl Dialect for Claude {
    fn args(&self, authorized: &Authorized) -> Vec<OsString> {
        let mut args: Vec<OsString> = Vec::new();
        let mut push = |arg: &str| args.push(arg.into());
        for arg in ["-p", "--output-format", "stream-json", "--verbose"] {
            push(arg);
        }
        // The project's own settings, hooks and MCP servers never apply: the
        // agent runs in an empty folder and reads only the user's settings.
        for arg in [
            "--setting-sources",
            "user",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--permission-prompts",
            "none",
        ] {
            push(arg);
        }
        push("--permission-mode");
        push("dontAsk");
        if !authorized.task().keep_session && authorized.task().resume.is_none() {
            push("--no-session-persistence");
        }
        for repository in authorized.repositories() {
            args.push("--add-dir".into());
            args.push(repository.path.clone().into_os_string());
        }
        args.push("--tools".into());
        args.push(Self::tool_names(authorized).into());
        let mut allowed: Vec<String> = Vec::new();
        // Edits only inside the worktrees (the repositories of an edit run):
        // `//` starts an absolute path in a permission rule, and an `Edit`
        // rule covers every built-in tool that edits files.
        if authorized.policy().mode == Mode::Edit && authorized.allows(ToolClass::Write) {
            for repository in authorized.repositories() {
                allowed.push(format!("Edit(/{}/**)", repository.path.display()));
            }
        }
        // Connectors: their servers only (`--strict-mcp-config` drops every
        // other), and only their handed tools (read-only, or approved one by
        // one in an edit run) are allowed; in `dontAsk` mode every other tool
        // is denied.
        if !authorized.connectors().is_empty() {
            let servers: serde_json::Map<String, Value> =
                authorized.connectors().iter().map(|c| (c.id.clone(), c.server.clone())).collect();
            let config = serde_json::json!({ "mcpServers": servers });
            args.push(format!("--mcp-config={config}").into());
            allowed.extend(
                authorized
                    .connectors()
                    .iter()
                    .flat_map(|c| c.tools.iter().map(move |tool| format!("mcp__{}__{tool}", c.id))),
            );
        }
        if !allowed.is_empty() {
            args.push(format!("--allowedTools={}", allowed.join(",")).into());
        }
        if let Some(session) = &authorized.task().resume {
            args.push("--resume".into());
            args.push(session.into());
        }
        if let Some(model) = authorized.task().model.as_deref().filter(|m| !m.trim().is_empty() && *m != "default") {
            // One argument, so the agent never reads the name as an option.
            args.push(format!("--model={}", model.trim()).into());
        }
        args
    }

    fn parser(&self) -> Box<dyn LineParser> {
        Box::new(ClaudeParser::default())
    }

    fn env_set(&self) -> Vec<(String, String)> {
        // A `@path` in the prompt must not attach a file from anywhere.
        vec![("CLAUDE_CODE_DISABLE_ATTACHMENTS".into(), "1".into())]
    }
}

fn claude_class(tool: &str) -> ToolClass {
    match tool {
        "Read" => ToolClass::Read,
        "Grep" | "Glob" => ToolClass::Search,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ToolClass::Write,
        "Bash" | "BashOutput" | "KillShell" | "PowerShell" => ToolClass::Shell,
        "WebFetch" | "WebSearch" => ToolClass::Web,
        name if name.starts_with("mcp__") => ToolClass::Connector,
        _ => ToolClass::Other,
    }
}

/// The part of a tool's input that says what it acts on.
fn tool_target(input: &Value) -> Option<String> {
    ["file_path", "absolute_path", "path", "dir_path", "pattern", "command", "url", "query"]
        .iter()
        .find_map(|key| text(input, key))
        .map(str::to_owned)
}

struct ClaudeParser {
    open: BTreeMap<String, (ToolClass, String, Option<String>)>,
    /// Sorts a tool name into a class: Qwen Code prints the same events with
    /// its own tool names.
    classify: fn(&str) -> ToolClass,
}

impl Default for ClaudeParser {
    fn default() -> Self {
        Self { open: BTreeMap::new(), classify: claude_class }
    }
}

impl LineParser for ClaudeParser {
    fn line(&mut self, line: &str) -> Vec<Event> {
        let Ok(value) = serde_json::from_str::<Value>(line) else { return Vec::new() };
        let mut events = Vec::new();
        match text(&value, "type") {
            Some("system") if text(&value, "subtype") == Some("init") => {
                events.push(Event::Started { session: text(&value, "session_id").map(str::to_owned) });
            }
            Some("assistant") => {
                for block in value.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    match text(block, "type") {
                        Some("text") => {
                            if let Some(text) = text(block, "text").filter(|t| !t.trim().is_empty()) {
                                events.push(Event::Step { text: text.to_owned() });
                            }
                        }
                        Some("tool_use") => {
                            let tool = text(block, "name").unwrap_or("unknown").to_owned();
                            let class = (self.classify)(&tool);
                            let target = block.get("input").and_then(tool_target);
                            if let Some(id) = text(block, "id") {
                                self.open.insert(id.to_owned(), (class, tool.clone(), target.clone()));
                            }
                            events.push(Event::ToolCall { class, tool, target, outcome: Outcome::Started });
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in value.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    if text(block, "type") != Some("tool_result") {
                        continue;
                    }
                    let Some((class, tool, target)) = text(block, "tool_use_id").and_then(|id| self.open.remove(id))
                    else {
                        continue;
                    };
                    let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
                    events.push(Event::ToolCall {
                        class,
                        tool,
                        target,
                        outcome: if failed { Outcome::Failed } else { Outcome::Done },
                    });
                }
            }
            Some("result") => {
                let usage = value.get("usage");
                events.push(Event::Usage(Usage {
                    input_tokens: usage.and_then(|u| number(u, "input_tokens")),
                    output_tokens: usage.and_then(|u| number(u, "output_tokens")),
                    cached_input_tokens: usage.and_then(|u| number(u, "cache_read_input_tokens")),
                    cost_usd: value.get("total_cost_usd").and_then(Value::as_f64),
                }));
                for denial in value.get("permission_denials").and_then(Value::as_array).into_iter().flatten() {
                    let tool = text(denial, "tool_name").unwrap_or("unknown").to_owned();
                    let class = (self.classify)(&tool);
                    let target = denial.get("tool_input").and_then(tool_target).unwrap_or_default();
                    events.push(Event::ApprovalNeeded {
                        gate: gate_for(class),
                        detail: format!("{tool} {target}").trim().to_owned(),
                    });
                }
                let message = text(&value, "result").unwrap_or_default().to_owned();
                // Success only when the provider says so in both fields.
                if value.get("is_error").and_then(Value::as_bool) == Some(false)
                    && text(&value, "subtype") == Some("success")
                {
                    events.push(Event::Completed { summary: message });
                } else {
                    let subtype = text(&value, "subtype").unwrap_or("error");
                    events.push(Event::Failed {
                        reason: if message.is_empty() { subtype.to_owned() } else { format!("{subtype}: {message}") },
                    });
                }
            }
            _ => {}
        }
        events
    }
}

/// Claude Code as an agent-execution provider, read-only. `program` is the
/// executable, outside any repository.
pub fn claude(program: PathBuf, env_pass: Vec<String>, allow_untested_version: bool) -> CliProvider {
    claude_with(program, env_pass, allow_untested_version, false)
}

/// Claude Code, with `edit` mode when `edit` is set (off by default).
pub fn claude_with(program: PathBuf, env_pass: Vec<String>, allow_untested_version: bool, edit: bool) -> CliProvider {
    CliProvider {
        id: "claude".into(),
        name: "Claude Code".into(),
        program,
        version_args: vec!["--version".into()],
        minimum: Some(CLAUDE_MINIMUM),
        allow_untested_version,
        // Its own permission system confines the tools to the folders given,
        // and takes the read-only tools of connectors.
        capabilities: with_edit(
            Capabilities {
                connectors: true,
                ..capabilities(
                    &[ToolClass::Read, ToolClass::Search, ToolClass::Connector],
                    true,
                    true,
                    true,
                    ScopeSupport::Enforced,
                )
            },
            edit,
        ),
        dialect: Box::new(Claude),
        env_pass,
        folder: None,
    }
}

// ---------------------------------------------------------------------- Codex

/// Oldest `codex` the flags below were checked against.
const CODEX_MINIMUM: Version = (0, 169, 0);

struct Codex;

impl Dialect for Codex {
    fn args(&self, authorized: &Authorized) -> Vec<OsString> {
        let edit = authorized.policy().mode == Mode::Edit && authorized.allows(ToolClass::Write);
        let mut args: Vec<String> = [
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            if edit { "workspace-write" } else { "read-only" },
            "--ephemeral",
            "--ignore-user-config",
            "--ignore-rules",
            "-c",
            "approval_policy=never",
            "-c",
            "web_search=disabled",
            "-c",
            "features.apps=false",
            "-c",
            "features.plugins=false",
            "-c",
            "features.multi_agent=false",
            "-c",
            "features.goals=false",
        ]
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
        if edit {
            // Writable: the worktrees and the run's own empty folder (checked
            // after the run); no network, no temporary folders.
            for setting in [
                "sandbox_workspace_write.network_access=false",
                "sandbox_workspace_write.exclude_slash_tmp=true",
                "sandbox_workspace_write.exclude_tmpdir_env_var=true",
            ] {
                args.extend(["-c".to_owned(), setting.to_owned()]);
            }
        }
        // The repositories are part of the agent's workspace in every mode.
        // Without them a run can decide a repository is "outside the
        // workspace" and answer without reading it (seen in a real plan run,
        // 2026-12-19). Under `--sandbox read-only` they stay read-only
        // (checked against codex 0.169.0: a write there fails); in edit mode
        // they are the writable worktrees. The agent still starts in its empty
        // folder, so a repository's own settings do not apply.
        for repository in authorized.repositories() {
            args.push("--add-dir".into());
            args.push(repository.path.display().to_string());
        }
        // Connectors: `--ignore-user-config` keeps the user's own servers out,
        // `enabled_tools` exposes only the read-only tools, and `approve` lets
        // those (and only those) run under `approval_policy=never`.
        for connector in authorized.connectors() {
            let key = format!("mcp_servers.{}", connector.id);
            let quote = |text: &str| Value::String(text.to_owned()).to_string();
            match Server::parse(&connector.server) {
                Ok(Server::Stdio { command, args: server_args }) => {
                    args.extend(["-c".into(), format!("{key}.command={}", quote(&command))]);
                    args.extend(["-c".into(), format!("{key}.args={}", serde_json::json!(server_args))]);
                }
                Ok(Server::Remote { sse: false, url, token_env }) => {
                    args.extend(["-c".into(), format!("{key}.url={}", quote(&url))]);
                    if let Some(var) = token_env {
                        args.extend(["-c".into(), format!("{key}.bearer_token_env_var={}", quote(&var))]);
                    }
                }
                // Refused by `check_connectors`.
                _ => continue,
            }
            args.extend(["-c".into(), format!("{key}.enabled_tools={}", serde_json::json!(connector.tools))]);
            args.extend(["-c".into(), format!("{key}.default_tools_approval_mode=\"approve\"")]);
        }
        if let Some(model) = authorized.task().model.as_deref().filter(|m| !m.trim().is_empty() && *m != "default") {
            args.push(format!("--model={}", model.trim()));
        }
        // Reads the prompt from stdin.
        args.push("-".into());
        args.into_iter().map(OsString::from).collect()
    }

    fn parser(&self) -> Box<dyn LineParser> {
        Box::new(CodexParser::default())
    }

    fn check_connectors(&self, authorized: &Authorized) -> Result<(), String> {
        for connector in authorized.connectors() {
            // A bare TOML key, so `-c mcp_servers.<id>...` reads as meant.
            if !plain_id(&connector.id) {
                return Err(format!("connector `{}`: Codex needs an id of letters, digits, - and _", connector.id));
            }
            if let Server::Remote { sse: true, .. } =
                Server::parse(&connector.server).map_err(|e| format!("connector `{}`: {e}", connector.id))?
            {
                return Err(format!("connector `{}` uses SSE, which Codex does not take", connector.id));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct CodexParser {
    last_message: Option<String>,
}

impl LineParser for CodexParser {
    fn line(&mut self, line: &str) -> Vec<Event> {
        let Ok(value) = serde_json::from_str::<Value>(line) else { return Vec::new() };
        let item = value.get("item");
        let item_type = item.and_then(|item| text(item, "type"));
        match (text(&value, "type"), item_type) {
            (Some("thread.started"), _) => {
                vec![Event::Started { session: text(&value, "thread_id").map(str::to_owned) }]
            }
            (Some("item.completed"), Some("agent_message")) => {
                let message = item.and_then(|item| text(item, "text")).unwrap_or_default().to_owned();
                self.last_message = Some(message.clone());
                vec![Event::Step { text: message }]
            }
            (Some(kind @ ("item.started" | "item.completed")), Some(item_type)) if item_type != "reasoning" => {
                let item = item.expect("an item type implies an item");
                let (class, tool, target) = match item_type {
                    // Read-only runs read files through commands inside the
                    // read-only sandbox, which is what keeps them from
                    // writing; they count as reads.
                    "command_execution" => (ToolClass::Read, "command_execution", text(item, "command")),
                    "file_change" => (ToolClass::Write, "file_change", None),
                    "web_search" => (ToolClass::Web, "web_search", text(item, "query")),
                    "mcp_tool_call" => (ToolClass::Connector, "mcp_tool_call", text(item, "tool")),
                    "plan_update" | "todo_list" => return Vec::new(),
                    _ => (ToolClass::Other, "unknown", Some(item_type)),
                };
                let status = text(item, "status").unwrap_or_default();
                let outcome = match (kind, status) {
                    ("item.started", _) | (_, "in_progress") => Outcome::Started,
                    (_, "declined") => Outcome::Denied,
                    (_, "failed") => Outcome::Failed,
                    _ => Outcome::Done,
                };
                let mut events =
                    vec![Event::ToolCall { class, tool: tool.to_owned(), target: target.map(str::to_owned), outcome }];
                if outcome == Outcome::Denied {
                    events.push(Event::ApprovalNeeded {
                        gate: gate_for(class),
                        detail: target.unwrap_or(tool).to_owned(),
                    });
                }
                events
            }
            (Some("turn.completed"), _) => {
                let usage = value.get("usage");
                let mut events = vec![Event::Usage(Usage {
                    input_tokens: usage.and_then(|u| number(u, "input_tokens")),
                    output_tokens: usage.and_then(|u| number(u, "output_tokens")),
                    cached_input_tokens: usage.and_then(|u| number(u, "cached_input_tokens")),
                    cost_usd: None,
                })];
                events.push(Event::Completed { summary: self.last_message.clone().unwrap_or_default() });
                events
            }
            (Some("turn.failed" | "error"), _) => {
                let reason = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| text(&value, "message"))
                    .unwrap_or("the agent reported a failure");
                // `error` is not documented and may be a warning: only a
                // failed turn is a failure. The exit code covers the rest.
                if text(&value, "type") == Some("turn.failed") {
                    vec![Event::Failed { reason: reason.to_owned() }]
                } else {
                    vec![Event::Step { text: format!("error: {reason}") }]
                }
            }
            _ => Vec::new(),
        }
    }
}

/// Codex as an agent-execution provider, read-only. Its read-only sandbox lets
/// it read the whole machine, so the scope is only advisory: a policy must
/// accept that by name.
pub fn codex(program: PathBuf, env_pass: Vec<String>, allow_untested_version: bool) -> CliProvider {
    codex_with(program, env_pass, allow_untested_version, false)
}

/// Codex, with `edit` mode when `edit` is set (off by default).
pub fn codex_with(program: PathBuf, env_pass: Vec<String>, allow_untested_version: bool, edit: bool) -> CliProvider {
    CliProvider {
        id: "codex".into(),
        name: "Codex".into(),
        program,
        version_args: vec!["--version".into()],
        minimum: Some(CODEX_MINIMUM),
        allow_untested_version,
        capabilities: with_edit(
            with_connectors(capabilities(
                &[ToolClass::Read, ToolClass::Search],
                true,
                false,
                true,
                ScopeSupport::Advisory,
            )),
            edit,
        ),
        dialect: Box::new(Codex),
        env_pass,
        folder: None,
    }
}

// ----------------------------------------------------------------- Gemini CLI

/// Oldest `gemini` the flags below were checked against.
const GEMINI_MINIMUM: Version = (0, 74, 1);

/// Gemini CLI, headless (the prompt on stdin, no TTY) in its own read-only
/// `plan` approval mode, for both read-only and plan tasks. Checked on
/// 2026-12-19 against `gemini --help` 0.74.1 and the `stream-json` events of
/// its bundle (`init`, `message`, `tool_use`, `tool_result`, `error`,
/// `result`); no agent was run.
struct Gemini;

impl Dialect for Gemini {
    fn args(&self, authorized: &Authorized) -> Vec<OsString> {
        let mut args: Vec<OsString> =
            ["--output-format", "stream-json", "--approval-mode", "plan", "--extensions", "none"]
                .iter()
                .map(OsString::from)
                .collect();
        for repository in authorized.repositories() {
            args.push("--include-directories".into());
            args.push(repository.path.clone().into_os_string());
        }
        // Connectors: their servers come from a settings file of this run
        // (see `prepare`); only they may start, and only their read-only tools
        // are allowed. Plan mode denies every other tool, MCP ones included.
        if !authorized.connectors().is_empty() {
            let ids: Vec<&str> = authorized.connectors().iter().map(|c| c.id.as_str()).collect();
            args.push(format!("--allowed-mcp-server-names={}", ids.join(",")).into());
            let tools: Vec<String> = authorized
                .connectors()
                .iter()
                .flat_map(|c| c.tools.iter().map(move |tool| format!("mcp_{}_{tool}", c.id)))
                .collect();
            args.push(format!("--allowed-tools={}", tools.join(",")).into());
        }
        // No resume: `--resume` takes an index or `latest`, not the session id
        // the `init` event reports, so the capability is not offered.
        if let Some(model) = authorized.task().model.as_deref().filter(|m| !m.trim().is_empty() && *m != "default") {
            args.push(format!("--model={}", model.trim()).into());
        }
        args
    }

    fn parser(&self) -> Box<dyn LineParser> {
        Box::new(GeminiParser::default())
    }

    fn check_connectors(&self, authorized: &Authorized) -> Result<(), String> {
        check_json_connectors(authorized, "Gemini CLI")
    }

    /// The servers go in a "system defaults" settings file of this run
    /// (`GEMINI_CLI_SYSTEM_DEFAULTS_PATH`, the lowest settings layer), so an
    /// administrator's system settings still apply and nothing of the user's
    /// is changed.
    fn prepare(&self, authorized: &Authorized, dir: &Path) -> Result<Vec<(String, String)>, String> {
        let path = dir.join("settings.json");
        let settings = serde_json::json!({ "mcpServers": json_servers(authorized) });
        std::fs::write(&path, settings.to_string()).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(vec![("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path.display().to_string())])
    }
}

fn gemini_class(tool: &str) -> ToolClass {
    match tool {
        "read_file" | "read_many_files" => ToolClass::Read,
        "grep_search" | "search_file_content" | "glob" | "list_directory" | "ls" => ToolClass::Search,
        "write_file" | "replace" | "edit" => ToolClass::Write,
        "run_shell_command" => ToolClass::Shell,
        "web_fetch" | "google_web_search" | "web_search" => ToolClass::Web,
        name if name.starts_with("mcp_") || name.contains("__") => ToolClass::Connector,
        _ => ToolClass::Other,
    }
}

#[derive(Default)]
struct GeminiParser {
    open: BTreeMap<String, (ToolClass, String, Option<String>)>,
    message: String,
}

impl LineParser for GeminiParser {
    fn line(&mut self, line: &str) -> Vec<Event> {
        let Ok(value) = serde_json::from_str::<Value>(line) else { return Vec::new() };
        match text(&value, "type") {
            Some("init") => vec![Event::Started { session: text(&value, "session_id").map(str::to_owned) }],
            Some("message") if text(&value, "role") == Some("assistant") => {
                // Deltas: kept for the summary, not one step per fragment.
                self.message.push_str(text(&value, "content").unwrap_or_default());
                Vec::new()
            }
            Some("tool_use") => {
                let mut events = self.flush();
                let tool = text(&value, "tool_name").unwrap_or("unknown").to_owned();
                let class = gemini_class(&tool);
                let target = value.get("parameters").and_then(tool_target);
                if let Some(id) = text(&value, "tool_id") {
                    self.open.insert(id.to_owned(), (class, tool.clone(), target.clone()));
                }
                events.push(Event::ToolCall { class, tool, target, outcome: Outcome::Started });
                events
            }
            Some("tool_result") => {
                let Some((class, tool, target)) = text(&value, "tool_id").and_then(|id| self.open.remove(id)) else {
                    return Vec::new();
                };
                let failed = text(&value, "status") != Some("success");
                let outcome = if failed { Outcome::Failed } else { Outcome::Done };
                vec![Event::ToolCall { class, tool, target, outcome }]
            }
            // A warning or a recoverable error: the result decides.
            Some("error") => {
                vec![Event::Step { text: format!("error: {}", text(&value, "message").unwrap_or("unknown")) }]
            }
            Some("result") => {
                let summary = std::mem::take(&mut self.message);
                let stats = value.get("stats");
                let mut events = vec![Event::Usage(Usage {
                    input_tokens: stats.and_then(|s| number(s, "input_tokens")),
                    output_tokens: stats.and_then(|s| number(s, "output_tokens")),
                    cached_input_tokens: stats.and_then(|s| number(s, "cached")),
                    cost_usd: None,
                })];
                if !summary.trim().is_empty() {
                    events.push(Event::Step { text: summary.clone() });
                }
                if text(&value, "status") == Some("success") {
                    events.push(Event::Completed { summary });
                } else {
                    let reason = value.pointer("/error/message").and_then(Value::as_str).unwrap_or("error");
                    events.push(Event::Failed { reason: reason.to_owned() });
                }
                events
            }
            _ => Vec::new(),
        }
    }
}

impl GeminiParser {
    /// The text said before a tool call, as one step. The summary keeps only
    /// what follows the last tool call.
    fn flush(&mut self) -> Vec<Event> {
        let text = std::mem::take(&mut self.message);
        if text.trim().is_empty() { Vec::new() } else { vec![Event::Step { text }] }
    }
}

/// Gemini CLI as an agent-execution provider, read-only through its `plan`
/// approval mode. Its file tools stay inside the folders it is given, but
/// nothing outside the program enforces that, so the scope is advisory.
pub fn gemini(program: PathBuf, env_pass: Vec<String>, allow_untested_version: bool) -> CliProvider {
    CliProvider {
        id: "gemini".into(),
        name: "Gemini CLI".into(),
        program,
        version_args: vec!["--version".into()],
        minimum: Some(GEMINI_MINIMUM),
        allow_untested_version,
        capabilities: with_connectors(capabilities(
            &[ToolClass::Read, ToolClass::Search],
            true,
            false,
            true,
            ScopeSupport::Advisory,
        )),
        dialect: Box::new(Gemini),
        env_pass,
        folder: None,
    }
}

// ----------------------------------------------------------------- Qwen Code

/// Oldest `qwen` the flags below were checked against.
const QWEN_MINIMUM: Version = (0, 30, 6);

/// Qwen Code, headless, in its `plan` approval mode ("analyze only, do not
/// modify files or execute commands"), with only the read tools the policy
/// allows and every customization (hooks, extensions, MCP servers, context
/// files) off. Its `stream-json` output has the Claude Code shape. Checked on
/// 2026-12-19 against `qwen --help` 0.30.6; no agent was run.
struct Qwen;

impl Qwen {
    fn tool_names(authorized: &Authorized) -> Vec<&'static str> {
        let mut names = Vec::new();
        if authorized.allows(ToolClass::Read) {
            names.push("read_file");
        }
        if authorized.allows(ToolClass::Search) {
            names.extend(["grep_search", "glob", "list_directory"]);
        }
        names
    }
}

impl Dialect for Qwen {
    fn args(&self, authorized: &Authorized) -> Vec<OsString> {
        let mut args: Vec<OsString> = ["--output-format", "stream-json", "--approval-mode", "plan", "--safe-mode"]
            .iter()
            .map(OsString::from)
            .collect();
        if !authorized.task().keep_session && authorized.task().resume.is_none() {
            args.push("--chat-recording=false".into());
        }
        for repository in authorized.repositories() {
            args.push("--add-dir".into());
            args.push(repository.path.clone().into_os_string());
        }
        // An empty list would mean the default tools: name one at least.
        let mut tools: Vec<String> = Self::tool_names(authorized).into_iter().map(str::to_owned).collect();
        if tools.is_empty() {
            tools.push("read_file".into());
        }
        // Connectors: `--safe-mode` drops every server from settings and
        // keeps only those of `--mcp-config`; `includeTools` exposes only the
        // read-only tools, and only those are allowed, which plan mode lets
        // through. Every other tool needs a confirmation, which plan mode
        // blocks.
        if !authorized.connectors().is_empty() {
            let servers = serde_json::json!({ "mcpServers": json_servers(authorized) });
            args.push(format!("--mcp-config={servers}").into());
            let ids: Vec<&str> = authorized.connectors().iter().map(|c| c.id.as_str()).collect();
            args.push(format!("--allowed-mcp-server-names={}", ids.join(",")).into());
            let mcp: Vec<String> = authorized
                .connectors()
                .iter()
                .flat_map(|c| c.tools.iter().map(move |tool| format!("mcp__{}__{tool}", c.id)))
                .collect();
            args.push(format!("--allowed-tools={}", mcp.join(",")).into());
            tools.extend(mcp);
        }
        args.push(format!("--core-tools={}", tools.join(",")).into());
        if let Some(session) = &authorized.task().resume {
            args.push(format!("--resume={session}").into());
        }
        if let Some(model) = authorized.task().model.as_deref().filter(|m| !m.trim().is_empty() && *m != "default") {
            args.push(format!("--model={}", model.trim()).into());
        }
        args
    }

    fn parser(&self) -> Box<dyn LineParser> {
        Box::new(ClaudeParser { open: BTreeMap::new(), classify: gemini_class })
    }

    fn check_connectors(&self, authorized: &Authorized) -> Result<(), String> {
        check_json_connectors(authorized, "Qwen Code")
    }
}

/// Qwen Code as an agent-execution provider, read-only. Like Gemini CLI, from
/// which it derives, its scope is advisory.
pub fn qwen(program: PathBuf, env_pass: Vec<String>, allow_untested_version: bool) -> CliProvider {
    CliProvider {
        id: "qwen".into(),
        name: "Qwen Code".into(),
        program,
        version_args: vec!["--version".into()],
        minimum: Some(QWEN_MINIMUM),
        allow_untested_version,
        capabilities: with_connectors(capabilities(
            &[ToolClass::Read, ToolClass::Search],
            true,
            true,
            true,
            ScopeSupport::Advisory,
        )),
        dialect: Box::new(Qwen),
        env_pass,
        folder: None,
    }
}

// -------------------------------------------------------- declared command

/// What a declared program prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Plain text: the final message. Only the exit code confirms the task.
    Text,
    /// One JSON object per line in the `brok-agent-events` shape documented in
    /// `docs/adr/0001-agent-execution-providers.md`.
    Events,
}

/// A command line declared by the user, per mode, with placeholders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    /// Arguments that print the version (`["--version"]`); empty: none.
    pub version_args: Vec<String>,
    /// Arguments per mode. `{scope}` expands to the folder of each repository.
    pub args: BTreeMap<Mode, Vec<String>>,
    /// Added when the task names a model; holds `{model}`.
    pub model_args: Vec<String>,
    /// Added when the task resumes a session; holds `{session}`.
    pub resume_args: Vec<String>,
    pub output: OutputFormat,
    pub tools: BTreeSet<ToolClass>,
    pub scope: ScopeSupport,
    pub reports_tokens: bool,
}

/// Fragments no argument of a read-only template may hold: they widen what the
/// agent may do. A tripwire for mistakes and copied examples, not a sandbox:
/// the real protection is that the user declared and trusted the program, and
/// that a run needs the matching approvals.
const WIDENING: [&str; 11] = [
    "dangerously",
    "bypass",
    "yolo",
    "skip-permissions",
    "full-auto",
    "danger-full-access",
    "workspace-write",
    "acceptedits",
    "approve-for-me",
    "allow-all",
    "auto-approve",
];

const PLACEHOLDERS: [&str; 3] = ["scope", "session", "model"];

impl Template {
    /// Checks the template strictly; a template that fails never runs.
    pub fn validate(&self) -> Result<(), String> {
        if self.args.is_empty() {
            return Err("declare the arguments of at least one mode".into());
        }
        if self.tools.contains(&ToolClass::Other) {
            return Err("the tool class `other` cannot be declared".into());
        }
        for (mode, args) in &self.args {
            check_args(args, "scope", !mode.is_read_only(), mode.name())?;
        }
        check_args(&self.model_args, "model", false, "model_args")?;
        check_args(&self.resume_args, "session", false, "resume_args")?;
        check_args(&self.version_args, "", false, "version_args")?;
        for (list, name, placeholder) in
            [(&self.model_args, "model_args", "{model}"), (&self.resume_args, "resume_args", "{session}")]
        {
            if !list.is_empty() && !list.iter().any(|arg| arg.contains(placeholder)) {
                return Err(format!("`{name}` must use {placeholder}"));
            }
        }
        for (mode, args) in &self.args {
            if !args.iter().any(|arg| arg.contains("{scope}")) && self.scope == ScopeSupport::Enforced {
                return Err(format!("`{}` declares an enforced scope but never passes {{scope}}", mode.name()));
            }
        }
        Ok(())
    }
}

/// Checks one list of arguments. `allowed` is the only placeholder it may use
/// (`""`: none). A placeholder is a whole argument or the end of `--flag=...`;
/// the task is never an argument.
fn check_args(args: &[String], allowed: &str, may_widen: bool, what: &str) -> Result<(), String> {
    for arg in args {
        if arg.is_empty() || arg.len() > 500 || arg.chars().any(char::is_control) {
            return Err(format!("`{what}` has an empty, long or control-character argument"));
        }
        if !may_widen {
            let lower = arg.to_lowercase();
            if let Some(word) = WIDENING.iter().find(|word| lower.contains(*word)) {
                return Err(format!("`{what}`: `{arg}` holds `{word}`, which widens what the agent may do"));
            }
        }
        let mut rest = arg.as_str();
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else {
                return Err(format!("`{what}`: `{arg}` has an unclosed placeholder"));
            };
            let name = &rest[start + 1..start + len];
            if !PLACEHOLDERS.contains(&name) {
                return Err(format!(
                    "`{what}`: unknown placeholder {{{name}}} (use {{scope}}, {{session}} or {{model}})"
                ));
            }
            if name != allowed {
                return Err(format!("`{what}`: {{{name}}} is not allowed here"));
            }
            let whole = &arg[..];
            let placeholder = format!("{{{name}}}");
            let flag_form = whole.starts_with('-')
                && whole.ends_with(&format!("={placeholder}"))
                && whole.matches('{').count() == 1;
            if whole != placeholder && !flag_form {
                return Err(format!("`{what}`: `{arg}` must be exactly {placeholder} or end `--flag={placeholder}`"));
            }
            rest = &rest[start + len + 1..];
        }
    }
    Ok(())
}

struct Declared {
    template: Template,
}

fn expand(arg: &str, placeholder: &str, values: &[OsString]) -> Vec<OsString> {
    let marker = format!("{{{placeholder}}}");
    if !arg.contains(&marker) {
        return vec![arg.into()];
    }
    values
        .iter()
        .map(|value| {
            let mut expanded = OsString::from(arg.strip_suffix(&marker).unwrap_or_default());
            expanded.push(value);
            expanded
        })
        .collect()
}

impl Dialect for Declared {
    fn args(&self, authorized: &Authorized) -> Vec<OsString> {
        let template = &self.template;
        let folders: Vec<OsString> =
            authorized.repositories().iter().map(|r| r.path.clone().into_os_string()).collect();
        let mut args: Vec<OsString> = Vec::new();
        for arg in template.args.get(&authorized.policy().mode).into_iter().flatten() {
            args.extend(expand(arg, "scope", &folders));
        }
        if let Some(model) = authorized.task().model.as_deref().filter(|m| !m.trim().is_empty()) {
            for arg in &template.model_args {
                args.extend(expand(arg, "model", &[model.trim().into()]));
            }
        }
        if let Some(session) = &authorized.task().resume {
            for arg in &template.resume_args {
                args.extend(expand(arg, "session", &[session.into()]));
            }
        }
        args
    }

    fn parser(&self) -> Box<dyn LineParser> {
        match self.template.output {
            OutputFormat::Text => Box::new(TextParser::default()),
            OutputFormat::Events => Box::new(EventsParser),
        }
    }

    fn exit_confirms(&self) -> bool {
        self.template.output == OutputFormat::Text
    }
}

/// Plain text: everything printed is the final message.
#[derive(Default)]
struct TextParser {
    text: String,
}

impl LineParser for TextParser {
    fn line(&mut self, line: &str) -> Vec<Event> {
        if self.text.len() < 64 * 1024 {
            self.text.push_str(line);
            self.text.push('\n');
        }
        Vec::new()
    }

    fn end(&mut self) -> Vec<Event> {
        let text = self.text.trim();
        if text.is_empty() { Vec::new() } else { vec![Event::Step { text: text.to_owned() }] }
    }
}

/// The `brok-agent-events` lines.
struct EventsParser;

impl LineParser for EventsParser {
    fn line(&mut self, line: &str) -> Vec<Event> {
        let Ok(value) = serde_json::from_str::<Value>(line) else { return Vec::new() };
        let owned = |key| text(&value, key).map(str::to_owned);
        let event = match text(&value, "type") {
            Some("started") => Event::Started { session: owned("session") },
            Some("step") => Event::Step { text: owned("text").unwrap_or_default() },
            Some("tool_call") => Event::ToolCall {
                class: owned("class").and_then(|c| ToolClass::parse(&c)).unwrap_or(ToolClass::Other),
                tool: owned("tool").unwrap_or_else(|| "unknown".into()),
                target: owned("target"),
                outcome: match text(&value, "outcome") {
                    Some("started") => Outcome::Started,
                    Some("failed") => Outcome::Failed,
                    Some("denied") => Outcome::Denied,
                    _ => Outcome::Done,
                },
            },
            Some("approval_needed") => Event::ApprovalNeeded {
                gate: match text(&value, "gate") {
                    Some("write") => Gate::Write,
                    Some("network") => Gate::Network,
                    Some("connector") => Gate::Connector,
                    Some("destructive") => Gate::Destructive,
                    _ => Gate::Command,
                },
                detail: owned("detail").unwrap_or_default(),
            },
            Some("usage") => Event::Usage(Usage {
                input_tokens: number(&value, "input_tokens"),
                output_tokens: number(&value, "output_tokens"),
                cached_input_tokens: number(&value, "cached_input_tokens"),
                cost_usd: value.get("cost_usd").and_then(Value::as_f64),
            }),
            Some("completed") => Event::Completed { summary: owned("summary").unwrap_or_default() },
            Some("failed") => Event::Failed { reason: owned("reason").unwrap_or_else(|| "failed".into()) },
            _ => return Vec::new(),
        };
        vec![event]
    }
}

/// A program the user declared, run with a validated template. `id` is the
/// name it was declared under.
pub fn command(id: &str, program: PathBuf, template: Template, env_pass: Vec<String>) -> Result<CliProvider, String> {
    template.validate()?;
    let capabilities = Capabilities {
        contract: CONTRACT_VERSION,
        modes: template.args.keys().copied().collect(),
        tools: template.tools.clone(),
        structured_output: template.output == OutputFormat::Events,
        session_resume: !template.resume_args.is_empty(),
        reports_tokens: template.reports_tokens,
        scope: template.scope,
        connectors: false,
    };
    Ok(CliProvider {
        id: id.to_owned(),
        name: id.to_owned(),
        program,
        version_args: template.version_args.iter().map(OsString::from).collect(),
        minimum: None,
        allow_untested_version: false,
        capabilities,
        dialect: Box::new(Declared { template }),
        env_pass,
        folder: None,
    })
}

#[cfg(test)]
impl CliProvider {
    /// Runs in `folder` instead of the cache folder, so tests leave the user's alone.
    pub(crate) fn in_folder(mut self, folder: PathBuf) -> CliProvider {
        self.folder = Some(folder);
        self
    }
}

#[cfg(all(test, unix))]
mod tests;
