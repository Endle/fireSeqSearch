//! Pages an LLM writes from the user's notes, stored in their Logseq graph under
//! the `fireSeqSearchKnowledgeBase/` namespace: `Topic`, the list of topics, and a
//! page for each topic somebody asks for.
//!
//! `POST /kb/generate` starts a background job, or queues it if one is running;
//! `GET /kb/status` follows it. `GET /kb/topics` is what there is, see `view`.
//! Generating always replaces the page, hand edits included — that is what the
//! button is for — but the previous text is copied out of the graph first, and
//! a job that fails leaves the page as it was.

mod edits;
pub mod entries;
pub mod memory;
mod repeats;
pub mod topics;
pub mod view;

use std::collections::{BTreeMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::{error, info, warn};
use regex::Regex;

use self::memory::Memory;
use self::view::{PageText, Snapshot, TopicRow, TopicView};
use crate::app_state::AppState;
use crate::indexer::pipeline::{walk_notebook_at, KB_NAMESPACE};
use crate::llm_backend::{ChatOptions, LlmBackend, Message};
use crate::note_intake::NotebookSoftware;

/// The pages the server can write. `KbJob::find` makes one from a request, so that it
/// can only name a topic the server found itself, never a path.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(into = "String")]
pub enum KbPage {
    Topic,
    /// The page of one topic.
    Of(String),
}

impl From<KbPage> for String {
    fn from(page: KbPage) -> String {
        page.name().to_string()
    }
}

impl KbPage {
    fn name(&self) -> &str {
        match self {
            KbPage::Topic => "Topic",
            KbPage::Of(topic) => topic,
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
    pub entries: Option<usize>,
    /// How many notes it leads to, like `1950 of 2159`.
    pub notes: Option<String>,
    /// When the file was last changed, by the server or by hand.
    pub changed_at: u64,
}

#[derive(Default)]
struct Jobs {
    status: KbStatus,
    /// Waiting for their turn, each with its `start_over`.
    queue: VecDeque<(KbPage, bool)>,
    /// Why the last run for a page failed, until the next one.
    failed: BTreeMap<String, String>,
}

impl Jobs {
    fn run(&mut self, page: &KbPage) {
        self.failed.remove(page.name());
        self.status = KbStatus {
            state: KbState::Running,
            page: Some(page.clone()),
            step: "Starting".to_string(),
            started_at: Some(now()),
            ..Default::default()
        };
    }
}

pub struct KbJob {
    jobs: Mutex<Jobs>,
    /// Replaced pages end up here. Outside the graph, so Logseq doesn't show them.
    backup_dir: PathBuf,
    /// The pages as they were written, to tell what the user changed since.
    written_dir: PathBuf,
    /// What the model answered before, see `Memory`.
    memory_file: PathBuf,
    /// The latest `snapshot`, with the state of the files it was made from.
    seen: Mutex<Option<(u64, Arc<Snapshot>)>>,
}

/// What a request to generate a page led to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    Started,
    Queued,
    /// The page is being written or waiting already.
    Double,
}

struct Written {
    file: String,
    previous: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl KbJob {
    /// Keeps its files next to the database.
    pub fn new(db: &Path) -> Self {
        Self {
            jobs: Mutex::default(),
            backup_dir: db.with_extension("kb_backup"),
            written_dir: db.with_extension("kb_written"),
            memory_file: db.with_extension("kb_memory.json"),
            seen: Mutex::default(),
        }
    }

    pub fn status(&self) -> KbStatus {
        self.jobs.lock().unwrap().status.clone()
    }

    /// The pages that wait, in order.
    pub fn queue(&self) -> Vec<KbPage> {
        self.jobs.lock().unwrap().queue.iter().map(|(page, _)| page.clone()).collect()
    }

    /// Page → why its last run failed.
    pub fn failed(&self) -> BTreeMap<String, String> {
        self.jobs.lock().unwrap().failed.clone()
    }

    /// The page a request asks for. `None` if it is neither `Topic` nor a topic that
    /// was found while `Topic` was written by this `model`.
    pub fn find(&self, name: &str, model: &str) -> Option<KbPage> {
        if name.eq_ignore_ascii_case(KbPage::Topic.name()) {
            return Some(KbPage::Topic);
        }
        Memory::load(&self.memory_file, model).topic(name).map(|t| KbPage::Of(t.to_string()))
    }

    /// Takes the only slot, or a place in the queue.
    fn claim(&self, page: &KbPage, start_over: bool) -> Claim {
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.status.state != KbState::Running {
            jobs.run(page);
            return Claim::Started;
        }
        if jobs.status.page.as_ref() == Some(page) || jobs.queue.iter().any(|(p, _)| p == page) {
            return Claim::Double;
        }
        jobs.failed.remove(page.name());
        jobs.queue.push_back((page.clone(), start_over));
        Claim::Queued
    }

    fn progress(&self, step: &str, done: usize, total: usize) {
        let s = &mut self.jobs.lock().unwrap().status;
        if s.step != step {
            info!("knowledge base: {step}");
        }
        s.step = step.to_string();
        s.done = done;
        s.total = total;
    }

    /// Ends the running job, and hands the slot to the next one in the queue.
    fn finish(&self, result: Result<Written, String>) -> Option<(KbPage, bool)> {
        let jobs = &mut *self.jobs.lock().unwrap();
        let s = &mut jobs.status;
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
                if let Some(page) = &s.page {
                    jobs.failed.insert(page.name().to_string(), e.clone());
                }
                s.error = Some(e);
            }
        }
        let next = jobs.queue.pop_front()?;
        jobs.run(&next.0);
        Some(next)
    }

    /// The topics with their notes and pages, as things are now. Blocks for as long as
    /// it takes to read all notes, unless nothing has changed since the last time.
    fn snapshot(&self, notebook: &Path, software: &NotebookSoftware, model: &str) -> Result<Arc<Snapshot>, String> {
        let mut files = walk_notebook_at(notebook, software).map_err(|e| e.to_string())?;
        files.sort();
        let mut state = DefaultHasher::new();
        (files, changed_at(&self.memory_file), model).hash(&mut state);
        let state = state.finish();
        let mut seen = self.seen.lock().unwrap();
        if let Some((_, snapshot)) = seen.as_ref().filter(|(then, _)| *then == state) {
            return Ok(snapshot.clone());
        }
        let corpus = topics::Corpus::read(notebook, software)?;
        let snapshot = Arc::new(Snapshot::new(corpus, &Memory::load(&self.memory_file, model)));
        *seen = Some((state, snapshot.clone()));
        Ok(snapshot)
    }

    fn written_file(&self, name: &str) -> PathBuf {
        self.written_dir.join(format!("{}.md", file_stem(name)))
    }
}

/// When a file was changed, in nanoseconds: the panel asks for a page right after a run.
fn changed_at(path: &Path) -> Option<u128> {
    let time = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_nanos())
}

