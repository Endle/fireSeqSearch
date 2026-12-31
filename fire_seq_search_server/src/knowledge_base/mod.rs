//! Pages an LLM writes from the user's notes, stored in their Logseq graph under
//! the `fireSeqSearchKnowledgeBase/` namespace. So far that is only `Topic`.
//!
//! `POST /kb/generate` starts one background job, `GET /kb/status` follows it.
//! Generating always replaces the page, hand edits included — that is what the
//! button is for — but the previous text is copied out of the graph first, and
//! a job that fails leaves the page as it was.

pub mod topics;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::{error, info, warn};
use regex::Regex;

use crate::app_state::AppState;
use crate::indexer::pipeline::KB_NAMESPACE;
use crate::llm_backend::{ChatOptions, LlmBackend, Message};
use crate::note_intake::NotebookSoftware;

/// The pages the server can write. An enum, so a request can never name a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum KbPage {
    Topic,
}

impl KbPage {
    fn name(self) -> &'static str {
        match self {
            KbPage::Topic => "Topic",
        }
    }

    /// What the model is asked while this page is generated.
    pub fn prompts(self) -> &'static [topics::Prompt] {
        match self {
            KbPage::Topic => &topics::PROMPTS,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KbState {
    #[default]
    Idle,
    Running,
    Done,
    Failed,
}

/// What `GET /kb/status` returns: the running job, or else the last one.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct KbStatus {
    pub state: KbState,
    pub page: Option<KbPage>,
    pub step: String,
    pub done: usize,
    pub total: usize,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    /// Path of the written page inside the notebook.
    pub file: Option<String>,
    /// Where the replaced text was saved, if there was any.
    pub previous: Option<String>,
    pub error: Option<String>,
}

/// What a generated page says about itself, so it is right after a restart too.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PageInfo {
    pub page: KbPage,
    pub updated: Option<String>,
    pub topics: Option<usize>,
    /// How many notes it leads to, like `1950 of 2159`.
    pub notes: Option<String>,
}

pub struct KbJob {
    status: Mutex<KbStatus>,
    /// Replaced pages end up here. Outside the graph, so Logseq doesn't show them.
    backup_dir: PathBuf,
}

struct Written {
    file: String,
    previous: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl KbJob {
    pub fn new(backup_dir: PathBuf) -> Self {
        Self { status: Mutex::new(KbStatus::default()), backup_dir }
    }

    pub fn status(&self) -> KbStatus {
        self.status.lock().unwrap().clone()
    }

    /// Claims the only slot. `false` if a job is already running.
    fn claim(&self, page: KbPage) -> bool {
        let mut s = self.status.lock().unwrap();
        if s.state == KbState::Running {
            return false;
        }
        *s = KbStatus {
            state: KbState::Running,
            page: Some(page),
            step: "Starting".to_string(),
            started_at: Some(now()),
            ..Default::default()
        };
        true
    }

    fn progress(&self, step: &str, done: usize, total: usize) {
        let mut s = self.status.lock().unwrap();
        if s.step != step {
            info!("knowledge base: {step}");
        }
        s.step = step.to_string();
        s.done = done;
        s.total = total;
    }

    fn finish(&self, result: Result<Written, String>) {
        let mut s = self.status.lock().unwrap();
        s.finished_at = Some(now());
        match result {
            Ok(w) => {
                info!("knowledge base: wrote {}", w.file);
                s.state = KbState::Done;
                s.step = "Done".to_string();
                s.file = Some(w.file);
                s.previous = w.previous;
            }
            Err(e) => {
                error!("knowledge base: {e}");
                s.state = KbState::Failed;
                s.error = Some(e);
            }
        }
    }
}

/// Starts generating `page` in the background. `false` if a job is running.
pub fn start(app: Arc<AppState>, job: Arc<KbJob>, page: KbPage) -> bool {
    if !job.claim(page) {
        return false;
    }
    tokio::spawn(async move {
        // A task of its own, so that a panic ends as `failed` and not as a job
        // that looks busy until the server is restarted.
        let work = tokio::spawn(generate(app, job.clone(), page));
        job.finish(work.await.unwrap_or_else(|e| Err(format!("the job crashed: {e}"))));
    });
    true
}

struct ChatModel<'a>(&'a LlmBackend);

