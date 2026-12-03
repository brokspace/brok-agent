//! The local task classifier (brokspace/brok-agent#92): what a question is
//! about, guessed by comparing its embedding with example sentences of each
//! category (`assets/prototypes_v1.json`). Nothing is trained.
//!
//! Everything it says is advice. The category picks at most a role the user
//! configured, which routing may still refuse; the complexity and the
//! suggested workflow are only reported. Nothing here allows a write, a
//! command, or a provider that the privacy rules do not. When in doubt it
//! abstains, and routing goes on as without it.
//!
//! The classifier sees the question only, cut to [`MAX_INPUT_CHARS`]: never
//! retrieved code, files, skills or history.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::routing::{Recommendation, Role};
use crate::settings::{ClassifierSettings, LlmConfig, Workflow};

/// The version of the taxonomy, the prototypes and the scoring together.
pub const VERSION: &str = "e5-small-proto-v1";

/// Characters of the question the model sees.
pub const MAX_INPUT_CHARS: usize = 2_000;

const PROTOTYPES: &str = include_str!("../../assets/prototypes_v1.json");

/// What a question is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    CodeExplanation,
    CodeGeneration,
    Debugging,
    CodeReview,
    TestGeneration,
    CommitMessage,
    ArchitectureDesign,
    GeneralQuestion,
}

impl Category {
    /// The role that suits the category.
    fn role(self) -> Role {
        match self {
            Category::CodeReview => Role::Reviewer,
            Category::ArchitectureDesign => Role::Planner,
            _ => Role::Primary,
        }
    }

    /// The workflow that would suit it; `None` for a single answer.
    fn workflow(self) -> Option<Workflow> {
        match self {
            Category::CodeReview | Category::Debugging => Some(Workflow::Review),
            Category::ArchitectureDesign => Some(Workflow::Panel),
            _ => None,
        }
    }
}

/// A rough size of the task, from the text alone. Advisory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Complexity {
    Low,
    Medium,
    High,
}

/// Words that suggest work across a code base, in English and Portuguese.
const BROAD: &[&str] = &[
    "architecture",
    "refactor",
    "migrate",
    "migration",
    "redesign",
    "across",
    "whole",
    "entire",
    "every module",
    "arquitetura",
    "refator",
    "migrar",
    "migração",
    "redesenhar",
    "em todo",
    "inteiro",
    "todos os módulos",
];

/// How big the task looks: one point for a long question, two for a very long
/// one, one for naming several files, one for words about broad changes.
pub fn complexity(text: &str) -> Complexity {
    let lower = text.to_lowercase();
    let words = lower.split_whitespace().count();
    let files = lower
        .split(|c: char| c.is_whitespace() || ",;()[]`'\"".contains(c))
        .filter(|word| {
            word.trim_end_matches(['.', ':', '?']).rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && ["rs", "ts", "tsx", "js", "py", "go", "java", "sql", "yml", "yaml", "toml", "json", "md"]
                        .contains(&ext)
            })
        })
        .count();
    let points = usize::from(words > 40)
        + usize::from(words > 150)
        + usize::from(files > 1)
        + usize::from(BROAD.iter().any(|word| lower.contains(word)));
    match points {
        0 => Complexity::Low,
        1 => Complexity::Medium,
        _ => Complexity::High,
    }
}

/// The recommendation. On a fallback the category is `general_question`, with
/// no role and no workflow.
#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    pub task_category: Category,
    /// Advisory only.
    pub complexity: Complexity,
    /// `None`: a single answer. Reported, never applied.
    pub recommended_workflow: Option<Workflow>,
    /// A role set in `llm.roles` for a configured provider, or `None`.
    pub recommended_role: Option<Role>,
    /// Cosine similarity with the category's examples. A signal for routing,
    /// **not** a probability and not a security control.
    pub confidence: f32,
    pub classifier_version: &'static str,
    /// Why the answer was not used.
    pub fallback: Option<Fallback>,
}

impl Classification {
    /// What routing is told: only a configured role of a confident answer.
    pub fn recommendation(&self) -> Option<Recommendation> {
        self.recommended_role.map(|role| Recommendation { role, confidence: self.confidence })
    }

    fn fallback(text: &str, confidence: f32, why: Fallback) -> Self {
        Self {
            task_category: Category::GeneralQuestion,
            complexity: complexity(text),
            recommended_workflow: None,
            recommended_role: None,
            confidence,
            classifier_version: VERSION,
            fallback: Some(why),
        }
    }
}

/// Why nothing is recommended.
#[derive(Debug, Clone, PartialEq)]
pub enum Fallback {
    /// No ONNX in this build, no model folder, a missing or altered file.
    Unavailable(String),
    /// The model took longer than `timeout_ms`.
    Timeout,
    /// Inference failed.
    Failed(String),
    /// The best category is not similar enough.
    LowConfidence,
    /// Two categories are too close.
    Ambiguous,
}

impl fmt::Display for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fallback::Unavailable(why) => write!(f, "the classifier is not available: {why}"),
            Fallback::Timeout => f.write_str("the classifier took too long"),
            Fallback::Failed(why) => write!(f, "the classifier failed: {why}"),
            Fallback::LowConfidence => f.write_str("no category is close enough"),
            Fallback::Ambiguous => f.write_str("two categories are too close"),
        }
    }
}

/// Turns a text into an L2-normalized vector. The model, or a fake in tests.
pub trait Embed: Send + Sync + 'static {
    fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>>;
}

#[derive(Deserialize)]
struct Bank {
    version: String,
    categories: Vec<Prototypes>,
}

