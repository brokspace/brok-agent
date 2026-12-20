//! Adapter tests: command lines and parsers against recorded-shape fixtures,
//! and whole runs against fake programs. No real agent is started and nothing
//! touches the network.

use std::time::Duration;

use super::*;
use crate::agent_exec::connector::ConnectorRegistry;
use crate::agent_exec::event::{Confirmation, Status};
use crate::agent_exec::policy::tests::{scope, task};
use crate::agent_exec::policy::{Level, Policy, Refusal, authorize};
use crate::agent_exec::runner::tests::script;
use crate::agent_exec::{Repository, Scope};

fn read_only(dir: &Path) -> Policy {
    let mut policy = Policy::read_only(Level::Guided, scope(dir));
    policy.accept_advisory_scope = true;
    policy
}

fn authorized_for(provider: &CliProvider, policy: &Policy, task: &crate::agent_exec::Task) -> Authorized {
    authorize(provider.id(), &provider.capabilities, policy, task, &ConnectorRegistry::empty()).unwrap()
}

fn args(dialect: &dyn Dialect, authorized: &Authorized) -> Vec<String> {
    dialect.args(authorized).iter().map(|a| a.to_string_lossy().into_owned()).collect()
}

fn lines(parser: &mut dyn LineParser, fixture: &[&str]) -> Vec<Event> {
    fixture.iter().flat_map(|line| parser.line(line)).collect()
}

#[test]
fn versions_are_read_from_what_agents_print() {
    assert_eq!(parse_version("2.1.337 (Claude Code)"), Some((2, 1, 337)));
    assert_eq!(parse_version("codex-cli 0.169.0\n"), Some((0, 169, 0)));
    assert_eq!(parse_version("v1.2.3-beta.1"), Some((1, 2, 3)));
    assert_eq!(parse_version("no numbers"), None);
    assert_eq!(parse_version("1.2"), None);
    assert!(parse_version("2.1.10").unwrap() > parse_version("2.1.9").unwrap());
}

#[test]
fn claude_runs_read_only_in_an_empty_folder_with_no_project_settings_and_no_secrets_on_the_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let provider = claude("/bin/claude".into(), Vec::new(), false);
    let mut asked = task();
    asked.prompt = "SECRET-PROMPT-TEXT".into();
    asked.model = Some("opus".into());
    let authorized = authorized_for(&provider, &read_only(dir.path()), &asked);
    let args = args(&Claude, &authorized);
    let line = args.join(" ");
    let repository = std::fs::canonicalize(dir.path()).unwrap();
    assert_eq!(
        line,
        format!(
            "-p --output-format stream-json --verbose --setting-sources user --strict-mcp-config --disable-slash-commands \
             --permission-prompts none --permission-mode dontAsk --no-session-persistence --add-dir {} --tools Read,Grep,Glob --model=opus",
            repository.display()
        )
    );
    assert!(!line.contains("SECRET-PROMPT-TEXT"), "the task goes to stdin, not the command line");
    for forbidden in WIDENING {
        assert!(!line.to_lowercase().contains(forbidden), "{forbidden} in {line}");
    }
    assert_eq!(Claude.env_set(), vec![("CLAUDE_CODE_DISABLE_ATTACHMENTS".to_owned(), "1".to_owned())]);
}

#[test]
fn claude_keeps_the_session_only_when_asked_and_adds_one_folder_per_repository() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let provider = claude("/bin/claude".into(), Vec::new(), false);
    let mut policy = read_only(a.path());
    policy.scope = Scope {
        workspace: "meta-1".into(),
        repositories: vec![
            Repository { id: "api".into(), path: a.path().to_path_buf() },
            Repository { id: "web".into(), path: b.path().to_path_buf() },
        ],
    };
    let mut kept = task();
    kept.keep_session = true;
    let line = args(&Claude, &authorized_for(&provider, &policy, &kept)).join(" ");
    assert!(!line.contains("--no-session-persistence") && line.matches("--add-dir").count() == 2, "{line}");
    let mut resumed = task();
    resumed.resume = Some("0199a213-81c0".into());
    let line = args(&Claude, &authorized_for(&provider, &policy, &resumed)).join(" ");
    assert!(line.contains("--resume 0199a213-81c0") && !line.contains("--no-session-persistence"), "{line}");
}

#[test]
fn claude_refuses_what_it_does_not_offer() {
    let dir = tempfile::tempdir().unwrap();
    let provider = claude("/bin/claude".into(), Vec::new(), false);
    let mut policy = read_only(dir.path());
    policy.mode = Mode::Edit;
    let result = authorize("claude", &provider.capabilities, &policy, &task(), &ConnectorRegistry::empty());
    assert!(matches!(result, Err(Refusal::Unsupported(_))));
    // Plan runs under the read-only limits and says so in the prompt.
    policy.mode = Mode::Plan;
    let planned = authorized_for(&provider, &policy, &task());
    assert!(
        plan_prompt(&planned).contains("numbered plan")
            && args(&Claude, &planned).join(" ").contains("--tools Read,Grep,Glob")
    );
    policy.mode = Mode::ReadOnly;
    policy.allowed_tools.insert(ToolClass::Web);
    policy.approved.insert(Gate::Network);
    assert!(matches!(
        authorize("claude", &provider.capabilities, &policy, &task(), &ConnectorRegistry::empty()),
        Err(Refusal::Unsupported(_))
    ));
}

