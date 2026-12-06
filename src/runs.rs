//! Named Brok Agent runs: a question started under a name over `agent:run`,
//! which can be listed, paused between steps, resumed and stopped. At most
//! `agents.max_concurrent` work at once; more wait in a bounded queue. A run
//! paused between steps gives its place back and queues again when resumed.
//!
//! Events are published while the run table is locked, so they reach the bus
//! in the order the changes happened.
//!
//! Every change is published on `agent:run.event` as a `run` or `step` event
//! (the step shape is the one of brok#152), so clients can follow runs live.
//! A run answers like `agent:ask` and has the same caps (ADR 0022): it is one
//! bounded question, never an open-ended loop, and it grants no permission.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use brok_sdk::payload::{AskRequest, Payload, SkillInvocation};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::AbortHandle;
use uuid::Uuid;

/// Commands: start, list, stop, pause and resume ([`RunCommand`]).
pub const AGENT_RUN: &str = "agent:run";
/// The answer to a command ([`RunReply`]).
pub const AGENT_RUN_RESULT: &str = "agent:run.result";
/// Run and step events ([`RunEvent`]).
pub const AGENT_RUN_EVENT: &str = "agent:run.event";

/// Runs that may wait for a place, paused ones included; one more is refused.
pub const MAX_QUEUED: usize = 64;
/// Ended runs kept for `list`; the oldest are forgotten first.
pub const MAX_ENDED: usize = 50;
/// Longest run name, in characters.
pub const MAX_NAME_CHARS: usize = 80;

/// Where a run is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Waiting for a place.
    Queued,
    /// Working.
    Running,
    /// Waits before its next step until resumed.
    Paused,
    /// Answered.
    Done,
    /// Ended with an error.
    Failed,
    /// Stopped on request.
    Stopped,
}

impl RunState {
    /// Whether the run has ended for good.
    pub fn is_ended(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }
}

/// What a client asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Starts a named run.
    Start,
    /// Lists the runs, newest first.
    List,
    /// Stops a run.
    Stop,
    /// Pauses a run before its next step.
    Pause,
    /// Continues a paused run.
    Resume,
}

/// Why a command cannot change a run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    /// No run with that id is known.
    #[error("no run with id {0}")]
    Unknown(Uuid),
    /// The run is in a state the action does not apply to.
    #[error("cannot {action} a run that is {state}")]
    Invalid {
        /// The action asked for.
        action: &'static str,
        /// The state the run is in.
        state: &'static str,
    },
    /// The queue is full.
    #[error("too many runs are waiting ({MAX_QUEUED}); try again when one ends")]
    Busy,
    /// The command is missing something or is malformed.
    #[error("{0}")]
    BadRequest(String),
}

fn state_name(state: RunState) -> &'static str {
    match state {
        RunState::Queued => "queued",
        RunState::Running => "running",
        RunState::Paused => "paused",
        RunState::Done => "done",
        RunState::Failed => "failed",
        RunState::Stopped => "stopped",
    }
}

/// The state after `action`. `admitted` says whether the run already holds a
/// place, which decides whether a resumed run is running or queued again.
pub fn transition(state: RunState, action: Action, admitted: bool) -> Result<RunState, RunError> {
    let invalid = |action| Err(RunError::Invalid { action, state: state_name(state) });
    match (action, state) {
        (Action::Pause, RunState::Queued | RunState::Running) => Ok(RunState::Paused),
        (Action::Pause, _) => invalid("pause"),
        (Action::Resume, RunState::Paused) => Ok(if admitted { RunState::Running } else { RunState::Queued }),
        (Action::Resume, _) => invalid("resume"),
        (Action::Stop, s) if !s.is_ended() => Ok(RunState::Stopped),
        (Action::Stop, _) => invalid("stop"),
        (Action::Start | Action::List, _) => invalid("apply this command to"),
    }
}

/// A run as `list` and events show it. Field names are stable: clients
/// depend on them (see the README).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInfo {
    /// Run id; also the correlation id of its `agent:ask.*` replies.
    pub id: Uuid,
    /// The name the user gave.
    pub name: String,
    /// Where the run is.
    pub state: RunState,
    /// When the run was asked for, in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
    /// When it first got a place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// When it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    /// The step it is on (or ended on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<StepEvent>,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a step does, as in brok#152.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    /// Reads from the workspace or its index.
    Read,
    /// Talks to a model or another service.
    Network,
    /// Changes something (no step does today).
    Write,
}

