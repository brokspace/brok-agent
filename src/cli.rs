//! Agent CLIs (Claude Code, Codex, Gemini CLI, Qwen Code) as model
//! providers: `kind: cli` in the `llm` section of `brok.yml`
//! ([brok#441](https://github.com/brokspace/brok/issues/441)).
//!
//! The agent runs the CLI as a subprocess, writes the prompt to its stdin and
//! streams what it prints to stdout as the answer.
//! The CLI handles its own login: the agent never opens its credential or
//! configuration files, and only names the command that starts the CLI's
//! login flow when it fails. brok hands over only providers the user approved
//! with `brok trust` (the approval names the program, `path` and `args`), the
//! executable must be outside the workspace, the bus token is not passed on,
//! and the prompt goes through [`crate::guardrails::redact_secrets`].
//!
//! A CLI is a whole agent with tools of its own, which brok's permissions do
//! not cover, and it takes settings from the folder it starts in: hooks and
//! MCP servers that run commands, variables that move its API key to another
//! server. So the agent never starts one in the repository, but in an empty
//! folder of the user's ([`run_folder`]), with its tools off ([`arguments`],
//! [`prepare`]), and refuses `args` that could turn them back on
//! ([`check_args`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    /// What to do once it runs.
    pub login_hint: &'static str,
}

/// The CLIs brok supports, the same list as brok's.
pub const KNOWN: [Spec; 4] = [
    Spec { id: "claude", name: "Claude Code", login: "claude", login_hint: " and type `/login`" },
    Spec { id: "codex", name: "Codex", login: "codex login", login_hint: "" },
    Spec { id: "gemini", name: "Gemini CLI", login: "gemini", login_hint: " and follow its login prompt" },
    Spec { id: "qwen", name: "Qwen Code", login: "qwen", login_hint: " and follow its login prompt" },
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

/// Bytes of stdout kept for the error message.
const OUTPUT_TAIL: usize = 4 * 1024;

/// Lines kept from each end of an error output.
const EXCERPT_LINES: usize = 5;

/// Largest answer taken from a CLI.
const MAX_ANSWER: usize = 4 << 20;

static WORKSPACE: OnceLock<PathBuf> = OnceLock::new();

/// Settings of Gemini CLI and Qwen Code in the folder they run in: no built-in
/// tools and no MCP servers.
const NO_TOOLS: &str = r#"{"tools":{"core":["none"]},"mcp":{"allowed":["none"]}}"#;

/// Claude Code settings that also keep an `@path` inside the prompt from
/// attaching that file.
const NO_FILE_READS: &str = r#"{"permissions":{"deny":["Read","Read(//**)"]}}"#;

/// The file [`NO_FILE_READS`] is written to.
const CLAUDE_SETTINGS: &str = "claude-settings.json";

/// Variables that would lead a CLI back to the repository (git sets the
/// `GIT_` ones for its hooks).
const REPOSITORY_VARIABLES: [&str; 7] =
    ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "OLDPWD", "INIT_CWD", "CLAUDE_PROJECT_DIR"];

/// Sets the workspace root, which no CLI runs in. Called once at startup.
pub fn set_workspace(root: PathBuf) {
    let _ = WORKSPACE.set(root);
}

pub(crate) fn workspace() -> PathBuf {
    WORKSPACE.get().cloned().or_else(|| std::env::current_dir().ok()).unwrap_or_else(|| PathBuf::from("."))
}

/// The folder CLIs run in, the one brok uses too: `brokspace/agent-cli` in the
/// user's cache folder. Not the system's temporary folder, where other users
/// of the machine can put files that a CLI finds by looking in the folders
/// above its own.
fn cache_folder(variable: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name| variable(name).map(PathBuf::from).filter(|path| path.is_absolute());
    let cache = if cfg!(windows) {
        absolute("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        absolute("HOME").map(|home| home.join("Library/Caches"))
    } else {
        absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))
    };
    cache.map(|cache| cache.join("brokspace").join("agent-cli"))
}

#[cfg(not(test))]
pub(crate) fn run_folder() -> Option<PathBuf> {
    cache_folder(|name| std::env::var_os(name))
}

