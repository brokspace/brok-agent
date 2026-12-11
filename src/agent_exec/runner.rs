//! Runs an agent program as a subprocess under a budget: a clean environment,
//! its own process group, a wall-clock limit, an output limit, cancellation,
//! and the output handed over line by line.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::Cancel;
use super::event::End;

/// Variables an agent gets from the environment of the agent: where its own
/// login and settings live, and how to behave in a terminal-less run. API keys
/// and tokens are not here; a user who wants one passed names it in the
/// declaration (`env_pass`), and only its name is stored.
const LOCATION_VARIABLES: [&str; 22] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
    "SYSTEMROOT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "TEMP",
    "TMP",
];

/// Bytes of stderr kept to explain a failure.
const STDERR_TAIL: usize = 8 * 1024;

/// How long a process may take to exit after its output ended.
const EXIT_GRACE: Duration = Duration::from_secs(10);

/// A program to start.
#[derive(Debug, Clone)]
pub(super) struct Invocation {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Names of extra variables to copy from this process, when set.
    pub env_pass: Vec<String>,
    /// Variables to set (never secrets).
    pub env_set: Vec<(String, String)>,
    /// Written to its stdin, which is then closed; `None` closes it at once.
    pub stdin: Option<String>,
}

fn command(invocation: &Invocation) -> Command {
    let mut command = Command::new(&invocation.program);
    command.args(&invocation.args).current_dir(&invocation.cwd).env_clear();
    for name in LOCATION_VARIABLES.iter().copied().chain(invocation.env_pass.iter().map(String::as_str)) {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("PWD", &invocation.cwd).env("TERM", "dumb").env("NO_COLOR", "1").env("CI", "1");
    for (name, value) in &invocation.env_set {
        command.env(name, value);
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    // Its own process group, so stopping it reaches what it started too.
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// Starts the program and calls `on_line` for each line of stdout until it
/// ends, the budget runs out or `cancel` fires. Returns how it ended and the
/// end of stderr.
pub(super) async fn run(
    invocation: &Invocation,
    wall: Duration,
    max_output: usize,
    mut cancel: Cancel,
    mut on_line: impl FnMut(&str) + Send,
) -> (End, String) {
    let mut child = match command(invocation).spawn() {
        Ok(child) => child,
        Err(e) => {
            return (End::Unavailable(format!("cannot start {}: {e}", invocation.program.display())), String::new());
        }
    };
    let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        crate::cli::kill_tree(&mut child).await;
        return (End::Unavailable("the process has no pipes".into()), String::new());
    };
    let input = invocation.stdin.clone();
    tokio::spawn(async move {
        // A program that exits early closes the pipe: what it said is the error.
        if let Some(input) = input {
            let _ = stdin.write_all(input.as_bytes()).await;
        }
        let _ = stdin.shutdown().await;
    });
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

    let deadline = tokio::time::Instant::now() + wall;
    let mut pending: Vec<u8> = Vec::new();
    let mut total = 0usize;
    let mut buffer = [0u8; 8192];
    let end = loop {
        let read = tokio::select! {
            read = stdout.read(&mut buffer) => read,
            () = cancel.cancelled() => {
                crate::cli::kill_tree(&mut child).await;
                break End::Cancelled;
            }
            () = tokio::time::sleep_until(deadline) => {
                crate::cli::kill_tree(&mut child).await;
                break End::TimedOut;
            }
        };
        let read = match read {
            Ok(0) => break exited(&mut child, deadline).await,
            Ok(read) => read,
            Err(e) => {
                crate::cli::kill_tree(&mut child).await;
                break End::Unavailable(format!("cannot read the output: {e}"));
            }
        };
        total += read;
        if total > max_output {
            crate::cli::kill_tree(&mut child).await;
            break End::OutputLimit;
        }
        pending.extend_from_slice(&buffer[..read]);
        while let Some(newline) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=newline).collect();
            on_line(String::from_utf8_lossy(&line).trim_end());
        }
    };
    if !pending.is_empty() && matches!(end, End::Exited { .. }) {
        on_line(String::from_utf8_lossy(&pending).trim_end());
    }
    let tail = match tokio::time::timeout(Duration::from_secs(2), errors).await {
        Ok(Ok(tail)) => tail,
        _ => String::new(),
    };
    (end, tail)
}

/// Waits for the exit after the output ended; a process that lingers is stopped.
async fn exited(child: &mut tokio::process::Child, deadline: tokio::time::Instant) -> End {
    let grace = (tokio::time::Instant::now() + EXIT_GRACE).min(deadline);
    match tokio::time::timeout_at(grace, child.wait()).await {
        Ok(Ok(status)) => End::Exited { success: status.success(), code: status.code() },
        Ok(Err(e)) => End::Unavailable(format!("cannot wait for the process: {e}")),
        Err(_) => {
            crate::cli::kill_tree(child).await;
            End::TimedOut
        }
    }
}