/// Where a step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    /// Working.
    Running,
    /// Finished.
    Done,
    /// Failed or cut short.
    Failed,
}

/// One stage of a run, with the shape of brok#152's `step` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepEvent {
    /// Stable id within the run, for example `search` or `model`.
    pub id: String,
    /// What it does.
    pub kind: StepKind,
    /// Short human label.
    pub label: String,
    /// The Quick Skill the step follows, in a skill sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    /// Where it is.
    pub state: StepState,
    /// How long it took, once it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// What happened to a run, as in brok#152 (plus `queued`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunChange {
    /// Waiting for a place.
    Queued,
    /// Got a place and works.
    Started,
    /// Paused.
    Paused,
    /// Resumed.
    Resumed,
    /// Answered.
    Finished,
    /// Ended with an error.
    Failed,
    /// Stopped on request.
    Stopped,
}

/// Published on `agent:run.event`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunEvent {
    /// The run changed state.
    Run {
        /// What happened.
        event: RunChange,
        /// The run after the change.
        run: RunInfo,
    },
    /// A step started or ended.
    Step {
        /// The run it belongs to.
        run_id: Uuid,
        /// The step.
        #[serde(flatten)]
        step: StepEvent,
    },
}

impl Payload for RunEvent {
    const TOPIC: &'static str = AGENT_RUN_EVENT;
}

/// A command sent on `agent:run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunCommand {
    /// What to do.
    pub action: Action,
    /// The run to act on (stop, pause, resume).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    /// The name of a new run (start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The question a new run answers (start), as for `agent:ask`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<AskRequest>,
    /// Quick Skills to follow in order, one step each (start). Empty: the
    /// run answers `ask` once, with `search` and `model` steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillInvocation>,
}

impl Payload for RunCommand {
    const TOPIC: &'static str = AGENT_RUN;
}

/// The reply to a [`RunCommand`]: the run acted on, the list, or an error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReply {
    /// The run started or changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunInfo>,
    /// Every known run, newest first (list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs: Option<Vec<RunInfo>>,
    /// Why the command was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Payload for RunReply {
    const TOPIC: &'static str = AGENT_RUN_RESULT;
}

impl From<Result<RunInfo, RunError>> for RunReply {
    fn from(result: Result<RunInfo, RunError>) -> Self {
        match result {
            Ok(run) => Self { run: Some(run), ..Self::default() },
            Err(e) => Self { error: Some(e.to_string()), ..Self::default() },
        }
    }
}

