//! Agent settings (`shards.brok-agent.settings` in `brok.yml`) and the LLM
//! routing table (the global `llm` section), both handed over by the runtime
//! in the [`brok_sdk::ShardContext`].

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::orchestrate::routing::{Role, Task};

pub use crate::watch::Strategy;

/// Errors raised while reading settings or resolving a provider.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// The settings value does not match the expected shape.
    #[error("invalid {section} settings: {source}")]
    Invalid {
        /// Which section failed.
        section: &'static str,
        /// Underlying error.
        #[source]
        source: serde_json::Error,
    },
    /// No provider with that name is configured.
    #[error("unknown LLM provider `{0}` (configure it under llm.providers in brok.yml)")]
    UnknownProvider(String),
    /// No provider is configured at all.
    #[error("no LLM provider configured (add one under llm.providers in brok.yml)")]
    NoProviders,
    /// A provider misses what its kind needs.
    #[error("LLM provider `{0}` in brok.yml: {1}")]
    BadProvider(String, &'static str),
}

/// Settings of the agent shard.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct AgentSettings {
    /// How changes are detected: `auto` (file system events plus a periodic
    /// reconciliation scan), `native` (events only) or `polling`.
    pub watch: Strategy,
    /// Seconds between two `git diff` scans when polling.
    pub watch_interval_secs: u64,
    /// Milliseconds without a new event before a burst of changes is scanned.
    pub debounce_ms: u64,
    /// Seconds between reconciliation scans in `auto` mode, which recover
    /// from lost events (0 turns them off).
    pub reconcile_interval_secs: u64,
    /// Chunks retrieved for each question.
    pub context_chunks: usize,
    /// In a Meta Workspace, also retrieve context from the member
    /// repositories (their hits are cited as `member:path`).
    pub search_members: bool,
    /// In a Meta Workspace, also report the changes made inside the member
    /// repositories that have a folder on this machine, as `file:changed`
    /// with the member's id. Off by default: it watches more folders.
    pub watch_members: bool,
    /// Upper bound of context characters sent to the model.
    pub max_context_chars: usize,
    /// Token budget of the prompt (see [`ContextSettings`]).
    pub context: ContextSettings,
    /// Pre-indexation review.
    pub review: ReviewSettings,
    /// Replaces the default system prompt.
    pub system_prompt: Option<String>,
    /// Choosing models by role (ADR 0022).
    pub orchestration: OrchestrationSettings,
    /// Named runs (`agent:run`).
    pub agents: AgentsSettings,
    /// Not a setting: whether this brok answers `index:pack`, told to the agent
    /// when it starts.
    #[serde(skip)]
    pub packs_offered: bool,
}

/// Named runs working at once unless `agents.max_concurrent` says otherwise.
pub const DEFAULT_MAX_CONCURRENT_RUNS: usize = 2;

/// Named Brok Agent runs started over `agent:run`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct AgentsSettings {
    /// Runs working at the same time; more wait in the queue. 0 is read as 1.
    /// This is on top of the four `agent:ask` questions answered at once, so
    /// the default stays small: a local model serves few calls at a time.
    pub max_concurrent: usize,
}

impl Default for AgentsSettings {
    fn default() -> Self {
        Self { max_concurrent: DEFAULT_MAX_CONCURRENT_RUNS }
    }
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            watch: Strategy::Auto,
            watch_interval_secs: 5,
            debounce_ms: 300,
            reconcile_interval_secs: 300,
            context_chunks: 8,
            search_members: true,
            watch_members: false,
            max_context_chars: 24_000,
            context: ContextSettings::default(),
            review: ReviewSettings::default(),
            system_prompt: None,
            orchestration: OrchestrationSettings::default(),
            agents: AgentsSettings::default(),
            packs_offered: false,
        }
    }
}

