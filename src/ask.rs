//! Retrieval augmented answers for `agent:ask`.
//!
//! Pipeline: validate prompt → hybrid search through the core index service,
//! and a Context Pack of it ([`crate::pack`]) → assemble and redact context →
//! stream the answer from the LLM back to
//! the requester as `agent:ask.chunk` replies, closed by `agent:ask.done`
//! (or `agent:ask.error`).

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use brok_sdk::prelude::*;
use futures_util::{Stream, StreamExt};

use crate::context::{
    AnswerDone, ContextDropped, Limit, MESSAGE_OVERHEAD_TOKENS, TokenUsage, deduplicate, estimate_tokens,
    prefer_modified,
};
use crate::guardrails::{redact_secrets, validate_prompt};
use crate::llm::{LlmClient, LlmError, Message, Meter, explain};
use crate::orchestrate::classifier::Service;
use crate::orchestrate::routing::{Explicit, Recommendation, Role, Task, route};
use crate::orchestrate::workflow::{self, Run};
use crate::pack;
use crate::settings::{AgentSettings, LlmConfig, LlmProvider, Workflow};

const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// System prompt used unless `system_prompt` is configured.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are Brok, a senior engineer embedded in the user's \
workspace. Answer precisely using the provided workspace context, cite files as `path:line`, show \
code when it helps, and say so plainly when the context does not contain the answer.";

/// Context ready to be sent to the model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssembledContext {
    /// Markdown context block.
    pub text: String,
    /// Chunks that made it into the context.
    pub sources: Vec<SourceRef>,
    /// Secrets redacted from the context.
    pub redactions: usize,
}

/// Renders search hits as Markdown within `limit`, and redacts secrets.
/// A hit that does not fit is skipped and smaller, lower ranked ones still
/// get their chance; the first hit is truncated rather than dropped so there
/// is always some context when anything was found. Output follows rank order.
pub fn assemble_limited(hits: &[SearchHit], limit: Limit) -> AssembledContext {
    assemble(hits, limit, false)
}

/// [`assemble_limited`]. A truncated first hit can cost a little over `limit`
/// (more when it is not ASCII); with `strict` it is cut until it does not, as
/// what follows a Context Pack must.
fn assemble(hits: &[SearchHit], limit: Limit, strict: bool) -> AssembledContext {
    let mut context = AssembledContext::default();
    let mut used = 0;
    let max = limit.amount();
    for hit in hits {
        let symbol = hit.symbol.as_deref().map(|s| format!(" ({s})")).unwrap_or_default();
        let mut block = format!(
            "### {}:{}-{}{symbol}\n```{}\n{}\n```\n\n",
            hit.path,
            hit.start_line,
            hit.end_line,
            fence_language(&hit.language),
            hit.content.trim_end()
        );
        let mut cost = limit.cost(&block);
        if used + cost > max {
            if max == 0 {
                break;
            }
            if !context.sources.is_empty() {
                continue;
            }
            let mut keep = limit.with_amount(max).max_chars();
            let whole = std::mem::take(&mut block);
            loop {
                block = whole.chars().take(keep).collect();
                block.push_str("\n```\n");
                if !strict || keep == 0 || limit.cost(&block) <= max {
                    break;
                }
                keep = keep * 3 / 4;
            }
            if strict && limit.cost(&block) > max {
                break;
            }
            cost = limit.cost(&block).min(max);
        }
        used += cost;
        context.text.push_str(&block);
        context.sources.push(SourceRef {
            path: hit.path.clone(),
            start_line: hit.start_line,
            end_line: hit.end_line,
            symbol: hit.symbol.clone(),
        });
    }
    let (text, redactions) = redact_secrets(&context.text);
    context.text = text;
    context.redactions = redactions;
    context
}

/// [`assemble_limited`] with a character limit.
#[cfg(test)]
fn assemble_context(hits: &[SearchHit], max_chars: usize) -> AssembledContext {
    assemble_limited(hits, Limit::Chars(max_chars))
}

/// The context of one prompt within `limit`: `pack`, when it fits its share,
/// then the search results it does not repeat. Without a pack, or one too big,
/// it is [`assemble_limited`]. The flag says whether the pack is in.
pub fn assemble_with(hits: &[SearchHit], pack: Option<&ContextPack>, limit: Limit) -> (AssembledContext, bool) {
    let Some((pack, placed)) = pack.and_then(|p| Some((p, pack::place(p, limit)?))) else {
        return (assemble_limited(hits, limit), false);
    };
    let results = assemble(&pack::without_repeated(hits, pack), pack::rest(limit, &placed.block), true);
    let mut context = AssembledContext { text: placed.block, sources: placed.sources, redactions: placed.redactions };
    if !results.text.is_empty() {
        context.text.push_str(pack::RESULTS_HEADING);
        context.text.push_str(&results.text);
    }
    for source in results.sources {
        if !context.sources.contains(&source) {
            context.sources.push(source);
        }
    }
    context.redactions += results.redactions;
    (context, true)
}

/// The user message combining question and context.
///
/// When context was found and left out because the window was full (`dropped`), it says so: the model must not be
/// told that nothing matched.
pub fn user_message(prompt: &str, context: &str, dropped: bool) -> String {
    if !context.is_empty() {
        format!("## Workspace context\n\n{context}## Question\n{prompt}")
    } else if dropped {
        format!(
            "Workspace context was found for this question but left out because the prompt window is full. Say that \
             you could not look at the code, and do not guess about it.\n\n## Question\n{prompt}"
        )
    } else {
        format!("No indexed workspace context matched this question.\n\n## Question\n{prompt}")
    }
}

fn fence_language(language: &str) -> &str {
    match language {
        "text" | "unknown" => "",
        other => other,
    }
}

/// The index search that gathers context for `ask`: this workspace, and its
/// Meta Workspace members when there are some to look at.
fn retrieval_request(ask: &AskRequest, limit: usize, members: bool) -> SearchRequest {
    let scope = if members { SearchScope::Workspace } else { SearchScope::Repository };
    SearchRequest::new(retrieval_query(&ask.prompt, &ask.history)).limit(limit).scope(scope)
}

use crate::runs::StepKind;

/// The files with uncommitted changes, kept current by the change tracker.
pub type Dirty = std::sync::Arc<std::sync::RwLock<std::collections::BTreeSet<String>>>;

/// Handles one `agent:ask` request, always ending with `done` or `error`.
#[allow(clippy::too_many_arguments)]
pub async fn handle(
    client: BrokClient,
    request: Event,
    settings: Arc<AgentSettings>,
    llm: Arc<LlmConfig>,
    members: bool,
    dirty: Dirty,
    classifier: Classifier,
    control: Option<crate::runs::Control>,
) {
    let outcome = answer(&client, &request, &settings, &llm, members, &dirty, &classifier, control.as_ref()).await;
    conclude(&client, &request, control.as_ref(), outcome).await;
}

/// Runs the Quick Skills of a named run in order, one step each, then ends
/// the answer like [`handle`]. Each skill gets the question and the result of
/// the step before it; see [`crate::sequence`].
#[allow(clippy::too_many_arguments)]
pub async fn handle_sequence(
    client: BrokClient,
    request: Event,
    skills: Vec<SkillInvocation>,
    settings: Arc<AgentSettings>,
    llm: Arc<LlmConfig>,
    members: bool,
    dirty: Dirty,
    classifier: Classifier,
    control: crate::runs::Control,
) {
    let outcome = async {
        let ask: AskRequest = request.decode().context("malformed agent:ask payload")?;
        crate::sequence::run(&skills, &ask.prompt, &control, |index, skill, prompt| {
            let (client, request, settings, llm, dirty, classifier) = (
                client.clone(),
                request.clone(),
                Arc::clone(&settings),
                Arc::clone(&llm),
                Arc::clone(&dirty),
                classifier.clone(),
            );
            let skill_name = skill.name.clone();
            let ask = AskRequest { prompt, skill: Some(skill), ..ask.clone() };
            async move {
                let step = async {
                    if index > 0 {
                        client.reply(&request, &AskChunk { text: "\n\n".to_owned() }).await?;
                    }
                    let mut text = Some(String::new());
                    let answered = answer_one(
                        &client,
                        &request,
                        &settings,
                        &llm,
                        members,
                        &dirty,
                        &classifier,
                        &ask,
                        Steps::Quiet,
                        &mut text,
                    )
                    .await;
                    let text = text.unwrap_or_default();
                    match answered {
                        Ok(answered) => anyhow::Ok((answered.done, text)),
                        Err(e) => {
                            // Mark a section cut short so readers do not take it as complete.
                            if !text.trim().is_empty() {
                                let note = crate::sequence::failed_note(&skill_name);
                                client.reply(&request, &AskChunk { text: note }).await?;
                            }
                            Err(e)
                        }
                    }
                };
                // Run events go to every subscriber: keep credentials out of the error.
                step.await.map_err(|e| redact_secrets(&format!("{e:#}")).0)
            }
        })
        .await
        .map(|done| Answered { done, dropped: None })
        .map_err(anyhow::Error::msg)
    }
    .await;
    conclude(&client, &request, Some(&control), outcome).await;
}

/// A finished answer: the protocol's `done` and what was left out of the prompt.
struct Answered {
    done: AskDone,
    dropped: Option<ContextDropped>,
}

/// Ends a run (when there is one) and the answer stream with `done` or `error`.
async fn conclude(
    client: &BrokClient,
    request: &Event,
    control: Option<&crate::runs::Control>,
    outcome: anyhow::Result<Answered>,
) {
    if let Some(control) = control {
        // Run events go to every subscriber: keep credentials out of the error.
        control.finish(outcome.as_ref().map(|_| ()).map_err(|e| redact_secrets(&format!("{e:#}")).0)).await;
    }
    let sent = match outcome {
        Ok(Answered { done, dropped }) => client.reply(request, &AnswerDone { done, context_dropped: dropped }).await,
        Err(e) => {
            tracing::warn!(error = format!("{e:#}"), "ask failed");
            client.reply(request, &AskFailed { message: format!("{e:#}") }).await
        }
    };
    if let Err(e) = sent {
        tracing::warn!(error = %e, "cannot deliver the final ask reply");
    }
}