/// The topic list for the panel (blocking). `None` if there is no `Topic` page yet.
pub fn topics(app: &AppState, job: &KbJob) -> Result<Option<Vec<TopicRow>>, String> {
    let notebook = Path::new(&app.server_info.notebook_path);
    if !page_file(notebook, KbPage::Topic.name()).is_some_and(|p| p.exists()) {
        return Ok(None);
    }
    let seen = job.snapshot(notebook, &app.server_info.software, app.backend.chat_model_label())?;
    let list = seen.topics(&topic_pages(notebook));
    Ok(list.iter().any(|t| t.notes.is_some()).then_some(list))
}

/// One topic with its notes and its page (blocking), or the notes of one of its
/// sub-topics. `None` if there is neither.
pub fn topic(app: &AppState, job: &KbJob, name: &str, sub: Option<&str>) -> Result<Option<TopicView>, String> {
    let notebook = Path::new(&app.server_info.notebook_path);
    let seen = job.snapshot(notebook, &app.server_info.software, app.backend.chat_model_label())?;
    if let Some(sub) = sub {
        return Ok(seen.sub_topic(name, sub));
    }
    let page = page_file(notebook, name).filter(|_| name != KbPage::Topic.name()).and_then(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        let written = property(&text, "fsq-updated").and_then(|t| t.get(..10)).map(str::to_string);
        let changed = || {
            let time = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
            Some(jiff::Zoned::try_from(time).ok()?.strftime("%Y-%m-%d").to_string())
        };
        Some(PageText {
            written: written.or_else(changed)?,
            original: std::fs::read_to_string(job.written_file(name)).ok(),
            ours: property(&text, ENTRIES).is_some(),
            text,
        })
    });
    Ok(seen.topic(name, page))
}

