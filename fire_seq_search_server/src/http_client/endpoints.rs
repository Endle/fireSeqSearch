use std::sync::Arc;
use log::{debug, error, info};

use crate::knowledge_base::own::Offer;
use crate::knowledge_base::questions::{Answer, Picks};
use crate::knowledge_base::view::{TopicRow, TopicView};
use crate::knowledge_base::{self, Claim, KbJob, KbPage, KbStatus};
use crate::llm_backend::Message;
use crate::app_state::AppState;
use crate::config::ServerInformation;
use crate::semantic_query::{semantic_query, PageHit, SEARCH_HITS};
use axum::http::StatusCode;
use axum::Json;
use axum::extract::State;
use axum::extract::{Path, Query};

#[derive(serde::Serialize)]
pub struct IndexerStatusJson {
    pub total_notes: usize,
    pub indexed_notes: usize,
    pub indexed_chunks: usize,
    pub in_flight: bool,
    pub last_scan_at: Option<u64>,
}

#[derive(serde::Serialize)]
pub struct ServerInfoResponse {
    #[serde(flatten)]
    pub info: ServerInformation,
    pub indexer: Option<IndexerStatusJson>,
}

pub async fn get_server_info(
    State(engine_arc): State<Arc<AppState>>,
) -> Json<ServerInfoResponse> {
    let indexer = if let Some(ref handle) = engine_arc.indexer {
        let s = handle.status.read().await;
        Some(IndexerStatusJson {
            total_notes: s.total_notes,
            indexed_notes: s.indexed_notes,
            indexed_chunks: s.indexed_chunks,
            in_flight: s.in_flight,
            last_scan_at: s.last_scan_at,
        })
    } else {
        None
    };
    Json(ServerInfoResponse {
        info: engine_arc.server_info.clone(),
        indexer,
    })
}

