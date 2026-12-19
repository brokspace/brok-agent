//! `brok-agent`: the default Brokspace system shard.
//!
//! - tracks workspace changes incrementally through git and publishes
//!   `file:changed` (optionally after an LLM review, `review:result`);
//! - answers `agent:ask` with retrieval augmented generation over the local
//!   index, streaming `agent:ask.chunk` replies.
//!
//! It is launched by `brok run`; see the README for running it standalone.

mod agent_exec;
mod ask;
mod cli;
mod compaction;
mod context;
mod guardrails;
mod llm;
mod orchestrate;
mod pack;
#[cfg(test)]
mod pack_tests;
mod provider;
mod queue;
mod review;
mod runs;
mod sequence;
mod settings;
#[cfg(all(test, unix))]
mod test_script;
mod tracker;
mod watch;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use brok_sdk::prelude::*;
use tokio::time::MissedTickBehavior;
use tracing_subscriber::EnvFilter;

use crate::orchestrate::classifier::Service;
use crate::queue::{AskQueue, Pending};
use crate::review::Reviewer;
use crate::runs::{Action, RunCommand, RunError, RunReply, Runs};
use crate::settings::{AgentSettings, LlmConfig};
use crate::tracker::Tracker;
use crate::watch::{FsWatcher, Strategy};

const NAME: &str = "brok-agent";

/// The manifest compiled into the binary; `brok init` reads it through
/// `brok-agent --manifest` to install the agent as a builtin shard.
const MANIFEST: &str = include_str!("../shard.json");

