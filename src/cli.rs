//! Agent CLIs (Claude Code, Codex, Gemini CLI, Qwen Code) as model
//! providers: `kind: cli` in the `llm` section of `brok.yml`
//! ([brok#441](https://github.com/brokspace/brok/issues/441)).
//!
//! The agent runs the CLI as a subprocess in the workspace root, writes the
//! prompt to its stdin and streams what it prints to stdout as the answer.
//! The CLI handles its own login: the agent never opens its credential or
//! configuration files, and only names the command that starts the CLI's
//! login flow when it fails. The CLI runs under the same trust and consent
//! rules as the agent: brok hands over only providers the user approved, the
//! executable must be outside the workspace, the bus token is not passed on,
//! and the prompt goes through [`crate::guardrails::redact_secrets`].

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::Stream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use crate::llm::{LlmError, Message, Role};
use crate::settings::LlmProvider;

/// An agent CLI the agent knows how to call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    /// The `command` of `brok.yml` and the program name.
    pub id: &'static str,
    /// Name shown to people.
    pub name: &'static str,
    /// The command that starts the CLI's own login flow.
    pub login: &'static str,
}

/// The CLIs brok supports, the same list as brok's.
pub const KNOWN: [Spec; 4] = [
    Spec { id: "claude", name: "Claude Code", login: "claude" },
    Spec { id: "codex", name: "Codex", login: "codex login" },
    Spec { id: "gemini", name: "Gemini CLI", login: "gemini" },
    Spec { id: "qwen", name: "Qwen Code", login: "qwen" },
];

/// The CLI called `id`, if brok knows it.
pub fn spec(id: &str) -> Option<&'static Spec> {
    KNOWN.iter().find(|spec| spec.id == id)
}

/// How long a CLI may stay silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Before its first output (it may be thinking or starting up).
    pub first_output: Duration,
    /// Between two pieces of output, and to exit after the last one.
    pub idle: Duration,
}

/// The same bounds brok uses for a CLI and for the agent's answers.
pub const LIMITS: Limits = Limits { first_output: Duration::from_secs(600), idle: Duration::from_secs(180) };

/// Bytes of stderr kept for the error message.
const STDERR_TAIL: usize = 8 * 1024;

/// Largest answer taken from a CLI.
const MAX_ANSWER: usize = 4 << 20;

static WORKSPACE: OnceLock<PathBuf> = OnceLock::new();

/// Sets the folder CLIs run in: the workspace root. Called once at startup.
pub fn set_workspace(root: PathBuf) {
    let _ = WORKSPACE.set(root);
}

fn workspace() -> PathBuf {
    WORKSPACE.get().cloned().or_else(|| std::env::current_dir().ok()).unwrap_or_else(|| PathBuf::from("."))
}

/// Errors of a CLI provider, shown as they are.
fn fail(message: impl Into<String>) -> LlmError {
    LlmError::Cli(message.into())
}

/// The arguments that make each CLI answer one prompt read from stdin and
/// print the answer as plain text. An empty `model` (or `default`) keeps the
/// CLI's own default. Same as brok's, so both run a CLI the same way.
pub fn arguments(id: &str, model: &str) -> Vec<String> {
    let model = Some(model.trim()).filter(|m| !m.is_empty() && *m != "default");
    let mut args: Vec<String> = match id {
        "claude" => vec!["-p".into(), "--output-format".into(), "text".into()],
        "codex" => vec!["exec".into(), "--skip-git-repo-check".into()],
        _ => Vec::new(),
    };
    if let Some(model) = model {
        args.push(if id == "codex" { "-m" } else { "--model" }.into());
        args.push(model.to_owned());
    }
    if id == "codex" {
        // `-` reads the prompt from stdin.
        args.push("-".into());
    }
    args
}

/// The chat as one prompt: a CLI takes text, not messages. Secrets are
/// masked again here, since the whole text leaves the agent.
pub fn render(messages: &[Message]) -> String {
    let mut prompt = String::new();
    let turns = messages.iter().filter(|m| m.role != Role::System).count();
    for message in messages {
        let (label, text) = match message.role {
            Role::System => ("Instructions", message.content.as_str()),
            Role::User if turns == 1 => ("", message.content.as_str()),
            Role::User => ("User", message.content.as_str()),
            Role::Assistant => ("Assistant", message.content.as_str()),
        };
        if label.is_empty() {
            prompt.push_str(text);
        } else {
            prompt.push_str(&format!("{label}:\n{text}"));
        }
        prompt.push_str("\n\n");
    }
    let (masked, count) = crate::guardrails::redact_secrets(prompt.trim_end());
    if count > 0 {
        tracing::info!(count, "redacted secrets from the prompt for an agent CLI");
    }
    masked
}

