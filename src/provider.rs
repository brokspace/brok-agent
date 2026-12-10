//! The contract for engineering-context providers (brokspace/brok-agent#27).
//!
//! Engineering context explains why changes were made (agent sessions,
//! checkpoints), not what the files hold now. An external tool such as Entire
//! can supply it; an adapter for one implements [`ContextProvider`]. No adapter
//! ships yet and nothing here is wired into `agent:ask`: the discovery of
//! Entire's integration surface found nothing documented as stable (see
//! `docs/entire-context-provider.md`), so a request is built exactly as before.
//!
//! The rules every adapter lives under:
//!
//! - **Separate.** Items are marked with their provider and rendered under
//!   their own heading. They are neither Brokspace memories nor index content.
//! - **Opt in, per repository.** [`gather`] asks only for repositories the user
//!   linked; without a link nothing is asked and nothing leaves the machine.
//! - **Never in the way.** A provider that is missing, fails or answers
//!   nonsense yields no items and a [`Skipped`] reason; the question is
//!   answered without it.
//! - **Budgeted and deterministic.** [`render`] fits the items to a limit in a
//!   fixed order and says what it left out, so a full budget cuts the same
//!   section on every run and an empty result is never mistaken for "nothing
//!   found".
//! - **Redacted, counts only.** Rendered text goes through
//!   [`crate::guardrails::redact_secrets`]; callers log counts, never text.

// Not used by the agent until an adapter exists; the tests exercise it all.
#![allow(dead_code)]

use crate::context::Limit;
use crate::guardrails::redact_secrets;

/// What is asked of a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// The Brokspace repository, by its stable id (not a path on disk, so a
    /// Meta Workspace with several checkouts maps each to its own context).
    pub repository: String,
    /// The question, for relevance ranking by the provider.
    pub text: String,
    /// Most items wanted.
    pub limit: usize,
}

/// What an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An agent session.
    Session,
    /// A checkpoint of one.
    Checkpoint,
}

/// One piece of engineering context, normalized from the provider's own format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The provider's name (`entire`).
    pub provider: String,
    pub kind: Kind,
    /// The provider's id of the item.
    pub id: String,
    /// The Brokspace repository it belongs to.
    pub repository: String,
    /// The revision it relates to, when known.
    pub revision: Option<String>,
    /// The agent session it came from, when known.
    pub session_id: Option<String>,
    /// When it was made, RFC 3339, when known.
    pub timestamp: Option<String>,
    /// Source files it touched, workspace relative.
    pub files: Vec<String>,
    /// A short summary: why the change was made. Never a whole transcript.
    pub summary: String,
}

/// Why a provider gave nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Not installed, not configured or not reachable.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// It answered, but not in a form the adapter understands.
    #[error("malformed answer: {0}")]
    Malformed(String),
}

/// A source of engineering context. Read-only.
pub trait ContextProvider {
    /// A short stable name, used to mark its items.
    fn name(&self) -> &str;

    /// Context for `query`, best first.
    fn fetch(&self, query: &Query) -> impl std::future::Future<Output = Result<Vec<Item>, Error>> + Send;
}

/// Why [`gather`] gave no items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skipped {
    /// The user did not link this repository: nothing was asked.
    NotLinked,
    /// The provider said why it could not help.
    Failed(Error),
}

/// Asks `provider` for context of `query`, only when `query.repository` is one
/// of `linked`. Items that name another repository, or another provider, are
/// dropped: a provider cannot put context of one repository into the question
/// about another.
pub async fn gather<P: ContextProvider>(provider: &P, linked: &[String], query: &Query) -> Result<Vec<Item>, Skipped> {
    if !linked.contains(&query.repository) {
        return Err(Skipped::NotLinked);
    }
    let items = provider.fetch(query).await.map_err(Skipped::Failed)?;
    Ok(items
        .into_iter()
        .filter(|item| item.repository == query.repository && item.provider == provider.name())
        .take(query.limit)
        .collect())
}

/// Heading of the provider section of a prompt.
pub const HEADING: &str = "## Engineering context from an external tool (not workspace files or memories)\n\n";

