# Entire as an engineering-context provider

Status: discovery done, adapter **not** implemented (brokspace/brok-agent#27). Written 2026-12-10 from Entire's public documentation (docs.entire.com and the README of github.com/entireio/cli). Nothing here was tested against an installed Entire.

## Decision

Entire's documentation does not (yet) describe a stable, versioned interface to read session and checkpoint context, so the agent ships no Entire adapter and guesses nothing about its storage. It ships the contract an adapter will plug into ([`src/provider.rs`](../src/provider.rs)), which is not wired into `agent:ask`: requests are built exactly as before. Revisit when the points under "What would unblock an adapter" are met.

## What Entire documents

| Surface | Documented | What is missing for us |
|---|---|---|
| CLI: `entire checkpoint list --json`, `entire checkpoint explain [id] --json`, `--transcript` (JSONL), `entire checkpoint tokens --json` | Flags and the fact that `explain --json` "emits metadata only" and lists `tasks`, `subagent_tokens`, `subagent_tokens_complete`, `api_call_count` | The JSON fields (ids, timestamps, files, session ids) are not specified; no schema, no schema version, no exit codes, no stability or deprecation statement. The docs page for checkpoint storage says it was verified against CLI 0.10.2 while the latest release is 0.13.6 (2026-12-02): the CLI moves fast. The inspection guide mentions `--json` for `list` but not for `explain`, so even the docs disagree. |
| Checkpoint storage: refs `refs/entire/checkpoints/<shard>/<id>` (`git-refs`, 26 character ULIDs) or the branch `entire/checkpoints/v1` (`git-branch`, 12 hex characters), commits linked by an `Entire-Checkpoint` trailer | The layout of refs and ids, and that the backend is chosen in `.entire/settings.json` | The files and metadata inside a checkpoint are not documented, and the page does not offer the layout as a supported interface. Two backends differ in ids and sharding, and a legacy one exists. Reading it directly would depend on internals. |
| Hosted API (control plane and regional, OpenAPI specs for core, git, sessions, trails, webhooks), Go SDK, hosted MCP server | Exists | Needs an Entire account and sends questions to entire.com, which breaks local-first unless the user opts in. The getting-started page says "Plugins are in early access. Experimental endpoints may change", and `entire api` is documented as "internal and can change without notice". The MCP page has no stability label. Not evaluated in detail here. |
| `entire-<name>` plugins, the Agent Integration Protocol | Exists | These add agents and commands to Entire (the capture side); neither is a way to read context out. Not evaluated in detail. |
| Privacy | Checkpoints hold metadata, prompts and transcripts, not source files; "Redaction is best effort"; anyone who can read the repository can read the transcripts (public repository: everyone) | Raw agent session files and externalized images are not redacted. |

## Why not implement an adapter now

- The one local, offline, read-only candidate is the CLI with `--json`. Its output has no documented schema or version, so an adapter would parse fields by guess, and a CLI update could change them silently (the issue says: do not depend on undocumented formats without an explicit compatibility plan).
- Reading the refs or branch directly is the same problem one level lower, and across two backends.
- The hosted API and MCP server work, but they need an account and a network call to a third party.

## What would unblock an adapter

Any one of these, from Entire, documented:

1. A JSON schema (or field list) for `checkpoint list --json` and `checkpoint explain --json` with a schema version field and a compatibility promise, or
2. A statement that the checkpoint layout is a supported read interface, with the metadata files described, or
3. An opt-in decision by the maintainers to use the hosted API/MCP, with the privacy consequences accepted.

Then the adapter is a small module: run `entire checkpoint list --json --session ...` in the repository folder (permission `process: entire` in `shard.json`: a one-way door, called out in that PR), map the fields to `provider::Item`, and fail soft. Check the installed `entire --version` against a documented range and treat anything else as unavailable.

## The provider contract (`src/provider.rs`)

- `ContextProvider::fetch(&Query) -> Result<Vec<Item>, Error>`: read-only. `Item` carries provider, kind (session or checkpoint), id, repository, revision, session id, timestamp, files and a short summary (never a whole transcript).
- `gather` asks only for repositories the user linked (opt in per repository; nothing is asked or sent otherwise), drops items of other repositories or providers, and turns `Unavailable` and `Malformed` into "no items" with a reason, so Brokspace works without Entire.
- `render` puts items under their own heading, marked as external and not memories or workspace files, redacts secrets, and fits them to a limit in a fixed order (newest first, ties by id, an item that does not fit is skipped and smaller ones still get their turn). It reports what it left out and why (`NoRoom` when the share is zero, `OverShare` otherwise), which is the `context_dropped` reason the issue asks for.

## Proposed budget and truncation order (for the first adapter)

Not implemented; to decide with the adapter:

- Provider context gets an explicit share of the context budget (proposal: at most 15%, configurable), taken after the system prompt, skill, question and history, and logged as its own count next to `system`, `history`, `question` and `context`.
- When the budget is full, cut in this order: provider items (oldest first), then retrieved search results (lowest ranked first), then the Context Pack; the history keeps its newest-first rules (#23) and the fixed parts are never cut.
- Any section that ends up with no room is logged with a reason (`context_dropped`), not left to look like an empty search.
- A test fills the budget with identical inputs and asserts the same prompt and the same cut section (`render` already has one for its own part).

## Remaining (needs the adapter)

Settings (enable, linked repositories), the repository identity mapping (brokspace/brok#108), the CLI adapter, wiring into `ask.rs` with the share above, and the log counts.
