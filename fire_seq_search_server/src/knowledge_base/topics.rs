//! Builds the `Topic` page: the list of subjects the user's notes are about.
//!
//! Code decides which labels exist, which notes carry them and how many there
//! are; the model only names, groups and describes them. Every answer is
//! matched back to names we already know, so an invented label can't get onto
//! the page, and a label nobody could place is listed instead of vanishing.
//!
//! Labels are right about nearly every note that has them, but many notes about a
//! subject have none. So the notes that no topic reaches through a label are
//! sorted into the topics by what they say.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::Path;

use log::debug;
use regex::Regex;

use crate::indexer::pipeline::{walk_notebook_at, KB_NAMESPACE};
use crate::note_intake::{strip_macros, NotebookSoftware};
use crate::post_query::logseq_uri::parse_date_from_str;

/// A label needs this many notes before the model gets to see it.
const LABEL_MIN_NOTES: usize = 5;
/// From this size a label is a candidate: it can be a topic of its own.
const OWN_TOPIC_MIN_NOTES: usize = 10;
/// Two topics of this size are never merged, whatever the model says: `Poker`
/// isn't lost in `Games` just because both are games.
const STANDS_ALONE_NOTES: usize = 20;
/// Smaller topics are only named at the bottom of the page. Counted with the loose
/// notes that were sorted into them.
const PAGE_MIN_NOTES: usize = 15;
/// Keeps the longest prompt inside the 16K context of the default chat backend.
const MAX_LABELS: usize = 250;
const MAX_EXCERPT_CHARS: usize = 6000;
const ASSIGN_BATCH: usize = 20;
/// Notes are sorted by their text in parts of this size, so many per question. All
/// of a long note is read: a diary day can turn to something else at the end.
const SORT_CHARS: usize = 600;
const SORT_BATCH: usize = 10;
/// Shorter notes, such as a lone to-do, say too little to be sorted.
const SORT_MIN_CHARS: usize = 40;
const MAX_TOPICS_PER_PART: usize = 3;
/// Labels shown at once; the others are folded away under them.
const LABELS_SHOWN: usize = 4;
/// An inbox rather than a subject: `SlipBox/Travel` counts as `Travel`.
const INBOX: &str = "slipbox";
/// Tick marks and quick notes, whatever the model says.
const ALWAYS_BOOKKEEPING: [&str; 2] = ["habit", "quick capture"];
const BOOKKEEPING: &str = "Bookkeeping";

/// The one thing this module needs from a chat model. A trait, so the tests can
/// answer from a script.
pub trait Ask: Sync {
    fn ask(
        &self,
        system: &str,
        user: &str,
        max_tokens: u32,
    ) -> impl Future<Output = Result<String, String>> + Send;
}

/// `(what is happening, steps done, steps in all)`
pub type Progress<'a> = &'a (dyn Fn(&str, usize, usize) + Send + Sync);

// ---------------------------------------------------------------- the notes

struct Note {
    rel_path: String,
    /// Year of a diary day; `None` for a page.
    year: Option<String>,
    /// What a `[[link]]` to this note says.
    title: String,
    /// Its text without what every day has, in parts of about `SORT_CHARS`.
    parts: Vec<String>,
}

struct Label {
    name: String,
    notes: BTreeSet<usize>,
    /// Sub-pages by use, most used first.
    subs: Vec<String>,
    /// `(note, text)`, diary days in order first, then pages.
    excerpts: Vec<(usize, String)>,
}

pub struct Corpus {
    notes: Vec<Note>,
    /// The label index: the links, tags and page titles the user wrote, with the
    /// notes each is in, biggest first. No model is involved in it.
    labels: Vec<Label>,
}

