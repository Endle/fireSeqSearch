//! Pages an LLM writes from the user's notes, stored in their notebook under
//! the `fireSeqSearchKnowledgeBase/` namespace: `Topic`, the list of topics, and a
//! page for each topic somebody asks for. A third page, `My topics`, is the user's: it has
//! the topics that they define, see `own`.
//!
//! `POST /kb/generate` starts a background job, or queues it if one is running;
//! `GET /kb/status` follows it. `GET /kb/topics` is what there is, see `view`.
//! `Topic` is replaced, hand edits included, and the page of a topic keeps them, see
//! `edits`. The previous text is copied out of the notebook first, and a job that fails
//! leaves the page as it was.

mod edits;
pub mod entries;
pub mod memory;
mod obsidian;
pub mod own;
pub mod questions;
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

use self::edits::Edits;
use self::memory::Memory;
use self::own::{Offer, Own, MY_TOPICS};
use self::questions::{Answer, Picks};
use self::view::{PageText, Snapshot, TopicRow, TopicView};
use crate::app_state::AppState;
use crate::indexer::pipeline::{walk_notebook_at, KB_NAMESPACE};
use crate::llm_backend::{ChatOptions, LlmBackend, Message};
use crate::note_intake::NotebookSoftware;
use crate::semantic_query::{semantic_query, SEARCH_HITS};

/// Named with an answer, so that they can be asked next.
const OTHER_TOPICS: usize = 3;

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
    /// Held while `My topics` is changed.
    own: Mutex<()>,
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
            own: Mutex::default(),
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

    /// The page a request asks for. `None` if it is neither `Topic` nor one of the user's
    /// `own` topics, nor one that was found while `Topic` was written by this `model`.
    pub fn find(&self, name: &str, model: &str, own: &[Own]) -> Option<KbPage> {
        if name.eq_ignore_ascii_case(KbPage::Topic.name()) {
            return Some(KbPage::Topic);
        }
        let memory = Memory::load(&self.memory_file, model);
        let mine = || own.iter().map(|o| o.name.as_str()).find(|o| o.to_lowercase() == name.to_lowercase());
        memory.topic(name).or_else(mine).map(|t| KbPage::Of(t.to_string()))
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
    fn snapshot(&self, app: &AppState) -> Result<Arc<Snapshot>, String> {
        let (notebook, software) = (Path::new(&app.server_info.notebook_path), &app.server_info.software);
        let (model, own) = (app.backend.chat_model_label(), Pages::for_app(app).own());
        let mut files = walk_notebook_at(notebook, software).map_err(|e| e.to_string())?;
        files.sort();
        let mut state = DefaultHasher::new();
        let templates = (*software == NotebookSoftware::Obsidian).then(|| changed_at(&notebook.join(".obsidian/templates.json")));
        (files, templates, changed_at(&self.memory_file), model, &own).hash(&mut state);
        let state = state.finish();
        let mut seen = self.seen.lock().unwrap();
        if let Some((_, snapshot)) = seen.as_ref().filter(|(then, _)| *then == state) {
            return Ok(snapshot.clone());
        }
        let corpus = topics::Corpus::read(notebook, software)?;
        let snapshot = Arc::new(Snapshot::new(corpus, &Memory::load(&self.memory_file, model), &own));
        *seen = Some((state, snapshot.clone()));
        Ok(snapshot)
    }

    fn written_file(&self, name: &str) -> PathBuf {
        self.written_dir.join(format!("{}.md", file_stem(name)))
    }

    /// What `page` was before the user edited it. `None` if that isn't known: the copy is gone,
    /// or it is of another run, as when the page was written on another computer, or for
    /// another notebook of the same name. Next to such a copy, everything looks like an edit.
    fn original(&self, name: &str, page: &str) -> Option<String> {
        let copy = std::fs::read_to_string(self.written_file(name)).ok()?;
        let run = property(page, UPDATED)?;
        (property(&copy, UPDATED) == Some(run)).then_some(copy)
    }
}

