//! Pre-indexation review: selected files are sent to the LLM before the
//! `file:changed` event that triggers indexing is published.

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use brok_sdk::BrokClient;
use brok_sdk::payload::{ReviewResult, ReviewVerdict};
use futures_util::{StreamExt, stream};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;

use crate::guardrails::{is_credential_file, redact_secrets};
use crate::llm::{LlmClient, Message};
use crate::settings::{LlmConfig, ReviewSettings};

const MAX_CONCURRENT_REVIEWS: usize = 2;

const REVIEW_PROMPT: &str = "You are a meticulous senior code reviewer. Review the file for bugs, \
security problems and risky changes. Answer ONLY with a JSON object of the form \
{\"verdict\": \"pass\" | \"warn\" | \"fail\", \"summary\": \"<one or two sentences>\"}.";

/// Reviews changed files matching the configured globs.
#[derive(Debug)]
pub struct Reviewer {
    include: GlobSet,
    exclude: GlobSet,
    max_bytes: usize,
    root: PathBuf,
    llm: LlmClient,
}

impl Reviewer {
    /// Builds a reviewer, or `None` when reviews are disabled.
    pub fn new(settings: &ReviewSettings, llm: &LlmConfig, root: PathBuf) -> anyhow::Result<Option<Self>> {
        if !settings.enabled {
            return Ok(None);
        }
        let (_, provider) = llm.resolve(settings.provider.as_deref())?;
        Ok(Some(Self {
            include: glob_set(&settings.include).context("review.include")?,
            exclude: glob_set(&settings.exclude).context("review.exclude")?,
            max_bytes: usize::try_from(settings.max_file_kb.saturating_mul(1024)).unwrap_or(usize::MAX),
            root,
            llm: LlmClient::new(provider)?,
        }))
    }

    /// Whether `path` (workspace relative) is subject to review. A file that holds
    /// credentials never is, whatever `review.include` says: its text would go to
    /// the model, and a masked pattern is no guarantee.
    pub fn selects(&self, path: &str) -> bool {
        !is_credential_file(path) && self.include.is_match(path) && !self.exclude.is_match(path)
    }