/// Checks a run name: trimmed, not empty, not too long, no control characters.
pub fn valid_name(name: Option<&str>) -> Result<String, RunError> {
    let name = name.map(str::trim).unwrap_or_default();
    if name.is_empty() {
        return Err(RunError::BadRequest("a run needs a name".into()));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(RunError::BadRequest(format!("a run name has at most {MAX_NAME_CHARS} characters")));
    }
    if name.chars().any(char::is_control) {
        return Err(RunError::BadRequest("a run name cannot contain control characters".into()));
    }
    Ok(name.to_owned())
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct Entry {
    info: RunInfo,
    paused: watch::Sender<bool>,
    task: Option<AbortHandle>,
    admitted: bool,
    /// The place the run holds while admitted.
    place: Option<OwnedSemaphorePermit>,
    step_started: Option<Instant>,
    /// Order of creation, for listing newest first.
    seq: u64,
}

#[derive(Default)]
struct Table {
    entries: HashMap<Uuid, Entry>,
    next_seq: u64,
}

impl Table {
    fn forget_old(&mut self) {
        let mut ended: Vec<_> =
            self.entries.iter().filter(|(_, e)| e.info.state.is_ended()).map(|(id, e)| (e.seq, *id)).collect();
        if ended.len() > MAX_ENDED {
            ended.sort_unstable();
            for (_, id) in &ended[..ended.len() - MAX_ENDED] {
                self.entries.remove(id);
            }
        }
    }
}

/// Every run this agent knows, and the places they share.
#[derive(Clone)]
pub struct Runs {
    table: Arc<Mutex<Table>>,
    places: Arc<Semaphore>,
    events: mpsc::UnboundedSender<RunEvent>,
}

impl Runs {
    /// Runs with `max_concurrent` places (0 is read as 1); events go to `events`.
    pub fn new(max_concurrent: usize, events: mpsc::UnboundedSender<RunEvent>) -> Self {
        Self { table: Arc::default(), places: Arc::new(Semaphore::new(max_concurrent.max(1))), events }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, event: RunEvent) {
        // The receiver only goes away at shutdown.
        let _ = self.events.send(event);
    }

    fn changed(&self, change: RunChange, run: RunInfo) -> RunInfo {
        self.publish(RunEvent::Run { event: change, run: run.clone() });
        run
    }

    /// Every run, newest first.
    pub fn list(&self) -> Vec<RunInfo> {
        let table = self.lock();
        let mut entries: Vec<_> = table.entries.values().collect();
        entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.seq));
        entries.into_iter().map(|e| e.info.clone()).collect()
    }

    /// Registers a queued run named `name` and spawns `work` for it once it
    /// has a place. `work` gets the run's [`Control`].
    #[cfg(test)]
    pub fn start<F, W>(&self, name: String, work: W) -> Result<RunInfo, RunError>
    where
        W: FnOnce(Control) -> F,
        F: Future<Output = ()> + Send + 'static,
    {
        self.start_with_id(Uuid::new_v4(), name, work)
    }

    /// [`Runs::start`] with an id chosen by the caller.
    pub fn start_with_id<F, W>(&self, id: Uuid, name: String, work: W) -> Result<RunInfo, RunError>
    where
        W: FnOnce(Control) -> F,
        F: Future<Output = ()> + Send + 'static,
    {
        let (paused, mut paused_rx) = watch::channel(false);
        let info = {
            let mut table = self.lock();
            let waiting = table.entries.values().filter(|e| !e.info.state.is_ended() && !e.admitted).count();
            if waiting >= MAX_QUEUED {
                return Err(RunError::Busy);
            }
            let info = RunInfo {
                id,
                name,
                state: RunState::Queued,
                created_at_ms: now_ms(),
                started_at_ms: None,
                ended_at_ms: None,
                step: None,
                error: None,
            };
            let seq = table.next_seq;
            table.next_seq += 1;
            table.entries.insert(
                id,
                Entry { info: info.clone(), paused, task: None, admitted: false, place: None, step_started: None, seq },
            );
            table.forget_old();
            // Published before the task exists, so `queued` always comes first.
            self.changed(RunChange::Queued, info)
        };
        let control = Control { id, runs: self.clone(), paused: paused_rx.clone() };
        let work = work(control.clone());
        let runs = self.clone();
        let task = tokio::spawn(async move {
            // Gives the place back however the task ends, even on a panic.
            let _release = Release(runs.clone(), id);
            if !runs.take_place(id, &mut paused_rx).await {
                return;
            }
            work.await;
            control.finish(Ok(())).await;
        });
        let mut table = self.lock();
        match table.entries.get_mut(&id) {
            // Stopped before the task was recorded.
            Some(entry) if entry.info.state == RunState::Stopped => task.abort(),
            Some(entry) => entry.task = Some(task.abort_handle()),
            None => task.abort(),
        }
        drop(table);
        Ok(info)
    }

    /// Waits until `id` is not paused and gets a place, then marks it running.
    /// `false` when the run ended meanwhile.
    async fn take_place(&self, id: Uuid, paused: &mut watch::Receiver<bool>) -> bool {
        loop {
            // A paused run does not take a place until it is resumed.
            let _ = paused.wait_for(|p| !p).await;
            let place = Arc::clone(&self.places).acquire_owned().await.expect("the run places are never closed");
            let mut table = self.lock();
            let Some(entry) = table.entries.get_mut(&id) else { return false };
            match entry.info.state {
                RunState::Queued => {
                    entry.admitted = true;
                    entry.place = Some(place);
                    entry.info.state = RunState::Running;
                    entry.info.started_at_ms.get_or_insert_with(now_ms);
                    self.changed(RunChange::Started, entry.info.clone());
                    return true;
                }
                // Paused again while waiting: give the place back and wait.
                RunState::Paused => {}
                _ => return false,
            }
        }
    }

    /// Applies stop, pause or resume to `id`.
    pub fn act(&self, id: Uuid, action: Action) -> Result<RunInfo, RunError> {
        let mut table = self.lock();
        {
            let entry = table.entries.get_mut(&id).ok_or(RunError::Unknown(id))?;
            let next = transition(entry.info.state, action, entry.admitted)?;
            entry.info.state = next;
            let mut step = None;
            let change = match action {
                Action::Pause => {
                    entry.paused.send_replace(true);
                    RunChange::Paused
                }
                Action::Resume => {
                    // A run held after a failed step continues with its next one,
                    // so its error no longer applies. For a plain pause `error`
                    // is already None and clearing it changes nothing.
                    entry.info.error = None;
                    entry.paused.send_replace(false);
                    RunChange::Resumed
                }
                _ => {
                    if let Some(task) = entry.task.take() {
                        task.abort();
                    }
                    entry.place = None;
                    entry.admitted = false;
                    entry.info.ended_at_ms = Some(now_ms());
                    step = end_step(entry, StepState::Failed);
                    RunChange::Stopped
                }
            };
            if let Some(step) = step {
                self.publish(RunEvent::Step { run_id: id, step });
            }
            Ok(self.changed(change, entry.info.clone()))
        }
    }
}