/// Model orchestration. Off by default: a request then takes the single-model
/// path as before.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestrationSettings {
    /// Whether requests are routed by role.
    pub enabled: bool,
    /// How a question is answered: one model (`single`), a draft that a
    /// second model reviews (`review`), or several models whose answers a
    /// last one merges (`panel`).
    pub workflow: Workflow,
    /// Models asked at the same time in a `panel`.
    pub max_parallel: usize,
    /// Model calls one question may cost, steps included.
    pub max_model_calls: usize,
    /// Seconds all the steps before the answer may take.
    pub timeout_seconds: u64,
    /// Roles that only a provider on this machine may serve.
    pub local_only_roles: Vec<Role>,
    /// Which role serves which kind of task; the first rule that matches wins.
    pub rules: Vec<Rule>,
    /// The local task classifier, an optional hint for routing.
    pub classifier: ClassifierSettings,
}

/// `orchestration.classifier`: a local model that guesses what a question is
/// about. Off by default; needs a build with the `onnx` feature and model
/// files already on this machine (nothing is downloaded).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClassifierSettings {
    /// Whether questions are classified.
    pub enabled: bool,
    /// Folder with `tokenizer.json` and the ONNX file; a relative path starts
    /// at the workspace root.
    pub model_dir: Option<String>,
    /// Which ONNX file: `int8` or `full` (`model.onnx`).
    pub variant: ModelVariant,
    /// Similarity below which the answer is not used.
    pub min_confidence: f32,
    /// Gap to the second category below which the answer is not used.
    pub min_margin: f32,
    /// Milliseconds one classification may take.
    pub timeout_ms: u64,
}

impl Default for ClassifierSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            model_dir: None,
            variant: ModelVariant::Int8,
            min_confidence: 0.82,
            min_margin: 0.01,
            timeout_ms: 500,
        }
    }
}

/// The ONNX file of the classifier model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelVariant {
    /// 8-bit weights, 118 MB. Exported for AVX-512 VNNI; also runs without it.
    #[default]
    Int8,
    /// 32-bit weights, 470 MB, about twice the memory.
    Full,
}

impl Default for OrchestrationSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            workflow: Workflow::Single,
            max_parallel: 2,
            max_model_calls: 4,
            timeout_seconds: 120,
            local_only_roles: Vec::new(),
            rules: Vec::new(),
            classifier: ClassifierSettings::default(),
        }
    }
}

/// The shape of an answer (ADR 0022).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Workflow {
    /// One model answers.
    #[default]
    Single,
    /// A model drafts, another reviews and writes the final answer.
    Review,
    /// Several models answer in parallel, another merges the answers.
    Panel,
}

impl Workflow {
    /// The workflow called `name` (`single`, `review` or `panel`).
    pub fn from_name(name: &str) -> anyhow::Result<Self> {
        match name {
            "single" => Ok(Self::Single),
            "review" => Ok(Self::Review),
            "panel" => Ok(Self::Panel),
            other => anyhow::bail!("unknown workflow `{other}` (use single, review or panel)"),
        }
    }
}

/// Sends a kind of task to a role. Every condition that is set must hold.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// The request runs (or does not run) under a skill.
    #[serde(default)]
    pub skill: Option<bool>,
    /// The question has at least this many characters.
    #[serde(default)]
    pub min_chars: Option<usize>,
    /// The role that serves it.
    pub role: Role,
}

impl Rule {
    /// Whether the task is of this kind.
    pub fn matches(&self, task: Task) -> bool {
        self.skill.is_none_or(|skill| skill == task.skill)
            && self.min_chars.is_none_or(|min| task.question_chars >= min)
    }
}

/// Token budget for the prompt sent to the model. Without
/// `max_input_tokens` the character limits `context_chunks` and
/// `max_context_chars` keep working exactly as before.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct ContextSettings {
    /// Estimated tokens the whole prompt may use (system prompt, skill,
    /// history, question and retrieved context). Unset keeps the character
    /// limits.
    pub max_input_tokens: Option<usize>,
    /// Tokens kept for the answer; sent as `max_tokens` when the provider
    /// does not set its own. Only used together with `max_input_tokens`.
    pub reserved_output_tokens: Option<u32>,
    /// Estimated tokens of conversation history (newest turns win).
    pub max_history_tokens: usize,
    /// Drop retrieved chunks that overlap a better ranked one.
    pub deduplicate: bool,
    /// With a token budget, retrieve extra candidates and keep the best that
    /// fit, instead of the first `context_chunks`.
    pub adaptive_retrieval: bool,
    /// With adaptive retrieval, rank chunks of the files you are changing (and
    /// their tests) a little higher, so a question during development sees
    /// your work in progress first.
    pub prefer_modified: bool,
    /// Ask brok for a Context Pack of the question and give it up to half of
    /// the context budget (needs a brok that offers it).
    pub pack: bool,
    /// Summarize the older turns of a long conversation (off by default).
    pub compaction: CompactionSettings,
}

