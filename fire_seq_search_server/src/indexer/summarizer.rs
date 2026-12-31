use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::{error, info, warn};
use tokio::sync::{mpsc, Notify};

use crate::indexer::store::{Store, SUMMARY_IN_PROGRESS, SUMMARY_OK};
use crate::indexer::IndexerHandle;
use crate::knowledge_base::KbJob;
use crate::llm_backend::{clip, LlmBackend, LlmError, Message};
use crate::note_intake::{narrative_chars, preprocess, NotebookSoftware};

const PAGE_BUDGET_CHARS: usize = 8000;
const QUEUE_CAPACITY: usize = 256;
/// The check is one indexed lookup, and somebody may be watching new notes come in.
const IDLE_POLL_SECS: u64 = 5;
const PAUSE_POLL_SECS: u64 = 2;
/// How long to leave a model alone that could not be reached.
const MODEL_RETRY_SECS: u64 = 15;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SummarizerState {
    #[default]
    Idle,
    Working,
    /// A knowledge-base page is being generated.
    Paused,
    /// A model can't be reached; see `detail`.
    Waiting,
}

/// What the background worker is doing right now.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct SummarizerActivity {
    pub state: SummarizerState,
    /// The page while working, the reason while waiting.
    pub detail: Option<String>,
}

#[derive(Clone)]
pub struct SummarizerHandle {
    queue_high: mpsc::Sender<i64>,
    activity: Arc<Mutex<SummarizerActivity>>,
    wake: Arc<Notify>,
}

impl SummarizerHandle {
    /// Best-effort: queue a note for high-priority summarization. If the
    /// channel is full or the worker has shut down, drop silently — the
    /// note still has whatever status it had (NONE / QUEUED_LOW / IN_PROGRESS / OK)
    /// so it'll get processed eventually.
    pub fn request_high_priority(&self, note_id: i64) {
        let _ = self.queue_high.try_send(note_id);
    }

    pub fn activity(&self) -> SummarizerActivity {
        self.activity.lock().unwrap().clone()
    }

    /// Look for work now instead of at the next periodic check.
    pub fn wake(&self) {
        self.wake.notify_one();
    }
}

/// Why a page got no summary.
enum Failure {
    /// The model can't be reached. Not this page's fault, so it isn't counted.
    Unavailable(String),
    Page(String),
}

impl From<LlmError> for Failure {
    fn from(e: LlmError) -> Self {
        if e.is_unavailable() { Failure::Unavailable(e.to_string()) } else { Failure::Page(e.to_string()) }
    }
}

pub struct Summarizer {
    store: Arc<Store>,
    backend: Arc<LlmBackend>,
    notebook_path: PathBuf,
    rx_high: mpsc::Receiver<i64>,
    handle: IndexerHandle,
    software: NotebookSoftware,
    kb: Option<Arc<KbJob>>,
    activity: Arc<Mutex<SummarizerActivity>>,
    wake: Arc<Notify>,
}

impl Summarizer {
    pub fn spawn(
        store: Arc<Store>,
        backend: Arc<LlmBackend>,
        notebook_path: PathBuf,
        handle: IndexerHandle,
        software: NotebookSoftware,
        kb: Option<Arc<KbJob>>,
    ) -> SummarizerHandle {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let activity = Arc::new(Mutex::new(SummarizerActivity::default()));
        let wake = Arc::new(Notify::new());
        let public = SummarizerHandle { queue_high: tx, activity: activity.clone(), wake: wake.clone() };
        let s = Self { store, backend, notebook_path, rx_high: rx, handle, software, kb, activity, wake };
        tokio::spawn(async move { s.run().await });
        public
    }

    fn show(&self, state: SummarizerState, detail: Option<String>) {
        *self.activity.lock().unwrap() = SummarizerActivity { state, detail };
    }