fn executable_names(command: &str) -> Vec<String> {
    if cfg!(windows) {
        ["exe", "cmd", "bat"].iter().map(|ext| format!("{command}.{ext}")).collect()
    } else {
        vec![command.to_owned()]
    }
}

fn on_path(command: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names = executable_names(command);
    std::env::split_paths(&path).find_map(|dir| names.iter().map(|name| dir.join(name)).find(|p| p.is_file()))
}

/// The executable a provider runs: its `path` when given (a file, or a folder
/// holding the CLI), otherwise the command on `PATH`.
pub fn executable(provider: &LlmProvider) -> Result<PathBuf, LlmError> {
    let command = provider.command.as_deref().unwrap_or_default();
    if let Some(path) = provider.path.as_deref() {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(fail(format!("`path` {} of the agent CLI must be absolute", path.display())));
        }
        if path.is_file() {
            return Ok(path);
        }
        if path.is_dir()
            && let Some(found) = executable_names(command).iter().map(|name| path.join(name)).find(|p| p.is_file())
        {
            return Ok(found);
        }
        return Err(fail(format!(
            "{} is not an executable: fix `path`, or remove it to use `{command}` from PATH",
            path.display()
        )));
    }
    on_path(command).ok_or_else(|| {
        fail(format!(
            "`{command}` is not on PATH: install it, or set `path` to its executable (brok setup llm --detect)"
        ))
    })
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A CLI inside the workspace could be a file the repository brought along:
/// only one installed elsewhere is run.
fn outside_workspace(program: &Path, cwd: &Path) -> Result<(), LlmError> {
    if canonical(program).starts_with(canonical(cwd)) {
        return Err(fail(format!(
            "{} is inside the workspace: brok-agent runs only an agent CLI installed outside it (fix `path`)",
            program.display()
        )));
    }
    Ok(())
}

/// Starts the CLI of `provider` with `prompt` on stdin. The answer arrives
/// as text pieces; a failure (non-zero exit, silence, missing CLI) ends the
/// stream with an [`LlmError::Cli`] that says what to do.
pub fn stream(
    provider: &LlmProvider,
    prompt: String,
    limits: Limits,
) -> Result<impl Stream<Item = Result<String, LlmError>> + Send + 'static, LlmError> {
    let id = provider.command.as_deref().unwrap_or_default();
    let spec = spec(id).ok_or_else(|| {
        fail(format!("`{id}` is not a known agent CLI (use claude, codex, gemini or qwen as `command`)"))
    })?;
    let cwd = workspace();
    let program = executable(provider)?;
    outside_workspace(&program, &cwd)?;
    let mut command = Command::new(&program);
    command
        .args(&provider.args)
        .args(arguments(id, &provider.model))
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The bus token and the runtime's own variables are for the agent only.
    for (name, _) in std::env::vars_os() {
        if private_variable(&name.to_string_lossy()) {
            command.env_remove(name);
        }
    }
    let child = command.spawn().map_err(|e| fail(format!("cannot start {}: {e}", program.display())))?;
    let (sender, receiver) = tokio::sync::mpsc::channel(32);
    tokio::spawn(async move {
        let result = drive(child, spec, prompt, limits, &sender).await;
        if let Err(error) = result {
            let _ = sender.send(Err(error)).await;
        }
    });
    Ok(futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    }))
}

/// Whether a variable is the runtime's (`BROK_TOKEN`, `BROK_FS_READ`, ...),
/// which a CLI does not get.
fn private_variable(name: &str) -> bool {
    name.to_ascii_uppercase().starts_with("BROK_")
}