/// Tests leave the user's cache folder alone.
#[cfg(test)]
pub(crate) fn run_folder() -> Option<PathBuf> {
    static FOLDER: std::sync::LazyLock<tempfile::TempDir> = std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
    Some(FOLDER.path().to_path_buf())
}

/// Makes `folder` ready for a CLI to run in. Fails when it lies in the
/// workspace at `root`, as it does when the cache folder was moved there
/// (`XDG_CACHE_HOME`): the repository would supply the CLI's settings again.
/// A workspace that is the home directory holds only the user's own.
pub(crate) fn prepare(folder: &Path, root: &Path) -> Result<(), LlmError> {
    let cannot = |e: std::io::Error| fail(format!("cannot prepare {}: {e}", folder.display()));
    std::fs::create_dir_all(folder).map_err(cannot)?;
    let holds_home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .is_some_and(|home| canonical(Path::new(&home)).starts_with(canonical(root)));
    if canonical(folder).starts_with(canonical(root)) && !holds_home {
        return Err(fail(format!(
            "{} is inside the workspace: agent CLIs run in your cache folder, which must be outside it \
             (check XDG_CACHE_HOME)",
            folder.display()
        )));
    }
    for (file, content) in [
        (folder.join(".gemini").join("settings.json"), NO_TOOLS),
        (folder.join(".qwen").join("settings.json"), NO_TOOLS),
        (folder.join(CLAUDE_SETTINGS), NO_FILE_READS),
    ] {
        if std::fs::read(&file).ok().as_deref() != Some(content.as_bytes()) {
            write_settings(&file, content).map_err(cannot)?;
        }
    }
    Ok(())
}

/// Replaces `file` in one step: several questions may prepare it at once.
fn write_settings(file: &Path, content: &str) -> std::io::Result<()> {
    static WRITES: AtomicUsize = AtomicUsize::new(0);
    let parent = file.parent().unwrap_or(file);
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".{}.{}.tmp", std::process::id(), WRITES.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&temporary, content)?;
    std::fs::rename(&temporary, file)
}

/// Errors of a CLI provider, shown as they are.
fn fail(message: impl Into<String>) -> LlmError {
    LlmError::Cli(message.into())
}

/// Short instruction Gemini CLI and Qwen Code get as `--prompt`: they add it
/// after what they read on stdin, and it makes them answer one prompt and
/// exit whether or not they think a terminal is attached.
const STDIN_PROMPT: &str = "Answer the request above.";