#[test]
fn codex_uses_its_read_only_sandbox_ephemeral_sessions_and_no_user_config() {
    let dir = tempfile::tempdir().unwrap();
    let provider = codex("/bin/codex".into(), Vec::new(), false);
    let line = args(&Codex, &authorized_for(&provider, &read_only(dir.path()), &task())).join(" ");
    assert!(
        line.starts_with(
            "exec --json --skip-git-repo-check --sandbox read-only --ephemeral --ignore-user-config --ignore-rules"
        ),
        "{line}"
    );
    assert!(
        line.contains("-c approval_policy=never") && line.contains("-c web_search=disabled") && line.ends_with(" -"),
        "{line}"
    );
    for forbidden in WIDENING {
        assert!(!line.to_lowercase().contains(forbidden), "{forbidden} in {line}");
    }
    // Codex confines nothing to the folders: the policy must say it accepts that.
    let strict = Policy::read_only(Level::Guided, scope(dir.path()));
    let result = authorize("codex", &provider.capabilities, &strict, &task(), &ConnectorRegistry::empty());
    assert!(matches!(result, Err(Refusal::Unsupported(m)) if m.contains("accept_advisory_scope")));
    let mut resume = task();
    resume.resume = Some("abc".into());
    assert!(matches!(
        authorize("codex", &provider.capabilities, &read_only(dir.path()), &resume, &ConnectorRegistry::empty()),
        Err(Refusal::Unsupported(_))
    ));
}

#[test]
fn claude_stream_events_become_steps_tool_calls_usage_and_a_confirmed_completion() {
    let mut parser = ClaudeParser::default();
    let events = lines(
        &mut parser,
        &[
            r#"{"type":"system","subtype":"init","session_id":"s-1","tools":["Read"]}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Let me look."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"src/retry.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"..."}]}}"#,
            "not json at all",
            r#"{"type":"stream_event"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Retries use backoff.","session_id":"s-1","total_cost_usd":0.02,"usage":{"input_tokens":120,"output_tokens":30,"cache_read_input_tokens":50},"permission_denials":[]}"#,
        ],
    );
    assert_eq!(events[0], Event::Started { session: Some("s-1".into()) });
    assert_eq!(events[1], Event::Step { text: "Let me look.".into() });
    let read = |outcome| Event::ToolCall {
        class: ToolClass::Read,
        tool: "Read".into(),
        target: Some("src/retry.rs".into()),
        outcome,
    };
    assert_eq!((&events[2], &events[3]), (&read(Outcome::Started), &read(Outcome::Done)));
    assert_eq!(
        events[4],
        Event::Usage(Usage {
            input_tokens: Some(120),
            output_tokens: Some(30),
            cached_input_tokens: Some(50),
            cost_usd: Some(0.02)
        })
    );
    assert_eq!(events[5], Event::Completed { summary: "Retries use backoff.".into() });
    assert_eq!(events.len(), 6);
}

