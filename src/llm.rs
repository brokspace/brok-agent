//! Minimal OpenAI-compatible chat completions client.
//!
//! Works with any server implementing `POST {base_url}/chat/completions`:
//! Ollama, LM Studio, vLLM, llama.cpp, Anthropic's and DeepSeek's
//! OpenAI-compatible endpoints, and OpenAI itself.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use brok_sdk::payload::TokenUsage;

use futures_util::{Stream, StreamExt, stream};
use serde::Serialize;
use serde_json::{Value, json};

use crate::settings::LlmProvider;

/// Errors raised while talking to the model.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// The provider references an API key variable that is not set.
    #[error("environment variable {0} is not set (it holds the API key for this provider)")]
    MissingApiKey(String),
    /// Transport failure.
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// The server answered with a non-success status.
    #[error("provider returned HTTP {status}: {body}")]
    Status {
        /// HTTP status code.
        status: u16,
        /// Truncated response body.
        body: String,
    },
    /// The server reported an error inside the stream.
    #[error("provider error: {0}")]
    Api(String),
    /// The response could not be understood.
    #[error("unexpected response: {0}")]
    Decode(String),
    /// An agent CLI could not be run or failed; the message says what to do.
    #[error("{0}")]
    Cli(String),
    /// The server sent nothing in the time it was given.
    #[error("no response within {} s", .0.as_secs_f32())]
    TimedOut(Duration),
}

/// Why another model may be asked instead (`llm.fallback`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Out of quota or rate limited.
    Quota,
    /// The connection fails, or a gateway cannot reach the model (502, 503).
    Unreachable,
    /// Nothing came in time (also HTTP 408 and 504).
    Timeout,
}

impl Trigger {
    /// What to say about the provider: "`name` {this}".
    pub fn describe(self) -> &'static str {
        match self {
            Self::Quota => "is out of quota or rate limited",
            Self::Unreachable => "cannot be reached",
            Self::Timeout => "timed out",
        }
    }
}

impl LlmError {
    /// Why this failure, before the answer starts, lets the next model be
    /// asked; `None` for one to report as it is.
    pub fn trigger(&self) -> Option<Trigger> {
        match self {
            _ if self.out_of_quota() => Some(Trigger::Quota),
            Self::TimedOut(_) | Self::Status { status: 408 | 504, .. } => Some(Trigger::Timeout),
            Self::Status { status: 502 | 503, .. } => Some(Trigger::Unreachable),
            // A request that could not even be built is a configuration mistake.
            Self::Http(e) if e.is_timeout() => Some(Trigger::Timeout),
            Self::Http(e) if !e.is_builder() => Some(Trigger::Unreachable),
            _ => None,
        }
    }

    /// Whether the provider will not answer because of a quota or rate limit,
    /// so that another model may.
    pub fn out_of_quota(&self) -> bool {
        // The messages providers use when the account has nothing left.
        const SPENT: [&str; 4] =
            ["insufficient_quota", "exceeded your current quota", "credit balance is too low", "billing_hard_limit"];
        let says = |text: &str, words: &[&str]| {
            let text = text.to_ascii_lowercase();
            words.iter().any(|word| text.contains(word))
        };
        match self {
            Self::Status { status: 402 | 429, .. } => true,
            Self::Status { status: 400 | 403, body } => says(body, &SPENT),
            Self::Api(message) => says(message, &SPENT) || says(message, &["rate limit", "rate_limit"]),
            _ => false,
        }
    }
}

