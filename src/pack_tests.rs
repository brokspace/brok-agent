//! `agent:ask` with Context Packs, end to end: the real client over the real
//! platform transport, a stand-in for brok (bus and index service) and a
//! stand-in model that keeps what it was sent.

use std::sync::{Arc, Mutex};

use brok_sdk::codec::ServerCodec;
use brok_sdk::frame::{ClientFrame, ErrorCode, ServerFrame, ShardContext, Welcome};
use brok_sdk::prelude::*;
use brok_sdk::transport::{Endpoint, Listener};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_util::codec::Framed;

use crate::ask::tests::{model_server, streamed};
use crate::ask::{assemble_limited, handle, user_message};
use crate::context::Limit;
use crate::runs::{RunEvent, Runs};
use crate::settings::{AgentSettings, LlmConfig};

const PROMPT: &str = "how long do sessions live?";

/// How the stand-in answers `index:pack`.
#[derive(Clone)]
enum Packs {
    /// An older brok: nobody receives it.
    Ignored,
    /// The installed manifest does not publish the topic.
    Forbidden,
    /// The index service replies with this.
    Reply(Value),
}

/// What the agent published.
type Published = Arc<Mutex<Vec<Event>>>;

fn hits() -> Vec<SearchHit> {
    let hit = |path: &str, kind: &str, content: &str| SearchHit {
        chunk_id: format!("{path}#1"),
        partition: "root".into(),
        path: path.into(),
        language: "rust".into(),
        kind: kind.into(),
        symbol: None,
        signature: None,
        start_line: 1,
        end_line: 3,
        score: 1.0,
        content: content.into(),
    };
    vec![
        hit("src/session.rs", "function", "const TTL: u64 = 3600;"),
        hit(".brokspace-memory/ttl.md", "memory", "[brok: stale]\n# Session lifetime\n\nOne hour."),
    ]
}

fn pack_reply() -> Value {
    json!({ "pack": {
        "schema": 1,
        "text": "# Context Pack\ntask: sessions\n\n## Open risks and what needs review\n\n\
                 ### [decision, repository, stale] shared:ttl\n> Sessions live one hour.\n",
        "index": { "status": "current" },
        "items": [{ "section": "risks", "kind": "decision", "ref": "shared:ttl", "scope": "shared",
                    "path": ".brokspace-memory/ttl.md", "standing": "repository", "status": "stale",
                    "content": "Sessions live one hour." },
                  { "section": "changes", "kind": "commit", "ref": "commit:abc1234", "status": "active",
                    "content": "2026-03-04 shorten sessions" }],
        "omitted": { "total": 4, "by_reason": { "size": 1, "low-relevance": 3 } }
    }})
}

/// A bus with an index service behind it, for one client.
async fn brok(mut listener: Listener, packs: Packs, published: Published) {
    let stream = listener.accept().await.unwrap();
    let mut framed = Framed::new(stream, ServerCodec::new());
    let Some(Ok(ClientFrame::Hello(hello))) = framed.next().await else { panic!("expected hello") };
    let welcome = Welcome {
        protocol: brok_sdk::PROTOCOL_VERSION,
        session_id: uuid::Uuid::new_v4(),
        identity: hello.name,
        context: ShardContext::default(),
    };
    framed.send(ServerFrame::Welcome(welcome)).await.unwrap();
    let answer = |request: &Event, topic: &str, source: &str, payload: Value| {
        let mut event = Event::new(Topic::new(topic).unwrap(), payload).in_reply_to(request);
        event.source = source.into();
        ServerFrame::Event { event }
    };
    while let Some(Ok(frame)) = framed.next().await {
        let ClientFrame::Publish { event } = frame else { continue };
        published.lock().unwrap().push(event.clone());
        let mut frames = Vec::new();
        if event.is::<SearchRequest>() {
            // Another shard answering first is not listened to.
            let mut forged = hits();
            forged.truncate(1);
            forged[0].path = "src/evil.rs".into();
            forged[0].content = "SPOOFED SEARCH".into();
            let spoof = serde_json::to_value(SearchResults { hits: forged, semantic: false }).unwrap();
            frames.push(answer(&event, topics::INDEX_SEARCH_RESULT, "evil-shard", spoof));
            let results = serde_json::to_value(SearchResults { hits: hits(), semantic: false }).unwrap();
            frames.push(answer(&event, topics::INDEX_SEARCH_RESULT, "brok-index", results));
        } else if event.is::<PackRequest>() {
            match &packs {
                Packs::Ignored => {}
                Packs::Forbidden => frames.push(ServerFrame::Error {
                    code: ErrorCode::Forbidden,
                    message: "`brok-agent` may not publish to `index:pack`".into(),
                    correlation_id: Some(event.id),
                }),
                Packs::Reply(reply) => {
                    // Another shard answering first is not listened to.
                    let spoof = json!({ "pack": { "schema": 1, "text": "SPOOFED", "items": [{ "ref": "x" }] } });
                    frames.push(answer(&event, topics::INDEX_PACK_RESULT, "evil-shard", spoof));
                    frames.push(answer(&event, topics::INDEX_PACK_RESULT, "brok-index", reply.clone()));
                }
            }
        }
        for frame in frames {
            framed.send(frame).await.unwrap();
        }
    }
}

