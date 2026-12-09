//! Context Packs (brokspace/brok#372) as context of `agent:ask`.
//!
//! brok builds the pack: the code, decisions, conventions, risks and recent
//! commits that bear on the question, each marked with how far it can be
//! relied on. The agent asks for it over the bus next to the search, gives its
//! text a share of the context budget, cites its items and says what happened.
//! The text goes in whole, as brok wrote it, or not at all: cutting it here
//! would separate content from its marks.
//!
//! A pack is optional. Whatever goes wrong, the question is answered with the
//! search results alone, exactly as without this module.

use std::time::Duration;

use brok_sdk::prelude::*;
use tokio::time::Instant;

use crate::context::Limit;
use crate::guardrails::redact_secrets;

/// Bus identity of the service that answers `index:pack`. The bus stamps it, so
/// no shard can pass for it.
const INDEX_SERVICE: &str = "brok-index";

/// Sends `request` to the index service and waits for its answer: the first
/// reply with a `Res` payload that comes from the service itself. Another shard
/// may be allowed to subscribe to `index:*` too, and a reply it sends first is
/// not an answer: it could put text of its own among the results the model is
/// told to trust.
pub async fn ask_index<Req: Payload, Res: Payload>(
    client: &BrokClient,
    request: &Req,
    timeout: Duration,
) -> Result<Res, ClientError> {
    let mut replies = client.request(Event::from_payload(request)?).await?;
    let deadline = Instant::now() + timeout;
    loop {
        let reply = replies.next_timeout(deadline.saturating_duration_since(Instant::now())).await?;
        if reply.source == INDEX_SERVICE && reply.is::<Res>() {
            return Ok(reply.decode()?);
        }
    }
}

/// How long brok may take to build a pack, counted from when it was asked.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// Largest pack asked for, whatever the budget: brok's own default size.
const MAX_TOKENS: usize = 6_000;
const MAX_BYTES: usize = MAX_TOKENS * 3;
/// Smallest limits brok builds a pack with.
const MIN_TOKENS: usize = 600;
const MIN_BYTES: usize = 2_048;
/// Room left for redaction and rounding.
const SLACK: usize = 24;

/// Before the text of the pack in the prompt.
pub const NOTE: &str = "The Context Pack below was collected for this question. Cite what you use from it by the \
name on its `###` line, after the marks.";
/// Before the search results that follow a pack, so that their headings are not
/// read as items of the pack, which no mark would call current.
pub const RESULTS_HEADING: &str = "# Search results\n\n";

/// The part of a context budget a pack may take: half, so the search results
/// keep the rest.
fn share(context: Limit) -> usize {
    context.amount() / 2
}

/// Limits to ask brok for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Size {
    max_tokens: Option<usize>,
    max_bytes: Option<usize>,
}

/// The size of pack that fits the context budget of the first model, and of
/// the fallbacks that have room for one too. `None`: the first model has no
/// room for a pack.
pub fn size(contexts: &[Limit]) -> Option<Size> {
    let mut size = Size::default();
    for (i, &context) in contexts.iter().enumerate() {
        let overhead = context.cost(NOTE) + context.cost(RESULTS_HEADING) + SLACK;
        let room = share(context).saturating_sub(overhead);
        let (slot, min, max) = match context {
            Limit::Tokens(_) => (&mut size.max_tokens, MIN_TOKENS, MAX_TOKENS),
            Limit::Chars(_) => (&mut size.max_bytes, MIN_BYTES, MAX_BYTES),
        };
        if room < min {
            if i == 0 {
                return None;
            }
            continue;
        }
        let room = room.min(max);
        *slot = Some(slot.map_or(room, |current| current.min(room)));
    }
    (size != Size::default()).then_some(size)
}

/// A pack that was asked for and not yet received.
pub struct Asked {
    replies: Replies,
    deadline: Instant,
}

/// Asks brok for the pack of `task`. The error is why there will be none.
pub async fn ask(client: &BrokClient, task: &str, size: Size, wait: Duration) -> Result<Asked, String> {
    let request = PackRequest::new(task).max_tokens(size.max_tokens).max_bytes(size.max_bytes);
    let failed = |e: &dyn std::fmt::Display| format!("it could not be asked for: {e}");
    let event = Event::from_payload(&request).map_err(|e| failed(&e))?;
    let replies = client.request(event).await.map_err(|e| failed(&e))?;
    Ok(Asked { replies, deadline: Instant::now() + wait })
}

impl Asked {
    /// The pack, if it is worth putting in a prompt.
    pub async fn receive(mut self) -> Result<ContextPack, String> {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let reply = match self.replies.next_timeout(remaining).await {
                Ok(reply) => reply,
                Err(ClientError::Timeout) => return Err("brok did not build it in time".into()),
                Err(ClientError::Rejected { .. }) => {
                    return Err("brok-agent may not publish index:pack here: reinstall it (`brok init`)".into());
                }
                Err(e) => return Err(format!("it could not be received: {e}")),
            };
            // Another shard allowed on `index:*` could answer too.
            if reply.source != INDEX_SERVICE || !reply.is::<PackReply>() {
                continue;
            }
            let reply: PackReply = reply.decode().map_err(|e| format!("brok's answer cannot be read: {e}"))?;
            return usable(reply);
        }
    }
}