/// Why items were left out of a [`Section`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// The share was zero: the fixed parts of the prompt took the room.
    NoRoom,
    /// Some items did not fit; the oldest were cut first.
    OverShare,
}

/// The provider items that fit their share.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Section {
    /// Markdown, secrets redacted; empty when nothing fits.
    pub text: String,
    /// Items in it.
    pub kept: usize,
    /// Items left out, and why; `None` when all fit.
    pub dropped: Option<(usize, Dropped)>,
    /// Secrets redacted from it.
    pub redactions: usize,
}

/// Renders `items` within `limit`. The order is fixed: newest first (items
/// without a timestamp last), ties by provider then id, and an item that does
/// not fit is skipped while smaller ones after it still get their chance. The
/// same items and limit give the same text.
pub fn render(items: &[Item], limit: Limit) -> Section {
    let mut ordered: Vec<&Item> = items.iter().collect();
    ordered.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| (&a.provider, &a.id).cmp(&(&b.provider, &b.id))));
    let mut section = Section::default();
    let (mut used, max) = (0, limit.amount());
    let heading_cost = limit.cost(HEADING);
    let mut text = String::new();
    for item in &ordered {
        let block = block(item);
        let cost = limit.cost(&block) + if section.kept == 0 { heading_cost } else { 0 };
        if used + cost <= max {
            used += cost;
            text.push_str(&block);
            section.kept += 1;
        }
    }
    if section.kept > 0 {
        let (redacted, count) = redact_secrets(&format!("{HEADING}{text}"));
        section.text = redacted;
        section.redactions = count;
    }
    let left = ordered.len() - section.kept;
    if left > 0 {
        section.dropped = Some((left, if max == 0 { Dropped::NoRoom } else { Dropped::OverShare }));
    }
    section
}