#[tokio::main]
async fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--manifest") => {
            println!("{MANIFEST}");
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-V") => {
            println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(false)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")));
    // Under `brok run` every line is already timestamped by the supervisor.
    if std::env::var_os(brok_sdk::env::ENDPOINT).is_some() {
        subscriber.without_time().init();
    } else {
        subscriber.init();
    }

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let (client, mut inbox) =
        BrokClient::connect_from_env(NAME, env!("CARGO_PKG_VERSION")).await.context("cannot join the brok bus")?;
    let context = client.context().clone();
    let mut settings = AgentSettings::from_value(&context.settings)?;
    settings.packs_offered = offers_packs(std::env::var(brok_sdk::env::REQUESTS).ok().as_deref());
    let settings = Arc::new(settings);
    let members = settings.search_members && !context.members.is_empty();
    if members {
        tracing::info!(members = context.members.len(), "answers also draw on the Meta Workspace members");
    }
    let llm = Arc::new(LlmConfig::from_value(&context.llm)?);
    // Agent-execution providers (brok-agent#28): only from the user's own file, off unless enabled there.
    let exec = agent_exec::service::Service::from_config(
        agent_exec::service::config_dir().as_deref(),
        &context.workspace_root,
        context.members.iter().map(|m| (m.id.clone(), m.root.clone())).collect(),
    )
    .map(Arc::new);
    let mut patterns = vec![TopicPattern::new(topics::AGENT_ASK)?, TopicPattern::new(runs::AGENT_RUN)?];
    if exec.is_some() {
        for topic in agent_exec::service::topics() {
            patterns.push(TopicPattern::new(topic)?);
        }
    }
    client.subscribe(patterns).await?;

    cli::set_workspace(context.workspace_root.clone());
    let reviewer = Reviewer::new(&settings.review, &llm, context.workspace_root.clone()).unwrap_or_else(|e| {
        tracing::warn!("pre-indexation review disabled: {e:#}");
        None
    });
    let dirty = ask::Dirty::default();
    let classifier = load_classifier(&settings, &context.workspace_root);
    let tracking = tokio::spawn(track(
        client.clone(),
        context.workspace_root.clone(),
        None,
        Arc::clone(&settings),
        reviewer,
        Arc::clone(&dirty),
    ));
    // Members of a Meta Workspace that have a folder on this machine. Nothing is
    // written in them, and they get no review: only their changes are reported.
    let member_tracking: Vec<_> = if settings.watch_members {
        context
            .members
            .iter()
            .map(|member| {
                tracing::info!(member = %member.id, root = %member.root.display(), "watching a Meta Workspace member");
                tokio::spawn(track(
                    client.clone(),
                    member.root.clone(),
                    Some(member.id.clone()),
                    Arc::clone(&settings),
                    None,
                    ask::Dirty::default(),
                ))
            })
            .collect()
    } else {
        Vec::new()
    };
    let asks = AskQueue::default();
    let mut pending = Pending::default();
    let (run_events, mut run_events_rx) = tokio::sync::mpsc::unbounded_channel();
    let runs = Runs::new(settings.agents.max_concurrent, run_events);
    let forwarder = {
        let client = client.clone();
        tokio::spawn(async move {
            while let Some(event) = run_events_rx.recv().await {
                if let Err(e) = client.emit(&event).await {
                    tracing::warn!(error = %e, "cannot publish a run event");
                }
            }
        })
    };
    tracing::info!(max_concurrent = settings.agents.max_concurrent.max(1), "named runs ready");
    tracing::info!(workspace = %context.workspace_root.display(), "brok-agent ready");

    loop {
        tokio::select! {
            event = inbox.recv() => match event {
                None => {
                    tracing::info!("bus connection closed");
                    break;
                }
                Some(event) if event.is::<Shutdown>() => {
                    tracing::info!("shutdown requested");
                    break;
                }
                Some(event) if event.is::<AskRequest>() => {
                    // Neither branch waits here, so shutdown is handled even when full.
                    if let Some(ticket) = asks.admit() {
                        let request = event.id;
                        let work = ask::handle(client.clone(), event, Arc::clone(&settings), Arc::clone(&llm), members, Arc::clone(&dirty), Arc::clone(&classifier), None);
                        pending.track(request, tokio::spawn(ticket.run(work)).abort_handle());
                    } else {
                        tracing::warn!("too many questions at once; refusing one");
                        tokio::spawn(ask::refuse_busy(client.clone(), event));
                    }
                }
                Some(event) if event.is::<RunCommand>() => {
                    let reply = match event.decode::<RunCommand>() {
                        Ok(command) => command_reply(&runs, command, |id, ask, skills| {
                            let mut request = Event::from_payload(&ask)?;
                            // The answer's agent:ask.* replies carry the run id.
                            request.id = id;
                            // A shard that starts a run gets its own model.
                            request.source.clone_from(&event.source);
                            let (client, settings, llm, dirty, classifier) = (client.clone(), Arc::clone(&settings), Arc::clone(&llm), Arc::clone(&dirty), Arc::clone(&classifier));
                            Ok(move |control| async move {
                                if skills.is_empty() {
                                    ask::handle(client, request, settings, llm, members, dirty, classifier, Some(control)).await;
                                } else {
                                    ask::handle_sequence(client, request, skills, settings, llm, members, dirty, classifier, control).await;
                                }
                            })
                        }),
                        Err(e) => RunReply { error: Some(format!("malformed agent:run payload: {e}")), ..RunReply::default() },
                    };
                    // A stopped run's answer never ends on its own: end it with
                    // agent:ask.error so a client following the answer stream stops waiting.
                    let stopped = reply.run.as_ref().filter(|r| r.state == runs::RunState::Stopped).map(|r| r.id);
                    let client = client.clone();
                    tokio::spawn(async move {
                        if let Err(e) = client.reply(&event, &reply).await {
                            tracing::warn!(error = %e, "cannot deliver the run reply");
                        }
                        if let Some(id) = stopped {
                            ask::end_stopped(&client, id).await;
                        }
                    });
                }
                Some(event) if exec.is_some() && agent_exec::service::topics().contains(event.topic.as_str()) => {
                    let service = Arc::clone(exec.as_ref().expect("checked"));
                    tokio::spawn(agent_exec::service::handle(client.clone(), service, event));
                }
                Some(event) if event.is::<RequestCancelled>() => match event.decode::<RequestCancelled>() {
                    Ok(cancelled) if pending.cancel(cancelled.request) => {
                        tracing::info!("question stopped: whoever asked has left");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "malformed cancellation"),
                },
                Some(event) => tracing::debug!(topic = %event.topic, "ignoring event"),
            },
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    tracking.abort();
    forwarder.abort();
    member_tracking.iter().for_each(tokio::task::JoinHandle::abort);
    Ok(())
}

/// Whether the runtime's list of optional requests ([`brok_sdk::env::REQUESTS`])
/// has Context Packs. An older brok sets none.
fn offers_packs(requests: Option<&str>) -> bool {
    requests.is_some_and(|list| list.split(';').any(|topic| topic == topics::INDEX_PACK))
}

/// Answers one `agent:run` command. `answer` builds the work of a new run
/// from its id and question.
fn command_reply<F, W>(
    runs: &Runs,
    command: RunCommand,
    answer: impl FnOnce(uuid::Uuid, AskRequest, Vec<brok_sdk::payload::SkillInvocation>) -> anyhow::Result<W>,
) -> RunReply
where
    W: FnOnce(runs::Control) -> F,
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let need_id = || command.id.ok_or_else(|| RunError::BadRequest("this command needs the run `id`".into()));
    match command.action {
        Action::List => RunReply { runs: Some(runs.list()), ..RunReply::default() },
        Action::Start => {
            let started = (|| {
                let name = runs::valid_name(command.name.as_deref())?;
                let ask = command
                    .ask
                    .clone()
                    .ok_or_else(|| RunError::BadRequest("start needs the `ask` to answer".into()))?;
                guardrails::validate_prompt(&ask.prompt).map_err(|e| RunError::BadRequest(e.to_string()))?;
                sequence::check(&command.skills).map_err(RunError::BadRequest)?;
                if !command.skills.is_empty() && ask.skill.is_some() {
                    return Err(RunError::BadRequest("give either `skills` or `ask.skill`, not both".into()));
                }
                let id = uuid::Uuid::new_v4();
                let work =
                    answer(id, ask, command.skills.clone()).map_err(|e| RunError::BadRequest(format!("{e:#}")))?;
                runs.start_with_id(id, name, work)
            })();
            started.into()
        }
        action => need_id().and_then(|id| runs.act(id, action)).into(),
    }
}