/// What to tell the person asking when the model cannot be used: what
/// happened and one thing to do next. Never includes the API key, nor
/// credentials written in the URL.
pub fn explain(error: &LlmError, name: &str, provider: &LlmProvider) -> String {
    if let LlmError::Cli(message) = error {
        return format!("the agent CLI of `{name}` failed: {message}");
    }
    let url = without_credentials(&provider.base_url);
    let choose = "choose another model with `brok setup llm`";
    match error {
        LlmError::MissingApiKey(variable) if readable_variable(variable) => format!(
            "the provider `{name}` needs an API key in {variable}, which is not set. Export it, then run `brok restart`"
        ),
        LlmError::MissingApiKey(variable) => format!(
            "brok-agent may not read {variable}, the key variable of the provider `{name}`: it only gets variables \
             ending in `_API_KEY` or starting with `OPENAI_`. Rename it in brok.yml and your shell, then run `brok restart`"
        ),
        LlmError::Http(e) if e.is_connect() || e.is_timeout() => {
            format!("cannot reach the model `{name}` at {url}. Start its server, or {choose}")
        }
        LlmError::TimedOut(waited) => format!(
            "the model `{name}` at {url} sent nothing for {} s. Check its server, or {choose}",
            waited.as_secs_f32()
        ),
        LlmError::Status { status: status @ (401 | 403), .. } => {
            let key = provider.api_key_env.as_deref().map_or_else(
                || "set `api_key_env` for it in brok.yml".to_owned(),
                |variable| format!("check the key in {variable}, then run `brok restart`"),
            );
            format!("the provider `{name}` refused the request (HTTP {status}): {key}")
        }
        LlmError::Status { status: 404, .. } => format!(
            "the provider `{name}` has no model `{}` at {url} (HTTP 404). Install it (Ollama: `ollama pull {}`), or {choose}",
            provider.model, provider.model
        ),
        other => format!("the model `{name}` failed: {other}"),
    }
}

/// Whether `permissions.env` in shard.json lets the agent see this variable;
/// the runtime removes every other one.
fn readable_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.ends_with("_API_KEY") || name.starts_with("OPENAI_")
}

/// `url` without a `user:password@` part.
fn without_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_owned() };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_owned(),
    }
}

/// Author of a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Instructions.
    System,
    /// End user.
    User,
    /// The model (earlier turns of a conversation).
    Assistant,
}

/// One chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    /// Author.
    pub role: Role,
    /// Text.
    pub content: String,
}

impl Message {
    /// A system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self { role: Role::System, content: content.into() }
    }

    /// A user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self { role: Role::User, content: content.into() }
    }

    /// An earlier answer of the model.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: content.into() }
    }
}

/// The tokens providers reported, added up over the calls that share it.
/// Counts only. Clones share the same total.
#[derive(Debug, Clone, Default)]
pub struct Meter(Arc<Mutex<Option<TokenUsage>>>);

impl Meter {
    /// Adds one call's report.
    pub fn add(&self, usage: TokenUsage) {
        let mut total = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let total = total.get_or_insert_default();
        total.input_tokens += usage.input_tokens;
        total.output_tokens += usage.output_tokens;
    }

    /// Adds what `other` counted, if anything.
    pub fn absorb(&self, other: &Meter) {
        if let Some(usage) = other.total() {
            self.add(usage);
        }
    }