/// Generates `page` in the background, after those that are running or waiting. With
/// `start_over`, the model is asked everything again.
pub fn start(app: Arc<AppState>, job: Arc<KbJob>, page: KbPage, start_over: bool) -> Claim {
    let claim = job.claim(&page, start_over);
    if claim == Claim::Started {
        tokio::spawn(async move {
            let mut next = Some((page, start_over));
            while let Some((page, start_over)) = next {
                // A task of its own, so that a panic ends as `failed` and not as a job
                // that looks busy until the server is restarted.
                let work = tokio::spawn(generate(app.clone(), job.clone(), page, start_over));
                next = job.finish(work.await.unwrap_or_else(|e| Err(format!("the job crashed: {e}"))));
            }
        });
    }
    claim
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

async fn generate(app: Arc<AppState>, job: Arc<KbJob>, page: KbPage, start_over: bool) -> Result<Written, String> {
    let notebook = PathBuf::from(&app.server_info.notebook_path);
    let software = app.server_info.software.clone();
    if let KbPage::Of(topic) = &page {
        check_replaceable(&notebook, topic)?;
    }
    job.progress("Building the label index", 0, 1);
    let root = notebook.clone();
    let corpus = tokio::task::spawn_blocking(move || topics::Corpus::read(&root, &software))
        .await
        .map_err(|e| e.to_string())??;
    let progress = |step: &str, done: usize, total: usize| job.progress(step, done, total);
    let model = app.backend.chat_model_label();
    let mut memory = Memory::load(&job.memory_file, model);
    match &page {
        KbPage::Topic if start_over => memory.forget_topics(),
        KbPage::Of(topic) if start_over => memory.forget_page(topic),
        _ => {}
    }
    let anew = !matches!(&page, KbPage::Of(topic) if memory.pages.contains_key(topic));
    let llm = ChatModel(&app.backend);
    // Also for the page of one topic: new notes may belong to it.
    let list = topics::build(&corpus, &llm, &mut memory, &progress).await?;
    // The page, and what it would be without the user's edits.
    let (properties, body, ours) = match &page {
        KbPage::Topic => {
            if list.listed(&corpus) == 0 {
                return Err("no topic has enough notes for a list, so the page was left alone".to_string());
            }
            let body = list.render(&corpus, |topic| page_file(&notebook, topic).is_some_and(|p| p.exists()));
            let (reached, all) = list.reach(&corpus);
            (format!("fsq-topics:: {}\nfsq-notes:: {reached} of {all}", list.listed(&corpus)), body.clone(), body)
        }
        KbPage::Of(topic) => {
            let page = entries::write(&corpus, &list, topic, &llm, &mut memory, &progress).await?;
            let page = page.ok_or_else(|| format!("{topic} is no longer a topic. Regenerate Topic to see the new list"))?;
            let ours = page.finish(page.body.clone());
            if ours.entries == 0 {
                return Err(format!("nothing about {topic} was found in its notes, so there is no page"));
            }
            // Read now and not before the questions, which take minutes.
            let read = |path: Option<PathBuf>| std::fs::read_to_string(path?).ok();
            let (now, mut own) = match (read(Some(job.written_file(topic))), read(page_file(&notebook, topic))) {
                (Some(base), Some(yours)) => {
                    (page.finish(edits::merge(&base, &yours, &page.body, anew)), edits::own_properties(&yours))
                }
                _ => (page.finish(page.body.clone()), Vec::new()),
            };
            own.insert(0, format!("{ENTRIES}:: {}\nfsq-notes:: {} of {}", now.entries, now.reached, now.notes));
            (own.join("\n"), now.body, ours.body)
        }
    };
    let now = timestamp(&jiff::Zoned::now());
    let start = format!("fsq-generated:: true\nfsq-model:: {model}\nfsq-updated:: {now}\n{properties}\n\n");
    let text = start.clone() + &body;
    let written = replace_page(&notebook, &page, &text, &job.backup_dir).map_err(|e| format!("could not write the page: {e}"))?;
    let copy = job.written_file(page.name());
    if let Err(e) = std::fs::create_dir_all(&job.written_dir).and_then(|_| std::fs::write(&copy, start + &ours)) {
        warn!("knowledge base: edits of {} will be lost the next time, {} was not saved: {e}", page.name(), copy.display());
        let _ = std::fs::remove_file(&copy); // an older copy would make the new text look like edits
    }
    if let KbPage::Of(topic) = &page {
        if let Err(e) = link_from_list(&notebook, &job.written_file(KbPage::Topic.name()), topic) {
            warn!("knowledge base: Topic has no link to {topic} until it is regenerated: {e}");
        }
    }
    if let Err(e) = memory.save(&job.memory_file) {
        warn!("knowledge base: the next run has to start over, {} was not saved: {e}", job.memory_file.display());
    }
    Ok(written)
}

/// Only on a topic's page: how many entries it has.
const ENTRIES: &str = "fsq-entries";

/// Pages in this namespace that have no `fsq-entries` come from somewhere else, such
/// as an earlier version or the user. They are not replaced.
fn check_replaceable(notebook: &Path, topic: &str) -> Result<(), String> {
    let path = page_file(notebook, topic).ok_or_else(|| format!("{topic} can't be the name of a page"))?;
    match std::fs::read_to_string(&path) {
        Ok(text) if property(&text, ENTRIES).is_none() => Err(format!(
            "there already is a page {KB_NAMESPACE}/{topic} in another form. Rename or delete it to get a new one"
        )),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{} can't be read: {e}", path.display())),
        _ => Ok(()),
    }
}

/// Local time to the second, so two runs on one day can be told apart.
fn timestamp(t: &jiff::Zoned) -> String {
    t.strftime("%Y-%m-%d %H:%M:%S").to_string()
}

/// Where Logseq keeps the generated page `name`. `None` if the name can't be a
/// plain file name.
fn page_file(notebook: &Path, name: &str) -> Option<PathBuf> {
    if name.contains(['/', '\\', '\0']) || name.is_empty() {
        return None;
    }
    Some(notebook.join("pages").join(format!("{}{}.md", file_prefix(notebook), file_stem(name))))
}

/// New graphs write the `/` of a namespace as `___`, older ones as `%2F`; the wrong
/// one would show up as a second page.
fn file_prefix(notebook: &Path) -> String {
    lazy_static! {
        static ref TRIPLE: Regex = Regex::new(r"(?m)^[^;\n]*:file/name-format\s+:triple-lowbar").unwrap();
    }
    let config = std::fs::read_to_string(notebook.join("logseq/config.edn")).unwrap_or_default();
    format!("{KB_NAMESPACE}{}", if TRIPLE.is_match(&config) { "___" } else { "%2F" })
}

/// The topics that have a generated page, in order.
fn topic_pages(notebook: &Path) -> Vec<String> {
    let prefix = file_prefix(notebook);
    let name = |file: std::fs::DirEntry| {
        let file = file.file_name().into_string().ok()?;
        let stem = file.strip_prefix(&prefix)?.strip_suffix(".md")?;
        let name = urlencoding::decode(&stem.replace("___", "/")).ok()?.into_owned();
        (!name.contains('/') && name != KbPage::Topic.name()).then_some(name)
    };
    let mut names: Vec<String> =
        std::fs::read_dir(notebook.join("pages")).into_iter().flatten().flatten().filter_map(name).collect();
    names.sort();
    names
}

/// Logseq percent-encodes what some file systems don't allow in a name.
fn file_stem(name: &str) -> String {
    let encode = |c: char| if "<>:\"|?*#%".contains(c) { format!("%{:02X}", c as u32) } else { c.to_string() };
    name.chars().map(encode).collect()
}

/// A page property, from the lines at the top of the page.
fn property<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().take_while(|l| l.contains("::")).find_map(|l| l.strip_prefix(name)?.strip_prefix("::")).map(str::trim)
}