#[derive(Default)]
struct RawLabel {
    notes: BTreeSet<usize>,
    spelled: BTreeMap<String, usize>,
    subs: BTreeMap<String, usize>,
    excerpts: BTreeSet<(bool, usize, String)>,
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn most_used(counts: BTreeMap<String, usize>) -> Vec<String> {
    let mut v: Vec<_> = counts.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.into_iter().map(|(s, _)| s).collect()
}

fn is_date(s: &str) -> bool {
    lazy_static! {
        static ref DATE: Regex =
            Regex::new(r"(?i)^([a-z]{3,9} \d+(st|nd|rd|th)?, \d{4}|\d{4}([-_/ ]?\d\d?){0,2})$").unwrap();
    }
    DATE.is_match(s)
}

/// `[[links]]` and `#tags` on one line, diary dates left out.
fn labels_in(line: &str) -> Vec<String> {
    lazy_static! {
        static ref LABEL: Regex =
            Regex::new(r#"\[\[([^\[\]]+)\]\]|(?:^|\s)#([^\s#\[\],;:!()+"{}]+)"#).unwrap();
    }
    LABEL
        .captures_iter(line)
        .filter_map(|c| c.get(1).or_else(|| c.get(2)))
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !is_date(s))
        .collect()
}

/// Lines that carry no words of the user's: properties, timestamps, clock
/// entries, lone images, empty bullets. Links must survive here, which is why
/// this isn't `note_intake::preprocess`.
fn content_lines(raw: &str) -> Vec<String> {
    lazy_static! {
        static ref QUERY: Regex = Regex::new(r"(?si)#\+BEGIN_QUERY.*?#\+END_QUERY").unwrap();
        static ref DROP: Regex = Regex::new(
            r"^\s*(?:-\s+)?[A-Za-z][\w-]*::(\s.*)?$|^\s*(SCHEDULED|DEADLINE|CLOSED):|^\s*(:LOGBOOK:|:END:|CLOCK:)|^\s*-?\s*!\[.*\]\(.*\)\s*$|^\s*-?\s*$"
        )
        .unwrap();
        static ref WS: Regex = Regex::new(r"\s+").unwrap();
    }
    QUERY
        .replace_all(raw, "")
        .lines()
        .filter(|l| !DROP.is_match(l))
        .map(|l| WS.replace_all(l, " ").trim_matches([' ', '-']).to_string())
        .collect()
}

/// The user's words, as the model gets to see them: a few lines joined into one
/// for each part.
fn text_parts(lines: &[String]) -> Vec<String> {
    lazy_static! {
        static ref NOISE: Regex =
            Regex::new(r"(?i)^(journal template|(\[\[|#)habit\b.{0,20}|quick capture)$").unwrap();
        static ref BLOCK_REF: Regex = Regex::new(r"\(\([0-9a-f]{8}-[0-9a-f-]+\)\)").unwrap();
        static ref URL: Regex = Regex::new(r"!?\[([^\[\]]*)\]\([^)]*\)").unwrap();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut size = 0;
    for line in lines.iter().filter(|l| !NOISE.is_match(l)) {
        let line = URL.replace_all(&BLOCK_REF.replace_all(line, ""), "$1").trim().to_string();
        let chars: Vec<char> = line.chars().collect();
        // A line that is too long on its own is cut wherever the size is reached.
        for piece in chars.chunks(SORT_CHARS) {
            let text: String = piece.iter().collect();
            match parts.last_mut() {
                // A short rest says nothing by itself, so it may go over the size.
                Some(last) if size + piece.len() <= SORT_CHARS || piece.len() < SORT_MIN_CHARS => {
                    last.push_str(" / ");
                    last.push_str(&text);
                    size += piece.len() + 3;
                }
                _ => {
                    parts.push(text);
                    size = piece.len();
                }
            }
        }
    }
    parts
}

impl Corpus {
    /// Reads every note (blocking). Generated pages are skipped by the walker.
    pub fn read(notebook: &Path, software: &NotebookSoftware) -> Result<Corpus, String> {
        let mut files = walk_notebook_at(notebook, software).map_err(|e| e.to_string())?;
        files.sort();
        let read = files.into_iter().filter_map(|(rel, _, path)| {
            // One unreadable or non-UTF-8 note must not stop the whole page.
            let raw = std::fs::read(&path).ok()?;
            // Windows separates with `\`; everything below expects `/`.
            Some((rel.replace('\\', "/"), String::from_utf8_lossy(&raw).into_owned()))
        });
        Ok(Corpus::from_notes(read))
    }

    fn from_notes(files: impl IntoIterator<Item = (String, String)>) -> Corpus {
        let mut notes = Vec::new();
        let mut found: BTreeMap<String, RawLabel> = BTreeMap::new();
        for (rel_path, raw) in files {
            let id = notes.len();
            let day = rel_path.strip_prefix("journals/");
            let year = day.and_then(|d| d.get(..4)).filter(|y| y.bytes().all(|b| b.is_ascii_digit()));
            let year = year.map(str::to_string);
            let is_page = day.is_none();
            // `labels_in` still gets to see the `[[links]]` inside of macros.
            let lines = content_lines(&raw);
            let words: Vec<String> = lines.iter().map(|l| strip_macros(l).trim_matches([' ', '-']).to_string()).collect();
            let stem = rel_path.rsplit('/').next().unwrap_or(&rel_path);
            let stem = stem.strip_suffix(".md").unwrap_or(stem);
            let date = if is_page { None } else { parse_date_from_str(stem) };
            let title = match date {
                Some(date) => date.to_string(),
                None => urlencoding::decode(stem).map(|s| s.into_owned()).unwrap_or_else(|_| stem.to_string()).replace("___", "/"),
            };

            let mut add = |label: &str, text: &str| {
                let mut path = label;
                if let Some(head) = label.get(..INBOX.len()) {
                    let rest = &label[INBOX.len()..];
                    if head.eq_ignore_ascii_case(INBOX) && (rest.is_empty() || rest.starts_with('/')) {
                        path = rest.trim_start_matches('/');
                    }
                }
                let (root, sub) = match path.split_once('/') {
                    Some((r, s)) => (r.trim(), Some(s)),
                    None => (path.trim(), None),
                };
                if root.is_empty() || root.starts_with('@') || root == KB_NAMESPACE || is_date(path) {
                    return;
                }
                let l = found.entry(root.to_lowercase()).or_default();
                l.notes.insert(id);
                *l.spelled.entry(root.to_string()).or_default() += 1;
                if let Some(s) = sub {
                    *l.subs.entry(s.to_string()).or_default() += 1;
                }
                if text.chars().count() > 25 {
                    l.excerpts.insert((is_page, id, clip(text, 260)));
                }
            };

            if is_page {
                add(&title, &clip(&words.join(" "), 400));
            }
            for (line, words) in lines.iter().zip(&words) {
                for label in labels_in(line) {
                    add(&label, words);
                }
            }
            notes.push(Note { rel_path, year, title, parts: text_parts(&words) });
        }

        let mut labels: Vec<Label> = found
            .into_values()
            .filter(|l| l.notes.len() >= LABEL_MIN_NOTES)
            .map(|l| Label {
                name: most_used(l.spelled).swap_remove(0),
                notes: l.notes,
                subs: most_used(l.subs),
                excerpts: l.excerpts.into_iter().map(|(_, n, t)| (n, t)).collect(),
            })
            .collect();
        labels.sort_by(|a, b| b.notes.len().cmp(&a.notes.len()).then_with(|| a.name.cmp(&b.name)));
        labels.truncate(MAX_LABELS);
        Corpus { notes, labels }
    }

    fn notes_of(&self, labels: &[usize]) -> BTreeSet<usize> {
        labels.iter().flat_map(|&l| self.labels[l].notes.iter().copied()).collect()
    }

    fn count(&self, labels: &[usize]) -> usize {
        self.notes_of(labels).len()
    }

    /// The notes a topic leads to: through its labels, and the loose ones.
    fn all_notes(&self, t: &Topic) -> BTreeSet<usize> {
        self.notes_of(&t.labels).into_iter().chain(t.loose.iter().copied()).collect()
    }

    /// Big enough for a section of its own on the page.
    fn is_listed(&self, t: &Topic) -> bool {
        self.all_notes(t).len() >= PAGE_MIN_NOTES
    }

    /// `[[links]]` to notes, diary days first and the newest of them on top.
    fn links(&self, notes: &BTreeSet<usize>) -> String {
        let (days, pages): (Vec<usize>, Vec<usize>) = notes.iter().partition(|&&n| self.notes[n].year.is_some());
        let link = |n: usize| format!("[[{}]]", self.notes[n].title);
        days.into_iter().rev().chain(pages).map(link).collect::<Vec<_>>().join(" ")
    }

    fn days(&self, notes: &BTreeSet<usize>) -> usize {
        notes.iter().filter(|&&n| self.notes[n].year.is_some()).count()
    }

    fn years(&self, notes: &BTreeSet<usize>) -> Option<(&str, &str)> {
        let y: BTreeSet<&str> = notes.iter().filter_map(|&n| self.notes[n].year.as_deref()).collect();
        Some((y.first()?, y.last()?))
    }

    fn describe(&self, l: usize) -> String {
        let label = &self.labels[l];
        let mut s = format!("{} | {} notes, {} of them diary days", label.name, label.notes.len(), self.days(&label.notes));
        if let Some((a, b)) = self.years(&label.notes) {
            s += &format!(", {a}-{b}");
        }
        if !label.subs.is_empty() {
            s += &format!(" | under it: {}", label.subs[..label.subs.len().min(5)].join(", "));
        }
        s
    }

    /// Up to `n` excerpts, spread evenly over the label's history.
    fn sample(&self, l: usize, n: usize) -> Vec<&(usize, String)> {
        self.sample_from(l, n, 0)
    }

    /// The same, or with `half` = 1 the ones in between.
    fn sample_from(&self, l: usize, n: usize, half: usize) -> Vec<&(usize, String)> {
        let e = &self.labels[l].excerpts;
        if e.len() <= n {
            return e.iter().collect();
        }
        (0..n).map(|i| &e[(2 * i + half) * e.len() / (2 * n)]).collect()
    }
}

// ----------------------------------------------------------------- the topics

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Personal,
    Record,
    Reference,
}

#[derive(Debug)]
struct Topic {
    name: String,
    about: String,
    kind: Kind,
    labels: Vec<usize>,
    /// Notes without one of the labels, put here for what they say.
    loose: BTreeSet<usize>,
}

pub struct TopicList {
    topics: Vec<Topic>,
    unplaced: Vec<usize>,
    bookkeeping: Vec<usize>,
    /// Notes with some text that the model found no topic for.
    unplaced_notes: BTreeSet<usize>,
}

/// `a => b` lines, without the bullets and quotes models like to add.
fn arrows(reply: &str) -> Vec<(String, String)> {
    let clean = |s: &str| s.trim_matches([' ', '-', '*', '`', '"', '\t']).to_string();
    reply.lines().filter_map(|l| l.rsplit_once("=>")).map(|(a, b)| (clean(a), clean(b))).collect()
}

/// `3 => a; b` lines as `(3, [a, b])`. Models also write `3. a; b` or repeat the
/// title, `3. (Jan 5th, 2025) => a`.
fn numbered(reply: &str) -> Vec<(usize, Vec<String>)> {
    lazy_static! {
        static ref LINE: Regex = Regex::new(r"^\W*(\d+)\b[\s.:)*]*(?:.*=>)?(.*)$").unwrap();
    }
    let clean = |s: &str| s.trim_matches([' ', '.', '-', '*', '`', '"']).to_lowercase();
    reply
        .lines()
        .filter_map(|l| LINE.captures(l))
        .filter_map(|c| Some((c[1].parse().ok()?, c[2].split(';').map(clean).collect())))
        .collect()
}

/// `Name (12 notes; …)` → `name`: how a reply is matched to what we asked about.
fn key(s: &str) -> String {
    s.split(" (").next().unwrap_or(s).trim().to_lowercase()
}

fn position(topics: &[Topic], name: &str) -> Option<usize> {
    let k = name.to_lowercase();
    topics.iter().position(|t| t.name.to_lowercase() == k)
}

struct Builder<'a, A: Ask> {
    c: &'a Corpus,
    llm: &'a A,
    progress: Progress<'a>,
}