/// Frees the place of a run whose task ended, however it ended.
struct Release(Runs, Uuid);

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(entry) = self.0.lock().entries.get_mut(&self.1) {
            entry.place = None;
            entry.admitted = false;
        }
    }
}

/// Ends the current step of `entry`, if one is running.
fn end_step(entry: &mut Entry, state: StepState) -> Option<StepEvent> {
    let step = entry.info.step.as_mut().filter(|s| s.state == StepState::Running)?;
    step.state = state;
    step.duration_ms = entry.step_started.take().map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX));
    Some(step.clone())
}

/// A run's handle inside its work: report steps, honour pauses, finish.
#[derive(Clone)]
pub struct Control {
    id: Uuid,
    runs: Runs,
    paused: watch::Receiver<bool>,
}

impl Control {
    /// Ends the previous step, waits while the run is paused, then starts the
    /// step `id`. This is where a pause takes effect: a paused run gives its
    /// place back here and queues for one again once resumed.
    ///
    /// `label` is an English fallback for display; clients translate by `id`.
    pub async fn step(&self, id: &str, kind: StepKind, label: &str) {
        self.begin(id, kind, label, None).await;
    }

    /// [`Control::step`] for a step that follows the Quick Skill `skill`.
    pub async fn skill_step(&self, id: &str, skill: &str) {
        self.begin(id, StepKind::Network, &format!("Quick Skill {skill}"), Some(skill)).await;
    }

    /// Fails the current step and pauses the run with `error`, giving its
    /// place back. `true` once the user resumes it; `false` when it ended.
    pub async fn hold_after_failure(&self, error: String) -> bool {
        let held = self.update(|entry| {
            if entry.info.state.is_ended() {
                return false;
            }
            if let Some(step) = end_step(entry, StepState::Failed) {
                self.runs.publish(RunEvent::Step { run_id: self.id, step });
            }
            entry.info.state = RunState::Paused;
            entry.info.error = Some(error);
            entry.paused.send_replace(true);
            entry.place = None;
            entry.admitted = false;
            self.runs.changed(RunChange::Paused, entry.info.clone());
            true
        });
        let mut paused = self.paused.clone();
        held == Some(true) && self.runs.take_place(self.id, &mut paused).await
    }

    async fn begin(&self, id: &str, kind: StepKind, label: &str, skill: Option<&str>) {
        let released = self.update(|entry| {
            if let Some(step) = end_step(entry, StepState::Done) {
                self.runs.publish(RunEvent::Step { run_id: self.id, step });
            }
            if entry.info.state == RunState::Paused && entry.admitted {
                entry.place = None;
                entry.admitted = false;
                return true;
            }
            false
        });
        let mut paused = self.paused.clone();
        if released == Some(true) && !self.runs.take_place(self.id, &mut paused).await {
            return;
        }
        let step = StepEvent {
            id: id.to_owned(),
            kind,
            label: label.to_owned(),
            skill: skill.map(str::to_owned),
            state: StepState::Running,
            duration_ms: None,
        };
        self.update(|entry| {
            if !entry.info.state.is_ended() {
                entry.info.step = Some(step.clone());
                entry.step_started = Some(Instant::now());
                self.runs.publish(RunEvent::Step { run_id: self.id, step });
            }
        });
    }