    /// The total so far; `None` when no call reported usage.
    pub fn total(&self) -> Option<TokenUsage> {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Client bound to one provider.
#[derive(Debug, Clone)]
pub struct LlmClient {
    /// Set for an agent CLI; the HTTP fields are then unused.
    cli: Option<LlmProvider>,
    http: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    meter: Meter,
}

impl LlmClient {
    /// Builds a client, reading the API key from the environment if needed.
    pub fn new(provider: &LlmProvider) -> Result<Self, LlmError> {
        if provider.is_cli() {
            return Ok(Self {
                cli: Some(provider.clone()),
                http: reqwest::Client::new(),
                endpoint: String::new(),
                model: provider.model.clone(),
                api_key: None,
                temperature: None,
                max_tokens: None,
                meter: Meter::default(),
            });
        }
        let api_key = match &provider.api_key_env {
            Some(var) => Some(std::env::var(var).map_err(|_| LlmError::MissingApiKey(var.clone()))?),
            None => None,
        };
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("brok-agent/", env!("CARGO_PKG_VERSION")));
        // A model on this machine is never reached through a proxy.
        if provider.runs_here() {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;
        Ok(Self {
            cli: None,
            http,
            endpoint: format!("{}/chat/completions", provider.base_url.trim_end_matches('/')),
            model: provider.model.clone(),
            api_key,
            temperature: provider.temperature,
            max_tokens: provider.max_tokens,
            meter: Meter::default(),
        })
    }

    /// The tokens this client's calls reported, as they arrive.
    pub fn meter(&self) -> Meter {
        self.meter.clone()
    }

    /// Model name.
    pub fn model(&self) -> &str {
        &self.model
    }

    async fn send(&self, messages: &[Message], stream: bool) -> Result<reqwest::Response, LlmError> {
        let mut body = json!({ "model": self.model, "messages": messages, "stream": stream });
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(m) = self.max_tokens {
            body["max_tokens"] = json!(m);
        }
        if stream {
            // Without it, OpenAI-compatible servers send no usage when streaming.
            body["stream_options"] = json!({ "include_usage": true });
        }
        match self.post(&body, stream).await {
            // A server that rejects the option (unknown field) still answers without it.
            Err(LlmError::Status { status: 400 | 422, body: message })
                if stream && message.contains("stream_options") =>
            {
                tracing::debug!("the provider does not take stream_options; asking without usage");
                if let Some(fields) = body.as_object_mut() {
                    fields.remove("stream_options");
                }
                self.post(&body, stream).await
            }
            result => result,
        }
    }

    async fn post(&self, body: &Value, stream: bool) -> Result<reqwest::Response, LlmError> {
        let mut request = self.http.post(&self.endpoint).json(body);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        if !stream {
            request = request.timeout(Duration::from_secs(180));
        }
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            let mut body = response.text().await.unwrap_or_default();
            truncate(&mut body, 500);
            return Err(LlmError::Status { status: status.as_u16(), body });
        }
        Ok(response)
    }

    /// Non-streaming completion; returns the whole answer.
    pub async fn complete(&self, messages: &[Message]) -> Result<String, LlmError> {
        if self.cli.is_some() {
            let mut pieces = self.stream(messages).await?;
            let mut answer = String::new();
            while let Some(piece) = pieces.next().await {
                answer.push_str(&piece?);
            }
            return Ok(answer);
        }
        let value: Value = self.send(messages, false).await?.json().await?;
        if let Some(err) = api_error(&value) {
            return Err(LlmError::Api(err));
        }
        if let Some(usage) = usage_of(&value) {
            self.meter.add(usage);
        }
        value["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| LlmError::Decode("missing choices[0].message.content".into()))
    }

    /// Streaming completion; yields text deltas as they arrive.
    pub async fn stream(
        &self,
        messages: &[Message],
    ) -> Result<std::pin::Pin<Box<dyn Stream<Item = Result<String, LlmError>> + Send + 'static>>, LlmError> {
        self.stream_within(messages, None).await
    }

    /// [`Self::stream`], failing with [`LlmError::TimedOut`] when the server
    /// sends nothing for `limit`. Any bytes count (keep-alives, reasoning), so a
    /// model that is working is not abandoned. An agent CLI keeps its own limits.
    pub async fn stream_within(
        &self,
        messages: &[Message],
        limit: Option<Duration>,
    ) -> Result<std::pin::Pin<Box<dyn Stream<Item = Result<String, LlmError>> + Send + 'static>>, LlmError> {
        if let Some(provider) = &self.cli {
            // A CLI reports no token usage: the meter stays empty.
            return Ok(Box::pin(crate::cli::stream(provider, crate::cli::render(messages), crate::cli::LIMITS)?));
        }
        let responds = async {
            // Fused: a body that ended while waiting is not polled again.
            let mut body = Box::pin(self.send(messages, true).await?.bytes_stream().fuse());
            let head = body.next().await;
            Ok::<_, LlmError>((head, body))
        };
        let (head, body) = match limit {
            Some(limit) => tokio::time::timeout(limit, responds).await.map_err(|_| LlmError::TimedOut(limit))??,
            None => responds.await?,
        };
        let body = Box::pin(stream::iter(head).chain(body));
        let state = (body, SseParser::default(), VecDeque::<String>::new(), false);
        let meter = self.meter.clone();
        Ok(Box::pin(stream::unfold(state, move |(mut body, mut parser, mut queue, mut done)| {
            let meter = meter.clone();
            async move {
                loop {
                    if let Some(data) = queue.pop_front() {
                        let parsed = parse_chunk(&data).map(|(delta, usage)| {
                            if let Some(usage) = usage {
                                meter.add(usage);
                            }
                            delta
                        });
                        match parsed {
                            Ok(Delta::Done) => return None,
                            Ok(Delta::Text(text)) => return Some((Ok(text), (body, parser, queue, done))),
                            Ok(Delta::Empty) => continue,
                            Err(e) => return Some((Err(e), (body, parser, VecDeque::new(), true))),
                        }
                    }
                    if done {
                        return None;
                    }
                    match body.next().await {
                        Some(Ok(bytes)) => queue.extend(parser.push(&bytes)),
                        Some(Err(e)) => return Some((Err(e.into()), (body, parser, VecDeque::new(), true))),
                        None => {
                            queue.extend(parser.finish());
                            done = true;
                        }
                    }
                }
            }
        })))
    }
}