/// All generated pages that exist, `Topic` first.
pub fn page_infos(notebook: &Path) -> Vec<PageInfo> {
    let pages = [KbPage::Topic].into_iter().chain(topic_pages(notebook).into_iter().map(KbPage::Of));
    pages.filter_map(|page| page_info(notebook, &page)).collect()
}

/// `None` if the page doesn't exist.
fn page_info(notebook: &Path, page: &KbPage) -> Option<PageInfo> {
    let path = page_file(notebook, page.name())?;
    let text = std::fs::read_to_string(&path).ok()?;
    Some(PageInfo {
        page: page.clone(),
        updated: property(&text, "fsq-updated").map(str::to_string),
        topics: property(&text, "fsq-topics").and_then(|n| n.parse().ok()),
        entries: property(&text, ENTRIES).and_then(|n| n.parse().ok()),
        notes: property(&text, "fsq-notes").map(str::to_string),
        changed_at: (changed_at(&path)? / 1_000_000) as u64,
    })
}

/// Saves the old text outside the graph, then swaps in the new one.
fn replace_page(notebook: &Path, page: &KbPage, text: &str, backup_dir: &Path) -> std::io::Result<Written> {
    let path = page_file(notebook, page.name()).ok_or(std::io::ErrorKind::InvalidInput)?;
    let previous = match std::fs::read(&path) {
        Ok(old) => {
            std::fs::create_dir_all(backup_dir)?;
            let copy = backup_dir.join(format!("{}-{}.md", file_stem(page.name()), now()));
            std::fs::write(&copy, old)?;
            Some(copy.to_string_lossy().into_owned())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    swap_in(notebook, &path, text)?;
    let file = path.strip_prefix(notebook).unwrap_or(&path).to_string_lossy().replace('\\', "/");
    Ok(Written { file, previous })
}

/// Swaps in a page with a rename, so Logseq never reads a half-written one.
fn swap_in(notebook: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(notebook.join("pages"))?;
    // Logseq ignores dot files.
    let temp = notebook.join("pages").join(format!(".{KB_NAMESPACE}.tmp"));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, path)
}

/// Adds the link to the page of `topic` to the `Topic` page, and to the copy of what the
/// server wrote, so that it doesn't look like an edit. The rest of the page stays.
fn link_from_list(notebook: &Path, copy: &Path, topic: &str) -> std::io::Result<()> {
    let list = page_file(notebook, KbPage::Topic.name()).ok_or(std::io::ErrorKind::InvalidInput)?;
    let with_link = |path: &Path| std::fs::read_to_string(path).ok().and_then(|t| topics::with_page_link(&t, topic));
    if let Some(text) = with_link(&list) {
        swap_in(notebook, &list, &text)?;
    }
    if let Some(text) = with_link(copy) {
        std::fs::write(copy, text)?;
    }
    Ok(())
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

        let first = replace_page(g.path(), &KbPage::Topic, "one", backup.path()).unwrap();
        assert_eq!(first.file, "pages/fireSeqSearchKnowledgeBase___Topic.md");
        assert!(first.previous.is_none());
        std::fs::write(g.path().join(&first.file), "edited by hand").unwrap();

        let second = replace_page(g.path(), &KbPage::Topic, "two", backup.path()).unwrap();
        assert_eq!(std::fs::read_to_string(g.path().join(&second.file)).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(second.previous.unwrap()).unwrap(), "edited by hand");
        assert_eq!(std::fs::read_to_string(g.path().join("pages/Topic.md")).unwrap(), "the user's own page");
        assert_eq!(std::fs::read_dir(g.path().join("pages")).unwrap().count(), 2);
    }

    #[test]
    fn one_job_at_a_time_and_the_others_wait() {
        let job = KbJob::new(Path::new("notes.sqlite"));
        let [tea, pets] = ["Tea", "Pets"].map(|t| KbPage::Of(t.to_string()));
        let written = || Ok(Written { file: String::new(), previous: None });
        assert_eq!(job.claim(&KbPage::Topic, false), Claim::Started);
        assert_eq!(job.claim(&KbPage::Topic, true), Claim::Double);
        assert_eq!((job.claim(&tea, true), job.claim(&pets, false), job.claim(&tea, false)), (Claim::Queued, Claim::Queued, Claim::Double));
        assert_eq!(job.queue(), [tea.clone(), pets.clone()]);

        // A failure doesn't hold up the others, and is remembered.
        assert_eq!(job.finish(Err("model went away".to_string())), Some((tea.clone(), true)));
        assert_eq!((job.status().state, job.status().page), (KbState::Running, Some(tea)));
        assert_eq!(job.failed(), BTreeMap::from([("Topic".to_string(), "model went away".to_string())]));
        assert_eq!(job.finish(written()), Some((pets, false)));
        assert_eq!(job.finish(Err("again".to_string())), None);
        let s = job.status();
        assert_eq!((s.state, s.error.as_deref()), (KbState::Failed, Some("again")));

        assert_eq!(job.claim(&KbPage::Topic, false), Claim::Started);
        assert!(job.status().error.is_none() && !job.failed().contains_key("Topic"));
        assert_eq!(job.finish(written()), None);
        assert_eq!(job.status().state, KbState::Done);
    }

    #[test]
    fn page_info_comes_from_the_page_itself() {
        let g = graph("{:file/name-format :triple-lowbar}");
        assert_eq!(page_info(g.path(), &KbPage::Topic), None);
        let text = "fsq-generated:: true\nfsq-updated:: 2026-01-02 03:04:05\nfsq-topics:: 32\nfsq-notes:: 7 of 9\n\n- fsq-topics:: 9\n";
        replace_page(g.path(), &KbPage::Topic, text, &g.path().join("b")).unwrap();
        let info = page_info(g.path(), &KbPage::Topic).unwrap();
        assert_eq!((info.updated.as_deref(), info.topics, info.notes.as_deref()), (Some("2026-01-02 03:04:05"), Some(32), Some("7 of 9")));
    }

    #[test]
    fn timestamp_has_seconds_and_leading_zeros() {
        let t: jiff::Zoned = "2026-01-02T03:04:05[UTC]".parse().unwrap();
        assert_eq!(timestamp(&t), "2026-01-02 03:04:05");
    }

    #[test]
    fn requests_can_only_name_topics_the_server_found() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("notes.kb_memory.json");
        std::fs::write(
            &file,
            r#"{"model":"m","topics":[{"name":"Games","about":"","kind":"Personal","labels":["Games"],"described_at":20}],"left":[],"lists":{},"texts":{}}"#,
        )
        .unwrap();
        let job = KbJob::new(&d.path().join("notes.sqlite"));
        assert_eq!(job.find("Topic", "m"), Some(KbPage::Topic));
        assert_eq!(job.find("games", "m"), Some(KbPage::Of("Games".to_string())));
        for unknown in ["Tea", "../x", ""] {
            assert_eq!(job.find(unknown, "m"), None);
        }
        assert_eq!(job.find("Games", "another model"), None);
        assert_eq!(serde_json::to_string(&KbPage::Of("Games".to_string())).unwrap(), "\"Games\"");
    }

    #[test]
    fn a_page_in_another_form_is_not_replaced() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let page = KbPage::Of("Food".to_string());
        assert!(check_replaceable(g.path(), "Food").is_ok());
        replace_page(g.path(), &page, "fsq-generated:: true\nfsq-sources:: 55\n\n- fsq-entries:: 1\n", &g.path().join("b")).unwrap();
        assert!(check_replaceable(g.path(), "Food").unwrap_err().contains("another form"));
        replace_page(g.path(), &page, "fsq-generated:: true\nfsq-entries:: 5\n\n- tea\n", &g.path().join("b")).unwrap();
        assert!(check_replaceable(g.path(), "Food").is_ok());
        assert_eq!(page_info(g.path(), &page).unwrap().entries, Some(5));
        assert!(check_replaceable(g.path(), "a/b").is_err());
    }

    #[test]
    fn a_new_page_is_linked_from_the_list() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let copy = g.path().join("copy.md");
        link_from_list(g.path(), &copy, "Tea").unwrap(); // no Topic page: nothing to do
        assert!(!copy.exists() && !page_file(g.path(), "Topic").unwrap().exists());
        let list = "- ## Records\n\t- **Tea**\n\t\t- 20 notes, 3 diary days · start from [[Tea]]\n";
        replace_page(g.path(), &KbPage::Topic, &format!("{list}- mine\n"), &g.path().join("b")).unwrap();
        std::fs::write(&copy, list).unwrap();
        for _ in 0..2 {
            link_from_list(g.path(), &copy, "Tea").unwrap();
        }
        let link = "\t\t- Page: [[fireSeqSearchKnowledgeBase/Tea]]\n";
        assert_eq!(std::fs::read_to_string(page_file(g.path(), "Topic").unwrap()).unwrap(), format!("{list}{link}- mine\n"));
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), format!("{list}{link}"));
    }

    #[test]
    fn the_pages_of_topics_are_found_by_their_file_names() {
        for config in ["{:file/name-format :triple-lowbar}", ""] {
            let g = graph(config);
            assert!(topic_pages(g.path()).is_empty());
            for page in [KbPage::Topic, KbPage::Of("C#: why?".to_string()), KbPage::Of("信用卡".to_string())] {
                replace_page(g.path(), &page, "fsq-updated:: 2026-01-02\n", &g.path().join("b")).unwrap();
            }
            for other in ["Food.md", "fireSeqSearchKnowledgeBase___Food___old.md", "fireSeqSearchKnowledgeBase.md"] {
                std::fs::write(g.path().join("pages").join(other), "").unwrap();
            }
            assert_eq!(topic_pages(g.path()), ["C#: why?", "信用卡"]);
            let infos = page_infos(g.path());
            assert_eq!((infos.len(), &infos[0].page), (3, &KbPage::Topic));
            assert!(infos.iter().all(|i| i.changed_at > 0));
        }
    }

    #[test]
    fn names_are_written_the_way_logseq_does() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let p = page_file(g.path(), "C#: why? 100%").unwrap();
        assert_eq!(p.file_name().unwrap().to_string_lossy(), "fireSeqSearchKnowledgeBase___C%23%3A why%3F 100%25.md");
    }
}