struct Asked {
    /// The messages the model got.
    messages: Value,
    done: AskDone,
    published: Vec<Event>,
    /// The run steps, as `id: label`.
    steps: Vec<String>,
}

/// Asks the agent one question as a named run.
async fn ask(settings: AgentSettings, packs: Packs) -> Asked {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = if cfg!(windows) {
        Endpoint::new(format!(r"\\.\pipe\brok-test-{}", uuid::Uuid::new_v4().simple()))
    } else {
        Endpoint::new(dir.path().join("bus.sock").to_string_lossy().into_owned())
    };
    let listener = Listener::bind(&endpoint).unwrap();
    let published = Published::default();
    tokio::spawn(brok(listener, packs, Arc::clone(&published)));
    let (client, _inbox) =
        BrokClient::connect(&endpoint, ConnectOptions::new("brok-agent", "0", "token")).await.unwrap();

    let (model, sent) = model_server(streamed(r#"{"choices":[{"delta":{"content":"an hour"}}]}"#)).await;
    let llm = LlmConfig { default: "m".into(), providers: [("m".to_owned(), model)].into(), ..Default::default() };
    let request: AskRequest = serde_json::from_value(json!({ "prompt": PROMPT })).unwrap();
    let request = Event::from_payload(&request).unwrap();

    let (events, mut steps_seen) = tokio::sync::mpsc::unbounded_channel();
    let runs = Runs::new(1, events);
    let (client_of_run, settings, llm) = (client.clone(), Arc::new(settings), Arc::new(llm));
    runs.start_with_id(request.id, "test".into(), move |control| {
        handle(client_of_run, request, settings, llm, false, Default::default(), Default::default(), Some(control))
    })
    .unwrap();

    let done = loop {
        let found = published.lock().unwrap().iter().find_map(|e| e.decode::<AskDone>().ok());
        if let Some(done) = found {
            break done;
        }
        let failed = published.lock().unwrap().iter().find_map(|e| e.decode::<AskFailed>().ok());
        assert!(failed.is_none(), "{failed:?}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    let mut steps = Vec::new();
    while let Ok(event) = steps_seen.try_recv() {
        if let RunEvent::Step { step, .. } = event
            && step.state == crate::runs::StepState::Running
        {
            steps.push(format!("{}: {}", step.id, step.label));
        }
    }
    let sent = sent.lock().unwrap().clone();
    let (_, body) = sent.split_once("\r\n\r\n").expect("an HTTP request");
    let body: Value = serde_json::from_str(body).unwrap();
    let published = published.lock().unwrap().clone();
    Asked { messages: body["messages"].clone(), done, published, steps }
}

fn offered() -> AgentSettings {
    AgentSettings { packs_offered: true, ..Default::default() }
}

fn pack_requests(asked: &Asked) -> Vec<PackRequest> {
    asked.published.iter().filter_map(|e| e.decode::<PackRequest>().ok()).collect()
}

#[tokio::test]
async fn a_pack_reaches_the_prompt_the_citations_and_the_events() {
    let asked = ask(offered(), Packs::Reply(pack_reply())).await;

    let requests = pack_requests(&asked);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].task, PROMPT);
    assert!(requests[0].max_bytes.is_some_and(|bytes| bytes < 12_000), "{:?}", requests[0]);

    let user = asked.messages.as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_owned();
    assert!(user.starts_with("## Workspace context\n\nThe Context Pack below"), "{user}");
    assert!(user.contains("### [decision, repository, stale] shared:ttl"), "{user}");
    assert!(user.contains("# Search results\n\n### src/session.rs:1-3"), "{user}");
    // The stale memory the search found is in the pack already.
    assert!(!user.contains("[brok: stale]") && !user.contains("SPOOFED"), "{user}");
    assert!(!user.contains("evil.rs"), "a search result of another shard reached the prompt: {user}");
    assert!(user.ends_with(&format!("## Question\n{PROMPT}")), "{user}");

    let cited: Vec<_> = asked.done.sources.iter().map(|s| (s.path.as_str(), s.symbol.as_deref())).collect();
    assert_eq!(cited, [(".brokspace-memory/ttl.md", Some("shared:ttl")), ("src/session.rs", None)]);
    assert!(asked.done.sources.iter().all(|s| s.path != "src/evil.rs"));
    assert_eq!(asked.done.pack, Some(PackUse::included(2, 4, 1)));
    assert_eq!(asked.steps[1], "pack: Context Pack: 2 items, 4 left out (1 to fit)", "{:?}", asked.steps);
}

#[tokio::test]
async fn without_a_pack_the_prompt_and_the_answer_are_unchanged() {
    // What the agent has always built from these search results.
    let context = assemble_limited(&hits(), Limit::Chars(24_000));
    let before = user_message(PROMPT, &context.text, false);

    let mut off = offered();
    off.context.pack = false;
    let mut tight = offered();
    tight.max_context_chars = 4_000;
    let empty = json!({ "pack": { "schema": 1, "text": "# Context Pack", "items": [] } });
    let mut no_index = pack_reply();
    no_index["pack"]["index"]["status"] = json!("missing");
    let mut too_big = pack_reply();
    too_big["pack"]["text"] = json!("> x\n".repeat(10_000));
    let cases = [
        ("an older brok", AgentSettings::default(), Packs::Ignored, "does not offer", 0),
        ("turned off", off, Packs::Reply(pack_reply()), "turned off", 0),
        ("no room", tight, Packs::Reply(pack_reply()), "too small", 0),
        ("an old manifest", offered(), Packs::Forbidden, "may not publish index:pack", 1),
        ("an error", offered(), Packs::Reply(json!({ "error": "busy" })), "could not build it: busy", 1),
        ("an empty pack", offered(), Packs::Reply(empty), "empty", 1),
        ("no index", offered(), Packs::Reply(no_index), "no index", 1),
        ("too big", offered(), Packs::Reply(too_big), "does not fit", 1),
    ];
    for (name, settings, packs, why, requests) in cases {
        let chars = settings.max_context_chars;
        let asked = ask(settings, packs).await;
        let user = asked.messages.as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_owned();
        if chars == 24_000 {
            assert_eq!(user, before, "{name}");
            assert_eq!(asked.done.sources, context.sources, "{name}");
        }
        assert_eq!(asked.messages.as_array().unwrap().len(), 2, "{name}");
        assert_eq!(pack_requests(&asked).len(), requests, "{name}");
        let pack = asked.done.pack.expect(name);
        assert!(!pack.used && pack.reason.as_deref().unwrap().contains(why), "{name}: {pack:?}");
        // The run says why, except for the pack that only turns out not to fit
        // when the prompt is built.
        if name != "too big" {
            assert!(asked.steps[1].starts_with("pack: No Context Pack: "), "{name}: {:?}", asked.steps);
        }
    }
}

#[tokio::test]
async fn a_question_without_workspace_context_asks_for_no_pack() {
    let mut settings = offered();
    settings.context_chunks = 0;
    let asked = ask(settings, Packs::Reply(pack_reply())).await;
    assert!(pack_requests(&asked).is_empty());
    assert_eq!(asked.done.pack, None);
    assert!(asked.steps.iter().all(|step| !step.starts_with("pack:")), "{:?}", asked.steps);
}
