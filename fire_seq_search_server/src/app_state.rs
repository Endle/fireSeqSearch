//! Application state container handed to every HTTP handler via axum's
//! `State<Arc<AppState>>`. Holds the long-lived dependencies (LLM backend,
//! SQLite store, indexer/summarizer handles) plus the configuration that
//! describes this server instance.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::ServerInformation;
use crate::indexer::{IndexerHandle, Store, SummarizerHandle};
use crate::knowledge_base::KbJob;
use crate::llm_backend::LlmBackend;

pub struct AppState {
    /// Unix time.
    pub started_at: u64,
    pub server_info: ServerInformation,
    pub backend: Arc<LlmBackend>,
    pub store: Arc<Store>,
    pub min_score: f32,
    pub indexer: Option<IndexerHandle>,
    pub summarizer: Option<SummarizerHandle>,
    /// `None` when this notebook flavour has no generated pages.
    pub kb: Option<Arc<KbJob>>,
}

impl AppState {
    pub fn new(
        server_info: ServerInformation,
        backend: Arc<LlmBackend>,
        store: Arc<Store>,
        min_score: f32,
    ) -> Self {
        AppState {
            started_at: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            server_info,
            backend,
            store,
            min_score,
            indexer: None,
            summarizer: None,
            kb: None,
        }
    }
}