fn block(item: &Item) -> String {
    let kind = match item.kind {
        Kind::Session => "session",
        Kind::Checkpoint => "checkpoint",
    };
    let mut line = format!("### {} {kind} {}", item.provider, item.id);
    for (label, value) in [("revision", &item.revision), ("session", &item.session_id), ("at", &item.timestamp)] {
        if let Some(value) = value {
            line.push_str(&format!(" ({label} {value})"));
        }
    }
    let files = if item.files.is_empty() { String::new() } else { format!("Files: {}\n", item.files.join(", ")) };
    format!("{line}\n{files}{}\n\n", item.summary.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider with a fixed answer, which keeps what it was asked.
    struct Fake {
        answer: Result<Vec<Item>, Error>,
        asked: std::sync::Mutex<Vec<Query>>,
    }

    impl Fake {
        fn new(answer: Result<Vec<Item>, Error>) -> Self {
            Self { answer, asked: Default::default() }
        }
    }

    impl ContextProvider for Fake {
        fn name(&self) -> &str {
            "entire"
        }

        async fn fetch(&self, query: &Query) -> Result<Vec<Item>, Error> {
            self.asked.lock().unwrap().push(query.clone());
            self.answer.clone()
        }
    }

    fn item(id: &str, repository: &str, at: Option<&str>, summary: &str) -> Item {
        Item {
            provider: "entire".into(),
            kind: Kind::Checkpoint,
            id: id.into(),
            repository: repository.into(),
            revision: Some("abc123".into()),
            session_id: Some("s1".into()),
            timestamp: at.map(str::to_owned),
            files: vec!["src/auth.rs".into()],
            summary: summary.into(),
        }
    }

    fn query(repository: &str) -> Query {
        Query { repository: repository.into(), text: "why was refresh moved".into(), limit: 5 }
    }

    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(future)
    }

    #[test]
    fn an_unlinked_repository_is_never_asked() {
        let fake = Fake::new(Ok(vec![item("1", "a", None, "x")]));
        let got = run(gather(&fake, &["b".to_owned()], &query("a")));
        assert_eq!(got, Err(Skipped::NotLinked));
        assert!(fake.asked.lock().unwrap().is_empty());
        let got = run(gather(&fake, &[], &query("a")));
        assert_eq!(got, Err(Skipped::NotLinked));
    }

    #[test]
    fn a_missing_or_broken_provider_degrades_to_nothing() {
        let linked = ["a".to_owned()];
        for error in [Error::Unavailable("not installed".into()), Error::Malformed("not JSON".into())] {
            let fake = Fake::new(Err(error.clone()));
            assert_eq!(run(gather(&fake, &linked, &query("a"))), Err(Skipped::Failed(error)));
        }
    }

    #[test]
    fn only_items_of_the_asked_repository_and_provider_pass() {
        let mut foreign = item("3", "a", None, "x");
        foreign.provider = "other".into();
        let fake = Fake::new(Ok(vec![
            item("1", "a", None, "mine"),
            item("2", "b", None, "another repository"),
            foreign,
            item("4", "a", None, "mine too"),
        ]));
        let got = run(gather(&fake, &["a".to_owned()], &query("a"))).unwrap();
        assert_eq!(got.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["1", "4"]);
        let limited = Query { limit: 1, ..query("a") };
        assert_eq!(run(gather(&fake, &["a".to_owned()], &limited)).unwrap().len(), 1);
    }

    #[test]
    fn items_are_marked_and_kept_apart_from_memories() {
        let section = render(
            &[item("c1", "a", Some("2026-12-01T10:00:00Z"), "Moved refresh out of the handler.")],
            Limit::Tokens(500),
        );
        assert!(section.text.starts_with(HEADING) && section.text.contains("not workspace files or memories"));
        assert!(
            section.text.contains("### entire checkpoint c1 (revision abc123) (session s1) (at 2026-12-01T10:00:00Z)")
        );
        assert!(section.text.contains("Files: src/auth.rs") && section.dropped.is_none());
    }

    #[test]
    fn secrets_in_provider_text_are_redacted() {
        let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
        let section = render(&[item("c1", "a", None, &format!("used {secret} to test"))], Limit::Tokens(500));
        assert!(!section.text.contains(secret) && section.redactions == 1);
    }

    #[test]
    fn a_full_budget_cuts_the_same_items_on_every_run() {
        let items: Vec<Item> = (1..=6)
            .map(|n| item(&format!("c{n}"), "a", Some(&format!("2026-12-0{n}T10:00:00Z")), &"why ".repeat(40)))
            .collect();
        let cost = Limit::Tokens(0).cost(&block(&items[0]));
        // Room for the heading and three items.
        let limit = Limit::Tokens(Limit::Tokens(0).cost(HEADING) + cost * 3);
        let first = render(&items, limit);
        assert_eq!((first.kept, first.dropped), (3, Some((3, Dropped::OverShare))));
        // The newest are kept, whatever order the provider answered in.
        for n in 4..=6 {
            assert!(first.text.contains(&format!("checkpoint c{n} ")), "c{n}");
        }
        assert!(!first.text.contains("checkpoint c1 "));
        let mut shuffled = items.clone();
        shuffled.reverse();
        shuffled.rotate_left(2);
        assert_eq!(render(&shuffled, limit), first);
        assert_eq!(render(&items, limit), first);
    }

    #[test]
    fn no_room_is_reported_instead_of_looking_like_nothing_found() {
        let items = [item("c1", "a", None, "why")];
        let section = render(&items, Limit::Tokens(0));
        assert_eq!(section, Section { dropped: Some((1, Dropped::NoRoom)), ..Section::default() });
        assert_eq!(render(&[], Limit::Tokens(0)), Section::default());
    }

    #[test]
    fn a_smaller_item_still_fits_after_one_that_does_not() {
        let big = item("big", "a", Some("2026-12-09T00:00:00Z"), &"long ".repeat(400));
        let small = item("small", "a", Some("2026-12-01T00:00:00Z"), "short");
        let section = render(&[big, small], Limit::Tokens(120));
        assert_eq!(section.kept, 1);
        assert!(section.text.contains("checkpoint small ") && section.dropped == Some((1, Dropped::OverShare)));
    }
}
