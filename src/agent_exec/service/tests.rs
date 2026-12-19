//! The bus wiring against a fake `claude`: no real agent, no network.

use super::*;
use crate::agent_exec::adapters::claude;
use crate::agent_exec::runner::tests::script;

const SUCCESS: &str = r#"if [ "$1" = "--version" ]; then echo '2.1.400 (Claude Code)'; exit 0; fi
cat > "$0.stdin"
cat <<'EOF2'
{"type":"system","subtype":"init","session_id":"s-1"}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Grep","input":{"pattern":"retry"}}]}}
{"type":"result","subtype":"success","is_error":false,"result":"Done.","usage":{"input_tokens":10,"output_tokens":4}}
EOF2"#;

fn service(tools: &Path, repo: &Path, run: &Path) -> Service {
    let program = script(tools, "claude", SUCCESS);
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(claude(program, Vec::new(), false).in_folder(run.to_path_buf()))).unwrap();
    Service::new(registry, repo.to_path_buf(), Vec::new())
}

async fn run(service: &Service, request: Value) -> (Value, Vec<Value>) {
    let mut events = Vec::new();
    let reply = service.run(&request, &mut |e| events.push(e), Cancel::never()).await;
    (reply, events)
}

#[test]
fn nothing_is_on_without_the_users_own_file() {
    let (dir, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    assert!(Service::from_config(Some(dir.path()), root.path(), Vec::new()).is_none());
    assert!(Service::from_config(None, root.path(), Vec::new()).is_none());
    std::fs::write(dir.path().join(CONFIG_FILE), r#"{"providers":{"claude":{"kind":"claude","path":"/bin/sh"}}}"#)
        .unwrap();
    assert!(Service::from_config(Some(dir.path()), root.path(), Vec::new()).is_none(), "declared but not enabled");
    std::fs::write(dir.path().join(CONFIG_FILE), r#"{"provider":{}}"#).unwrap();
    assert!(load(dir.path()).is_err(), "a typo is an error");
}

#[tokio::test]
async fn read_only_and_plan_runs_reply_with_the_result_and_publish_progress() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let service = service(tools.path(), repo.path(), cwd.path());
    let listed = service.providers().await;
    assert_eq!(listed["providers"][0]["state"], "available", "{listed}");
    for mode in ["read-only", "plan"] {
        let (reply, events) = run(
            &service,
            json!({ "task_id": "t-1", "provider": "claude", "prompt": "Explain retries.", "mode": mode }),
        )
        .await;
        assert_eq!(
            (reply["status"].as_str(), reply["completed"].as_bool()),
            (Some("completed"), Some(true)),
            "{reply}"
        );
        assert_eq!((reply["mode"].as_str(), reply["workspace"].as_str()), (Some(mode), Some(LOCAL_WORKSPACE)));
        assert_eq!(events.first().unwrap()["event"], "started");
        assert_eq!(events.last().unwrap()["task"]["status"], "completed");
        assert!(events.iter().any(|e| e["kind"] == "tool" && e["tool"] == "Grep"), "{events:?}");
        assert!(!events.iter().any(|e| e.to_string().contains("Explain retries")), "never the prompt");
    }
}

#[tokio::test]
async fn edit_paths_unknown_providers_and_missing_approvals_are_refused_before_anything_runs() {
    let (tools, repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let service = service(tools.path(), repo.path(), cwd.path());
    let base = json!({ "task_id": "t-1", "provider": "claude", "prompt": "x" });
    let with = |key: &str, value: Value| {
        let mut request = base.clone();
        request[key] = value;
        request
    };
    for (request, code) in [
        (with("mode", json!("edit")), "unsupported"),
        (with("repositories", json!(["/etc"])), "invalid"),
        (with("provider", json!("codex")), "unknown_provider"),
        (with("level", json!("yolo")), "invalid"),
        (with("extra", json!(true)), "invalid"),
    ] {
        let (reply, events) = run(&service, request.clone()).await;
        assert_eq!((reply["status"].as_str(), reply["code"].as_str()), (Some("refused"), Some(code)), "{request}");
        assert!(events.is_empty(), "nothing started: {events:?}");
    }
    assert!(!tools.path().join("claude.stdin").exists());
}

/// A verification run against a real agent: `BROK_AGENT_EXEC_REAL=claude|codex
/// cargo test real_agent -- --ignored --nocapture`. Read-only, on a temporary
/// repository with one file; it uses the agent's own login.
#[tokio::test]
#[ignore = "starts a real agent"]
async fn real_agent_read_only_run() {
    let Ok(kind) = std::env::var("BROK_AGENT_EXEC_REAL") else { return };
    let (repo, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(repo.path().join("retry.txt"), "Retries: 3 attempts with exponential backoff.\n").unwrap();
    let program = std::process::Command::new("sh").args(["-c", &format!("command -v {kind}")]).output().unwrap();
    let program = PathBuf::from(String::from_utf8(program.stdout).unwrap().trim());
    let provider = match kind.as_str() {
        "claude" => claude(program, Vec::new(), false),
        _ => crate::agent_exec::adapters::codex(program, Vec::new(), false),
    };
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(provider.in_folder(cwd.path().to_path_buf()))).unwrap();
    let service = Service::new(registry, repo.path().to_path_buf(), Vec::new());
    println!("{}", service.providers().await);
    for mode in ["read-only", "plan"] {
        let request = json!({
            "task_id": "verify-1", "provider": kind, "mode": mode, "accept_advisory_scope": true, "wall_seconds": 300,
            "prompt": "How many retry attempts does retry.txt describe? Answer in one sentence.",
        });
        let (reply, events) = run(&service, request).await;
        println!("{mode}: {reply}\nevents: {}", events.len());
        assert!(repo.path().join("retry.txt").exists() && std::fs::read_dir(repo.path()).unwrap().count() == 1);
    }
}