#[derive(Deserialize)]
struct Prototypes {
    category: Category,
    utterances: Vec<String>,
}

fn bank() -> anyhow::Result<Bank> {
    let bank: Bank = serde_json::from_str(PROTOTYPES)?;
    anyhow::ensure!(bank.version == VERSION, "the prototypes are of version {}, not {VERSION}", bank.version);
    Ok(bank)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn normalize(vector: &mut [f32]) {
    let norm = dot(vector, vector).sqrt().max(1e-12);
    vector.iter_mut().for_each(|v| *v /= norm);
}

/// A model and the centre of each category's examples.
pub struct Classifier {
    model: Arc<dyn Embed>,
    centroids: Vec<(Category, Vec<f32>)>,
}

impl Classifier {
    /// Embeds the prototypes (with the `passage: ` prefix E5 expects).
    pub fn new(model: Arc<dyn Embed>) -> anyhow::Result<Self> {
        let mut centroids = Vec::new();
        for entry in bank()?.categories {
            let mut centre: Vec<f32> = Vec::new();
            for utterance in &entry.utterances {
                let vector = model.embed(&format!("passage: {utterance}"))?;
                centre.resize(vector.len(), 0.0);
                centre.iter_mut().zip(&vector).for_each(|(c, v)| *c += v);
            }
            normalize(&mut centre);
            centroids.push((entry.category, centre));
        }
        Ok(Self { model, centroids })
    }

    /// The best category of `text`, its similarity and the gap to the second.
    fn score(&self, text: &str) -> anyhow::Result<(Category, f32, f32)> {
        let query = self.model.embed(&format!("query: {text}"))?;
        let mut scores: Vec<(Category, f32)> =
            self.centroids.iter().map(|(category, centre)| (*category, dot(&query, centre))).collect();
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        let [(category, best), (_, second), ..] = scores[..] else { anyhow::bail!("fewer than two categories") };
        anyhow::ensure!(best.is_finite() && second.is_finite(), "the model returned no numbers");
        Ok((category, best, best - second))
    }
}

/// The classifier of this process: loaded once, or why it could not be.
#[derive(Clone)]
pub struct Service {
    loaded: Result<Arc<Classifier>, String>,
    /// One inference at a time: one that timed out keeps its thread until it
    /// ends, and no other piles up behind it.
    busy: Arc<tokio::sync::Semaphore>,
}

impl Service {
    pub fn new(loaded: anyhow::Result<Classifier>) -> Self {
        Self {
            loaded: loaded.map(Arc::new).map_err(|e| format!("{e:#}")),
            busy: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    /// Loads the model of `settings`. Blocking; never downloads.
    pub fn load(settings: &ClassifierSettings, workspace: &std::path::Path) -> Self {
        let loaded = match &settings.model_dir {
            None => Err(anyhow::anyhow!("orchestration.classifier.model_dir is not set")),
            Some(dir) => load_model(&workspace.join(dir), settings).and_then(Classifier::new),
        };
        Self::new(loaded)
    }

    /// Why the model could not be loaded, if it could not.
    pub fn unavailable(&self) -> Option<&str> {
        self.loaded.as_ref().err().map(String::as_str)
    }

    /// Classifies a question within the time limit. It never fails: whatever
    /// goes wrong is a fallback.
    pub async fn classify(&self, question: &str, settings: &ClassifierSettings, llm: &LlmConfig) -> Classification {
        let text: String = question.chars().take(MAX_INPUT_CHARS).collect();
        let fallback = |confidence, why| Classification::fallback(&text, confidence, why);
        let classifier = match &self.loaded {
            Ok(classifier) => Arc::clone(classifier),
            Err(why) => return fallback(0.0, Fallback::Unavailable(why.clone())),
        };
        let limit = Duration::from_millis(settings.timeout_ms.max(1));
        let input = text.clone();
        let busy = Arc::clone(&self.busy);
        let run = async move {
            let permit = busy.acquire_owned().await?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                classifier.score(&input)
            })
            .await?
        };
        let (category, confidence, margin) = match tokio::time::timeout(limit, run).await {
            Err(_) => return fallback(0.0, Fallback::Timeout),
            Ok(Err(e)) => return fallback(0.0, Fallback::Failed(format!("{e:#}"))),
            Ok(Ok(scored)) => scored,
        };
        if confidence < settings.min_confidence {
            return fallback(confidence, Fallback::LowConfidence);
        }
        if margin < settings.min_margin {
            return fallback(confidence, Fallback::Ambiguous);
        }
        // Only a role the user set, naming a provider that exists.
        let role = category.role();
        let configured = llm.roles.get(role.name()).is_some_and(|name| llm.providers.contains_key(name));
        Classification {
            task_category: category,
            complexity: complexity(&text),
            recommended_workflow: category.workflow(),
            recommended_role: configured.then_some(role),
            confidence,
            classifier_version: VERSION,
            fallback: None,
        }
    }
}

#[cfg(feature = "onnx")]
fn load_model(dir: &std::path::Path, settings: &ClassifierSettings) -> anyhow::Result<Arc<dyn Embed>> {
    Ok(Arc::new(super::e5::E5::load(dir, settings.variant)?))
}

#[cfg(not(feature = "onnx"))]
fn load_model(_: &std::path::Path, _: &ClassifierSettings) -> anyhow::Result<Arc<dyn Embed>> {
    anyhow::bail!("this brok-agent was built without ONNX support (cargo feature `onnx`)")
}

#[cfg(test)]
mod evaluation;
#[cfg(test)]
pub(crate) mod tests;