/// Tells the requester the agent cannot take the question now.
pub async fn refuse_busy(client: BrokClient, request: Event) {
    let message = "brok-agent is busy answering other questions; try again in a moment".to_owned();
    if let Err(e) = client.reply(&request, &AskFailed { message }).await {
        tracing::warn!(error = %e, "cannot deliver the busy reply");
    }
}

/// Ends the answer stream of a stopped run with `agent:ask.error`, sent with
/// the run id as correlation id like the rest of its answer.
pub async fn end_stopped(client: &BrokClient, run: uuid::Uuid) {
    let sent = match Event::from_payload(&AskFailed { message: STOPPED.to_owned() }) {
        Ok(mut event) => {
            event.correlation_id = Some(run);
            client.publish(event).await.map_err(anyhow::Error::from)
        }
        Err(e) => Err(e.into()),
    };
    if let Err(e) = sent {
        tracing::warn!(error = %e, "cannot end the answer of a stopped run");
    }
}

/// The `agent:ask.error` message of a stopped run.
pub const STOPPED: &str = "stopped";

/// How the question is answered: what it asks for, else the setting. Only with
/// orchestration on; asking for a workflow while it is off is an error, not a
/// silent single answer.
fn chosen_workflow(settings: &AgentSettings, ask: &AskRequest) -> anyhow::Result<Workflow> {
    let orchestration = &settings.orchestration;
    match ask.workflow.as_deref() {
        Some(name) if !orchestration.enabled => anyhow::bail!(
            "the workflow `{name}` was asked for, but orchestration is off: set \
             shards.brok-agent.settings.orchestration.enabled to true"
        ),
        Some(name) => Ok(Workflow::from_name(name)?),
        None if orchestration.enabled => Ok(orchestration.workflow),
        None => Ok(Workflow::Single),
    }
}

/// The task classifier, filled once its model is loaded.
pub type Classifier = std::sync::Arc<tokio::sync::OnceCell<Service>>;

/// What the local classifier suggests for this question, when it is on, loaded
/// and nobody named a provider. Only the question is given to it, and only
/// names and numbers are logged.
async fn recommend(
    settings: &AgentSettings,
    llm: &LlmConfig,
    ask: &AskRequest,
    classifier: &Classifier,
) -> Option<Recommendation> {
    let orchestration = &settings.orchestration;
    if !orchestration.enabled || !orchestration.classifier.enabled || ask.provider.is_some() {
        return None;
    }
    let got = classifier.get()?.classify(&ask.prompt, &orchestration.classifier, llm).await;
    tracing::info!(
        category = ?got.task_category,
        complexity = ?got.complexity,
        workflow = ?got.recommended_workflow,
        role = got.recommended_role.map(Role::name),
        confidence = got.confidence,
        version = got.classifier_version,
        fallback = %got.fallback.as_ref().map(ToString::to_string).unwrap_or_default(),
        "classified the question"
    );
    got.recommendation()
}

/// The request as it is answered: one that names no provider gets the one
/// `llm.roles` has for the shard that sent it (`shard:<name>`), as if it had
/// named it. `sender` is the event's `source`, which the bus stamps with the
/// authenticated name, so a shard cannot pass for another. A provider the
/// agent was not given is an error: answering with another model could send
/// the question somewhere the user did not mean it to go.
fn for_sender(mut ask: AskRequest, sender: &str, llm: &LlmConfig) -> anyhow::Result<AskRequest> {
    if ask.provider.is_none()
        && let Some(name) = llm.shard_provider(sender)
    {
        anyhow::ensure!(
            llm.providers.contains_key(name),
            "llm.roles.shard:{sender} names `{name}`, which brok-agent was not given: check llm.providers in \
             brok.yml, and run `brok trust` if it waits for your approval"
        );
        tracing::info!(shard = sender, provider = name, "answering with the shard's model");
        ask.provider = Some(name.to_owned());
    }
    Ok(ask)
}

/// The provider that answers: with orchestration on, the one routing picks
/// (and logs why); otherwise the requested one, else `llm.default`, as before.
fn choose_provider<'a>(
    settings: &AgentSettings,
    llm: &'a LlmConfig,
    ask: &AskRequest,
    recommendation: Option<Recommendation>,
) -> anyhow::Result<(&'a str, &'a LlmProvider)> {
    if !settings.orchestration.enabled {
        return Ok(llm.resolve(ask.provider.as_deref())?);
    }
    let task = Task { skill: ask.skill.is_some(), question_chars: ask.prompt.chars().count() };
    let explicit = Explicit { provider: ask.provider.as_deref(), role: None };
    let decision = route(llm, &settings.orchestration, task, explicit, recommendation)?;
    tracing::info!(
        provider = decision.provider,
        model = decision.model,
        role = decision.role.map(Role::name),
        source = ?decision.source,
        reasons = %decision.reasons.join("; "),
        "routed the question"
    );
    Ok(llm.resolve(Some(decision.provider))?)
}

#[allow(clippy::too_many_arguments)]
async fn answer(
    client: &BrokClient,
    request: &Event,
    settings: &AgentSettings,
    llm: &LlmConfig,
    members: bool,
    dirty: &Dirty,
    classifier: &Classifier,
    control: Option<&crate::runs::Control>,
) -> anyhow::Result<Answered> {
    let ask: AskRequest = request.decode().context("malformed agent:ask payload")?;
    let steps = Steps::Ask(control);
    answer_one(client, request, settings, llm, members, dirty, classifier, &ask, steps, &mut None).await
}

/// How [`answer_one`] reports its stages.
#[derive(Clone, Copy)]
enum Steps<'a> {
    /// A plain question or named run: `search`, then `model`.
    Ask(Option<&'a crate::runs::Control>),
    /// One Quick Skill of a sequence, which is a single step reported by the caller.
    Quiet,
}

/// Answers `ask`, streaming it to `request`. When `collect` is set, the
/// streamed text is also kept there (a skill sequence feeds it to the next step).
#[allow(clippy::too_many_arguments)]
async fn answer_one(
    client: &BrokClient,
    request: &Event,
    settings: &AgentSettings,
    llm: &LlmConfig,
    members: bool,
    dirty: &Dirty,
    classifier: &Classifier,
    ask: &AskRequest,
    steps: Steps<'_>,
    collect: &mut Option<String>,
) -> anyhow::Result<Answered> {
    let mut ask = for_sender(ask.clone(), &request.source, llm)?;
    let control = match steps {
        Steps::Ask(control) => control,
        Steps::Quiet => None,
    };
    validate_prompt(&ask.prompt)?;
    let workflow = chosen_workflow(settings, &ask)?;
    let recommendation = recommend(settings, llm, &ask, classifier).await;
    let (provider_name, provider) = choose_provider(settings, llm, &ask, recommendation)?;
    let primary = Target { name: provider_name, provider, settings: tuned(settings, provider, false) };

    let base = settings.system_prompt.as_deref().unwrap_or(DEFAULT_SYSTEM_PROMPT);
    let mut system = system_prompt(base, ask.skill.as_ref());
    // Off by default; when on, a no-op below its threshold and on any failure.
    crate::compaction::apply(
        crate::compaction::Store::global(),
        &settings.context.compaction,
        llm,
        provider,
        &mut ask,
        &mut system,
        control,
    )
    .await;
    if let Some(skill) = &ask.skill {
        tracing::info!(skill = %skill.name, "running skill");
    }
    let adaptive = Budget::plan(&primary.settings, &system, &ask).adaptive;

    let limit = ask.context_chunks.unwrap_or(settings.context_chunks);
    let candidates = if adaptive { (limit * 2).min(64) } else { limit };
    let fallbacks: Vec<Target<'_>> = llm
        .fallbacks_for(provider_name)
        .into_iter()
        .map(|(name, provider)| Target { name, provider, settings: tuned(settings, provider, true) })
        .collect();
    if let Some(control) = control {
        control.step("search", StepKind::Read, "Search the workspace index").await;
    }
    // `None`: no workspace context was asked for, so no pack either.
    let mut pack: Option<Result<ContextPack, String>> = None;
    let mut hits = if candidates == 0 {
        Vec::new()
    } else {
        let search = retrieval_request(&ask, candidates, members);
        // Asked first, built while the search runs.
        let contexts: Vec<Limit> = std::iter::once(&primary)
            .chain(&fallbacks)
            .map(|target| Budget::plan(&target.settings, &system, &ask).context)
            .collect();
        let asked = ask_pack(client, settings, &search.query, &contexts).await;
        let searched = pack::ask_index::<SearchRequest, SearchResults>(client, &search, SEARCH_TIMEOUT).await;
        pack = Some(match (asked, &searched) {
            (Err(why), _) => Err(why),
            // The same service answers both: no reason to wait for the pack.
            (Ok(_), Err(_)) => Err("the index service did not answer the search".into()),
            (Ok(asked), Ok(_)) => asked.receive().await,
        });
        match searched {
            Ok(results) => results.hits,
            Err(e) => {
                tracing::warn!(error = %e, "context search failed; answering without workspace context");
                Vec::new()
            }
        }
    };
    if let Some(found) = &pack {
        let label = match found {
            Ok(pack) => {
                let report = pack::used(pack);
                tracing::info!(
                    items = report.items,
                    left_out = report.omitted,
                    cut_to_fit = report.cut_to_fit,
                    index = %pack.index.status,
                    "using a Context Pack"
                );
                pack::label(&report)
            }
            Err(why) => {
                tracing::info!(reason = %why, "answering without a Context Pack");
                format!("No Context Pack: {why}")
            }
        };
        if let Some(control) = control {
            control.step("pack", StepKind::Read, &label).await;
        }
    }
    let tuning = &settings.context;
    if adaptive && tuning.prefer_modified {
        let dirty = dirty.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        hits = prefer_modified(hits, &dirty);
    }
    if tuning.deduplicate {
        hits = deduplicate(hits);
    }

    if let Some(control) = control {
        control.step("model", StepKind::Network, &format!("Ask {provider_name}")).await;
    }
    let found = pack.as_ref().and_then(|pack| pack.as_ref().ok());
    let mut answer = if workflow != Workflow::Single {
        let run = Run { llm, settings, ask: &ask, hits: &hits, pack: found, system: &system, workflow };
        workflow::run(&run).await?
    } else {
        open_with_fallback(primary, fallbacks, &system, &ask, &hits, found, FIRST_RESPONSE_TIMEOUT).await?
    };
    let mut delta = answer.first.take();
    while let Some(text) = delta {
        let text = text?;
        if let Some(collected) = collect.as_mut() {
            collected.push_str(&text);
        }
        client.reply(request, &AskChunk { text }).await?;
        delta = answer.rest.next().await;
    }
    // Read once the stream has ended: the provider reports usage last.
    let usage = answer.usage.total();
    if let Some(usage) = usage {
        tracing::info!(input_tokens = usage.input_tokens, output_tokens = usage.output_tokens, "provider usage");
    }
    let pack = pack.map(|pack| match pack {
        Ok(pack) if answer.packed => pack::used(&pack),
        Ok(_) => PackUse::not_used("it does not fit the context budget of this model"),
        Err(why) => PackUse::not_used(why),
    });
    let (provider, model, sources, steps) = (answer.provider, answer.model, answer.sources, answer.steps);
    Ok(Answered { done: AskDone { provider, model, sources, steps, usage, pack }, dropped: answer.dropped })
}