/// Incremental Server-Sent Events parser.
///
/// Feed raw bytes as they arrive; complete events are returned as their
/// (joined) `data` payloads. Chunk boundaries may fall anywhere, including
/// inside a multi-byte UTF-8 character or between `\r` and `\n`.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    data: Vec<String>,
}

impl SseParser {
    /// Consumes bytes and returns the data of every completed event.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line[..line.len() - 1]);
            self.line(line.strip_suffix('\r').unwrap_or(&line), &mut events);
        }
        events
    }

    /// Flushes a trailing event not terminated by a blank line.
    pub fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let rest = std::mem::take(&mut self.buffer);
            let line = String::from_utf8_lossy(&rest);
            self.line(line.strip_suffix('\r').unwrap_or(&line), &mut events);
        }
        self.line("", &mut events);
        events
    }

    fn line(&mut self, line: &str, events: &mut Vec<String>) {
        if line.is_empty() {
            if !self.data.is_empty() {
                events.push(self.data.join("\n"));
                self.data.clear();
            }
        } else if let Some(value) = line.strip_prefix("data:") {
            self.data.push(value.strip_prefix(' ').unwrap_or(value).to_owned());
        }
        // Comments (`:`) and other fields (`event:`, `id:`, `retry:`) are ignored.
    }
}

/// Meaning of one SSE data payload.
#[derive(Debug, PartialEq, Eq)]
pub enum Delta {
    /// Text to append.
    Text(String),
    /// A chunk without content (role announcement, usage, ...).
    Empty,
    /// End of the stream.
    Done,
}

/// Interprets a chat completions stream payload, with the token usage it reports, if any
/// (usually the last chunk, sometimes alongside the last text).
pub fn parse_chunk(data: &str) -> Result<(Delta, Option<TokenUsage>), LlmError> {
    let data = data.trim();
    if data == "[DONE]" {
        return Ok((Delta::Done, None));
    }
    let value: Value = serde_json::from_str(data).map_err(|e| LlmError::Decode(format!("{e}: {data}")))?;
    if let Some(err) = api_error(&value) {
        return Err(LlmError::Api(err));
    }
    let delta = match value["choices"][0]["delta"]["content"].as_str() {
        Some(text) if !text.is_empty() => Delta::Text(text.to_owned()),
        _ => Delta::Empty,
    };
    Ok((delta, usage_of(&value)))
}