/// The pack of `reply`, unless it adds nothing.
fn usable(reply: PackReply) -> Result<ContextPack, String> {
    let Some(pack) = reply.pack else {
        let error = reply.error.unwrap_or_else(|| "it sent none".into());
        return Err(format!("brok could not build it: {}", redact_secrets(&error).0));
    };
    if pack.schema != 1 {
        return Err(format!("its format ({}) is newer than this brok-agent reads: update brok-agent", pack.schema));
    }
    if pack.index.status == "missing" {
        return Err("the workspace has no index yet: run `brok index`".into());
    }
    if pack.items.is_empty() || pack.text.trim().is_empty() {
        return Err("it is empty: nothing in the workspace was found for this question".into());
    }
    Ok(pack)
}

/// A pack placed in a prompt.
pub struct Placed {
    /// What goes before the search results.
    pub block: String,
    /// What the answer can cite.
    pub sources: Vec<SourceRef>,
    /// Secrets redacted from it.
    pub redactions: usize,
}

/// `pack` as the start of a context within `context`, when it fits its share.
pub fn place(pack: &ContextPack, context: Limit) -> Option<Placed> {
    let (text, redactions) = redact_secrets(&pack.text);
    let block = format!("{NOTE}\n\n{}\n\n", text.trim_end());
    (context.cost(&block) <= share(context)).then(|| Placed { block, sources: sources(pack), redactions })
}

/// What is left of `context` for the search results after `block`.
pub fn rest(context: Limit, block: &str) -> Limit {
    let used = context.cost(block) + context.cost(RESULTS_HEADING) + context.cost("12345678\n```\n");
    context.with_amount(context.amount().saturating_sub(used))
}

/// What to report when `pack` is in the prompt.
pub fn used(pack: &ContextPack) -> PackUse {
    let cut = pack.omitted.by_reason.get("size").copied().unwrap_or(0);
    PackUse::included(pack.items.len(), pack.omitted.total, cut)
}

/// The label of the run step of a pack in use.
pub fn label(report: &PackUse) -> String {
    format!("Context Pack: {} items, {} left out ({} to fit)", report.items, report.omitted, report.cut_to_fit)
}

/// The items of a pack that are files, as sources of the answer. Commits have
/// no file: they are cited by name in the text only.
fn sources(pack: &ContextPack) -> Vec<SourceRef> {
    let mut sources: Vec<SourceRef> = Vec::new();
    for item in &pack.items {
        let Some(path) = &item.path else { continue };
        // Knowledge is cited by its name and, like a memory found by search,
        // covers its title and text.
        let source = if item.scope.is_some() {
            let lines = u32::try_from(item.content.lines().count()).unwrap_or(u32::MAX).saturating_add(2);
            SourceRef { path: path.clone(), start_line: 1, end_line: lines, symbol: Some(item.reference.clone()) }
        } else {
            SourceRef {
                path: path.clone(),
                start_line: item.start_line.unwrap_or(0),
                end_line: item.end_line.unwrap_or(0),
                symbol: Some(item.title.clone()).filter(|title| title != path),
            }
        };
        if !sources.contains(&source) {
            sources.push(source);
        }
    }
    sources
}

