<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/brokspace-on-dark.svg">
    <img src="https://raw.githubusercontent.com/brokspace/brok-agent/staging/.github/assets/brokspace.svg" alt="Brokspace" height="44">
  </picture>
</p>
# brok-agent

The default system shard of [Brokspace](https://github.com/brokspace/brok). `brok init` installs it and
`brok run` starts it next to the event bus.

| Responsibility | How |
|---|---|
| **Change tracking** | In every repository of the workspace (the root repository, its submodules and independent repositories cloned inside it), notices changes through file system events (polling is the fallback, see `watch`), fingerprints dirty files and follows `HEAD`: after a commit, pull, checkout or rebase, the files that differ between the old and new commit are reported too. Only what changed is published as `file:changed`, so the core indexer stays fresh. |
| **Pre-indexation review** | Optionally sends changed files matching glob filters (e.g. `src/api/**`, never `**/*.md`) to an LLM before publishing `file:changed`, and reports a `review:result` with a `pass` / `warn` / `fail` verdict. Symbolic links are never followed, and files that hold credentials are never sent. |
| **Answers (RAG)** | Handles `brok ask`: hybrid search over the local index and a [Context Pack](#context-packs) of the question, context assembly within a budget, secret redaction, then streams the answer from any OpenAI-compatible API. |

## Multi-repo workspaces

A workspace does not have to be a single repository. Point Brokspace at a
folder that holds several independent clones (`~/work/acme/{api,web,infra}`)
and the agent tracks each of them: repositories are discovered up to four
levels deep (hidden folders, `node_modules`, `target`, `dist`, `build` and
`vendor` are skipped) and rediscovered every minute, so a fresh `git clone`
is picked up without a restart.

## Install

The [brok install script](https://github.com/brokspace/brok#install) installs
both programs. To install the agent on its own:

```sh
brew install brokspace/brok/brok-agent   # Homebrew (macOS and Linux)
sudo apt install brok-agent              # APT, after adding the Brokspace repository
cargo install brok-agent                 # Cargo; put it on PATH or next to `brok`
```

The [getting started guide](https://github.com/brokspace/brok/blob/main/docs/getting-started.md#1-install-brok)
shows how to add the APT repository. Release files from 0.6.0 on carry a build provenance attestation, checked
with `gh attestation verify <file> --repo brokspace/brok-agent`. Then, in your project:

```sh
brok init                  # finds the agent and installs it as a shard of the workspace
```

`brok init` discovers the agent through `brok-agent --manifest`, which prints
the `shard.json` compiled into the binary. Alternatively:
`brok shard install https://github.com/brokspace/brok-agent`.

## Configuration

Settings live in `.brokspace/brok.yml` under `shards.brok-agent.settings`; LLM providers come from the
global `llm` section. Every key is optional.

```yaml
llm:
  default: ollama
  providers:
    ollama: { base_url: http://localhost:11434/v1, model: qwen2.5-coder:7b }
    anthropic: { base_url: https://api.anthropic.com/v1, model: claude-sonnet-5-5, api_key_env: ANTHROPIC_API_KEY }

shards:
  brok-agent:
    enabled: true
    settings:
      watch: auto
      context_chunks: 8
      max_context_chars: 24000
      review:
        enabled: true
        include: ["src/api/**"]
        exclude: ["**/*.md"]
        provider: ollama
```

| Setting | Default | Meaning |
|---|---|---|
| `watch` | `auto` | How changes are detected. `auto`: file system events, plus a reconciliation scan every `reconcile_interval_secs`. `native`: events only (a scan at start and after lost events). `polling`: a scan every `watch_interval_secs`, as before. If the workspace cannot be watched (for example the system's watch limit), the agent logs one warning and polls. |
| `watch_interval_secs` | `5` | Seconds between two git scans when polling. |
| `debounce_ms` | `300` | Quiet time after the last event before a burst of changes is scanned (a build or a checkout touches thousands of files). |
| `reconcile_interval_secs` | `300` | In `auto` mode, how often a full scan recovers from events the OS did not deliver. `0` turns it off. |
| `context_chunks` | `8` | Chunks retrieved per question (overridable per request). |
| `search_members` | `true` | In a Meta Workspace, also retrieve context from the member repositories (needs brok 0.7 or newer; hits are cited as `member:path`). With no members, or an older brok, answers use this workspace only. |
| `watch_members` | `false` | In a Meta Workspace, also report changes made inside the member repositories that have a folder on this machine, as `file:changed` with `member` set to the member id and paths relative to that member (needs brok 0.19 and brok-sdk 0.4 shards to read the field; nothing is written in a member). Members cloned after the agent started are picked up the next time brok starts it. |
| `max_context_chars` | `24000` | Context budget sent to the model, in characters. Used when `context.max_input_tokens` is unset. |
| `context.max_input_tokens` | unset | Estimated tokens the whole prompt may use. Turns on token budgeting (below). |
| `context.reserved_output_tokens` | unset | Sent as `max_tokens` when the provider sets none (token budgeting only). |
| `context.max_history_tokens` | `1200` | Share of the budget for earlier turns: recent questions are kept first, long answers are shortened. Turns left out are not dropped silently: the first message starts with a note such as `[8 earlier turns not included]`, and a note of that form sent by the client (as `brok chat` adds) is added to the count. |
| `context.deduplicate` | `true` | Drop chunks overlapping a better ranked one (same file and lines, or same text). |
| `context.adaptive_retrieval` | `true` | With a token budget, fetch twice the chunks and keep the best that fit. |
| `context.prefer_modified` | `true` | With adaptive retrieval, rank chunks of the files you are changing (uncommitted) and their tests a little higher. A boost, not a jump: a clearly better hit elsewhere still wins. |
| `context.pack` | `true` | Add a [Context Pack](#context-packs) of the question to the context, when brok offers it. |
| `context.compaction.enabled` | `false` | Summarize the older turns of a long conversation ([below](#conversation-compaction)). Off: nothing changes. |
| `context.compaction.threshold_tokens` | `2000` | Estimated tokens the history must reach before compaction is considered. |
| `context.compaction.keep_recent_turns` | `6` | Newest turns always sent as they are (at least 2). |
| `context.compaction.summary_max_tokens` | `500` | Tokens the summary may take (`max_tokens` of the call). |
| `context.compaction.min_savings_tokens` | `800` | Estimated tokens the summary must save for the call to be made. |
| `context.compaction.timeout_secs` | `45` | Seconds the summarizing call may take. |
| `context.compaction.provider` | unset | Provider (key of `llm.providers`) that summarizes; the one that answers the question when unset. |
| `system_prompt` | built in | Replaces the default system prompt. |
| `review.enabled` | `false` | Turns the pre-indexation review on. When `brok.yml` of a repository turns it on, newer brok versions keep it off until you approve it with `brok trust`. |
| `review.include` / `review.exclude` | `["src/api/**"]` / `["**/*.md"]` | Globs relative to the workspace root (`*` does not cross `/`). A file that holds credentials (`.env*` except `.env.example`, `.env.sample` and `.env.template`; `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.jks`, `*.keystore`, `*.kdbx`, `*.asc`, `*.gpg`; `id_rsa`, `id_dsa`, `id_ecdsa` and `id_ed25519` files; `.npmrc`, `.netrc`, `.pypirc`, `.git-credentials`, `credentials`, `credentials.json`, `secrets.json`, `secrets.yml`, `secrets.yaml`) is never reviewed, whatever `include` says. |
| `review.provider` | `llm.default` | Provider used for reviews. |
| `review.max_file_kb` | `32` | Bytes of each file sent for review. |
| `orchestration.enabled` | `false` | Chooses the model by role instead of always using `llm.default` (needs brok 0.18 or newer for `llm.roles`; [ADR 0022](https://github.com/brokspace/brok/blob/main/docs/adr/0022-orchestration-boundary.md)). Off: every question takes the single-model path as before. |
| `orchestration.workflow` | `single` | How a question is answered when orchestration is on. `review`: the `primary` role drafts, the `reviewer` role checks the draft against the same context and writes the final answer (if the review fails you get the draft, marked as not reviewed). `panel`: the `primary`, `planner` and `reviewer` providers (different ones, up to `max_parallel`) answer at once and the `synthesizer` merges their answers, saying where they disagree. Only the last step streams. |
| `orchestration.max_parallel` / `max_model_calls` / `timeout_seconds` | `2` / `4` / `120` | Models asked at once in a panel, calls one question may cost (a workflow that needs more is refused before the first call), and seconds the steps before the answer may take. |
| `orchestration.rules` | `[]` | `[{ skill: true, min_chars: 4000, role: reviewer }]`: the first rule whose conditions all hold sends the task to that role (`primary`, `planner`, `reviewer` or `synthesizer`, set in `llm.roles`). An explicit `--provider` always wins. |
| `orchestration.local_only_roles` | `[]` | Roles that only a provider on this machine (a loopback address) may serve; a rule that would break this is skipped, never overridden. |
| `orchestration.classifier.enabled` | `false` | A local model guesses what a question is about and may pick a role from it. Needs `orchestration.enabled`, a build with `--features onnx` and model files on this machine: see [the task classifier](https://github.com/brokspace/brok-agent/blob/staging/docs/task-classifier.md), with `model_dir`, `variant`, `min_confidence`, `min_margin` and `timeout_ms`. |

With events, an idle workspace costs no `git` process at all (polling starts about three per repository every
`watch_interval_secs`). Directories that are ignored by git, hidden build output (`node_modules`, `target`, `dist`,
`build`, `vendor`) and `.brokspace/` are not watched; commits, pulls, checkouts and rebases are noticed through each
repository's `HEAD` and refs, including those of submodules and linked worktrees. git stays the source of truth: an
event only makes the agent run its usual scan.

### When a hosted model runs out

`llm.fallback` names a provider **on this machine**, or an ordered list of them, that answers when the one
asked cannot. It is off unless set, and needs brok 0.17 or newer (a list needs a brok that accepts it,
[brok#419](https://github.com/brokspace/brok/issues/419)).

```yaml
llm:
  default: anthropic
  fallback: ollama          # or [lmstudio, ollama], tried in that order
  providers:
    ollama: { base_url: http://localhost:11434/v1, model: qwen2.5-coder:7b, max_input_tokens: 6000 }
    anthropic: { base_url: https://api.anthropic.com/v1, model: claude-sonnet-5-5, api_key_env: ANTHROPIC_API_KEY }
```

- The next one is asked, only before the answer starts, when a model is **out of quota or rate limited** (HTTP
  429 or 402, or an "out of credit" or "rate limit" message), **unreachable** (the connection fails or closes
  without a response, HTTP 502 or 503) or **times out** (nothing from the server for 120 s, HTTP 408 or 504).
  Any other failure is reported and ends the question.
- The last model has no 120 s limit, so without fallbacks nothing changes. Anything the server sends
  (keep-alives, reasoning) counts, so a model that is working is not abandoned.
- Every fallback must be on a loopback address: a question is never sent to another hosted provider.
- Review and panel workflows ask the provider of each step only.
- The prompt is rebuilt for the local model: `providers.<name>.max_input_tokens`, or 6000 estimated tokens.
- `AskDone` names the provider and model that answered.

API keys are **never** stored in `brok.yml`: a provider names the environment variable that holds its key
(`api_key_env`). The shard manifest only lets `*_API_KEY`, `OPENAI_*` and proxy variables through.

### Agent CLIs as models

A provider with `kind: cli` is an installed agent CLI (Claude Code, Codex, Gemini CLI or Qwen Code), set up
with `brok setup llm --cli <command>` ([brok#441](https://github.com/brokspace/brok/issues/441)). The agent
runs it like brok does, for questions, Quick Skills, workflows, named runs and reviews:

```yaml
llm:
  default: claude
  providers:
    claude: { kind: cli, command: claude, model: sonnet }
    codex: { kind: cli, command: codex, path: /opt/codex/bin/codex, args: [] }
```

- `command` is `claude`, `codex`, `gemini` or `qwen`; `path` (absolute, a file or the folder holding it) wins over
  `PATH`; `model` empty or `default` keeps the CLI's own. A `model` that starts with `-` or holds control characters is
  refused, and the name reaches the CLI as a single `--model=<name>` argument. `args` may only hold `--verbose`, `--debug`,
  `--fallback-model` and `--max-turns`, the last two with a value that does not start with `-`; anything else (`--yolo`,
  `--dangerously-skip-permissions`, `--sandbox`, `-c`, ...) is refused.
- The CLI runs as a subprocess, the prompt (context, history and question, secrets masked) on stdin; what it prints
  is streamed as the answer. A CLI inside the workspace is refused, and `BROK_*` variables (the bus token) are not
  passed on. The rest of the environment is, including unrelated `*_API_KEY` variables.
- **It never runs in the repository**, because a CLI takes settings from the folder it starts in: hooks and MCP
  servers that run commands, variables that send its API key elsewhere. It runs in an empty folder of yours,
  `brokspace/agent-cli` in your cache folder (the one brok uses), where the agent writes the settings that turn
  tools off. Project settings, instructions and keys (`.claude/`, `.codex/`, `.gemini/`, `.qwen/`, `.mcp.json`,
  `.env`, `CLAUDE.md`, `AGENTS.md`) are not read; your own, in your home directory, are.
- **The CLI's own tools are off**, since brok's permissions do not cover them: Claude Code runs with `--tools ""`,
  no MCP servers and only your settings, and an `@path` in the prompt attaches no file; Codex without its shell,
  image and web tools, in its read-only sandbox (your Codex MCP servers still start); Gemini CLI and Qwen Code in the
  `default` approval mode with no built-in tools or extensions. Claude Code must be 2.0.31 or newer; keep Codex
  up to date, since older releases may keep a tool that reads files.
- **The CLI handles its own login.** The agent never opens its credential or configuration files (a test looks
  for their usual paths in the sources, a tripwire rather than a guarantee). When the CLI fails, the error carries the start and end of its stderr (or of its stdout when stderr is empty) and the command that starts its login
  flow, for example `codex login`.
- It must answer within 600 s and then never stay silent for more than 180 s; otherwise it is stopped and the
  question fails with a clear error. A non-zero exit fails it too. When the answer is no longer wanted (a run is
  stopped or paused, a question cancelled), the CLI and every process it started are stopped at once.
- Each call is a whole CLI session: slow, and it uses the CLI's quota. Prefer a server for roles called often,
  such as `review` and the classifier.
- A CLI reports no token usage, is never "on this machine" (`local_only_roles`, `llm.fallback`), and a failure is
  never handed to the fallback.
- brok only hands the agent providers you approved (`brok trust`, which names the program, `path` and `args`), and a level never grants permissions. A [shard's own
  model](#a-model-per-shard) may be a CLI. The manifest's `permissions.process` lists the four CLIs.

### A model per shard

`llm.roles` can name the model that answers one shard's questions, as `shard:<name>`
([#122](https://github.com/brokspace/brok-agent/issues/122)). It needs a brok that accepts these keys:

```sh
brok config set llm.roles.shard:acme-triage ollama
brok config unset llm.roles.shard:acme-triage      # back to llm.default
brok shard info acme-triage                        # shows the model it gets
brok restart
```

- It applies to the `agent:ask` requests of that shard, and to the named runs it starts. The bus names the
  sender, so a shard cannot pass for another. Your own questions (`brok ask`, the editor) are not affected.
- A request that names a provider keeps it. A shard without an entry is answered as before (`llm.default`,
  or the routing of orchestration).
- It counts as a named provider: it goes before orchestration rules and the classifier, `local_only_roles`
  does not change it, and in a `review` or `panel` workflow it serves the first step while the other roles
  keep their own models, which then see the question and the context too.
- A model the agent was not given (it waits for `brok trust`) fails the question: no other model is asked
  instead. The local `llm.fallback` chain still applies once that model is asked.
- It only picks a model: the agent runs no tool of the shard and grants it nothing.

### Token budget

Set `context.max_input_tokens` and the prompt is built to fit it: the system prompt, the skill,
the question and the history are counted first, then retrieved chunks fill what is left, best ranked
first. A chunk that does not fit is skipped and smaller ones still get a chance, so one huge file never
crowds out the rest. Source references (`path:start-end`) are kept on every chunk.

No tokenizer is bundled. The estimate is conservative (one token per 3 ASCII characters, one per other
character), so it over-counts and a prompt that fits the estimate fits the model. Each answer logs the
estimated tokens of every part (`prompt assembled`): counts only, never prompt or source text. Without
`max_input_tokens` the character limits behave as before.

The tokens the provider actually used are sent with each answer (`usage` in `agent:ask.done`: input
and output tokens, summed over the calls of a workflow) and logged as `provider usage`, counts only.
Streaming requests ask for them with `stream_options.include_usage`; a server that rejects that option
is asked again without it, and an answer whose provider reports nothing has no `usage`.

**When nothing is left for the context.** If the fixed parts and the history use the whole window, the budget for retrieved
code is zero and every hit (and the Context Pack) is dropped. That is no longer silent: the agent logs a warning
`context_dropped` with counts (`budget_tokens`, `dropped_tokens`, how many search results, whether a pack), sends the
same as `context_dropped` in `agent:ask.done` (`reason: "window_full"`, `budget_tokens`, `dropped_tokens`, and `parts`
with `part`, `items` and `tokens`; counts only, never text; absent when nothing was dropped, and a client that does not
know the field ignores it), and tells the model that context was found and left out because the window is full, instead
of that nothing matched. A named run of several Quick Skills does not carry it yet. The cure is a larger
`context.max_input_tokens`, a shorter system prompt or skill, or a smaller `context.max_history_tokens`.

```yaml
shards:
  brok-agent:
    settings:
      context:
        max_input_tokens: 6000
        reserved_output_tokens: 1500
        max_history_tokens: 1200
```

### Conversation compaction

Long development conversations pile up turns that no longer matter, and truncating them silently loses decisions.
With `context.compaction.enabled: true`, once the history is estimated at `threshold_tokens`, the turns before
the newest `keep_recent_turns` become one summary that the system prompt carries (under "Earlier conversation
(summary)"), and the newest turns stay verbatim. The summary keeps the objective, requirements, decisions,
constraints, files and symbols, changes made, open questions, test and validation status and remaining work. The
model is told to use only what the conversation says and to write `none` rather than invent.

- **Off by default, and a no-op below the threshold.** With `enabled: false`, or a history under
  `threshold_tokens`, the request is built exactly as before and no extra call is made. This is separate from the
  token budget above: the budget decides how much history fits, compaction decides what the older part is turned
  into. Both can be on; the summary is counted with the system prompt.
- **Only when it pays.** The summarizing call is made only if the turns it replaces cost at least
  `min_savings_tokens` more than `summary_max_tokens`, and the summary is used only if its real size still saves
  that much. The call has a bounded input (each turn is cut at 4,000 characters, the transcript at 40,000, newest
  turns first), a bounded output (`summary_max_tokens`) and a timeout.
- **A failure changes nothing.** An unreachable model, a timeout, an empty or far too long summary: the history
  is sent as received, and the log says why (`cannot compact the history`, no text).
- **Secrets are redacted** from the conversation before it is sent to be summarized, and from the summary.
  The summary goes to the provider that answers the question (it would receive the history anyway), or to
  `context.compaction.provider` when you name one, for example a local model.
- **Session state, not memory.** The client owns the conversation (`brok chat` sends the last turns with each
  question). The summaries live in this process only, a handful at a time, never written to disk and never given
  to Brokspace memories. A later question of the same conversation reuses the summary, or updates it with the
  turns that followed, instead of asking again. Starting a new conversation (an empty history) starts over, and
  after a restart of the agent the summary is rebuilt from the history the client sends.
- **Measured, not assumed.** Each compaction logs the estimated tokens before and after, the turns summarized
  and whether a model was asked (counts only). `cargo test compaction_benchmark -- --nocapture` prints the
  reduction on synthetic development conversations ([docs/benchmarks.md](https://github.com/brokspace/brok-agent/blob/staging/docs/benchmarks.md#conversation-compaction)).
  The tests use a fake summarizer and a local fake server: no network.

```yaml
shards:
  brok-agent:
    settings:
      context:
        compaction:
          enabled: true
          threshold_tokens: 2000
          provider: local   # optional
```

## Context Packs

With a brok that offers them over the bus, a question that uses workspace context also gets its
[Context Pack](https://github.com/brokspace/brok/blob/main/docs/memory.md#context-packs): the decisions,
constraints, risks, conventions, code and recent commits that bear on it, as `brok pack` builds them. brok builds
it from local files and git; no model is called for it.

- It is asked for over `index:pack` while the search runs, and goes into the prompt as brok wrote it, with each
  item's marks (`repository`, `suggestion`, `needs-review`, `stale`, `superseded`, `index out of date`), so what
  may no longer hold is never shown as current. It may take up to half of the context budget (about 6000 tokens at
  most); the search results get the rest, without the ones the pack already has. Secrets are redacted as always.
- The sources of the answer include the pack's items that are files: code with its lines, memories and ADR files
  with their name (`shared:auth-tokens`, `adr:0001-bus`). Commits have no file, so they are cited in the text only.
- **Without a pack the question is answered exactly as before**: with an older brok, no index, an empty pack, no
  room in the budget (a context budget under about 4,400 characters or 1,350 tokens), a failure, or
  `context.pack: false`. A pack that does not fit the budget of a fallback or workflow model is left out of that
  prompt. With workspace context turned off (`context_chunks: 0`) no pack is asked for.
- What happened is said in the log (`brok logs`), in the `pack` step of a [named run](#named-runs), and in
  `AskDone.pack` (`used`, `items`, `omitted`, `cut_to_fit`, `reason`), which brok shows after the answer and in
  `brok ask --json`.
- The manifest lists `index:pack` in `publishes_to`. A pack carries what search can already find, memories
  included, under the same rules (an isolated workspace gives no global memories), plus commit subjects of the
  files involved.
- A [question to an agent CLI](https://github.com/brokspace/brok/blob/main/docs/local-llm.md#agent-clis-as-models)
  that brok answers itself (`brok ask` with a `kind: cli` provider) does not use packs yet.

## Events

| Direction | Topic | Payload |
|---|---|---|
| publishes | `file:changed` | `FileChanged { changed, deleted }` |
| publishes | `review:result` | `ReviewResult { path, verdict, summary }` |
| subscribes | `agent:ask` | `AskRequest { prompt, provider?, context_chunks? }` |
| replies | `agent:ask.chunk` | `AskChunk { text }`, streamed |
| replies | `agent:ask.done` / `agent:ask.error` | `AskDone { provider, model, sources, pack? }` / `AskFailed { message }` |
| requests | `index:search` | `SearchRequest` → `SearchResults`, answered by the core (a reply from any source other than `brok-index` is ignored) |
| requests | `index:pack` | `PackRequest` → `PackReply` ([Context Packs](#context-packs)), answered by the core (same rule) |

Payload types are defined in [`brok-sdk`](https://github.com/brokspace/brok-sdk).

`agent:ask` is also how brok asks a model during a review: `brok review --report --with-model` sends one
request with `context_chunks: 0`, no Quick Skill and no history, and asks for the `single` workflow when
orchestration is on, so only the chosen provider receives the diff. brok never calls a model itself. What is
sent where is in [Model review](https://github.com/brokspace/brok/blob/staging/docs/pr-intelligence/report.md#model-review).
The sender decides which model answers when `llm.roles` has [a model per shard](#a-model-per-shard).

Four `agent:ask` questions are answered at once and 28 more wait their turn. Beyond that the requester gets
`agent:ask.error` saying the agent is busy, so a burst cannot start unbounded searches and model calls.

### Named runs

A named run answers one question like `agent:ask`, under a name you give, and can be listed, paused,
resumed and stopped. It has the same caps as any question (ADR 0022) and grants no permission. At most
`agents.max_concurrent` runs work at once (default: 2); up to 64 more wait, paused runs included, and a
65th start is refused.

Runs have their own places, apart from the four of `agent:ask`, so at most `4 + agents.max_concurrent`
questions (6 by default) search and call models at the same time. Keep the sum within what your models
serve, for example a local Ollama.

```yaml
shards:
  brok-agent:
    settings:
      agents:
        max_concurrent: 2
```

| Direction | Topic | Payload |
|---|---|---|
| subscribes | `agent:run` | `{ action: "start" \| "list" \| "stop" \| "pause" \| "resume", id?, name?, ask?, skills? }` |
| replies | `agent:run.result` | `{ run? }` (start, stop, pause, resume), `{ runs }` (list, newest first) or `{ error }` |
| publishes | `agent:run.event` | `{ type: "run", event, run }` or `{ type: "step", run_id, id, kind, label, skill?, state, duration_ms? }` |
| publishes | `agent:ask.chunk` / `.done` / `.error` | the answer, with the run id as correlation id; a stopped run ends with `.error` `"stopped"` |

`start` needs `name` (1 to 80 characters) and `ask` (an `AskRequest`); the others need `id`. A run is:

```json
{"id": "6f1c...", "name": "release notes", "state": "running", "created_at_ms": 1765000000000,
 "started_at_ms": 1765000000100, "step": {"id": "search", "kind": "read", "label": "Search the workspace index", "state": "running"}}
```

`state` is `queued`, `running`, `paused`, `done`, `failed` or `stopped`; `ended_at_ms` and `error` appear
when they apply. `event` is `queued`, `started`, `paused`, `resumed`, `finished`, `failed` or `stopped`.
Steps (`search`, `pack` when workspace context is used, then `model`) use the shape of [brok#152](https://github.com/brokspace/brok/issues/152).
These field names are stable: new fields may be added, none are renamed or removed without a major version.

A pause takes effect before the next step: the current one finishes first, then the run gives its
place back, so a paused run never holds up queued ones. Resumed, it queues again (`state: "queued"`) and
`started` is published when it gets a place. A run paused while queued takes no place until resumed.
Stopping cancels the run at once and frees its place; the step it was on ends `failed`, then `stopped`
is published, and its answer stream ends with `agent:ask.error` `"stopped"`. Events are published in
the order the changes happened.

A step's `label` is an English fallback; clients show their own text by step `id` (`search`, `pack`, `model`).
The label of `pack` says whether a Context Pack was found, with counts or the reason there is none.
A failed run's `error` has credentials removed, since every subscriber sees it.

#### Quick Skill sequences

A run can follow one Quick Skill or an ordered list of them: `start` with `skills`, a list of
`{ name, instructions }` (as `ask.skill` of `brok skill run`; the client reads the skill files, the agent
reads none). Each skill is one step, `skill-1`, `skill-2` and so on, with `kind: "network"`, the skill's
name in `skill` and the label `Quick Skill <name>`; there are no `search` and `model` steps then.

```json
{"action": "start", "name": "release notes", "ask": {"prompt": "Write the notes for v1.2"},
 "skills": [{"name": "plan", "instructions": "..."}, {"name": "write", "instructions": "..."}]}
```

Every step answers the question under its skill, with the result of the step before it appended (its
end kept when it is too long for the 16,000 character prompt limit). All steps stream into the same
answer, separated by a blank line; `agent:ask.done` comes from the last step, with `usage` summed over
the steps. A failed step pauses the run, with the reason in `error`: `resume` goes on with the next skill
(carrying the last good result), `stop` ends the run. A failed last step fails the run. Pause and stop
work between skills as between any steps.

A run follows at most 16 Quick Skills; give either `skills` or `ask.skill`, not both. Each step has the
caps of one question (ADR 0022). A Quick Skill only steers the model: it grants no permission, whatever
the level, and runs no tools.

`agent:run` has no owners: any client on the local bus can list every run and pause or stop any of
them, as with every topic on the bus. The last 50 ended runs stay in the list; runs live in memory and
end with the agent.

## Agent-execution providers

brok-agent can ask an installed coding agent (Claude Code, Codex, Gemini CLI, Qwen Code, or a program you
declare) to do one bounded task inside named repositories
([#28](https://github.com/brokspace/brok-agent/issues/28), [decision record](https://github.com/brokspace/brok-agent/blob/staging/docs/adr/0001-agent-execution-providers.md)).
`brok work <task>` (brok 0.37 and newer) uses it for the planning steps of `/work`. It is **off unless you switch a
provider on** in your own `agent-exec.json`, in the Brokspace config folder (`$BROK_CONFIG_DIR`, else
`$XDG_CONFIG_HOME/brokspace`, else `~/.config/brokspace`); a repository's `brok.yml` cannot declare one. With no
file, or nothing enabled, the agent does not even subscribe to `agent:exec`.

```json
{
  "providers": {
    "claude": { "kind": "claude", "enabled": true },
    "gemini": { "kind": "gemini", "enabled": true }
  },
  "connectors": { "github": { "enabled": true, "read_only_tools": ["search_issues"] } }
}
```

`kind` is `claude`, `codex`, `gemini`, `qwen` or `command` (with an absolute `path`); `env_pass` lists the variable
names a provider may see. `connectors` hands integrations installed with `brok integration add` to a run, only the
tools listed in `read_only_tools`. Then `brok restart` and `brok work --providers`.

- A run needs a policy envelope: level (default, guided, copilot, autonomous), mode (`read-only`, `plan`, or
  `edit` where you turned it on), repositories of one Meta Workspace, allowed tool classes, a time, output and optional token
  budget, and the approvals already given. A level never grants a permission; writes, commands, network and
  connector tools need an approval, and a destructive action is never approved in advance.
- A request the agent cannot honour is refused, not changed. Codex only gets told which repositories to use, so
  a policy must accept an advisory scope by name.
- The result says what the agent confirmed: `completed`, `unconfirmed` (it exited without saying it finished),
  `needs_approval`, `failed`, `timed_out`, `cancelled` or `unavailable`. It keeps a bounded summary and counts,
  not the transcript.
- The agent starts in an empty folder with a cleared environment: only the variable **names** you declare are
  passed, never repository settings.
- `edit` mode is off unless you set `edit: true` on a Claude Code, Codex or command provider in
  `agent-exec.json`. The agent then works in an isolated git worktree of each repository (committed state, in
  your cache folder), never in your checkout. Its changes come back as a diff preview (`tool` and
  `approval_required` events, the shapes of `brok --allow-writes`), and nothing is applied until an
  `agent:exec.approval` with `approve`: then they are committed to a new branch `brok/exec/<task id>`; your
  working tree, index and `HEAD` are not touched. A connector tool that writes must also be approved by name
  (`approved_tools: ["connector/tool"]`).
- Gemini CLI and Qwen Code run read-only and plan only; like Codex, their scope is advisory.

## Guardrails

- Prompts must be non-empty and at most 16 000 characters.
- A file that holds credentials is never sent for review, whatever `review.include` says (see `review.include` above). The scrubbing below is a second line of defence, not a guarantee.
- Retrieved context and files sent for review are scrubbed of AWS keys, GitHub/Slack tokens, `sk-` style
  API keys, PEM private keys and `password = "..."` style assignments before leaving the machine.

## Learn from this shard

Writing your own shard? Start with [Write your first shard](https://github.com/brokspace/brok/blob/staging/docs/shard-tutorial.md);
then this one shows the patterns of a larger shard:

| You want to | Look at |
|---|---|
| Wire the bus: context, settings, subscriptions, shutdown | `src/main.rs` (`run`) |
| Parse your settings with defaults | `src/settings.rs` |
| Answer a request with streamed replies | `src/ask.rs` (`handle`, `client.reply`) |
| Ask the index a question | `src/ask.rs` (`client.call::<SearchRequest, SearchResults>`) |
| Keep blocking work off the event loop | `src/main.rs` (`spawn_blocking`), `src/watch.rs` |
| Publish your own events | `src/review.rs`, `src/tracker.rs` |
| Use the user's LLM providers without handling keys in files | `src/llm.rs` |
| Remove secrets before anything leaves the machine | `src/guardrails.rs` |
| Run an external agent under a policy envelope, with fake programs in tests | `src/agent_exec/` |
| Keep the manifest and the code in agreement | the manifest test in `src/main.rs` |

## Development

The SDK comes from crates.io. To change `brok-sdk` at the same time, clone it next to this repository and
run `brok/scripts/bootstrap.sh`, which patches the dependency to your checkout.

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

To iterate on the agent against a real workspace, install your working copy into the workspace and start
the runtime:

```sh
brok shard install ../brok-agent   # builds with the manifest's build command
brok run                            # starts the bus and the agent
brok ask "where are bus replies routed?"
```

You can also run it in your terminal while the bus is up: disable it in `brok.yml`
(`shards.brok-agent.enabled: false`), then start it with the endpoint and a token issued by the runtime
(`BROK_ENDPOINT`, `BROK_TOKEN`), e.g. `RUST_LOG=brok_agent=debug cargo run`. Logs go to stderr.

## Releasing

Bump the version in a PR to `staging`, merge the release PR into `main`, then push a `vX.Y.Z` tag on
`main` (`git tag vX.Y.Z origin/main && git push origin vX.Y.Z`). The release workflow builds binaries for Linux, macOS and Windows (x86_64 and
aarch64), attaches them with `.sha256` files and prints the `releases` block to paste into
`shard.json`, so `brok shard install` downloads a checksum-verified binary instead of compiling.

## License

Licensed under the [MIT license](https://github.com/brokspace/brok-agent/blob/staging/LICENSE). Releases up to v0.12.0 remain available under `MIT OR Apache-2.0`.
Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this
crate by you shall be licensed under the MIT license, without any additional terms or conditions.