/// The `usage` object of a response or chunk: `prompt_tokens` and
/// `completion_tokens`. `null` (as in the chunks before the last) is none.
fn usage_of(value: &Value) -> Option<TokenUsage> {
    let usage = value.get("usage").filter(|u| u.is_object())?;
    let count = |key: &str| usage.get(key).and_then(Value::as_u64);
    let (input, output) = (count("prompt_tokens"), count("completion_tokens"));
    (input.is_some() || output.is_some())
        .then(|| TokenUsage { input_tokens: input.unwrap_or(0), output_tokens: output.unwrap_or(0) })
}

fn api_error(value: &Value) -> Option<String> {
    let err = value.get("error")?;
    Some(err.get("message").and_then(Value::as_str).map_or_else(|| err.to_string(), str::to_owned))
}

fn truncate(text: &mut String, max: usize) {
    if text.len() > max {
        let mut cut = max;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push('…');
    }
}

#[cfg(test)]
mod tests {
    fn provider(base_url: &str, api_key_env: Option<&str>) -> crate::settings::LlmProvider {
        crate::settings::LlmProvider {
            base_url: base_url.into(),
            model: "coder:7b".into(),
            api_key_env: api_key_env.map(str::to_owned),
            max_input_tokens: None,
            temperature: None,
            max_tokens: None,
            ..Default::default()
        }
    }

