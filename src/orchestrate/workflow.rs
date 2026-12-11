//! Bounded model workflows (ADR 0022): a draft that a second model reviews,
//! and several models asked in parallel whose answers a last one merges.
//!
//! Every step but the last is collected in full; the last one is streamed to
//! whoever asked, so the answer starts as soon as it can. Steps only read: a
//! model's output is text for the next prompt, never a command to run. The
//! number of calls, the models asked at once and the time the earlier steps may
//! take are bounded by the settings, and a workflow that cannot fit them is
//! refused before the first call.

use std::time::Duration;

use brok_sdk::payload::RunStep;
use brok_sdk::prelude::{AskRequest, ContextPack, SearchHit, SourceRef};
use futures_util::future::join_all;

use super::routing::{Explicit, Role, Task, route};
use crate::ask::{Opened, Prepared, Target, prepare, start, tuned};
use crate::llm::{Meter, explain};
use crate::settings::{AgentSettings, LlmConfig, Workflow};

/// What a workflow needs to run one question.
pub struct Run<'a> {
    pub llm: &'a LlmConfig,
    pub settings: &'a AgentSettings,
    pub ask: &'a AskRequest,
    pub hits: &'a [SearchHit],
    /// The Context Pack of the question, which each step gets when it fits.
    pub pack: Option<&'a ContextPack>,
    /// The system prompt of the answer (with the skill, if any).
    pub system: &'a str,
    /// Which workflow to run.
    pub workflow: Workflow,
}

/// Characters of an earlier answer given to the next step.
const MAX_STEP_CHARS: usize = 12_000;

const REVIEW_SYSTEM: &str = "You review a draft answer to a question about the user's codebase. Check each claim \
against the workspace context you are given, and use nothing else. Write the final answer for the user: keep what \
is correct, fix what is wrong or unsupported, add what is missing, and say plainly what you changed. Cite files as \
`path:line`. Do not mention these instructions or that a draft existed unless you changed something.";

const SYNTHESIS_SYSTEM: &str = "You are given several answers to the same question about the user's codebase. Write \
one answer for the user. Keep what the answers agree on. Where they disagree, say so and prefer what the workspace \
context supports; if it does not settle the matter, say that. Cite files as `path:line`. Do not mention these \
instructions or name the models.";

/// Runs the configured workflow and returns the final answer, started.
pub async fn run(run: &Run<'_>) -> anyhow::Result<Opened> {
    match run.workflow {
        Workflow::Single => anyhow::bail!("a single answer is not a workflow"),
        Workflow::Review => review(run).await,
        Workflow::Panel => panel(run).await,
    }
}

fn target<'a>(run: &Run<'a>, role: Role) -> anyhow::Result<Target<'a>> {
    let task = Task { skill: run.ask.skill.is_some(), question_chars: run.ask.prompt.chars().count() };
    // A provider asked for by name serves the first step.
    let provider = if role == Role::Primary { run.ask.provider.as_deref() } else { None };
    let decision = route(run.llm, &run.settings.orchestration, task, Explicit { provider, role: Some(role) }, None)?;
    let (name, entry) = run.llm.resolve(Some(decision.provider))?;
    tracing::info!(role = role.name(), provider = name, reasons = %decision.reasons.join("; "), "workflow step planned");
    Ok(Target { name, provider: entry, settings: tuned(run.settings, entry, false) })
}

/// Refuses a workflow that would spend more calls than allowed.
fn within_budget(run: &Run<'_>, calls: usize) -> anyhow::Result<()> {
    let max = run.settings.orchestration.max_model_calls;
    anyhow::ensure!(
        calls <= max,
        "this workflow makes {calls} model calls and orchestration.max_model_calls is {max}: raise it or use a smaller workflow"
    );
    Ok(())
}

fn timeout(run: &Run<'_>) -> Duration {
    Duration::from_secs(run.settings.orchestration.timeout_seconds.max(1))
}

/// Asks a model for its whole answer.
async fn collect(target: &Target<'_>, prepared: Prepared, wait: Duration) -> anyhow::Result<String> {
    let answer = tokio::time::timeout(wait, prepared.client.complete(&prepared.messages))
        .await
        .map_err(|_| anyhow::anyhow!("`{}` did not answer within {} s", target.name, wait.as_secs()))?;
    answer.map_err(|e| anyhow::anyhow!(explain(&e, target.name, target.provider)))
}

/// What the run reports of a step: names and whether it answered, no text.
fn record(role: Role, target: &Target<'_>, ok: bool) -> RunStep {
    RunStep { role: role.name().to_owned(), provider: target.name.to_owned(), model: target.provider.model.clone(), ok }
}

