//! Wiring of agent-execution providers to the bus (brokspace/brok-agent#28).
//!
//! Off unless the user switched a provider on in their **own** configuration
//! (`agent-exec.json` in the brokspace config folder: `$BROK_CONFIG_DIR`,
//! else `$XDG_CONFIG_HOME/brokspace`, else `~/.config/brokspace`). A
//! repository's `brok.yml` cannot declare or enable one: it must not be able
//! to start a program on the machine. With no file, or nothing enabled, the
//! agent does not subscribe to the topics below and behaves as before.
//!
//! ```json
//! { "providers": { "claude": { "kind": "claude", "enabled": true } } }
//! ```
//!
//! Topics:
//!
//! - `agent:exec.list` (request) → reply `agent:exec.listed`
//!   `{contract, providers: [{id, state, version?, reason?, modes?}]}`.
//! - `agent:exec` (request) `{task_id, provider, prompt, mode?, level?,
//!   workspace?, repositories?, accept_advisory_scope?, wall_seconds?, model?,
//!   connectors?, approved?}`. `connectors` are ids of integrations switched
//!   on under `connectors` in `agent-exec.json` (see [`integration`]); they
//!   need `approved: ["connector"]` (or a level that proceeds) and a provider
//!   that takes connectors (Claude Code, Codex, Gemini CLI, Qwen Code).
//!   → reply `agent:exec.result` (see [`result_json`]). `mode` is `read-only`
//!   (default), `plan` or `edit` (only for a provider with `edit: true`; see
//!   below). `repositories` are ids: `workspace` (this workspace, the default)
//!   or a Meta Workspace member brok told the agent about; never a path.
//! - **Edit runs** ([`super::edit`]) work in isolated git worktrees. They need
//!   the write gate (`approved: ["write"]`, or a level that proceeds), and a
//!   connector tool that writes needs its own entry in `approved_tools`
//!   (`["connector/tool"]`). A completed run with changes publishes, on
//!   `agent:exec.event`, a `tool` event `{task_id, id, name: "apply_changes",
//!   input_summary, writes: [{repository, path, change, diff}]}` and an
//!   `approval_required` event `{task_id, id}` (the shapes of brok's
//!   `--allow-writes` protocol), and the reply carries `proposal: {id,
//!   writes}`. Nothing is applied until `agent:exec.approval` `{id, decision:
//!   "approve" | "reject"}` → reply `agent:exec.approval.result` `{id,
//!   decision, status: "applied" | "rejected" | "unknown" | "failed",
//!   branches?}`. Approving commits to a new branch `brok/exec/<task id>`;
//!   the user's working tree is never touched.
//! - `agent:exec.event` (published) `{type: "task", event: "started" |
//!   "finished", task: {id, provider, mode, status?}}` and `{type: "step",
//!   task_id, kind: "tool" | "message" | "approval", ...}` with names and
//!   short targets only, never the prompt or the transcript.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use brok_sdk::{BrokClient, Event as BusEvent, Topic};
use serde::Deserialize;
use serde_json::{Value, json};

use super::connector::ConnectorRegistry;
use super::declaration::{self, Declarations};
use super::edit::{self, Pending, Proposal, Sandbox};
use super::event::{Event, Status, TaskResult};
use super::integration::{self, ConnectorEntry};
use super::policy::{self, Budget, Gate, Level, Policy, Refusal};
use super::{Availability, Cancel, Mode, ProviderRegistry, Repository, Scope, Task, ToolClass};

pub const EXEC: &str = "agent:exec";
pub const EXEC_RESULT: &str = "agent:exec.result";
pub const EXEC_EVENT: &str = "agent:exec.event";
pub const PROVIDERS: &str = "agent:exec.list";
pub const PROVIDERS_RESULT: &str = "agent:exec.listed";
pub const APPROVAL: &str = "agent:exec.approval";
pub const APPROVAL_RESULT: &str = "agent:exec.approval.result";
/// The file, in the user's brokspace config folder.
pub const CONFIG_FILE: &str = "agent-exec.json";
/// Id of the current workspace in `repositories`.
pub const THIS_WORKSPACE: &str = "workspace";
/// Meta Workspace id when the caller names none (brok#108 is not final).
pub const LOCAL_WORKSPACE: &str = "local";

/// The user's config folder, as brok finds it.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BROK_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| Path::new(d).is_absolute()) {
        return Some(PathBuf::from(dir).join("brokspace"));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join("brokspace"))
}