    async fn run(mut self) {
        if let Ok(n) = self.store.reset_in_progress() {
            if n > 0 {
                info!("summarizer: reset {} stale IN_PROGRESS rows on startup", n);
            }
        }
        if let Ok(n) = self.store.requeue_summaries_missing_embedding() {
            if n > 0 {
                info!(
                    "summarizer: backfill — requeued {} summaries missing embeddings",
                    n
                );
            }
        }
        match self.scrub_stale_summaries().await {
            Ok((p, r)) if p > 0 || r > 0 => info!(
                "summarizer: scrubbed stale summaries — purged {} (no content), requeued {} (junk text)",
                p, r
            ),
            Ok(_) => {}
            Err(e) => error!("summarizer: scrub_stale_summaries: {}", e),
        }
        loop {
            // 1. High-priority first, non-blocking.
            if let Ok(note_id) = self.rx_high.try_recv() {
                self.process(note_id).await;
                continue;
            }
            // The backlog waits while a knowledge-base page is being generated:
            // somebody is watching that one, and they share one chat backend.
            if self.kb.as_ref().is_some_and(|kb| kb.is_running()) {
                self.show(SummarizerState::Paused, None);
                tokio::time::sleep(Duration::from_secs(PAUSE_POLL_SECS)).await;
                continue;
            }
            // 2. Backlog.
            match self.store.pull_summary_candidate() {
                Ok(Some(note_id)) => {
                    self.process(note_id).await;
                    continue;
                }
                Ok(None) => {} // backlog empty
                Err(e) => {
                    error!("summarizer: pull_summary_candidate: {}", e);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            }
            // 3. Nothing pending; wait for either a high-priority hit or a
            // periodic re-check (in case the indexer added new low-pri rows).
            self.show(SummarizerState::Idle, None);
            tokio::select! {
                some = self.rx_high.recv() => match some {
                    Some(note_id) => self.process(note_id).await,
                    None => return, // sender dropped, app shutting down
                },
                _ = self.wake.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(IDLE_POLL_SECS)) => {},
            }
        }
    }