/// Asks brok for the Context Pack of `query`, when it can: the error is why
/// there is none.
async fn ask_pack(
    client: &BrokClient,
    settings: &AgentSettings,
    query: &str,
    contexts: &[Limit],
) -> Result<pack::Asked, String> {
    if !settings.context.pack {
        return Err("it is turned off (shards.brok-agent.settings.context.pack)".into());
    }
    if !settings.packs_offered {
        return Err("this brok does not offer Context Packs over the bus: update brok".into());
    }
    let size = pack::size(contexts).ok_or("the context budget is too small for one")?;
    pack::ask(client, query, size, pack::TIMEOUT).await
}

/// Tokens a fallback model is given when nothing says how much it takes:
/// local models usually take far less than hosted ones.
const FALLBACK_INPUT_TOKENS: usize = 6_000;

/// A provider to ask, and the settings its prompt is built with.
pub(crate) struct Target<'a> {
    pub(crate) name: &'a str,
    pub(crate) provider: &'a LlmProvider,
    pub(crate) settings: AgentSettings,
}

/// The settings with the token budget of this provider: the smaller of the
/// provider's and the configured one. A fallback always has a budget.
pub(crate) fn tuned(settings: &AgentSettings, provider: &LlmProvider, fallback: bool) -> AgentSettings {
    let mut settings = settings.clone();
    let configured = settings.context.max_input_tokens;
    settings.context.max_input_tokens = match (provider.max_input_tokens, configured) {
        (Some(model), Some(configured)) => Some(model.min(configured)),
        (Some(model), None) => Some(model),
        (None, configured) if fallback => {
            Some(configured.map_or(FALLBACK_INPUT_TOKENS, |c| c.min(FALLBACK_INPUT_TOKENS)))
        }
        (None, configured) => configured,
    };
    settings
}

pub(crate) type Deltas = Pin<Box<dyn Stream<Item = Result<String, LlmError>> + Send>>;

/// An answer that has started.
pub(crate) struct Opened {
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) sources: Vec<SourceRef>,
    /// Whether the Context Pack is in the prompt.
    pub(crate) packed: bool,
    /// Found context that was left out because the window was full.
    pub(crate) dropped: Option<ContextDropped>,
    pub(crate) first: Option<Result<String, LlmError>>,
    pub(crate) rest: Deltas,
    /// The model calls of a workflow; empty for a single answer.
    pub(crate) steps: Vec<RunStep>,
    /// The tokens the provider reports, complete once `rest` has ended. A
    /// workflow adds its earlier calls.
    pub(crate) usage: Meter,
}

/// A prompt ready to send to one provider.
pub(crate) struct Prepared {
    pub(crate) name: String,
    pub(crate) client: LlmClient,
    pub(crate) messages: Vec<Message>,
    pub(crate) sources: Vec<SourceRef>,
    /// Whether the Context Pack is in the prompt.
    pub(crate) packed: bool,
    /// Found context that was left out because the window was full.
    pub(crate) dropped: Option<ContextDropped>,
}

/// How long a model that has a next one in line may send nothing before it is
/// given up on.
const FIRST_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

/// Asks `primary`, then each of `fallbacks` in order, moving on only when one
/// fails before answering in a way [`LlmError::trigger`] names: out of quota,
/// unreachable or silent for `wait`. The last one is waited for without that
/// limit, so an answer without fallbacks is asked for as before.
async fn open_with_fallback(
    primary: Target<'_>,
    fallbacks: Vec<Target<'_>>,
    system: &str,
    ask: &AskRequest,
    hits: &[SearchHit],
    pack: Option<&ContextPack>,
    wait: Duration,
) -> anyhow::Result<Opened> {
    let mut targets = fallbacks;
    targets.insert(0, primary);
    let mut passed: Vec<String> = Vec::new();
    let mut position = 0;
    loop {
        // In range: `primary` is first, and the last one returns.
        let target = &targets[position];
        let next = targets.get(position + 1);
        let error = match open(target, system, ask, hits, pack, next.map(|_| wait)).await {
            Ok(opened) => return Ok(opened),
            Err(error) => error,
        };
        match (error.trigger(), next) {
            (Some(trigger), Some(next)) => {
                tracing::warn!(
                    provider = target.name,
                    fallback = next.name,
                    "{}; asking the fallback",
                    trigger.describe()
                );
                passed.push(format!("`{}` {}", target.name, trigger.describe()));
                position += 1;
            }
            _ => {
                let failure = explain(&error, target.name, target.provider);
                return Err(match passed.is_empty() {
                    true => anyhow::anyhow!(failure),
                    false => anyhow::anyhow!("{}, and the fallback failed: {failure}", passed.join(", ")),
                });
            }
        }
    }
}

/// Builds the prompt for `target`, sends it and waits for the answer to
/// start, so that a refusal can still be answered by another model.
async fn open(
    target: &Target<'_>,
    system: &str,
    ask: &AskRequest,
    hits: &[SearchHit],
    pack: Option<&ContextPack>,
    limit: Option<Duration>,
) -> Result<Opened, LlmError> {
    start_within(prepare(target, system, ask, hits, pack)?, limit).await
}

/// Fits the prompt to what `target` takes.
pub(crate) fn prepare(
    target: &Target<'_>,
    system: &str,
    ask: &AskRequest,
    hits: &[SearchHit],
    pack: Option<&ContextPack>,
) -> Result<Prepared, LlmError> {
    let settings = &target.settings;
    let mut provider = target.provider.clone();
    if settings.context.max_input_tokens.is_some() && provider.max_tokens.is_none() {
        provider.max_tokens = settings.context.reserved_output_tokens;
    }
    let model = LlmClient::new(&provider)?;

    let budget = Budget::plan(settings, system, ask);
    let (context, packed) = assemble_with(hits, pack, budget.context);
    if context.redactions > 0 {
        tracing::info!(count = context.redactions, "redacted secrets from the context");
    }
    let dropped = crate::context::dropped(budget.context, hits, pack, context.text.is_empty());
    if let Some(dropped) = &dropped {
        // A zero context is a decision the user should be able to see, not a silent absence.
        tracing::warn!(
            provider = target.name,
            reason = %dropped.reason,
            budget_tokens = dropped.budget_tokens,
            dropped_tokens = dropped.dropped_tokens,
            search_results = dropped.parts.iter().find(|p| p.part == "search_results").map_or(0, |p| p.items),
            context_pack = dropped.parts.iter().any(|p| p.part == "context_pack"),
            "context_dropped: the prompt window is full, so no workspace context was sent"
        );
    }
    let history = history_messages(&ask.history, budget.history);
    let usage = budget.usage_of(system, &history, &ask.prompt, &context.text);
    tracing::info!(
        provider = target.name,
        estimated_prompt_tokens = usage.total(),
        system = usage.system,
        history = usage.history,
        question = usage.question,
        context = usage.context,
        budget = budget.max_input_tokens,
        sources = context.sources.len(),
        context_pack = packed,
        "prompt assembled"
    );
    let mut messages = vec![Message::system(system)];
    messages.extend(history);
    messages.push(Message::user(user_message(&ask.prompt, &context.text, dropped.is_some())));
    Ok(Prepared { name: target.name.to_owned(), client: model, messages, sources: context.sources, packed, dropped })
}

/// Sends a prepared prompt and waits for the answer to start.
pub(crate) async fn start(prepared: Prepared) -> Result<Opened, LlmError> {
    start_within(prepared, None).await
}

/// [`start`], giving up on a server that sends nothing for `limit`.
async fn start_within(prepared: Prepared, limit: Option<Duration>) -> Result<Opened, LlmError> {
    let usage = prepared.client.meter();
    let mut rest: Deltas = Box::pin(prepared.client.stream_within(&prepared.messages, limit).await?);
    let first = match rest.next().await {
        Some(Err(error)) if error.trigger().is_some() => return Err(error),
        first => first,
    };
    Ok(Opened {
        provider: prepared.name,
        model: prepared.client.model().to_owned(),
        sources: prepared.sources,
        packed: prepared.packed,
        dropped: prepared.dropped,
        first,
        rest,
        steps: Vec::new(),
        usage,
    })
}

/// Earlier turns kept for a follow-up question.
const MAX_HISTORY_TURNS: usize = 12;
/// Character budget for earlier turns when no token budget is configured.
const MAX_HISTORY_CHARS: usize = 12_000;
/// Prompts shorter than this are treated as follow-ups for retrieval.
const FOLLOW_UP_CHARS: usize = 40;
/// Tokens of the fixed framing around the context and the question.
const FRAMING_TOKENS: usize = 16;

/// How the prompt is split between its parts.
#[derive(Debug, Clone, Copy)]
struct Budget {
    /// Limit of the conversation history.
    history: Limit,
    /// Limit of the retrieved context.
    context: Limit,
    /// Whole-prompt budget, when one is configured.
    max_input_tokens: Option<usize>,
    /// Retrieve extra candidates and keep the best that fit.
    adaptive: bool,
}