/// When a file was changed, in nanoseconds: the panel asks for a page right after a run.
fn changed_at(path: &Path) -> Option<u128> {
    let time = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_nanos())
}

/// The page a request asks for, see `KbJob::find`.
pub fn find(app: &AppState, job: &KbJob, name: &str) -> Option<KbPage> {
    job.find(name, app.backend.chat_model_label(), &Pages::for_app(app).own())
}

/// The topic list for the panel (blocking). Without a `Topic` page only the topics of the
/// user, and `None` if they have none.
pub fn topics(app: &AppState, job: &KbJob) -> Result<Option<Vec<TopicRow>>, String> {
    let pages = Pages::for_app(app);
    let only_own = !pages.file(KbPage::Topic.name()).is_some_and(|p| p.exists());
    if only_own && pages.own().is_empty() {
        return Ok(None);
    }
    let mut list = job.snapshot(app)?.topics(&pages.topics());
    list.retain(|t| !only_own || !t.words.is_empty());
    Ok(list.iter().any(|t| t.notes.is_some()).then_some(list))
}

/// One topic with its notes and its page (blocking), or the notes of one of its
/// sub-topics. `None` if there is neither.
pub fn topic(app: &AppState, job: &KbJob, name: &str, sub: Option<&str>) -> Result<Option<TopicView>, String> {
    let seen = job.snapshot(app)?;
    if let Some(sub) = sub {
        return Ok(seen.sub_topic(name, sub));
    }
    let pages = Pages::for_app(app);
    let page = pages.file(name).filter(|_| !is_no_topic(name)).and_then(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        let written = property(&text, UPDATED).and_then(|t| t.get(..10)).map(str::to_string);
        let changed = || {
            let time = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
            Some(jiff::Zoned::try_from(time).ok()?.strftime("%Y-%m-%d").to_string())
        };
        Some(PageText {
            written: written.or_else(changed)?,
            original: job.original(name, &text),
            ours: pages.owns(&text, ENTRIES),
            text,
        })
    });
    Ok(seen.topic(name, page))
}

/// What the pages say about a question. `topic` is asked, or else the likeliest one of the
/// notes that the search finds.
pub async fn ask(app: Arc<AppState>, job: Arc<KbJob>, question: String, topic: Option<String>) -> Result<Answer, String> {
    let mut found = Vec::new();
    if topic.is_none() {
        let indexer = app.indexer.as_ref().ok_or("the index isn't ready")?;
        let hits = semantic_query(&question, SEARCH_HITS, &app.backend, indexer, &app.store, app.min_score, &app.server_info).await?;
        found.extend(hits.into_iter().map(|h| h.rel_path));
    }
    let (state, asked, about) = (app.clone(), topic.is_some(), question.clone());
    let look = move || {
        let mut topics = match topic {
            Some(t) => vec![t],
            None => job.snapshot(&state)?.topics_of(&about, &found),
        }
        .into_iter();
        let view = topics.next().map(|t| self::topic(&state, &job, &t, None)).transpose()?.flatten();
        Ok::<_, String>((view, topics.take(OTHER_TOPICS).collect()))
    };
    let (view, others) = tokio::task::spawn_blocking(look).await.map_err(|e| e.to_string())??;
    match view {
        Some(view) => Ok(Answer { others, ..questions::ask(&ChatModel(&app.backend), view, &question).await? }),
        None if asked => Err("there is no such topic".to_string()),
        None => Ok(Answer::default()),
    }
}

/// The notes that say something about a question, from a search for more than anyone would read.
pub async fn pick(app: Arc<AppState>, question: String) -> Result<Picks, String> {
    let indexer = app.indexer.as_ref().ok_or("the index isn't ready")?;
    let hits =
        semantic_query(&question, questions::PICK_FROM, &app.backend, indexer, &app.store, app.min_score, &app.server_info).await?;
    questions::pick(&ChatModel(&app.backend), hits, &question).await
}