/// Compaction of a long conversation history: the turns before the newest
/// ones become a summary in the system prompt. Off by default; when on,
/// nothing changes until the history reaches `threshold_tokens`, and a summary
/// that cannot be had leaves the history as it is.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct CompactionSettings {
    /// Turns compaction on.
    pub enabled: bool,
    /// Estimated tokens the history must reach before it is considered.
    pub threshold_tokens: usize,
    /// Newest turns always sent as they are (at least 2).
    pub keep_recent_turns: usize,
    /// Tokens the summary may take (sent as `max_tokens` of the call).
    pub summary_max_tokens: u32,
    /// Estimated tokens the summary must save for the call to be made.
    pub min_savings_tokens: usize,
    /// Seconds the summarizing call may take.
    pub timeout_secs: u64,
    /// The provider that summarizes (a key of `llm.providers`); the one that
    /// answers the question when unset.
    pub provider: Option<String>,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_tokens: 2000,
            keep_recent_turns: 6,
            summary_max_tokens: 500,
            min_savings_tokens: 800,
            timeout_secs: 45,
            provider: None,
        }
    }
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            max_input_tokens: None,
            reserved_output_tokens: None,
            max_history_tokens: 1200,
            deduplicate: true,
            adaptive_retrieval: true,
            prefer_modified: true,
            pack: true,
            compaction: CompactionSettings::default(),
        }
    }
}

/// Pre-indexation review settings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct ReviewSettings {
    /// Whether changed files are reviewed before being indexed.
    pub enabled: bool,
    /// Globs of files to review.
    pub include: Vec<String>,
    /// Globs of files never reviewed.
    pub exclude: Vec<String>,
    /// Provider override for reviews.
    pub provider: Option<String>,
    /// Bytes of each file sent for review, in KiB.
    pub max_file_kb: u64,
}

impl Default for ReviewSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            include: vec!["src/api/**".into()],
            exclude: vec!["**/*.md".into()],
            provider: None,
            max_file_kb: 32,
        }
    }
}

impl AgentSettings {
    /// Parses settings; `null` yields the defaults.
    pub fn from_value(value: &Value) -> Result<Self, SettingsError> {
        parse(value, "shards.brok-agent.settings")
    }
}

/// Mirror of the `llm` section of `brok.yml`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// Provider used when none is requested.
    pub default: String,
    /// Providers keyed by name.
    pub providers: BTreeMap<String, LlmProvider>,
    /// Providers on this machine that answer, in order, when another one is
    /// out of quota, unreachable or silent. One name or a list; unset: no
    /// switching. brok sends the first name here.
    #[serde(deserialize_with = "one_or_many")]
    pub fallback: Vec<String>,
    /// The whole chain, sent by brok when it has more than one name; it takes
    /// precedence over `fallback`.
    pub fallback_chain: Vec<String>,
    /// Which provider serves a role (`llm.roles`); unset roles use `default`.
    /// `shard:<name>` keys name the model of one shard's questions.
    pub roles: BTreeMap<String, String>,
}

/// `fallback` as one name, a list of names or nothing.
fn one_or_many<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "a provider name or a list of provider names")]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(OneOrMany::One(name)) => vec![name],
        Some(OneOrMany::Many(names)) => names,
    })
}

/// How a provider is reached.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// An OpenAI-compatible chat completions endpoint.
    #[default]
    Openai,
    /// An agent CLI run as a subprocess (see [`crate::cli`]).
    Cli,
}