impl topics::Ask for ChatModel<'_> {
    async fn ask(&self, system: &str, user: &str, max_tokens: u32) -> Result<String, String> {
        let message = |role: &str, content: &str| Message { role: role.to_string(), content: content.to_string() };
        let mut tries = 0;
        loop {
            let options = ChatOptions { temperature: Some(0.0), max_tokens: Some(max_tokens) };
            let messages = vec![message("system", system), message("user", user)];
            match self.0.chat_with(messages, options).await {
                Ok(reply) => return Ok(reply),
                Err(e) if tries < 2 => {
                    tries += 1;
                    warn!("knowledge base: chat call failed, trying again: {e}");
                    tokio::time::sleep(Duration::from_secs(2 * tries)).await;
                }
                Err(e) => return Err(format!("the chat model did not answer: {e}")),
            }
        }
    }
}

async fn generate(app: Arc<AppState>, job: Arc<KbJob>, page: KbPage) -> Result<Written, String> {
    let notebook = PathBuf::from(&app.server_info.notebook_path);
    let software = app.server_info.software.clone();
    job.progress("Building the label index", 0, 1);
    let root = notebook.clone();
    let corpus = tokio::task::spawn_blocking(move || topics::Corpus::read(&root, &software))
        .await
        .map_err(|e| e.to_string())??;
    let progress = |step: &str, done: usize, total: usize| job.progress(step, done, total);
    let list = topics::build(&corpus, &ChatModel(&app.backend), &progress).await?;
    if list.listed(&corpus) == 0 {
        return Err("no topic has enough notes for a list, so the page was left alone".to_string());
    }
    let body = list.render(&corpus, |topic| page_file(&notebook, topic).is_some_and(|p| p.exists()));
    let (reached, all) = list.reach(&corpus);
    let text = format!(
        "fsq-generated:: true\nfsq-model:: {}\nfsq-updated:: {}\nfsq-topics:: {}\nfsq-notes:: {reached} of {all}\n\n{body}",
        app.backend.chat_model_label(),
        timestamp(&jiff::Zoned::now()),
        list.listed(&corpus),
    );
    replace_page(&notebook, page, &text, &job.backup_dir).map_err(|e| format!("could not write the page: {e}"))
}

/// Local time to the second, so two runs on one day can be told apart.
fn timestamp(t: &jiff::Zoned) -> String {
    t.strftime("%Y-%m-%d %H:%M:%S").to_string()
}

/// Where Logseq keeps the generated page `name`. `None` if the name can't be a
/// plain file name. New graphs write the `/` of a namespace as `___`, older ones
/// as `%2F`; the wrong one would show up as a second page.
fn page_file(notebook: &Path, name: &str) -> Option<PathBuf> {
    lazy_static! {
        static ref TRIPLE: Regex = Regex::new(r"(?m)^[^;\n]*:file/name-format\s+:triple-lowbar").unwrap();
    }
    if name.contains(['/', '\\', '\0']) || name.is_empty() {
        return None;
    }
    let config = std::fs::read_to_string(notebook.join("logseq/config.edn")).unwrap_or_default();
    let separator = if TRIPLE.is_match(&config) { "___" } else { "%2F" };
    Some(notebook.join("pages").join(format!("{KB_NAMESPACE}{separator}{name}.md")))
}

/// `None` if the page doesn't exist.
pub fn page_info(notebook: &Path, page: KbPage) -> Option<PageInfo> {
    let text = std::fs::read_to_string(page_file(notebook, page.name())?).ok()?;
    let property = |name: &str| {
        text.lines().take_while(|l| l.contains("::")).find_map(|l| l.strip_prefix(name)?.strip_prefix("::")).map(str::trim)
    };
    Some(PageInfo {
        page,
        updated: property("fsq-updated").map(str::to_string),
        topics: property("fsq-topics").and_then(|n| n.parse().ok()),
        notes: property("fsq-notes").map(str::to_string),
    })
}