    /// One-shot startup cleanup of summaries the current rules would not have
    /// produced. Two cases, both legacies of the old instruction-based prompt:
    ///   - the page has no narrative content → mark it OK with no summary;
    ///   - the page is fine but the stored summary is junk (`Empty.`, `""`,
    ///     `Summary:`, `空页面`, …) → re-queue so the new prompt regenerates it.
    /// Idempotent — a no-op once the corpus is clean. Returns (purged, requeued).
    async fn scrub_stale_summaries(&self) -> Result<(usize, usize), String> {
        let notes = self
            .store
            .list_summarized_notes()
            .map_err(|e| e.to_string())?;
        let mut purged = 0usize;
        let mut requeued = 0usize;
        for (note_id, rel_path, summary) in notes {
            let path = self.notebook_path.join(&rel_path);
            let raw = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(_) => continue, // file gone; the indexer's delete pass handles it
            };
            if !is_summarizable(&self.software, &raw) {
                self.store
                    .mark_summary_unsummarizable(note_id)
                    .map_err(|e| e.to_string())?;
                self.handle.summary_vec.write().await.remove(&note_id);
                purged += 1;
            } else if summary.as_deref().map(is_junk_summary).unwrap_or(false) {
                self.store.requeue_summary(note_id).map_err(|e| e.to_string())?;
                self.handle.summary_vec.write().await.remove(&note_id);
                requeued += 1;
            }
        }
        Ok((purged, requeued))
    }

    async fn process(&self, note_id: i64) {
        // KNOWN RACE: a page edited mid-summarize can land with a summary
        // generated against stale content. Mitigation today is the small
        // write window + the next 10-min indexer rescan catching it. Stricter
        // fix: make save_summary_with_embedding a conditional
        // `UPDATE … WHERE summary_status = IN_PROGRESS` so the write becomes
        // a no-op if the indexer already requeued. Defer until it actually
        // bites in practice.
        let note = match self.store.get_notes_by_ids(&[note_id]).map(|mut v| v.pop()) {
            Ok(Some(n)) => n,
            Ok(None) => return, // deleted while it was waiting
            Err(e) => {
                error!("summarizer: look up note {}: {}", note_id, e);
                return;
            }
        };
        // Searching for a page twice queues it twice.
        if note.summary_status == SUMMARY_OK {
            return;
        }
        self.show(SummarizerState::Working, Some(note.page_title.clone()));
        if let Err(e) = self.store.set_summary_status(note_id, SUMMARY_IN_PROGRESS) {
            error!("summarizer: set IN_PROGRESS for {}: {}", note_id, e);
            return;
        }
        match self.summarize_one(&note.page_title, &note.rel_path).await {
            Ok((summary, embedding)) => {
                if let Err(e) = self.store.save_summary_with_embedding(
                    note_id,
                    &summary,
                    embedding.as_ref().map(|e| e.as_slice()),
                ) {
                    error!("summarizer: save_summary_with_embedding {}: {}", note_id, e);
                    return;
                }
                if let Some(emb) = embedding {
                    let mut arr = [0f32; 1024];
                    arr.copy_from_slice(&emb);
                    self.handle.summary_vec.write().await.insert(note_id, arr);
                } else {
                    // Empty summary (stub-only page): make sure stale entry, if any, is gone.
                    self.handle.summary_vec.write().await.remove(&note_id);
                }
                info!("summarized note {}: {:?}", note_id, preview(&summary, 80));
            }
            Err(Failure::Unavailable(why)) => {
                warn!("summarizer: waiting for the model: {}", why);
                if let Err(e) = self.store.set_summary_status(note_id, note.summary_status) {
                    error!("summarizer: put note {} back: {}", note_id, e);
                }
                self.show(SummarizerState::Waiting, Some(clip(&why, 300)));
                self.wait_for_model().await;
            }
            Err(Failure::Page(why)) => {
                error!("summarizer: summarize {} failed: {}", note_id, why);
                if let Ok(attempts) = self.store.record_summary_failure(note_id, &clip(&why, 300)) {
                    info!("summarizer: note {} attempts={}", note_id, attempts);
                }
            }
        }
    }

    async fn wait_for_model(&self) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(MODEL_RETRY_SECS)) => {},
                _ = self.wake.notified() => return,
            }
            if !self.backend.is_down().await {
                return;
            }
        }
    }

    /// Returns (summary_text, summary_embedding). Embedding is None for stub-only
    /// pages where the summary is empty.
    async fn summarize_one(&self, title: &str, rel_path: &str) -> Result<(String, Option<Vec<f32>>), Failure> {
        let path = self.notebook_path.join(rel_path);
        let raw = std::fs::read_to_string(&path).map_err(|e| Failure::Page(format!("could not read the note: {e}")))?;
        // Deterministic gate: don't ask the LLM about pages with no narrative
        // content. Its only honest answers ("Empty.", title-echo) become noise
        // vectors in summary_vec. This does not depend on model behaviour.
        if !is_summarizable(&self.software, &raw) {
            return Ok((String::new(), None));
        }
        let clean = preprocess(&self.software, &raw);
        let clipped: String = clean.chars().take(PAGE_BUDGET_CHARS).collect();

        let prompt = build_prompt(title, &clipped);
        let messages = vec![Message { role: "user".to_string(), content: prompt }];
        let summary = self
            .backend
            .chat(messages)
            .await?
            .trim()
            .to_string();

        if summary.is_empty() || is_junk_summary(&summary) {
            // Model returned nothing usable even though the page cleared the
            // content gate. Don't embed it (a junk vector would just compete
            // with real summaries); the page stays findable via its chunks.
            return Ok((String::new(), None));
        }

        // Embed the summary so retrieval has a page-level signal in addition
        // to chunk-level cosine matches.
        let mut embeddings = self
            .backend
            .embed(&[summary.clone()])
            .await?;
        let emb = embeddings
            .pop()
            .ok_or_else(|| Failure::Page("embed returned no vectors".to_string()))?;
        if emb.len() != 1024 {
            return Err(Failure::Page(format!(
                "summary embedding has {} dims, expected 1024",
                emb.len()
            )));
        }
        Ok((summary, Some(emb)))
    }
}