#[test]
fn claude_errors_and_denials_are_not_success() {
    let mut parser = ClaudeParser::default();
    let events = lines(
        &mut parser,
        &[
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Not logged in","permission_denials":[{"tool_name":"Bash","tool_input":{"command":"cargo test"}}]}"#,
        ],
    );
    assert!(events.contains(&Event::ApprovalNeeded { gate: Gate::Command, detail: "Bash cargo test".into() }));
    assert!(events.contains(&Event::Failed { reason: "error_during_execution: Not logged in".into() }));
    assert!(!events.iter().any(|e| matches!(e, Event::Completed { .. })));
    // A result that is not explicitly a success is not one.
    let mut parser = ClaudeParser::default();
    let events = lines(&mut parser, &[r#"{"type":"result","subtype":"success","result":"x"}"#]);
    assert!(matches!(events.last(), Some(Event::Failed { .. })), "{events:?}");
    assert_eq!(claude_class("mcp__github__create_issue"), ToolClass::Connector);
    assert_eq!(claude_class("SomethingNew"), ToolClass::Other);
}

#[test]
fn codex_events_become_steps_commands_usage_and_a_completion_after_the_turn() {
    let mut parser = CodexParser::default();
    let events = lines(
        &mut parser,
        &[
            r#"{"type":"thread.started","thread_id":"0199a213"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"reasoning","text":"thinking"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"Repo contains docs."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#,
        ],
    );
    assert_eq!(events[0], Event::Started { session: Some("0199a213".into()) });
    let ls = |outcome| Event::ToolCall {
        class: ToolClass::Read,
        tool: "command_execution".into(),
        target: Some("bash -lc ls".into()),
        outcome,
    };
    assert_eq!((&events[1], &events[2]), (&ls(Outcome::Started), &ls(Outcome::Done)));
    assert_eq!(events[3], Event::Step { text: "Repo contains docs.".into() });
    assert_eq!(
        events[4],
        Event::Usage(Usage {
            input_tokens: Some(24763),
            output_tokens: Some(122),
            cached_input_tokens: Some(24448),
            cost_usd: None
        })
    );
    assert_eq!(events[5], Event::Completed { summary: "Repo contains docs.".into() });
}

#[test]
fn codex_failures_and_unknown_items_are_never_success() {
    let mut parser = CodexParser::default();
    let failed = lines(&mut parser, &[r#"{"type":"turn.failed","error":{"message":"rate limited"}}"#]);
    assert_eq!(failed, vec![Event::Failed { reason: "rate limited".into() }]);
    // `error` is undocumented: it is noted, and the turn decides.
    let noted = lines(&mut CodexParser::default(), &[r#"{"type":"error","message":"reconnecting"}"#]);
    assert!(matches!(noted.as_slice(), [Event::Step { .. }]));
    let events = lines(
        &mut CodexParser::default(),
        &[
            r#"{"type":"item.completed","item":{"id":"i","type":"file_change","status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"j","type":"brand_new_thing"}}"#,
            r#"{"type":"item.completed","item":{"id":"k","type":"command_execution","command":"rm x","status":"declined"}}"#,
        ],
    );
    assert!(matches!(&events[0], Event::ToolCall { class: ToolClass::Write, .. }));
    assert!(matches!(&events[1], Event::ToolCall { class: ToolClass::Other, .. }));
    assert!(matches!(&events[2], Event::ToolCall { outcome: Outcome::Denied, .. }));
    assert_eq!(events[3], Event::ApprovalNeeded { gate: Gate::Command, detail: "rm x".into() });
}

fn template_with(args: &[&str]) -> Template {
    Template {
        version_args: vec!["--version".into()],
        args: BTreeMap::from([(Mode::ReadOnly, args.iter().map(|a| (*a).to_owned()).collect())]),
        model_args: vec!["--model={model}".into()],
        resume_args: Vec::new(),
        output: OutputFormat::Events,
        tools: BTreeSet::from([ToolClass::Read, ToolClass::Search]),
        scope: ScopeSupport::Enforced,
        reports_tokens: true,
    }
}

#[test]
fn a_declared_template_is_validated_strictly() {
    assert!(template_with(&["--root={scope}", "--json"]).validate().is_ok());
    assert!(template_with(&["{scope}"]).validate().is_ok());
    let bad = |args: &[&str]| template_with(args).validate().unwrap_err();
    assert!(bad(&["--root={scope}", "--dangerously-skip-permissions"]).contains("widens"));
    assert!(bad(&["--root={scope}", "--sandbox=workspace-write"]).contains("widens"));
    assert!(bad(&["--root={scope}", "--yolo"]).contains("widens"));
    assert!(bad(&["--root={scope}", "--note={prompt}"]).contains("unknown placeholder"));
    assert!(bad(&["--root={scope}", "{model}"]).contains("not allowed here"));
    assert!(bad(&["--root=a{scope}b"]).contains("must be exactly"));
    assert!(bad(&["--root={scope}{scope}"]).contains("must be exactly"));
    assert!(bad(&["--root={scope"]).contains("unclosed"));
    assert!(bad(&["--root={scope}", "bad\narg"]).contains("control"));
    assert!(bad(&["--json"]).contains("never passes"));
    assert!(bad(&[]).contains("never passes") || template_with(&[]).validate().is_err());
    let mut none = template_with(&["{scope}"]);
    none.args.clear();
    assert!(none.validate().unwrap_err().contains("at least one mode"));
    let mut model = template_with(&["{scope}"]);
    model.model_args = vec!["--model".into()];
    assert!(model.validate().unwrap_err().contains("{model}"));
    let mut version = template_with(&["{scope}"]);
    version.version_args = vec!["{scope}".into()];
    assert!(version.validate().is_err());
    let mut other = template_with(&["{scope}"]);
    other.tools.insert(ToolClass::Other);
    assert!(other.validate().is_err());
    // An edit template may name what a read-only one may not: it still needs the approvals.
    let mut edit = template_with(&["{scope}"]);
    edit.args.insert(Mode::Edit, vec!["--root={scope}".into(), "--mode=workspace-write".into()]);
    assert!(edit.validate().is_ok());
}

#[test]
fn a_template_expands_scope_per_repository_and_model_and_session_as_one_argument() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut template = template_with(&["--root={scope}", "--json"]);
    template.resume_args = vec!["--resume={session}".into()];
    let provider = command("reviewer", "/bin/reviewer".into(), template, Vec::new()).unwrap();
    let mut policy = read_only(a.path());
    policy.scope.repositories.push(Repository { id: "web".into(), path: b.path().to_path_buf() });
    let mut asked = task();
    asked.model = Some("fast one".into());
    asked.resume = Some("s-9".into());
    let authorized = authorized_for(&provider, &policy, &asked);
    let got = args(&Declared { template: template_with(&["--root={scope}", "--json"]) }, &authorized);
    let (a, b) = (std::fs::canonicalize(a.path()).unwrap(), std::fs::canonicalize(b.path()).unwrap());
    assert_eq!(got[..3], [format!("--root={}", a.display()), format!("--root={}", b.display()), "--json".to_owned()]);
    assert_eq!(got[3], "--model=fast one", "a value with a space stays one argument");
    assert!(provider.capabilities.session_resume && provider.capabilities.modes == BTreeSet::from([Mode::ReadOnly]));
    // A template that names a model needs `{model}` to be able to pass one: here it does not resume.
    assert!(command("x", "/bin/x".into(), template_with(&["--json"]), Vec::new()).is_err());
}

// ------------------------------------------------------------- whole runs

/// A fake `claude`: prints its version, or reads the task from stdin and
/// answers with the lines it is given.
fn fake_claude(dir: &Path, version: &str, body: &str) -> PathBuf {
    script(
        dir,
        "claude",
        &format!("if [ \"$1\" = \"--version\" ]; then echo '{version} (Claude Code)'; exit 0; fi\n{body}"),
    )
}

const SUCCESS: &str = r#"cat > "$0.stdin"
cat <<'EOF'
{"type":"system","subtype":"init","session_id":"s-1"}
{"type":"assistant","message":{"content":[{"type":"text","text":"Reading."},{"type":"tool_use","id":"t1","name":"Grep","input":{"pattern":"retry"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}
{"type":"result","subtype":"success","is_error":false,"result":"Done: retries use backoff.","usage":{"input_tokens":10,"output_tokens":4}}
EOF"#;

async fn run_claude(program: PathBuf, run_dir: &Path, policy: &Policy, cancel: Cancel) -> (TaskResult, Vec<Event>) {
    let provider = claude(program, Vec::new(), false).in_folder(run_dir.to_path_buf());
    let Availability::Available { .. } = provider.detect().await else { panic!("fake claude must be available") };
    let authorized = authorized_for(&provider, policy, &task());
    let mut events = Vec::new();
    let result = provider.run(&authorized, &mut |event| events.push(event), cancel).await;
    (result, events)
}

#[tokio::test]
async fn a_whole_run_streams_events_and_confirms_the_completion() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let program = fake_claude(tools.path(), "2.1.400", SUCCESS);
    let mut policy = read_only(repo.path());
    policy.budget.max_tokens = Some(100);
    let (result, events) = run_claude(program.clone(), cwd.path(), &policy, Cancel::never()).await;
    assert_eq!(result.status, Status::Completed, "{result:?}");
    assert_eq!(result.confirmation, Some(Confirmation::ProviderReported));
    assert_eq!(result.summary.as_deref(), Some("Done: retries use backoff."));
    assert_eq!((result.steps, result.tool_calls.len(), result.workspace.as_str()), (1, 1, "meta-1"));
    assert_eq!(result.tool_calls[0].outcome, Outcome::Done);
    assert_eq!(result.usage.and_then(|u| u.total_tokens()), Some(14));
    assert!(!result.over_token_budget && result.session.is_none());
    assert!(events.len() >= 5 && matches!(events[0], Event::Started { .. }), "{events:?}");
    // The envelope reached the agent in words, on stdin.
    let stdin = std::fs::read_to_string(format!("{}.stdin", program.display())).unwrap();
    assert!(
        stdin.contains("Mode: read-only")
            && stdin.contains("Meta Workspace: meta-1")
            && stdin.contains("Explain the retry policy."),
        "{stdin}"
    );
    assert!(stdin.contains(&std::fs::canonicalize(repo.path()).unwrap().display().to_string()));
}

#[tokio::test]
async fn a_version_older_than_checked_is_unsupported_unless_allowed() {
    let (tools, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let program = fake_claude(tools.path(), "2.0.1", "exit 0");
    let provider = claude(program.clone(), Vec::new(), false).in_folder(cwd.path().to_path_buf());
    match provider.detect().await {
        Availability::Unsupported { version, reason } => {
            assert_eq!(version, "2.0.1");
            assert!(reason.contains("allow_untested_version"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    let allowed = claude(program, Vec::new(), true).in_folder(cwd.path().to_path_buf());
    assert!(matches!(allowed.detect().await, Availability::Available { version, .. } if version == "2.0.1"));
    let nothing = claude(tools.path().join("absent"), Vec::new(), false).in_folder(cwd.path().to_path_buf());
    assert!(matches!(nothing.detect().await, Availability::Unavailable(m) if m.contains("not an installed program")));
    let mute = script(tools.path(), "mute", "echo hello");
    let mute = claude(mute, Vec::new(), false).in_folder(cwd.path().to_path_buf());
    assert!(matches!(mute.detect().await, Availability::Unsupported { .. }));
}

#[tokio::test]
async fn failed_unconfirmed_and_unavailable_runs_never_report_success() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let policy = read_only(repo.path());

    let login = fake_claude(tools.path(), "2.1.400", "cat >/dev/null; echo 'Please run /login' >&2; exit 1");
    let (result, _) = run_claude(login, cwd.path(), &policy, Cancel::never()).await;
    assert_eq!(result.status, Status::Failed);
    assert!(result.reason.as_deref().is_some_and(|r| r.contains("code 1") && r.contains("/login")), "{result:?}");

    let silent = fake_claude(
        tools.path(),
        "2.1.400",
        "cat >/dev/null; echo '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"almost\"}]}}'",
    );
    let (result, _) = run_claude(silent, cwd.path(), &policy, Cancel::never()).await;
    assert_eq!((result.status, result.confirmation), (Status::Unconfirmed, None), "{result:?}");

    let denied = fake_claude(
        tools.path(),
        "2.1.400",
        "cat >/dev/null; echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"could not run tests\",\"permission_denials\":[{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"cargo test\"}}]}'",
    );
    let (result, _) = run_claude(denied, cwd.path(), &policy, Cancel::never()).await;
    assert_eq!(result.status, Status::NeedsApproval, "{result:?}");
    assert_eq!(result.approvals_needed, vec![(Gate::Command, "Bash cargo test".to_owned())]);

    let wrote = fake_claude(
        tools.path(),
        "2.1.400",
        "cat >/dev/null; echo '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"w\",\"name\":\"Write\",\"input\":{\"file_path\":\"a.rs\"}}]}}'; echo '{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"w\"}]}}'; echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"wrote it\"}'",
    );
    let (result, _) = run_claude(wrote, cwd.path(), &policy, Cancel::never()).await;
    assert_eq!(result.status, Status::Failed, "a write outside the policy is a failure: {result:?}");
    assert!(result.violations[0].contains("`write`"));

    // The program is gone between detect and run.
    let provider = claude(tools.path().join("claude"), Vec::new(), false).in_folder(cwd.path().to_path_buf());
    let authorized = authorized_for(&provider, &policy, &task());
    std::fs::remove_file(tools.path().join("claude")).unwrap();
    let result = provider.run(&authorized, &mut |_| {}, Cancel::never()).await;
    assert_eq!(result.status, Status::Unavailable);
}

#[tokio::test]
async fn the_time_budget_and_cancellation_stop_a_run() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let slow = fake_claude(
        tools.path(),
        "2.1.400",
        "cat >/dev/null; echo '{\"type\":\"system\",\"subtype\":\"init\"}'; sleep 30",
    );
    let mut policy = read_only(repo.path());
    policy.budget.wall = Duration::from_millis(400);
    let (result, events) = run_claude(slow.clone(), cwd.path(), &policy, Cancel::never()).await;
    assert_eq!(result.status, Status::TimedOut, "{result:?}");
    assert!(matches!(events.first(), Some(Event::Started { .. })));

    policy.budget.wall = Duration::from_secs(30);
    let (handle, cancel) = Cancel::new();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.cancel();
    });
    let started = std::time::Instant::now();
    let (result, _) = run_claude(slow, cwd.path(), &policy, cancel).await;
    assert_eq!(result.status, Status::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn an_agent_installed_inside_a_repository_is_not_run_and_a_foreign_authorization_is_refused() {
    let (repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let inside = fake_claude(repo.path(), "2.1.400", "echo ran > \"$0.ran\"");
    let policy = read_only(repo.path());
    let provider = claude(inside.clone(), Vec::new(), false).in_folder(cwd.path().to_path_buf());
    let authorized = authorized_for(&provider, &policy, &task());
    let result = provider.run(&authorized, &mut |_| {}, Cancel::never()).await;
    assert_eq!(result.status, Status::Unavailable);
    assert!(result.reason.unwrap().contains("inside a repository"));
    assert!(
        !inside.with_extension("ran").exists() && !std::path::Path::new(&format!("{}.ran", inside.display())).exists()
    );

    let tools = tempfile::tempdir().unwrap();
    let other =
        codex(fake_claude(tools.path(), "2.1.400", "exit 0"), Vec::new(), false).in_folder(cwd.path().to_path_buf());
    let for_codex = authorized_for(&other, &policy, &task());
    let result = claude(tools.path().join("claude"), Vec::new(), false)
        .in_folder(cwd.path().to_path_buf())
        .run(&for_codex, &mut |_| {}, Cancel::never())
        .await;
    assert_eq!(result.status, Status::Unavailable);
    assert!(result.reason.unwrap().contains("authorization is for `codex`"));
}

#[tokio::test]
async fn the_agent_gets_a_clean_environment_and_the_run_folder_not_the_repository() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let body = r#"cat >/dev/null
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"cwd=%s manifest=%s brok=%s"}]}}\n' "$PWD" "${CARGO_MANIFEST_DIR:-unset}" "${BROK_TOKEN:-unset}"
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'"#;
    let program = fake_claude(tools.path(), "2.1.400", body);
    let (result, events) = run_claude(program, cwd.path(), &read_only(repo.path()), Cancel::never()).await;
    assert_eq!(result.status, Status::Completed, "{result:?}");
    let Some(Event::Step { text }) = events.iter().find(|e| matches!(e, Event::Step { .. })) else {
        panic!("{events:?}")
    };
    assert!(text.contains("manifest=unset") && text.contains("brok=unset"), "{text}");
    assert!(
        text.contains(cwd.path().file_name().unwrap().to_str().unwrap())
            && !text.contains(repo.path().file_name().unwrap().to_str().unwrap()),
        "{text}"
    );
}

#[tokio::test]
async fn a_declared_events_program_runs_and_is_confirmed_by_what_it_prints() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let body = r#"if [ "$1" = "--version" ]; then echo "reviewer 3.0.0"; exit 0; fi
cat >/dev/null
cat <<'EOF'
{"type":"started","session":"x"}
{"type":"tool_call","class":"read","tool":"grep","target":"retry","outcome":"done"}
{"type":"usage","input_tokens":3,"output_tokens":2}
{"type":"completed","summary":"Found 2 places."}
EOF"#;
    let program = script(tools.path(), "reviewer", body);
    let provider = command("reviewer", program, template_with(&["--root={scope}"]), Vec::new())
        .unwrap()
        .in_folder(cwd.path().to_path_buf());
    assert!(matches!(provider.detect().await, Availability::Available { version, .. } if version == "3.0.0"));
    let authorized = authorized_for(&provider, &read_only(repo.path()), &task());
    let result = provider.run(&authorized, &mut |_| {}, Cancel::never()).await;
    assert_eq!((result.status, result.summary.as_deref()), (Status::Completed, Some("Found 2 places.")), "{result:?}");
    assert_eq!(result.confirmation, Some(Confirmation::ProviderReported));
}

#[tokio::test]
async fn a_declared_text_program_is_confirmed_by_its_exit_code_only_and_says_so() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut template = template_with(&["--root={scope}"]);
    template.output = OutputFormat::Text;
    template.version_args.clear();
    let ok = script(tools.path(), "plain", "cat >/dev/null; echo 'The answer.'");
    let provider = command("plain", ok, template.clone(), Vec::new()).unwrap().in_folder(cwd.path().to_path_buf());
    assert!(matches!(provider.detect().await, Availability::Available { version, .. } if version == "unknown"));
    let authorized = authorized_for(&provider, &read_only(repo.path()), &task());
    let result = provider.run(&authorized, &mut |_| {}, Cancel::never()).await;
    assert_eq!((result.status, result.confirmation), (Status::Completed, Some(Confirmation::ExitCodeOnly)));
    assert_eq!(result.summary.as_deref(), Some("The answer."));
    let broken = script(tools.path(), "broken", "cat >/dev/null; echo 'partial'; exit 4");
    let provider = command("broken", broken, template, Vec::new()).unwrap().in_folder(cwd.path().to_path_buf());
    let authorized = authorized_for(&provider, &read_only(repo.path()), &task());
    assert_eq!(provider.run(&authorized, &mut |_| {}, Cancel::never()).await.status, Status::Failed);
}

#[test]
fn gemini_and_qwen_run_in_their_plan_approval_mode_with_nothing_widening() {
    let dir = tempfile::tempdir().unwrap();
    let policy = read_only(dir.path());
    let provider = gemini("/bin/gemini".into(), Vec::new(), false);
    let line = args(&Gemini, &authorized_for(&provider, &policy, &task())).join(" ");
    assert!(line.starts_with("--output-format stream-json --approval-mode plan --extensions none"), "{line}");
    assert!(line.contains("--include-directories"), "{line}");
    let provider = qwen("/bin/qwen".into(), Vec::new(), false);
    let line = args(&Qwen, &authorized_for(&provider, &policy, &task())).join(" ");
    assert!(line.starts_with("--output-format stream-json --approval-mode plan --safe-mode"), "{line}");
    assert!(line.contains("--core-tools=read_file") && line.contains("--add-dir"), "{line}");
    for line in
        [line, args(&Gemini, &authorized_for(&gemini("/bin/g".into(), Vec::new(), false), &policy, &task())).join(" ")]
    {
        for forbidden in WIDENING {
            assert!(!line.to_lowercase().contains(forbidden), "{forbidden} in {line}");
        }
    }
    // Both confine nothing outside the program: the policy must accept that.
    let strict = Policy::read_only(Level::Guided, scope(dir.path()));
    for provider in [gemini("/bin/g".into(), Vec::new(), false), qwen("/bin/q".into(), Vec::new(), false)] {
        assert!(
            authorize(provider.id(), &provider.capabilities, &strict, &task(), &ConnectorRegistry::empty()).is_err()
        );
    }
}

#[test]
fn gemini_stream_events_become_steps_tools_usage_and_a_completion() {
    let events = lines(
        &mut GeminiParser::default(),
        &[
            r#"{"type":"init","session_id":"s1","model":"m"}"#,
            r#"{"type":"message","role":"user","content":"secret prompt"}"#,
            r#"{"type":"message","role":"assistant","content":"Looking","delta":true}"#,
            r#"{"type":"tool_use","tool_name":"read_file","tool_id":"t1","parameters":{"absolute_path":"/r/a.rs"}}"#,
            r#"{"type":"tool_result","tool_id":"t1","status":"success","output":"..."}"#,
            r#"{"type":"message","role":"assistant","content":"Done.","delta":true}"#,
            r#"{"type":"result","status":"success","stats":{"input_tokens":10,"output_tokens":3,"cached":2}}"#,
        ],
    );
    assert!(matches!(&events[0], Event::Started { session: Some(s) } if s == "s1"));
    assert!(events.iter().any(|e| matches!(e, Event::ToolCall { class: ToolClass::Read, outcome: Outcome::Done, target: Some(t), .. } if t == "/r/a.rs")));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.input_tokens == Some(10) && u.cached_input_tokens == Some(2)))
    );
    assert!(matches!(events.last(), Some(Event::Completed { summary }) if summary == "Done."));
    assert!(!format!("{events:?}").contains("secret prompt"));

    let failed = lines(
        &mut GeminiParser::default(),
        &[
            r#"{"type":"error","severity":"warning","message":"slow"}"#,
            r#"{"type":"result","status":"error","error":{"message":"quota"}}"#,
        ],
    );
    assert!(matches!(failed.last(), Some(Event::Failed { reason }) if reason == "quota"));
}

#[test]
fn qwen_reads_claude_shaped_events_with_its_own_tool_names() {
    let mut parser = Qwen.parser();
    let events = lines(
        parser.as_mut(),
        &[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"u1","name":"write_file","input":{"file_path":"/r/x"}}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{}}"#,
        ],
    );
    assert!(events.iter().any(|e| matches!(e, Event::ToolCall { class: ToolClass::Write, .. })));
    assert!(matches!(events.last(), Some(Event::Completed { .. })));
}

