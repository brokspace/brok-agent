//! Routing with and without the task classifier on requests it was not tuned
//! on (brokspace/brok-agent#93). The fixtures are checked in every build; the
//! comparison needs the model and runs offline:
//!
//! `BROK_E5_DIR=<folder> cargo test --release --features onnx -- --ignored --nocapture evaluation`

use serde::Deserialize;

use super::Category;

#[derive(Deserialize)]
struct Cases {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    text: String,
    /// `None`: too vague to move anywhere.
    expected: Option<Category>,
}

fn cases() -> Vec<Case> {
    serde_json::from_str::<Cases>(include_str!("../../../fixtures/routing_eval_v1.json")).unwrap().cases
}

#[test]
fn the_evaluation_set_is_new_and_covers_every_category() {
    let bank = super::bank().unwrap();
    let tuned: Vec<String> = serde_json::from_str::<serde_json::Value>(include_str!(
        "../../../fixtures/task_classifier_v1.json"
    ))
    .unwrap()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["text"].as_str().unwrap().to_owned())
        .collect();
    let all = cases();
    for entry in &bank.categories {
        assert_eq!(all.iter().filter(|c| c.expected == Some(entry.category)).count(), 10, "{:?}", entry.category);
        assert!(all.iter().all(|c| !entry.utterances.contains(&c.text)));
    }
    assert!(all.iter().all(|c| !tuned.contains(&c.text)), "a case used to tune the thresholds");
    assert_eq!(all.iter().filter(|c| c.expected.is_none()).count(), 24);
}

#[cfg(feature = "onnx")]
mod with_model {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use brok_sdk::prelude::AskRequest;

    use super::super::{Classification, Service};
    use super::*;
    use crate::ask::tests::{model_server, streamed};
    use crate::ask::{Target, prepare, start, tuned};
    use crate::context::estimate_tokens;
    use crate::orchestrate::routing::{Explicit, Recommendation, Task, route};
    use crate::settings::{AgentSettings, ClassifierSettings, LlmConfig, ModelVariant};