/// A model: an OpenAI-compatible chat completions endpoint, or an agent CLI.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct LlmProvider {
    /// `openai` (the default) or `cli`.
    #[serde(default)]
    pub kind: ProviderKind,
    /// Base URL up to and including `/v1` (`openai` only).
    #[serde(default)]
    pub base_url: String,
    /// The agent CLI: `claude`, `codex`, `gemini` or `qwen` (`cli` only).
    #[serde(default)]
    pub command: Option<String>,
    /// Absolute path of the CLI's executable, or of the folder holding it;
    /// unset finds `command` on `PATH` (`cli` only).
    #[serde(default)]
    pub path: Option<String>,
    /// Extra arguments put before the ones the agent adds (`cli` only).
    #[serde(default)]
    pub args: Vec<String>,
    /// Model name; for a CLI, empty or `default` keeps the CLI's own.
    #[serde(default)]
    pub model: String,
    /// Environment variable holding the API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Sampling temperature.
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Completion token limit.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Estimated tokens a prompt for this model may use.
    #[serde(default)]
    pub max_input_tokens: Option<usize>,
}

impl LlmProvider {
    /// Whether this provider is an agent CLI.
    pub fn is_cli(&self) -> bool {
        self.kind == ProviderKind::Cli
    }

    /// Whether the model server is on this machine (a loopback address). The
    /// URL is read the way the request will be sent. An agent CLI never is:
    /// it talks to its hosted model, so it is never a local fallback.
    pub fn runs_here(&self) -> bool {
        if self.is_cli() {
            return false;
        }
        reqwest::Url::parse(&self.base_url).ok().is_some_and(|url| {
            let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
            host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        })
    }
}

impl LlmConfig {
    /// Parses the routing table; `null` yields an empty table.
    pub fn from_value(value: &Value) -> Result<Self, SettingsError> {
        let config: Self = parse(value, "llm")?;
        for (name, provider) in &config.providers {
            let problem = match provider.kind {
                ProviderKind::Openai if provider.base_url.trim().is_empty() => Some("set `base_url`"),
                ProviderKind::Cli if provider.command.as_deref().and_then(crate::cli::spec).is_none() => {
                    Some("set `command` to claude, codex, gemini or qwen")
                }
                _ => None,
            };
            if let Some(problem) = problem {
                return Err(SettingsError::BadProvider(name.clone(), problem));
            }
        }
        Ok(config)
    }

    /// The providers that may answer instead of `name`, in the configured
    /// order. Only ones on this machine qualify, so brok never sends a question
    /// somewhere new; `name` itself, unknown and repeated names are skipped.
    pub fn fallbacks_for(&self, name: &str) -> Vec<(&str, &LlmProvider)> {
        let chain = if self.fallback_chain.is_empty() { &self.fallback } else { &self.fallback_chain };
        chain
            .iter()
            .enumerate()
            .filter(|&(position, fallback)| fallback != name && !chain[..position].contains(fallback))
            .filter_map(|(_, fallback)| self.providers.get_key_value(fallback))
            .filter(|(_, provider)| provider.runs_here())
            .map(|(name, provider)| (name.as_str(), provider))
            .collect()
    }

    /// The provider `llm.roles` names for the questions of the shard `name`
    /// (`shard:<name>`).
    pub fn shard_provider(&self, name: &str) -> Option<&str> {
        self.roles.get(&format!("shard:{name}")).map(String::as_str)
    }

    /// Picks `requested`, else the default provider, else the only one.
    pub fn resolve(&self, requested: Option<&str>) -> Result<(&str, &LlmProvider), SettingsError> {
        let name = match requested {
            Some(name) => name,
            None if self.providers.contains_key(&self.default) => self.default.as_str(),
            None if self.providers.len() == 1 => self.providers.keys().next().map(String::as_str).unwrap_or_default(),
            None if self.providers.is_empty() => return Err(SettingsError::NoProviders),
            None => self.default.as_str(),
        };
        self.providers
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
            .ok_or_else(|| SettingsError::UnknownProvider(name.to_owned()))
    }
}