/// Runs a short program and returns its stdout, for `--version`. At most
/// 64 KiB, 10 s; `None` when it fails or does not finish.
pub(super) async fn capture(invocation: &Invocation) -> Result<String, String> {
    let mut text = String::new();
    let (end, tail) = run(invocation, Duration::from_secs(10), 64 * 1024, Cancel::never(), |line| {
        text.push_str(line);
        text.push('\n');
    })
    .await;
    match end {
        End::Exited { success: true, .. } => Ok(text),
        End::Exited { code, .. } => Err(format!("exited with {code:?}: {}", tail.trim())),
        End::Unavailable(why) => Err(why),
        End::TimedOut => Err("did not answer in 10 s".into()),
        End::OutputLimit | End::Cancelled => Err("unexpected output".into()),
    }
}

// The tests run fake programs written as shell scripts.
#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;

    pub fn script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        crate::test_script::write(&path, &format!("#!/bin/sh\n{body}\n"));
        path
    }

    pub fn invocation(program: PathBuf, cwd: &std::path::Path) -> Invocation {
        Invocation {
            program,
            args: Vec::new(),
            cwd: cwd.to_path_buf(),
            env_pass: Vec::new(),
            env_set: Vec::new(),
            stdin: None,
        }
    }

    async fn collect(inv: &Invocation, wall: Duration, max: usize, cancel: Cancel) -> (End, Vec<String>, String) {
        let mut lines = Vec::new();
        let (end, tail) = run(inv, wall, max, cancel, |line| lines.push(line.to_owned())).await;
        (end, lines, tail)
    }

    #[tokio::test]
    async fn lines_stdin_and_exit_codes_come_through() {
        let dir = tempfile::tempdir().unwrap();
        let program =
            script(dir.path(), "agent", "cat; echo tail-without-newline | tr -d '\\n'; echo oops >&2; exit 3");
        let mut inv = invocation(program, dir.path());
        inv.stdin = Some("one\ntwo\n".into());
        let (end, lines, tail) = collect(&inv, Duration::from_secs(5), 1 << 20, Cancel::never()).await;
        assert_eq!(end, End::Exited { success: false, code: Some(3) });
        assert_eq!(lines, vec!["one", "two", "tail-without-newline"]);
        assert_eq!(tail.trim(), "oops");
    }

    #[tokio::test]
    async fn the_environment_is_clean_and_only_declared_names_pass() {
        let dir = tempfile::tempdir().unwrap();
        // `cargo test` sets this one; the crate forbids `unsafe`, so the test
        // cannot set a variable of its own.
        let name = "CARGO_MANIFEST_DIR";
        let program = script(
            dir.path(),
            "agent",
            &format!(
                "echo \"cwd=$PWD\"; echo \"declared=${{{name}:-none}}\"; echo \"brok=${{BROK_TOKEN:-none}}\"; echo \"set=$FIXED\""
            ),
        );
        let mut inv = invocation(program, dir.path());
        inv.env_set.push(("FIXED".into(), "1".into()));
        let (end, lines, _) = collect(&inv, Duration::from_secs(5), 1 << 20, Cancel::never()).await;
        assert!(matches!(end, End::Exited { success: true, .. }));
        assert_eq!(lines[1], "declared=none", "a variable nobody declared is not passed");
        assert_eq!((lines[2].as_str(), lines[3].as_str()), ("brok=none", "set=1"));
        assert!(lines[0].starts_with("cwd=") && lines[0].contains(dir.path().file_name().unwrap().to_str().unwrap()));
        if let Some(value) = std::env::var_os(name) {
            inv.env_pass = vec![name.into()];
            let (_, lines, _) = collect(&inv, Duration::from_secs(5), 1 << 20, Cancel::never()).await;
            assert_eq!(lines[1], format!("declared={}", value.to_string_lossy()));
        }
    }

    #[tokio::test]
    async fn the_time_and_output_budgets_and_cancellation_stop_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let sleeper = invocation(script(dir.path(), "sleeper", "echo started; sleep 30"), dir.path());
        let (end, lines, _) = collect(&sleeper, Duration::from_millis(300), 1 << 20, Cancel::never()).await;
        assert_eq!((end, lines), (End::TimedOut, vec!["started".to_owned()]));

        let noisy = invocation(script(dir.path(), "noisy", "yes 0123456789 | head -c 1000000"), dir.path());
        let (end, _, _) = collect(&noisy, Duration::from_secs(5), 4096, Cancel::never()).await;
        assert_eq!(end, End::OutputLimit);

        let (handle, cancel) = Cancel::new();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            handle.cancel();
        });
        let started = std::time::Instant::now();
        let (end, _, _) = collect(&sleeper, Duration::from_secs(20), 1 << 20, cancel).await;
        assert_eq!(end, End::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_missing_program_is_unavailable_and_capture_reads_a_version() {
        let dir = tempfile::tempdir().unwrap();
        let (end, _, _) =
            collect(&invocation(dir.path().join("nope"), dir.path()), Duration::from_secs(2), 1024, Cancel::never())
                .await;
        assert!(matches!(end, End::Unavailable(m) if m.contains("cannot start")));
        let version = script(dir.path(), "v", "echo 'tool 1.2.3'");
        assert_eq!(capture(&invocation(version, dir.path())).await.unwrap().trim(), "tool 1.2.3");
        let broken = script(dir.path(), "b", "echo bad >&2; exit 1");
        assert!(capture(&invocation(broken, dir.path())).await.unwrap_err().contains("bad"));
    }
}