/// Feeds the prompt, forwards stdout and reports how the CLI ended. Stops
/// (and kills the CLI) as soon as the reader of the answer goes away.
async fn drive(
    mut child: Child,
    spec: &'static Spec,
    prompt: String,
    limits: Limits,
    sender: &tokio::sync::mpsc::Sender<Result<String, LlmError>>,
) -> Result<(), LlmError> {
    let mut stdin = child.stdin.take().ok_or_else(|| fail("no stdin"))?;
    let writer = tokio::spawn(async move {
        // A CLI that exits early closes the pipe: what it said is the error.
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });
    let mut stderr = child.stderr.take().ok_or_else(|| fail("no stderr"))?;
    // Only the end of stderr is kept: it says why the CLI failed.
    let errors = tokio::spawn(async move {
        let mut tail: Vec<u8> = Vec::new();
        let mut buffer = [0u8; 4096];
        while let Ok(read) = stderr.read(&mut buffer).await {
            if read == 0 {
                break;
            }
            tail.extend_from_slice(&buffer[..read]);
            if tail.len() > STDERR_TAIL {
                tail.drain(..tail.len() - STDERR_TAIL);
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    });

    let mut stdout = child.stdout.take().ok_or_else(|| fail("no stdout"))?;
    let mut written = 0usize;
    let mut pending: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let wait = if written == 0 { limits.first_output } else { limits.idle };
        let read = match tokio::time::timeout(wait, stdout.read(&mut buffer)).await {
            Ok(Ok(read)) => read,
            Ok(Err(e)) => {
                kill_tree(&mut child).await;
                return Err(fail(format!("cannot read the output of {}: {e}", spec.name)));
            }
            Err(_) => {
                kill_tree(&mut child).await;
                return Err(fail(format!("{} wrote nothing for {} s: stopped it", spec.name, wait.as_secs())));
            }
        };
        if read == 0 {
            break;
        }
        if written + pending.len() + read > MAX_ANSWER {
            kill_tree(&mut child).await;
            return Err(fail(format!("{} wrote more than {} MiB: stopped it", spec.name, MAX_ANSWER >> 20)));
        }
        pending.extend_from_slice(&buffer[..read]);
        // Hand on whole UTF-8 characters only.
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => pending.len(),
        };
        if valid > 0 {
            let piece = String::from_utf8_lossy(&pending[..valid]).into_owned();
            pending.drain(..valid);
            written += piece.len();
            if sender.send(Ok(piece)).await.is_err() {
                kill_tree(&mut child).await;
                return Ok(());
            }
        }
    }
    if !pending.is_empty() {
        let piece = String::from_utf8_lossy(&pending).into_owned();
        if sender.send(Ok(piece)).await.is_err() {
            kill_tree(&mut child).await;
            return Ok(());
        }
    }
    let _ = writer.await;
    let status = match tokio::time::timeout(limits.idle, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(fail(format!("{} did not exit cleanly: {e}", spec.name))),
        Err(_) => {
            kill_tree(&mut child).await;
            return Err(fail(format!("{} did not exit after its answer: stopped it", spec.name)));
        }
    };
    if status.success() {
        return Ok(());
    }
    let errors = errors.await.unwrap_or_default();
    let lines: Vec<&str> = errors.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(5)..].join("\n");
    let login = if looks_like_login(&tail) {
        format!(". Run `{}` in a terminal to log in", spec.login)
    } else {
        format!(". If you are not logged in, run `{}` in a terminal", spec.login)
    };
    let (tail, _) = crate::guardrails::redact_secrets(&tail);
    Err(fail(format!(
        "{} exited with {status}{}{login}",
        spec.name,
        if tail.is_empty() { String::new() } else { format!(":\n{tail}") }
    )))
}

/// Whether the CLI's error output is about logging in.
fn looks_like_login(stderr: &str) -> bool {
    let text = stderr.to_ascii_lowercase();
    ["login", "log in", "logged in", "authenticat", "unauthorized", "api key", "credentials"]
        .iter()
        .any(|word| text.contains(word))
}