fn build_prompt(page_title: &str, page: &str) -> String {
    // Keep it a single user message, no CoT, no role-play. The few-shot
    // examples anchor length and style better than "be concise" rules alone,
    // so they must be sized to the target length too.
    format!(
        "You are summarizing pages from a personal Logseq notebook so the user \
can recognize each page at a glance during search.\n\n\
Rules:\n\
- One to three sentences, roughly 30-60 words. Cover the main points, not just the first bullet.\n\
- Concrete: name the entities, products, places, numbers, or topics actually mentioned.\n\
- No preamble (\"This page is about...\", \"The note discusses...\"). Start with the content.\n\
- Output the summary and nothing else.\n\n\
Examples:\n\n\
Page title: CoffeeMachine\n\
Content: - (refunded) kcup\\n\\t- Keurig K-Compact Single Serve K-Cup Pod Coffee Maker\\n\\t\\t- bought on Amazon and refunded\\n\\t- 6oz = 177 mL\\n- water reservoir cleaning notes\\n- descale every 3 months with vinegar solution\n\
Summary: Notes on a Keurig K-Compact single-serve K-Cup pod coffee maker that was bought on Amazon and then refunded. Records the 6 oz (177 mL) cup size, water-reservoir cleaning steps, and a reminder to descale every three months with a vinegar solution.\n\n\
Page title: 2024_03_04\n\
Content: - went to mos mos coffee again\\n- the latte was better than last time\\n- TODO try their cold brew\\n- read two chapters of Designing Data-Intensive Applications on the train\n\
Summary: Daily journal entry: revisited mos mos coffee and found the latte better than last time, with a to-do to try their cold brew. Also read two chapters of \"Designing Data-Intensive Applications\" on the train.\n\n\
Page title: {title}\n\
Content:\n{page}\n\
Summary:",
        title = page_title,
        page = page,
    )
}

fn preview(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.replace('\n', " ")
    } else {
        let truncated: String = s.chars().take(max_chars).collect();
        format!("{}…", truncated.replace('\n', " "))
    }
}

/// Minimum narrative-content length (in chars) below which a page is not worth
/// summarizing. Below this floor the page body is title-echo, a single
/// `[[wikilink]]`, an abbreviation, or a `Stub now` placeholder — content the
/// chunk index (which embeds `# {title}\n\n{body}`) already covers, and which
/// an LLM can only respond to with `Empty.` or by parroting the title. Either
/// way the resulting summary embedding is noise that competes with real
/// summaries. Heuristic, calibrated on the dev corpus; tune as needed.
pub const SUMMARIZABLE_MIN_CHARS: usize = 16;

/// Deterministic, model-independent gate for whether the summarizer should
/// invoke the LLM on a page. Built on `note_intake::narrative_chars` —
/// `note_intake` provides the measurement (dialect-coupled), this module owns
/// the policy (LLM-coupled).
pub fn is_summarizable(software: &NotebookSoftware, raw: &str) -> bool {
    narrative_chars(software, raw) >= SUMMARIZABLE_MIN_CHARS
}