    /// A model server that takes its time. It reports whether the client hung
    /// up: before the answer starts (`headers` false) or while it streams.
    async fn slow_model(headers: bool) -> (String, tokio::sync::oneshot::Receiver<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (hung_up, observed) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            assert!(socket.read(&mut buffer).await.unwrap() > 0, "a request");
            if headers {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                socket.write_all(head.as_bytes()).await.unwrap();
                let piece = "data: {\"choices\":[{\"delta\":{\"content\":\"more \"}}]}\n\n";
                while socket.write_all(piece.as_bytes()).await.is_ok() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            } else {
                // Nothing is sent: reading returns once the client closes.
                while socket.read(&mut buffer).await.is_ok_and(|n| n > 0) {}
            }
            let _ = hung_up.send(());
        });
        (url, observed)
    }

    /// Stopping the task that answers closes the request to the model.
    #[tokio::test]
    async fn dropping_an_answer_hangs_up_on_the_model() {
        use futures_util::StreamExt;
        for headers in [false, true] {
            let (url, hung_up) = slow_model(headers).await;
            let client = super::LlmClient::new(&provider(&url, None)).unwrap();
            let (started, mut first) = tokio::sync::mpsc::channel(1);
            let answer = tokio::spawn(async move {
                let stream = client.stream(&[super::Message::user("SLOW")]).await.unwrap();
                let mut stream = std::pin::pin!(stream);
                while let Some(delta) = stream.next().await {
                    delta.unwrap();
                    let _ = started.try_send(());
                }
            });
            if headers {
                first.recv().await.expect("the answer is streaming");
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            answer.abort();
            tokio::time::timeout(std::time::Duration::from_secs(5), hung_up)
                .await
                .unwrap_or_else(|_| panic!("the model request stayed open (headers: {headers})"))
                .unwrap();
        }
    }

    #[test]
    fn failures_say_what_to_do_next() {
        use super::{LlmError, explain};
        let hosted = provider("https://user:s3cret@api.example.com/v1", Some("EXAMPLE_API_KEY"));
        let status = |status| LlmError::Status { status, body: "key sk-leaked".into() };
        let refused = explain(&status(401), "example", &hosted);
        assert!(refused.contains("EXAMPLE_API_KEY") && refused.contains("brok restart"), "{refused}");
        assert!(!refused.contains("sk-leaked") && !refused.contains("s3cret"), "{refused}");
        let missing = explain(&status(404), "example", &hosted);
        assert!(missing.contains("`coder:7b` at https://api.example.com/v1"), "{missing}");
        assert!(!missing.contains("s3cret"), "{missing}");
        let unset = explain(&LlmError::MissingApiKey("EXAMPLE_API_KEY".into()), "example", &hosted);
        assert!(unset.contains("EXAMPLE_API_KEY, which is not set"), "{unset}");
        assert!(explain(&status(500), "example", &hosted).contains("HTTP 500"));
        let hidden = explain(&LlmError::MissingApiKey("MY_TOKEN".into()), "example", &hosted);
        assert!(hidden.contains("may not read MY_TOKEN") && hidden.contains("_API_KEY"), "{hidden}");
    }

    #[test]
    fn quota_and_rate_limits_are_told_apart_from_other_failures() {
        use super::LlmError;
        let status = |status, body: &str| LlmError::Status { status, body: body.into() };
        for spent in [
            status(429, ""),
            status(402, ""),
            status(400, r#"{"error":{"message":"Your credit balance is too low"}}"#),
            status(403, r#"{"error":{"code":"insufficient_quota"}}"#),
            LlmError::Api("Rate limit reached for requests".into()),
        ] {
            assert!(spent.out_of_quota(), "{spent}");
        }
        for other in [
            status(400, "context length exceeded"),
            status(401, "insufficient_quota"),
            status(404, "no such model"),
            status(500, "quota service down"),
            LlmError::Api("the model crashed".into()),
            LlmError::MissingApiKey("X_API_KEY".into()),
        ] {
            assert!(!other.out_of_quota(), "{other}");
        }
    }

    #[test]
    fn the_stated_variable_rule_matches_the_manifest() {
        let manifest: serde_json::Value = serde_json::from_str(include_str!("../shard.json")).unwrap();
        let allowed: Vec<&str> =
            manifest["permissions"]["env"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(allowed.contains(&"*_API_KEY") && allowed.contains(&"OPENAI_*"), "{allowed:?}");
    }

    #[tokio::test]
    async fn a_server_that_is_not_running_is_named_quickly() {
        use super::{LlmClient, Message, explain};
        // A port that was just free: nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let local = provider(&format!("http://127.0.0.1:{port}/v1"), None);
        let client = LlmClient::new(&local).unwrap();
        let started = std::time::Instant::now();
        let error = client.complete(&[Message::user("hi")]).await.unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(11));
        let text = explain(&error, "ollama", &local);
        assert!(text.starts_with(&format!("cannot reach the model `ollama` at http://127.0.0.1:{port}/v1.")), "{text}");
        assert!(text.contains("brok setup llm"), "{text}");
    }

    use super::*;

    fn parse_delta(data: &str) -> Result<Delta, LlmError> {
        parse_chunk(data).map(|(delta, _)| delta)
    }

    fn chunk(text: &str) -> String {
        format!("data: {}\n\n", json!({ "choices": [{ "delta": { "content": text } }] }))
    }

    fn collect(parts: &[&[u8]]) -> Vec<String> {
        let mut parser = SseParser::default();
        let mut out: Vec<String> = parts.iter().flat_map(|p| parser.push(p)).collect();
        out.extend(parser.finish());
        out
    }

    #[test]
    fn parses_whole_events() {
        let raw = format!("{}{}data: [DONE]\n\n", chunk("Hel"), chunk("lo"));
        let events = collect(&[raw.as_bytes()]);
        assert_eq!(events.len(), 3);
        assert_eq!(parse_delta(&events[0]).unwrap(), Delta::Text("Hel".into()));
        assert_eq!(parse_delta(&events[2]).unwrap(), Delta::Done);
    }

    #[test]
    fn survives_arbitrary_chunk_boundaries() {
        let raw = format!("{}{}data: [DONE]\n\n", chunk("olá "), chunk("mundo ✓"));
        let bytes = raw.as_bytes();
        let expected = collect(&[bytes]);
        for split in 1..bytes.len() {
            assert_eq!(collect(&[&bytes[..split], &bytes[split..]]), expected, "split at {split}");
        }
        let single_bytes: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(collect(&single_bytes), expected);
    }

    #[test]
    fn handles_crlf_comments_and_fields() {
        let raw = b": keep-alive\r\nevent: message\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\r\n\r\n";
        let events = collect(&[raw]);
        assert_eq!(events.len(), 1);
        assert_eq!(parse_delta(&events[0]).unwrap(), Delta::Text("x".into()));
    }

    #[test]
    fn joins_multiline_data_and_flushes_tail() {
        assert_eq!(collect(&[b"data: a\ndata: b\n\ndata: tail"]), vec!["a\nb", "tail"]);
    }

    #[test]
    fn interprets_payloads() {
        assert_eq!(parse_delta(r#"{"choices":[{"delta":{"role":"assistant"}}]}"#).unwrap(), Delta::Empty);
        assert_eq!(parse_delta(r#"{"choices":[]}"#).unwrap(), Delta::Empty);
        assert!(
            matches!(parse_delta(r#"{"error":{"message":"rate limited"}}"#), Err(LlmError::Api(m)) if m == "rate limited")
        );
        assert!(matches!(parse_delta("not json"), Err(LlmError::Decode(_))));
    }

    #[test]
    fn usage_is_read_from_the_chunk_that_reports_it() {
        let last = r#"{"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":80,"total_tokens":1280}}"#;
        assert_eq!(
            parse_chunk(last).unwrap(),
            (Delta::Empty, Some(TokenUsage { input_tokens: 1200, output_tokens: 80 }))
        );
        // Some servers put it next to the last text; chunks before it say `null`.
        let with_text = r#"{"choices":[{"delta":{"content":"x"}}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#;
        assert_eq!(parse_chunk(with_text).unwrap().0, Delta::Text("x".into()));
        assert_eq!(parse_chunk(with_text).unwrap().1, Some(TokenUsage { input_tokens: 5, output_tokens: 1 }));
        assert_eq!(parse_chunk(r#"{"choices":[{"delta":{"content":"x"}}],"usage":null}"#).unwrap().1, None);
        assert_eq!(parse_chunk(r#"{"choices":[],"usage":{}}"#).unwrap().1, None, "nothing counted");
    }

    #[test]
    fn a_meter_adds_up_its_calls() {
        let meter = Meter::default();
        assert_eq!(meter.total(), None, "nothing reported is not zero");
        meter.add(TokenUsage { input_tokens: 10, output_tokens: 1 });
        let other = Meter::default();
        other.add(TokenUsage { input_tokens: 5, output_tokens: 2 });
        meter.absorb(&other);
        meter.absorb(&Meter::default());
        assert_eq!(meter.clone().total(), Some(TokenUsage { input_tokens: 15, output_tokens: 3 }));
    }

    /// A server that answers each connection with the next response, and
    /// keeps the requests it got.
    async fn scripted(responses: Vec<String>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = seen.clone();
        tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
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
                kept.lock().unwrap().push(String::from_utf8_lossy(&request).into_owned());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    fn http(status: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    #[tokio::test]
    async fn a_stream_asks_for_usage_and_counts_it() {
        use futures_util::StreamExt;
        let events = format!(
            "{}data: {}\n\ndata: [DONE]\n\n",
            chunk("hi"),
            json!({ "choices": [], "usage": { "prompt_tokens": 42, "completion_tokens": 7 } })
        );
        let (url, seen) = scripted(vec![http("200 OK", &events)]).await;
        let client = LlmClient::new(&provider(&url, None)).unwrap();
        let texts: Vec<String> =
            client.stream(&[Message::user("q")]).await.unwrap().map(Result::unwrap).collect().await;
        assert_eq!(texts, ["hi"]);
        assert_eq!(client.meter().total(), Some(TokenUsage { input_tokens: 42, output_tokens: 7 }));
        assert!(seen.lock().unwrap()[0].contains(r#""stream_options":{"include_usage":true}"#));
    }

    #[tokio::test]
    async fn a_server_that_rejects_stream_options_is_asked_again_without_them() {
        use futures_util::StreamExt;
        let refused = http(
            "400 Bad Request",
            r#"{"error":{"message":"Unrecognized request argument supplied: stream_options"}}"#,
        );
        let (url, seen) = scripted(vec![refused, http("200 OK", &format!("{}data: [DONE]\n\n", chunk("ok")))]).await;
        let client = LlmClient::new(&provider(&url, None)).unwrap();
        let texts: Vec<String> =
            client.stream(&[Message::user("q")]).await.unwrap().map(Result::unwrap).collect().await;
        assert_eq!(texts, ["ok"]);
        assert_eq!(client.meter().total(), None, "that server reports no usage");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(!seen[1].contains("stream_options"), "{}", seen[1]);
    }

    #[tokio::test]
    async fn other_bad_requests_are_not_retried() {
        let (url, seen) = scripted(vec![http("400 Bad Request", "context length exceeded")]).await;
        let client = LlmClient::new(&provider(&url, None)).unwrap();
        assert!(matches!(client.stream(&[Message::user("q")]).await, Err(LlmError::Status { status: 400, .. })));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_whole_answer_counts_its_usage_and_sends_no_stream_options() {
        let body = json!({ "choices": [{ "message": { "content": "all" } }], "usage": { "prompt_tokens": 3, "completion_tokens": 2 } });
        let (url, seen) = scripted(vec![http("200 OK", &body.to_string())]).await;
        let client = LlmClient::new(&provider(&url, None)).unwrap();
        assert_eq!(client.complete(&[Message::user("q")]).await.unwrap(), "all");
        assert_eq!(client.meter().total(), Some(TokenUsage { input_tokens: 3, output_tokens: 2 }));
        assert!(!seen.lock().unwrap()[0].contains("stream_options"));
    }

    #[test]
    fn missing_api_key_is_explicit() {
        let provider = LlmProvider {
            base_url: "http://localhost:1/v1".into(),
            model: "m".into(),
            api_key_env: Some("BROK_AGENT_TEST_SURELY_UNSET_KEY".into()),
            temperature: None,
            max_tokens: None,
            max_input_tokens: None,
            ..Default::default()
        };
        let err = LlmClient::new(&provider).unwrap_err();
        assert!(err.to_string().contains("BROK_AGENT_TEST_SURELY_UNSET_KEY"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_provider_answers_through_the_same_client() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("claude");
        std::fs::write(&cli, "#!/bin/sh\nprintf 'got: '; cat\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let provider: LlmProvider = serde_json::from_value(serde_json::json!({
            "kind": "cli", "command": "claude", "path": cli.to_string_lossy(), "model": "default"
        }))
        .unwrap();
        assert!(!provider.runs_here(), "a CLI is never a local fallback");
        let client = LlmClient::new(&provider).unwrap();
        let answer = client.complete(&[Message::user("hi")]).await.unwrap();
        assert_eq!(answer, "got: hi");
        assert_eq!(client.meter().total(), None, "a CLI reports no usage");

        std::fs::write(&cli, "#!/bin/sh\necho 'please log in' >&2\nexit 2\n").unwrap();
        let error = client.complete(&[Message::user("hi")]).await.unwrap_err();
        let message = explain(&error, "claude", &provider);
        assert!(message.contains("the agent CLI of `claude` failed") && message.contains("Run `claude`"), "{message}");
        assert!(!error.out_of_quota());
    }

    #[test]
    fn truncates_on_char_boundary() {
        let mut s = "ééé".to_string();
        truncate(&mut s, 3);
        assert_eq!(s, "é…");
    }
}