#[test]
fn claude_gets_only_the_handed_connectors_and_their_read_only_tools() {
    use crate::agent_exec::connector::{FakeConnector, ToolSpec};
    let dir = tempfile::tempdir().unwrap();
    let tool =
        |name: &str, read_only| ToolSpec { name: name.into(), description: String::new(), read_only, network: true };
    let mut registry = ConnectorRegistry::empty();
    registry
        .register(std::sync::Arc::new(FakeConnector {
            id: "github".into(),
            tools: vec![tool("search_issues", true), tool("create_issue", false)],
            ready: true,
        }))
        .unwrap();
    let provider = claude("/bin/claude".into(), Vec::new(), false);
    let mut policy = read_only(dir.path());
    policy.allowed_tools.insert(ToolClass::Connector);
    policy.connectors = vec!["github".into()];
    policy.approved.insert(Gate::Connector);
    let authorized = authorize("claude", &provider.capabilities, &policy, &task(), &registry).unwrap();
    let line = args(&Claude, &authorized);
    assert!(line.contains(&"--allowedTools=mcp__github__search_issues".to_owned()), "{line:?}");
    assert!(line.iter().any(|a| a.starts_with("--mcp-config=") && a.contains("\"github\"")), "{line:?}");
    assert!(!line.join(" ").contains("create_issue"));
    // Without connectors nothing MCP is passed.
    let plain = args(&Claude, &authorized_for(&provider, &read_only(dir.path()), &task())).join(" ");
    assert!(!plain.contains("--mcp-config=") && !plain.contains("allowedTools"));
}