/// Where the next scan comes from.
enum Trigger {
    /// A timer: the original behavior.
    Polling(tokio::time::Interval),
    /// File system events, with an optional safety scan on a timer.
    Events { watcher: Box<FsWatcher>, reconcile: Option<tokio::time::Interval> },
}

/// Loads the task classifier in the background, when it is asked for: until it
/// is ready, questions are routed without it.
fn load_classifier(settings: &AgentSettings, root: &std::path::Path) -> ask::Classifier {
    let classifier = ask::Classifier::default();
    let orchestration = &settings.orchestration;
    if orchestration.enabled && orchestration.classifier.enabled {
        let (slot, settings, root) = (Arc::clone(&classifier), orchestration.classifier.clone(), root.to_path_buf());
        tokio::spawn(async move {
            match tokio::task::spawn_blocking(move || Service::load(&settings, &root)).await {
                Ok(service) => {
                    match service.unavailable() {
                        Some(why) => tracing::warn!("the task classifier is not available: {why}"),
                        None => tracing::info!("task classifier ready"),
                    }
                    let _ = slot.set(service);
                }
                Err(e) => tracing::warn!("the task classifier could not be loaded: {e}"),
            }
        });
    }
    classifier
}

/// Starts watching, or says why the workspace is polled instead.
async fn start_trigger(root: &Path, settings: &AgentSettings) -> Trigger {
    let polling = || {
        let mut ticker = tokio::time::interval(Duration::from_secs(settings.watch_interval_secs.max(1)));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Trigger::Polling(ticker)
    };
    if settings.watch == Strategy::Polling {
        return polling();
    }
    let dir = root.to_path_buf();
    // Walking the tree is blocking work.
    match tokio::task::spawn_blocking(move || FsWatcher::start(&dir)).await {
        Ok(Ok(watcher)) => {
            tracing::info!(directories = watcher.watched_dirs(), "watching the workspace for changes");
            let reconcile = (settings.watch == Strategy::Auto && settings.reconcile_interval_secs > 0).then(|| {
                let every = Duration::from_secs(settings.reconcile_interval_secs.max(10));
                let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
                ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
                ticker
            });
            Trigger::Events { watcher: Box::new(watcher), reconcile }
        }
        Ok(Err(e)) => {
            tracing::warn!(
                "cannot watch the workspace ({e:#}); polling every {}s instead",
                settings.watch_interval_secs.max(1)
            );
            polling()
        }
        Err(e) => {
            tracing::warn!("cannot watch the workspace ({e}); polling instead");
            polling()
        }
    }
}