impl Budget {
    /// Without `max_input_tokens` the legacy character limits apply. With it,
    /// the fixed parts (system prompt, skill, question) are paid first, then
    /// history up to `max_history_tokens`, and retrieved context gets the rest.
    fn plan(settings: &AgentSettings, system: &str, ask: &AskRequest) -> Self {
        let tuning = &settings.context;
        let Some(max) = tuning.max_input_tokens else {
            return Self {
                history: Limit::Chars(MAX_HISTORY_CHARS),
                context: Limit::Chars(settings.max_context_chars),
                max_input_tokens: None,
                adaptive: false,
            };
        };
        let fixed = estimate_message(system) + estimate_message(&ask.prompt) + FRAMING_TOKENS;
        let remaining = max.saturating_sub(fixed);
        let history = Limit::Tokens(tuning.max_history_tokens.min(remaining));
        let kept: usize = history_messages(&ask.history, history).iter().map(|m| estimate_message(&m.content)).sum();
        Self {
            history,
            context: Limit::Tokens(remaining.saturating_sub(kept)),
            max_input_tokens: Some(max),
            adaptive: tuning.adaptive_retrieval,
        }
    }

    fn usage_of(&self, system: &str, history: &[Message], prompt: &str, context: &str) -> TokenUsage {
        TokenUsage {
            system: estimate_message(system),
            history: history.iter().map(|m| estimate_message(&m.content)).sum(),
            question: estimate_message(prompt) + FRAMING_TOKENS,
            context: estimate_tokens(context),
        }
    }
}

fn estimate_message(text: &str) -> usize {
    estimate_tokens(text) + MESSAGE_OVERHEAD_TOKENS
}

/// Ends a message that was cut to fit the history limit.
const SHORTENED: &str = "\n[shortened]";
/// Stands in for an earlier answer that does not fit.
const OMITTED: &str = "[earlier answer omitted]";

/// Starts the history when turns were left out: `[N earlier turns not
/// included]` and a line break. `brok chat` puts the same note on the first
/// turn it sends once it has dropped turns itself.
fn left_out_note(turns: usize) -> String {
    let plural = if turns == 1 { "" } else { "s" };
    format!("[{turns} earlier turn{plural} not included]\n")
}

/// The count of a [`left_out_note`] at the start of `text`, and the text
/// after it.
fn strip_left_out_note(text: &str) -> Option<(usize, &str)> {
    let (count, rest) = text.strip_prefix('[')?.split_once(' ')?;
    let count: usize = count.parse().ok()?;
    let rest = rest
        .strip_prefix("earlier turns not included]\n")
        .or_else(|| rest.strip_prefix("earlier turn not included]\n"))?;
    Some((count, rest))
}

/// The conversation so far as chat messages, oldest first, within the turn
/// count and `limit`.
///
/// What users decide is mostly in their short questions, and long answers
/// should not push it out. In order: the newest question, then earlier
/// questions, then the newest answer (shortened if needed, never below half
/// the limit for lack of earlier questions), then earlier answers that still
/// fit. Roles keep alternating: an answer left out is replaced by a note, and
/// an answer is never sent without its question. Turns left out entirely,
/// here or already by the client, are counted in a [`left_out_note`] at the
/// start of the first message, paid from `limit` like the rest.
fn history_messages(history: &[ChatTurn], limit: Limit) -> Vec<Message> {
    let mut turns: Vec<(ChatRole, &str)> = history.iter().map(|t| (t.role, t.content.as_str())).collect();
    let mut left_out = 0;
    if let Some((ChatRole::User, first)) = turns.first_mut()
        && let Some((count, rest)) = strip_left_out_note(first)
    {
        left_out = count;
        *first = rest;
    }

    let (messages, kept) = fit_history(&turns, limit);
    if messages.is_empty() || left_out + turns.len() == kept {
        return messages;
    }
    // Room for the longest note this can need, so it always fits.
    let room = limit.amount().saturating_sub(limit.cost(&left_out_note(left_out + turns.len())));
    let (mut messages, kept) = fit_history(&turns, limit.with_amount(room));
    if let Some(first) = messages.first_mut().filter(|_| left_out + turns.len() > kept) {
        first.content = format!("{}{}", left_out_note(left_out + turns.len() - kept), first.content);
    }
    messages
}

/// [`history_messages`] without the note, and how many turns the messages
/// stand for.
fn fit_history(history: &[(ChatRole, &str)], limit: Limit) -> (Vec<Message>, usize) {
    // Each exchange: its question, its answer, and the turns they came from.
    let mut exchanges: Vec<(&str, Option<String>, usize)> = Vec::new();
    for &(role, content) in &history[history.len().saturating_sub(MAX_HISTORY_TURNS)..] {
        match (role, exchanges.last_mut()) {
            (ChatRole::User, _) => exchanges.push((content, None, 1)),
            (ChatRole::Assistant, Some((_, Some(answer), turns))) => {
                answer.push_str("\n\n");
                answer.push_str(content);
                *turns += 1;
            }
            (ChatRole::Assistant, Some((_, answer, turns))) => {
                *answer = Some(content.to_owned());
                *turns += 1;
            }
            (ChatRole::Assistant, None) => {} // its question is no longer here
        }
    }
    let Some(((question, answer, newest_turns), earlier)) = exchanges.split_last() else { return (Vec::new(), 0) };

    let max = limit.amount();
    let reserved = answer.as_deref().map_or(0, |a| limit.cost(a).min(max / 2));
    let Some(question) = shorten(question, limit, max - reserved) else { return (Vec::new(), 0) };
    let mut used = limit.cost(&question) + reserved;

    // Earlier questions, newest first, each with at least a note as answer.
    let mut kept: Vec<Option<(&str, Option<&str>)>> = vec![None; earlier.len()];
    for (slot, (question, answer, _)) in kept.iter_mut().zip(earlier).rev() {
        let note = answer.as_deref().map(|a| if limit.cost(a) <= limit.cost(OMITTED) { a } else { OMITTED });
        let cost = limit.cost(question) + note.map_or(0, |n| limit.cost(n));
        if used + cost <= max {
            used += cost;
            *slot = Some((question, note));
        }
    }

    let answer = match answer {
        Some(answer) => {
            let Some(answer) = shorten(answer, limit, max - (used - reserved)) else { return (Vec::new(), 0) };
            used = used - reserved + limit.cost(&answer);
            Some(answer)
        }
        None => None,
    };

    // Earlier answers in full where they still fit.
    for (slot, (_, full, _)) in kept.iter_mut().zip(earlier).rev() {
        let (Some((_, Some(note))), Some(full)) = (slot, full.as_deref()) else { continue };
        let extra = limit.cost(full).saturating_sub(limit.cost(note));
        if used + extra <= max {
            used += extra;
            *note = full;
        }
    }

    let mut messages = Vec::new();
    let mut turns = *newest_turns;
    for ((question, answer), (_, _, from)) in kept.into_iter().zip(earlier).filter_map(|(k, e)| Some((k?, e))) {
        messages.push(Message::user(question));
        messages.extend(answer.map(Message::assistant));
        turns += from;
    }
    messages.push(Message::user(&question));
    messages.extend(answer.as_deref().map(Message::assistant));
    (messages, turns)
}

/// `text` if it costs at most `room`, else its longest beginning that does
/// together with the [`SHORTENED`] note. `None` when not even that fits.
fn shorten(text: &str, limit: Limit, room: usize) -> Option<String> {
    if room == 0 {
        return None;
    }
    if limit.cost(text) <= room {
        return Some(text.to_owned());
    }
    let ends: Vec<usize> = text.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
    let cut = |chars: usize| format!("{}{SHORTENED}", &text[..ends[chars - 1]]);
    // The cost grows with the length: find the longest beginning that fits.
    let (mut fits, mut too_long) = (0, ends.len() + 1);
    while too_long - fits > 1 {
        let middle = usize::midpoint(fits, too_long);
        if limit.cost(&cut(middle)) <= room {
            fits = middle;
        } else {
            too_long = middle;
        }
    }
    (fits > 0).then(|| cut(fits))
}

/// What to search the index for. A short follow-up ("and where is it
/// tested?") carries little meaning alone, so the last user question is
/// prepended.
fn retrieval_query(prompt: &str, history: &[ChatTurn]) -> String {
    let last_question = history.iter().rev().find(|t| t.role == ChatRole::User);
    match last_question {
        Some(turn) if prompt.chars().count() < FOLLOW_UP_CHARS => format!("{} {prompt}", turn.content),
        _ => prompt.to_owned(),
    }
}