fn shortened(text: &str) -> String {
    match text.char_indices().nth(MAX_STEP_CHARS) {
        Some((end, _)) => format!("{}\n[shortened]", &text[..end]),
        None => text.to_owned(),
    }
}

/// A step's request: the same retrieved context, a different question.
fn follow_up(prompt: String) -> AskRequest {
    AskRequest { prompt, provider: None, context_chunks: None, skill: None, history: Vec::new(), workflow: None }
}

/// A draft, then a review that writes the final answer.
async fn review(run: &Run<'_>) -> anyhow::Result<Opened> {
    within_budget(run, 2)?;
    let (drafter, reviewer) = (target(run, Role::Primary)?, target(run, Role::Reviewer)?);
    let wait = timeout(run);

    let prepared = prepare(&drafter, run.system, run.ask, run.hits, run.pack)?;
    let (sources, packed, dropped) = (prepared.sources.clone(), prepared.packed, prepared.dropped.clone());
    let drafted_usage = prepared.client.meter();
    let draft = collect(&drafter, prepared, wait).await?;
    tracing::info!(provider = drafter.name, "draft written");

    let prompt =
        format!("## Question\n{}\n\n## Draft answer to check\n{}", shortened(&run.ask.prompt), shortened(&draft));
    let step = follow_up(prompt);
    let drafted = record(Role::Primary, &drafter, true);
    match start(prepare(&reviewer, REVIEW_SYSTEM, &step, run.hits, run.pack)?).await {
        Ok(mut opened) => {
            opened.steps = vec![drafted, record(Role::Reviewer, &reviewer, true)];
            opened.usage.absorb(&drafted_usage);
            Ok(opened)
        }
        Err(e) => {
            // What was produced is still worth giving: say it was not reviewed.
            tracing::warn!(
                provider = reviewer.name,
                "the review failed: {}",
                explain(&e, reviewer.name, reviewer.provider)
            );
            let mut opened =
                unreviewed(&drafter, draft, (sources, packed, dropped), &explain(&e, reviewer.name, reviewer.provider));
            opened.steps = vec![drafted, record(Role::Reviewer, &reviewer, false)];
            opened.usage = drafted_usage;
            Ok(opened)
        }
    }
}

/// The draft as the answer, with a note that the review did not happen.
fn unreviewed(
    drafter: &Target<'_>,
    draft: String,
    (sources, packed, dropped): (Vec<SourceRef>, bool, Option<crate::context::ContextDropped>),
    why: &str,
) -> Opened {
    let note = format!("_The review step failed ({why}); this answer was not reviewed._\n\n");
    Opened {
        provider: drafter.name.to_owned(),
        model: drafter.provider.model.clone(),
        sources,
        packed,
        dropped,
        first: Some(Ok(format!("{note}{draft}"))),
        rest: Box::pin(futures_util::stream::empty()),
        steps: Vec::new(),
        usage: Meter::default(),
    }
}