/// Detects, reviews and publishes changes until the connection closes.
///
/// The first scan runs at once. After that a scan runs when the file system
/// reports a change (debounced), when events were lost, and, in `auto` mode,
/// on a slow timer that catches anything the OS did not tell us. With
/// `watch: polling` it runs on a timer, as before.
async fn track(
    client: BrokClient,
    root: PathBuf,
    member: Option<String>,
    settings: Arc<AgentSettings>,
    reviewer: Option<Reviewer>,
    dirty: ask::Dirty,
) {
    let mut tracker = Tracker::new(root.clone());
    let mut trigger = start_trigger(&root, &settings).await;
    let debounce = Duration::from_millis(settings.debounce_ms.max(50));
    let max_wait = (debounce * 10).max(Duration::from_secs(2));
    let mut last_error: Option<String> = None;
    let mut first = true;
    loop {
        if !first {
            match &mut trigger {
                Trigger::Polling(ticker) => {
                    ticker.tick().await;
                }
                Trigger::Events { watcher, reconcile } => {
                    let reconcile_tick = async {
                        match reconcile {
                            Some(ticker) => {
                                ticker.tick().await;
                            }
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        batch = watcher.next_batch(debounce, max_wait) => match batch {
                            Some(batch) => {
                                if batch.rediscover || batch.overflow {
                                    tracker.invalidate_repositories();
                                }
                                if batch.overflow {
                                    tracing::debug!("file system events were lost; scanning everything");
                                }
                            }
                            None => {
                                tracing::warn!("the file watcher stopped; polling instead");
                                let mut ticker = tokio::time::interval(Duration::from_secs(settings.watch_interval_secs.max(1)));
                                ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
                                trigger = Trigger::Polling(ticker);
                                continue;
                            }
                        },
                        () = reconcile_tick => tracing::debug!("reconciliation scan"),
                    }
                }
            }
        }
        first = false;
        let mut change = match tracker.poll().await {
            Ok(change) => {
                last_error = None;
                change
            }
            Err(e) => {
                let message = format!("{e:#}");
                if last_error.as_ref() != Some(&message) {
                    tracing::warn!("change tracking unavailable: {message}");
                    last_error = Some(message);
                }
                continue;
            }
        };
        *dirty.write().unwrap_or_else(std::sync::PoisonError::into_inner) = tracker.dirty();
        // New repositories need their git metadata watched.
        if let Trigger::Events { watcher, .. } = &mut trigger
            && let Err(e) = watcher.sync_repositories(tracker.repositories())
        {
            tracing::warn!("cannot watch git metadata ({e:#}); polling instead");
            let mut ticker = tokio::time::interval(Duration::from_secs(settings.watch_interval_secs.max(1)));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            trigger = Trigger::Polling(ticker);
        }
        if change.changed.is_empty() && change.deleted.is_empty() {
            continue;
        }
        if let Some(reviewer) = &reviewer {
            reviewer.review_all(&client, &change.changed).await;
        }
        change.member.clone_from(&member);
        tracing::info!(
            changed = change.changed.len(),
            deleted = change.deleted.len(),
            member = member.as_deref(),
            "workspace changed"
        );
        if let Err(e) = client.emit(&change).await {
            tracing::warn!(error = %e, "cannot publish file:changed");
            if matches!(e, ClientError::Closed) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use brok_sdk::ShardManifest;

    use super::*;

    #[tokio::test]
    async fn run_commands_are_answered() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let runs = Runs::new(1, tx);
        let command = |action, name: Option<&str>, prompt: Option<&str>| RunCommand {
            action,
            id: None,
            name: name.map(str::to_owned),
            ask: prompt.map(|p| serde_json::from_value(serde_json::json!({ "prompt": p })).unwrap()),
            skills: Vec::new(),
        };
        let work = |_, _, _| Ok(|_: runs::Control| async {});
        let reply = command_reply(&runs, command(Action::Start, Some("docs"), Some("what is brok?")), work);
        let run = reply.run.expect("started");
        assert_eq!(run.name, "docs");
        assert!(command_reply(&runs, command(Action::Start, None, Some("q")), work).error.is_some());
        assert!(command_reply(&runs, command(Action::Start, Some("n"), None), work).error.is_some());
        assert!(command_reply(&runs, command(Action::Start, Some("n"), Some("  ")), work).error.is_some());
        assert!(command_reply(&runs, command(Action::Stop, None, None), work).error.unwrap().contains("`id`"));
        let skill = |name: &str| brok_sdk::payload::SkillInvocation { name: name.into(), instructions: "do it".into() };
        let mut too_many = command(Action::Start, Some("n"), Some("q"));
        too_many.skills = vec![skill("a"); sequence::MAX_SKILLS + 1];
        assert!(command_reply(&runs, too_many, work).error.unwrap().contains("at most"));
        let mut both = command(Action::Start, Some("n"), Some("q"));
        both.skills = vec![skill("a")];
        both.ask.as_mut().unwrap().skill = Some(skill("b"));
        assert!(command_reply(&runs, both, work).error.unwrap().contains("not both"));
        let listed = command_reply(&runs, command(Action::List, None, None), work).runs.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, run.id);
    }

    #[test]
    fn packs_are_asked_for_only_when_brok_offers_them() {
        assert!(offers_packs(Some("index:pack")) && offers_packs(Some("a:b;index:pack")));
        assert!(!offers_packs(None) && !offers_packs(Some("")) && !offers_packs(Some("index:packs")));
    }

    #[test]
    fn shard_manifest_is_valid() {
        let manifest = ShardManifest::from_json(super::MANIFEST).unwrap();
        assert_eq!(manifest.name, super::NAME);
        assert_eq!(manifest.version.to_string(), env!("CARGO_PKG_VERSION"));
        assert!(manifest.permissions.process.iter().any(|p| p == "git"));
        let pack = Topic::new(topics::INDEX_PACK).unwrap();
        assert!(manifest.publishes_to.iter().any(|pattern| pattern.matches(&pack)));
    }
}
