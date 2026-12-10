//! The normalized events of a run and the result built from them.
//!
//! Every provider speaks its own format; adapters turn it into [`Event`]s and
//! the [`Recorder`] turns the events and how the process ended into a
//! [`TaskResult`]. The recorder is where "no success the provider did not
//! confirm" is decided, in one place.

use std::time::Instant;

use super::policy::{Authorized, Gate};
use super::{Mode, ToolClass};
use crate::guardrails::redact_secrets;

/// Longest text kept from a step, a summary, a tool target or a reason.
const MAX_TEXT: usize = 4000;
const MAX_TARGET: usize = 240;
/// Tool calls listed in a result; the rest are only counted.
const MAX_TOOL_CALLS: usize = 100;

/// How far a tool call got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Started,
    Done,
    Failed,
    /// The agent's own permission system refused it.
    Denied,
}

/// Tokens and cost as the provider reported them. A field the provider did
/// not report is `None`, never a guess.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

impl Usage {
    /// Input plus output, when the provider reported at least one.
    pub fn total_tokens(&self) -> Option<u64> {
        match (self.input_tokens, self.output_tokens) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        }
    }
}

/// One thing that happened during a run.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The agent began; `session` is its id of the conversation.
    Started {
        session: Option<String>,
    },
    /// A message of the agent while it works.
    Step {
        text: String,
    },
    ToolCall {
        class: ToolClass,
        tool: String,
        target: Option<String>,
        outcome: Outcome,
    },
    /// The agent needed an action it was not allowed and did not take it.
    ApprovalNeeded {
        gate: Gate,
        detail: String,
    },
    Usage(Usage),
    /// The provider says the task is done, with its final message.
    Completed {
        summary: String,
    },
    /// The provider says the task failed.
    Failed {
        reason: String,
    },
}

/// How a run ended, as far as Brokspace can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The provider confirmed the task was done and the process exited cleanly.
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    /// The agent stopped for an approval it did not have.
    NeedsApproval,
    /// The process exited cleanly but never said it finished. It may be done;
    /// nothing says so.
    Unconfirmed,
    /// The agent could not be started.
    Unavailable,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
            Status::TimedOut => "timed_out",
            Status::NeedsApproval => "needs_approval",
            Status::Unconfirmed => "unconfirmed",
            Status::Unavailable => "unavailable",
        }
    }
}

/// What backs a `Completed` status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    /// The provider's own structured output said it finished.
    ProviderReported,
    /// Only the exit code of a program that prints plain text.
    ExitCodeOnly,
}

/// How the process ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    Exited {
        success: bool,
        code: Option<i32>,
    },
    Cancelled,
    TimedOut,
    /// It wrote more than the output budget.
    OutputLimit,
    /// It could not be started (or its output could not be read).
    Unavailable(String),
}

/// A tool call kept in a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRecord {
    pub class: ToolClass,
    pub tool: String,
    pub target: Option<String>,
    pub outcome: Outcome,
}

/// What a run produced. Never a transcript: a bounded summary, counts, the
/// tools used and the usage.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskResult {
    pub provider: String,
    pub task_id: String,
    pub workspace: String,
    /// Ids of the repositories of the scope.
    pub repositories: Vec<String>,
    pub mode: Mode,
    pub status: Status,
    /// Present when `status` is `Completed`.
    pub confirmation: Option<Confirmation>,
    /// The final message of the agent, bounded and redacted.
    pub summary: Option<String>,
    /// Why it did not complete.
    pub reason: Option<String>,
    /// The session to resume, when the agent reported one and the task kept it.
    pub session: Option<String>,
    pub usage: Option<Usage>,
    pub tool_calls: Vec<ToolRecord>,
    /// Tool calls beyond the ones listed.
    pub tool_calls_omitted: usize,
    pub steps: usize,
    pub approvals_needed: Vec<(Gate, String)>,
    /// Tool calls the policy did not allow. Any makes the run `Failed`.
    pub violations: Vec<String>,
    pub over_token_budget: bool,
    pub redactions: usize,
    pub duration_ms: u64,
}