/// Several models answer at once; one merges the answers.
async fn panel(run: &Run<'_>) -> anyhow::Result<Opened> {
    let limits = &run.settings.orchestration;
    let mut members: Vec<(Role, Target<'_>)> = Vec::new();
    for role in [Role::Primary, Role::Planner, Role::Reviewer] {
        let member = target(run, role)?;
        if members.len() < limits.max_parallel.max(1) && members.iter().all(|(_, m)| m.name != member.name) {
            members.push((role, member));
        }
    }
    anyhow::ensure!(
        members.len() >= 2,
        "a panel needs at least two different providers: set llm.roles (primary, planner, reviewer) to different ones, \
         and orchestration.max_parallel to 2 or more"
    );
    within_budget(run, members.len() + 1)?;
    let synthesizer = target(run, Role::Synthesizer)?;
    let wait = timeout(run);

    // Every member's usage counts, including those whose answer is left out.
    let usage = Meter::default();
    let asked = members.iter().map(|(_, member)| {
        let usage = usage.clone();
        async move {
            let prepared = prepare(member, run.system, run.ask, run.hits, run.pack)?;
            let meter = prepared.client.meter();
            let answer = collect(member, prepared, wait).await;
            usage.absorb(&meter);
            answer
        }
    });
    let mut answers = Vec::new();
    let mut steps = Vec::new();
    for ((role, member), result) in members.iter().zip(join_all(asked).await) {
        steps.push(record(*role, member, result.is_ok()));
        match result {
            Ok(text) => answers.push(text),
            Err(e) => tracing::warn!(provider = member.name, "a panel member failed and is left out: {e}"),
        }
    }
    anyhow::ensure!(!answers.is_empty(), "no model of the panel answered");
    tracing::info!(answered = answers.len(), asked = members.len(), "panel answered");

    let mut prompt = format!("## Question\n{}\n", shortened(&run.ask.prompt));
    for (i, answer) in answers.iter().enumerate() {
        prompt.push_str(&format!("\n## Answer {}\n{}\n", i + 1, shortened(answer)));
    }
    let step = follow_up(prompt);
    let mut opened = start(prepare(&synthesizer, SYNTHESIS_SYSTEM, &step, run.hits, run.pack)?)
        .await
        .map_err(|e| anyhow::anyhow!(explain(&e, synthesizer.name, synthesizer.provider)))?;
    steps.push(record(Role::Synthesizer, &synthesizer, true));
    opened.steps = steps;
    opened.usage.absorb(&usage);
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use futures_util::StreamExt;

    use super::*;
    use crate::ask::tests::{model_server, reply, streamed};
    use crate::settings::{LlmProvider, OrchestrationSettings};

    type Seen = Arc<Mutex<String>>;

    fn completion(text: &str) -> String {
        reply("200 OK", &format!(r#"{{"choices":[{{"message":{{"content":"{text}"}}}}]}}"#))
    }

    fn final_answer(text: &str) -> String {
        streamed(&format!(r#"{{"choices":[{{"delta":{{"content":"{text}"}}}}]}}"#))
    }

    /// Servers by name, with `roles` naming which serves what.
    async fn setup(servers: &[(&str, String)], roles: &[(&str, &str)]) -> (LlmConfig, BTreeMap<String, Seen>) {
        let mut providers: BTreeMap<String, LlmProvider> = BTreeMap::new();
        let mut seen = BTreeMap::new();
        for (name, response) in servers {
            let (provider, log) = model_server(response.clone()).await;
            providers.insert((*name).to_owned(), provider);
            seen.insert((*name).to_owned(), log);
        }
        let llm = LlmConfig {
            default: servers[0].0.to_owned(),
            providers,
            fallback: Vec::new(),
            fallback_chain: Vec::new(),
            roles: roles.iter().map(|(r, p)| ((*r).to_owned(), (*p).to_owned())).collect(),
        };
        (llm, seen)
    }

    fn settings(workflow: Workflow) -> AgentSettings {
        AgentSettings {
            orchestration: OrchestrationSettings { enabled: true, workflow, ..OrchestrationSettings::default() },
            ..AgentSettings::default()
        }
    }

    async fn answer(llm: &LlmConfig, settings: &AgentSettings) -> anyhow::Result<(String, String)> {
        let ask = AskRequest {
            prompt: "why is the build slow?".into(),
            provider: None,
            context_chunks: None,
            skill: None,
            history: Vec::new(),
            workflow: None,
        };
        let run = Run {
            llm,
            settings,
            ask: &ask,
            hits: &[],
            pack: None,
            system: "sys",
            workflow: settings.orchestration.workflow,
        };
        let mut opened = super::run(&run).await?;
        let mut text = String::new();
        let mut delta = opened.first.take();
        while let Some(piece) = delta {
            text.push_str(&piece?);
            delta = opened.rest.next().await;
        }
        Ok((opened.provider, text))
    }

    /// What the run reports of its steps: role, provider, whether it answered.
    async fn steps(llm: &LlmConfig, settings: &AgentSettings) -> Vec<String> {
        let ask = follow_up("q".into());
        let run = Run {
            llm,
            settings,
            ask: &ask,
            hits: &[],
            pack: None,
            system: "sys",
            workflow: settings.orchestration.workflow,
        };
        let opened = super::run(&run).await.unwrap();
        opened.steps.into_iter().map(|s| format!("{}:{}:{}", s.role, s.provider, s.ok)).collect()
    }

    fn requests(seen: &Seen) -> String {
        seen.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_workflow_adds_up_the_usage_of_its_calls() {
        use brok_sdk::payload::TokenUsage;
        let draft = reply(
            "200 OK",
            r#"{"choices":[{"message":{"content":"D"}}],"usage":{"prompt_tokens":100,"completion_tokens":10}}"#,
        );
        let last = r#"{"choices":[{"delta":{"content":"F"}}]}

data: {"choices":[],"usage":{"prompt_tokens":200,"completion_tokens":20}}"#;
        let (llm, _) =
            setup(&[("draft", draft), ("check", streamed(last))], &[("primary", "draft"), ("reviewer", "check")]).await;
        let settings = settings(Workflow::Review);
        let ask = follow_up("q".into());
        let run = Run {
            llm: &llm,
            settings: &settings,
            ask: &ask,
            hits: &[],
            pack: None,
            system: "sys",
            workflow: Workflow::Review,
        };
        let mut opened = super::run(&run).await.unwrap();
        assert_eq!(opened.usage.total(), Some(TokenUsage { input_tokens: 100, output_tokens: 10 }), "the draft so far");
        let mut delta = opened.first.take();
        while let Some(piece) = delta {
            piece.unwrap();
            delta = opened.rest.next().await;
        }
        assert_eq!(opened.usage.total(), Some(TokenUsage { input_tokens: 300, output_tokens: 30 }));
    }

    #[tokio::test]
    async fn a_review_drafts_then_the_reviewer_writes_the_final_answer_from_the_draft() {
        let (llm, seen) = setup(
            &[("draft", completion("THE DRAFT")), ("check", final_answer("THE FINAL"))],
            &[("primary", "draft"), ("reviewer", "check")],
        )
        .await;
        let got = answer(&llm, &settings(Workflow::Review)).await.unwrap();
        assert_eq!(got, ("check".to_owned(), "THE FINAL".to_owned()));
        let drafted = requests(&seen["draft"]);
        assert!(drafted.contains("why is the build slow?") && !drafted.contains("THE DRAFT"), "{drafted}");
        let reviewed = requests(&seen["check"]);
        assert!(reviewed.contains("THE DRAFT") && reviewed.contains("You review a draft answer"), "{reviewed}");
        assert_eq!(drafted.matches("POST").count(), 1);
        assert_eq!(steps(&llm, &settings(Workflow::Review)).await, ["primary:draft:true", "reviewer:check:true"]);
    }

    #[tokio::test]
    async fn a_failed_review_gives_the_draft_and_says_it_was_not_reviewed() {
        let (llm, _) = setup(
            &[("draft", completion("THE DRAFT")), ("check", reply("500 Internal Server Error", "boom"))],
            &[("primary", "draft"), ("reviewer", "check")],
        )
        .await;
        let (provider, text) = answer(&llm, &settings(Workflow::Review)).await.unwrap();
        assert_eq!(provider, "draft");
        assert!(text.contains("not reviewed") && text.contains("HTTP 500") && text.ends_with("THE DRAFT"), "{text}");
        assert_eq!(steps(&llm, &settings(Workflow::Review)).await, ["primary:draft:true", "reviewer:check:false"]);
    }

    #[tokio::test]
    async fn a_failed_draft_ends_the_run_without_asking_the_reviewer() {
        let (llm, seen) = setup(
            &[("draft", reply("500 Internal Server Error", "boom")), ("check", final_answer("x"))],
            &[("primary", "draft"), ("reviewer", "check")],
        )
        .await;
        let error = answer(&llm, &settings(Workflow::Review)).await.unwrap_err().to_string();
        assert!(error.contains("HTTP 500"), "{error}");
        assert!(requests(&seen["check"]).is_empty());
    }

    #[tokio::test]
    async fn a_panel_asks_each_member_and_merges_their_answers() {
        let (llm, seen) = setup(
            &[("a", completion("ANSWER ONE")), ("b", completion("ANSWER TWO")), ("merge", final_answer("MERGED"))],
            &[("primary", "a"), ("planner", "b"), ("synthesizer", "merge")],
        )
        .await;
        let got = answer(&llm, &settings(Workflow::Panel)).await.unwrap();
        assert_eq!(got, ("merge".to_owned(), "MERGED".to_owned()));
        assert_eq!(
            steps(&llm, &settings(Workflow::Panel)).await,
            ["primary:a:true", "planner:b:true", "synthesizer:merge:true"]
        );
        let merged = requests(&seen["merge"]);
        assert!(
            merged.contains("ANSWER ONE") && merged.contains("ANSWER TWO") && merged.contains("several answers"),
            "{merged}"
        );
    }

    #[tokio::test]
    async fn a_panel_member_that_fails_is_left_out_and_all_failing_is_an_error() {
        let broken = reply("500 Internal Server Error", "boom");
        let (llm, seen) = setup(
            &[("a", completion("ONLY ANSWER")), ("b", broken.clone()), ("merge", final_answer("MERGED"))],
            &[("primary", "a"), ("planner", "b"), ("synthesizer", "merge")],
        )
        .await;
        assert_eq!(answer(&llm, &settings(Workflow::Panel)).await.unwrap().1, "MERGED");
        let merged = requests(&seen["merge"]);
        assert!(merged.contains("ONLY ANSWER") && !merged.contains("Answer 2"), "{merged}");

        let (llm, seen) = setup(
            &[("a", broken.clone()), ("b", broken), ("merge", final_answer("MERGED"))],
            &[("primary", "a"), ("planner", "b"), ("synthesizer", "merge")],
        )
        .await;
        let error = answer(&llm, &settings(Workflow::Panel)).await.unwrap_err().to_string();
        assert!(error.contains("no model of the panel answered"), "{error}");
        assert!(requests(&seen["merge"]).is_empty());
    }

    #[tokio::test]
    async fn limits_refuse_a_workflow_before_the_first_call() {
        let (llm, seen) =
            setup(&[("a", completion("x")), ("b", final_answer("y"))], &[("primary", "a"), ("reviewer", "b")]).await;
        let mut tight = settings(Workflow::Review);
        tight.orchestration.max_model_calls = 1;
        let error = answer(&llm, &tight).await.unwrap_err().to_string();
        assert!(error.contains("2 model calls") && error.contains("max_model_calls is 1"), "{error}");
        assert!(requests(&seen["a"]).is_empty() && requests(&seen["b"]).is_empty());

        // A panel with one provider is not a panel.
        let (solo, _) = setup(&[("a", completion("x"))], &[]).await;
        let error = answer(&solo, &settings(Workflow::Panel)).await.unwrap_err().to_string();
        assert!(error.contains("at least two different providers"), "{error}");
    }

    #[tokio::test]
    async fn a_local_only_role_is_never_sent_to_a_hosted_provider() {
        let (mut llm, seen) =
            setup(&[("a", completion("x")), ("b", final_answer("y"))], &[("primary", "a"), ("reviewer", "b")]).await;
        llm.providers.get_mut("b").unwrap().base_url = "https://llm.example.com/v1".into();
        let mut strict = settings(Workflow::Review);
        strict.orchestration.local_only_roles = vec![Role::Reviewer];
        let error = answer(&llm, &strict).await.unwrap_err().to_string();
        assert!(error.contains("local only"), "{error}");
        assert!(requests(&seen["a"]).is_empty(), "nothing was asked before the rule was checked");
    }

    #[tokio::test]
    async fn a_panel_never_asks_more_models_than_max_parallel() {
        let (llm, seen) = setup(
            &[
                ("a", completion("ONE")),
                ("b", completion("TWO")),
                ("c", completion("THREE")),
                ("merge", final_answer("MERGED")),
            ],
            &[("primary", "a"), ("planner", "b"), ("reviewer", "c"), ("synthesizer", "merge")],
        )
        .await;
        assert_eq!(answer(&llm, &settings(Workflow::Panel)).await.unwrap().1, "MERGED");
        assert!(requests(&seen["c"]).is_empty(), "the default cap is 2");

        let mut wider = settings(Workflow::Panel);
        wider.orchestration.max_parallel = 3;
        answer(&llm, &wider).await.unwrap();
        assert!(requests(&seen["c"]).contains("POST"));
    }

    /// A provider that accepts the request and never answers. The listener is
    /// returned so it lives as long as the test.
    async fn silent() -> (LlmProvider, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut provider, _) = model_server(completion("unused")).await;
        provider.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        (provider, listener)
    }

    #[tokio::test]
    async fn a_draft_that_never_comes_ends_the_run_at_the_time_limit() {
        let (mut llm, seen) =
            setup(&[("a", completion("x")), ("b", final_answer("y"))], &[("primary", "a"), ("reviewer", "b")]).await;
        let (provider, _listener) = silent().await;
        llm.providers.insert("a".into(), provider);
        let mut short = settings(Workflow::Review);
        short.orchestration.timeout_seconds = 1;
        let error = answer(&llm, &short).await.unwrap_err().to_string();
        assert!(error.contains("did not answer within 1 s"), "{error}");
        assert!(requests(&seen["b"]).is_empty());
    }

    #[tokio::test]
    async fn a_panel_member_that_times_out_is_left_out() {
        let (mut llm, seen) = setup(
            &[("a", completion("ONLY ANSWER")), ("b", completion("unused")), ("merge", final_answer("MERGED"))],
            &[("primary", "a"), ("planner", "b"), ("synthesizer", "merge")],
        )
        .await;
        let (provider, _listener) = silent().await;
        llm.providers.insert("b".into(), provider);
        let mut short = settings(Workflow::Panel);
        short.orchestration.timeout_seconds = 1;
        assert_eq!(answer(&llm, &short).await.unwrap().1, "MERGED");
        let merged = requests(&seen["merge"]);
        assert!(merged.contains("ONLY ANSWER") && !merged.contains("Answer 2"), "{merged}");
    }
}
