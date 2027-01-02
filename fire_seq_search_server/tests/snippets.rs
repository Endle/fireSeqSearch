//! What a search shows of a note is embedded in advance. Uses a stand-in for the embedding
//! server that counts the texts it gets.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::routing::post;
use axum::Json;
use fire_seq_search_server::generate_server_info_for_test;
use fire_seq_search_server::indexer::{Indexer, IndexerHandle, Store};
use fire_seq_search_server::llm_backend::{EndpointSource, LlmBackend, LlmBackendConfig, LlmFlavour};
use fire_seq_search_server::note_intake::NotebookSoftware::Logseq;
use fire_seq_search_server::semantic_query::semantic_query;
use serde_json::{json, Value};

/// Each word it knows is a direction.
const WORDS: [&str; 3] = ["coffee", "tea", "train"];

async fn embedder(asked: Arc<Mutex<Vec<String>>>) -> LlmBackend {
    let app = axum::Router::new().route("/v1/embeddings", post(move |Json(r): Json<Value>| async move {
        let texts: Vec<String> = serde_json::from_value(r["input"].clone()).unwrap();
        let embed = |t: &String| {
            let mut v = vec![0.0f32; 1024];
            WORDS.iter().enumerate().filter(|(_, w)| t.contains(*w)).for_each(|(i, _)| v[i] = 1.0);
            let size = v.iter().sum::<f32>().sqrt().max(1.0);
            json!({"embedding": v.iter().map(|x| x / size).collect::<Vec<_>>()})
        };
        let data: Vec<Value> = texts.iter().map(embed).collect();
        asked.lock().unwrap().extend(texts);
        Json(json!({"data": data}))
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = || EndpointSource::External { url: url.clone(), flavour: LlmFlavour::Ollama, api_key: None };
    LlmBackend::launch(LlmBackendConfig {
        embed: server(),
        chat: server(),
        embed_model_name: "embedder".into(),
        chat_model_name: "chatter".into(),
        llama_server_bin: PathBuf::new(),
    }).await.unwrap()
}

#[tokio::test]
async fn a_search_only_embeds_the_question_once_the_snippets_are_ready() {
    let notebook = tempfile::tempdir().unwrap();
    let page = |name: &str, text: &str| {
        std::fs::create_dir_all(notebook.path().join("pages")).unwrap();
        let path = notebook.path().join("pages").join(name);
        let rewritten = path.exists();
        std::fs::write(&path, text).unwrap();
        if rewritten {
            // A change within the same second isn't noticed.
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
            std::fs::File::options().write(true).open(path).unwrap().set_modified(later).unwrap();
        }
    };
    page("Morning.md", "- a cup of tea\n- the coffee was cold\n- the train was late\n");
    page("Trip.md", "- the train to Ottawa\n\t- coffee on board\n");

    let asked = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(embedder(asked.clone()).await);
    let store = Arc::new(Store::open(&notebook.path().join("test.sqlite")).unwrap());
    let handle = IndexerHandle::default();
    let indexer = Indexer::new(store.clone(), backend.clone(), notebook.path().into(), handle.clone(), Logseq);
    let server = generate_server_info_for_test();
    let taken = || std::mem::take(&mut *asked.lock().unwrap());
    let search = async |word: &str| {
        let hits = semantic_query(word, 10, &backend, &handle, &store, 0.0, &server).await.unwrap();
        let shown = |title: &str| hits.iter().find(|h| h.title == title).unwrap().top_snippet.clone();
        (shown("Morning"), shown("Trip"))
    };

    indexer.scan_once().await.unwrap();
    taken();
    let coffee = ("- the coffee was cold".to_string(), "- the train to Ottawa\n\t- coffee on board".to_string());
    assert_eq!(search("coffee").await, coffee);
    // The question and the three bullets of `Morning`. `Trip` has only one to show.
    assert_eq!(taken().len(), 1 + 3);
    assert_eq!(search("coffee").await, coffee);
    assert_eq!(taken(), ["coffee"]);

    page("Evening.md", "- more tea\n- no train\n");
    page("Morning.md", "- a cup of tea\n- the coffee was hot\n- the train was late\n");
    indexer.scan_once().await.unwrap();
    taken();
    indexer.prepare_snippets().await.unwrap();
    let mut new = taken();
    new.sort();
    assert_eq!(new, ["# Evening\n\n- more tea", "# Evening\n\n- no train", "# Morning\n\n- the coffee was hot"]);
    assert_eq!(store.snippet_keys().unwrap().len(), 5, "the cold coffee is forgotten");
    assert_eq!(search("coffee").await.0, "- the coffee was hot");
    assert_eq!(taken(), ["coffee"]);
    indexer.prepare_snippets().await.unwrap();
    assert!(taken().is_empty());
}