/// What `agent-exec.json` holds.
pub struct Config {
    pub providers: Declarations,
    /// Integrations installed with `brok integration`, switched on for agents.
    pub connectors: BTreeMap<String, ConnectorEntry>,
}

/// Reads the declarations from `dir`. `Ok(None)` when there is no file.
pub fn load(dir: &Path) -> Result<Option<Config>, String> {
    let path = dir.join(CONFIG_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let value: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(object) = value.as_object() else { return Err(format!("{}: expected an object", path.display())) };
    if let Some(unknown) = object.keys().find(|key| *key != "providers" && *key != "connectors") {
        return Err(format!("{}: unknown key `{unknown}`", path.display()));
    }
    let providers = Declarations::from_value(object.get("providers").unwrap_or(&json!({})))?;
    let connectors = match object.get("connectors") {
        None => BTreeMap::new(),
        Some(value) => {
            serde_json::from_value(value.clone()).map_err(|e| format!("{}: connectors: {e}", path.display()))?
        }
    };
    Ok(Some(Config { providers, connectors }))
}

/// What the agent runs tasks with.
pub struct Service {
    registry: ProviderRegistry,
    connectors: ConnectorRegistry,
    root: PathBuf,
    members: Vec<(String, PathBuf)>,
    /// Edit proposals waiting for a decision.
    pending: std::sync::Mutex<Pending>,
    /// Where edit worktrees go; `None`: the user's cache folder.
    worktrees: Option<PathBuf>,
}

impl Service {
    /// `None` when nothing is switched on: the agent then does not listen.
    pub fn from_config(dir: Option<&Path>, root: &Path, members: Vec<(String, PathBuf)>) -> Option<Service> {
        let config = match dir.map(load) {
            Some(Ok(Some(config))) => config,
            Some(Err(e)) => {
                tracing::warn!("agent-execution providers disabled: {e}");
                return None;
            }
            _ => return None,
        };
        let built = declaration::build(&config.providers, root);
        for (name, why) in &built.skipped {
            tracing::warn!(provider = %name, "agent-execution provider skipped: {why}");
        }
        if built.registry.is_empty() {
            return None;
        }
        tracing::info!(providers = ?built.registry.ids(), "agent-execution providers ready");
        let mut service = Service::new(built.registry, root.to_path_buf(), members);
        let (connectors, skipped) = integration::connectors(&config.connectors, root);
        for (name, why) in skipped {
            tracing::warn!(connector = %name, "integration not handed to agents: {why}");
        }
        for connector in connectors {
            if let Err(why) = service.connectors.register(Arc::new(connector)) {
                tracing::warn!("integration not handed to agents: {why}");
            }
        }
        Some(service)
    }

    pub fn new(registry: ProviderRegistry, root: PathBuf, members: Vec<(String, PathBuf)>) -> Service {
        Service {
            registry,
            connectors: ConnectorRegistry::empty(),
            root,
            members,
            pending: std::sync::Mutex::new(Pending::default()),
            worktrees: None,
        }
    }

    /// `{contract, providers: [...]}`; runs each `--version` only.
    pub async fn providers(&self) -> Value {
        let mut list = Vec::new();
        for id in self.registry.ids() {
            let provider = self.registry.get(&id).expect("listed");
            list.push(match provider.detect().await {
                Availability::Available { version, capabilities } => {
                    let modes: Vec<_> = capabilities.modes.iter().map(|m| m.name()).collect();
                    json!({ "id": id, "state": "available", "version": version, "modes": modes })
                }
                Availability::Unsupported { version, reason } => {
                    json!({ "id": id, "state": "unsupported", "version": version, "reason": reason })
                }
                Availability::Unavailable(reason) => json!({ "id": id, "state": "unavailable", "reason": reason }),
            });
        }
        json!({ "contract": super::CONTRACT_VERSION, "providers": list })
    }

    /// Checks the request, runs it and returns the reply; `emit` gets the
    /// progress events.
    pub async fn run(&self, request: &Value, emit: &mut (dyn FnMut(Value) + Send), cancel: Cancel) -> Value {
        let request = match serde_json::from_value::<ExecRequest>(request.clone()) {
            Ok(request) => request,
            Err(e) => return refused(None, "invalid", &format!("malformed agent:exec payload: {e}")),
        };
        let task_id = request.task_id.clone();
        let prepared = match self.prepare(&request) {
            Ok(prepared) => prepared,
            Err((code, why)) => return refused(Some(&task_id), code, &why),
        };
        let Some(provider) = self.registry.get(&request.provider) else {
            return refused(
                Some(&task_id),
                "unknown_provider",
                &format!("no provider `{}` is enabled", request.provider),
            );
        };
        let capabilities = match provider.detect().await {
            Availability::Available { capabilities, .. } => capabilities,
            Availability::Unsupported { reason, .. } => return refused(Some(&task_id), "unsupported", &reason),
            Availability::Unavailable(reason) => return refused(Some(&task_id), "unavailable", &reason),
        };
        let (policy, task) = prepared;
        let authorized = match policy::authorize(provider.id(), &capabilities, &policy, &task, &self.connectors) {
            Ok(authorized) => authorized,
            Err(refusal) => {
                let code = match &refusal {
                    Refusal::NeedsApproval(_) => "needs_approval",
                    Refusal::Unsupported(_) => "unsupported",
                    _ => "invalid",
                };
                return refused(Some(&task_id), code, &refusal.to_string());
            }
        };
        let mode = policy.mode.name();
        let sandbox = if policy.mode == Mode::Edit {
            match self.sandbox(&task_id, authorized.repositories()) {
                Ok(sandbox) => Some(sandbox),
                Err(why) => return refused(Some(&task_id), "unavailable", &why),
            }
        } else {
            None
        };
        // An edit run is authorized again over its worktrees: the same
        // checks, with the isolated folders as the scope.
        let authorized = match &sandbox {
            Some(sandbox) => {
                let isolated =
                    Policy { scope: Scope { repositories: sandbox.scope(), ..policy.scope.clone() }, ..policy };
                match policy::authorize(provider.id(), &capabilities, &isolated, &task, &self.connectors) {
                    Ok(authorized) => authorized,
                    Err(refusal) => {
                        sandbox.remove();
                        return refused(Some(&task_id), "invalid", &refusal.to_string());
                    }
                }
            }
            None => authorized,
        };
        emit(
            json!({ "type": "task", "event": "started", "task": { "id": task_id, "provider": provider.id(), "mode": mode } }),
        );
        let result = {
            let mut sink = |event: Event| {
                if let Some(step) = step_json(&task_id, &event) {
                    emit(step);
                }
            };
            provider.run(&authorized, &mut sink, cancel).await
        };
        let mut reply = result_json(&result);
        if let Some(sandbox) = sandbox {
            reply["proposal"] = self.propose(sandbox, &result, emit);
        }
        emit(json!({
            "type": "task", "event": "finished",
            "task": { "id": task_id, "provider": provider.id(), "mode": mode, "status": result.status.name() },
        }));
        reply
    }

    /// Worktrees for an edit run, outside the workspace.
    fn sandbox(&self, task_id: &str, repositories: &[Repository]) -> Result<Sandbox, String> {
        let mut pending = self.pending.lock().expect("pending lock");
        pending.expire();
        if pending.is_full() {
            return Err(format!("{} edit proposals are waiting for a decision: decide those first", edit::MAX_PENDING));
        }
        drop(pending);
        let parent = match &self.worktrees {
            Some(folder) => folder.clone(),
            None => crate::cli::run_folder().ok_or("no cache folder for the worktrees: set HOME")?.join("worktrees"),
        };
        std::fs::create_dir_all(&parent).map_err(|e| format!("cannot prepare {}: {e}", parent.display()))?;
        let parent = crate::cli::canonical(&parent);
        if repositories.iter().any(|r| parent.starts_with(&r.path)) {
            return Err(format!("{} is inside a repository of the scope", parent.display()));
        }
        Sandbox::create(task_id, repositories, &parent)
    }

    /// Turns what a completed edit run changed into a proposal waiting for
    /// approval. Anything else (a failed, partial or unconfirmed run, no
    /// change, too many files) leaves nothing behind.
    fn propose(&self, sandbox: Sandbox, result: &TaskResult, emit: &mut (dyn FnMut(Value) + Send)) -> Value {
        if result.status != Status::Completed {
            sandbox.remove();
            return Value::Null;
        }
        let writes = match sandbox.collect() {
            Ok(writes) => writes,
            Err(why) => {
                sandbox.remove();
                return json!({ "status": "failed", "reason": crate::guardrails::redact_secrets(&why).0 });
            }
        };
        if writes.is_empty() {
            sandbox.remove();
            return json!({ "status": "no_changes" });
        }
        if writes.len() > edit::MAX_WRITES {
            sandbox.remove();
            return json!({ "status": "rejected", "reason": "too_many_writes", "files": writes.len() });
        }
        let proposal = Proposal::new(sandbox, writes, result.summary.clone().unwrap_or_default());
        let tool = proposal.tool_event();
        emit(tool.clone());
        emit(proposal.approval_required());
        let reply = json!({ "status": "approval_required", "id": proposal.id, "writes": tool["writes"],
                            "input_summary": tool["input_summary"] });
        self.pending.lock().expect("pending lock").insert(proposal);
        reply
    }

    /// Answers `agent:exec.approval`: applies or drops a proposal.
    pub fn decide(&self, request: &Value) -> Value {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Decision {
            id: String,
            decision: String,
            #[serde(default)]
            #[allow(dead_code)]
            reason: Option<String>,
        }
        let Ok(decision) = serde_json::from_value::<Decision>(request.clone()) else {
            return json!({ "status": "invalid", "reason": "expected {id, decision: approve | reject}" });
        };
        let approve = match decision.decision.as_str() {
            "approve" => true,
            "reject" => false,
            _ => return json!({ "id": decision.id, "status": "invalid", "reason": "decision is approve or reject" }),
        };
        self.pending.lock().expect("pending lock").decide(&decision.id, approve)
    }

    fn prepare(&self, request: &ExecRequest) -> Result<(Policy, Task), (&'static str, String)> {
        let mode = Mode::parse(request.mode.as_deref().unwrap_or("read-only"))
            .ok_or(("invalid", "`mode` is read-only, plan or edit".to_owned()))?;
        let level = match request.level.as_deref() {
            None => Level::Default,
            Some(text) => Level::parse(text).ok_or(("invalid", format!("unknown level `{text}`")))?,
        };
        let ids = if request.repositories.is_empty() {
            vec![THIS_WORKSPACE.to_owned()]
        } else {
            request.repositories.clone()
        };
        let mut repositories = Vec::new();
        for id in &ids {
            let path = if id == THIS_WORKSPACE {
                self.root.clone()
            } else {
                self.members
                    .iter()
                    .find(|(member, _)| member == id)
                    .map(|(_, root)| root.clone())
                    .ok_or(("invalid", format!("`{id}` is neither `workspace` nor a member of this Meta Workspace")))?
            };
            repositories.push(Repository { id: id.clone(), path });
        }
        let scope =
            Scope { workspace: request.workspace.clone().unwrap_or_else(|| LOCAL_WORKSPACE.into()), repositories };
        let mut policy = Policy::read_only(level, scope);
        policy.mode = mode;
        if mode == Mode::Edit {
            policy.allowed_tools.insert(ToolClass::Write);
        }
        policy.approved_tools = request.approved_tools.iter().cloned().collect();
        if !request.connectors.is_empty() {
            policy.allowed_tools.insert(ToolClass::Connector);
            policy.connectors = request.connectors.clone();
        }
        for gate in &request.approved {
            // Only the connector and write gates can be approved through the
            // bus: commands and the network stay out of reach of a request. A
            // write approval only lets an edit run change its own worktrees;
            // applying the changes needs a decision on the proposal.
            match gate.as_str() {
                "connector" => policy.approved.insert(Gate::Connector),
                "write" if mode == Mode::Edit => policy.approved.insert(Gate::Write),
                other => return Err(("invalid", format!("`{other}` cannot be approved in a request"))),
            };
        }
        policy.accept_advisory_scope = request.accept_advisory_scope;
        if let Some(seconds) = request.wall_seconds {
            policy.budget = Budget { wall: Duration::from_secs(seconds), ..Budget::default() };
        }
        let task = Task {
            id: request.task_id.clone(),
            prompt: request.prompt.clone(),
            resume: None,
            keep_session: false,
            model: request.model.clone(),
        };
        Ok((policy, task))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecRequest {
    task_id: String,
    provider: String,
    prompt: String,
    mode: Option<String>,
    level: Option<String>,
    workspace: Option<String>,
    #[serde(default)]
    repositories: Vec<String>,
    #[serde(default)]
    accept_advisory_scope: bool,
    wall_seconds: Option<u64>,
    model: Option<String>,
    /// Ids of connectors (installed integrations) to hand to the agent.
    #[serde(default)]
    connectors: Vec<String>,
    /// Approvals the user gave for this task: `connector`, and `write` for
    /// an edit run.
    #[serde(default)]
    approved: Vec<String>,
    /// Connector tools that write, approved one by one: `connector/tool`.
    #[serde(default)]
    approved_tools: Vec<String>,
}

fn refused(task_id: Option<&str>, code: &str, reason: &str) -> Value {
    let (reason, _) = crate::guardrails::redact_secrets(reason);
    json!({ "task_id": task_id, "status": "refused", "code": code, "reason": reason })
}

/// A progress event for the bus: names and short targets only.
fn step_json(task_id: &str, event: &Event) -> Option<Value> {
    match event {
        Event::ToolCall { class, tool, target, outcome } => Some(json!({
            "type": "step", "task_id": task_id, "kind": "tool", "class": class.name(), "tool": tool,
            "target": target.as_deref().map(short), "outcome": format!("{outcome:?}").to_lowercase(),
        })),
        Event::ApprovalNeeded { gate, detail } => Some(json!({
            "type": "step", "task_id": task_id, "kind": "approval", "gate": gate.name(), "detail": short(detail),
        })),
        Event::Step { .. } => Some(json!({ "type": "step", "task_id": task_id, "kind": "message" })),
        _ => None,
    }
}

fn short(text: &str) -> String {
    let (masked, _) = crate::guardrails::redact_secrets(text);
    masked.chars().take(240).collect()
}

/// The reply of `agent:exec`: the [`TaskResult`] fields, bounded and redacted.
pub fn result_json(result: &TaskResult) -> Value {
    let tools: Vec<Value> = result
        .tool_calls
        .iter()
        .map(|t| json!({ "class": t.class.name(), "tool": t.tool, "target": t.target, "outcome": format!("{:?}", t.outcome).to_lowercase() }))
        .collect();
    let approvals: Vec<Value> =
        result.approvals_needed.iter().map(|(gate, detail)| json!({ "gate": gate.name(), "detail": detail })).collect();
    let usage = result.usage.map(|u| {
        json!({ "input_tokens": u.input_tokens, "output_tokens": u.output_tokens, "cached_input_tokens": u.cached_input_tokens, "cost_usd": u.cost_usd })
    });
    json!({
        "task_id": result.task_id, "provider": result.provider, "workspace": result.workspace,
        "repositories": result.repositories, "mode": result.mode.name(), "status": result.status.name(),
        "confirmation": result.confirmation.map(|c| format!("{c:?}")), "summary": result.summary,
        "reason": result.reason, "usage": usage, "tool_calls": tools, "tool_calls_omitted": result.tool_calls_omitted,
        "steps": result.steps, "approvals_needed": approvals, "violations": result.violations,
        "over_token_budget": result.over_token_budget, "redactions": result.redactions, "duration_ms": result.duration_ms,
        "completed": result.status == Status::Completed,
    })
}

/// Serves `agent:exec` and `agent:exec.providers` for one request.
pub async fn handle(client: BrokClient, service: Arc<Service>, request: BusEvent) {
    let (topic, payload) = if request.topic.as_str() == PROVIDERS {
        (PROVIDERS_RESULT, service.providers().await)
    } else if request.topic.as_str() == APPROVAL {
        let service = service.clone();
        let payload = request.payload.clone();
        // Git work: off the async threads.
        let reply = tokio::task::spawn_blocking(move || service.decide(&payload))
            .await
            .unwrap_or_else(|_| json!({ "status": "failed", "reason": "the decision could not be applied" }));
        (APPROVAL_RESULT, reply)
    } else {
        let events_client = client.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let forward = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if let Ok(topic) = Topic::new(EXEC_EVENT) {
                    let _ = events_client.publish(BusEvent::new(topic, event)).await;
                }
            }
        });
        let mut emit = move |event: Value| {
            let _ = tx.send(event);
        };
        let reply = service.run(&request.payload, &mut emit, Cancel::never()).await;
        drop(emit);
        let _ = forward.await;
        (EXEC_RESULT, reply)
    };
    if let Ok(topic) = Topic::new(topic)
        && let Err(e) = client.publish(BusEvent::new(topic, payload).in_reply_to(&request)).await
    {
        tracing::warn!(error = %e, "cannot deliver the agent:exec reply");
    }
}

/// Topics to subscribe to when the service is on.
pub fn topics() -> BTreeSet<&'static str> {
    BTreeSet::from([EXEC, PROVIDERS, APPROVAL])
}

#[cfg(all(test, unix))]
mod tests;