fn clip(text: &str, max: usize, redactions: &mut usize) -> String {
    let (masked, count) = redact_secrets(text);
    *redactions += count;
    if masked.chars().count() <= max {
        return masked;
    }
    let mut cut: String = masked.chars().take(max).collect();
    cut.push('…');
    cut
}

/// Builds a [`TaskResult`] from events.
pub struct Recorder {
    result: TaskResult,
    started: Instant,
    allowed: Vec<ToolClass>,
    max_tokens: Option<u64>,
    summary: Option<String>,
    completed: bool,
    failed: Option<String>,
    keep_session: bool,
}

impl Recorder {
    pub fn new(authorized: &Authorized) -> Recorder {
        let policy = authorized.policy();
        Recorder {
            result: TaskResult {
                provider: authorized.provider().to_owned(),
                task_id: authorized.task().id.clone(),
                workspace: policy.scope.workspace.clone(),
                repositories: policy.scope.repositories.iter().map(|r| r.id.clone()).collect(),
                mode: policy.mode,
                status: Status::Unconfirmed,
                confirmation: None,
                summary: None,
                reason: None,
                session: authorized.task().resume.clone(),
                usage: None,
                tool_calls: Vec::new(),
                tool_calls_omitted: 0,
                steps: 0,
                approvals_needed: Vec::new(),
                violations: Vec::new(),
                over_token_budget: false,
                redactions: 0,
                duration_ms: 0,
            },
            started: Instant::now(),
            allowed: policy.allowed_tools.iter().copied().collect(),
            max_tokens: policy.budget.max_tokens,
            summary: None,
            completed: false,
            failed: None,
            keep_session: authorized.task().keep_session || authorized.task().resume.is_some(),
        }
    }

    /// Notes an event and returns it with its text bounded and redacted, the
    /// form handed to the caller's sink.
    pub fn push(&mut self, event: Event) -> Event {
        let redactions = &mut self.result.redactions;
        let event = match event {
            Event::Step { text } => Event::Step { text: clip(&text, MAX_TEXT, redactions) },
            Event::ToolCall { class, tool, target, outcome } => Event::ToolCall {
                class,
                tool: clip(&tool, 80, redactions),
                target: target.map(|t| clip(&t, MAX_TARGET, redactions)),
                outcome,
            },
            Event::ApprovalNeeded { gate, detail } => {
                Event::ApprovalNeeded { gate, detail: clip(&detail, MAX_TARGET, redactions) }
            }
            Event::Completed { summary } => Event::Completed { summary: clip(&summary, MAX_TEXT, redactions) },
            Event::Failed { reason } => Event::Failed { reason: clip(&reason, MAX_TEXT, redactions) },
            other => other,
        };
        match &event {
            Event::Started { session } => {
                // An id the task did not ask to keep is dropped: it names a
                // conversation that was not stored.
                if self.keep_session && session.is_some() {
                    self.result.session.clone_from(session);
                }
            }
            Event::Step { text } => {
                self.result.steps += 1;
                self.summary = Some(text.clone());
            }
            Event::ToolCall { class, tool, target, outcome } => {
                // What the agent attempted counts, not what its own checks
                // refused: a denied call is the policy working.
                if matches!(outcome, Outcome::Done | Outcome::Failed) {
                    self.violate(*class, tool);
                }
                // A call is listed once: the end of a call that was seen
                // starting updates its entry.
                let pending = (*outcome != Outcome::Started)
                    .then(|| {
                        self.result.tool_calls.iter_mut().find(|r| {
                            r.outcome == Outcome::Started && r.class == *class && r.tool == *tool && r.target == *target
                        })
                    })
                    .flatten();
                if let Some(record) = pending {
                    record.outcome = *outcome;
                } else if self.result.tool_calls.len() < MAX_TOOL_CALLS {
                    self.result.tool_calls.push(ToolRecord {
                        class: *class,
                        tool: tool.clone(),
                        target: target.clone(),
                        outcome: *outcome,
                    });
                } else {
                    self.result.tool_calls_omitted += 1;
                }
            }
            Event::ApprovalNeeded { gate, detail } => self.result.approvals_needed.push((*gate, detail.clone())),
            Event::Usage(usage) => {
                self.result.usage = Some(*usage);
                if let (Some(max), Some(total)) = (self.max_tokens, usage.total_tokens()) {
                    self.result.over_token_budget = total > max;
                }
            }
            Event::Completed { summary } => {
                self.completed = true;
                self.summary = Some(summary.clone());
            }
            Event::Failed { reason } => self.failed = Some(reason.clone()),
        }
        event
    }