    /// Ends the run as done, or failed with `error`. A run that already ended
    /// (stopped, or finished by its work) keeps its state.
    pub async fn finish(&self, outcome: Result<(), String>) {
        self.update(|entry| {
            if entry.info.state.is_ended() {
                return;
            }
            let ok = outcome.is_ok();
            let step = end_step(entry, if ok { StepState::Done } else { StepState::Failed });
            entry.info.state = if ok { RunState::Done } else { RunState::Failed };
            entry.info.error = outcome.clone().err();
            entry.info.ended_at_ms = Some(now_ms());
            entry.task = None;
            entry.place = None;
            entry.admitted = false;
            if let Some(step) = step {
                self.runs.publish(RunEvent::Step { run_id: self.id, step });
            }
            self.runs.changed(if ok { RunChange::Finished } else { RunChange::Failed }, entry.info.clone());
        });
        self.runs.lock().forget_old();
    }

    fn update<T>(&self, f: impl FnOnce(&mut Entry) -> T) -> Option<T> {
        self.runs.lock().entries.get_mut(&self.id).map(f)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::*;

    fn runs(max: usize) -> (Runs, mpsc::UnboundedReceiver<RunEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Runs::new(max, tx), rx)
    }

    fn state(runs: &Runs, id: Uuid) -> RunState {
        runs.list().into_iter().find(|r| r.id == id).unwrap().state
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn transitions() {
        use Action::*;
        use RunState::*;
        assert_eq!(transition(Queued, Pause, false), Ok(Paused));
        assert_eq!(transition(Running, Pause, true), Ok(Paused));
        assert_eq!(transition(Paused, Resume, true), Ok(Running));
        assert_eq!(transition(Paused, Resume, false), Ok(Queued));
        for s in [Queued, Running, Paused] {
            assert_eq!(transition(s, Stop, false), Ok(Stopped));
        }
        for s in [Done, Failed, Stopped] {
            assert!(transition(s, Stop, true).is_err());
            assert!(transition(s, Pause, true).is_err());
            assert!(transition(s, Resume, true).is_err());
        }
        assert!(transition(Running, Resume, true).is_err());
        assert!(transition(Paused, Pause, true).is_err());
        assert!(transition(Running, Start, true).is_err());
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(valid_name(Some("  nightly docs ")).unwrap(), "nightly docs");
        assert!(valid_name(None).is_err());
        assert!(valid_name(Some("   ")).is_err());
        assert!(valid_name(Some(&"x".repeat(MAX_NAME_CHARS + 1))).is_err());
        assert!(valid_name(Some("a\nb")).is_err());
    }

    #[test]
    fn the_wire_shape_is_stable() {
        let id = Uuid::nil();
        let run = RunInfo {
            id,
            name: "docs".into(),
            state: RunState::Running,
            created_at_ms: 1,
            started_at_ms: Some(2),
            ended_at_ms: None,
            step: Some(StepEvent {
                id: "search".into(),
                kind: StepKind::Read,
                label: "Search".into(),
                skill: None,
                state: StepState::Running,
                duration_ms: None,
            }),
            error: None,
        };
        let event = serde_json::to_value(RunEvent::Run { event: RunChange::Started, run }).unwrap();
        assert_eq!(
            event,
            serde_json::json!({"type": "run", "event": "started", "run": {
                "id": id, "name": "docs", "state": "running", "created_at_ms": 1, "started_at_ms": 2,
                "step": {"id": "search", "kind": "read", "label": "Search", "state": "running"}}})
        );
        let step = RunEvent::Step {
            run_id: id,
            step: StepEvent {
                id: "model".into(),
                kind: StepKind::Network,
                label: "Ask local".into(),
                skill: None,
                state: StepState::Done,
                duration_ms: Some(5),
            },
        };
        assert_eq!(
            serde_json::to_value(step).unwrap(),
            serde_json::json!({"type": "step", "run_id": id, "id": "model", "kind": "network",
                "label": "Ask local", "state": "done", "duration_ms": 5})
        );
        let command: RunCommand =
            serde_json::from_value(serde_json::json!({"action": "start", "name": "n", "ask": {"prompt": "hi"}}))
                .unwrap();
        assert_eq!(command.action, Action::Start);
    }

    #[tokio::test]
    async fn the_limit_queues_extra_runs() {
        let (runs, _events) = runs(2);
        let release = Arc::new(Notify::new());
        let ids: Vec<_> = (0..3)
            .map(|i| {
                let release = Arc::clone(&release);
                runs.start(format!("r{i}"), move |_| async move { release.notified().await }).unwrap().id
            })
            .collect();
        settle().await;
        let states: Vec<_> = ids.iter().map(|id| state(&runs, *id)).collect();
        assert_eq!(states.iter().filter(|s| **s == RunState::Running).count(), 2);
        assert_eq!(states.iter().filter(|s| **s == RunState::Queued).count(), 1);
        release.notify_waiters();
        settle().await;
        release.notify_waiters();
        settle().await;
        assert!(ids.iter().all(|id| state(&runs, *id) == RunState::Done));
        assert_eq!(runs.list()[0].id, ids[2], "newest first");
    }

    #[tokio::test]
    async fn pause_waits_between_steps_and_resume_continues() {
        let (runs, mut events) = runs(1);
        let gate = Arc::new(Notify::new());
        let reached = Arc::new(Notify::new());
        let (g, r) = (Arc::clone(&gate), Arc::clone(&reached));
        let id = runs
            .start("steps".into(), move |control| async move {
                control.step("search", StepKind::Read, "Search").await;
                g.notified().await;
                control.step("model", StepKind::Network, "Model").await;
                r.notify_one();
            })
            .unwrap()
            .id;
        settle().await;
        assert_eq!(runs.act(id, Action::Pause).unwrap().state, RunState::Paused);
        gate.notify_one();
        settle().await;
        let run = runs.list().remove(0);
        assert_eq!(run.state, RunState::Paused);
        assert_eq!(run.step.unwrap().state, StepState::Done, "the first step ended, the next waits");

        // The paused run gave its place back, so it queues again.
        assert_eq!(runs.act(id, Action::Resume).unwrap().state, RunState::Queued);
        tokio::time::timeout(Duration::from_secs(5), reached.notified()).await.unwrap();
        settle().await;
        assert_eq!(state(&runs, id), RunState::Done);

        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            seen.push(match event {
                RunEvent::Run { event, .. } => format!("{event:?}"),
                RunEvent::Step { step, .. } => format!("{}:{:?}", step.id, step.state),
            });
        }
        assert_eq!(
            seen,
            [
                "Queued",
                "Started",
                "search:Running",
                "Paused",
                "search:Done",
                "Resumed",
                "Started",
                "model:Running",
                "model:Done",
                "Finished"
            ]
        );
    }