/// The arguments that make each CLI answer one prompt read from stdin and
/// print the answer as plain text, with its tools off. An empty `model` (or
/// `default`) keeps the CLI's own default.
///
/// - Claude Code: no tools, no MCP servers, and only the user's settings.
/// - Codex: no shell, image or web tools, and its read-only sandbox, which
///   never asks to leave it.
/// - Gemini CLI, Qwen Code: the `default` approval mode and no extensions
///   (the settings of the folder they run in turn the tools off).
pub fn arguments(id: &str, model: &str) -> Vec<String> {
    let model = Some(model.trim()).filter(|m| !m.is_empty() && *m != "default");
    let fixed: &[&str] = match id {
        "claude" => &[
            "-p",
            "--output-format",
            "text",
            "--setting-sources",
            "user",
            "--tools",
            "",
            "--strict-mcp-config",
            "--permission-mode",
            "default",
        ],
        "codex" => &[
            "exec",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "-c",
            "approval_policy=never",
            "-c",
            "features.shell_tool=false",
            "-c",
            "features.unified_exec=false",
            "-c",
            "features.view_image=false",
            "-c",
            "tools.view_image=false",
            "-c",
            "features.multi_agent=false",
            "-c",
            "features.apps=false",
            "-c",
            "features.plugins=false",
            "-c",
            "features.goals=false",
            "-c",
            "web_search=disabled",
        ],
        _ => &["--approval-mode", "default", "--extensions", "none", "--prompt", STDIN_PROMPT],
    };
    let mut args: Vec<String> = fixed.iter().map(|a| (*a).to_owned()).collect();
    if let Some(model) = model {
        // One argument, so the CLI never reads the name as an option of its own.
        args.push(format!("--model={model}"));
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

pub(crate) fn on_path(command: &str) -> Option<PathBuf> {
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

pub(crate) fn canonical(path: &Path) -> PathBuf {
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

/// Arguments `args` may hold, with whether each takes a value. Anything else
/// is refused: a flag such as `--dangerously-skip-permissions`, `--yolo`,
/// `--sandbox` or `-c` would give the CLI back the tools the agent turns off.
const ALLOWED_ARGS: [(&str, bool); 4] =
    [("--verbose", false), ("--debug", false), ("--fallback-model", true), ("--max-turns", true)];

/// Fails on a model name that cannot go on the command line. It comes from
/// `brok.yml`, which `brok trust` does not approve it in: a name that starts
/// with `-` would add an option to the CLI.
fn check_model(model: &str) -> Result<(), LlmError> {
    let model = model.trim();
    if model.starts_with('-') {
        return Err(fail("`model` must not start with `-`: the agent CLI could read it as an option (fix brok.yml)"));
    }
    if model.chars().any(char::is_control) {
        return Err(fail("`model` must not hold control characters (fix brok.yml)"));
    }
    Ok(())
}

/// Fails on an argument of `args` outside [`ALLOWED_ARGS`], and on a flag
/// without its value or with one that starts with `-`: not every CLI knows
/// every flag here, and one that does not reads such a value as a flag.
pub fn check_args(args: &[String]) -> Result<(), LlmError> {
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, _)) => (flag, true),
            None => (arg.as_str(), false),
        };
        match ALLOWED_ARGS.iter().find(|(name, _)| *name == flag) {
            Some((_, true)) if !inline => {
                if rest.next().is_none_or(|value| value.starts_with('-')) {
                    return Err(fail(format!("`args`: `{flag}` needs a value that does not start with `-`")));
                }
            }
            Some(_) => {}
            None => {
                let allowed: Vec<&str> = ALLOWED_ARGS.iter().map(|(name, _)| *name).collect();
                return Err(fail(format!(
                    "`args` may not hold `{arg}`: brok-agent keeps the CLI's tools off, and allows only {}",
                    allowed.join(", ")
                )));
            }
        }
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
    check_args(&provider.args)?;
    check_model(&provider.model)?;
    let root = workspace();
    let program = executable(provider)?;
    outside_workspace(&program, &root)?;
    let folder = run_folder().ok_or_else(|| fail("no cache folder to run the agent CLI in: set HOME"))?;
    prepare(&folder, &root)?;
    // A relative entry of `PATH` means the folder the agent was started in.
    let mut command = Command::new(std::path::absolute(&program).unwrap_or_else(|_| program.clone()));
    command.args(&provider.args).args(arguments(id, &provider.model)).current_dir(&folder).env("PWD", &folder);
    match id {
        "claude" => {
            command.env("CLAUDE_CODE_DISABLE_ATTACHMENTS", "1").arg("--settings").arg(folder.join(CLAUDE_SETTINGS));
        }
        // Without it, a headless run refuses a folder it does not know.
        "gemini" => {
            command.env("GEMINI_CLI_TRUST_WORKSPACE", "true");
        }
        _ => {}
    }
    for name in REPOSITORY_VARIABLES {
        command.env_remove(name);
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    // Its own process group, so a stop reaches what it started too.
    #[cfg(unix)]
    command.process_group(0);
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
    // The end of stdout, for the error when stderr says nothing.
    let mut last_output: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let wait = if written == 0 { limits.first_output } else { limits.idle };
        let read = tokio::select! {
            read = tokio::time::timeout(wait, stdout.read(&mut buffer)) => read,
            () = sender.closed() => {
                // Nobody reads the answer any more (stopped, paused, cancelled).
                kill_tree(&mut child).await;
                return Ok(());
            }
        };
        let read = match read {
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
        last_output.extend_from_slice(&buffer[..read]);
        if last_output.len() > OUTPUT_TAIL {
            last_output.drain(..last_output.len() - OUTPUT_TAIL);
        }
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
    let errors = if errors.trim().is_empty() { String::from_utf8_lossy(&last_output).into_owned() } else { errors };
    let tail = excerpt(&errors);
    let login = if looks_like_login(&tail) {
        format!(". Run `{}` in a terminal{} to log in", spec.login, spec.login_hint)
    } else {
        format!(". If you are not logged in, run `{}` in a terminal{}", spec.login, spec.login_hint)
    };
    let (tail, _) = crate::guardrails::redact_secrets(&tail);
    Err(fail(format!(
        "{} exited with {status}{}{login}",
        spec.name,
        if tail.is_empty() { String::new() } else { format!(":\n{tail}") }
    )))
}

/// The first and last lines of an error output: a CLI often says what went
/// wrong first and prints a stack trace after it.
fn excerpt(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() <= EXCERPT_LINES * 2 {
        return lines.join("\n");
    }
    let skipped = lines.len() - EXCERPT_LINES * 2;
    format!(
        "{}\n[{skipped} more lines]\n{}",
        lines[..EXCERPT_LINES].join("\n"),
        lines[lines.len() - EXCERPT_LINES..].join("\n")
    )
}

/// Whether the CLI's error output is about logging in.
fn looks_like_login(stderr: &str) -> bool {
    let text = stderr.to_ascii_lowercase();
    ["login", "log in", "logged in", "not authenticated", "authentication", "unauthorized", "sign in"]
        .iter()
        .any(|word| text.contains(word))
}

/// Stops the CLI and the processes it started (its process group on Unix,
/// its process tree on Windows).
pub(crate) async fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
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

    const CLAUDE: &str =
        "-p --output-format text --setting-sources user --tools  --strict-mcp-config --permission-mode default";

    #[test]
    fn each_cli_reads_the_prompt_from_stdin_with_its_tools_off() {
        assert_eq!(arguments("claude", "opus").join(" "), format!("{CLAUDE} --model=opus"));
        let codex = arguments("codex", "o3").join(" ");
        assert!(
            codex.starts_with("exec --skip-git-repo-check --sandbox read-only -c approval_policy=never"),
            "{codex}"
        );
        assert!(codex.contains("-c features.shell_tool=false -c features.unified_exec=false"), "{codex}");
        assert!(codex.ends_with("--model=o3 -"), "{codex}");
        assert_eq!(
            arguments("gemini", "default"),
            ["--approval-mode", "default", "--extensions", "none", "--prompt", STDIN_PROMPT]
        );
    }

    #[test]
    fn the_cache_folder_is_the_users() {
        let home = if cfg!(windows) { "C:\\home" } else { "/home/u" };
        let folder = cache_folder(|name| (name == "HOME" || name == "LOCALAPPDATA").then(|| home.into())).unwrap();
        assert!(folder.starts_with(home) && folder.ends_with("brokspace/agent-cli"), "{folder:?}");
        assert_eq!(cache_folder(|_| Some("relative".into())), None);
    }

    #[test]
    fn a_cache_folder_inside_the_workspace_is_refused() {
        let work = tempfile::tempdir().unwrap();
        let error = prepare(&work.path().join(".cache"), work.path()).unwrap_err().to_string();
        assert!(error.contains("XDG_CACHE_HOME"), "{error}");
    }

    #[test]
    fn args_that_turn_tools_back_on_are_refused() {
        let args = |list: &[&str]| list.iter().map(|a| (*a).to_owned()).collect::<Vec<String>>();
        assert!(check_args(&args(&["--verbose", "--max-turns", "3", "--fallback-model=haiku"])).is_ok());
        for bad in [
            "--dangerously-skip-permissions",
            "--yolo",
            "-y",
            "--dangerously-bypass-approvals-and-sandbox",
            "-c",
            "--sandbox=danger-full-access",
            "--allowedTools",
            "--add-dir",
        ] {
            let error = check_args(&args(&["--verbose", bad])).unwrap_err().to_string();
            assert!(error.contains(bad), "{error}");
        }
        // A CLI that does not know a flag reads a dash value as a flag of its own.
        for bad in [
            &["--max-turns", "--yolo"][..],
            &["--fallback-model", "--allowed-tools=run_shell_command"],
            &["--max-turns", "-y"],
            &["--verbose", "--max-turns"],
        ] {
            let error = check_args(&args(bad)).unwrap_err().to_string();
            assert!(error.contains("needs a value"), "{bad:?}: {error}");
        }
        let error = stream(
            &LlmProvider { args: args(&["--yolo"]), ..provider("gemini", Path::new("/bin/sh")) },
            String::new(),
            QUICK,
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("--yolo"), "{error}");
    }

    #[test]
    fn a_long_error_keeps_its_start_and_end() {
        let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let short = excerpt(&text);
        assert!(short.starts_with("line 1\n") && short.ends_with("line 30"), "{short}");
        assert!(short.contains("[20 more lines]") && !short.contains("line 6\n"), "{short}");
        assert!(!looks_like_login("invalid API key format in args"));
        assert!(looks_like_login("Error: not logged in"));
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
        use super::*;

        /// A fake CLI: a shell script named like the real one. It lives in a
        /// temp folder, outside the workspace (the test's current folder).
        fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            crate::test_script::write(&path, &format!("#!/bin/sh\n{body}\n"));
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
            let settings = run_folder().unwrap().join(CLAUDE_SETTINGS);
            assert_eq!(
                answer,
                format!("args: --verbose {CLAUDE} --model=sonnet --settings {}\nhello there", settings.display())
            );
        }

        /// A CLI takes hooks, MCP servers and variables from the folder it
        /// starts in, so a repository must not be that folder.
        #[tokio::test]
        async fn the_cli_does_not_start_in_the_repository() {
            let dir = tempfile::tempdir().unwrap();
            for command in ["claude", "codex", "gemini", "qwen"] {
                let body = "pwd -P; cat .gemini*/settings.json claude-settings.json; echo; \
                            echo \"$PWD|$CLAUDE_CODE_DISABLE_ATTACHMENTS|$GEMINI_CLI_TRUST_WORKSPACE\"";
                let cli = script(dir.path(), command, body);
                let text = collect(&provider(command, &cli), "q", QUICK).await.unwrap();
                let folder = run_folder().unwrap();
                assert!(text.starts_with(&format!("{}\n", canonical(&folder).display())), "{text}");
                assert!(!canonical(&folder).starts_with(canonical(&workspace())));
                assert!(text.contains(NO_TOOLS) && text.contains(NO_FILE_READS), "{text}");
                let attachments_off = if command == "claude" { "1" } else { "" };
                let trusted = if command == "gemini" { "true" } else { "" };
                assert_eq!(
                    text.lines().last().unwrap(),
                    format!("{}|{attachments_off}|{trusted}", canonical(&folder).display())
                );
            }
        }

        #[tokio::test]
        async fn a_model_that_reads_as_an_option_starts_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("started");
            let cli = script(dir.path(), "qwen", &format!("touch {}", marker.display()));
            for model in ["--allowed-tools=run_shell_command", " -y", "-", "a\nb", "a\0b"] {
                let provider = LlmProvider { model: model.into(), ..provider("qwen", &cli) };
                let error = collect(&provider, "q", QUICK).await.unwrap_err().to_string();
                assert!(error.contains("`model` must not"), "{model:?}: {error}");
            }
            assert!(!marker.exists());
            for model in ["", "default", "vendor/model-name:free", "Gemini 2.5 Pro", "x[1m]", "a=b"] {
                assert!(check_model(model).is_ok(), "{model}");
            }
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
            assert!(error.contains("type `/login`"), "{error}");
        }

        #[tokio::test]
        async fn a_failure_printed_on_stdout_is_kept() {
            let dir = tempfile::tempdir().unwrap();
            let cli = script(dir.path(), "codex", "echo 'model o9 does not exist'; exit 2");
            let error = collect(&provider("codex", &cli), "q", QUICK).await.unwrap_err().to_string();
            assert!(error.contains("model o9 does not exist"), "{error}");
        }

        #[tokio::test]
        async fn a_stopped_reader_stops_the_cli_and_its_children() {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("child.pid");
            let body = format!("sleep 60 & echo $! > {}; echo start; wait", marker.display());
            let cli = script(dir.path(), "claude", &body);
            let mut pieces = Box::pin(stream(&provider("claude", &cli), "q".into(), LIMITS).unwrap());
            assert_eq!(pieces.next().await.unwrap().unwrap(), "start\n");
            drop(pieces);
            let pid = std::fs::read_to_string(&marker).unwrap().trim().to_owned();
            let started = std::time::Instant::now();
            while started.elapsed() < Duration::from_secs(5) {
                let alive = std::process::Command::new("kill").args(["-0", &pid]).status().unwrap().success();
                if !alive {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("the CLI's child {pid} still runs after the reader went away");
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