/// The system prompt, with a skill's instructions appended when the request
/// runs under one (`brok skill run`). Skills are local files the user
/// installed, but their text is still steering, not authority: the base
/// prompt comes first.
fn system_prompt(base: &str, skill: Option<&SkillInvocation>) -> String {
    match skill {
        Some(skill) => format!(
            "{base}\n\nFollow the skill below for this request. The user message is the input to apply it to. \
             If a step needs information or tools you do not have, say what is missing instead of inventing it.\n\n{}",
            skill.instructions.trim()
        ),
        None => base.to_owned(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn turn(role: ChatRole, content: &str) -> ChatTurn {
        ChatTurn { role, content: content.into() }
    }

    #[test]
    fn retrieval_widens_to_the_members_only_when_there_are_some() {
        let ask: AskRequest = serde_json::from_str(r#"{"prompt":"where is the invoice total computed?"}"#).unwrap();
        assert_eq!(retrieval_request(&ask, 8, false).scope, SearchScope::Repository);
        let wide = retrieval_request(&ask, 16, true);
        assert_eq!((wide.scope, wide.limit), (SearchScope::Workspace, 16));
    }

    #[test]
    fn history_keeps_the_newest_turns_in_order() {
        let history: Vec<ChatTurn> = (0..20)
            .map(|i| turn(if i % 2 == 0 { ChatRole::User } else { ChatRole::Assistant }, &format!("m{i}")))
            .collect();
        let messages = history_messages(&history, Limit::Chars(MAX_HISTORY_CHARS));
        assert_eq!(messages.len(), MAX_HISTORY_TURNS);
        assert_eq!(messages.first().unwrap().content, "[8 earlier turns not included]\nm8");
        assert_eq!(messages.last().unwrap(), &Message::assistant("m19"));
        assert_eq!(messages[0].role, crate::llm::Role::User);
    }

    #[test]
    fn history_respects_the_character_budget() {
        let big = "x".repeat(MAX_HISTORY_CHARS - 10);
        let history = vec![turn(ChatRole::User, &big), turn(ChatRole::Assistant, "short answer")];
        // A huge question is cut to leave room for its short answer.
        let messages = history_messages(&history, Limit::Chars(1_000));
        assert_eq!(messages.len(), 2);
        assert!(messages[0].content.ends_with(SHORTENED));
        assert_eq!(messages[1], Message::assistant("short answer"));
        assert_eq!(messages.iter().map(|m| m.content.chars().count()).sum::<usize>(), 1_000);
        assert!(history_messages(&[], Limit::Chars(1)).is_empty());
        assert!(history_messages(&history, Limit::Chars(0)).is_empty(), "history turned off");
    }

    #[test]
    fn a_long_last_answer_is_shortened_instead_of_dropping_the_history() {
        let history = vec![
            turn(ChatRole::User, "we keep the retry limit at 3"),
            turn(ChatRole::Assistant, &"b".repeat(2_000)),
            turn(ChatRole::User, "show the client"),
            turn(ChatRole::Assistant, &"a".repeat(9_000)),
        ];
        let messages = history_messages(&history, Limit::Tokens(1_200));
        assert_eq!(messages[0], Message::user("we keep the retry limit at 3"));
        assert_eq!(messages[1], Message::assistant(OMITTED));
        assert_eq!(messages[2], Message::user("show the client"));
        assert!(messages[3].content.starts_with("aaa") && messages[3].content.ends_with(SHORTENED));
        assert!(estimate_tokens(&messages[3].content) > 1_100, "the newest answer gets the room left");
    }

    #[test]
    fn earlier_answers_return_when_there_is_room_for_them() {
        let history = vec![
            turn(ChatRole::User, "one"),
            turn(ChatRole::Assistant, &"x".repeat(500)),
            turn(ChatRole::User, "two"),
            turn(ChatRole::Assistant, &"y".repeat(100)),
        ];
        let all = history_messages(&history, Limit::Chars(606));
        assert_eq!(all.len(), 4);
        assert_eq!(all[1].content.len(), 500);
        let less = history_messages(&history, Limit::Chars(605));
        assert_eq!(less[1], Message::assistant(OMITTED));
        assert_eq!(less[3].content.len(), 100);
    }

    /// Whatever the sizes and the limit: within it, alternating, in order,
    /// starting with a question, and every turn left out counted in the note,
    /// including turns the client already dropped.
    #[test]
    fn history_stays_within_its_limit_and_well_formed() {
        for size in [0, 1, 20, 300, 5_000] {
            for (exchanges, from_client) in [(15, 0), (3, 0), (6, 0), (6, 7), (15, 1)] {
                let mut history: Vec<ChatTurn> = (0..exchanges)
                    .flat_map(|n| {
                        [
                            turn(ChatRole::User, &format!("{n} é {}", "q".repeat(size / 7))),
                            turn(ChatRole::Assistant, &"ã".repeat(size + n)),
                        ]
                    })
                    .collect();
                if from_client > 0 {
                    // Like `brok chat` once it has dropped turns itself.
                    history[0].content = format!("{}{}", left_out_note(from_client), history[0].content);
                } else if exchanges == 15 {
                    // A window that starts in the middle of an exchange.
                    history.remove(0);
                }
                let total = from_client + history.len();
                for amount in [0, 1, 5, 12, 13, 25, 40, 150, 1_200, 12_000, 1_000_000] {
                    for limit in [Limit::Chars(amount), Limit::Tokens(amount)] {
                        let case = format!("{size} {exchanges} {from_client} {limit:?}");
                        let mut messages = history_messages(&history, limit);
                        let used: usize = messages.iter().map(|m| limit.cost(&m.content)).sum();
                        assert!(used <= amount, "{case}: {used}");
                        assert!(messages.len() <= MAX_HISTORY_TURNS);
                        for (i, message) in messages.iter().enumerate() {
                            let expected = if i % 2 == 0 { Message::user("") } else { Message::assistant("") };
                            assert_eq!(message.role, expected.role, "{case} at {i}");
                        }
                        // Each message here stands for one turn: the note counts the rest.
                        let left_out = match messages.first_mut() {
                            Some(first) => match strip_left_out_note(&first.content) {
                                Some((count, rest)) => {
                                    first.content = rest.to_owned();
                                    count
                                }
                                None => 0,
                            },
                            None => total,
                        };
                        assert_eq!(left_out + messages.len(), total, "{case}");
                        assert!(messages.iter().all(|m| !m.content.contains("not included]")), "{case}");
                        let numbers: Vec<u32> = messages
                            .iter()
                            .step_by(2)
                            .filter_map(|m| m.content.split(' ').next()?.parse().ok())
                            .collect();
                        assert_eq!(numbers.len(), messages.len().div_ceil(2), "{case}");
                        assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_left_out_note_reads_back() {
        assert_eq!(left_out_note(1), "[1 earlier turn not included]\n");
        assert_eq!(strip_left_out_note(&format!("{}q", left_out_note(1))), Some((1, "q")));
        assert_eq!(strip_left_out_note(&format!("{}q", left_out_note(40))), Some((40, "q")));
        assert_eq!(strip_left_out_note("[shortened] q"), None);
        assert_eq!(strip_left_out_note("[x earlier turns not included]\nq"), None);
    }

    #[test]
    fn a_client_note_survives_when_its_turn_is_kept() {
        let history = vec![
            turn(ChatRole::User, &format!("{}one", left_out_note(4))),
            turn(ChatRole::Assistant, "first"),
            turn(ChatRole::User, "two"),
            turn(ChatRole::Assistant, "second"),
        ];
        let messages = history_messages(&history, Limit::Chars(MAX_HISTORY_CHARS));
        assert_eq!(messages[0], Message::user("[4 earlier turns not included]\none"));
        assert_eq!(messages.len(), 4);
        // Too small for the first exchange: its two turns join the count.
        let messages = history_messages(&history, Limit::Chars(45));
        assert_eq!(messages, [Message::user("[6 earlier turns not included]\ntwo"), Message::assistant("second")]);
    }

    #[test]
    fn follow_ups_reuse_the_last_question_for_retrieval() {
        let history = vec![turn(ChatRole::User, "how are tokens rotated"), turn(ChatRole::Assistant, "...")];
        assert_eq!(retrieval_query("and the tests?", &history), "how are tokens rotated and the tests?");
        let long = "explain the whole shard install flow in detail please";
        assert_eq!(retrieval_query(long, &history), long);
        assert_eq!(retrieval_query("hi", &[]), "hi");
    }

    #[test]
    fn skills_extend_the_system_prompt() {
        assert_eq!(system_prompt("base", None), "base");
        let skill = SkillInvocation { name: "tdd".into(), instructions: "# Skill: tdd\nRed first.".into() };
        let prompt = system_prompt("base", Some(&skill));
        assert!(prompt.starts_with("base\n\n"));
        assert!(prompt.ends_with("Red first."));
    }

    fn hit(path: &str, content: &str) -> SearchHit {
        SearchHit {
            chunk_id: format!("{path}#1"),
            partition: "root".into(),
            path: path.into(),
            language: "rust".into(),
            kind: "function".into(),
            symbol: Some("route".into()),
            signature: None,
            start_line: 10,
            end_line: 20,
            score: 1.0,
            content: content.into(),
        }
    }

    #[test]
    fn renders_hits_with_metadata() {
        let ctx = assemble_context(&[hit("src/bus.rs", "fn route() {}\n")], 10_000);
        assert_eq!(ctx.text, "### src/bus.rs:10-20 (route)\n```rust\nfn route() {}\n```\n\n");
        assert_eq!(ctx.sources.len(), 1);
        assert_eq!(ctx.sources[0].symbol.as_deref(), Some("route"));
    }

    #[test]
    fn respects_the_budget() {
        let hits = vec![hit("a.rs", &"a".repeat(100)), hit("b.rs", &"b".repeat(100))];
        let ctx = assemble_context(&hits, 180);
        assert_eq!(ctx.sources.len(), 1);
        assert!(ctx.text.contains("a.rs") && !ctx.text.contains("b.rs"));
    }

    #[test]
    fn truncates_a_single_oversized_hit() {
        let ctx = assemble_context(&[hit("a.rs", &"x".repeat(1_000))], 100);
        assert_eq!(ctx.sources.len(), 1);
        assert!(ctx.text.chars().count() < 120);
    }

    #[test]
    fn redacts_context() {
        let ctx = assemble_context(&[hit("cfg.rs", "const KEY: &str = \"AKIAABCDEFGHIJKLMNOP\";")], 10_000);
        assert_eq!(ctx.redactions, 1);
        assert!(!ctx.text.contains("AKIA"));
    }

    fn ask(prompt: &str) -> AskRequest {
        AskRequest {
            prompt: prompt.into(),
            provider: None,
            context_chunks: None,
            skill: None,
            history: Vec::new(),
            workflow: None,
        }
    }

    fn token_settings(max: usize) -> AgentSettings {
        let mut s = AgentSettings::default();
        s.context.max_input_tokens = Some(max);
        s
    }

    /// A model server that gives one fixed response and keeps what it got.
    pub(crate) async fn model_server(response: String) -> (LlmProvider, Arc<std::sync::Mutex<String>>) {
        slow_model_server(response, Duration::ZERO).await
    }

    /// [`model_server`] that thinks for `delay` before it answers.
    async fn slow_model_server(response: String, delay: Duration) -> (LlmProvider, Arc<std::sync::Mutex<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = LlmProvider {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "m".into(),
            api_key_env: None,
            temperature: None,
            max_tokens: None,
            max_input_tokens: None,
            ..Default::default()
        };
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let kept = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                // Headers, then as much body as they announce.
                loop {
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        let length = head.lines().find_map(|l| l.strip_prefix("content-length: "));
                        length.and_then(|l| l.trim().parse::<usize>().ok()).is_none_or(|l| body.len() >= l)
                    });
                    if read == 0 || complete {
                        break;
                    }
                }
                *kept.lock().unwrap() = String::from_utf8_lossy(&request).into_owned();
                tokio::time::sleep(delay).await;
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (provider, seen)
    }

    pub(crate) fn reply(status: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    pub(crate) fn streamed(data: &str) -> String {
        reply("200 OK", &format!("data: {data}\n\ndata: [DONE]\n\n"))
    }

    async fn ask_with(primary: &LlmProvider, fallback: Option<&LlmProvider>) -> anyhow::Result<(String, String)> {
        let chain: Vec<(&str, &LlmProvider)> = fallback.into_iter().map(|f| ("local", f)).collect();
        ask_chain(primary, &chain, Duration::from_secs(30)).await
    }

    async fn ask_chain(
        primary: &LlmProvider,
        chain: &[(&str, &LlmProvider)],
        wait: Duration,
    ) -> anyhow::Result<(String, String)> {
        let settings = AgentSettings::default();
        let target =
            |name, provider, is_fallback| Target { name, provider, settings: tuned(&settings, provider, is_fallback) };
        // More context than a fallback model is given.
        let hits = vec![hit("a.rs", &"a".repeat(15_000)), hit("b.rs", &"b".repeat(8_000))];
        let mut opened = open_with_fallback(
            target("hosted", primary, false),
            chain.iter().map(|&(name, provider)| target(name, provider, true)).collect(),
            "sys",
            &ask("q"),
            &hits,
            None,
            wait,
        )
        .await?;
        let mut text = String::new();
        let mut delta = opened.first.take();
        while let Some(piece) = delta {
            text.push_str(&piece?);
            delta = opened.rest.next().await;
        }
        Ok((opened.provider, text))
    }

    #[tokio::test]
    async fn a_model_out_of_quota_hands_over_to_the_fallback_with_a_smaller_prompt() {
        let answer = streamed(r#"{"choices":[{"delta":{"content":"from here"}}]}"#);
        for refusal in
            [reply("429 Too Many Requests", "slow down"), streamed(r#"{"error":{"message":"Rate limit reached"}}"#)]
        {
            let (hosted, sent_hosted) = model_server(refusal).await;
            let (local, sent_local) = model_server(answer.clone()).await;
            let got = ask_with(&hosted, Some(&local)).await.unwrap();
            assert_eq!(got, ("local".to_owned(), "from here".to_owned()));
            let (big, small) = (sent_hosted.lock().unwrap().len(), sent_local.lock().unwrap().len());
            assert!(small < FALLBACK_INPUT_TOKENS * 4 && small < big, "{small} of {big}");
        }
    }

    /// A provider nothing listens for: the port was just free.
    fn nobody_listening() -> LlmProvider {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        LlmProvider { base_url: format!("http://127.0.0.1:{port}/v1"), model: "m".into(), ..Default::default() }
    }

    /// A server that takes the request and then says nothing; with `headers`,
    /// only after announcing a streamed answer. Keeps it open until dropped.
    async fn silent_server(headers: bool) -> (LlmProvider, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let _ = socket.read(&mut buffer).await;
            if headers {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
            }
            std::future::pending::<()>().await;
        });
        (LlmProvider { base_url: url, model: "m".into(), ..Default::default() }, server)
    }

    fn words(text: &str) -> String {
        streamed(&format!(r#"{{"choices":[{{"delta":{{"content":"{text}"}}}}]}}"#))
    }

    #[tokio::test]
    async fn quota_errors_move_down_the_chain() {
        let (hosted, _) = model_server(reply("402 Payment Required", "")).await;
        let (first, _) = model_server(reply("429 Too Many Requests", "")).await;
        let (second, _) = model_server(words("second")).await;
        let got = ask_chain(&hosted, &[("a", &first), ("b", &second)], Duration::from_secs(30)).await.unwrap();
        assert_eq!(got, ("b".to_owned(), "second".to_owned()));
    }

    #[tokio::test]
    async fn an_unreachable_model_moves_down_the_chain() {
        let (gateway, _) = model_server(reply("502 Bad Gateway", "")).await;
        let (unavailable, _) = model_server(reply("503 Service Unavailable", "loading model")).await;
        // The connection closes without a response.
        let (hangs_up, _) = model_server(String::new()).await;
        for primary in [nobody_listening(), gateway, unavailable, hangs_up] {
            let gone = nobody_listening();
            let (second, _) = model_server(words("second")).await;
            let got = ask_chain(&primary, &[("a", &gone), ("b", &second)], Duration::from_secs(30)).await.unwrap();
            assert_eq!(got, ("b".to_owned(), "second".to_owned()), "{}", primary.base_url);
        }
    }

    #[tokio::test]
    async fn a_silent_model_times_out_and_moves_down_the_chain() {
        let wait = Duration::from_millis(300);
        let (request_timeout, _) = model_server(reply("408 Request Timeout", "")).await;
        let (gateway_timeout, _) = model_server(reply("504 Gateway Timeout", "")).await;
        let (mute, mute_server) = silent_server(false).await;
        let (stalled, stalled_server) = silent_server(true).await;
        for primary in [request_timeout, gateway_timeout, mute, stalled] {
            let (local, _) = model_server(words("from here")).await;
            let chain = [("local", &local)];
            let asked = ask_chain(&primary, &chain, wait);
            let got = tokio::time::timeout(Duration::from_secs(20), asked).await.expect("gave up waiting").unwrap();
            assert_eq!(got, ("local".to_owned(), "from here".to_owned()));
        }
        mute_server.abort();
        stalled_server.abort();
    }

    #[tokio::test]
    async fn the_last_model_is_waited_for_without_the_limit() {
        let (slow, _) = slow_model_server(words("slow"), Duration::from_millis(600)).await;
        let got = ask_chain(&nobody_listening(), &[("local", &slow)], Duration::from_millis(100)).await.unwrap();
        assert_eq!(got, ("local".to_owned(), "slow".to_owned()));
    }

    #[tokio::test]
    async fn a_chain_that_runs_out_says_what_happened_to_each_model() {
        let (limited, _) = model_server(reply("429 Too Many Requests", "")).await;
        let (gone, last) = (nobody_listening(), nobody_listening());
        let error = ask_chain(&limited, &[("a", &gone), ("b", &last)], Duration::from_secs(30)).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains("`hosted` is out of quota or rate limited, `a` cannot be reached"), "{error}");
        assert!(error.contains("cannot reach the model `b`"), "{error}");

        // An error that is none of the triggers ends the chain where it is.
        let (broken, _) = model_server(reply("404 Not Found", "")).await;
        let (spare, asked) = model_server(words("x")).await;
        let error = ask_chain(&limited, &[("a", &broken), ("b", &spare)], Duration::from_secs(30)).await.unwrap_err();
        assert!(error.to_string().contains("has no model"), "{error}");
        assert!(asked.lock().unwrap().is_empty(), "the next one was not asked");
    }

    #[tokio::test]
    async fn only_the_triggers_switch_and_only_with_a_fallback() {
        let (local, asked) = model_server(streamed(r#"{"choices":[{"delta":{"content":"x"}}]}"#)).await;
        let (broken, _) = model_server(reply("500 Internal Server Error", "boom")).await;
        let error = ask_with(&broken, Some(&local)).await.unwrap_err().to_string();
        assert!(error.contains("HTTP 500"), "{error}");
        assert!(asked.lock().unwrap().is_empty(), "the fallback was not asked");

        let (limited, _) = model_server(reply("429 Too Many Requests", "")).await;
        let error = ask_with(&limited, None).await.unwrap_err().to_string();
        assert!(error.contains("HTTP 429") && !error.contains("fallback"), "{error}");

        let error = ask_with(&limited, Some(&broken)).await.unwrap_err().to_string();
        assert!(error.contains("`hosted` is out of quota") && error.contains("HTTP 500"), "{error}");
    }

    #[test]
    fn each_provider_gets_its_own_budget() {
        let provider = |max_input_tokens| LlmProvider {
            base_url: "http://localhost/v1".into(),
            model: "m".into(),
            api_key_env: None,
            temperature: None,
            max_tokens: None,
            max_input_tokens,
            ..Default::default()
        };
        let budget = |settings: &AgentSettings, model, fallback| {
            tuned(settings, &provider(model), fallback).context.max_input_tokens
        };
        let unset = AgentSettings::default();
        assert_eq!(budget(&unset, None, false), None, "unchanged without any setting");
        assert_eq!(budget(&unset, None, true), Some(FALLBACK_INPUT_TOKENS));
        assert_eq!(budget(&unset, Some(30_000), true), Some(30_000));
        assert_eq!(budget(&token_settings(2_000), None, true), Some(2_000));
        assert_eq!(budget(&token_settings(50_000), None, true), Some(FALLBACK_INPUT_TOKENS));
        assert_eq!(budget(&token_settings(50_000), Some(8_000), false), Some(8_000));
    }

    #[test]
    fn without_max_input_tokens_the_character_limits_apply() {
        let budget = Budget::plan(&AgentSettings::default(), "sys", &ask("q"));
        assert_eq!(budget.context, Limit::Chars(24_000));
        assert_eq!(budget.history, Limit::Chars(MAX_HISTORY_CHARS));
        assert!(!budget.adaptive && budget.max_input_tokens.is_none());
    }

    #[test]
    fn the_token_budget_pays_fixed_parts_first() {
        let system = "s".repeat(300);
        let budget = Budget::plan(&token_settings(1000), &system, &ask(&"q".repeat(90)));
        let fixed = estimate_message(&system) + estimate_message(&"q".repeat(90)) + FRAMING_TOKENS;
        assert_eq!(budget.context, Limit::Tokens(1000 - fixed));
        assert!(budget.adaptive);
        // A budget smaller than the fixed parts leaves no context, without underflow.
        assert_eq!(Budget::plan(&token_settings(10), &system, &ask("q")).context, Limit::Tokens(0));
    }

    #[test]
    fn history_takes_its_share_before_context() {
        let history = vec![turn(ChatRole::User, &"h".repeat(900)), turn(ChatRole::Assistant, &"a".repeat(300))];
        let mut request = ask("q");
        request.history = history;
        let budget = Budget::plan(&token_settings(2000), "sys", &request);
        // Both turns fit the 1200 token history cap (300 + 100 tokens).
        assert!(matches!(budget.context, Limit::Tokens(n) if n < 2000 - 400));
        let mut tight = token_settings(2000);
        tight.context.max_history_tokens = 150;
        let kept = history_messages(&request.history, Limit::Tokens(150));
        assert_eq!(kept.len(), 2, "the exchange is shortened, not split");
        assert!(kept.iter().map(|m| estimate_tokens(&m.content)).sum::<usize>() <= 150);
        assert_eq!(Budget::plan(&tight, "sys", &request).history, Limit::Tokens(150));
    }

    #[test]
    fn a_big_hit_is_skipped_for_smaller_relevant_ones() {
        let hits = vec![hit("a.rs", &"a".repeat(60)), hit("big.rs", &"b".repeat(3000)), hit("c.rs", &"c".repeat(60))];
        let ctx = assemble_limited(&hits, Limit::Tokens(120));
        let paths: Vec<_> = ctx.sources.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(paths, ["a.rs", "c.rs"]);
        assert!(estimate_tokens(&ctx.text) <= 120);
    }

    #[test]
    fn the_estimated_context_never_exceeds_the_token_limit() {
        let hits = vec![hit("a.rs", &"x".repeat(5000))];
        let ctx = assemble_limited(&hits, Limit::Tokens(50));
        assert_eq!(ctx.sources.len(), 1);
        assert!(estimate_tokens(&ctx.text) <= 55, "{}", estimate_tokens(&ctx.text));
    }

    /// Whatever the budget, the history, the hits and the size of the pack:
    /// with a pack in it the context stays within its limit, the whole prompt
    /// within the token budget, and without one it is what it always was.
    #[test]
    fn a_context_pack_stays_within_the_budget() {
        let big = |c: char, n: usize| c.to_string().repeat(n);
        let mut packed = 0;
        for pack_chars in [10, 900, 2_500, 11_000, 40_000] {
            let items = serde_json::json!([{ "ref": "src/a.rs:1-2", "path": "src/a.rs" }]);
            let pack = crate::pack::tests::pack(&format!("# Context Pack\n{}", big('p', pack_chars)), items);
            for hit_chars in [0, 50, 4_000, 30_000] {
                // Characters that cost a token each stress the estimate most.
                for c in ['x', 'ã'] {
                    let hits: Vec<SearchHit> =
                        ["a.rs", "b.rs", "c.rs"].map(|path| hit(path, &big(c, hit_chars))).into();
                    for turns in [0, 1, 6] {
                        let mut question = ask("why does the session end?");
                        question.history = (0..turns)
                            .flat_map(|n| {
                                [
                                    turn(ChatRole::User, &format!("{n} {}", big('q', 200))),
                                    turn(ChatRole::Assistant, &big('a', 3_000)),
                                ]
                            })
                            .collect();
                        for max in [None, Some(0), Some(100), Some(700), Some(2_000), Some(8_000), Some(100_000)] {
                            let mut settings = AgentSettings::default();
                            settings.context.max_input_tokens = max;
                            let system = "sys".repeat(30);
                            let budget = Budget::plan(&settings, &system, &question);
                            let (context, with) = assemble_with(&hits, Some(&pack), budget.context);
                            let case = format!("{pack_chars} {hit_chars} {c} {turns} {max:?}");
                            if !with {
                                assert_eq!(context, assemble_limited(&hits, budget.context), "{case}");
                                continue;
                            }
                            packed += 1;
                            let cost = budget.context.cost(&context.text);
                            assert!(cost <= budget.context.amount(), "{case}: {cost} of {:?}", budget.context);
                            assert!(context.text.contains("# Context Pack"), "{case}");
                            assert!(context.sources.iter().any(|s| s.path == "src/a.rs"), "{case}");
                            if let Some(max) = max {
                                let history = history_messages(&question.history, budget.history);
                                let usage = budget.usage_of(&system, &history, &question.prompt, &context.text);
                                assert!(usage.total() <= max, "{case}: {} of {max}", usage.total());
                            }
                        }
                    }
                }
            }
        }
        assert!(packed > 200, "most cases have room for a pack: {packed}");
    }

    #[test]
    fn user_message_mentions_missing_context() {
        assert!(user_message("why?", "", false).starts_with("No indexed workspace context"));
        assert!(user_message("why?", "ctx\n\n", false).contains("## Workspace context"));
        // Found and left out is not the same as not found.
        let dropped = user_message("why?", "", true);
        assert!(dropped.contains("left out") && !dropped.contains("No indexed workspace context"), "{dropped}");
    }

    /// A prompt prepared against a window of `max` tokens with `system` as system prompt.
    fn prepared(max: usize, system: &str, hits: &[SearchHit]) -> Prepared {
        let mut settings = AgentSettings::default();
        settings.context.max_input_tokens = Some(max);
        let provider =
            LlmProvider { base_url: "http://127.0.0.1:1/v1".into(), model: "m".into(), ..Default::default() };
        let target = Target { name: "local", provider: &provider, settings: tuned(&settings, &provider, false) };
        prepare(&target, system, &ask("why does the session end?"), hits, None).unwrap()
    }

    /// The guard: retrieved code that is trimmed to nothing because the window is full is reported, with counts, and
    /// the model is not told that nothing matched. Without it the context vanished without a trace.
    #[test]
    fn context_trimmed_to_zero_is_reported_not_silent() {
        let hits = vec![hit("a.rs", &"fn route() {}\n".repeat(200)), hit("b.rs", &"fn other() {}\n".repeat(100))];
        // A long system prompt (a skill, say) takes the whole window: nothing is left for the context.
        let system = "rule ".repeat(400);
        let full = prepared(300, &system, &hits);
        let dropped = full.dropped.expect("the dropped context must be reported");
        assert_eq!(dropped.reason, "window_full");
        assert_eq!(dropped.budget_tokens, 0);
        assert_eq!(dropped.parts.len(), 1);
        assert_eq!((dropped.parts[0].part.as_str(), dropped.parts[0].items), ("search_results", 2));
        let expected: usize = hits.iter().map(|h| estimate_tokens(&h.content)).sum();
        assert_eq!(dropped.dropped_tokens, expected);
        assert!(full.sources.is_empty());
        let text = &full.messages.last().unwrap().content;
        assert!(text.contains("left out") && !text.contains("No indexed workspace context"), "{text}");
        // The report says what was dropped, never the text of it.
        assert!(!serde_json::to_string(&dropped).unwrap().contains("fn route"));

        // Room for the context: nothing is reported.
        let roomy = prepared(20_000, "sys", &hits);
        assert!(roomy.dropped.is_none() && !roomy.sources.is_empty());
        // Nothing found: nothing was dropped, and the model is told that nothing matched.
        let nothing = prepared(300, &system, &[]);
        assert!(nothing.dropped.is_none());
        assert!(nothing.messages.last().unwrap().content.contains("No indexed workspace context matched"));
    }

    /// The notice travels with `agent:ask.done` as one more field, and a client that does not know it still reads
    /// the payload.
    #[test]
    fn the_notice_is_an_extra_field_of_the_done_payload() {
        let done = AskDone { provider: "p".into(), model: "m".into(), ..Default::default() };
        let hits = vec![hit("a.rs", "x")];
        let dropped = crate::context::dropped(Limit::Tokens(0), &hits, None, true);
        let value = serde_json::to_value(AnswerDone { done: done.clone(), context_dropped: dropped }).unwrap();
        assert_eq!(value["context_dropped"]["parts"][0]["part"], "search_results");
        assert_eq!(serde_json::from_value::<AskDone>(value).unwrap(), done);
        let none = serde_json::to_value(AnswerDone { done, context_dropped: None }).unwrap();
        assert!(none.get("context_dropped").is_none());
    }

    /// Benchmark scenarios: the same ranked candidates, assembled with the legacy
    /// character limits and with the token budget. Run with
    /// `cargo test benchmark -- --nocapture` to see the table (docs/benchmarks.md).
    mod benchmark {
        use std::collections::BTreeSet;

        use brok_sdk::prelude::SearchHit;

        use crate::ask::assemble_limited;
        use crate::context::{Limit, deduplicate, estimate_tokens, prefer_modified};

        fn chunk(path: &str, start: u32, end: u32, score: f32, lines: usize) -> SearchHit {
            let content = (start..start + lines as u32)
                .map(|n| format!("    let value_{n} = compute(input_{n}, &config);"))
                .collect::<Vec<_>>()
                .join("\n");
            SearchHit {
                chunk_id: format!("{path}#{start}"),
                partition: "root".into(),
                path: path.into(),
                language: "rust".into(),
                kind: "function".into(),
                symbol: None,
                signature: None,
                start_line: start,
                end_line: end,
                score,
                content,
            }
        }

        struct Outcome {
            relevant: usize,
            sources: usize,
            tokens: usize,
        }

        fn measure(hits: &[SearchHit], limit: Limit, relevant: &BTreeSet<&str>) -> Outcome {
            let context = assemble_limited(hits, limit);
            Outcome {
                relevant: context
                    .sources
                    .iter()
                    .filter(|s| relevant.contains(s.path.as_str()))
                    .map(|s| s.path.as_str())
                    .collect::<BTreeSet<_>>()
                    .len(),
                sources: context.sources.len(),
                tokens: estimate_tokens(&context.text),
            }
        }

        /// Ranked candidates as a search returns them: the top hits are overlapping slices of one
        /// big file, and what the question needs is further down the ranking.
        fn candidates() -> Vec<SearchHit> {
            let mut hits = vec![
                chunk("src/big.rs", 1, 60, 1.00, 60),
                chunk("src/big.rs", 30, 90, 0.98, 60),
                chunk("src/big.rs", 50, 110, 0.96, 60),
                chunk("src/big.rs", 1, 60, 0.95, 60),
            ];
            for (i, path) in ["src/auth.rs", "src/session.rs", "tests/auth.rs", "src/token.rs"].iter().enumerate() {
                hits.push(chunk(path, 10, 30, 0.90 - i as f32 * 0.02, 20));
            }
            for n in 0..8 {
                hits.push(chunk(&format!("src/noise{n}.rs"), 1, 40, 0.5 - n as f32 * 0.01, 40));
            }
            hits
        }

        #[test]
        fn token_budget_keeps_the_relevant_context_in_fewer_tokens() {
            let relevant: BTreeSet<&str> = ["src/auth.rs", "src/session.rs", "tests/auth.rs", "src/token.rs"].into();
            let all = candidates();

            // Legacy: the first 8 chunks, up to 24,000 characters.
            let legacy_hits: Vec<_> = all.iter().take(8).cloned().collect();
            let legacy = measure(&legacy_hits, Limit::Chars(24_000), &relevant);

            // Token-aware: more candidates, overlaps dropped, a 3,000 token context.
            let adaptive = measure(&deduplicate(all.clone()), Limit::Tokens(3_000), &relevant);

            // The same small budget without and with work in progress in src/auth.rs.
            let tight = measure(&deduplicate(all.clone()), Limit::Tokens(1_500), &relevant);
            let dirty: BTreeSet<String> = ["src/auth.rs".to_owned()].into();
            let favored = measure(&deduplicate(prefer_modified(all, &dirty)), Limit::Tokens(1_500), &relevant);

            println!("{:<34} {:>9} {:>8} {:>8}", "scenario", "relevant", "sources", "tokens");
            for (name, o) in [
                ("legacy 8 chunks / 24k chars", &legacy),
                ("tokens 3k + dedup", &adaptive),
                ("tokens 1.5k + dedup", &tight),
                ("tokens 1.5k + dedup + modified", &favored),
            ] {
                println!("{name:<34} {:>6}/4 {:>8} {:>8}", o.relevant, o.sources, o.tokens);
            }

            assert!(adaptive.tokens <= 3_000, "the budget is respected");
            assert!(adaptive.tokens * 10 < legacy.tokens * 7, "at least 30% fewer tokens than the character limits");
            assert!(adaptive.relevant >= legacy.relevant, "nothing relevant is lost");
            assert!(favored.tokens <= 1_500 && favored.relevant >= tight.relevant);
            let first = |hits: Vec<SearchHit>| deduplicate(hits).remove(0).path;
            assert_eq!(first(candidates()), "src/big.rs");
            assert_eq!(
                first(prefer_modified(candidates(), &dirty)),
                "src/auth.rs",
                "the file being changed leads the context"
            );
        }
    }

    /// What truncating the history loses (brokspace/brok-agent#24). A synthetic
    /// conversation states a decision in some questions; each row counts the
    /// decisions still sent to the model. `cargo test history_benchmark --
    /// --nocapture` prints the table (docs/benchmarks.md).
    mod history_benchmark {
        use brok_sdk::prelude::{ChatRole, ChatTurn};

        use super::turn;
        use crate::ask::{MAX_HISTORY_CHARS, estimate_message, history_messages};
        use crate::context::Limit;

        /// Exchanges (of `EXCHANGES`) in which the user states a decision.
        const DECISIONS: [usize; 5] = [1, 5, 10, 15, 19];
        const EXCHANGES: usize = 20;
        /// Turns `brok chat` keeps and sends.
        const CLIENT_TURNS: usize = 12;

        fn conversation(answer_chars: usize) -> Vec<ChatTurn> {
            (1..=EXCHANGES)
                .flat_map(|n| {
                    let question = if DECISIONS.contains(&n) {
                        format!("Decision {n}: we keep the retry limit at {n}. Apply that to the client.")
                    } else {
                        format!("Question {n}: where is this handled and how would you change it?")
                    };
                    [turn(ChatRole::User, &question), turn(ChatRole::Assistant, &"a".repeat(answer_chars))]
                })
                .collect()
        }

        /// Messages kept, decisions among them and their estimated tokens.
        fn measure(history: &[ChatTurn], limit: Limit) -> (usize, usize, usize) {
            let sent = &history[history.len().saturating_sub(CLIENT_TURNS)..];
            let kept = history_messages(sent, limit);
            let decisions = DECISIONS
                .iter()
                .filter(|n| kept.iter().any(|m| m.content.starts_with(&format!("Decision {n}:"))))
                .count();
            (kept.len(), decisions, kept.iter().map(|m| estimate_message(&m.content)).sum())
        }

        #[test]
        fn history_truncation_keeps_few_early_decisions() {
            let limits = [
                ("character limit (default)", Limit::Chars(MAX_HISTORY_CHARS)),
                ("token budget, history 1200", Limit::Tokens(1_200)),
                ("token budget, history 4000", Limit::Tokens(4_000)),
            ];
            println!("{:<28} {:>7} {:>9} {:>10} {:>8}", "limit", "answer", "messages", "decisions", "tokens");
            let mut results = Vec::new();
            for answer in [600, 2_400, 6_000] {
                for (name, limit) in limits {
                    let (messages, decisions, tokens) = measure(&conversation(answer), limit);
                    println!("{name:<28} {answer:>7} {messages:>9} {decisions:>8}/5 {tokens:>8}");
                    results.push((answer, limit, messages, decisions));
                }
            }
            // Every limit keeps what the client's turn cap lets through (the
            // decisions of exchanges 15 and 19), however long the answers are.
            assert!(results.iter().all(|r| r.2 == CLIENT_TURNS && r.3 == 2), "{results:?}");
        }
    }

    #[tokio::test]
    async fn without_the_switches_the_classifier_changes_nothing() {
        let (provider, _) = model_server(String::new()).await;
        let llm = LlmConfig {
            default: "main".into(),
            providers: [("main".to_owned(), provider.clone()), ("other".to_owned(), provider)].into(),
            fallback: Vec::new(),
            fallback_chain: Vec::new(),
            roles: [("reviewer".to_owned(), "other".to_owned())].into(),
        };
        let classifier = Classifier::default();
        assert!(classifier.set(crate::orchestrate::classifier::tests::service(None)).is_ok());
        let ask: AskRequest = serde_json::from_str(r#"{"prompt":"[CodeReview]"}"#).unwrap();
        let named: AskRequest = serde_json::from_str(r#"{"prompt":"[CodeReview]","provider":"main"}"#).unwrap();

        let mut settings = AgentSettings::default();
        for (orchestration, enabled) in [(false, false), (false, true), (true, false)] {
            settings.orchestration.enabled = orchestration;
            settings.orchestration.classifier.enabled = enabled;
            let got = recommend(&settings, &llm, &ask, &classifier).await;
            assert_eq!(got, None, "{orchestration} {enabled}");
            assert_eq!(choose_provider(&settings, &llm, &ask, got).unwrap().0, "main");
        }
        settings.orchestration.enabled = true;
        settings.orchestration.classifier.enabled = true;
        assert_eq!(recommend(&settings, &llm, &named, &classifier).await, None, "a named provider wins");
        let got = recommend(&settings, &llm, &ask, &classifier).await;
        assert_eq!(choose_provider(&settings, &llm, &ask, got).unwrap().0, "other");
    }

    fn shard_llm(roles: &[(&str, &str)]) -> LlmConfig {
        LlmConfig::from_value(&serde_json::json!({
            "default": "main",
            "providers": {
                "main": { "base_url": "http://localhost:1/v1", "model": "m" },
                "other": { "base_url": "http://localhost:2/v1", "model": "o" },
                "agent-cli": { "kind": "cli", "command": "claude" },
            },
            "roles": roles.iter().copied().collect::<std::collections::BTreeMap<_, _>>(),
        }))
        .unwrap()
    }

    /// The provider that answers `request` sent by `sender`.
    fn answering(settings: &AgentSettings, llm: &LlmConfig, sender: &str, request: AskRequest) -> String {
        let request = for_sender(request, sender, llm).unwrap();
        choose_provider(settings, llm, &request, None).unwrap().0.to_owned()
    }

    #[test]
    fn a_shard_gets_its_model_and_everyone_else_the_default() {
        let llm = shard_llm(&[("shard:acme", "other"), ("shard:notes", "agent-cli"), ("reviewer", "other")]);
        let settings = AgentSettings::default();
        let from = |sender: &str| answering(&settings, &llm, sender, ask("q"));
        assert_eq!(from("acme"), "other");
        assert_eq!(from("notes"), "agent-cli", "an agent CLI too");
        for unmapped in ["billing", "operator", "", "acm", "acme-2", "reviewer"] {
            assert_eq!(from(unmapped), "main", "{unmapped}");
        }
        let named = AskRequest { provider: Some("main".into()), ..ask("q") };
        assert_eq!(answering(&settings, &llm, "acme", named), "main", "a named provider wins");
    }

    #[test]
    fn a_shards_model_goes_before_the_orchestration_rules() {
        let llm = shard_llm(&[("shard:acme", "agent-cli"), ("reviewer", "other")]);
        let mut settings = AgentSettings::default();
        settings.orchestration.enabled = true;
        settings.orchestration.rules =
            vec![crate::settings::Rule { skill: None, min_chars: None, role: Role::Reviewer }];
        assert_eq!(answering(&settings, &llm, "billing", ask("q")), "other", "the rule");
        assert_eq!(answering(&settings, &llm, "acme", ask("q")), "agent-cli");
    }

    #[test]
    fn a_shards_model_the_agent_was_not_given_is_an_error_not_the_default() {
        let llm = shard_llm(&[("shard:acme", "waiting-for-trust")]);
        let error = for_sender(ask("q"), "acme", &llm).unwrap_err().to_string();
        assert!(error.contains("llm.roles.shard:acme") && error.contains("brok trust"), "{error}");
        assert!(for_sender(ask("q"), "billing", &llm).unwrap().provider.is_none());
    }

    #[test]
    fn a_request_from_before_workflows_takes_the_single_model_path() {
        let old: AskRequest = serde_json::from_str(r#"{"prompt":"hi","provider":null}"#).unwrap();
        assert_eq!(old.workflow, None);
        assert_eq!(chosen_workflow(&AgentSettings::default(), &old).unwrap(), Workflow::Single);
    }

    #[test]
    fn a_request_may_name_the_workflow_only_when_orchestration_is_on() {
        let mut settings = AgentSettings::default();
        let mut request = ask("q");
        assert_eq!(chosen_workflow(&settings, &request).unwrap(), Workflow::Single);
        request.workflow = Some("panel".into());
        let off = chosen_workflow(&settings, &request).unwrap_err().to_string();
        assert!(off.contains("orchestration is off"), "{off}");

        settings.orchestration.enabled = true;
        settings.orchestration.workflow = Workflow::Review;
        assert_eq!(chosen_workflow(&settings, &request).unwrap(), Workflow::Panel, "the request wins");
        request.workflow = None;
        assert_eq!(chosen_workflow(&settings, &request).unwrap(), Workflow::Review, "else the setting");
        request.workflow = Some("dag".into());
        assert!(chosen_workflow(&settings, &request).unwrap_err().to_string().contains("single, review or panel"));
    }
}