    fn violate(&mut self, class: ToolClass, tool: &str) {
        if self.allowed.contains(&class) {
            return;
        }
        let violation =
            format!("{} used a `{}` tool ({tool}) the policy does not allow", self.result.provider, class.name());
        if !self.result.violations.contains(&violation) {
            self.result.violations.push(violation);
        }
    }

    /// Decides the status from what was seen and how the process ended.
    ///
    /// `exit_confirms`: the provider prints plain text and has no completion
    /// event, so a clean exit is all there is.
    pub fn finish(mut self, end: End, exit_confirms: bool, stderr_tail: &str) -> TaskResult {
        // A call that never said how it ended still counts.
        let unfinished: Vec<(ToolClass, String)> = self
            .result
            .tool_calls
            .iter()
            .filter(|r| r.outcome == Outcome::Started)
            .map(|r| (r.class, r.tool.clone()))
            .collect();
        for (class, tool) in unfinished {
            self.violate(class, &tool);
        }
        self.result.duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.result.summary = self.summary.take();
        let mut reason = self.failed.take();
        let status = match end {
            End::Cancelled => Status::Cancelled,
            End::TimedOut => {
                reason.get_or_insert_with(|| "it ran out of its time budget and was stopped".into());
                Status::TimedOut
            }
            End::OutputLimit => {
                reason.get_or_insert_with(|| "it wrote more than the output budget and was stopped".into());
                Status::Failed
            }
            End::Unavailable(why) => {
                reason = Some(why);
                Status::Unavailable
            }
            End::Exited { success, code } => {
                if !success {
                    let code = code.map_or_else(|| "a signal".to_owned(), |c| format!("code {c}"));
                    let reason = reason.get_or_insert_with(|| format!("it exited with {code}"));
                    let tail = stderr_tail.trim();
                    if !tail.is_empty() {
                        let tail = clip(tail, 800, &mut self.result.redactions);
                        reason.push_str(&format!(": {tail}"));
                    }
                    Status::Failed
                } else if reason.is_some() || !self.result.violations.is_empty() {
                    Status::Failed
                } else if !self.result.approvals_needed.is_empty() {
                    Status::NeedsApproval
                } else if self.completed {
                    self.result.confirmation = Some(Confirmation::ProviderReported);
                    Status::Completed
                } else if exit_confirms {
                    self.result.confirmation = Some(Confirmation::ExitCodeOnly);
                    Status::Completed
                } else {
                    reason = Some("it exited without saying whether the task was finished".into());
                    Status::Unconfirmed
                }
            }
        };
        if status == Status::Failed && reason.is_none() {
            reason = Some(self.result.violations.join("; "));
        }
        if status == Status::NeedsApproval {
            reason = Some("it stopped for an approval it did not have".into());
        }
        self.result.reason = reason;
        self.result.status = status;
        self.result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_exec::connector::ConnectorRegistry;
    use crate::agent_exec::policy::tests::{capabilities, scope, task};
    use crate::agent_exec::policy::{Level, Policy, authorize};

    fn recorder(tweak: impl FnOnce(&mut Policy)) -> (Recorder, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut policy = Policy::read_only(Level::Guided, scope(dir.path()));
        tweak(&mut policy);
        let authorized = authorize("fake", &capabilities(), &policy, &task(), &ConnectorRegistry::empty()).unwrap();
        (Recorder::new(&authorized), dir)
    }

    const OK: End = End::Exited { success: true, code: Some(0) };

    fn read(target: &str) -> Event {
        Event::ToolCall {
            class: ToolClass::Read,
            tool: "Read".into(),
            target: Some(target.into()),
            outcome: Outcome::Done,
        }
    }

    #[test]
    fn a_completion_the_provider_reported_is_completed_and_names_its_basis() {
        let (mut recorder, _dir) = recorder(|_| {});
        recorder.push(Event::Started { session: Some("s1".into()) });
        recorder.push(Event::Step { text: "looking".into() });
        recorder.push(read("src/lib.rs"));
        recorder.push(Event::Usage(Usage { input_tokens: Some(10), output_tokens: Some(5), ..Usage::default() }));
        recorder.push(Event::Completed { summary: "The retry policy is X.".into() });
        let result = recorder.finish(OK, false, "");
        assert_eq!(result.status, Status::Completed);
        assert_eq!(result.confirmation, Some(Confirmation::ProviderReported));
        assert_eq!(result.summary.as_deref(), Some("The retry policy is X."));
        assert_eq!((result.steps, result.tool_calls.len()), (1, 1));
        assert_eq!(result.usage.and_then(|u| u.total_tokens()), Some(15));
        assert_eq!(
            (result.workspace.as_str(), result.repositories.as_slice()),
            ("meta-1", ["api".to_owned()].as_slice())
        );
        assert_eq!(result.session, None, "a session the task did not keep is not reported");
    }

    #[test]
    fn a_clean_exit_without_a_completion_is_not_success() {
        let (mut recorder, _dir) = recorder(|_| {});
        recorder.push(Event::Step { text: "I think I am done".into() });
        let result = recorder.finish(OK, false, "");
        assert_eq!(result.status, Status::Unconfirmed);
        assert!(result.confirmation.is_none() && result.reason.is_some());
        // Plain text programs have only the exit code, and the result says so.
        let (recorder, _dir) = self::recorder(|_| {});
        let result = recorder.finish(OK, true, "");
        assert_eq!((result.status, result.confirmation), (Status::Completed, Some(Confirmation::ExitCodeOnly)));
    }

    #[test]
    fn failures_timeouts_and_cancellations_never_look_like_success() {
        let fail = |end: End, events: Vec<Event>| {
            let (mut recorder, _dir) = recorder(|_| {});
            for event in events {
                recorder.push(event);
            }
            recorder.finish(end, false, "boom: not logged in")
        };
        let completed = || vec![Event::Completed { summary: "done".into() }];
        let exit = |code| End::Exited { success: false, code };
        let result = fail(exit(Some(2)), completed());
        assert_eq!(result.status, Status::Failed, "a completion followed by a crash is a failure");
        assert!(result.reason.unwrap().contains("code 2: boom"));
        assert_eq!(fail(exit(None), vec![]).status, Status::Failed);
        assert_eq!(fail(End::TimedOut, completed()).status, Status::TimedOut);
        assert_eq!(fail(End::Cancelled, completed()).status, Status::Cancelled);
        assert_eq!(fail(End::OutputLimit, vec![]).status, Status::Failed);
        assert_eq!(fail(End::Unavailable("no such file".into()), vec![]).status, Status::Unavailable);
        let failed =
            fail(OK, vec![Event::Failed { reason: "rate limited".into() }, Event::Completed { summary: "x".into() }]);
        assert_eq!((failed.status, failed.reason.as_deref()), (Status::Failed, Some("rate limited")));
    }

    #[test]
    fn an_approval_the_agent_needed_stops_the_result_at_needs_approval() {
        let (mut recorder, _dir) = recorder(|_| {});
        recorder.push(Event::ApprovalNeeded { gate: Gate::Command, detail: "Bash(cargo test)".into() });
        recorder.push(Event::Completed { summary: "Could not run the tests.".into() });
        let result = recorder.finish(OK, false, "");
        assert_eq!(result.status, Status::NeedsApproval);
        assert_eq!(result.approvals_needed, vec![(Gate::Command, "Bash(cargo test)".to_owned())]);
    }

    #[test]
    fn a_tool_outside_the_policy_fails_the_run_even_when_it_says_completed() {
        let (mut recorder, _dir) = recorder(|_| {});
        recorder.push(Event::ToolCall {
            class: ToolClass::Write,
            tool: "Edit".into(),
            target: Some("a.rs".into()),
            outcome: Outcome::Done,
        });
        recorder.push(Event::Completed { summary: "edited".into() });
        let result = recorder.finish(OK, false, "");
        assert_eq!(result.status, Status::Failed);
        assert!(result.violations[0].contains("`write`") && result.reason.unwrap().contains("does not allow"));
        // A refused attempt is not a violation: the agent's own check worked.
        let (mut recorder, _dir) = self::recorder(|_| {});
        recorder.push(Event::ToolCall {
            class: ToolClass::Write,
            tool: "Edit".into(),
            target: None,
            outcome: Outcome::Denied,
        });
        recorder.push(Event::Completed { summary: "could not edit".into() });
        assert_eq!(recorder.finish(OK, false, "").status, Status::Completed);
    }

    #[test]
    fn text_is_redacted_and_bounded_and_the_token_budget_is_flagged() {
        let (mut recorder, _dir) = recorder(|policy| {
            policy.budget = super::super::policy::Budget { max_tokens: Some(100), ..Default::default() }
        });
        let pushed = recorder.push(Event::Step { text: "key sk-abcdefghijklmnopqrstuvwxyz123456 here".into() });
        assert!(matches!(&pushed, Event::Step { text } if !text.contains("sk-abc")));
        recorder.push(Event::Completed { summary: "x".repeat(MAX_TEXT + 50) });
        recorder.push(Event::Usage(Usage { input_tokens: Some(90), output_tokens: Some(20), ..Usage::default() }));
        let result = recorder.finish(OK, false, "");
        assert!(result.summary.unwrap().chars().count() <= MAX_TEXT + 1);
        assert!(result.over_token_budget && result.redactions >= 1);
        assert_eq!(result.status, Status::Completed, "an overrun is flagged, not hidden or turned into a failure");
    }

    #[test]
    fn many_tool_calls_are_counted_beyond_the_list_and_a_kept_session_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let policy = Policy::read_only(Level::Guided, scope(dir.path()));
        let mut kept = task();
        kept.keep_session = true;
        assert!(matches!(
            authorize("fake", &capabilities(), &policy, &kept, &ConnectorRegistry::empty()),
            Err(crate::agent_exec::policy::Refusal::Unsupported(_))
        ));
        let mut resumable = capabilities();
        resumable.session_resume = true;
        let authorized = authorize("fake", &resumable, &policy, &kept, &ConnectorRegistry::empty()).unwrap();
        let mut recorder = Recorder::new(&authorized);
        recorder.push(Event::Started { session: Some("s9".into()) });
        for n in 0..(MAX_TOOL_CALLS + 5) {
            recorder.push(read(&format!("f{n}")));
        }
        let result = recorder.finish(OK, false, "");
        assert_eq!((result.tool_calls.len(), result.tool_calls_omitted), (MAX_TOOL_CALLS, 5));
        assert_eq!(result.session.as_deref(), Some("s9"));
    }
}