    /// Which provider each role is: only review and planning differ.
    fn suits(expected: Option<Category>) -> &'static str {
        match expected {
            Some(Category::CodeReview) => "review",
            Some(Category::ArchitectureDesign) => "plan",
            _ => "main",
        }
    }

    /// Three test servers, so no request leaves this process's machine.
    async fn providers() -> LlmConfig {
        let mut providers = BTreeMap::new();
        for name in ["main", "review", "plan"] {
            let (provider, _) = model_server(streamed(r#"{"choices":[{"delta":{"content":"ok"}}]}"#)).await;
            providers.insert(name.to_owned(), provider);
        }
        let roles = [("primary", "main"), ("reviewer", "review"), ("planner", "plan")];
        LlmConfig {
            default: "main".into(),
            providers,
            fallback: Vec::new(),
            fallback_chain: Vec::new(),
            roles: roles.iter().map(|(r, p)| ((*r).to_owned(), (*p).to_owned())).collect(),
        }
    }

    /// Routes and sends one request: the provider asked and the estimated
    /// tokens of the prompt it was sent.
    async fn send(llm: &LlmConfig, text: &str, hint: Option<Recommendation>) -> (String, usize) {
        let mut settings = AgentSettings::default();
        settings.orchestration.enabled = true;
        let ask: AskRequest = serde_json::from_value(serde_json::json!({ "prompt": text })).unwrap();
        let task = Task { skill: false, question_chars: text.chars().count() };
        let decision = route(llm, &settings.orchestration, task, Explicit::default(), hint).unwrap();
        let (name, provider) = llm.resolve(Some(decision.provider)).unwrap();
        let target = Target { name, provider, settings: tuned(&settings, provider, false) };
        let prepared = prepare(&target, "You answer questions.", &ask, &[], None).unwrap();
        let tokens = prepared.messages.iter().map(|m| estimate_tokens(&m.content)).sum();
        let opened = start(prepared).await.unwrap();
        (opened.provider, tokens)
    }

    fn percent(part: usize, whole: usize) -> f64 {
        100.0 * part as f64 / whole.max(1) as f64
    }

    #[tokio::test]
    #[ignore = "needs the model files in BROK_E5_DIR"]
    async fn evaluation_of_routing_with_and_without_the_classifier() {
        let dir = std::env::var("BROK_E5_DIR").expect("BROK_E5_DIR");
        let variant = match std::env::var("BROK_E5_VARIANT").as_deref() {
            Ok("full") => ModelVariant::Full,
            _ => ModelVariant::Int8,
        };
        let settings =
            ClassifierSettings { model_dir: Some(dir), variant, timeout_ms: 10_000, ..ClassifierSettings::default() };
        let service = Service::load(&settings, std::path::Path::new("."));
        assert_eq!(service.unavailable(), None);
        let llm = providers().await;

        let all = cases();
        let mut got: Vec<Classification> = Vec::new();
        let mut times = Vec::new();
        for case in &all {
            let started = Instant::now();
            got.push(service.classify(&case.text, &settings, &llm).await);
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        for (case, first) in all.iter().zip(&got) {
            let again = service.classify(&case.text, &settings, &llm).await;
            assert_eq!(&again, first, "not reproducible");
        }

        println!("\n## {variant:?}\n");
        println!("| Category | Right | Wrong | Abstained | Given to other categories |\n|---|---|---|---|---|");
        let bank = super::super::bank().unwrap();
        for entry in &bank.categories {
            let category = entry.category;
            let mine: Vec<_> = all.iter().zip(&got).filter(|(c, _)| c.expected == Some(category)).collect();
            let right = mine.iter().filter(|(_, g)| g.fallback.is_none() && g.task_category == category).count();
            let abstained = mine.iter().filter(|(_, g)| g.fallback.is_some()).count();
            let mut confused: BTreeMap<String, usize> = BTreeMap::new();
            for (_, g) in mine.iter().filter(|(_, g)| g.fallback.is_none() && g.task_category != category) {
                *confused.entry(format!("{:?}", g.task_category)).or_default() += 1;
            }
            let confused: Vec<String> = confused.iter().map(|(name, n)| format!("{name} {n}")).collect();
            println!(
                "| {category:?} | {right} | {} | {abstained} | {} |",
                mine.len() - right - abstained,
                confused.join(", ")
            );
        }
        let vague = all.iter().zip(&got).filter(|(c, _)| c.expected.is_none());
        let vague_answered = vague.clone().filter(|(_, g)| g.fallback.is_none()).count();
        let abstained = got.iter().filter(|g| g.fallback.is_some()).count();
        println!("\nVague requests answered: {vague_answered} of {}", vague.count());
        println!("Abstained: {abstained} of {} ({:.0}%)", all.len(), percent(abstained, all.len()));

        // The same requests through the test providers, with and without.
        let (mut reached, mut special, mut moved, mut other) = ([0, 0], 0, [0, 0], 0);
        let (mut calls, mut tokens) = ([0usize, 0], [0usize, 0]);
        for (case, classification) in all.iter().zip(&got) {
            let wanted = suits(case.expected);
            special += usize::from(wanted != "main");
            other += usize::from(wanted == "main");
            for (arm, hint) in [None, classification.recommendation()].into_iter().enumerate() {
                let (asked, sent) = send(&llm, &case.text, hint).await;
                calls[arm] += 1;
                tokens[arm] += sent;
                reached[arm] += usize::from(wanted != "main" && asked == wanted);
                moved[arm] += usize::from(wanted == "main" && asked != "main");
                // The fixtures are made up, so they can be printed.
                if wanted == "main" && asked != "main" {
                    println!("moved to {asked}: {:?}", case.text);
                }
            }
        }
        times.sort_by(f64::total_cmp);
        let at = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
        println!("\n| Routing | Rules only | With the classifier |\n|---|---|---|");
        println!(
            "| Review and design requests at their role | {} of {special} ({:.0}%) | {} of {special} ({:.0}%) |",
            reached[0],
            percent(reached[0], special),
            reached[1],
            percent(reached[1], special)
        );
        println!(
            "| Other requests moved off the default | {} of {other} ({:.0}%) | {} of {other} ({:.0}%) |",
            moved[0],
            percent(moved[0], other),
            moved[1],
            percent(moved[1], other)
        );
        println!("| Model calls | {} | {} |", calls[0], calls[1]);
        println!("| Estimated prompt tokens (no retrieved context) | {} | {} |", tokens[0], tokens[1]);
        println!("\nLatency p50 {:.1} ms, p95 {:.1} ms", at(0.5), at(0.95));
        assert_eq!(calls[0], calls[1], "the classifier must not add model calls");
    }
}