fn parse<T: Default + for<'de> Deserialize<'de>>(value: &Value, section: &'static str) -> Result<T, SettingsError> {
    if value.is_null() {
        return Ok(T::default());
    }
    T::deserialize(value).map_err(|source| SettingsError::Invalid { section, source })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_provider_without_what_its_kind_needs_is_refused() {
        let error = LlmConfig::from_value(&json!({ "providers": { "a": { "model": "m" } } })).unwrap_err();
        assert!(error.to_string().contains("`a`") && error.to_string().contains("base_url"), "{error}");
        let error = LlmConfig::from_value(&json!({ "providers": { "c": { "kind": "cli" } } })).unwrap_err();
        assert!(error.to_string().contains("`command`"), "{error}");
        assert!(LlmConfig::from_value(&json!({ "providers": { "c": { "kind": "cli", "command": "codex" } } })).is_ok());
    }

    #[test]
    fn null_settings_are_defaults() {
        assert_eq!(AgentSettings::from_value(&Value::Null).unwrap(), AgentSettings::default());
    }

    #[test]
    fn watching_members_is_off_unless_asked_for() {
        assert!(!AgentSettings::default().watch_members);
        assert!(AgentSettings::from_value(&json!({ "watch_members": true })).unwrap().watch_members);
    }

    #[test]
    fn partial_settings_keep_defaults() {
        let s = AgentSettings::from_value(&json!({ "watch_interval_secs": 2, "review": { "enabled": true } })).unwrap();
        assert_eq!(s.watch_interval_secs, 2);
        assert!(s.review.enabled);
        assert_eq!(s.review.include, vec!["src/api/**"]);
        assert_eq!(s.context_chunks, 8);
        assert!(s.search_members);
    }

    #[test]
    fn context_settings_default_to_the_legacy_limits() {
        let s = AgentSettings::default().context;
        assert_eq!(s.max_input_tokens, None);
        assert!(s.deduplicate && s.adaptive_retrieval);
        let s = AgentSettings::from_value(&json!({ "context": { "max_input_tokens": 6000 } })).unwrap();
        assert_eq!(s.context.max_input_tokens, Some(6000));
        assert_eq!(s.context.max_history_tokens, 1200);
    }

    #[test]
    fn invalid_settings_are_reported() {
        let err = AgentSettings::from_value(&json!({ "watch_interval_secs": "soon" })).unwrap_err();
        assert!(err.to_string().contains("shards.brok-agent.settings"));
    }

    fn llm() -> LlmConfig {
        LlmConfig::from_value(&json!({
            "default": "ollama",
            "providers": {
                "ollama": { "base_url": "http://localhost:11434/v1", "model": "qwen2.5-coder:7b" },
                "anthropic": { "base_url": "https://api.anthropic.com/v1", "model": "claude", "api_key_env": "ANTHROPIC_API_KEY" }
            }
        }))
        .unwrap()
    }

    #[test]
    fn only_a_provider_on_this_machine_is_a_fallback() {
        let provider = |url: &str| serde_json::json!({ "base_url": url, "model": "m" });
        for here in
            ["http://localhost:11434/v1", "http://127.0.0.1:1234/v1", "http://127.8.8.8/v1", "http://[::1]:80/v1"]
        {
            let llm = LlmConfig::from_value(
                &serde_json::json!({ "fallback": "other", "providers": { "other": provider(here) } }),
            )
            .unwrap();
            assert_eq!(names(&llm, "hosted"), ["other"], "{here}");
            assert!(names(&llm, "other").is_empty(), "never itself");
        }
        for elsewhere in [
            "https://api.example.com/v1",
            "http://192.168.0.10:11434/v1",
            "http://localhost.example.com/v1",
            "http://127.0.0.1@example.com/v1",
            "http://example.com\\@localhost/v1",
            "not a url",
        ] {
            let llm = LlmConfig::from_value(
                &serde_json::json!({ "fallback": "other", "providers": { "other": provider(elsewhere) } }),
            )
            .unwrap();
            assert!(names(&llm, "hosted").is_empty(), "{elsewhere}");
        }
        let unset =
            LlmConfig::from_value(&serde_json::json!({ "providers": { "other": provider("http://localhost/v1") } }))
                .unwrap();
        assert!(names(&unset, "hosted").is_empty());
    }

    fn names<'a>(llm: &'a LlmConfig, asked: &str) -> Vec<&'a str> {
        llm.fallbacks_for(asked).into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn the_fallback_chain_keeps_its_order_and_only_local_providers() {
        let provider = |url: &str| json!({ "base_url": url, "model": "m" });
        let providers = json!({
            "hosted": provider("https://api.example.com/v1"),
            "a": provider("http://localhost:1/v1"),
            "b": provider("http://127.0.0.1:2/v1"),
            "cli": { "kind": "cli", "command": "claude" },
        });
        let parse = |mut llm: Value| {
            llm["providers"] = providers.clone();
            LlmConfig::from_value(&llm).unwrap()
        };
        // As brok sends it: the first name, and the whole chain.
        let llm = parse(json!({ "fallback": "b", "fallback_chain": ["b", "hosted", "cli", "gone", "a", "b"] }));
        assert_eq!(names(&llm, "hosted"), ["b", "a"]);
        assert_eq!(names(&llm, "b"), ["a"], "the one asked is skipped");
        // A list, as written in brok.yml, and one name.
        assert_eq!(names(&parse(json!({ "fallback": ["a", "b"] })), "hosted"), ["a", "b"]);
        assert_eq!(names(&parse(json!({ "fallback": "a" })), "hosted"), ["a"]);
        assert!(names(&parse(json!({ "fallback": null })), "hosted").is_empty());
        let error = LlmConfig::from_value(&json!({ "fallback": 3 })).unwrap_err().to_string();
        assert!(error.contains("a provider name or a list"), "{error}");
    }

    #[test]
    fn resolves_providers() {
        let llm = llm();
        assert_eq!(llm.resolve(None).unwrap().0, "ollama");
        let (name, provider) = llm.resolve(Some("anthropic")).unwrap();
        assert_eq!(name, "anthropic");
        assert_eq!(provider.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
        assert!(matches!(llm.resolve(Some("nope")), Err(SettingsError::UnknownProvider(_))));
    }

    #[test]
    fn empty_routing_table() {
        let llm = LlmConfig::from_value(&Value::Null).unwrap();
        assert!(matches!(llm.resolve(None), Err(SettingsError::NoProviders)));
    }

    #[test]
    fn orchestration_is_off_unless_asked_for_and_checks_its_names() {
        assert!(!AgentSettings::default().orchestration.enabled);
        let on = AgentSettings::from_value(&json!({
            "orchestration": {
                "enabled": true,
                "local_only_roles": ["reviewer"],
                "rules": [{ "skill": true, "role": "planner" }, { "min_chars": 4000, "role": "primary" }]
            }
        }))
        .unwrap();
        assert!(on.orchestration.enabled);
        assert_eq!(on.orchestration.rules.len(), 2);
        assert_eq!(on.orchestration.workflow, Workflow::Single);
        assert_eq!(
            (on.orchestration.max_parallel, on.orchestration.max_model_calls, on.orchestration.timeout_seconds),
            (2, 4, 120)
        );
        let panel =
            AgentSettings::from_value(&json!({ "orchestration": { "workflow": "panel", "max_parallel": 3 } })).unwrap();
        assert_eq!((panel.orchestration.workflow, panel.orchestration.max_parallel), (Workflow::Panel, 3));
        assert!(AgentSettings::from_value(&json!({ "orchestration": { "workflow": "dag" } })).is_err());
        assert!(!on.orchestration.classifier.enabled, "the classifier is its own switch");
        let with = AgentSettings::from_value(&json!({
            "orchestration": { "classifier": { "enabled": true, "model_dir": "models/e5", "variant": "full" } }
        }))
        .unwrap();
        assert_eq!(with.orchestration.classifier.variant, ModelVariant::Full);
        assert!(AgentSettings::from_value(&json!({ "orchestration": { "classifier": { "url": "x" } } })).is_err());
        for bad in [
            json!({ "orchestration": { "rules": [{ "role": "boss" }] } }),
            json!({ "orchestration": { "local_only_roles": ["boss"] } }),
            json!({ "orchestration": { "colour": 1 } }),
        ] {
            assert!(AgentSettings::from_value(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn llm_roles_are_read_and_optional() {
        let llm =
            LlmConfig::from_value(&json!({ "default": "a", "providers": {}, "roles": { "reviewer": "a" } })).unwrap();
        assert_eq!(llm.roles.get("reviewer").map(String::as_str), Some("a"));
        assert!(LlmConfig::from_value(&json!({ "default": "a" })).unwrap().roles.is_empty());
    }
}
