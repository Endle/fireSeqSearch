//! `GET /status`: everything a control panel shows, in one call. `/server_info`
//! stays the small, stable answer the browser addon checks before a search.

use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use log::{error, info};

use crate::app_state::AppState;
use crate::indexer::summarizer::SummarizerActivity;
use crate::indexer::IndexerStatus;
use crate::knowledge_base::{page_info, KbPage, KbStatus, PageInfo};
use crate::llm_backend::ModelStatus;

/// More than this many failed pages are only counted.
const MAX_FAILURES: usize = 5;

#[derive(serde::Serialize)]
pub struct StatusResponse {
    pub version: String,
    pub notebook_path: String,
    pub started_at: u64,
    pub models: Models,
    pub indexer: Option<IndexerStatus>,
    pub summarizer: Option<Summaries>,
    /// `None` when this notebook flavour has no generated pages.
    pub kb: Option<KnowledgeBase>,
}

#[derive(serde::Serialize)]
pub struct Models {
    pub embed: ModelStatus,
    pub chat: ModelStatus,
}

#[derive(serde::Serialize)]
pub struct Summaries {
    pub ok: i64,
    pub pending: i64,
    pub failed: i64,
    #[serde(flatten)]
    pub activity: SummarizerActivity,
    pub failures: Vec<FailedSummary>,
}

#[derive(serde::Serialize)]
pub struct FailedSummary {
    pub page: String,
    pub error: Option<String>,
}

#[derive(serde::Serialize)]
pub struct KnowledgeBase {
    pub job: KbStatus,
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
        pages: page_info(Path::new(&app.server_info.notebook_path), KbPage::Topic).into_iter().collect(),
    });
    Json(StatusResponse {
        version: app.server_info.version.clone(),
        notebook_path: app.server_info.notebook_path.clone(),
        started_at: app.started_at,
        models: Models { embed, chat },
        indexer,
        summarizer: summaries(&app),
        kb,
    })
}

fn summaries(app: &AppState) -> Option<Summaries> {
    let activity = app.summarizer.as_ref()?.activity();
    let counts = app.store.count_summary_status();
    let failures = app.store.failed_summaries(MAX_FAILURES);
    match (counts, failures) {
        (Ok((ok, pending, failed)), Ok(failures)) => Some(Summaries {
            ok,
            pending,
            failed,
            activity,
            failures: failures.into_iter().map(|(page, error)| FailedSummary { page, error }).collect(),
        }),
        (Err(e), _) | (_, Err(e)) => {
            error!("/status: {}", e);
            None
        }
    }
}

#[derive(serde::Serialize)]
pub struct Retried {
    pub retried: usize,
}

/// Gives the pages without a summary another chance. Takes a JSON body, even an
/// empty object, for the same reason as `/kb/generate`: other websites can't
/// send one.
pub async fn retry_summaries(
    State(app): State<Arc<AppState>>,
    Json(_): Json<serde_json::Value>,
) -> Result<(StatusCode, Json<Retried>), StatusCode> {
    let summarizer = app.summarizer.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let retried = app.store.retry_failed_summaries().map_err(|e| {
        error!("/summaries/retry: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    info!("retrying {} failed summaries", retried);
    summarizer.wake();
    Ok((StatusCode::ACCEPTED, Json(Retried { retried })))
}
