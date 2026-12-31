//! How a model that goes away and comes back shows up in the status.
//! Uses a stand-in for the model server; nothing is downloaded or spawned.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use fire_seq_search_server::llm_backend::{EndpointSource, LlmBackend, LlmBackendConfig, LlmFlavour, Message, ModelState};
use serde_json::{json, Value};

/// Serves `/health`, chat and embeddings, all of them 503 while `up` is false.
async fn model_server(up: Arc<AtomicBool>) -> String {
    let check = move |up: &AtomicBool| if up.load(Ordering::SeqCst) { Ok(()) } else { Err(StatusCode::SERVICE_UNAVAILABLE) };
    let (a, b, c) = (up.clone(), up.clone(), up);
    let app = axum::Router::new()
        .route("/health", get(move || async move { check(&a) }))
        .route("/v1/chat/completions", post(move || async move {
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

#[tokio::test]
async fn a_server_with_health_goes_down_and_comes_back() {
    let up = Arc::new(AtomicBool::new(true));
    let url = model_server(up.clone()).await;
    let b = backend(&url, &url, LlmFlavour::LlamaServer).await;
    let ask = || vec![Message { role: "user".into(), content: "hi".into() }];

    up.store(false, Ordering::SeqCst);
    assert!(b.chat(ask()).await.unwrap_err().is_unavailable());
    let (_, chat) = b.status().await;
    assert_eq!((chat.state, chat.error.as_deref()), (ModelState::Down, Some("still loading")));

    up.store(true, Ordering::SeqCst);
    b.chat(ask()).await.unwrap();
    assert_eq!(b.status().await.1.state, ModelState::Up);
}

#[tokio::test]
async fn a_server_without_health_is_judged_by_its_last_answer() {
    let url = model_server(Arc::new(AtomicBool::new(true))).await;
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
    let shown = format!("{} {}", chat.address, chat.error.unwrap());
    assert!(!shown.contains("secret"), "{shown}");

    let b = backend(&url, &url, LlmFlavour::Ollama).await;
    b.chat(ask()).await.unwrap();
    assert_eq!(b.status().await.1.state, ModelState::Up);
}
