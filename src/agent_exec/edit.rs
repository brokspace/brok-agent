//! `edit` mode, approval first (brokspace/brok-agent#194).
//!
//! An edit run never touches the user's working tree. Before the agent starts,
//! each repository of the scope gets an isolated git worktree in the user's
//! cache folder, detached at the repository's `HEAD` (committed state only:
//! uncommitted changes of the user are not in it). The agent is given those
//! folders instead of the repositories. When it is done, every change it made
//! is collected as a diff and becomes a [`Proposal`]: a `tool` and an
//! `approval_required` event in the shape of brok's `--allow-writes` protocol
//! (brokspace/brok#152, `crates/brok-cli/src/approvals.rs`): `{id, name,
//! input_summary, writes: [{path, change, diff}]}`, paths relative to the
//! repository, secrets masked, each diff cut to [`MAX_DIFF_CHARS`].
//!
//! Nothing is applied without an explicit `approve` for that id. Approving
//! commits the changes in the worktree to a new branch `brok/exec/<task id>`
//! of each repository; the user's checkout, index and `HEAD` stay as they
//! are, and merging the branch is the user's step. Rejecting, an unknown id
//! or a proposal older than [`PROPOSAL_TTL`] removes the worktree and leaves
//! nothing behind. Git runs with hooks off (`core.hooksPath=/dev/null`) and
//! no signing prompt, so a repository's own hooks never run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Repository;

/// How long a proposal waits for a decision before it is dropped.
pub const PROPOSAL_TTL: Duration = Duration::from_secs(60 * 60);
/// Longest diff of one file in an event, in characters (as brok).
pub const MAX_DIFF_CHARS: usize = 8_000;
/// Most files one proposal may change (as brok).
pub const MAX_WRITES: usize = 50;
/// Most proposals waiting at once; a new edit run is refused beyond it.
pub const MAX_PENDING: usize = 8;

fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", "-c", "core.fsmonitor=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null());
    command
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = git(dir).args(args).output().map_err(|e| format!("cannot run git: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {}", args.first().unwrap_or(&""), stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// One repository and its isolated worktree.
#[derive(Debug, Clone)]
pub struct Isolated {
    pub id: String,
    /// The user's repository: only ever written by an approved commit to a
    /// new branch.
    pub repository: PathBuf,
    /// The worktree the agent works in.
    pub worktree: PathBuf,
    /// The commit the worktree starts from.
    pub base: String,
}

/// The worktrees of one edit run.
#[derive(Debug)]
pub struct Sandbox {
    pub task_id: String,
    pub folder: PathBuf,
    pub repositories: Vec<Isolated>,
}

/// A valid branch suffix from a task id (`[A-Za-z0-9._:-]`, see the policy).
fn branch_name(task_id: &str) -> String {
    let clean: String =
        task_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    format!("brok/exec/{}", clean.trim_matches('-'))
}

impl Sandbox {
    /// Makes one detached worktree per repository under `parent` (outside the
    /// workspace). Refused when a repository is not a git repository with a
    /// commit, or its branch for this task already exists.
    pub fn create(task_id: &str, repositories: &[Repository], parent: &Path) -> Result<Sandbox, String> {
        let folder = parent.join(format!("{}-{}", branch_name(task_id).replace('/', "-"), uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).map_err(|e| format!("cannot prepare {}: {e}", folder.display()))?;
        let mut sandbox = Sandbox { task_id: task_id.to_owned(), folder: folder.clone(), repositories: Vec::new() };
        for repository in repositories {
            let made = (|| {
                let top = run_git(&repository.path, &["rev-parse", "--show-toplevel"])
                    .map_err(|_| format!("`{}` is not a git repository: edit mode needs one", repository.id))?;
                let top = crate::cli::canonical(Path::new(top.trim()));
                if top != crate::cli::canonical(&repository.path) {
                    return Err(format!("`{}` is not the top folder of its git repository", repository.id));
                }
                let base = run_git(&repository.path, &["rev-parse", "--verify", "HEAD^{commit}"])
                    .map_err(|_| format!("`{}` has no commit to start from", repository.id))?
                    .trim()
                    .to_owned();
                let branch = branch_name(task_id);
                if run_git(&repository.path, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
                    .is_ok()
                {
                    return Err(format!("`{}` already has a branch `{branch}`: use another task id", repository.id));
                }
                let worktree = folder.join(&repository.id);
                let target = worktree.to_string_lossy().into_owned();
                run_git(&repository.path, &["worktree", "add", "--detach", "--quiet", &target, &base])?;
                Ok(Isolated {
                    id: repository.id.clone(),
                    repository: repository.path.clone(),
                    worktree: crate::cli::canonical(&worktree),
                    base,
                })
            })();
            match made {
                Ok(isolated) => sandbox.repositories.push(isolated),
                Err(why) => {
                    sandbox.remove();
                    return Err(why);
                }
            }
        }
        Ok(sandbox)
    }

    /// The scope the agent is given: the worktrees, under the same ids.
    pub fn scope(&self) -> Vec<Repository> {
        self.repositories.iter().map(|r| Repository { id: r.id.clone(), path: r.worktree.clone() }).collect()
    }

    /// Stages everything the agent changed in each worktree and reads it.
    pub fn collect(&self) -> Result<Vec<Write>, String> {
        let mut writes = Vec::new();
        for isolated in &self.repositories {
            run_git(&isolated.worktree, &["add", "-A", "--", "."])?;
            let listed = run_git(&isolated.worktree, &["diff", "--cached", "--name-status", "-z", "--no-renames"])?;
            let mut fields = listed.split('\0').filter(|f| !f.is_empty());
            while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
                let change = match status.chars().next() {
                    Some('A') => "create",
                    Some('D') => "delete",
                    _ => "modify",
                };
                let diff =
                    run_git(&isolated.worktree, &["diff", "--cached", "--no-ext-diff", "--", path]).unwrap_or_default();
                writes.push(Write {
                    repository: isolated.id.clone(),
                    path: path.to_owned(),
                    change,
                    diff: bounded(&crate::guardrails::redact_secrets(&diff).0, MAX_DIFF_CHARS),
                });
            }
        }
        Ok(writes)
    }

    /// Commits the staged changes to `brok/exec/<task id>` in each repository
    /// that has any. The user's checkout is not touched.
    fn commit(&self, summary: &str) -> Result<Vec<Value>, String> {
        let branch = branch_name(&self.task_id);
        let message =
            format!("brok agent edit: {}\n\n{}", self.task_id, summary.chars().take(2000).collect::<String>());
        let mut made = Vec::new();
        for isolated in &self.repositories {
            run_git(&isolated.worktree, &["add", "-A", "--", "."])?;
            if run_git(&isolated.worktree, &["diff", "--cached", "--quiet"]).is_ok() {
                continue;
            }
            let output = git(&isolated.worktree)
                .args(["-c", "user.name=brok-agent", "-c", "user.email=brok-agent@localhost"])
                .args(["commit", "--no-verify", "--quiet", "-m", &message])
                .output()
                .map_err(|e| format!("cannot run git: {e}"))?;
            if !output.status.success() {
                return Err(format!("git commit failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
            }
            let commit = run_git(&isolated.worktree, &["rev-parse", "HEAD"])?.trim().to_owned();
            // `branch` without `-f`: never moves an existing branch.
            run_git(&isolated.repository, &["branch", &branch, &commit])?;
            made.push(json!({ "repository": isolated.id, "branch": branch, "commit": commit, "base": isolated.base }));
        }
        Ok(made)
    }

    /// Removes the worktrees and their folder. The repositories keep no trace
    /// but an approved branch.
    pub fn remove(&self) {
        for isolated in &self.repositories {
            let target = isolated.worktree.to_string_lossy().into_owned();
            let _ = run_git(&isolated.repository, &["worktree", "remove", "--force", &target]);
        }
        let _ = std::fs::remove_dir_all(&self.folder);
        for isolated in &self.repositories {
            let _ = run_git(&isolated.repository, &["worktree", "prune"]);
        }
    }
}

fn bounded(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max).collect();
    cut.push('…');
    cut
}

/// One file the agent changed, relative to its repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Write {
    pub repository: String,
    pub path: String,
    pub change: &'static str,
    /// The diff, masked and bounded: a preview, not what is committed.
    pub diff: String,
}

/// Changes waiting for the user's decision.
#[derive(Debug)]
pub struct Proposal {
    pub id: String,
    pub sandbox: Sandbox,
    pub writes: Vec<Write>,
    pub summary: String,
    created: Instant,
}

impl Proposal {
    pub fn new(sandbox: Sandbox, writes: Vec<Write>, summary: String) -> Proposal {
        Proposal { id: format!("edit-{}", uuid::Uuid::new_v4()), sandbox, writes, summary, created: Instant::now() }
    }

    fn input_summary(&self) -> String {
        let repositories: std::collections::BTreeSet<_> = self.writes.iter().map(|w| w.repository.as_str()).collect();
        format!(
            "{} file(s) in {}; approving commits them to branch {} (your working tree is not touched)",
            self.writes.len(),
            repositories.into_iter().collect::<Vec<_>>().join(", "),
            branch_name(&self.sandbox.task_id)
        )
    }

    /// The `tool` event of brok's approval protocol, with `task_id`.
    pub fn tool_event(&self) -> Value {
        let writes: Vec<Value> = self
            .writes
            .iter()
            .map(|w| json!({ "repository": w.repository, "path": w.path, "change": w.change, "diff": w.diff }))
            .collect();
        json!({
            "type": "tool", "task_id": self.sandbox.task_id, "id": self.id, "name": "apply_changes",
            "input_summary": self.input_summary(), "writes": writes,
        })
    }

    pub fn approval_required(&self) -> Value {
        json!({ "type": "approval_required", "task_id": self.sandbox.task_id, "id": self.id })
    }
}

/// Proposals waiting for a decision, by id.
#[derive(Debug, Default)]
pub struct Pending {
    proposals: BTreeMap<String, Proposal>,
}

impl Pending {
    /// Drops proposals older than [`PROPOSAL_TTL`], removing their worktrees.
    pub fn expire(&mut self) {
        let old: Vec<String> = self
            .proposals
            .iter()
            .filter(|(_, p)| p.created.elapsed() > PROPOSAL_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in old {
            if let Some(proposal) = self.proposals.remove(&id) {
                proposal.sandbox.remove();
            }
        }
    }

    pub fn is_full(&self) -> bool {
        self.proposals.len() >= MAX_PENDING
    }

    pub fn insert(&mut self, proposal: Proposal) {
        self.proposals.insert(proposal.id.clone(), proposal);
    }

    /// Applies or drops a proposal. A decision is final: the id is gone after
    /// it, so a second decision is `unknown`.
    pub fn decide(&mut self, id: &str, approve: bool) -> Value {
        self.expire();
        let Some(proposal) = self.proposals.remove(id) else {
            return json!({ "id": id, "decision": if approve { "approve" } else { "reject" }, "status": "unknown",
                           "reason": "no pending proposal with this id (decided, expired or never made)" });
        };
        let task_id = proposal.sandbox.task_id.clone();
        if !approve {
            proposal.sandbox.remove();
            return json!({ "id": id, "task_id": task_id, "decision": "reject", "status": "rejected" });
        }
        let reply = match proposal.sandbox.commit(&proposal.summary) {
            Ok(branches) => {
                json!({ "id": id, "task_id": task_id, "decision": "approve", "status": "applied", "branches": branches })
            }
            Err(why) => json!({ "id": id, "task_id": task_id, "decision": "approve", "status": "failed",
                                "reason": crate::guardrails::redact_secrets(&why).0 }),
        };
        proposal.sandbox.remove();
        reply
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        for proposal in self.proposals.values() {
            proposal.sandbox.remove();
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;

    pub fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        run_git(path, &["init", "--quiet", "-b", "main"]).unwrap();
        std::fs::write(path.join("a.txt"), "one\n").unwrap();
        std::fs::write(path.join("gone.txt"), "bye\n").unwrap();
        run_git(path, &["add", "."]).unwrap();
        git(path)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "init"])
            .status()
            .unwrap();
        dir
    }

    fn repository(dir: &Path) -> Repository {
        Repository { id: "api".into(), path: crate::cli::canonical(dir) }
    }

    #[test]
    fn changes_happen_in_a_worktree_and_only_an_approval_makes_a_branch() {
        let (repo, cache) = (repo(), tempfile::tempdir().unwrap());
        // An uncommitted change of the user's stays theirs, untouched.
        std::fs::write(repo.path().join("a.txt"), "user's own edit\n").unwrap();
        let sandbox = Sandbox::create("t-1", &[repository(repo.path())], cache.path()).unwrap();
        let worktree = sandbox.repositories[0].worktree.clone();
        assert!(worktree.starts_with(crate::cli::canonical(cache.path())));
        assert_eq!(std::fs::read_to_string(worktree.join("a.txt")).unwrap(), "one\n", "committed state only");
        std::fs::write(worktree.join("a.txt"), "two\n").unwrap();
        std::fs::write(worktree.join("new.txt"), "token sk-abcdefghijklmnopqrstuvwxyz123456\n").unwrap();
        std::fs::remove_file(worktree.join("gone.txt")).unwrap();
        let writes = sandbox.collect().unwrap();
        let changes: Vec<_> = writes.iter().map(|w| (w.path.as_str(), w.change)).collect();
        assert_eq!(changes, [("a.txt", "modify"), ("gone.txt", "delete"), ("new.txt", "create")]);
        assert!(!writes[2].diff.contains("sk-abcdefghijklmnopqrstuvwxyz123456"), "the preview is masked");
        assert_eq!(std::fs::read_to_string(repo.path().join("a.txt")).unwrap(), "user's own edit\n");

        let mut pending = Pending::default();
        let proposal = Proposal::new(sandbox, writes, "Did it.".into());
        let id = proposal.id.clone();
        assert_eq!(proposal.tool_event()["writes"].as_array().unwrap().len(), 3);
        pending.insert(proposal);
        let reply = pending.decide(&id, true);
        assert_eq!(reply["status"], "applied", "{reply}");
        assert_eq!(reply["branches"][0]["branch"], "brok/exec/t-1");
        let show = run_git(repo.path(), &["show", "brok/exec/t-1:a.txt"]).unwrap();
        assert_eq!(show, "two\n");
        // The user's checkout is as it was: same branch, same files.
        assert_eq!(run_git(repo.path(), &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap().trim(), "main");
        assert_eq!(std::fs::read_to_string(repo.path().join("a.txt")).unwrap(), "user's own edit\n");
        assert!(repo.path().join("gone.txt").exists() && !repo.path().join("new.txt").exists());
        assert!(!worktree.exists(), "the worktree is removed");
        assert_eq!(pending.decide(&id, true)["status"], "unknown", "a decision is final");
        // The branch now exists: the same task id cannot run again.
        assert!(Sandbox::create("t-1", &[repository(repo.path())], cache.path()).unwrap_err().contains("already"));
    }

    #[test]
    fn a_rejection_leaves_nothing_behind() {
        let (repo, cache) = (repo(), tempfile::tempdir().unwrap());
        let sandbox = Sandbox::create("t-2", &[repository(repo.path())], cache.path()).unwrap();
        std::fs::write(sandbox.repositories[0].worktree.join("a.txt"), "two\n").unwrap();
        let writes = sandbox.collect().unwrap();
        let mut pending = Pending::default();
        let proposal = Proposal::new(sandbox, writes, String::new());
        let id = proposal.id.clone();
        pending.insert(proposal);
        assert_eq!(pending.decide(&id, false)["status"], "rejected");
        assert!(run_git(repo.path(), &["rev-parse", "--verify", "--quiet", "refs/heads/brok/exec/t-2"]).is_err());
        assert_eq!(run_git(repo.path(), &["worktree", "list", "--porcelain"]).unwrap().matches("worktree ").count(), 1);
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_that_is_not_a_repository_is_refused() {
        let (plain, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let err = Sandbox::create("t-3", &[repository(plain.path())], cache.path()).unwrap_err();
        assert!(err.contains("not a git repository"), "{err}");
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
    }
}
