# 0001. Agent-execution providers: a capability-based contract, read-only adapters, a slot for connectors

- **Status**: Accepted
- **Date**: 2026-12-10
- Issue: brokspace/brok-agent#28. Coordinates with brokspace/brok#75 and #77 (levels, `/work`), #87 (Hub MCP connectors), #108 (Meta Workspace scope).
- Numbering is local to brok-agent. Brok-wide decisions are in [brok/docs/adr](https://github.com/brokspace/brok/tree/main/docs/adr).

## Context

Coding agents call Brokspace today (`brok mcp`, brok ADR 0006). Brokspace asking an installed coding agent to do a bounded task is the opposite direction. The maintainer decided on 2026-12-10 to implement it and to prepare the system for the features that arrive when connector-type shards (MCP, brok#87) are ready. Three things are easy to confuse and are kept apart:

| Thing | What it is | Where |
|---|---|---|
| Model backend | answers a prompt; `kind: cli` providers run an agent CLI in an empty folder with tools off | `src/cli.rs`, `src/llm.rs` |
| Context provider | read-only source of engineering context (Entire) | `src/provider.rs` |
| **Agent-execution provider** | an agent that works on a task inside repositories | `src/agent_exec/` (this ADR) |
| **Tool connector** | a source of tools (MCP "integration") a shard brings; never runs a task | `src/agent_exec/connector.rs` |

## Decisions

1. **A capability-based contract, version 1** (`CONTRACT_VERSION`). `AgentProvider` has three parts: `id`, `detect` (installed? which version? `Capabilities`: modes, tool classes, structured output, session resume, token reporting, scope support, connectors) and `run`. Nothing is probed by running a task; `detect` runs the agent's `--version` only.
2. **Refuse, never change.** A request the provider cannot do (a mode, a tool class, resuming, a token budget it cannot check, connectors) is refused with `Refusal::Unsupported`. It is not narrowed or widened silently. A version older than the one the adapter was checked against is `Unsupported` unless the user sets `allow_untested_version`.
3. **The policy envelope is mandatory and unforgeable.** `run` takes an `Authorized`, which only `policy::authorize` builds. The envelope: level, mode, scope (one Meta Workspace id and named repositories with canonical folders; never "the machine"), allowed tool classes, budget (wall time, output bytes, optional tokens, always bounded) and the approvals already given. Invalid scopes, roots and the home folder, relative paths, repeated ids and over-long budgets are rejected.
4. **Levels map to approvals, and never grant a permission.** The mapping follows brok `docs/levels.md`:

   | Gate | default | guided | copilot | autonomous |
   |---|---|---|---|---|
   | write | ask | ask | ask unless the plan was approved | proceed (inside the allowed tools) |
   | command | ask | ask | ask unless the plan was approved | proceed (inside the allowed tools) |
   | network | ask | ask | ask | ask |
   | connector tool | ask | ask | ask | ask |
   | destructive | per action | per action | per action | per action |

   "Proceed" means the level adds no question; the action still has to be inside the caller's `allowed_tools`, mode and scope. A destructive action cannot be approved in advance (`authorize` rejects it in `approved`). Default is as careful as guided: agent runs are new, and "no level" must not mean "more autonomy". A read-only run with read and search tools needs no approval at any level.
5. **Non-interactive agents cannot ask mid-run**, so an approval is a stop: the agent is told (in words and by its own flags) what it may not do, and if it needed something else the result is `NeedsApproval` with the gate and a short detail. The caller asks the user and starts a new run with the gate in `approved`.
6. **A normalized event and result model.** Adapters turn their format into `Event`s (started, step, tool call, approval needed, usage, completed, failed). `Recorder` builds the `TaskResult` and is the single place that decides the status: `Completed` only when the provider confirmed it (its structured output, or, for a plain-text program, a clean exit, and the result says which: `Confirmation`) and the process exited cleanly; a clean exit with no completion is `Unconfirmed`; a failed or crashed run is `Failed` even if it printed a completion; a tool outside the policy fails the run; `TimedOut`, `Cancelled`, `Unavailable` are their own statuses. Usage fields the provider did not report stay `None`; a token overrun is flagged (`over_token_budget`), not hidden. A result keeps a bounded redacted summary, counts and tool names with a short target, not the transcript. A session id is reported only if the task asked to keep the session; otherwise the agent is told not to store it.
7. **Secrets stay out.** The agent process gets a cleared environment plus an allowlist of locations (`PATH`, `HOME`, `XDG_*`, `CODEX_HOME`, `CLAUDE_CONFIG_DIR`, temp folders), and only the variable **names** a user declares in `env_pass`; values are never stored or logged (`BROK_*`, the bus token, is refused). Proxy variables and API keys are not passed unless declared. The prompt and everything recorded go through `redact_secrets`. The agent runs in an empty folder of the user's (`agent-cli/exec` in the cache folder), never in a repository, so a repository's own settings, hooks and `.mcp.json` do not apply (GHSA-86m2-wmrp-w75g). An agent program inside a repository of the scope is not run.
8. **Adapters, read-only only, all off by default.** Claude Code and Codex expose documented non-interactive, structured modes; both are implemented for `read-only`. Flags were checked on 2026-12-10 against `claude --help` (2.1.337), `codex exec --help` (0.169.0) and the vendors' non-interactive documentation. No agent was run: the tests parse fixtures shaped like the documented events and run fake programs.
   - **Claude Code**: `-p --output-format stream-json --verbose --setting-sources user --strict-mcp-config --disable-slash-commands --permission-prompts none --permission-mode dontAsk --tools Read,Grep,Glob --add-dir <repository>...` (plus `--no-session-persistence` unless the session is kept, `--resume`, `--model=`). Its own permission system confines it to the folders given: scope `Enforced`. Session resume and token reporting are available.
   - **Codex**: `exec --json --skip-git-repo-check --sandbox read-only --ephemeral --ignore-user-config --ignore-rules -c approval_policy=never -c web_search=disabled ...`, prompt on stdin. Its read-only sandbox lets it read the whole machine and it reads files through sandboxed commands (reported as `read` calls named `command_execution`): the scope is `Advisory`, and a policy must set `accept_advisory_scope` by name to use it. No resume (`--ephemeral`). Codex documents `turn.failed` and `error` events only by name; they are read defensively and a completion needs `turn.completed`.
   - Not offered in this release for either: `plan` mode (the semantics of Claude Code's plan mode under `--tools` were not verified without a real run), `edit` mode (needs the `/work` approvals, brok#77), web and shell tools, connectors. Requests for them are refused. Gemini CLI, Qwen Code and editor-embedded agents were not evaluated: no documented structured read-only mode was checked.
   - **Generic command provider** for any other agent: a declared template per mode, validated strictly (absolute program outside the workspace and repositories; arguments with only the placeholders `{scope}` (one argument per repository), `{model}` and `{session}`, each a whole argument or the end of `--flag=...`; the task is never an argument; no widening fragments such as `--yolo`, `bypass`, `dangerously`, `full-auto`, `danger-full-access`, `workspace-write`, `acceptEdits` in a read-only template). Output is plain `text` (confirmed by exit code only) or `events`, JSON lines: `started{session}`, `step{text}`, `tool_call{class,tool,target,outcome}`, `approval_needed{gate,detail}`, `usage{input_tokens,output_tokens,cached_input_tokens,cost_usd}`, `completed{summary}`, `failed{reason}`. The validation is a tripwire, not a sandbox: the protection is that the user declared and trusted the program.
9. **Opt in, per provider.** `Declarations` (kind `claude`, `codex` or `command`) parses with `deny_unknown_fields`; `enabled` defaults to false; a provider not enabled is not even looked up. With no declaration the registry is empty and nothing changes. A declaration names a program that runs as the user, so it must come from the user's own configuration or be approved with `brok trust`, never from a repository's `brok.yml` alone.
10. **The connector slot.** `ToolConnector` (id, kind, tools, required secret names, availability, invoke) and `ConnectorRegistry` exist and are empty, with a fake for tests. No adapter takes connectors yet (`Capabilities::connectors` is false), so a policy that names one is refused. What is already decided, independent of brok#87: tool text from a connector is untrusted (cleaned and bounded, never put in a prompt as instructions); only secret **names** are declared; a policy must name each connector and allow the `connector` class; a connector tool is always behind the connector gate; a tool that is not read-only also needs an edit run with the write approval. When brok#87 defines install, trust and start, its shard implements the trait and adapters that can pass MCP servers to their agent turn the capability on.
11. **Not wired.** No setting, bus topic or command starts any of this; `agent:ask`, runs and reviews are unchanged. The caller is `/work` (brok#77). Wiring it is a separate change that must add the setting, take declarations only from user-level configuration, decide the manifest `permissions.process` entries (a one-way door for users who granted consent; call it out in that PR) and publish the task state on the bus.
12. **Where the contract lives.** Since #194 (2026-12-20) it is in `brok-sdk` 0.10.0 as `brok_sdk::agent_execution`, so a shard can implement a provider: the trait, capabilities, modes, scope and task, the cancel token and registry, the policy envelope with `authorize` and `Authorized`, the events with `Recorder` and `TaskResult`, the connector slot, and the `brok-agent-events` JSON lines (`wire`). `Authorized` still cannot be forged: its fields are private to the SDK and only `authorize` builds one. Secret masking is passed in as a `Redactor` (brok-agent passes `redact_secrets`), so the SDK holds no masking rules. brok-agent re-exports the types at their old paths (`src/agent_exec/{mod,policy,event,connector}.rs`) and keeps the adapters, the process runner, the edit worktrees, `brok integration` and the bus service. A change to the contract is now a brok-sdk release first.

## Acceptance criteria of the issue

| Criterion | State |
|---|---|
| Versioned contract, separate from source control and context providers | Done (`CONTRACT_VERSION` 1) |
| Capability negotiation and unsupported behaviour documented | Done (decisions 1 and 2) |
| Evaluate Claude Code, Codex and other agents using official interfaces | Claude Code and Codex evaluated against their documented interfaces; others not evaluated |
| Implement an integration only if stable | Two read-only adapters and a generic provider, off by default; flags checked against `--help` and docs, **not** against a real run |
| Approval boundaries for writes, commands, network, destructive | Done in the contract (`authorize`, `NeedsApproval`, violations); enforced end to end only once wired |
| Secrets outside manifests and logs | Done (names only, clean environment, redaction) |
| Associate tasks with a Meta Workspace and explicit repository scope | The envelope carries a workspace id and named repositories; the Meta Workspace identity model (brok#108) is not final, so the id is an opaque string |
| Record status without claiming unconfirmed success | Done (`Recorder`) |
| Existing direct agent/MCP workflows keep working | Nothing is wired |
| Contract tests and unavailable/failed provider tests | Done with fake programs, no network |

Remaining, so the issue stays open: wiring (setting, `/work` caller, status on the bus), a verification run of each adapter against a real agent, `plan` and `edit` modes, the Meta Workspace id from brok#108, connectors when brok#87 lands, moving the contract to `brok-sdk`.

### Update 2026-12-18 (wiring, verification, plan mode)

- **Wired, opt-in.** Providers are declared only in the user's own `agent-exec.json` in the brokspace config folder (`$BROK_CONFIG_DIR`, else `$XDG_CONFIG_HOME/brokspace`, else `~/.config/brokspace`), never in a repository's `brok.yml`. With no file or nothing enabled the agent does not even subscribe. When on: `agent:exec.list` → `agent:exec.listed` (detect results), `agent:exec` → `agent:exec.result` (the `TaskResult`, or `status: "refused"` with a code), and progress on `agent:exec.event` (task started/finished, tool, message and approval steps: names and short targets, never the prompt). Repositories are ids (`workspace`, or a Meta Workspace member brok announced), never paths. `src/agent_exec/service.rs`.
- **`plan` mode** for Claude Code and Codex: the same read-only flags and tools, plus an instruction to answer with a plan. **`edit` stays refused** (conservative: writes need the approval flow of brok#152, whose brok side is `--allow-writes`; no adapter runs an agent with write tools).
- **Verified against real agents** on 2026-12-18 with the ignored test `real_agent_read_only_run` (`BROK_AGENT_EXEC_REAL=claude|codex`): Claude Code 2.1.353 and Codex 0.169.0, read-only and plan, both `completed` with `ProviderReported`, one read tool call, nothing written in the repository.
- **Meta Workspace id**: still opaque; the caller passes `workspace`, default `local`, until brok#108 is final.
- Still open: the `/work` caller in brok (brok#77), connectors via `brok integration` (brok#87), moving the contract to `brok-sdk` (not needed until a shard implements a provider), other agents (Gemini CLI, Qwen Code).

## Consequences

- A newer agent can change its flags or events; the minimum version and the defensive parsers contain it, and an agent that stops confirming completion shows as `Unconfirmed`, not as success.
- A recorded tool call of a class the policy did not allow fails the run after the fact: the agent's own limits are the first line, this is the second, and neither is a sandbox (a Codex run can read what the user can read).
- Revisit the level table when brok#77 defines checkpoints in detail, and the network and connector gates when brok#87 defines connector trust.

## Update 2026-12-19: Gemini CLI and Qwen Code (#183)

- `kind: gemini` and `kind: qwen`, read-only and plan only, off by default. Both run headless with the prompt on stdin, `--output-format stream-json` and `--approval-mode plan` (the vendors' read-only mode). Gemini also gets `--extensions none`; Qwen gets `--safe-mode` (no hooks, extensions, MCP servers or context files), `--core-tools` limited to the allowed read/search tools and no chat recording.
- Flags checked against `gemini --help` 0.74.1 and `qwen --help` 0.30.6 and the event shapes in their published bundles; no agent was run (no account on the test machine). The ignored real-run test is not yet run for them.
- Scope is **advisory** for both (nothing outside the program confines the tools), so a policy must accept that by name, as for Codex. Gemini does not offer session resume: its `--resume` takes an index, not the reported session id.
## Update 2026-12-19: edit mode, approval first (#194)

The maintainer asked for `edit` mode on 2026-12-19. Decision:

- **Off by default, per provider.** `edit: true` in the provider's entry of `agent-exec.json` adds `edit` and the `write` class to its capabilities. Offered for Claude Code, Codex and command providers (an `edit` template needs `edit: true`); refused for Gemini CLI and Qwen Code, whose write modes were not checked.
- **Never the user's working tree.** Before the agent starts, each repository gets a detached git worktree at its `HEAD` in the user's cache folder (`agent-cli/worktrees`), and the run is authorized again with the worktrees as its scope (the same `authorize`, so no back door into `Authorized`). Only committed state is in the worktree. Git runs with hooks off and no signing. A folder that is not the top of a git repository with a commit is refused.
  - Claude Code: `--tools ...,Edit,Write`, `--permission-mode dontAsk` (never `acceptEdits`) and `--allowedTools=Edit(//<worktree>/**)` per worktree, so its permission system denies an edit anywhere else.
  - Codex: `--sandbox workspace-write`, `--add-dir <worktree>`, `sandbox_workspace_write.network_access=false`, `exclude_slash_tmp` and `exclude_tmpdir_env_var`. Its commands run in that sandbox.
  - Each edit run starts in a fresh empty folder of its own; a file left there fails the run.
- **Diff preview as approval events, brok's protocol.** A run that the provider confirmed (`completed`) and that changed files yields a proposal: `tool` `{task_id, id, name: "apply_changes", input_summary, writes: [{repository, path, change, diff}]}` and `approval_required` `{task_id, id}` on `agent:exec.event`, the shapes of brok's `--allow-writes` (brok#152/#689, `approvals.rs`), plus `proposal` in the reply. Paths are relative to the repository; diffs are masked and cut to 8,000 characters; at most 50 files. A failed, partial or unconfirmed run, or one with no change, leaves nothing.
- **Nothing applied without an explicit approval.** `agent:exec.approval` `{id, decision}` → `agent:exec.approval.result`. `approve` commits in the worktree and creates `brok/exec/<task id>` (never `-f`: an existing branch refuses the run up front); the user's checkout, index and `HEAD` do not change, and merging is the user's step. `reject`, an unknown id, a second decision or a proposal older than one hour removes the worktree. At most 8 proposals wait at once. The caller (`/work`, VS Code) must get the decision from the user, as `brok --allow-writes` does on stdin.
- **Gates.** Running an edit task needs the write gate (`approved: ["write"]` or a level that proceeds); this only lets the agent change its worktrees. Command and network gates still cannot be approved through the bus. A connector tool that writes acts outside the repository, so the diff cannot cover it: it needs its own entry in `approved_tools` (`connector/tool`), only in edit mode, and only then is it handed to the agent (`ConnectorRegistry::hand_with`; `check_call` checks it too).
- Not verified against a real agent in edit mode: the tests run a fake `claude` that edits its worktree. Real runs are the maintainer's: see below.
- Real read-only and plan runs were repeated on 2026-12-19 with Claude Code 2.1.353 and Codex 0.169.0 (`completed`, `ProviderReported`, nothing written). Gemini CLI and Qwen Code are not installed or logged in here; the maintainer runs `BROK_AGENT_EXEC_REAL=gemini cargo test real_agent -- --ignored --nocapture` (or `qwen`) with the CLI on `PATH` and logged in.

## Update 2026-12-19: connectors from `brok integration` (#183)

- Source: `brok -C <workspace> integration list --json` (brok ADR 0047). Only rows that are `approved` and switched on in the user's `agent-exec.json` (`connectors.<name>.enabled`) become connectors. brok-agent never reads brok.yml or the trust record itself.
- **Read-only by default.** The registry's tool list says nothing about what a tool changes, so a tool is read-only only when the user lists it in `read_only_tools`. Only those tools are handed over. Write tools would need edit mode, which stays refused.
- Servers are given the way `brok setup agents` writes them: stdio through `brok -C <workspace> integration exec <name>` (approval checked again, secrets resolved at start), remote by URL with `Bearer ${VAR}`. `VAR` must be in the provider's `env_pass`. Needs `token_env` in `list --json` (brok 0.36+); without it the remote server gets no header.
- Claude Code reports `connectors: true`: `--mcp-config` with only these servers (with `--strict-mcp-config`) and `--allowedTools` with only `mcp__<id>__<tool>` for the read-only tools; `dontAsk` denies the rest. Codex, Gemini CLI and Qwen Code stay `connectors: false`.
- A request asks with `connectors: [ids]`.

### Update 2026-12-19: connectors for Codex, Gemini CLI and Qwen Code (#194)

All four built-in adapters now report `connectors: true`. Each uses the agent's own MCP configuration and its own per-tool allowlist, so a tool not in `read_only_tools` is neither exposed nor allowed. Checked against `codex-cli 0.169.0` (its `-c` overrides were parsed with `codex mcp get --json`, no model call) and the published npm bundles of `@google/gemini-cli` 0.74.1 and `@qwen-code/qwen-code` 0.30.6 (fetched with `npm pack`, no install script run). No agent was run with a connector.

| Agent | Servers | Only the read-only tools | Everything else |
|---|---|---|---|
| Codex | `-c mcp_servers.<id>.command/args` (stdio) or `.url` + `.bearer_token_env_var` (streamable HTTP); `--ignore-user-config` keeps the user's own servers out | `enabled_tools=[...]`, `default_tools_approval_mode="approve"` | not exposed; `approval_policy=never` |
| Gemini CLI | a settings file of the run, `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` (the lowest layer: an administrator's system settings still win), `mcpServers` with `includeTools` and `trust: false`; `--allowed-mcp-server-names=<ids>` | `--allowed-tools=mcp_<id>_<tool>,...` (a user-tier allow rule, which applies in plan mode) | plan mode's catch-all deny |
| Qwen Code | `--mcp-config=<json>` (`includeTools`, `trust: false`); `--safe-mode` drops every server from settings and keeps only these; `--allowed-mcp-server-names=<ids>` | `--allowed-tools=mcp__<id>__<tool>,...` (an allowed tool runs before the plan-mode check), also in `--core-tools` | needs a confirmation, which plan mode blocks |

- The run folder of a run with connectors is `run-<pid>-<n>` under the agent's empty folder, so concurrent runs do not share a settings file; it is removed after the run.
- Limits: Codex takes no SSE server; Gemini CLI and Qwen Code are not given a remote server that needs a token header (neither is documented to expand `${VAR}` in a header the way Claude Code does), so such a run is `unavailable` with the reason. Stdio integrations go through `brok integration exec`, which resolves the secret itself. Gemini CLI marks `--allowed-tools` as deprecated before its 1.0; when it goes, this adapter moves to a policy file (`--policy`).
- A same-named server in the user's own Gemini settings would replace the run's entry (settings merge by key); the allowlist above still limits the tools to the read-only names. The connector gate is approved with `approved: ["connector"]`, the only gate a request can approve.