/// Stops the CLI and, on Windows, the processes it started.
async fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;

    use super::*;
    use crate::settings::ProviderKind;

    const QUICK: Limits = Limits { first_output: Duration::from_secs(1), idle: Duration::from_secs(1) };

    pub(crate) fn provider(command: &str, path: &Path) -> LlmProvider {
        LlmProvider {
            kind: ProviderKind::Cli,
            command: Some(command.into()),
            path: Some(path.to_string_lossy().into_owned()),
            model: String::new(),
            ..LlmProvider::default()
        }
    }

    async fn collect(provider: &LlmProvider, prompt: &str, limits: Limits) -> Result<String, LlmError> {
        let mut answer = String::new();
        let mut pieces = Box::pin(stream(provider, prompt.into(), limits)?);
        while let Some(piece) = pieces.next().await {
            answer.push_str(&piece?);
        }
        Ok(answer)
    }

    #[test]
    fn each_cli_reads_the_prompt_from_stdin() {
        assert_eq!(arguments("claude", "opus"), ["-p", "--output-format", "text", "--model", "opus"]);
        assert_eq!(arguments("codex", ""), ["exec", "--skip-git-repo-check", "-"]);
        assert_eq!(arguments("codex", "o3"), ["exec", "--skip-git-repo-check", "-m", "o3", "-"]);
        assert_eq!(arguments("gemini", "default"), Vec::<String>::new());
    }

    #[test]
    fn the_chat_becomes_one_prompt_without_secrets() {
        let single = render(&[Message::system("Be brief."), Message::user("what is main?")]);
        assert_eq!(single, "Instructions:\nBe brief.\n\nwhat is main?");
        let chat = render(&[
            Message::system("Be brief."),
            Message::user("first"),
            Message::assistant("answer"),
            Message::user("key AKIAABCDEFGHIJKLMNOP?"),
        ]);
        assert!(chat.contains("User:\nfirst\n\nAssistant:\nanswer\n\nUser:\n"), "{chat}");
        assert!(!chat.contains("AKIAABCDEFGHIJKLMNOP"), "{chat}");
    }

    #[test]
    fn a_relative_or_missing_path_says_what_to_do() {
        let relative = provider("claude", Path::new("./bin/claude"));
        assert!(executable(&relative).unwrap_err().to_string().contains("must be absolute"));
        let dir = tempfile::tempdir().unwrap();
        let missing = provider("claude", &dir.path().join("nope"));
        assert!(executable(&missing).unwrap_err().to_string().contains("fix `path`"));
    }

    #[test]
    fn the_runtime_variables_stay_with_the_agent() {
        assert!(private_variable("BROK_TOKEN") && private_variable("brok_fs_read"));
        assert!(!private_variable("PATH") && !private_variable("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn an_unknown_command_is_refused() {
        let error = stream(&provider("bash", Path::new("/bin/sh")), String::new(), QUICK).err().unwrap();
        assert!(error.to_string().contains("not a known agent CLI"), "{error}");
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        /// A fake CLI: a shell script named like the real one. It lives in a
        /// temp folder, outside the workspace (the test's current folder).
        fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        #[tokio::test]
        async fn streams_what_the_cli_prints_for_the_prompt() {
            let dir = tempfile::tempdir().unwrap();
            let cli = script(dir.path(), "claude", "echo \"args: $*\"; cat");
            let mut with_model = provider("claude", &cli);
            with_model.model = "sonnet".into();
            with_model.args = vec!["--verbose".into()];
            let answer = collect(&with_model, "hello there", QUICK).await.unwrap();
            assert_eq!(answer, "args: --verbose -p --output-format text --model sonnet\nhello there");
        }

        #[tokio::test]
        async fn a_failing_cli_names_its_login_command() {
            let dir = tempfile::tempdir().unwrap();
            let cli = script(dir.path(), "codex", "echo 'error: not logged in' >&2; exit 3");
            let error = collect(&provider("codex", &cli), "q", QUICK).await.unwrap_err().to_string();
            assert!(error.contains("Codex exited with"), "{error}");
            assert!(error.contains("not logged in"), "{error}");
            assert!(error.contains("Run `codex login` in a terminal to log in"), "{error}");
        }

        #[tokio::test]
        async fn other_failures_keep_the_cli_message() {
            let dir = tempfile::tempdir().unwrap();
            let cli = script(dir.path(), "claude", "echo 'unknown model: nope' >&2; exit 1");
            let error = collect(&provider("claude", &cli), "q", QUICK).await.unwrap_err().to_string();
            assert!(error.contains("unknown model") && error.contains("If you are not logged in"), "{error}");
        }

        #[tokio::test]
        async fn a_silent_cli_is_stopped() {
            let dir = tempfile::tempdir().unwrap();
            let cli = script(dir.path(), "gemini", "sleep 30");
            let started = std::time::Instant::now();
            let error = collect(&provider("gemini", &cli), "q", QUICK).await.unwrap_err().to_string();
            assert!(error.contains("wrote nothing for 1 s"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(10));
        }

        #[tokio::test]
        async fn a_cli_that_stalls_after_starting_is_stopped() {
            let dir = tempfile::tempdir().unwrap();
            let cli = script(dir.path(), "qwen", "echo start; sleep 30");
            let error = collect(&provider("qwen", &cli), "q", QUICK).await.unwrap_err().to_string();
            assert!(error.contains("Qwen Code wrote nothing"), "{error}");
        }

        #[tokio::test]
        async fn a_folder_path_finds_the_cli_in_it() {
            let dir = tempfile::tempdir().unwrap();
            script(dir.path(), "claude", "echo ok");
            assert_eq!(collect(&provider("claude", dir.path()), "q", QUICK).await.unwrap(), "ok\n");
        }

        #[test]
        fn a_cli_inside_the_workspace_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let cli = script(dir.path(), "claude", "echo hi");
            assert!(outside_workspace(&cli, dir.path()).is_err());
            assert!(outside_workspace(&cli, &dir.path().join("elsewhere")).is_ok());
        }
    }

    /// The trust model of brok#441: the CLI handles its own login, and no
    /// code of the agent opens another tool's credential files.
    #[test]
    fn no_source_names_a_cli_credential_file() {
        let forbidden: Vec<String> = [
            [".claude", ".credentials.json"].concat(),
            [".codex/", "auth.json"].concat(),
            [".gemini/", "oauth_creds.json"].concat(),
            [".qwen/", "oauth_creds.json"].concat(),
            ["claude", "_desktop_config"].concat(),
        ]
        .into();
        let mut stack = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for name in &forbidden {
                        assert!(!text.contains(name.as_str()), "{} names {name}", path.display());
                    }
                }
            }
        }
    }
}
