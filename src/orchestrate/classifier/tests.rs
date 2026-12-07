use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use super::*;
use crate::settings::{LlmProvider, ModelVariant};

/// One axis per category: a text points at the categories whose names (in
/// `[...]`) or prototypes it is.
pub(super) struct Fake {
    slow: Option<Duration>,
}

impl Embed for Fake {
    fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let bank = bank()?;
        let mut vector = vec![0.0; bank.categories.len()];
        if let Some(prototype) = text.strip_prefix("passage: ") {
            let axis = bank.categories.iter().position(|c| c.utterances.iter().any(|u| u == prototype));
            vector[axis.expect("a prototype")] = 1.0;
        } else {
            let query = text.strip_prefix("query: ").expect("E5 prefix");
            anyhow::ensure!(!query.contains("[boom]"), "boom");
            if let Some(wait) = self.slow {
                std::thread::sleep(wait);
            }
            for (axis, entry) in bank.categories.iter().enumerate() {
                let name = format!("{:?}", entry.category);
                vector[axis] = query.matches(&format!("[{name}]")).count() as f32;
            }
            if vector.iter().all(|v| *v == 0.0) {
                vector.fill(1.0);
            }
        }
        normalize(&mut vector);
        Ok(vector)
    }
}

pub(crate) fn service(slow: Option<Duration>) -> Service {
    Service::new(Classifier::new(Arc::new(Fake { slow })))
}

pub(super) fn llm(roles: &[(&str, &str)]) -> LlmConfig {
    let provider = LlmProvider {
        base_url: "http://localhost:11434/v1".into(),
        model: "m".into(),
        api_key_env: None,
        temperature: None,
        max_tokens: None,
        max_input_tokens: None,
        ..Default::default()
    };
    LlmConfig {
        default: "local".into(),
        providers: BTreeMap::from([("local".into(), provider)]),
        fallback: Vec::new(),
        fallback_chain: Vec::new(),
        roles: roles.iter().map(|(r, p)| ((*r).to_owned(), (*p).to_owned())).collect(),
    }
}

#[test]
fn the_prototypes_cover_every_category_in_two_languages() {
    let bank = bank().unwrap();
    assert_eq!(bank.categories.len(), 8);
    for entry in &bank.categories {
        assert!((6..=10).contains(&entry.utterances.len()), "{:?}", entry.category);
    }
}

#[test]
fn the_fixtures_cover_every_category_and_never_repeat_a_prototype() {
    let all = cases();
    let bank = bank().unwrap();
    for entry in &bank.categories {
        assert!(all.iter().filter(|c| c.expected == Some(entry.category)).count() >= 6);
        assert!(all.iter().all(|c| !entry.utterances.contains(&c.text)), "a held out case is a prototype");
    }
    assert!(all.iter().filter(|c| c.expected.is_none()).count() >= 10);
}

#[tokio::test]
async fn a_clear_answer_names_a_configured_role_only() {
    let settings = ClassifierSettings::default();
    let service = service(None);
    let got = service.classify("[CodeReview]", &settings, &llm(&[("reviewer", "local")])).await;
    assert_eq!((got.task_category, got.recommended_role), (Category::CodeReview, Some(Role::Reviewer)));
    assert_eq!((got.recommended_workflow, got.fallback.clone()), (Some(Workflow::Review), None));
    assert_eq!(got.classifier_version, "e5-small-proto-v1");
    assert_eq!(got.recommendation().unwrap().role, Role::Reviewer);

    // Not set, or naming a provider that does not exist: no role.
    for roles in [llm(&[]), llm(&[("reviewer", "ghost")])] {
        let got = service.classify("[CodeReview]", &settings, &roles).await;
        assert_eq!((got.task_category, got.recommendation()), (Category::CodeReview, None));
    }
}

#[tokio::test]
async fn doubt_and_failure_fall_back_with_a_reason() {
    let roles = llm(&[("reviewer", "local"), ("primary", "local")]);
    let settings = ClassifierSettings::default();
    let check = |got: Classification, why: &str| {
        assert_eq!(got.task_category, Category::GeneralQuestion);
        assert_eq!((got.recommended_role, got.recommended_workflow), (None, None));
        let reason = got.fallback.expect("a reason").to_string();
        assert!(reason.contains(why), "{reason}");
    };
    let ready = service(None);
    check(ready.classify("nothing in particular", &settings, &roles).await, "close enough");
    check(ready.classify("[CodeReview] [Debugging]", &settings, &roles).await, "close enough");
    let lenient = ClassifierSettings { min_confidence: 0.1, ..settings.clone() };
    check(ready.classify("[CodeReview] [Debugging]", &lenient, &roles).await, "too close");
    check(ready.classify("[boom]", &settings, &roles).await, "boom");

    let quick = ClassifierSettings { timeout_ms: 10, ..settings.clone() };
    check(service(Some(Duration::from_millis(300))).classify("[CodeReview]", &quick, &roles).await, "too long");

    let broken = Service::new(Err(anyhow::anyhow!("model.onnx is missing")));
    check(broken.classify("[CodeReview]", &settings, &roles).await, "model.onnx is missing");
}

/// Keeps how long each question was and the most it was given at once.
#[derive(Default)]
struct Watched {
    running: AtomicUsize,
    most_at_once: AtomicUsize,
    longest: AtomicUsize,
}