#[test]
fn edit_mode_is_off_unless_turned_on_and_then_writes_only_inside_the_repositories() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = read_only(dir.path());
    policy.mode = Mode::Edit;
    policy.allowed_tools.insert(ToolClass::Write);
    policy.approved.insert(crate::agent_exec::policy::Gate::Write);
    for off in [claude(PathBuf::from("/x"), Vec::new(), false), codex(PathBuf::from("/x"), Vec::new(), false)] {
        let refused = authorize(off.id(), &off.capabilities, &policy, &task(), &ConnectorRegistry::empty());
        assert!(matches!(refused, Err(Refusal::Unsupported(m)) if m.contains("edit")), "{}", off.id());
    }
    let folder = std::fs::canonicalize(dir.path()).unwrap().display().to_string();
    let provider = claude_with(PathBuf::from("/x"), Vec::new(), false, true);
    let claude_args = args(&Claude, &authorized_for(&provider, &policy, &task()));
    assert!(claude_args.contains(&"Read,Grep,Glob,Edit,Write".to_owned()), "{claude_args:?}");
    assert!(claude_args.contains(&format!("--allowedTools=Edit(/{folder}/**)")), "{claude_args:?}");
    assert!(claude_args.windows(2).any(|w| w == ["--permission-mode", "dontAsk"]), "never acceptEdits");
    let provider = codex_with(PathBuf::from("/x"), Vec::new(), false, true);
    let codex_args = args(&Codex, &authorized_for(&provider, &policy, &task()));
    assert!(codex_args.windows(2).any(|w| w == ["--sandbox", "workspace-write"]), "{codex_args:?}");
    assert!(codex_args.windows(2).any(|w| w == ["--add-dir", folder.as_str()]), "{codex_args:?}");
    assert!(codex_args.contains(&"sandbox_workspace_write.network_access=false".to_owned()));
    assert_eq!(codex_args.last().unwrap(), "-");
    // A read-only run of the same provider stays read-only.
    let read = args(&Codex, &authorized_for(&provider, &read_only(dir.path()), &task()));
    assert!(read.windows(2).any(|w| w == ["--sandbox", "read-only"]), "{read:?}");
    // Regression (#194): read-only and plan runs name the repositories too, or
    // Codex may call them outside its workspace and not read them.
    assert!(read.windows(2).any(|w| w == ["--add-dir", folder.as_str()]), "{read:?}");
    let mut plan = read_only(dir.path());
    plan.mode = Mode::Plan;
    let plan = args(&Codex, &authorized_for(&provider, &plan, &task()));
    assert!(plan.windows(2).any(|w| w == ["--sandbox", "read-only"]), "{plan:?}");
    assert!(plan.windows(2).any(|w| w == ["--add-dir", folder.as_str()]), "{plan:?}");
    assert!(!plan.iter().any(|a| a.contains("workspace-write")), "{plan:?}");
}

