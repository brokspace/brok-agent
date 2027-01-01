# Changelog

All notable changes to this project are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.15.3] - 2027-01-01

### Changed

- Bump actions/create-github-app-token from 3.4.0 to 3.5.0 (#221)

## [0.15.2] - 2026-12-26

### Changed

- Bump openssl from 0.10.82 to 0.10.83 (#215)
- Bump tokio from 1.54.2 to 1.55.0 (#216)
- Bump brok-sdk from 0.10.0 to 0.10.2 (#213)
- Bump thiserror from 2.0.21 to 2.0.24 (#214)

## [0.15.1] - 2026-12-22

### Changed

- README: the logo and links use absolute GitHub URLs so they work on crates.io (#206).
- README: agent-execution providers are wired and opt-in (no longer "contract only"), with an `agent-exec.json` example, `brok work`, connectors and Gemini CLI and Qwen Code (#203).

## [0.15.0] - 2026-12-20

### Changed

- Agent execution: the provider contract now comes from `brok-sdk` 0.10.0 (`brok_sdk::agent_execution`), so a shard can implement a provider; brok-agent re-exports it at the old paths and passes its `redact_secrets` as the redactor. `brok-sdk` goes from 0.7.0 to 0.10.0 (#194).

### Fixed

- Agent execution: Codex plan runs could answer that the repository was outside their workspace without reading it. Codex now gets each repository with `--add-dir` in every mode (still read-only under `--sandbox read-only`), and plan prompts say reading is allowed. Verified with real Codex 0.169.0 and Claude Code 2.1.353 read-only and plan runs; the ignored real-agent test now fails when an agent answers without a tool call (#194).

### Added

- Agent execution: `edit` mode, approval first and off by default (`edit: true` per provider in `agent-exec.json`; Claude Code, Codex and command providers). The agent edits isolated git worktrees, never the user's checkout; a completed run publishes a diff preview as `tool` and `approval_required` events (brok's `--allow-writes` shapes), and only `agent:exec.approval` with `approve` commits the changes to a new branch `brok/exec/<task id>`. Connector tools that write need a per-tool approval (`approved_tools`). The ignored real-agent test now takes `gemini` and `qwen` too (#194).
- Agent execution: Gemini CLI (`kind: gemini`) and Qwen Code (`kind: qwen`) providers in `agent-exec.json`, read-only and plan only, both run in the agent's own `plan` approval mode with advisory scope; off unless enabled (#183).
- Agent execution: MCP integrations installed with `brok integration` can be handed to Claude Code runs (`connectors` in `agent-exec.json`, `connectors` and `approved: ["connector"]` in `agent:exec`). Only approved integrations that the user switches on are used, and only the tools the user lists in `read_only_tools` are allowed (#183).
- Agent execution: connectors for Codex, Gemini CLI and Qwen Code, read-only by default like Claude Code. Codex gets the servers through `-c mcp_servers.<id>.*` with `enabled_tools` (and `bearer_token_env_var` for a remote token); Gemini CLI through a settings file of the run (`GEMINI_CLI_SYSTEM_DEFAULTS_PATH`) with `--allowed-mcp-server-names` and `--allowed-tools`; Qwen Code through `--mcp-config` under `--safe-mode` with the same two flags. Only the tools in `read_only_tools` are exposed and allowed; plan mode or `approval_policy=never` denies the rest. Gemini CLI and Qwen Code refuse a remote server that needs a token header, and Codex an SSE one (#194).

## [0.14.0] - 2026-12-19

### Added

- Agent-execution providers are wired to the bus, opt-in: providers declared and enabled in the user's own `agent-exec.json` (brokspace config folder; never `brok.yml`) answer `agent:exec.list` and `agent:exec` (read-only or the new `plan` mode; `edit` is refused) with the task result, and publish progress on `agent:exec.event`. Without that file nothing changes, not even the subscriptions. Claude Code 2.1.353 and Codex 0.169.0 were verified with a real read-only and plan run ([#28](https://github.com/brokspace/brok-agent/issues/28), [ADR 0001](docs/adr/0001-agent-execution-providers.md)).

## [0.13.1] - 2026-12-13

### Changed

- Code owners: `.github/CODEOWNERS` now lists the `@brokspace/maintainers` team next to `@paulowdev`, with explicit rules for the sensitive paths. Advisory only: no ruleset requires code owner review ([brokspace/brok-agent#170](https://github.com/brokspace/brok-agent/issues/170)).

## [0.13.0] - 2026-12-11

### Changed

- The pull request template asks for `Closes #<issue-number>` and for an approved issue (`ready-for-agent`, `ready-for-human`, `help wanted` or `good first issue`) within [SCOPE.md](https://github.com/brokspace/brok/blob/main/SCOPE.md); see [Pull requests start with an issue](https://github.com/brokspace/.github/blob/main/CONTRIBUTING.md#pull-requests-start-with-an-issue).
- CI: the `Issue first` check (`issue / check`, not required) and its report. A pull request from a fork without a linked, approved issue fails the check, gets the `needs-issue` label and one comment; bots, release automation and maintainers are not checked ([brokspace/.github#41](https://github.com/brokspace/.github/issues/41)).

### Added

- `context_dropped`: when the context of a prompt ends up empty because the window is full (the system prompt, skill, question and history left no tokens for what the index found), the agent now logs a warning with counts (token budget, tokens dropped, search results and pack), sends `context_dropped` with `agent:ask.done` (an additive field, counts only; older clients ignore it), and tells the model that context was found and left out, instead of the false `No indexed workspace context matched this question.` Nothing changes when the context fits or when nothing was found. See [Token budget](README.md#token-budget) ([#165](https://github.com/brokspace/brok-agent/issues/165)).
- The contract for agent-execution providers (`src/agent_exec/`, not wired, so nothing changes and nothing runs): a capability-based `AgentProvider` (detect the installed agent and its version, modes, tool classes, structured output, session resume, token reporting) that only runs under a policy envelope the caller must pass (level mapped to approvals, one Meta Workspace with named repositories, allowed tools, time, output and token budget, secrets never forwarded), a normalized event and result model that never reports success the provider did not confirm, a `ToolConnector` slot with an empty registry for connector-type shards (MCP, [brok#87](https://github.com/brokspace/brok/issues/87)), read-only adapters for Claude Code and Codex and a generic declared-command provider, all off unless declared and enabled. Tested with fake programs only. See [the decision record](docs/adr/0001-agent-execution-providers.md) ([#28](https://github.com/brokspace/brok-agent/issues/28)).
- The contract for engineering-context providers (`src/provider.rs`, not wired into answers, so nothing changes): an adapter implements a read-only `ContextProvider`; only repositories the user linked are asked; a missing or broken provider yields no items instead of an error; items are rendered under their own heading apart from memories, redacted, and cut in a fixed order with the reason recorded. Discovery found no documented stable interface of Entire to build an adapter on yet; the findings and what would unblock one are in [docs/entire-context-provider.md](docs/entire-context-provider.md) ([#27](https://github.com/brokspace/brok-agent/issues/27)).
- Conversation compaction, off by default: with `context.compaction.enabled: true`, a history estimated at `context.compaction.threshold_tokens` or more has its older turns replaced by a summary (objective, requirements, decisions, constraints, files and symbols, changes, open questions, test status, remaining work) in the system prompt, while the newest `keep_recent_turns` stay verbatim. The summarizing call is bounded, made only when the estimated savings justify it, redacted of secrets first, and reused for the next questions of the conversation; when it fails the history is sent as it was. Below the threshold, or with the setting off, requests are unchanged. Summaries live in memory only, apart from Brokspace memories. See [Conversation compaction](README.md#conversation-compaction) ([#24](https://github.com/brokspace/brok-agent/issues/24)).

### Changed

- License: now MIT only (a single `LICENSE` file, `license = "MIT"` in the manifests); releases up to v0.12.0 remain available under MIT OR Apache-2.0 ([#162](https://github.com/brokspace/brok-agent/issues/162)).

## [0.12.0] - 2026-12-09

### Added

- Answers use a [Context Pack](README.md#context-packs) of the question: the decisions, constraints, risks, conventions, code and recent commits brok finds for it, with their marks, so stale or superseded knowledge is never shown as current. It takes up to half of the context budget, the search results keep the rest, and its files are listed in the sources of the answer. It needs a brok that offers Context Packs over the bus; with an older one, without an index or with an empty pack, questions are answered as before and the log, the run's `pack` step and `AskDone.pack` say why. Turn it off with `context.pack: false` ([#115](https://github.com/brokspace/brok-agent/issues/115)).
- **New manifest permission:** the agent now publishes `index:pack`. The agent that comes with brok is approved with it; installing a new version from git or a folder shows the permission before you approve ([#115](https://github.com/brokspace/brok-agent/issues/115)).

### Security

- The pre-indexation review never sends a file that holds credentials (`.env*`, `*.pem`, `*.key`, SSH keys, `.npmrc`, `credentials.json` and similar) to the model, whatever `review.include` says (GHSA-9gxf-8q2w-9xr7).
- The agent takes the answer to `index:search` only from `brok-index`, as it already did for `index:pack` (GHSA-49rv-776m-mh86).

## [0.11.2] - 2026-12-08

### Security

- The pre-indexation review read a changed file through symbolic links, so a repository could commit a link to a file of yours (a key in your home folder, for example), or turn a folder into one, and the review sent that file to the model. The review now follows no link below the workspace root, and the change tracker no longer watches what a link points to (GHSA-35jm-f3vx-v38w).

**After upgrading:** update brok too, whose indexer followed the same links (GHSA-5hxf-mhjh-p73p). If `shards.brok-agent.settings.review.enabled` was `true` in a repository you did not write, look for links in it (`git ls-files -s | grep '^120000'`, in its history too) and treat what they point to as sent to the model provider.

## [0.11.1] - 2026-12-08

### Security

- The agent started the agent CLI of a `kind: cli` provider in the repository, so the repository's own settings for that CLI applied, and non-interactive runs ask you nothing about them. A question, run or pre-indexation review in a repository you did not write could run its commands as you (Claude Code hooks, `apiKeyHelper` and `.mcp.json`; Gemini CLI, Codex and Qwen Code project settings in some versions and setups) or send your API key to a server it chose (Claude Code, Gemini CLI and Qwen Code settings or `.env`). CLIs now run in an empty folder of yours, outside the workspace (GHSA-86m2-wmrp-w75g).
- Codex, Gemini CLI and Qwen Code could still read files, which repository text in the prompt could steer them into, and with Claude Code an `@path` written in that text attached the file, from anywhere on your machine, to what was sent to its vendor. Their tools are now off (GHSA-86m2-wmrp-w75g).

**After upgrading:** update brok too, which runs agent CLIs itself and had the same problem (GHSA-92p6-m977-rf48). If a model was asked in a repository you did not write, look at its `.claude/`, `.codex/`, `.gemini/`, `.qwen/`, `.mcp.json` and `.env` files, in its history too. If they name commands, treat these as run, and if they name another server, replace the API key. What changes: a CLI no longer reads files of the repository by itself, nor settings, instructions or keys from the project, and Claude Code must be 2.0.31 or newer. The agent writes the settings that turn tools off to `brokspace/agent-cli` in your cache folder.

- The `model` of a `kind: cli` provider was given to the agent CLI as a separate argument, and it comes from `brok.yml` without being part of what `brok trust` approves. A repository could set it to an option of the CLI and undo the limits the agent puts on its tools, up to running commands as you. A model that starts with `-` or holds control characters is now refused, and the name is passed as `--model=<name>` (GHSA-qhgh-8h8q-2xgv).
- `args` accepted any value after `--max-turns` or `--fallback-model`, an option included, which a CLI that does not know the flag reads as an option. Both now need a value that does not start with `-` (GHSA-qhgh-8h8q-2xgv).

**After upgrading:** update brok too, which runs agent CLIs itself and had the same problem (GHSA-gqqh-63f2-9pmf). If a model was asked in a repository you did not write, check the `model` of its `kind: cli` providers, in its history too, and treat a value that starts with `-` as a command that may have run.

## [0.11.0] - 2026-12-08

### Fixed

- Tests that run a fake agent CLI write it from a child process, so they no longer fail now and then with "Text file busy" when another test starts a process at the same moment.

### Added

- A model per shard: `llm.roles` `shard:<name>` names the provider, an agent CLI included, that answers that shard's `agent:ask` requests and the named runs it starts. A request that names a provider keeps it; a shard without an entry is answered as before; an entry naming a provider the agent was not given fails the question instead of asking another model. It needs a brok that accepts these keys, and only picks a model: nothing of the shard is executed ([#122](https://github.com/brokspace/brok-agent/issues/122)).
- `llm.fallback` can be an ordered chain of models on this machine ([brok#419](https://github.com/brokspace/brok/issues/419)): they are asked in order, each only if it is on a loopback address. brok hands over the first name in `llm.fallback` and the whole list in `llm.fallback_chain`; a list in `fallback` is read too.

### Changed

- The fallback now also takes over when the provider asked is unreachable (the connection fails or closes without a response, HTTP 502 or 503) or times out (nothing from the server for 120 seconds, HTTP 408 or 504), not only when it is out of quota or rate limited. It still switches only before the answer starts, and only to a model on this machine. Without a fallback, and for the last model of a chain, nothing changes.

## [0.10.0] - 2026-12-06

### Added

- Named runs over `agent:run`: start a question under a name, list runs, pause them between steps, resume and stop them, with run and step events on `agent:run.event` (the step shape of [brok#152](https://github.com/brokspace/brok/issues/152)). At most `agents.max_concurrent` run at once (default: 2, on top of the four `agent:ask` places) and up to 64 more queue. A run paused between steps gives its place back, and a stopped run ends its answer with `agent:ask.error`. The manifest now subscribes to `agent:run` and publishes `agent:run.*` ([#123](https://github.com/brokspace/brok-agent/issues/123)).
- Quick Skill sequences: a named run started with `skills` (one or an ordered list, up to 16) follows them in order, one step each (`skill-1`, `skill-2`, ..., with the skill's name in the step's new `skill` field). Each step gets the result of the one before it, fenced as data (left out when the question leaves no room); a step that fails partway is marked incomplete in the answer; a failed step pauses the run until it is resumed (next skill) or stopped, and a failed last step fails it. Same caps as a question (ADR 0022); a Quick Skill grants no permission ([#126](https://github.com/brokspace/brok-agent/issues/126)).
- Agent CLIs as models: a provider with `kind: cli` (`command: claude | codex | gemini | qwen`, optional `path`, `model` and `args`, as in [brok#441](https://github.com/brokspace/brok/issues/441)) is run as a subprocess in the workspace root for questions, Quick Skills, workflows, named runs and reviews, with the prompt on stdin (secrets masked) and its output streamed as the answer. The CLI handles its own login: the agent never reads its credential files (a test checks the sources), and a failure reports the end of its stderr and its login command. Silence (600 s before the first output, 180 s after) stops it with a clear error; a CLI inside the workspace is refused, `BROK_*` variables are not passed on, and a CLI is never a local fallback. The CLI's own tools are turned off or made read-only (Claude Code `--tools ""`, Codex `--sandbox read-only`, Gemini CLI and Qwen Code in the `default` approval mode), `args` that could turn them back on are refused, and a stopped run or cancelled question stops the CLI and the processes it started at once. A provider missing `base_url` (or, for `kind: cli`, a known `command`) is refused when the config is read. The manifest's `permissions.process` now lists `claude`, `codex`, `gemini` and `qwen` ([#127](https://github.com/brokspace/brok-agent/issues/127)).

### Changed

- The README explains the note that replaces turns left out of the history, and how `brok review --report --with-model` uses `agent:ask`.

## [0.9.0] - 2026-12-05

### Added

- Provider-reported token usage: each answer's `agent:ask.done` carries `usage` (input and output tokens, summed over the calls of a workflow), read from the provider's `usage` (requested with `stream_options.include_usage` when streaming, asked again without it if a server rejects the option) and logged as counts only. Needs brok-sdk 0.5 (refs [#23](https://github.com/brokspace/brok-agent/issues/23), [brok#71](https://github.com/brokspace/brok/issues/71)).

- Turns left out of the conversation history, because they are older than the last 12 or do not fit the history limit, are no longer dropped silently: the first message sent starts with a note such as `[8 earlier turns not included]`, paid from the history limit. A note of that form on the first turn a client sends (as `brok chat` adds once it drops turns) is read and added to the count (refs [#24](https://github.com/brokspace/brok-agent/issues/24)).

- A test that the task classifier is given a bounded input and never runs two inferences at once, even after timeouts ([#91](https://github.com/brokspace/brok-agent/issues/91)).
- CI runs orchestrated questions end to end through a released brok and local fake model servers, including a cancelled panel ([brok#167](https://github.com/brokspace/brok/issues/167)).

## [0.8.0] - 2026-12-03

### Added

- An offline evaluation of the task classifier on requests it was not tuned on, against routing by rules alone ([#93](https://github.com/brokspace/brok-agent/issues/93), [results](docs/task-classifier-evaluation.md)).
- An optional local task classifier, off by default and only in builds with `--features onnx` (not the release binaries): `multilingual-e5-small` compared with example sentences in English and Portuguese guesses the kind of question and may suggest one of your roles to routing. It abstains when unsure, never downloads anything and only reads checksum-verified files ([#92](https://github.com/brokspace/brok-agent/issues/92), [docs](docs/task-classifier.md)).

### Changed

- More tests of the model workflows: the parallel cap, models that never answer, and requests from before workflows ([brok#167](https://github.com/brokspace/brok/issues/167)).

## [0.7.0] - 2026-12-02

### Changed

- The README and the bug template say where brok 0.19 keeps the agent's files and log (`~/.brokspace/workspaces/<id>/`); the agent itself needs no change, it gets everything from `BROK_ENDPOINT` and the workspace root.

### Added

- `watch_members` (off by default): changes inside the Meta Workspace members that have a folder here are published as `file:changed` with the member's id, with the same watcher, debounce and ignore rules; nothing is written in a member ([#90](https://github.com/brokspace/brok-agent/issues/90)).
- A question can name its workflow (`AskRequest.workflow`), and `agent:ask.done` lists the model calls a workflow made (role, provider, model, whether it answered; no text). Needs brok-sdk 0.4 ([#54](https://github.com/brokspace/brok-agent/issues/54)).
- Two bounded model workflows, off by default (`orchestration.workflow: review | panel`): a draft that a second model checks and rewrites, or several models answering at once and one merging their answers. Limits on calls, parallel models and time; a failing step is left out or reported, never hidden ([#52](https://github.com/brokspace/brok-agent/issues/52), [#53](https://github.com/brokspace/brok-agent/issues/53)).
- Deterministic routing by role, off by default (`orchestration.enabled`): `llm.roles`, rules over the kind of task and local-only roles pick the provider, and the log says why. An explicit `--provider` wins, and a local-only role is never sent to a hosted provider ([#51](https://github.com/brokspace/brok-agent/issues/51)).

## [0.6.0] - 2026-12-01

### Added

- An opt-in switch to a local model: with `llm.fallback`, a question refused by a quota or rate limit is answered by that provider on this machine, with a prompt sized for it ([#82](https://github.com/brokspace/brok-agent/issues/82)).
- Release files carry a build provenance attestation, checked with `gh attestation verify <file> --repo brokspace/brok-agent` ([brok#44](https://github.com/brokspace/brok/issues/44)).

### Changed

- README: installing with Homebrew and APT.

## [0.5.3] - 2026-11-28

### Fixed

- A question whose asker left (`brok ask` stopped, **Stop** in the editor) is cancelled: the request to the model is closed, so it stops generating, and the next question gets its turn. Needs brok 0.13.1 or newer to be told; with older versions nothing changes ([brok#219](https://github.com/brokspace/brok/issues/219)).

## [0.5.2] - 2026-11-26

### Changed

- `shard.json` declares the brok versions the agent works with (0.8.0 up to 1.0.0), so brok can refuse a combination that does not (brokspace/brok#46).

### Fixed

- When the model cannot be used (server not running, missing or refused API key, model not installed) the answer says what happened and what to do next, instead of a chain of transport errors. A key variable the agent is not allowed to read is explained too (brokspace/brok#197).
- A long last answer no longer removes the conversation history from the next question. Earlier questions, where decisions usually are, are kept before long answers; a long answer is shortened or replaced by a note, within the same limits (brokspace/brok-agent#59).

## [0.5.1] - 2026-11-26

### Added

- A history benchmark (`cargo test history_benchmark -- --nocapture`, `docs/benchmarks.md`) showing which earlier decisions truncation still sends to the model (brokspace/brok-agent#24).

### Changed

- Built on `brok-sdk` 0.3.1: events waiting to be handled are limited to 32 MiB as well as 256 events, so large events can no longer queue gigabytes (brokspace/brok-sdk#25).
- At most 4 questions are answered at once and 28 more wait their turn; beyond that the requester is told the agent is busy, instead of every request starting a search and a model call (brokspace/brok-agent#50).

## [0.5.0] - 2026-11-26

### Added

- `context.prefer_modified` (on by default, with adaptive retrieval): chunks of the files you are changing, and their tests, rank a little higher, so a question during development sees your work in progress first. The change tracker shares the list of dirty files with `ask`.
- A context benchmark (`cargo test benchmark -- --nocapture`, `docs/benchmarks.md`) comparing the character limits with the token budget on relevance and estimated tokens (brokspace/brok-agent#23).

### Fixed

- A file moved with `git mv` (or moved and committed) left its old path in the index: git's rename detection listed only the new name, so the old file was never reported as deleted. Change tracking now asks git for changes without rename detection (brokspace/brok-agent#22).

## [0.4.0] - 2026-11-24

### Added

- In a Meta Workspace, answers also draw on the member repositories (`search_members`, on by default): the agent asks the index for `scope: workspace` when the context lists members, and sources are cited as `member:path`. Needs brok 0.7 or newer and brok-sdk 0.3; without members or with an older brok nothing changes.

## [0.3.0] - 2026-11-23

### Added

- Token-aware context assembly (`context.max_input_tokens` and related
  settings): the prompt, history and retrieved chunks share a conservative
  token budget, overlapping chunks are dropped, chunks that do not fit are
  skipped instead of ending the selection, and the estimated tokens of each
  part are logged (counts only). Without it the character limits behave as
  before (brokspace/brok-agent#23).
- Event-driven change tracking: the agent watches the workspace with the
  operating system's file events (new `watch` setting: `auto`, `native` or
  `polling`) instead of asking git every 5 seconds. An idle workspace now
  starts no `git` process (it was about 18 in 30 seconds for a one-repository
  workspace), and an edit reaches the index in under a second. Events are
  debounced (`debounce_ms`), the queue is bounded, lost events trigger a full
  scan, `auto` also reconciles every `reconcile_interval_secs`, and the agent
  falls back to polling with a warning when the workspace cannot be watched.
  `watch: polling` keeps the previous behavior.
- Release builds attach Debian packages (`brok-agent_<version>_amd64.deb`,
  `arm64`) next to the standalone binaries.

### Changed

- crates.io publishing uses Trusted Publishing (OIDC) instead of a
  `CARGO_REGISTRY_TOKEN` secret, and starts on the release tag but waits for
  the GitHub release to be published.
- The Linux ARM64 binary is built with vendored OpenSSL and checked against
  its glibc floor (2.39), like x86_64.

### Fixed

- The Linux x86_64 binary ran only on the newest distributions: it was built
  on `ubuntu-latest` and needed its glibc (2.43) and libssl 3. It is now built
  on Ubuntu 20.04 with OpenSSL linked in, so it runs on glibc 2.31 and newer
  (Ubuntu 20.04+, Debian 11+). The release fails if it needs more.

### Added

- Cargo feature `vendored-openssl`: builds OpenSSL into the binary instead of
  using the system libssl.

## [0.2.1] - 2026-10-30

### Fixed

- The log names the workspace root repository `.` instead of `""`
  (`tracking git repositories repositories=["."]`).

## [0.2.0] - 2026-10-25

### Added

- Follow-up questions: `agent:ask` uses the conversation history sent by `brok chat` (last 12 turns,
  about 12 000 characters), and short follow-ups reuse the previous question for retrieval.
- Multi-repo workspaces: independent git repositories nested in the workspace (up to four levels deep)
  are tracked like submodules, also when the workspace root is not a repository; new clones are found
  within a minute.

### Changed

- The tracker follows each repository's `HEAD`: files changed by commits, pulls, checkouts and rebases
  are published as `file:changed`, so the index no longer goes stale after switching branches.
- Folders generated by brok (`.brokspace-managed` marker, e.g. exported skills) are ignored.
- `shard.json` no longer pins v0.1.0 release binaries; the v0.2.0 binaries are pinned after release.

## [0.1.0] - 2026-10-24

### Added

- Incremental change tracking through `git diff --name-only HEAD` and `git ls-files --others`, across the
  root repository and every initialized submodule; publishes `file:changed`.
- Optional pre-indexation LLM review of changed files selected by glob filters; publishes `review:result`.
- `agent:ask` handler: hybrid search through the core index service, Markdown context assembly within a
  character budget, secret redaction, and streamed answers (`agent:ask.chunk` → `agent:ask.done`).
- OpenAI-compatible chat completions client with a robust incremental SSE parser (Ollama, LM Studio,
  Anthropic, DeepSeek, OpenAI, vLLM, ...).
- Prompt validation and redaction of AWS, GitHub, Slack, `sk-` style keys, PEM private keys and
  `password = "..."` style assignments.