impl Embed for Arc<Watched> {
    fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        if let Some(query) = text.strip_prefix("query: ") {
            self.longest.fetch_max(query.chars().count(), SeqCst);
            self.most_at_once.fetch_max(self.running.fetch_add(1, SeqCst) + 1, SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            self.running.fetch_sub(1, SeqCst);
        }
        Ok(vec![1.0])
    }
}

#[tokio::test]
async fn inference_is_bounded_in_input_and_never_piles_up() {
    let watched = Arc::new(Watched::default());
    let service = Service::new(Classifier::new(Arc::new(Arc::clone(&watched))));
    let (roles, long) = (llm(&[]), "é".repeat(MAX_INPUT_CHARS * 3));
    // The first two give up while the model is still busy with the first.
    let quick = ClassifierSettings { timeout_ms: 5, ..ClassifierSettings::default() };
    let patient = ClassifierSettings { timeout_ms: 5_000, ..ClassifierSettings::default() };
    for settings in [&quick, &quick] {
        assert_eq!(service.classify(&long, settings, &roles).await.fallback, Some(Fallback::Timeout));
    }
    tokio::join!(service.classify(&long, &patient, &roles), service.classify(&long, &patient, &roles));
    assert_eq!(watched.most_at_once.load(SeqCst), 1);
    assert_eq!(watched.longest.load(SeqCst), MAX_INPUT_CHARS);
}

#[test]
fn without_a_model_folder_or_files_it_is_unavailable() {
    let none = Service::load(&ClassifierSettings::default(), std::path::Path::new("."));
    assert!(none.loaded.err().unwrap().contains("model_dir"));
    let dir = tempfile::tempdir().unwrap();
    let settings = ClassifierSettings {
        model_dir: Some("absent".into()),
        variant: ModelVariant::Int8,
        ..ClassifierSettings::default()
    };
    assert!(Service::load(&settings, dir.path()).loaded.is_err());
}

#[test]
fn complexity_comes_from_the_text() {
    assert_eq!(complexity("why is this null?"), Complexity::Low);
    assert_eq!(complexity("refactor this function"), Complexity::Medium);
    assert_eq!(complexity("refactor src/a.rs and src/b.rs"), Complexity::High);
    assert_eq!(complexity("migrar a arquitetura de a.py e b.py"), Complexity::High);
    assert_eq!(complexity(&"word ".repeat(200)), Complexity::High);
}

#[derive(Deserialize)]
struct Cases {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    text: String,
    expected: Option<Category>,
}

fn cases() -> Vec<Case> {
    serde_json::from_str::<Cases>(include_str!("../../../fixtures/task_classifier_v1.json")).unwrap().cases
}

/// With the real model: `BROK_E5_DIR=<folder> cargo test --release
/// --features onnx -- --ignored --nocapture` (`BROK_E5_VARIANT=full` for the
/// 32-bit file). Prints quality, load time, latency and memory.
#[cfg(feature = "onnx")]
#[tokio::test]
#[ignore = "needs the model files in BROK_E5_DIR"]
async fn evaluation_and_benchmark_with_the_real_model() {
    use std::time::Instant;

    let dir = std::env::var("BROK_E5_DIR").expect("BROK_E5_DIR");
    let variant = match std::env::var("BROK_E5_VARIANT").as_deref() {
        Ok("full") => ModelVariant::Full,
        _ => ModelVariant::Int8,
    };
    let resident = || {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap_or_default().to_owned();
        line.split_whitespace().nth(1).and_then(|kb| kb.parse::<u64>().ok()).unwrap_or(0) / 1024
    };
    // A long limit: this measures the model, not the timeout.
    let settings =
        ClassifierSettings { model_dir: Some(dir), variant, timeout_ms: 10_000, ..ClassifierSettings::default() };
    let before = resident();
    let started = Instant::now();
    let service = Service::load(&settings, std::path::Path::new("."));
    assert_eq!(service.unavailable(), None);
    let load = started.elapsed();
    let loaded = resident();

    let roles = llm(&[("primary", "local"), ("reviewer", "local"), ("planner", "local")]);
    let (mut times, mut answered, mut right, mut vague, mut vague_total, mut in_scope) = (Vec::new(), 0, 0, 0, 0, 0);
    let classifier = service.loaded.clone().unwrap();
    let mut top1 = 0;
    for case in cases() {
        let started = Instant::now();
        let got = service.classify(&case.text, &settings, &roles).await;
        times.push(started.elapsed().as_secs_f64() * 1000.0);
        match case.expected {
            Some(expected) => {
                in_scope += 1;
                top1 += usize::from(classifier.score(&case.text).unwrap().0 == expected);
                if got.fallback.is_none() {
                    answered += 1;
                    right += usize::from(got.task_category == expected);
                }
            }
            None => {
                vague_total += 1;
                vague += usize::from(got.fallback.is_none());
            }
        }
    }
    times.sort_by(f64::total_cmp);
    let at = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    println!("variant {variant:?}: load {} ms, RSS +{} MB ({} MB total)", load.as_millis(), loaded - before, loaded);
    println!("latency p50 {:.1} ms, p95 {:.1} ms over {} requests", at(0.5), at(0.95), times.len());
    println!("best category right: {top1}/{in_scope}");
    println!("answered {answered}/{in_scope}, of which right {right}; vague requests answered {vague}/{vague_total}");
    assert!(right * 100 >= answered * 85, "precision of the answers fell below 85%");
    assert!(answered * 100 >= in_scope * 25, "answers fewer than a quarter of the requests");
    assert!(vague <= 5, "answers too many vague requests");
}
