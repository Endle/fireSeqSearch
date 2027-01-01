//! `GET /status`: everything a control panel shows, in one call. `/server_info`
//! stays the small, stable answer the browser addon checks before a search.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::Json;

use crate::app_state::AppState;
use crate::indexer::IndexerStatus;
use crate::knowledge_base::{KbPage, KbStatus, PageInfo, Pages};
use crate::llm_backend::ModelStatus;

#[derive(serde::Serialize)]
pub struct StatusResponse {
    pub version: String,
    pub software: crate::note_intake::NotebookSoftware,
    pub notebook_path: String,
    pub started_at: u64,
    pub models: Models,
    pub indexer: Option<IndexerStatus>,
    /// `None` when this notebook flavour has no generated pages.
    pub kb: Option<KnowledgeBase>,
}

#[derive(serde::Serialize)]
pub struct Models {
    pub embed: ModelStatus,
    pub chat: ModelStatus,
}

#[derive(serde::Serialize)]
pub struct KnowledgeBase {
    pub job: KbStatus,
    /// The pages that wait for it.
    pub queue: Vec<KbPage>,
    /// Page → why it could not be written the last time.
    pub failed: BTreeMap<String, String>,
    /// The pages that exist.
    pub pages: Vec<PageInfo>,
}

pub async fn status(State(app): State<Arc<AppState>>) -> Json<StatusResponse> {
    let (embed, chat) = app.backend.status().await;
    let indexer = match &app.indexer {
        Some(handle) => Some(handle.status.read().await.clone()),
        None => None,
    };
    let kb = app.kb.as_ref().map(|job| KnowledgeBase {
        job: job.status(),
        queue: job.queue(),
        failed: job.failed(),
        pages: Pages::for_app(&app).infos(),
    });
    Json(StatusResponse {
        version: app.server_info.version.clone(),
        software: app.server_info.software.clone(),
        notebook_path: app.server_info.notebook_path.clone(),
        started_at: app.started_at,
        models: Models { embed, chat },
        indexer,
        kb,
    })
}