/// The search results that add something to `pack`. A hit is dropped when the
/// pack already has it whole, or has the knowledge of its file with a mark the
/// hit would not carry.
pub fn without_repeated(hits: &[SearchHit], pack: &ContextPack) -> Vec<SearchHit> {
    let repeats = |item: &PackItem, hit: &SearchHit| {
        if item.path.as_deref() != Some(hit.path.as_str()) {
            return false;
        }
        if item.scope.is_some() {
            return hit.kind == "memory" || item.status != "active" || !item.truncated;
        }
        let covers = item.start_line.zip(item.end_line).is_some_and(|(s, e)| s <= hit.start_line && hit.end_line <= e);
        covers && !item.truncated && !item.index_stale
    };
    hits.iter().filter(|hit| !pack.items.iter().any(|item| repeats(item, hit))).cloned().collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// A pack as brok sends it.
    pub(crate) fn pack(text: &str, items: Value) -> ContextPack {
        serde_json::from_value(json!({
            "schema": 1, "text": text, "index": { "status": "current" }, "items": items,
            "omitted": { "total": 3, "by_reason": { "size": 1, "low-relevance": 2 } }
        }))
        .unwrap()
    }

    fn items() -> Value {
        json!([
            { "section": "decisions", "kind": "decision", "ref": "shared:tokens", "scope": "shared",
              "path": ".brokspace-memory/tokens.md", "status": "stale", "content": "one\ntwo", "truncated": true },
            { "section": "code", "kind": "code", "ref": "src/auth.rs:10-20", "title": "refresh",
              "path": "src/auth.rs", "start_line": 10, "end_line": 20, "status": "active", "content": "fn refresh" },
            { "section": "code", "kind": "code", "ref": "src/old.rs", "title": "src/old.rs",
              "path": "src/old.rs", "index_stale": true, "status": "active", "content": "x" },
            { "section": "changes", "kind": "commit", "ref": "commit:abc", "status": "active", "content": "c" },
        ])
    }

    fn hit(path: &str, kind: &str, start: u32, end: u32) -> SearchHit {
        SearchHit {
            chunk_id: format!("{path}#{start}"),
            partition: "root".into(),
            path: path.into(),
            language: "rust".into(),
            kind: kind.into(),
            symbol: None,
            signature: None,
            start_line: start,
            end_line: end,
            score: 1.0,
            content: "body".into(),
        }
    }

    #[test]
    fn the_size_asked_for_fits_every_model_that_has_room() {
        // The character limits of a model without a token budget.
        let chars = size(&[Limit::Chars(24_000)]).unwrap();
        assert!(chars.max_tokens.is_none());
        assert!(chars.max_bytes.unwrap() < 12_000 && chars.max_bytes.unwrap() > 11_000);
        // A fallback with a token budget adds its own limit; the smallest wins.
        let both = size(&[Limit::Chars(1_000_000), Limit::Tokens(5_000), Limit::Tokens(4_000)]).unwrap();
        assert_eq!(both.max_bytes, Some(MAX_BYTES));
        assert!(both.max_tokens.unwrap() < 2_000);
        // A fallback with no room does not cost the first model its pack.
        assert!(size(&[Limit::Tokens(50_000), Limit::Tokens(100)]).unwrap().max_tokens == Some(MAX_TOKENS));
        for none in [Limit::Tokens(1_200), Limit::Chars(4_000), Limit::Tokens(0)] {
            assert_eq!(size(&[none, Limit::Tokens(50_000)]), None, "{none:?}");
        }
    }

    #[test]
    fn a_pack_goes_in_whole_or_not_at_all_with_secrets_redacted() {
        let text = format!("# Context Pack\n> key AKIAABCDEFGHIJKLMNOP\n{}", "> x\n".repeat(100));
        let pack = pack(&text, items());
        let placed = place(&pack, Limit::Tokens(1_000)).unwrap();
        assert!(placed.block.starts_with(NOTE) && placed.block.contains("# Context Pack"));
        assert_eq!(placed.redactions, 1);
        assert!(!placed.block.contains("AKIA"));
        assert!(place(&pack, Limit::Tokens(200)).is_none());
        let report = used(&pack);
        assert_eq!((report.used, report.items, report.omitted, report.cut_to_fit), (true, 4, 3, 1));
    }

    #[test]
    fn items_with_a_file_are_sources() {
        let sources = sources(&pack("t", items()));
        let shown: Vec<_> =
            sources.iter().map(|s| (s.path.as_str(), s.start_line, s.end_line, s.symbol.as_deref())).collect();
        assert_eq!(
            shown,
            [
                (".brokspace-memory/tokens.md", 1, 4, Some("shared:tokens")),
                ("src/auth.rs", 10, 20, Some("refresh")),
                ("src/old.rs", 0, 0, None),
            ]
        );
    }

    #[test]
    fn search_results_that_repeat_the_pack_are_dropped() {
        let hits = vec![
            hit(".brokspace-memory/tokens.md", "memory", 1, 5),
            // A stale record found as a document would read as current.
            hit(".brokspace-memory/tokens.md", "section", 1, 5),
            hit("src/auth.rs", "function", 12, 18),
            hit("src/auth.rs", "function", 15, 40),
            hit("src/old.rs", "function", 1, 5),
            hit("src/other.rs", "function", 1, 5),
        ];
        let kept = without_repeated(&hits, &pack("t", items()));
        let kept: Vec<_> = kept.iter().map(|h| (h.path.as_str(), h.start_line)).collect();
        assert_eq!(kept, [("src/auth.rs", 15), ("src/old.rs", 1), ("src/other.rs", 1)]);
    }

    #[test]
    fn packs_that_add_nothing_are_not_used() {
        let reply = |value: Value| serde_json::from_value::<PackReply>(value).unwrap();
        let why = |value: Value| usable(reply(value)).unwrap_err();
        assert!(why(json!({ "error": "max_tokens must be" })).contains("could not build it: max_tokens"));
        assert!(why(json!({})).contains("sent none"));
        assert!(why(json!({ "pack": { "schema": 2, "text": "t" } })).contains("newer"));
        let missing = json!({ "pack": { "schema": 1, "text": "t", "index": { "status": "missing" },
                                        "items": [{ "ref": "a" }] } });
        assert!(why(missing).contains("no index"));
        assert!(why(json!({ "pack": { "schema": 1, "text": "# Context Pack", "items": [] } })).contains("empty"));
    }
}