    /// Reviews every selected path and publishes one [`ReviewResult`] each.
    pub async fn review_all(&self, client: &BrokClient, paths: &[String]) {
        stream::iter(paths.iter().filter(|p| self.selects(p)))
            .for_each_concurrent(MAX_CONCURRENT_REVIEWS, |path| async move {
                match self.review(path).await {
                    Ok(Some(result)) => {
                        tracing::info!(path, verdict = ?result.verdict, "reviewed");
                        if let Err(e) = client.emit(&result).await {
                            tracing::warn!(error = %e, "cannot publish review result");
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!(path, error = %e, "review failed"),
                }
            })
            .await;
    }

    async fn review(&self, path: &str) -> anyhow::Result<Option<ReviewResult>> {
        let (root, file) = (self.root.clone(), path.to_owned());
        let Some(bytes) = tokio::task::spawn_blocking(move || read_without_links(&root, &file)).await?? else {
            tracing::debug!(path, "not reviewed: gone, or not a file of the workspace itself");
            return Ok(None);
        };
        let head = &bytes[..bytes.len().min(self.max_bytes)];
        if head.contains(&0) {
            return Ok(None); // binary
        }
        let (content, _) = redact_secrets(&String::from_utf8_lossy(head));
        let truncated = if bytes.len() > self.max_bytes { "\n(truncated)" } else { "" };
        let messages =
            [Message::system(REVIEW_PROMPT), Message::user(format!("File: {path}\n```\n{content}\n```{truncated}"))];
        let answer = self.llm.complete(&messages).await?;
        Ok(Some(parse_review(path, &answer)))
    }
}

/// The content of the workspace file `path`, or `None` when there is no such
/// file. A repository can commit a symbolic link to anything of the user's, so
/// none is followed below `root`, in the file or a folder on the way to it, as
/// brok's indexer follows none. `root` itself may be reached through a link.
fn read_without_links(root: &Path, path: &str) -> std::io::Result<Option<Vec<u8>>> {
    // Editors save by replacing the file: look again before giving up.
    for _ in 0..3 {
        // Before opening: a pipe would block.
        let Some(before) = metadata_without_links(root, path)? else { return Ok(None) };
        if !before.is_file() {
            return Ok(None);
        }
        let mut file = match std::fs::File::open(root.join(path)) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        // Replaced by a link between the look and the open, as a checkout does?
        let opened = file.metadata()?;
        if metadata_without_links(root, path)?.is_some_and(|after| same_file(&opened, &after)) {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

/// What is at `path` under `root`; `None` when there is nothing, when a link is
/// on the way or when `path` names something outside `root`.
fn metadata_without_links(root: &Path, path: &str) -> std::io::Result<Option<std::fs::Metadata>> {
    let mut at = root.to_path_buf();
    let mut found = None;
    for component in Path::new(path).components() {
        let Component::Normal(part) = component else { return Ok(None) };
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            // On Windows a junction counts as a link too.
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(None),
            Ok(metadata) => found = Some(metadata),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// The standard library has no file id for Windows yet; the time of creation
/// tells another file apart.
#[cfg(windows)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    b.is_file() && a.creation_time() == b.creation_time()
}

#[cfg(not(any(unix, windows)))]
fn same_file(_: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    b.is_file()
}

fn glob_set(patterns: &[String]) -> Result<GlobSet, globset::Error> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(GlobBuilder::new(pattern).literal_separator(true).build()?);
    }
    builder.build()
}

#[derive(Deserialize)]
struct RawReview {
    verdict: String,
    #[serde(default)]
    summary: String,
}

/// Interprets the model answer, tolerating code fences and chatter around
/// the JSON object. Unparseable answers become a `warn` with the raw text.
pub fn parse_review(path: &str, answer: &str) -> ReviewResult {
    let parsed = answer
        .find('{')
        .zip(answer.rfind('}'))
        .filter(|(start, end)| start < end)
        .and_then(|(start, end)| serde_json::from_str::<RawReview>(&answer[start..=end]).ok());
    let (verdict, summary) = match parsed {
        Some(raw) => {
            let verdict = match raw.verdict.trim().to_ascii_lowercase().as_str() {
                "pass" | "ok" => ReviewVerdict::Pass,
                "fail" | "error" => ReviewVerdict::Fail,
                _ => ReviewVerdict::Warn,
            };
            (verdict, raw.summary.trim().to_owned())
        }
        None => (ReviewVerdict::Warn, answer.trim().chars().take(500).collect()),
    };
    ReviewResult { path: path.to_owned(), verdict, summary }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_strict_json() {
        let r = parse_review("a.rs", r#"{"verdict":"fail","summary":"SQL injection"}"#);
        assert_eq!(r.verdict, ReviewVerdict::Fail);
        assert_eq!(r.summary, "SQL injection");
    }

    #[test]
    fn tolerates_fences_and_chatter() {
        let r = parse_review("a.rs", "Sure!\n```json\n{\"verdict\": \"PASS\", \"summary\": \"fine\"}\n```\nBye");
        assert_eq!(r.verdict, ReviewVerdict::Pass);
        assert_eq!(r.summary, "fine");
    }

    #[test]
    fn falls_back_to_warn() {
        let r = parse_review("a.rs", "looks mostly fine but check the unwrap");
        assert_eq!(r.verdict, ReviewVerdict::Warn);
        assert_eq!(r.summary, "looks mostly fine but check the unwrap");
    }

    #[test]
    fn reads_only_files_of_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.path().join("private"), "private").unwrap();
        let read = |path: &str| read_without_links(&root, path).unwrap();
        assert_eq!(read("src/a.rs").as_deref(), Some("fn a() {}".as_bytes()));
        let absolute = dir.path().join("private").to_string_lossy().into_owned();
        for path in ["", "src", "gone.rs", "../private", "src/../../private", absolute.as_str()] {
            assert_eq!(read(path), None, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn follows_no_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("workspace"), dir.path().join("outside"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("config"), "private").unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}").unwrap();
        symlink(outside.join("config"), root.join("src/out")).unwrap();
        symlink("a.rs", root.join("src/in")).unwrap();
        symlink(&outside, root.join("cfg")).unwrap();
        for path in ["src/out", "src/in", "cfg/config"] {
            assert_eq!(read_without_links(&root, path).unwrap(), None, "{path}");
        }
        // The workspace itself may be behind a link, as under `/var` on macOS.
        symlink(&root, dir.path().join("alias")).unwrap();
        assert!(read_without_links(&dir.path().join("alias"), "src/a.rs").unwrap().is_some());
    }

    /// A reviewer that includes everything, with the settings a repository can write.
    fn reviewer_of_everything() -> Reviewer {
        let llm: LlmConfig = serde_json::from_value(serde_json::json!({
            "default": "m", "providers": { "m": { "base_url": "http://127.0.0.1:9/v1", "model": "x" } }
        }))
        .unwrap();
        let settings =
            ReviewSettings { enabled: true, include: vec!["**".into()], exclude: Vec::new(), ..Default::default() };
        Reviewer::new(&settings, &llm, PathBuf::from("/nowhere")).unwrap().expect("enabled")
    }

    #[test]
    fn files_that_hold_credentials_are_never_reviewed() {
        let reviewer = reviewer_of_everything();
        for path in [".env", "app/.env.local", "keys/server.pem", "deploy/id_ed25519", ".npmrc", "config/secrets.yml"] {
            assert!(!reviewer.selects(path), "{path} would go to the model");
        }
        for path in ["src/main.rs", ".env.example", "README.md"] {
            assert!(reviewer.selects(path), "{path}");
        }
    }

    #[test]
    fn globs_respect_separators() {
        let include = glob_set(&["src/api/**".into()]).unwrap();
        let exclude = glob_set(&["**/*.md".into()]).unwrap();
        assert!(include.is_match("src/api/v1/users.rs"));
        assert!(!include.is_match("src/apiary.rs"));
        assert!(exclude.is_match("README.md"));
        assert!(exclude.is_match("src/api/README.md"));
    }
}