/// Saves the old text outside the graph, then swaps in the new one with a
/// rename, so Logseq never reads a half-written page.
fn replace_page(notebook: &Path, page: KbPage, text: &str, backup_dir: &Path) -> std::io::Result<Written> {
    let path = page_file(notebook, page.name()).ok_or(std::io::ErrorKind::InvalidInput)?;
    let previous = match std::fs::read(&path) {
        Ok(old) => {
            std::fs::create_dir_all(backup_dir)?;
            let copy = backup_dir.join(format!("{}-{}.md", page.name(), now()));
            std::fs::write(&copy, old)?;
            Some(copy.to_string_lossy().into_owned())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    std::fs::create_dir_all(notebook.join("pages"))?;
    // Logseq ignores dot files.
    let temp = notebook.join("pages").join(format!(".{KB_NAMESPACE}.tmp"));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, &path)?;
    let file = path.strip_prefix(notebook).unwrap_or(&path).to_string_lossy().replace('\\', "/");
    Ok(Written { file, previous })
}

/// Only Logseq so far: `Topic` is made of `[[links]]` between Logseq pages.
pub fn supported(software: &NotebookSoftware) -> bool {
    matches!(software, NotebookSoftware::Logseq)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(config: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("logseq")).unwrap();
        std::fs::write(d.path().join("logseq/config.edn"), config).unwrap();
        d
    }

    #[test]
    fn file_name_follows_the_graph_setting() {
        let name = |config: &str| {
            let g = graph(config);
            let p = page_file(g.path(), "Topic").unwrap();
            p.file_name().unwrap().to_string_lossy().into_owned()
        };
        assert_eq!(name("{:file/name-format :triple-lowbar}"), "fireSeqSearchKnowledgeBase___Topic.md");
        assert_eq!(name("{\n ;; :file/name-format :triple-lowbar\n}"), "fireSeqSearchKnowledgeBase%2FTopic.md");
        assert_eq!(name(""), "fireSeqSearchKnowledgeBase%2FTopic.md");
        assert!(page_file(Path::new("/g"), "../../etc/passwd").is_none());
    }

    #[test]
    fn replacing_keeps_the_old_text_outside_the_graph_and_touches_nothing_else() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let backup = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(g.path().join("pages")).unwrap();
        std::fs::write(g.path().join("pages/Topic.md"), "the user's own page").unwrap();

        let first = replace_page(g.path(), KbPage::Topic, "one", backup.path()).unwrap();
        assert_eq!(first.file, "pages/fireSeqSearchKnowledgeBase___Topic.md");
        assert!(first.previous.is_none());
        std::fs::write(g.path().join(&first.file), "edited by hand").unwrap();

        let second = replace_page(g.path(), KbPage::Topic, "two", backup.path()).unwrap();
        assert_eq!(std::fs::read_to_string(g.path().join(&second.file)).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(second.previous.unwrap()).unwrap(), "edited by hand");
        assert_eq!(std::fs::read_to_string(g.path().join("pages/Topic.md")).unwrap(), "the user's own page");
        assert_eq!(std::fs::read_dir(g.path().join("pages")).unwrap().count(), 2);
    }

    #[test]
    fn one_job_at_a_time_and_a_failure_frees_the_slot() {
        let job = KbJob::new(PathBuf::new());
        assert!(job.claim(KbPage::Topic));
        assert!(!job.claim(KbPage::Topic));
        assert_eq!(job.status().state, KbState::Running);
        job.finish(Err("model went away".to_string()));
        let s = job.status();
        assert_eq!((s.state, s.error.as_deref()), (KbState::Failed, Some("model went away")));
        assert!(job.claim(KbPage::Topic));
        assert!(job.status().error.is_none());
    }

    #[test]
    fn page_info_comes_from_the_page_itself() {
        let g = graph("{:file/name-format :triple-lowbar}");
        assert_eq!(page_info(g.path(), KbPage::Topic), None);
        let text = "fsq-generated:: true\nfsq-updated:: 2026-01-02 03:04:05\nfsq-topics:: 32\nfsq-notes:: 7 of 9\n\n- fsq-topics:: 9\n";
        replace_page(g.path(), KbPage::Topic, text, &g.path().join("b")).unwrap();
        let info = page_info(g.path(), KbPage::Topic).unwrap();
        assert_eq!((info.updated.as_deref(), info.topics, info.notes.as_deref()), (Some("2026-01-02 03:04:05"), Some(32), Some("7 of 9")));
    }

    #[test]
    fn timestamp_has_seconds_and_leading_zeros() {
        let t: jiff::Zoned = "2026-01-02T03:04:05[UTC]".parse().unwrap();
        assert_eq!(timestamp(&t), "2026-01-02 03:04:05");
    }

    #[test]
    fn requests_can_only_name_known_pages() {
        assert!(serde_json::from_str::<KbPage>("\"Topic\"").is_ok());
        for bad in ["\"topic\"", "\"Games\"", "\"../x\""] {
            assert!(serde_json::from_str::<KbPage>(bad).is_err());
        }
    }
}