    fn names(events: &mut mpsc::UnboundedReceiver<RunEvent>) -> Vec<String> {
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            seen.push(match event {
                RunEvent::Run { event, run } => format!("{}:{event:?}", run.name),
                RunEvent::Step { step, .. } => format!("{}:{:?}", step.id, step.state),
            });
        }
        seen
    }

    #[tokio::test]
    async fn a_run_paused_between_steps_lets_a_queued_run_work() {
        let (runs, mut events) = runs(1);
        let gate = Arc::new(Notify::new());
        let g = Arc::clone(&gate);
        let first = runs
            .start("a".into(), move |control| async move {
                control.step("search", StepKind::Read, "Search").await;
                g.notified().await;
                control.step("model", StepKind::Network, "Model").await;
            })
            .unwrap()
            .id;
        let second = runs.start("b".into(), |_| async {}).unwrap().id;
        settle().await;
        assert_eq!(state(&runs, second), RunState::Queued);
        runs.act(first, Action::Pause).unwrap();
        gate.notify_one();
        settle().await;
        assert_eq!(state(&runs, second), RunState::Done, "the paused run gave its place back");
        assert_eq!(state(&runs, first), RunState::Paused);
        runs.act(first, Action::Resume).unwrap();
        settle().await;
        assert_eq!(state(&runs, first), RunState::Done);
        assert_eq!(
            names(&mut events),
            [
                "a:Queued",
                "b:Queued",
                "a:Started",
                "search:Running",
                "a:Paused",
                "search:Done",
                "b:Started",
                "b:Finished",
                "a:Resumed",
                "a:Started",
                "model:Running",
                "model:Done",
                "a:Finished"
            ]
        );
    }

    #[tokio::test]
    async fn stopping_mid_step_fails_the_step_and_frees_the_place() {
        let (runs, mut events) = runs(1);
        let id = runs
            .start("a".into(), |control| async move {
                control.step("model", StepKind::Network, "Model").await;
                std::future::pending::<()>().await;
            })
            .unwrap()
            .id;
        let next = runs.start("b".into(), |_| async {}).unwrap().id;
        settle().await;
        assert_eq!(runs.act(id, Action::Stop).unwrap().state, RunState::Stopped);
        settle().await;
        assert_eq!(state(&runs, next), RunState::Done);
        let seen = names(&mut events);
        let at = |name: &str| seen.iter().position(|s| s == name).unwrap();
        assert!(at("model:Failed") < at("a:Stopped"));
        assert!(at("a:Stopped") < at("b:Started"));
    }

    #[tokio::test]
    async fn stop_racing_with_admission_never_runs_the_work() {
        let (runs, _events) = runs(1);
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r = Arc::clone(&ran);
        let id = runs
            .start("a".into(), move |_| async move { r.store(true, std::sync::atomic::Ordering::SeqCst) })
            .unwrap()
            .id;
        // Stopped before its task was polled.
        runs.act(id, Action::Stop).unwrap();
        settle().await;
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(state(&runs, id), RunState::Stopped);
        runs.start("b".into(), |_| async {}).unwrap();
        settle().await;
        assert_eq!(runs.list()[0].state, RunState::Done, "the place is free");
    }

    #[tokio::test]
    async fn stop_ends_a_run_and_frees_its_place() {
        let (runs, _events) = runs(1);
        let first = runs.start("a".into(), |_| std::future::pending()).unwrap().id;
        let second = runs.start("b".into(), |_| async {}).unwrap().id;
        settle().await;
        assert_eq!(state(&runs, second), RunState::Queued);
        assert_eq!(runs.act(first, Action::Stop).unwrap().state, RunState::Stopped);
        settle().await;
        assert_eq!(state(&runs, first), RunState::Stopped);
        assert_eq!(state(&runs, second), RunState::Done);
        assert!(runs.act(first, Action::Stop).is_err(), "already stopped");
        let unknown = Uuid::new_v4();
        assert_eq!(runs.act(unknown, Action::Stop), Err(RunError::Unknown(unknown)));
    }

    #[tokio::test]
    async fn a_paused_queued_run_takes_no_place_and_failures_are_reported() {
        let (runs, _events) = runs(1);
        let held = runs.start("a".into(), |_| std::future::pending()).unwrap().id;
        let waiting = runs.start("b".into(), |c| async move { c.finish(Err("model down".into())).await }).unwrap().id;
        runs.act(waiting, Action::Pause).unwrap();
        runs.act(held, Action::Stop).unwrap();
        settle().await;
        assert_eq!(state(&runs, waiting), RunState::Paused);
        assert_eq!(runs.act(waiting, Action::Resume).unwrap().state, RunState::Queued);
        settle().await;
        let run = runs.list().into_iter().find(|r| r.id == waiting).unwrap();
        assert_eq!(run.state, RunState::Failed);
        assert_eq!(run.error.as_deref(), Some("model down"));
    }

    #[tokio::test]
    async fn the_queue_is_bounded_and_old_runs_are_forgotten() {
        let (runs, _events) = runs(1);
        runs.start("busy".into(), |_| std::future::pending()).unwrap();
        settle().await;
        for i in 0..MAX_QUEUED {
            runs.start(format!("q{i}"), |_| std::future::pending()).unwrap();
        }
        assert_eq!(runs.start("one too many".into(), |_| async {}).unwrap_err(), RunError::Busy);

        let (runs, _events) = super::tests::runs(4);
        for i in 0..MAX_ENDED + 10 {
            runs.start(format!("d{i}"), |_| async {}).unwrap();
            settle().await;
        }
        assert_eq!(runs.list().len(), MAX_ENDED);
    }
}