/// True for summary *text* that carries no topical content: `Empty.`, `""`,
/// `Summary:`, `空页面`, … — what older builds got from models that ignored the
/// (now-removed) "return the empty string" instruction for stub pages. Used to
/// scrub such rows on startup and as a last-ditch guard on fresh summaries.
/// Intentionally tiny; this is a safety net, not a behavioural contract.
pub fn is_junk_summary(summary: &str) -> bool {
    let norm: String = summary
        .trim_matches(|c: char| {
            matches!(c, '"' | '\'' | '(' | ')' | '.' | ':' | '*' | '-') || c.is_whitespace()
        })
        .to_lowercase();
    matches!(
        norm.as_str(),
        "" | "empty"
            | "empty string"
            | "empty page"
            | "empty summary"
            | "summary"
            | "n/a"
            | "na"
            | "none"
            | "no content"
            | "blank"
            | "nothing"
            | "空"
            | "空页面"
            | "空字符串"
            | "无"
            | "无内容"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGSEQ: &NotebookSoftware = &NotebookSoftware::Logseq;
    const OBSIDIAN: &NotebookSoftware = &NotebookSoftware::Obsidian;

    #[test]
    fn summarizable_gate() {
        // Empty / stub-only / properties-only → not summarizable.
        assert!(!is_summarizable(LOGSEQ, ""));
        assert!(!is_summarizable(LOGSEQ, "-\n"));
        assert!(!is_summarizable(LOGSEQ, "title:: System/161\n-\n"));
        assert!(!is_summarizable(LOGSEQ, "file:: [x.pdf](../assets/x.pdf)\nfile-path:: ../assets/x.pdf\n-\n"));
        // Title-echo / single wikilink / placeholder → not summarizable.
        assert!(!is_summarizable(LOGSEQ, "- Bank of America\n-\n"));        // 15 chars
        assert!(!is_summarizable(LOGSEQ, "- [[I DONT KNOW]]\n"));           // 11 chars
        assert!(!is_summarizable(LOGSEQ, "- Stub now\n-\n"));               // 8 chars
        assert!(!is_summarizable(LOGSEQ, "- Met\n- M\n"));                  // 6 chars
        assert!(!is_summarizable(LOGSEQ, "- https://x.io\n-\n"));           // bare host, 4 chars
        // Real, if brief, content → summarizable.
        assert!(is_summarizable(LOGSEQ, "- A [[NP-complete]] problem\n-\n"));       // "A NP-complete problem"
        assert!(is_summarizable(LOGSEQ, "- Journal Template - DONE 厕所纸 20元40个\n"));
        assert!(is_summarizable(LOGSEQ, "- went to mos mos coffee again\n- the latte was better\n"));
        // A bookmark to a specific resource has a meaningful host+path.
        assert!(is_summarizable(LOGSEQ, "- https://uwaterloo.ca/student-success/ask-immigration-consultant\n"));
    }

    #[test]
    fn obsidian_summarizable_gate_uses_prose() {
        // Prose-only notes (no bullets) must pass the gate when they have
        // narrative content. The Logseq path would count zero chars here.
        assert!(is_summarizable(OBSIDIAN, "A short note about coffee."));
        assert!(!is_summarizable(OBSIDIAN, ""));
        assert!(!is_summarizable(OBSIDIAN, "tiny"));
        // An image-only note has no narrative content post-strip.
        assert!(!is_summarizable(OBSIDIAN, "![[diagram.svg]]\n"));
    }

    #[test]
    fn junk_summary_detection() {
        for s in ["Empty.", "empty", "Empty string.", "Empty page.", "Empty summary.",
                  "Summary:", "\"\"", "(\"\")", "  \"\" ", "空页面", "空字符串", "  None.  ", "n/a", "*Empty*"] {
            assert!(is_junk_summary(s), "should be junk: {s:?}");
        }
        for s in ["Keurig K-Compact coffee maker, bought and refunded.",
                  "Bank of America stock entry.",
                  "Independent Set: an NP-complete problem.",
                  "An empty array in Rust has zero capacity.",   // mentions "empty" but is real
                  "无人机航拍技巧总结。"] {
            assert!(!is_junk_summary(s), "should NOT be junk: {s:?}");
        }
    }
}