/// What a topic of the user could be for the name they typed: how the notes write it, and the
/// words to find them by. `None` if it is a question, too few notes have it, or it is a topic.
pub async fn offer(app: Arc<AppState>, job: Arc<KbJob>, typed: String) -> Result<Option<Offer>, String> {
    let (state, name) = (app.clone(), typed.clone());
    let look = move || {
        let seen = job.snapshot(&state)?;
        Ok::<_, String>((!seen.has_topic(&name)).then_some(seen))
    };
    let Some(seen) = tokio::task::spawn_blocking(look).await.map_err(|e| e.to_string())?? else { return Ok(None) };
    own::offer(&ChatModel(&app.backend), seen.corpus(), &typed).await
}

/// Writes a topic of the user into `My topics` (blocking), and returns its page to generate.
/// `None` if the name can't be a page, or if no note has one of the words.
pub fn define(app: &AppState, job: &KbJob, name: &str, words: &[String]) -> Result<Option<KbPage>, String> {
    let pages = Pages::for_app(app);
    let Some(name) = own::clean_name(name).filter(|n| pages.file(n).is_some()) else { return Ok(None) };
    let words = own::clean_words(words.iter().map(String::as_str));
    if job.snapshot(app)?.corpus().with_words(&words).iter().all(|notes| notes.is_empty()) {
        return Ok(None);
    }
    let _one_at_a_time = job.own.lock().unwrap();
    // "dota2" changes `Dota2`, and doesn't give it another page.
    let name = pages.own().into_iter().map(|o| o.name).find(|n| n.to_lowercase() == name.to_lowercase()).unwrap_or(name);
    pages.define(&Own { name: name.clone(), words })?;
    find(app, job, &name).map(Some).ok_or_else(|| format!("{name} was not found again in {MY_TOPICS}"))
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
    let root = PathBuf::from(&app.server_info.notebook_path);
    let software = app.server_info.software.clone();
    let pages = Pages::for_app(&app);
    pages.check(&page)?;
    job.progress("Building the label index", 0, 1);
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
    let own = pages.own();
    // Also for the page of one topic: new notes may belong to it. Those of a topic that only
    // the user defined are found by their words.
    let mut list = match &page {
        KbPage::Of(topic) if memory.topic(topic).is_none() && own.iter().any(|o| o.name == *topic) => topics::TopicList::default(),
        _ => topics::build(&corpus, &llm, &mut memory, &progress).await?,
    };
    // The page, and what it would be without the user's edits.
    let (properties, own, body, ours) = match &page {
        KbPage::Topic => {
            if list.listed(&corpus) == 0 {
                return Err("no topic has enough notes for a list, so the page was left alone".to_string());
            }
            let has_page = |topic: &str| pages.file(topic).is_some_and(|p| p.exists());
            let mut body = list.render(&corpus, has_page);
            for o in own.iter().filter(|o| list.find(&o.name).is_none() && has_page(&o.name)) {
                body = topics::with_own_link(&body, &o.name).unwrap_or(body);
            }
            let (reached, all) = list.reach(&corpus);
            (format!("fsq-topics:: {}\nfsq-notes:: {reached} of {all}", list.listed(&corpus)), Vec::new(), body.clone(), body)
        }
        KbPage::Of(topic) => {
            corpus.add_own(&mut list.topics, &own, &memory);
            topics::describe_own(&corpus, &mut list, topic, &llm, &mut memory).await?;
            let found = list.find(topic).ok_or_else(|| format!("{topic} is no longer a topic. Regenerate Topic to see the new list"))?;
            let page = entries::write(&corpus, found, &llm, &mut memory, &progress).await?;
            let ours = page.finish(page.body.clone());
            if ours.entries == 0 {
                return Err(format!("nothing about {topic} was found in its notes, so there is no page"));
            }
            // Read now and not before the questions, which take minutes.
            let yours = pages.file(topic).and_then(|path| std::fs::read_to_string(path).ok());
            let now = match yours.as_ref().and_then(|yours| Some((job.original(topic, yours)?, yours))) {
                Some((base, yours)) => page.finish(Edits::find(&base, yours, pages.obsidian).merge(&page.body, anew)),
                None => page.finish(page.body.clone()),
            };
            let own = yours.map_or(Vec::new(), |yours| pages.own_properties(&yours));
            let properties = format!("{ENTRIES}:: {}\nfsq-notes:: {} of {}", now.entries, now.reached, now.notes);
            (properties, own, now.body, ours.body)
        }
    };
    let now = timestamp(&jiff::Zoned::now());
    let text = |body: &str| pages.text(model, &now, &properties, &own, body);
    // The model can take minutes. A file may have appeared while it worked.
    pages.check(&page)?;
    let written = pages.replace(&page, &text(&body), &job.backup_dir).map_err(|e| format!("could not write the page: {e}"))?;
    let copy = job.written_file(page.name());
    if let Err(e) = std::fs::create_dir_all(&job.written_dir).and_then(|_| std::fs::write(&copy, text(&ours))) {
        warn!("knowledge base: edits of {} will be lost the next time, {} was not saved: {e}", page.name(), copy.display());
        let _ = std::fs::remove_file(&copy); // an older copy would make the new text look like edits
    }
    if let KbPage::Of(topic) = &page {
        let mine = list.find(topic).is_some_and(|t| t.is_mine());
        if let Err(e) = pages.link_from_list(&job.written_file(KbPage::Topic.name()), topic, mine) {
            warn!("knowledge base: Topic has no link to {topic} until it is regenerated: {e}");
        }
    }
    if let Err(e) = memory.save(&job.memory_file) {
        warn!("knowledge base: the next run has to start over, {} was not saved: {e}", job.memory_file.display());
    }
    Ok(written)
}