pub async fn reindex(
    State(engine_arc): State<Arc<AppState>>,
) -> StatusCode {
    match &engine_arc.indexer {
        Some(handle) => {
            handle.reindex_notify.notify_one();
            StatusCode::ACCEPTED
        }
        None => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(serde::Deserialize)]
pub struct KbGenerateRequest {
    /// `Topic`, or the name of a topic on it.
    pub page: String,
    /// Forget the model's earlier answers about this page and ask everything again.
    #[serde(default)]
    pub start_over: bool,
}

/// `202` when the job was started or has to wait for another one, `409` when this page is
/// already being written or waiting; both with the status of the running job. `404` if
/// there is no such topic. The body has to be sent as JSON: that makes a browser ask for
/// permission first, which this server never grants, so no other website can start a job.
pub async fn kb_generate(
    State(engine_arc): State<Arc<AppState>>,
    Json(req): Json<KbGenerateRequest>,
) -> Result<(StatusCode, Json<KbStatus>), StatusCode> {
    let job = engine_arc.kb.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    let page = knowledge_base::find(&engine_arc, &job, &req.page).ok_or(StatusCode::NOT_FOUND)?;
    Ok(start(engine_arc, job, page, req.start_over))
}

fn start(app: Arc<AppState>, job: Arc<KbJob>, page: KbPage, start_over: bool) -> (StatusCode, Json<KbStatus>) {
    let code = match knowledge_base::start(app, job.clone(), page, start_over) {
        Claim::Started | Claim::Queued => StatusCode::ACCEPTED,
        Claim::Double => StatusCode::CONFLICT,
    };
    (code, Json(job.status()))
}

#[derive(serde::Deserialize)]
pub struct KbTermsRequest {
    /// The name of a thing, as it was typed.
    pub name: String,
}

/// The words to find the notes about something by, and how many notes have each: what
/// `kb_define` takes. `null` if what was typed is a question, a topic already, or in too few
/// notes. Takes a second or two.
pub async fn kb_terms(State(app): State<Arc<AppState>>, Json(req): Json<KbTermsRequest>) -> Result<Json<Option<Offer>>, StatusCode> {
    let job = app.kb.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    knowledge_base::offer(app, job, req.name).await.map(Json).map_err(|e| {
        error!("knowledge base: no words: {e}");
        StatusCode::SERVICE_UNAVAILABLE
    })
}

#[derive(serde::Deserialize)]
pub struct KbDefineRequest {
    pub name: String,
    pub words: Vec<String>,
}

/// Defines a topic by the words that its notes have, in a line on `My topics`, and starts
/// its page as `kb_generate` does. One that the user defined before gets these words instead.
/// `400` if the name can't be that of a page, or if no note has one of the words. `202` also if
/// the page is being written already: the words are saved, and the next version has them.
pub async fn kb_define(
    State(app): State<Arc<AppState>>,
    Json(req): Json<KbDefineRequest>,
) -> Result<(StatusCode, Json<KbStatus>), StatusCode> {
    let job = app.kb.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    let page = look(app.clone(), move |app, job| knowledge_base::define(app, job, &req.name, &req.words)).await?;
    let (_, status) = start(app, job, page.ok_or(StatusCode::BAD_REQUEST)?, false);
    Ok((StatusCode::ACCEPTED, status))
}

pub async fn kb_status(
    State(engine_arc): State<Arc<AppState>>,
) -> Result<Json<KbStatus>, StatusCode> {
    let job = engine_arc.kb.as_ref().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    Ok(Json(job.status()))
}

/// The topics with their number of notes, and whether they have a page. `null` if there
/// is no `Topic` page yet.
pub async fn kb_topics(State(app): State<Arc<AppState>>) -> Result<Json<Option<Vec<TopicRow>>>, StatusCode> {
    look(app, |app, job| knowledge_base::topics(app, job)).await.map(Json)
}

#[derive(serde::Deserialize)]
pub struct TopicQuery {
    sub: Option<String>,
}

/// The notes of a topic with what they say about it, and its page if it has one. With
/// `?sub=Cruise`, only the notes of that sub-topic.
pub async fn kb_topic(
    Path(name): Path<String>,
    Query(query): Query<TopicQuery>,
    State(app): State<Arc<AppState>>,
) -> Result<Json<TopicView>, StatusCode> {
    let found = look(app, move |app, job| knowledge_base::topic(app, job, &name, query.sub.as_deref())).await?;
    found.map(Json).ok_or(StatusCode::NOT_FOUND)
}

/// Runs something that reads the notes, away from the other requests.
async fn look<T: Send + 'static>(
    app: Arc<AppState>,
    f: impl FnOnce(&AppState, &KbJob) -> Result<T, String> + Send + 'static,
) -> Result<T, StatusCode> {
    let job = app.kb.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    let found = tokio::task::spawn_blocking(move || f(&app, &job)).await.map_err(|e| e.to_string());
    found.and_then(|r| r).map_err(|e| {
        error!("knowledge base: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

#[derive(serde::Deserialize)]
pub struct KbAskRequest {
    pub question: String,
    /// Left out, the server finds the topic.
    pub topic: Option<String>,
}

/// The entries of a topic's page that say something about a question. Takes as long as the
/// model needs to read the page: 3 to 10 seconds, and more while a page is being written.
pub async fn kb_ask(State(app): State<Arc<AppState>>, Json(req): Json<KbAskRequest>) -> Result<Json<Answer>, StatusCode> {
    let job = app.kb.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    if req.question.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    knowledge_base::ask(app, job, req.question, req.topic).await.map(Json).map_err(|e| {
        error!("knowledge base: no answer: {e}");
        StatusCode::SERVICE_UNAVAILABLE
    })
}

#[derive(serde::Deserialize)]
pub struct PickRequest {
    pub question: String,
}

/// The notes that say something about a question, picked by the chat model from a long list of
/// search results. Takes about as long as `kb_ask`, and needs no generated page.
pub async fn pick(State(app): State<Arc<AppState>>, Json(req): Json<PickRequest>) -> Result<Json<Picks>, StatusCode> {
    if req.question.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    knowledge_base::pick(app, req.question).await.map(Json).map_err(|e| {
        error!("no notes picked: {e}");
        StatusCode::SERVICE_UNAVAILABLE
    })
}

#[derive(serde::Serialize)]
pub struct KbPrompts {
    page: &'static str,
    prompts: &'static [knowledge_base::topics::Prompt],
}

/// What the model is asked for `Topic`, for the page of a single topic, for a question, and for
/// the words of a topic that the user defines.
pub async fn kb_prompts(State(app): State<Arc<AppState>>) -> Json<[KbPrompts; 4]> {
    let prompts = match app.server_info.software {
        crate::note_intake::NotebookSoftware::Obsidian => &knowledge_base::entries::VAULT_PROMPTS,
        _ => &knowledge_base::entries::PROMPTS,
    };
    Json([
        KbPrompts { page: "Topic", prompts: &knowledge_base::topics::PROMPTS },
        KbPrompts { page: "Page of a topic", prompts },
        KbPrompts { page: "Question", prompts: &knowledge_base::questions::PROMPTS },
        KbPrompts { page: "Topic of your own", prompts: &knowledge_base::own::PROMPTS },
    ])
}

/// URL-decode the path-captured term and run the same CJK whitespace
/// normalization as always. Kept inline here since `/query` is the only caller.
fn term_preprocess(term: String) -> String {
    let term = term.replace("%20", " ");
    let term_vec = crate::decode_cjk_str(term);
    term_vec.join(" ")
}

pub async fn query(
    Path(term): Path<String>,
    State(engine_arc): State<Arc<AppState>>,
) -> Result<Json<Vec<PageHit>>, StatusCode> {
    let term = term_preprocess(term);
    info!("Semantic search: {}", &term);

    let indexer = match &engine_arc.indexer {
        Some(h) => h,
        None => {
            // Distinguish "indexer still warming" from "no hits" so a client
            // can surface a real status to the user instead of an empty list.
            debug!("Indexer not ready, returning 503");
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    };

    match semantic_query(
        &term,
        SEARCH_HITS,
        &engine_arc.backend,
        indexer,
        &engine_arc.store,
        engine_arc.min_score,
        &engine_arc.server_info,
    )
    .await
    {
        Ok(hits) => Ok(Json(hits)),
        Err(e) => {
            error!("Semantic query failed: {}", e);
            Ok(Json(vec![]))
        }
    }
}

#[derive(serde::Deserialize)]
pub struct HighlightRequest {
    pub query: String,
    pub chunk_id: i64,
}

#[derive(serde::Serialize)]
pub struct HighlightResponse {
    pub highlight: String,
}

const PAGE_BUDGET_CHARS: usize = 32_000; // ~8K tokens at chars/4
/// Bounds the user-controlled string that ends up in the LLM prompt.
const MAX_QUERY_CHARS: usize = 4000;

pub async fn highlight(
    State(engine_arc): State<Arc<AppState>>,
    Json(req): Json<HighlightRequest>,
) -> Json<HighlightResponse> {
    if req.query.chars().count() > MAX_QUERY_CHARS {
        error!(
            "/highlight: query too long ({} chars, max {})",
            req.query.chars().count(),
            MAX_QUERY_CHARS
        );
        return Json(HighlightResponse { highlight: String::new() });
    }
    let store = &engine_arc.store;

    // chunk lookup
    let chunk = match store.get_chunks_by_ids(&[req.chunk_id]) {
        Ok(mut v) if !v.is_empty() => v.remove(0),
        Ok(_) => {
            error!("/highlight: chunk_id {} not found", req.chunk_id);
            return Json(HighlightResponse { highlight: String::new() });
        }
        Err(e) => {
            error!("/highlight: store error: {}", e);
            return Json(HighlightResponse { highlight: String::new() });
        }
    };

    // note + page-file lookup
    let note = match store.get_notes_by_ids(&[chunk.note_id]) {
        Ok(mut v) if !v.is_empty() => v.remove(0),
        _ => {
            error!("/highlight: note_id {} not found", chunk.note_id);
            return Json(HighlightResponse { highlight: String::new() });
        }
    };

    let notebook_path = std::path::PathBuf::from(&engine_arc.server_info.notebook_path);
    let page_path = notebook_path.join(&note.rel_path);
    let page_raw = match std::fs::read_to_string(&page_path) {
        Ok(s) => s,
        Err(e) => {
            error!("/highlight: cannot read {}: {}", page_path.display(), e);
            // fall back to the chunk text alone
            chunk.text.clone()
        }
    };
    let page_clean = crate::note_intake::preprocess(&engine_arc.server_info.software, &page_raw);
    let page_clipped = clip_chars(&page_clean, PAGE_BUDGET_CHARS);

    // strip the chunker's "# {title}\n\n" prefix from the anchor
    let anchor = strip_title_prefix(&chunk.text, &note.page_title);

    info!(
        "/highlight in: query={:?} chunk_id={} note={:?} page_chars={} anchor_chars={}",
        req.query,
        req.chunk_id,
        note.page_title,
        page_clipped.chars().count(),
        anchor.chars().count(),
    );

    let prompt = format!(
        "You will be given a search query, an anchor (a specific bullet the user \
retrieved), and the full Markdown page that contains the anchor. Extract 1-2 \
sentences from the PAGE that best answer the query. Prefer sentences from or \
near the anchor, but if a different sentence on the page is a clearly better \
answer, use that.\n\n\
Rules:\n\
- Return ONLY text that appears verbatim in the page.\n\
- Do NOT paraphrase, summarize, or invent content.\n\
- Strip Markdown bullet markers (`-`, `*`), indentation, and `[[wikilinks]]` \
brackets from the output (keep the link text).\n\
- If nothing on the page relates to the query, return an empty string.\n\
- Do NOT explain. Return the extracted text and nothing else.\n\n\
<query>{}</query>\n\n<anchor>\n{}\n</anchor>\n\n<page>\n{}\n</page>",
        req.query, anchor, page_clipped,
    );

    let messages = vec![Message { role: "user".to_string(), content: prompt }];
    let highlight = match engine_arc.backend.chat(messages).await {
        Ok(text) => {
            info!("/highlight out: {:?}", text);
            text
        }
        Err(e) => {
            error!("/highlight chat call failed: {}", e);
            anchor.lines().next().unwrap_or("").to_string()
        }
    };
    Json(HighlightResponse { highlight })
}

fn strip_title_prefix(chunk_text: &str, page_title: &str) -> String {
    let prefix = format!("# {}\n\n", page_title);
    chunk_text
        .strip_prefix(&prefix)
        .unwrap_or(chunk_text)
        .to_string()
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>() + "\n…[truncated]"
    }
}