/// A connector registry with `github` (one read-only tool, one write tool)
/// served as `server`, and an authorization for `provider` that hands it.
fn with_connector(provider: &CliProvider, dir: &Path, server: Value) -> Result<Authorized, Refusal> {
    use crate::agent_exec::connector::{ConnectorAvailability, ToolConnector, ToolInvocation, ToolOutput, ToolSpec};
    struct Served(Value);
    impl ToolConnector for Served {
        fn id(&self) -> &str {
            "github"
        }
        fn kind(&self) -> crate::agent_exec::connector::ConnectorKind {
            crate::agent_exec::connector::ConnectorKind::Mcp
        }
        fn tools(&self) -> Vec<ToolSpec> {
            let tool = |name: &str, read_only| ToolSpec {
                name: name.into(),
                description: String::new(),
                read_only,
                network: true,
            };
            vec![tool("search_issues", true), tool("create_issue", false)]
        }
        fn required_secrets(&self) -> Vec<String> {
            Vec::new()
        }
        fn availability(&self) -> BoxFuture<'_, ConnectorAvailability> {
            Box::pin(async { ConnectorAvailability::Ready })
        }
        fn mcp_server(&self) -> Option<Value> {
            Some(self.0.clone())
        }
        fn invoke<'a>(
            &'a self,
            _call: &'a ToolInvocation,
        ) -> BoxFuture<'a, Result<ToolOutput, crate::agent_exec::connector::ConnectorError>> {
            unreachable!()
        }
    }
    let mut registry = ConnectorRegistry::empty();
    registry.register(std::sync::Arc::new(Served(server))).unwrap();
    let mut policy = read_only(dir);
    policy.allowed_tools.insert(ToolClass::Connector);
    policy.connectors = vec!["github".into()];
    policy.approved.insert(Gate::Connector);
    authorize(provider.id(), &provider.capabilities, &policy, &task(), &registry)
}