/// The pages in the namespace that are not about a topic.
fn is_no_topic(name: &str) -> bool {
    [KbPage::Topic.name(), MY_TOPICS].iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// Only on a topic's page: how many entries it has.
const ENTRIES: &str = "fsq-entries";
/// When the server wrote a page. Its copy in `written_dir` has the same.
const UPDATED: &str = "fsq-updated";

/// Local time to the second, so two runs on one day can be told apart.
fn timestamp(t: &jiff::Zoned) -> String {
    t.strftime("%Y-%m-%d %H:%M:%S").to_string()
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

/// Logseq percent-encodes what some file systems don't allow in a name. So are the names
/// next to the database.
fn file_stem(name: &str) -> String {
    let encode = |c: char| if "<>:\"|?*#%".contains(c) { format!("%{:02X}", c as u32) } else { c.to_string() };
    name.chars().map(encode).collect()
}

/// A page property, from the lines at the top of the page.
fn property<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let mut lines = text.lines();
    if text.starts_with("---\n") || text.starts_with("---\r\n") {
        lines.next();
        return lines.take_while(|l| *l != "---").find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .map(|v| v.trim().trim_matches(['"', '\'']));
    }
    lines.take_while(|l| l.contains("::")).find_map(|l| l.strip_prefix(name)?.strip_prefix("::")).map(str::trim)
}

/// Logseq stores a flat namespace in pages/. Obsidian uses a real folder
/// and literal file names, including spaces and percent signs.
pub(crate) struct Pages<'a> {
    notebook: &'a Path,
    dir: PathBuf,
    prefix: String,
    obsidian: bool,
}

impl<'a> Pages<'a> {
    pub(crate) fn for_app(app: &'a AppState) -> Self {
        Self::new(Path::new(&app.server_info.notebook_path), &app.server_info.software)
    }

    fn new(notebook: &'a Path, software: &NotebookSoftware) -> Self {
        let obsidian = *software == NotebookSoftware::Obsidian;
        let dir = notebook.join(if obsidian { KB_NAMESPACE } else { "pages" });
        let prefix = if obsidian { String::new() } else { file_prefix(notebook) };
        Self { notebook, dir, prefix, obsidian }
    }

