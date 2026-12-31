//! What happens to the summary backlog when a model goes away and comes back.
//! Uses a stand-in for the model server; nothing is downloaded or spawned.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use fire_seq_search_server::indexer::summarizer::SummarizerState;
use fire_seq_search_server::indexer::{IndexerHandle, Store, Summarizer};
use fire_seq_search_server::llm_backend::{EndpointSource, LlmBackend, LlmBackendConfig, LlmFlavour, Message, ModelState};
use fire_seq_search_server::note_intake::NotebookSoftware;
use serde_json::{json, Value};

/// Serves `/health`, chat and embeddings, all of them 503 while `up` is false.
async fn model_server(up: Arc<AtomicBool>, chats: Arc<AtomicUsize>) -> String {
    let check = move |up: &AtomicBool| if up.load(Ordering::SeqCst) { Ok(()) } else { Err(StatusCode::SERVICE_UNAVAILABLE) };
    let (a, b, c) = (up.clone(), up.clone(), up);
    let app = axum::Router::new()
        .route("/health", get(move || async move { check(&a) }))
        .route("/v1/chat/completions", post(move || async move {
            chats.fetch_add(1, Ordering::SeqCst);
            check(&b).map(|_| Json(json!({"choices": [{"message": {"role": "assistant", "content": "A note about coffee."}}]})))
        }))
        .route("/v1/embeddings", post(move |Json(r): Json<Value>| async move {
            let n = r["input"].as_array().unwrap().len();
            check(&c).map(|_| Json(json!({"data": vec![json!({"embedding": vec![0.5; 1024]}); n]})))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn backend(embed: &str, chat: &str, chat_flavour: LlmFlavour) -> LlmBackend {
    let external = |url: &str, flavour| EndpointSource::External { url: url.to_string(), flavour, api_key: None };
    LlmBackend::launch(LlmBackendConfig {
        embed: external(embed, LlmFlavour::LlamaServer),
        chat: external(chat, chat_flavour),
        embed_model_name: "embedder".into(),
        chat_model_name: "chatter".into(),
        llama_server_bin: PathBuf::new(),
    }).await.unwrap()
}

async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never happened: {what}");
}

#[tokio::test]
async fn an_outage_costs_no_attempts_and_the_backlog_goes_on_afterwards() {
    let graph = tempfile::tempdir().unwrap();
    std::fs::create_dir(graph.path().join("pages")).unwrap();
    std::fs::write(graph.path().join("pages/Coffee.md"), "- the coffee here was better than last time\n").unwrap();
    let store = Arc::new(Store::open(&graph.path().join("db.sqlite")).unwrap());
    store.upsert_note("pages/Coffee.md", "Coffee", 0, &[0; 32]).unwrap();

    let (up, chats) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicUsize::new(0)));
    let url = model_server(up.clone(), chats.clone()).await;
    let backend = Arc::new(backend(&url, &url, LlmFlavour::LlamaServer).await);
    up.store(false, Ordering::SeqCst);

    let summarizer = Summarizer::spawn(
        store.clone(), backend.clone(), graph.path().to_path_buf(), IndexerHandle::default(), NotebookSoftware::Logseq, None,
    );
    let waiting = || summarizer.activity().state == SummarizerState::Waiting;
    until("waiting for the model", waiting).await;
    assert!(summarizer.activity().detail.unwrap().contains("503"));
    let (_, chat) = backend.status().await;
    assert_eq!((chat.state, chat.error.as_deref()), (ModelState::Down, Some("still loading")));

    // More tries than a page is allowed.
    for n in 2..6 {
        summarizer.wake();
        until("another try", || chats.load(Ordering::SeqCst) >= n && waiting()).await;
    }
    assert_eq!(store.count_summary_status().unwrap(), (0, 1, 0), "still pending, not failed");

    up.store(true, Ordering::SeqCst);
    summarizer.wake();
    until("the summary", || store.count_summary_status().unwrap() == (1, 0, 0)).await;
    assert_eq!(backend.status().await.1.state, ModelState::Up);
}

#[tokio::test]
async fn a_server_without_health_is_judged_by_its_last_answer() {
    let (up, chats) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicUsize::new(0)));
    let url = model_server(up.clone(), chats).await;
    let nobody = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://user:secret@{}", l.local_addr().unwrap())
    };
    let ask = || vec![Message { role: "user".into(), content: "hi".into() }];

    let b = backend(&url, &nobody, LlmFlavour::Ollama).await;
    assert_eq!(b.status().await.1.state, ModelState::Unknown);
    assert!(b.chat(ask()).await.unwrap_err().is_unavailable());
    let (embed, chat) = b.status().await;
    assert_eq!((embed.state, chat.state), (ModelState::Up, ModelState::Down));
    assert!(!b.is_down().await, "only the next request can tell, so the summarizer has to try");
    let shown = format!("{} {}", chat.address, chat.error.unwrap());
    assert!(!shown.contains("secret"), "{shown}");

    let b = backend(&url, &url, LlmFlavour::Ollama).await;
    b.chat(ask()).await.unwrap();
    assert_eq!(b.status().await.1.state, ModelState::Up);
}