pub async fn build<A: Ask>(corpus: &Corpus, llm: &A, progress: Progress<'_>) -> Result<TopicList, String> {
    if corpus.labels.is_empty() {
        return Err(format!("no link or tag is used in {LABEL_MIN_NOTES} or more notes, so there is nothing to build topics from"));
    }
    Builder { c: corpus, llm, progress }.run().await
}

impl<A: Ask> Builder<'_, A> {
    fn name(&self, l: usize) -> &str {
        &self.c.labels[l].name
    }

    async fn run(&self) -> Result<TopicList, String> {
        let (groups, bookkeeping) = self.candidates().await?;
        // The candidate each label was first filed under.
        let home: HashMap<usize, String> =
            groups.iter().flat_map(|(n, ls)| ls.iter().map(move |&l| (l, n.clone()))).collect();

        (self.progress)("Merging near-duplicates", 0, 1);
        let areas = self.merge(&groups).await?;

        let mut topics: Vec<Topic> = Vec::new();
        let mut rejected: Vec<(usize, String)> = Vec::new();
        for (i, (name, labels)) in areas.iter().enumerate() {
            (self.progress)("Reading notes", i, areas.len());
            let (t, out) = self.read(name, labels.clone()).await?;
            rejected.extend(out.into_iter().map(|l| (l, name.clone())));
            topics.push(t);
        }

        (self.progress)("Placing what is left over", 0, 1);
        self.place_rejected(&mut topics, &rejected, &home).await?;
        // Whatever is still homeless gets its own topic if it is big enough.
        let mut homeless: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (l, candidate) in &home {
            if !topics.iter().any(|t| t.labels.contains(l)) {
                homeless.entry(candidate).or_default().push(*l);
            }
        }
        let total = homeless.len();
        for (i, (candidate, mut labels)) in homeless.into_iter().enumerate() {
            (self.progress)("Finding a place for the rest", i, total);
            labels.sort(); // biggest first
            let name = if labels.iter().any(|&l| self.name(l) == candidate) { candidate } else { self.name(labels[0]) };
            if self.c.count(&labels) >= OWN_TOPIC_MIN_NOTES && position(&topics, name).is_none() {
                topics.push(self.read(name, labels.clone()).await?.0);
            }
        }
        self.rename(&mut topics);
        (self.progress)("Checking for doubles", 0, 1);
        self.join_doubles(&mut topics).await?;

        let unplaced = (0..self.c.labels.len())
            .filter(|l| !topics.iter().any(|t| t.labels.contains(l)) && !bookkeeping.contains(l))
            .collect();
        topics.sort_by(|a, b| self.c.count(&b.labels).cmp(&self.c.count(&a.labels)).then_with(|| a.name.cmp(&b.name)));
        let unplaced_notes = self.sort_loose(&mut topics).await?;
        Ok(TopicList { topics, unplaced, bookkeeping, unplaced_notes })
    }

    /// Sorts the loose notes, those that no listed topic reaches through a label, by
    /// their text. Topics that are still too small for the page take part: `Health`
    /// can have ten labelled notes and many more that only talk about it. Returns the
    /// notes that end up in no listed topic.
    async fn sort_loose(&self, topics: &mut [Topic]) -> Result<BTreeSet<usize>, String> {
        let open: Vec<usize> =
            (0..topics.len()).filter(|&t| self.c.count(&topics[t].labels) >= OWN_TOPIC_MIN_NOTES).collect();
        let reached = |topics: &[Topic]| -> BTreeSet<usize> {
            topics.iter().filter(|t| self.c.is_listed(t)).flat_map(|t| self.c.all_notes(t)).collect()
        };
        let by_label = reached(topics);
        let mut loose: BTreeSet<usize> = (0..self.c.notes.len())
            .filter(|n| !by_label.contains(n) && self.c.notes[*n].parts.iter().map(|p| p.chars().count()).sum::<usize>() >= SORT_MIN_CHARS)
            .collect();
        if open.is_empty() || loose.is_empty() {
            return Ok(loose);
        }
        let list: Vec<String> = open.iter().map(|&t| format!("- {}: {}", topics[t].name, topics[t].about)).collect();
        let system = SORT.replace("{topics}", &list.join("\n"));
        let mut unanswered: BTreeSet<(usize, usize)> =
            loose.iter().flat_map(|&n| (0..self.c.notes[n].parts.len()).map(move |p| (n, p))).collect();
        // The model sometimes skips a part or garbles a whole reply: ask again, once.
        for _ in 0..2 {
            let todo: Vec<(usize, usize)> = unanswered.iter().copied().collect();
            let batches: Vec<_> = todo.chunks(SORT_BATCH).collect();
            for (i, batch) in batches.iter().enumerate() {
                (self.progress)("Sorting loose notes", i, batches.len());
                let pages: Vec<String> = batch
                    .iter()
                    .enumerate()
                    .map(|(k, &(n, p))| {
                        let note = &self.c.notes[n];
                        let part = if note.parts.len() > 1 { format!(", part {}", p + 1) } else { String::new() };
                        format!("{}. ({}{part}) {}", k + 1, note.title, note.parts[p])
                    })
                    .collect();
                let reply = self.llm.ask(&system, &pages.join("\n\n"), 500).await?;
                for (number, names) in numbered(&reply) {
                    let Some(&(n, p)) = number.checked_sub(1).and_then(|k| batch.get(k)) else { continue };
                    unanswered.remove(&(n, p));
                    for name in names.into_iter().take(MAX_TOPICS_PER_PART) {
                        if let Some(&t) = open.iter().find(|&&t| topics[t].name.to_lowercase() == name) {
                            if !topics[t].labels.iter().any(|&l| self.c.labels[l].notes.contains(&n)) {
                                topics[t].loose.insert(n);
                            }
                        }
                    }
                }
            }
        }
        let listed = reached(topics);
        loose.retain(|n| !listed.contains(n));
        Ok(loose)
    }

    /// Every label with enough notes is a candidate, unless its notes show that
    /// it only keeps order. Asking for a list of topics instead doesn't work:
    /// one answer to one question can skip a subject with a hundred notes.
    /// The smaller labels are then filed under the candidates, or left over.
    async fn candidates(&self) -> Result<(Vec<(String, Vec<usize>)>, Vec<usize>), String> {
        let (big, mut small): (Vec<usize>, Vec<usize>) =
            (0..self.c.labels.len()).partition(|&l| self.c.labels[l].notes.len() >= OWN_TOPIC_MIN_NOTES);
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        let mut bookkeeping = Vec::new();
        for (i, &l) in big.iter().enumerate() {
            (self.progress)("Checking candidates", i, big.len());
            let known = ALWAYS_BOOKKEEPING.contains(&self.name(l).to_lowercase().as_str());
            if !known && self.is_subject(l).await? {
                groups.push((self.name(l).to_string(), vec![l]));
            } else if known || self.c.labels[l].notes.len() >= STANDS_ALONE_NOTES {
                bookkeeping.push(l);
            } else {
                small.push(l); // the answer is less sure with few notes: one more chance below
            }
        }
        debug!("candidates: {:?}", groups.iter().map(|g| &g.0).collect::<Vec<_>>());
        if groups.is_empty() {
            return Err(format!("no subject has {OWN_TOPIC_MIN_NOTES} notes or more"));
        }
        let at: HashMap<String, usize> = groups.iter().enumerate().map(|(i, g)| (g.0.to_lowercase(), i)).collect();
        let names: Vec<&str> = groups.iter().map(|g| g.0.as_str()).chain([BOOKKEEPING]).collect();
        let system = FILE.replace("{topics}", &names.join("; "));
        let batches: Vec<_> = small.chunks(ASSIGN_BATCH).collect();
        for (i, batch) in batches.iter().enumerate() {
            (self.progress)("Sorting small labels", i, batches.len());
            let list: Vec<String> = batch.iter().map(|&l| self.c.describe(l)).collect();
            let reply = self.llm.ask(&system, &list.join("\n"), 1500).await?;
            let got: HashMap<String, String> = arrows(&reply)
                .into_iter()
                .map(|(a, b)| (a.split(" | ").next().unwrap_or("").trim().to_lowercase(), b.to_lowercase()))
                .collect();
            for &l in *batch {
                let topic = got.get(&self.name(l).to_lowercase());
                if topic.is_some_and(|t| *t == BOOKKEEPING.to_lowercase()) {
                    bookkeeping.push(l);
                } else if let Some(&g) = topic.and_then(|t| at.get(t)) {
                    groups[g].1.push(l);
                }
            }
        }
        Ok((groups, bookkeeping))
    }

    async fn merge(&self, groups: &[(String, Vec<usize>)]) -> Result<Vec<(String, Vec<usize>)>, String> {
        let list: Vec<String> =
            groups.iter().map(|(n, ls)| format!("{n} ({} notes)", self.c.count(ls))).collect();
        let reply = self.llm.ask(MERGE, &list.join("\n"), 900).await?;
        let at: HashMap<String, usize> = groups.iter().enumerate().map(|(i, g)| (key(&g.0), i)).collect();
        let mut into: Vec<usize> = (0..groups.len()).collect();
        for (a, b) in arrows(&reply) {
            let (Some(&a), Some(&b)) = (at.get(&key(&a)), at.get(&key(&b))) else { continue };
            let big = |g: usize| self.c.count(&groups[g].1) >= STANDS_ALONE_NOTES;
            match (big(a), big(b)) {
                (true, true) => {}
                (true, false) => into[b] = a, // the small one joins the big one
                _ => into[a] = b,
            }
        }
        let mut areas: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, (_, labels)) in groups.iter().enumerate() {
            let mut root = i;
            for _ in 0..5 {
                root = into[root]; // follow a => b => c, but never in circles
            }
            let name = &groups[root].0;
            match areas.iter_mut().find(|a| &a.0 == name) {
                Some(a) => a.1.extend(labels),
                None => areas.push((name.clone(), labels.clone())),
            }
        }
        Ok(areas)
    }

    /// Reads excerpts to describe a topic, after throwing out the labels whose
    /// notes turn out to be about something else.
    async fn read(&self, name: &str, mut labels: Vec<usize>) -> Result<(Topic, Vec<usize>), String> {
        labels.sort_by_key(|&l| (std::cmp::Reverse(self.c.labels[l].notes.len()), l));
        let head = labels
            .iter()
            .copied()
            .find(|&l| self.name(l).to_lowercase() == name.to_lowercase())
            .unwrap_or(labels[0]);
        let mut keep = vec![head];
        let mut out = Vec::new();
        for l in labels.into_iter().filter(|&l| l != head) {
            if self.belongs(l, name, head).await? { keep.push(l) } else { out.push(l) }
        }
        let mut excerpts = String::new();
        for (i, &l) in keep.iter().take(12).enumerate() {
            for (note, text) in self.c.sample(l, if i == 0 { 10 } else { 3 }) {
                let path = &self.c.notes[*note].rel_path;
                let stem = path.rsplit('/').next().unwrap_or(path).trim_end_matches(".md");
                excerpts += &format!("({stem}) {text}\n");
            }
        }
        let reply = self
            .llm
            .ask(&DESCRIBE.replace("{topic}", name), &clip(&excerpts, MAX_EXCERPT_CHARS), 150)
            .await?;
        let field = |f: &str| {
            reply.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                (k.trim_matches([' ', '*', '-']).eq_ignore_ascii_case(f)).then(|| v.trim_matches([' ', '*']).to_string())
            })
        };
        let kind = field("KIND").unwrap_or_default().to_lowercase();
        let kind = if kind.contains("personal") {
            Kind::Personal
        } else if kind.contains("reference") {
            Kind::Reference
        } else {
            Kind::Record
        };
        let about = clip(field("ABOUT").unwrap_or_default().trim_end_matches('.'), 240);
        Ok((Topic { name: name.to_string(), about, kind, labels: keep, loose: BTreeSet::new() }, out))
    }

    fn quote(&self, l: usize, n: usize) -> String {
        self.quote_from(l, n, 0)
    }

    fn quote_from(&self, l: usize, n: usize, half: usize) -> String {
        let lines: Vec<String> = self.c.sample_from(l, n, half).iter().map(|(_, t)| format!("- {}", clip(t, 200))).collect();
        if lines.is_empty() { "- (no text, only the label)".to_string() } else { lines.join("\n") }
    }

    async fn yes(&self, system: &str, user: &str) -> Result<bool, String> {
        let reply = self.llm.ask(system, user, 5).await?;
        Ok(reply.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase().starts_with("yes"))
    }

    /// A "no" costs a whole topic, so it takes two, on different excerpts. Real
    /// bookkeeping gets both; subjects such as `Nix` got only one of them.
    async fn is_subject(&self, l: usize) -> Result<bool, String> {
        for half in [0, 1] {
            let user = format!("LABEL: {}\nNotes under it:\n{}", self.c.describe(l), self.quote_from(l, 10, half));
            if self.yes(SUBJECT, &user).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn belongs(&self, l: usize, topic: &str, head: usize) -> Result<bool, String> {
        let user = format!(
            "PAGE: {topic}\nTypical notes on it:\n{}\n\nLABEL: {}\nNotes under it:\n{}",
            self.quote(head, 6),
            self.name(l),
            self.quote(l, 6)
        );
        self.yes(BELONGS, &user).await
    }

    /// Labels that a topic threw out after reading them: back to an existing
    /// topic that fits, or together into a new one.
    async fn place_rejected(
        &self,
        topics: &mut Vec<Topic>,
        rejected: &[(usize, String)],
        home: &HashMap<usize, String>,
    ) -> Result<(), String> {
        if rejected.is_empty() {
            return Ok(());
        }
        let mut items: Vec<(String, Vec<usize>, String)> = Vec::new();
        for (l, from) in rejected {
            let item = if &home[l] != from { home[l].clone() } else { self.name(*l).to_string() };
            match items.iter_mut().find(|i| i.0 == item) {
                Some(i) => i.1.push(*l),
                None => items.push((item, vec![*l], from.clone())),
            }
        }
        let pages: Vec<String> = topics.iter().map(|t| format!("- {}: {}", t.name, t.about)).collect();
        let list: Vec<String> = items
            .iter()
            .map(|(n, ls, from)| {
                let example = self.c.sample(ls[0], 1).first().map(|e| clip(&e.1, 110)).unwrap_or_default();
                format!("{n} ({} notes; taken off \"{from}\"; e.g. {example})", self.c.count(ls))
            })
            .collect();
        let reply = self.llm.ask(&PLACE.replace("{pages}", &pages.join("\n")), &list.join("\n"), 700).await?;
        let goes: HashMap<String, String> = arrows(&reply).into_iter().map(|(a, b)| (key(&a), key(&b))).collect();
        let is_item = |k: &str| items.iter().any(|i| key(&i.0) == k);

        let mut redo: BTreeSet<usize> = BTreeSet::new();
        let mut fresh: Vec<(String, Vec<usize>)> = Vec::new();
        for (name, labels, _) in &items {
            let mut to = goes.get(&key(name)).cloned().unwrap_or_else(|| key(name));
            if is_item(&to) {
                to = goes.get(&to).cloned().unwrap_or(to);
            }
            let page = topics.iter().position(|t| key(&t.name) == to);
            let threw_it_out =
                |p: usize| rejected.iter().any(|(l, from)| labels.contains(l) && *from == topics[p].name);
            if let Some(p) = page.filter(|&p| !threw_it_out(p)) {
                topics[p].labels.extend(labels);
                redo.insert(p);
                continue;
            }
            let own = items.iter().find(|i| key(&i.0) == to).map(|i| &i.0).unwrap_or(name);
            match fresh.iter_mut().find(|f| &f.0 == own) {
                Some(f) => f.1.extend(labels),
                None => fresh.push((own.clone(), labels.clone())),
            }
        }
        let total = redo.len() + fresh.len();
        for (i, p) in redo.iter().copied().enumerate() {
            (self.progress)("Placing what is left over", i, total);
            let labels = topics[p].labels.clone();
            let name = topics[p].name.clone();
            topics[p] = self.read(&name, labels).await?.0;
        }
        for (i, (name, labels)) in fresh.into_iter().enumerate() {
            (self.progress)("Placing what is left over", redo.len() + i, total);
            if self.c.count(&labels) >= OWN_TOPIC_MIN_NOTES && position(topics, &name).is_none() {
                topics.push(self.read(&name, labels).await?.0);
            }
        }
        Ok(())
    }

    /// A topic named after a label it no longer holds takes the name of its
    /// biggest one, so the name is always something the user wrote.
    fn rename(&self, topics: &mut [Topic]) {
        for i in 0..topics.len() {
            let t = &topics[i];
            if t.labels.iter().any(|&l| self.name(l).to_lowercase() == t.name.to_lowercase()) {
                continue;
            }
            let biggest = t.labels.iter().max_by_key(|&&l| self.c.labels[l].notes.len());
            if let Some(name) = biggest.map(|&l| self.name(l).to_string()) {
                if position(topics, &name).is_none() {
                    topics[i].name = name;
                }
            }
        }
    }

    /// The same subject under two names, judged on the descriptions.
    async fn join_doubles(&self, topics: &mut Vec<Topic>) -> Result<(), String> {
        let list: Vec<String> = topics.iter().map(|t| format!("{}: {}", t.name, t.about)).collect();
        let reply = self.llm.ask(DOUBLES, &list.join("\n"), 200).await?;
        for line in reply.lines() {
            let Some((a, b)) = line.split_once(" + ") else { continue };
            let find = |s: &str| position(topics, s.trim_matches([' ', '-', '*']));
            let (Some(a), Some(b)) = (find(a), find(b)) else { continue };
            if a == b {
                continue;
            }
            let (big, small) =
                if self.c.count(&topics[a].labels) >= self.c.count(&topics[b].labels) { (a, b) } else { (b, a) };
            let mut labels = topics[big].labels.clone();
            labels.extend(&topics[small].labels);
            let name = topics[big].name.clone();
            let (joined, out) = self.read(&name, labels).await?;
            if out.is_empty() {
                topics[big] = joined;
                topics.remove(small);
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------------- the page

fn plural(n: usize, word: &str) -> String {
    if n == 1 { word.to_string() } else { format!("{word}s") }
}

/// A block that Logseq shows closed, with one block inside.
fn folded(indent: &str, title: &str, inside: &str) -> String {
    format!("{indent}- {title}\n{indent}  collapsed:: true\n{indent}\t- {inside}\n")
}

impl TopicList {
    /// Topics with a section of their own on the page.
    pub fn listed(&self, c: &Corpus) -> usize {
        self.topics.iter().filter(|t| c.is_listed(t)).count()
    }

    /// `(notes under a listed topic, notes with any text)`
    pub fn reach(&self, c: &Corpus) -> (usize, usize) {
        let reached: BTreeSet<usize> = self
            .topics
            .iter()
            .filter(|t| c.is_listed(t))
            .flat_map(|t| c.all_notes(t))
            .collect();
        let with_text = |n: &usize| !c.notes[*n].parts.is_empty();
        (reached.iter().filter(|n| with_text(n)).count(), (0..c.notes.len()).filter(with_text).count())
    }

    /// Logseq Markdown. `has_page` says whether a generated page exists for a
    /// topic, so the list can link to it.
    pub fn render(&self, c: &Corpus, has_page: impl Fn(&str) -> bool) -> String {
        let mut o = String::new();
        for (title, kind) in [
            ("Experiences and opinions", Kind::Personal),
            ("Records", Kind::Record),
            ("Study and reference", Kind::Reference),
        ] {
            let mut heading = Some(title);
            for t in self.topics.iter().filter(|t| t.kind == kind) {
                if !c.is_listed(t) {
                    continue;
                }
                let notes = c.notes_of(&t.labels);
                if let Some(h) = heading.take() {
                    o += &format!("- ## {h}\n");
                }
                let days = c.days(&notes);
                let years = match c.years(&notes) {
                    Some((a, b)) if a == b => format!(", {a}"),
                    Some((a, b)) => format!(", {a}–{b}"),
                    None => String::new(),
                };
                let labels: Vec<String> = t.labels.iter().map(|&l| format!("[[{}]]", c.labels[l].name)).collect();
                let (start, more) = labels.split_at(labels.len().min(LABELS_SHOWN));
                o += &format!("\t- **{}**\n", t.name);
                if !t.about.is_empty() {
                    o += &format!("\t\t- {}\n", t.about);
                }
                o += &format!(
                    "\t\t- {} notes, {days} diary day{}{years} · start from {}\n",
                    notes.len(),
                    if days == 1 { "" } else { "s" },
                    start.join(" ")
                );
                if has_page(&t.name) {
                    o += &format!("\t\t- Page: [[{KB_NAMESPACE}/{}]]\n", t.name);
                }
                if !more.is_empty() {
                    o += &folded("\t\t", &format!("{} more {}", more.len(), plural(more.len(), "label")), &more.join(" "));
                }
                if !t.loose.is_empty() {
                    o += &folded("\t\t", &format!("{} loose {}", t.loose.len(), plural(t.loose.len(), "note")), &c.links(&t.loose));
                }
            }
        }
        let small = self.topics.iter().filter(|t| !c.is_listed(t)).map(|t| (&t.name, c.count(&t.labels)));
        let unplaced = self.unplaced.iter().map(|&l| (&c.labels[l].name, c.labels[l].notes.len()));
        let mut seen = HashSet::new();
        let rest: Vec<String> =
            small.chain(unplaced).filter(|t| seen.insert(t.0)).map(|(n, k)| format!("[[{n}]] ({k})")).collect();
        let ignored: Vec<&str> = self.bookkeeping.iter().map(|&l| c.labels[l].name.as_str()).collect();
        let (reached, all) = self.reach(c);
        let short = all - reached - self.unplaced_notes.len();
        if !rest.is_empty() || !ignored.is_empty() || !self.unplaced_notes.is_empty() || short > 0 {
            o += "- ## Not used yet\n";
        }
        if !rest.is_empty() {
            o += &format!("\t- Too small, or no clear home: {}\n", rest.join(", "));
        }
        if !ignored.is_empty() {
            o += &format!("\t- Ignored as bookkeeping: {}\n", ignored.join(", "));
        }
        if !self.unplaced_notes.is_empty() {
            o += &folded("\t", &format!("Loose notes that fit no listed topic: {}", self.unplaced_notes.len()), &c.links(&self.unplaced_notes));
        }
        if short > 0 {
            o += &format!("\t- Too short to sort: {short} {}\n", plural(short, "note"));
        }
        o
    }
}

// ---------------------------------------------------------------- the prompts

const FILE: &str = r#"File each label from a person's private notes under exactly one topic.
Topics: {topics}
"Bookkeeping" is for labels that only organise notes (to-do lists, habits, attachments, document types, "abstract", "notes", unknown). Use "None" if no topic fits.
Output one line per label and nothing else, in the form: label => topic"#;

const MERGE: &str = r#"These are candidate topics for one person's knowledge base; each will become a page. Merge the ones that belong on one page, so that 15 to 22 pages remain. Subjects of one course of study or one research project belong together; everyday areas of life with different purposes stay apart.
Output one line per topic and nothing else, in the form: topic => page
"page" is the topic's own name if it stays, or the name of the topic in this list it merges into."#;

const BELONGS: &str = r#"You sort one person's private notes into pages. Decide whether the notes under LABEL are about the same subject as PAGE, so that someone opening PAGE would expect to find them there. A broader or narrower part of the same subject counts as yes. Being merely mentioned together, or both being part of the same person's life, counts as no. Answer with one word: yes or no."#;

const SUBJECT: &str = r#"A person uses LABEL in their private notes. Is it a subject they write about, or does it only organise notes? Answer yes if the notes under it share a subject (a hobby, a place, a person, a product or app, health, a project, drafts of their own writing or thoughts). Answer no if it is only a tool for keeping order, such as a to-do list, a sprint, an inbox, a tick mark, attachments, clippings or a document type, with notes about all sorts of things. Answer with one word: yes or no."#;

const DESCRIBE: &str = r#"You see excerpts from one person's private notes, all filed under the topic "{topic}". Answer in exactly two lines:
ABOUT: one line in English, 8 to 20 words, saying what a page on this topic should collect for its owner, in the style of "My feelings and experiences of games I've played". Base it on what the excerpts really contain.
KIND: personal (their own experiences, opinions, decisions), log (short records such as purchases, sign-ups, to-dos), or reference (study notes, copied text, documentation). Choose the one that fits most excerpts."#;

const PLACE: &str = r#"Decide where each item goes in one person's knowledge base.
Existing pages:
{pages}

Each item was already taken off one of these pages because it did not belong there. Usually it needs its own page. Group items that are subjects of the same field (for example several maths or computer-science course subjects) under one of the items' names. Only name an existing page if the item clearly fits its description.
Output one line per item and nothing else, in the form: item => page"#;

const DOUBLES: &str = r#"Some of these pages may be about exactly the same subject, for example the same person, animal or place under two names. List only such pairs, one per line, in the form: page A + page B. If there are none, output: none. Do not pair pages that are merely related."#;

const SORT: &str = r#"Each numbered text is a page, or part of a page, from a person's private notes. Say under which topics its owner would look for something written on it.
Topics:
{topics}

A page may cover several things: name each topic it says something about, the most important first, at most three. Do not add topics that are only loosely connected. If nothing fits well, name the one closest topic. Write "None" only if nothing on the page has to do with any topic.
Output one line per page and nothing else: the page's number, "=>", and the topics separated by ";". For example:
1 => Topic A
2 => Topic B; Topic C"#;

/// A question the model is asked, for showing it to the user.
#[derive(serde::Serialize)]
pub struct Prompt {
    step: &'static str,
    when: &'static str,
    text: &'static str,
}

/// All of them, in the order they are used.
pub const PROMPTS: [Prompt; 8] = [
    Prompt { step: "Is it a subject?", when: "For each label with 10 or more notes, sent with up to 10 lines from them. After a no, it is asked again with other lines.", text: SUBJECT },
    Prompt { step: "Sort the small labels", when: "For the labels with 5 to 9 notes, 20 at a time. Sent with their counts.", text: FILE },
    Prompt { step: "Merge topics", when: "Once, with the names of all topics. Two topics with 20 or more notes are never merged.", text: MERGE },
    Prompt { step: "Does a label belong?", when: "For each further label of a topic. Sent with up to 6 lines from each side.", text: BELONGS },
    Prompt { step: "Describe a topic", when: "Once for each topic. Sent with up to 6,000 characters from its notes.", text: DESCRIBE },
    Prompt { step: "Place what is left over", when: "Once, if some labels did not belong to their topic.", text: PLACE },
    Prompt { step: "Find doubles", when: "Once, with the descriptions of all topics.", text: DOUBLES },
    Prompt { step: "Sort loose notes", when: "For the notes no topic reaches through a label, 10 at a time. Long notes are sent in parts of 600 characters.", text: SORT },
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn journal(i: usize, body: &str) -> (String, String) {
        (format!("journals/2025_{:02}_{:02}.md", i / 28 + 1, i % 28 + 1), body.to_string())
    }

    /// 20 days of games, 16 of tea, 12 of `Go`, 6 of habits, 3 of a rare label.
    fn corpus() -> Corpus {
        let mut files = Vec::new();
        for i in 0..20 {
            files.push(journal(i, &format!("- [[Games]] played level {i} tonight and liked the music a lot\n")));
        }
        for i in 20..36 {
            files.push(journal(i, &format!("- #Tea brewed batch {i} a little too long, still pleasant to drink\n")));
        }
        for i in 36..48 {
            files.push(journal(i, &format!("- [[Go/channels]] read chapter {i} about how channels are closed\n")));
        }
        for i in 48..54 {
            files.push(journal(i, "- #habit\n"));
        }
        for i in 54..57 {
            files.push(journal(i, "- [[Rare]] a label that only three notes ever used so far\n"));
        }
        Corpus::from_notes(files)
    }

    /// Answers by prompt. `file` and `belongs` can be swapped to misbehave.
    struct Script {
        file: &'static str,
        merge: &'static str,
        belongs: &'static str,
        /// `yes`, `no`, or `Label: no` for one of them.
        subject: &'static str,
        doubles: &'static str,
        sort: &'static str,
        asked: Mutex<Vec<String>>,
    }

    impl Default for Script {
        fn default() -> Self {
            Script {
                file: "",
                merge: "Games => Games\nTea => Tea",
                belongs: "yes",
                subject: "yes",
                doubles: "none",
                sort: "",
                asked: Mutex::default(),
            }
        }
    }

    impl Ask for Script {
        async fn ask(&self, system: &str, user: &str, _: u32) -> Result<String, String> {
            self.asked.lock().unwrap().push(user.to_string());
            // What the panel shows is what is asked.
            let start = &system[..20];
            assert!(PROMPTS.iter().any(|p| p.text.starts_with(start)), "not in PROMPTS: {start}");
            Ok(if system.starts_with("Each numbered") {
                self.sort.to_string()
            } else if system.starts_with("File each label") {
                self.file.to_string()
            } else if system == MERGE {
                self.merge.to_string()
            } else if system == BELONGS {
                self.belongs.to_string()
            } else if system == SUBJECT {
                match self.subject.split_once(": ") {
                    Some((label, reply)) if user.starts_with(&format!("LABEL: {label} |")) => reply.to_string(),
                    Some(_) => "yes".to_string(),
                    None => self.subject.to_string(),
                }
            } else if system == DOUBLES {
                self.doubles.to_string()
            } else if system.starts_with("Decide where") {
                String::new()
            } else {
                "ABOUT: What I noted about it.\nKIND: personal".to_string()
            })
        }
    }

    async fn page(c: &Corpus, s: &Script) -> String {
        build(c, s, &|_, _, _| {}).await.unwrap().render(c, |t| t == "Games")
    }

    #[test]
    fn labels_come_from_links_tags_and_titles_but_not_dates() {
        assert_eq!(labels_in("- [[Games/Zelda]] with #tea on [[Jan 5th, 2025]]"), ["Games/Zelda", "tea"]);
        assert_eq!(labels_in("- see issue#12 and [[2025-01-05]]"), Vec::<String>::new());
        let c = corpus();
        let names: Vec<_> = c.labels.iter().map(|l| (l.name.as_str(), l.notes.len())).collect();
        assert_eq!(names, [("Games", 20), ("Tea", 16), ("Go", 12), ("habit", 6)]);
        assert_eq!(c.labels[2].subs, ["channels"]);
    }

    #[test]
    fn inbox_and_generated_links_are_not_subjects() {
        let files = (0..5).map(|i| journal(i, "- [[SlipBox/Travel/air]] and [[SlipBox]] and [[fireSeqSearchKnowledgeBase/Games]]\n"));
        let c = Corpus::from_notes(files);
        let names: Vec<_> = c.labels.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["Travel"]);
        // Text whose first bytes aren't a character boundary must not panic.
        let files = (0..5).map(|i| journal(i, "- [[里程积分卡片整理]]\n"));
        assert_eq!(Corpus::from_notes(files).labels.len(), 1);
    }

    #[test]
    fn properties_and_queries_are_not_content() {
        let raw = "title:: x\n- a line\n  id:: 123\n- #+BEGIN_QUERY\n[[Games]]\n#+END_QUERY\n  SCHEDULED: <2025-01-01>\n- std::vec is fine\n";
        assert_eq!(content_lines(raw), ["a line", "std::vec is fine"]);
    }

    #[tokio::test]
    async fn page_has_counts_from_code_and_links_existing_pages() {
        let c = corpus();
        let p = page(&c, &Script::default()).await;
        assert!(p.starts_with("- ## Experiences and opinions\n\t- **Games**\n\t\t- What I noted about it\n"), "{p}");
        assert!(p.contains("20 notes, 20 diary days, 2025 · start from [[Games]]\n\t\t- Page: [[fireSeqSearchKnowledgeBase/Games]]"), "{p}");
        assert!(p.contains("\t- Too small, or no clear home: [[Go]] (12), [[habit]] (6)\n"), "{p}");
        assert!(!p.contains("Rare"));
        assert_eq!(p.matches("Page:").count(), 1);
    }

    #[tokio::test]
    async fn one_yes_in_two_makes_a_subject() {
        struct Unsure(Mutex<Vec<String>>);
        impl Ask for Unsure {
            async fn ask(&self, system: &str, user: &str, n: u32) -> Result<String, String> {
                if system != SUBJECT {
                    return Script::default().ask(system, user, n).await;
                }
                self.0.lock().unwrap().push(user.to_string());
                Ok(if user.contains("level 0 ") || user.contains("batch 21 ") { "no" } else { "yes" }.to_string())
            }
        }
        let (c, s) = (corpus(), Unsure(Mutex::default()));
        let p = build(&c, &s, &|_, _, _| {}).await.unwrap().render(&c, |_| false);
        assert!(p.contains("- **Games**") && p.contains("- **Tea**"), "{p}");
        // Games and Tea twice, with different notes, and Go once.
        let asked = s.0.lock().unwrap();
        assert_eq!(asked.len(), 5);
        assert!(asked[0].contains("level 0 ") && asked[1].contains("level 1 ") && !asked[1].contains("level 0 "));
    }

    #[test]
    fn long_notes_are_split_and_nothing_is_lost() {
        let line = |c: char, n: usize| c.to_string().repeat(n);
        assert_eq!(text_parts(&[]), Vec::<String>::new());
        assert_eq!(text_parts(&["Journal Template".into(), "[[Habit/WakeUp]] ✔️".into(), "买菜".into()]), ["买菜"]);
        // 400 + 300 don't fit together, 300 + 200 do; 1300 is cut, its short rest isn't left alone.
        let parts = text_parts(&[line('一', 400), line('b', 300), line('c', 200), line('d', 1230)]);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[1], format!("{} / {}", line('b', 300), line('c', 200)));
        assert_eq!(parts[2..], [line('d', 600), format!("{} / {}", line('d', 600), line('d', 30))]);
    }

    #[tokio::test]
    async fn a_topic_at_the_end_of_a_long_note_is_found() {
        struct Reader;
        impl Ask for Reader {
            async fn ask(&self, system: &str, user: &str, n: u32) -> Result<String, String> {
                if !system.starts_with("Each numbered") {
                    return Script::default().ask(system, user, n).await;
                }
                let topic = |t: &str| if t.contains("kettle") { "Tea" } else if t.contains("boss") { "Games" } else { "None" };
                Ok(user.split("\n\n").enumerate().map(|(i, t)| format!("{} => {}\n", i + 1, topic(t))).collect())
            }
        }
        let long = format!("- the last boss is hard\n- {}\n- a new kettle\n- {}\n", "x".repeat(590), "y".repeat(590));
        let mut files: Vec<_> = (0..20).map(|i| journal(i, &format!("- [[Games]] played level {i} tonight and liked it\n"))).collect();
        files.extend((20..36).map(|i| journal(i, &format!("- #Tea brewed batch {i} a little too long again\n"))));
        files.push(journal(40, &long));
        let c = Corpus::from_notes(files);
        let p = build(&c, &Reader, &|_, _, _| {}).await.unwrap().render(&c, |_| false);
        assert_eq!(p.matches(&format!("- 1 loose note\n\t\t  collapsed:: true\n\t\t\t- [[{}]]\n", c.notes[36].title)).count(), 2, "{p}");
    }

    #[tokio::test]
    async fn loose_notes_can_bring_a_small_topic_onto_the_page() {
        struct Reader;
        impl Ask for Reader {
            async fn ask(&self, system: &str, user: &str, n: u32) -> Result<String, String> {
                if !system.starts_with("Each numbered") {
                    return Script { merge: "", ..Script::default() }.ask(system, user, n).await;
                }
                assert!(system.contains("- Health: "), "{system}");
                Ok(user.split("\n\n").enumerate().map(|(i, t)| format!("{} => {}\n", i + 1, if t.contains("dentist") { "Health" } else { "None" })).collect())
            }
        }
        // 20 notes about games, 10 with the label Health, and some that only talk about it.
        let page = |talking: usize| async move {
            let mut files: Vec<_> = (0..20).map(|i| journal(i, &format!("- [[Games]] played level {i} tonight and liked it\n"))).collect();
            files.extend((20..30).map(|i| journal(i, &format!("- [[Health]] saw the dentist about tooth {i}, it went well\n"))));
            files.extend((30..30 + talking).map(|i| journal(i, &format!("- called the dentist again about the bill of day {i}\n"))));
            let c = Corpus::from_notes(files);
            build(&c, &Reader, &|_, _, _| {}).await.unwrap().render(&c, |_| false)
        };
        let p = page(5).await;
        assert!(p.contains("\t- **Health**\n") && p.contains("\t\t- 10 notes, ") && p.contains("\t\t- 5 loose notes\n"), "{p}");
        assert!(!p.contains("Not used yet"), "{p}");
        // Too few: the topic is only named, and its notes are listed as the rest.
        let p = page(4).await;
        assert!(!p.contains("**Health**") && p.contains("[[Health]] (10)"), "{p}");
        assert!(p.contains("\t- Loose notes that fit no listed topic: 14\n"), "{p}");
    }

    #[test]
    fn macros_are_not_shown_to_the_model_but_their_links_count() {
        let files = (0..5).map(|i| journal(i, "- {{embed [[Tea]]}}\n- see {{zotero-imported-file ABC, \"x.pdf\"}} and [[Tea]] for the whole story\n"));
        let c = Corpus::from_notes(files);
        assert_eq!((c.labels[0].name.as_str(), c.labels[0].notes.len()), ("Tea", 5));
        assert_eq!(c.notes[0].parts, ["see  and [[Tea]] for the whole story"]);
        assert!(c.labels[0].excerpts.iter().all(|e| !e.1.contains("{{")));
    }

    #[test]
    fn numbered_replies_are_read_in_all_their_forms() {
        let topics = |s: &str| s.split('|').map(str::to_string).collect::<Vec<_>>();
        let reply = "Here you go:\n1 => Tea; Games\n**2.** (Jan 5th, 2025) => Tea\n- 3. Go; `Tea`.\n4: None\n\nTea; Games";
        assert_eq!(numbered(reply), [(1, topics("tea|games")), (2, topics("tea")), (3, topics("go|tea")), (4, topics("none"))]);
    }

    #[tokio::test]
    async fn notes_without_a_label_are_sorted_by_their_text() {
        // The three `Rare` days and the twelve about `Go`; habit days have no text.
        let c = corpus();
        let s = Script { sort: "1. (Jan 5th) => Tea; Games\n- 2 => none\n3 => Astronomy\n99 => Tea\n0 => Tea\nx => Tea", ..Default::default() };
        let list = build(&c, &s, &|_, _, _| {}).await.unwrap();
        let p = list.render(&c, |_| false);
        let title = |i: usize| c.notes[i].title.clone();
        // Note 1 of both batches and of the second round, the newest day first.
        let links = format!("[[{}]] [[{}]] [[{}]]", title(46), title(39), title(36));
        let expected = format!("\t\t- 3 loose notes\n\t\t  collapsed:: true\n\t\t\t- {links}\n");
        assert_eq!(p.matches(&expected).count(), 2, "{p}");
        assert_eq!(title(36), "Feb 9th, 2025");
        assert!(p.contains("\t- Loose notes that fit no listed topic: 12\n\t  collapsed:: true\n") && !p.contains("Astronomy"), "{p}");
        assert_eq!(list.reach(&c), (39, 51));
        // Two batches, then one with the 9 notes that got no answer.
        let asked = s.asked.lock().unwrap().iter().filter(|u| u.starts_with("1. (")).count();
        assert_eq!(asked, 3);
    }

    #[tokio::test]
    async fn small_labels_join_a_topic_or_the_bookkeeping() {
        let c = corpus();
        let s = Script { file: "habit | 6 notes => Tea", ..Default::default() };
        assert!(page(&c, &s).await.contains("22 notes, 22 diary days, 2025 · start from [[Tea]] [[habit]]"));
        // A clear "no" is bookkeeping; one from only a few notes is sorted again.
        let s = Script { subject: "Go: no", file: "Go => Tea\nhabit => None", ..Default::default() };
        let p = page(&c, &s).await;
        assert!(p.contains("28 notes, 28 diary days, 2025 · start from [[Tea]] [[Go]]"), "{p}");
        let s = Script { file: "- `habit` => Bookkeeping", ..Default::default() };
        assert!(page(&c, &s).await.contains("\t- Ignored as bookkeeping: habit\n"));
    }

    #[tokio::test]
    async fn no_label_vanishes_whatever_the_model_says() {
        let c = corpus();
        for s in [
            Script { file: "nonsense", merge: "Games => Tea\nTea => Games", ..Default::default() },
            Script { file: "habit => Tea", merge: "", belongs: "no", ..Default::default() },
            Script { merge: "Games => Tea\nGo => Tea", belongs: "no", ..Default::default() },
            Script { doubles: "Games + Tea", ..Default::default() },
            Script { doubles: "Games + Tea\nTea + Games\nX + Y", belongs: "no", ..Default::default() },
        ] {
            let p = page(&c, &s).await;
            for l in &c.labels {
                assert!(p.contains(&l.name), "{} is missing from:\n{p}", l.name);
            }
        }
    }

    #[tokio::test]
    async fn big_topics_are_never_merged_and_small_ones_join_the_big() {
        let day = |i: usize, l: &str| journal(i, &format!("- [[{l}]] something long enough to be an excerpt, day {i}\n"));
        let files = (0..25).map(|i| day(i, "Games")).chain((25..45).map(|i| day(i, "Poker"))).chain((45..57).map(|i| day(i, "Chess")));
        let c = Corpus::from_notes(files);
        let s = Script { merge: "Poker => Games\nGames => Chess", ..Default::default() };
        let p = page(&c, &s).await;
        assert!(p.contains("37 notes, 37 diary days, 2025 · start from [[Games]] [[Chess]]"), "{p}");
        assert!(p.contains("- **Poker**") && !p.contains("- **Chess**"), "{p}");
    }

    #[tokio::test]
    async fn invented_names_do_not_reach_the_page() {
        let c = corpus();
        let s = Script {
            file: "habit => Space travel\nGhost => Tea",
            merge: "Games => Hobbies\nHobbies => Astronomy\nGo => Tea",
            doubles: "Games + Ghost",
            ..Default::default()
        };
        let p = page(&c, &s).await;
        assert!(p.contains("\t- **Games**\n") && p.contains("[[Tea]] [[Go]]"), "{p}");
        for name in ["Hobbies", "Space travel", "Ghost", "Astronomy"] {
            assert!(!p.contains(name), "{name} in:\n{p}");
        }
    }

    #[tokio::test]
    async fn too_few_notes_is_an_error_not_an_empty_page() {
        let c = Corpus::from_notes([journal(0, "- [[Games]] once\n")]);
        assert!(build(&c, &Script::default(), &|_, _, _| {}).await.is_err());
        let s = Script { subject: "no", ..Default::default() };
        assert!(build(&corpus(), &s, &|_, _, _| {}).await.is_err());
    }
}