fn stdio() -> Value {
    serde_json::json!({ "type": "stdio", "command": "/usr/bin/brok", "args": ["-C", "/w", "integration", "exec", "github"] })
}

fn remote(kind: &str, token: bool) -> Value {
    let mut server = serde_json::json!({ "type": kind, "url": "https://mcp.example.com/mcp" });
    if token {
        server["headers"] = serde_json::json!({ "Authorization": "Bearer ${GH_TOKEN}" });
    }
    server
}

#[test]
fn codex_gets_the_handed_servers_with_only_their_read_only_tools_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let provider = codex("/bin/codex".into(), Vec::new(), false);
    assert!(provider.capabilities.connectors);
    let authorized = with_connector(&provider, dir.path(), stdio()).unwrap();
    let line = args(&Codex, &authorized);
    for setting in [
        r#"mcp_servers.github.command="/usr/bin/brok""#,
        r#"mcp_servers.github.args=["-C","/w","integration","exec","github"]"#,
        r#"mcp_servers.github.enabled_tools=["search_issues"]"#,
        r#"mcp_servers.github.default_tools_approval_mode="approve""#,
    ] {
        let at = line.iter().position(|a| a == setting).unwrap_or_else(|| panic!("{setting} in {line:?}"));
        assert_eq!(line[at - 1], "-c");
    }
    assert!(line.contains(&"--ignore-user-config".to_owned()), "the user's own servers stay out");
    assert!(!line.join(" ").contains("create_issue"));
    assert_eq!(line.last().unwrap(), "-", "the prompt still comes from stdin");
    assert!(Codex.check_connectors(&authorized).is_ok());

    let http = with_connector(&provider, dir.path(), remote("http", true)).unwrap();
    let line = args(&Codex, &http);
    assert!(line.contains(&r#"mcp_servers.github.url="https://mcp.example.com/mcp""#.to_owned()), "{line:?}");
    assert!(line.contains(&r#"mcp_servers.github.bearer_token_env_var="GH_TOKEN""#.to_owned()), "{line:?}");
    let sse = with_connector(&provider, dir.path(), remote("sse", false)).unwrap();
    assert!(Codex.check_connectors(&sse).unwrap_err().contains("SSE"));
    // Without connectors nothing MCP is passed.
    let plain = args(&Codex, &authorized_for(&provider, &read_only(dir.path()), &task())).join(" ");
    assert!(!plain.contains("mcp_servers"));
}

#[test]
fn gemini_reads_the_handed_servers_from_a_run_settings_file_and_allows_only_their_read_only_tools() {
    let dir = tempfile::tempdir().unwrap();
    let provider = gemini("/bin/gemini".into(), Vec::new(), false);
    let authorized = with_connector(&provider, dir.path(), stdio()).unwrap();
    let line = args(&Gemini, &authorized);
    assert!(line.contains(&"--allowed-mcp-server-names=github".to_owned()), "{line:?}");
    assert!(line.contains(&"--allowed-tools=mcp_github_search_issues".to_owned()), "{line:?}");
    assert!(line.windows(2).any(|w| w == ["--approval-mode", "plan"]), "plan mode denies every other tool");
    let run = tempfile::tempdir().unwrap();
    let env = Gemini.prepare(&authorized, run.path()).unwrap();
    assert_eq!(env[0].0, "GEMINI_CLI_SYSTEM_DEFAULTS_PATH");
    let settings: Value = serde_json::from_str(&std::fs::read_to_string(&env[0].1).unwrap()).unwrap();
    assert_eq!(
        settings,
        serde_json::json!({ "mcpServers": { "github": {
            "command": "/usr/bin/brok", "args": ["-C", "/w", "integration", "exec", "github"],
            "trust": false, "includeTools": ["search_issues"] } } })
    );
    let http = with_connector(&provider, dir.path(), remote("http", false)).unwrap();
    assert!(Gemini.check_connectors(&http).is_ok());
    assert_eq!(json_servers(&http)["github"]["httpUrl"], "https://mcp.example.com/mcp");
    let token = with_connector(&provider, dir.path(), remote("http", true)).unwrap();
    assert!(Gemini.check_connectors(&token).unwrap_err().contains("token"));
    assert_eq!(gemini_class("mcp_github_search_issues"), ToolClass::Connector);
}

#[test]
fn qwen_takes_the_handed_servers_on_the_command_line_and_allows_only_their_read_only_tools() {
    let dir = tempfile::tempdir().unwrap();
    let provider = qwen("/bin/qwen".into(), Vec::new(), false);
    let authorized = with_connector(&provider, dir.path(), stdio()).unwrap();
    let line = args(&Qwen, &authorized);
    assert!(line.contains(&"--safe-mode".to_owned()), "settings servers stay out");
    let config = line.iter().find_map(|a| a.strip_prefix("--mcp-config=")).expect("an --mcp-config");
    let config: Value = serde_json::from_str(config).unwrap();
    assert_eq!(config["mcpServers"]["github"]["includeTools"], serde_json::json!(["search_issues"]));
    assert_eq!(config["mcpServers"]["github"]["trust"], false);
    assert!(line.contains(&"--allowed-mcp-server-names=github".to_owned()), "{line:?}");
    assert!(line.contains(&"--allowed-tools=mcp__github__search_issues".to_owned()), "{line:?}");
    assert!(
        line.contains(&"--core-tools=read_file,grep_search,glob,list_directory,mcp__github__search_issues".to_owned()),
        "{line:?}"
    );
    assert!(!line.join(" ").contains("create_issue"));
    let token = with_connector(&provider, dir.path(), remote("sse", true)).unwrap();
    assert!(Qwen.check_connectors(&token).is_err());
}

#[tokio::test]
async fn a_run_with_connectors_gets_its_own_folder_which_is_removed_after() {
    let tools = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // A fake Gemini CLI that prints the settings file it was pointed at.
    let program = script(
        tools.path(),
        "gemini",
        r#"case "$1" in --version) echo 0.74.1; exit 0;; esac
cat >/dev/null
printf '{"type":"init","session_id":"s"}\n'
printf '{"type":"message","role":"assistant","content":"%s"}\n' "$(test -f "$GEMINI_CLI_SYSTEM_DEFAULTS_PATH" && echo seen)"
printf '{"type":"result","status":"success","stats":{}}\n'"#,
    );
    let provider = gemini(program, Vec::new(), false).in_folder(cwd.path().to_path_buf());
    let authorized = with_connector(&provider, dir.path(), stdio()).unwrap();
    let result = provider.run(&authorized, &mut |_| {}, Cancel::never()).await;
    assert_eq!(result.status, Status::Completed, "{result:?}");
    assert_eq!(result.summary.as_deref(), Some("seen"));
    assert_eq!(std::fs::read_dir(cwd.path()).unwrap().count(), 0, "the run folder is removed");
}

#[test]
fn a_plan_prompt_says_reading_is_allowed() {
    // Regression (#194): a real Codex plan run answered without reading.
    let dir = tempfile::tempdir().unwrap();
    let provider = codex(PathBuf::from("/x"), Vec::new(), false);
    let mut plan = read_only(dir.path());
    plan.mode = Mode::Plan;
    let prompt = plan_prompt(&authorized_for(&provider, &plan, &task()));
    assert!(prompt.contains("Read and search the repositories") && prompt.contains("numbered plan"), "{prompt}");
    let read = plan_prompt(&authorized_for(&provider, &read_only(dir.path()), &task()));
    assert!(!read.contains("numbered plan"), "{read}");
}