    fn file(&self, name: &str) -> Option<PathBuf> {
        if name.contains(['/', '\\', '\0']) || name.is_empty() || self.leads_away(&self.dir) {
            return None;
        }
        let stem = if self.obsidian {
            if name.starts_with('.') || name.contains(['#', '^', '|', '[', ']', ':']) || name.chars().any(char::is_control) {
                return None;
            }
            name.to_string()
        } else {
            file_stem(name)
        };
        let path = self.dir.join(format!("{}{stem}.md", self.prefix));
        (!self.leads_away(&path)).then_some(path)
    }

    /// In a vault the folder is the server's own, and it must not write anywhere else.
    /// `pages/` of Logseq is the user's, who may have it in another place.
    fn leads_away(&self, path: &Path) -> bool {
        self.obsidian && path.is_symlink()
    }

    /// The file of a page. `own` are the properties the user gave it.
    fn text(&self, model: &str, now: &str, properties: &str, own: &[String], body: &str) -> String {
        if self.obsidian {
            return obsidian::markdown(model, now, properties, own, body);
        }
        let own: String = own.iter().map(|line| format!("{line}\n")).collect();
        format!("fsq-generated:: true\nfsq-model:: {model}\nfsq-updated:: {now}\n{properties}\n{own}\n{body}")
    }

    fn own_properties(&self, page: &str) -> Vec<String> {
        if self.obsidian { obsidian::own_properties(page) } else { edits::own_properties(page) }
    }

    fn owns(&self, text: &str, marker: &str) -> bool {
        property(text, marker).is_some() && (!self.obsidian || property(text, "fsq-generated") == Some("true"))
    }

    /// Never replace a user's page that happens to have the same name.
    fn check(&self, page: &KbPage) -> Result<(), String> {
        let name = page.name();
        let path = self.file(name).ok_or_else(|| format!("unsafe page path for {name}"))?;
        let marker = match page {
            KbPage::Topic if !self.obsidian => return Ok(()),
            KbPage::Topic => "fsq-topics",
            KbPage::Of(_) => ENTRIES,
        };
        match std::fs::read_to_string(&path) {
            Ok(text) if !self.owns(&text, marker) => Err(format!(
                "there already is a page {KB_NAMESPACE}/{name} in another form. Rename or delete it to get a new one"
            )),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{} can't be read: {e}", path.display())),
            _ => Ok(()),
        }
    }

    /// The topics that the user defined. One whose name can't be a page is left out.
    fn own(&self) -> Vec<Own> {
        let text = self.file(MY_TOPICS).and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default();
        own::parse(&text).into_iter().filter(|o| self.file(&o.name).is_some()).collect()
    }

    /// Adds a topic of the user to `My topics`, or changes its words there.
    fn define(&self, own: &Own) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("{MY_TOPICS} could not be changed: {e}");
        let path = self.file(MY_TOPICS).ok_or_else(|| format!("unsafe page path for {MY_TOPICS}"))?;
        let now = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            text => text.map_err(failed)?, // never start anew on a page that can't be read
        };
        self.swap_in(&path, &own::with_topic(&now, own)).map_err(failed)
    }

    fn topics(&self) -> Vec<String> {
        if self.leads_away(&self.dir) {
            return Vec::new();
        }
        let name = |file: std::fs::DirEntry| {
            let file = file.file_name().into_string().ok()?;
            let stem = file.strip_prefix(&self.prefix)?.strip_suffix(".md")?;
            let name = if self.obsidian {
                stem.to_string()
            } else {
                urlencoding::decode(&stem.replace("___", "/")).ok()?.into_owned()
            };
            (!is_no_topic(&name) && self.file(&name).is_some()).then_some(name)
        };
        let mut names: Vec<String> = std::fs::read_dir(&self.dir).into_iter().flatten().flatten().filter_map(name).collect();
        names.sort();
        names
    }

    pub(crate) fn infos(&self) -> Vec<PageInfo> {
        let pages = [KbPage::Topic].into_iter().chain(self.topics().into_iter().map(KbPage::Of));
        pages.filter_map(|page| self.info(&page)).collect()
    }

    fn info(&self, page: &KbPage) -> Option<PageInfo> {
        let path = self.file(page.name())?;
        let text = std::fs::read_to_string(&path).ok()?;
        Some(PageInfo {
            page: page.clone(),
            updated: property(&text, UPDATED).map(str::to_string),
            topics: property(&text, "fsq-topics").and_then(|n| n.parse().ok()),
            entries: property(&text, ENTRIES).and_then(|n| n.parse().ok()),
            notes: property(&text, "fsq-notes").map(str::to_string),
            changed_at: (changed_at(&path)? / 1_000_000) as u64,
        })
    }

    /// Save the old text outside the notebook, then swap in the new one.
    fn replace(&self, page: &KbPage, text: &str, backup_dir: &Path) -> std::io::Result<Written> {
        let path = self.file(page.name()).ok_or(std::io::ErrorKind::InvalidInput)?;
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
        self.swap_in(&path, text)?;
        let file = path.strip_prefix(self.notebook).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        Ok(Written { file, previous })
    }

    /// With a rename, so that the app never reads a half-written page.
    fn swap_in(&self, path: &Path, text: &str) -> std::io::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir)?;
        // Both apps ignore dot files.
        let temp = self.dir.join(format!(".{KB_NAMESPACE}.tmp"));
        let _ = std::fs::remove_file(&temp); // from a run that was interrupted
        let mut file = std::fs::File::create_new(&temp)?;
        let result = file.write_all(text.as_bytes()).and_then(|_| std::fs::rename(&temp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
        }
        result
    }

    /// Update both the live list and the copy used to recognize hand edits.
    fn link_from_list(&self, copy: &Path, topic: &str, mine: bool) -> std::io::Result<()> {
        let list = self.file(KbPage::Topic.name()).ok_or(std::io::ErrorKind::InvalidInput)?;
        self.check(&KbPage::Topic).map_err(std::io::Error::other)?;
        let add = if mine { topics::with_own_link } else { topics::with_page_link };
        let with_link = |path: &Path| std::fs::read_to_string(path).ok().and_then(|t| add(&t, topic));
        if let Some(text) = with_link(&list) {
            self.swap_in(&list, &text)?;
        }
        if let Some(text) = with_link(copy) {
            std::fs::write(copy, text)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages(root: &Path) -> Pages<'_> {
        Pages::new(root, &NotebookSoftware::Logseq)
    }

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
            let p = pages(g.path()).file("Topic").unwrap();
            p.file_name().unwrap().to_string_lossy().into_owned()
        };
        assert_eq!(name("{:file/name-format :triple-lowbar}"), "fireSeqSearchKnowledgeBase___Topic.md");
        assert_eq!(name("{\n ;; :file/name-format :triple-lowbar\n}"), "fireSeqSearchKnowledgeBase%2FTopic.md");
        assert_eq!(name(""), "fireSeqSearchKnowledgeBase%2FTopic.md");
        assert!(pages(Path::new("/g")).file("../../etc/passwd").is_none());
    }

    #[test]
    fn replacing_keeps_the_old_text_outside_the_graph_and_touches_nothing_else() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let backup = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(g.path().join("pages")).unwrap();
        std::fs::write(g.path().join("pages/Topic.md"), "the user's own page").unwrap();

        let first = pages(g.path()).replace(&KbPage::Topic, "one", backup.path()).unwrap();
        assert_eq!(first.file, "pages/fireSeqSearchKnowledgeBase___Topic.md");
        assert!(first.previous.is_none());
        std::fs::write(g.path().join(&first.file), "edited by hand").unwrap();

        let second = pages(g.path()).replace(&KbPage::Topic, "two", backup.path()).unwrap();
        assert_eq!(std::fs::read_to_string(g.path().join(&second.file)).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(second.previous.unwrap()).unwrap(), "edited by hand");
        assert_eq!(std::fs::read_to_string(g.path().join("pages/Topic.md")).unwrap(), "the user's own page");
        assert_eq!(std::fs::read_dir(g.path().join("pages")).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn pages_can_be_in_another_place_in_logseq() {
        let (g, elsewhere) = (graph("{:file/name-format :triple-lowbar}"), tempfile::tempdir().unwrap());
        std::os::unix::fs::symlink(elsewhere.path(), g.path().join("pages")).unwrap();
        // A run was interrupted while it wrote.
        std::fs::write(elsewhere.path().join(format!(".{KB_NAMESPACE}.tmp")), "half a p").unwrap();
        pages(g.path()).replace(&KbPage::Of("Tea".into()), "fsq-entries:: 1\n", &g.path().join("b")).unwrap();
        assert_eq!(pages(g.path()).topics(), ["Tea"]);
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 1);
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
        assert_eq!(pages(g.path()).info(&KbPage::Topic), None);
        let text = "fsq-generated:: true\nfsq-updated:: 2026-01-02 03:04:05\nfsq-topics:: 32\nfsq-notes:: 7 of 9\n\n- fsq-topics:: 9\n";
        pages(g.path()).replace(&KbPage::Topic, text, &g.path().join("b")).unwrap();
        let info = pages(g.path()).info(&KbPage::Topic).unwrap();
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
        assert_eq!(job.find("Topic", "m", &[]), Some(KbPage::Topic));
        assert_eq!(job.find("games", "m", &[]), Some(KbPage::Of("Games".to_string())));
        for unknown in ["Tea", "../x", ""] {
            assert_eq!(job.find(unknown, "m", &[]), None);
        }
        assert_eq!(job.find("Games", "another model", &[]), None);
        // What the user defined doesn't depend on a model.
        let own = own::parse("- Tea: tea");
        assert_eq!(job.find("tea", "another model", &own), Some(KbPage::Of("Tea".to_string())));
        assert_eq!(serde_json::to_string(&KbPage::Of("Games".to_string())).unwrap(), "\"Games\"");
    }

    #[test]
    fn a_page_is_only_compared_with_the_copy_of_its_own_run() {
        let d = tempfile::tempdir().unwrap();
        let job = KbJob::new(&d.path().join("notes.sqlite"));
        let run = |second: u32, body: &str| format!("fsq-generated:: true\nfsq-updated:: 2027-01-01 10:00:0{second}\n\n- {body}\n");
        assert_eq!(job.original("Tea", &run(1, "mine")), None, "no copy");
        std::fs::create_dir_all(&job.written_dir).unwrap();
        std::fs::write(job.written_file("Tea"), run(1, "tea")).unwrap();
        assert_eq!(job.original("Tea", &run(1, "mine")), Some(run(1, "tea")));
        assert_eq!(job.original("Tea", &run(2, "mine")), None, "written by another server");
        assert_eq!(job.original("Tea", "- mine\n"), None);
        // Obsidian may drop the quotes when the user edits the properties.
        std::fs::write(job.written_file("Tea"), "---\nfsq-updated: \"2027-01-01 10:00:01\"\n---\n").unwrap();
        assert!(job.original("Tea", "---\nmine: 1\nfsq-updated: 2027-01-01 10:00:01\n---\n").is_some());
    }

    #[test]
    fn a_page_in_another_form_is_not_replaced() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let page = KbPage::Of("Food".to_string());
        assert!(pages(g.path()).check(&page).is_ok());
        pages(g.path()).replace(&page, "fsq-generated:: true\nfsq-sources:: 55\n\n- fsq-entries:: 1\n", &g.path().join("b")).unwrap();
        assert!(pages(g.path()).check(&page).unwrap_err().contains("another form"));
        pages(g.path()).replace(&page, "fsq-generated:: true\nfsq-entries:: 5\n\n- tea\n", &g.path().join("b")).unwrap();
        assert!(pages(g.path()).check(&page).is_ok());
        assert_eq!(pages(g.path()).info(&page).unwrap().entries, Some(5));
        assert!(pages(g.path()).check(&KbPage::Of("a/b".into())).is_err());
    }

    #[test]
    fn a_new_page_is_linked_from_the_list() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let copy = g.path().join("copy.md");
        pages(g.path()).link_from_list(&copy, "Tea", false).unwrap(); // no Topic page: nothing to do
        assert!(!copy.exists() && !pages(g.path()).file("Topic").unwrap().exists());
        let list = "- ## Records\n\t- **Tea**\n\t\t- 20 notes, 3 diary days · start from [[Tea]]\n";
        pages(g.path()).replace(&KbPage::Topic, &format!("{list}- mine\n"), &g.path().join("b")).unwrap();
        std::fs::write(&copy, list).unwrap();
        for _ in 0..2 {
            pages(g.path()).link_from_list(&copy, "Tea", false).unwrap();
        }
        let link = "\t\t- Page: [[fireSeqSearchKnowledgeBase/Tea]]\n";
        assert_eq!(std::fs::read_to_string(pages(g.path()).file("Topic").unwrap()).unwrap(), format!("{list}{link}- mine\n"));
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), format!("{list}{link}"));
    }

    #[test]
    fn the_pages_of_topics_are_found_by_their_file_names() {
        for config in ["{:file/name-format :triple-lowbar}", ""] {
            let g = graph(config);
            assert!(pages(g.path()).topics().is_empty());
            for page in [KbPage::Topic, KbPage::Of("C#: why?".to_string()), KbPage::Of("信用卡".to_string())] {
                pages(g.path()).replace(&page, "fsq-updated:: 2026-01-02\n", &g.path().join("b")).unwrap();
            }
            for other in ["Food.md", "fireSeqSearchKnowledgeBase___Food___old.md", "fireSeqSearchKnowledgeBase.md"] {
                std::fs::write(g.path().join("pages").join(other), "").unwrap();
            }
            assert_eq!(pages(g.path()).topics(), ["C#: why?", "信用卡"]);
            let infos = pages(g.path()).infos();
            assert_eq!((infos.len(), &infos[0].page), (3, &KbPage::Topic));
            assert!(infos.iter().all(|i| i.changed_at > 0));
        }
    }

    #[test]
    fn names_are_written_the_way_logseq_does() {
        let g = graph("{:file/name-format :triple-lowbar}");
        let p = pages(g.path()).file("C#: why? 100%").unwrap();
        assert_eq!(p.file_name().unwrap().to_string_lossy(), "fireSeqSearchKnowledgeBase___C%23%3A why%3F 100%25.md");
    }

    #[test]
    fn topics_of_the_user_are_in_a_page_that_is_no_topic_itself() {
        for software in [NotebookSoftware::Logseq, NotebookSoftware::Obsidian] {
            let g = graph("{:file/name-format :triple-lowbar}");
            let pages = Pages::new(g.path(), &software);
            assert!(pages.own().is_empty());
            let own = |name: &str, word: &str| Own { name: name.into(), words: vec![word.into()] };
            pages.define(&own("Tea", "tea")).unwrap();
            pages.define(&own("C#", "c#")).unwrap();
            pages.define(&own("Tea", "茶")).unwrap();
            // Obsidian has no page with that name, so it is no topic there.
            let all = if pages.obsidian { vec![own("Tea", "茶")] } else { vec![own("Tea", "茶"), own("C#", "c#")] };
            assert_eq!(pages.own(), all);
            assert!(pages.topics().is_empty() && pages.infos().is_empty());
            assert!(std::fs::read_to_string(pages.file(MY_TOPICS).unwrap()).unwrap().starts_with("- One topic on each line"));
        }
    }
}
