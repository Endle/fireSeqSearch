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

use super::memory::{text_key, KnownTopic, LeftLabel, Memory};
use super::obsidian;
use super::own::Own;
use crate::indexer::pipeline::{walk_notebook_at, KB_NAMESPACE};
use crate::note_intake::{strip_macros, NotebookSoftware};
use crate::post_query::logseq_uri::parse_date_from_str;
use crate::word_search::{has_word, place_of};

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
/// Of what the user filed below a topic, the panel shows what has this many notes.
pub(super) const SUB_TOPIC_MIN_NOTES: usize = 5;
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
/// Days that have a label are read in smaller parts: what is left of them is a mix of
/// short lines, and a lone to-do is easily passed over in a long text.
const DAY_CHARS: usize = 300;
const MAX_TOPICS_PER_PART: usize = 4;
/// How often the model is asked if a label is a subject; the majority counts.
/// One answer tips over with small changes in the notes.
const VOTES: usize = 5;
/// Labels shown at once; the others are folded away under them.
const LABELS_SHOWN: usize = 4;
/// Passages that describe a topic of the user.
const SAMPLED: usize = 20;
/// An inbox rather than a subject: `SlipBox/Travel` counts as `Travel`.
const INBOX: &str = "slipbox";
/// Tick marks, quick notes and to-do lists, whatever the model says. A label like
/// these as a topic would also keep its notes from being sorted by their text.
const ALWAYS_BOOKKEEPING: [&str; 3] = ["gtd", "habit", "quick capture"];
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

/// A line of a note, with what the model may see of it.
struct Line {
    depth: usize,
    words: String,
    /// The labels on it in lowercase, each as `travel`, `travel/cruise` and so on down.
    labels: Vec<String>,
}

struct Note {
    rel_path: String,
    /// Year of a diary day; `None` for a page.
    year: Option<String>,
    /// What a `[[link]]` to this note says.
    title: String,
    /// Somebody else's text, see `is_clipped`.
    clipped: bool,
    /// A page that is kept like a diary, see `is_log`.
    log: bool,
    lines: Vec<Line>,
    /// Its text without what every day has, in parts of about `SORT_CHARS`.
    parts: Vec<String>,
}

/// What the user filed below a topic, such as `Travel/Cruise`.
pub(super) struct SubTopic {
    /// Without the name of the topic: `Cruise`.
    pub name: String,
    /// In lowercase, as in `Line`.
    path: String,
    /// `Travel/Cruise/HAL` counts here too.
    pub notes: BTreeSet<usize>,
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
    pub(super) obsidian: bool,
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

/// `Travel/Cruise` → `("Travel", Some("Cruise"))`. `None` if it can't be a subject.
fn split_label(label: &str) -> Option<(&str, Option<&str>)> {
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
        return None;
    }
    Some((root, sub))
}

/// `Travel/Cruise/HAL` → `travel`, `travel/cruise`, `travel/cruise/hal`.
fn paths(label: &str) -> Vec<String> {
    let Some((root, sub)) = split_label(label) else { return Vec::new() };
    let mut all = vec![root.to_lowercase()];
    for part in sub.into_iter().flat_map(|s| s.split('/')).map(str::trim).filter(|p| !p.is_empty()) {
        all.push(format!("{}/{}", all[all.len() - 1], part.to_lowercase()));
    }
    all
}

/// What is left of a line without its links and tags.
fn without_labels(line: &str) -> String {
    lazy_static! {
        static ref LINK: Regex = Regex::new(r"\[\[[^\[\]]*\]\]|#\S+").unwrap();
    }
    LINK.replace_all(line, "").trim().to_string()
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
fn content_lines(raw: &str, obsidian: bool) -> Vec<(usize, String)> {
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
        .map(|l| {
            let indent = l.len() - l.trim_start().len();
            let depth = if obsidian { obsidian::depth(l, indent) } else { indent };
            (depth, WS.replace_all(l, " ").trim_matches([' ', '-']).to_string())
        })
        .collect()
}

/// The user's words, as the model gets to see them: a few lines joined into one
/// for each part.
fn text_parts(lines: &[String], max_chars: usize) -> Vec<String> {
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
        for piece in chars.chunks(max_chars) {
            let text: String = piece.iter().collect();
            match parts.last_mut() {
                // A short rest says nothing by itself, so one may go over the size.
                Some(last) if size + piece.len() <= max_chars || (size <= max_chars && piece.len() < SORT_MIN_CHARS) => {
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

/// The line numbers with one of these labels, and what is nested under them.
fn labelled(lines: &[Line], names: &HashSet<String>) -> BTreeSet<usize> {
    with_nested(lines, |line| line.labels.iter().any(|l| names.contains(l)))
}

/// Whether a line is about a topic of the user because of this word. One like `travel/cruise`
/// is a label, which a link can have without its text showing it. Both in lowercase.
fn is_about(text: &str, labels: &[String], word: &str) -> bool {
    has_word(text, word) || word.contains('/') && labels.iter().any(|l| l == word)
}

fn with_nested(lines: &[Line], wanted: impl Fn(&Line) -> bool) -> BTreeSet<usize> {
    let mut found = BTreeSet::new();
    for (i, line) in lines.iter().enumerate() {
        if wanted(line) {
            let nested = (i + 1..lines.len()).take_while(|&k| lines[k].depth > line.depth);
            found.extend(nested.chain([i]));
        }
    }
    found
}

/// Whether a page is an article or a paper by someone else. Web clippers put the address
/// on top of the file, and Zotero gives a page a title like `@GhostCell`.
fn is_clipped(title: &str, raw: &str) -> bool {
    let address = |l: &str| (l.starts_with("source:") || l.starts_with("url:")) && l.contains("http");
    let mut lines = raw.lines(); // also those that end in `\r\n`
    title.starts_with('@') || (lines.next() == Some("---") && lines.take_while(|l| *l != "---").any(address))
}

/// Whether a page lists things by date, such as trips or applications: a quarter of its
/// top bullets, and at least four, link to a day.
fn is_log(raw: &str) -> bool {
    lazy_static! {
        static ref LINK: Regex = Regex::new(r"\[\[([^\[\]]+)\]\]").unwrap();
    }
    let dated = |l: &&str| LINK.captures_iter(l).any(|c| is_date(&c[1]));
    let top: Vec<&str> = raw.lines().filter(|l| l.starts_with("- ") && l.chars().count() > 6).collect();
    let days = top.iter().filter(|l| dated(l)).count();
    days >= 4 && days * 4 >= top.len()
}

/// The same lines as text. A label that stands alone belongs to the line above it, or
/// else heads the next few, so those come along.
fn around_labels(lines: &[Line], names: &HashSet<String>, obsidian: bool) -> Vec<String> {
    let bare = |line: &Line| without_labels(&line.words).chars().count() < 4 && line.labels.iter().any(|l| names.contains(l));
    around(lines, labelled(lines, names), bare, obsidian)
}

/// The lines to `take` as text, with those they can't be understood without. `bare` are lines
/// with a label or a word and nothing else.
fn around(lines: &[Line], mut take: BTreeSet<usize>, bare: impl Fn(&Line) -> bool, obsidian: bool) -> Vec<String> {
    for i in take.clone() {
        let line = &lines[i];
        if obsidian {
            // Include the containing heading, never an unrelated sibling section.
            if let Some(parent) = (0..i).rev().find(|&k| lines[k].depth <= 6 && lines[k].depth < line.depth) {
                take.insert(parent);
            }
            continue;
        }
        if !bare(line) || lines.get(i + 1).is_some_and(|next| next.depth > line.depth) {
            continue;
        }
        match (0..i).rev().find(|&k| lines[k].depth < line.depth) {
            Some(parent) => take.extend([parent]),
            None => take.extend((i + 1..lines.len()).take(3)),
        }
    }
    let mut parts = Vec::new();
    let mut words = Vec::new();
    let mut body = false;
    let mut heading = 0;
    for i in take {
        let line = &lines[i];
        // Keep a labelled heading's descendants with it. A separate matching
        // section gets its own passage, even when both fit the character cap.
        if obsidian && line.depth <= heading && body {
            parts.extend(text_parts(&words, SORT_CHARS));
            words.clear();
            body = false;
        }
        if !body && line.depth <= 6 {
            heading = line.depth;
        }
        if !line.words.is_empty() {
            words.push(line.words.clone());
            body |= line.depth > 6;
        }
    }
    parts.extend(text_parts(&words, SORT_CHARS));
    parts
}

impl Corpus {
    /// Reads every note (blocking). Generated pages are skipped by the walker.
    pub fn read(notebook: &Path, software: &NotebookSoftware) -> Result<Corpus, String> {
        let mut files = walk_notebook_at(notebook, software).map_err(|e| e.to_string())?;
        files.sort();
        let vault = (*software == NotebookSoftware::Obsidian).then(|| {
            obsidian::Vault::new(notebook, files.iter().map(|(rel, _, _)| rel.replace('\\', "/")))
        });
        let read = files.into_iter().filter_map(|(rel, _, path)| {
            // One unreadable or non-UTF-8 note must not stop the whole page.
            let raw = std::fs::read(&path).ok()?;
            // Windows separates with `\`; everything below expects `/`.
            Some((rel.replace('\\', "/"), String::from_utf8_lossy(&raw).into_owned()))
        });
        if let Some(mut vault) = vault {
            let notes: Vec<_> = read.collect();
            for (path, raw) in &notes {
                vault.index_blocks(path, raw);
            }
            Ok(Corpus::collect(notes, Some(&vault)))
        } else {
            Ok(Corpus::collect(read, None))
        }
    }

    #[cfg(test)]
    pub(super) fn from_notes(files: impl IntoIterator<Item = (String, String)>) -> Corpus {
        Self::collect(files, None)
    }

    fn collect(files: impl IntoIterator<Item = (String, String)>, vault: Option<&obsidian::Vault>) -> Corpus {
        let mut notes = Vec::new();
        let mut found: BTreeMap<String, RawLabel> = BTreeMap::new();
        for (rel_path, raw) in files {
            let id = notes.len();
            let path = rel_path.strip_suffix(".md").unwrap_or(&rel_path);
            let stem = path.rsplit('/').next().unwrap();
            let (title, day) = if let Some(vault) = vault {
                if vault.template(&rel_path) {
                    continue;
                }
                (path.to_string(), obsidian::day(stem).then_some(stem))
            } else {
                let day = rel_path.strip_prefix("journals/");
                let title = match day.and_then(|_| parse_date_from_str(stem)) {
                    Some(date) => date.to_string(),
                    None => urlencoding::decode(stem).map(|s| s.into_owned()).unwrap_or_else(|_| stem.to_string()).replace("___", "/"),
                };
                (title, day)
            };
            let year = day.and_then(|d| d.get(..4)).filter(|y| y.bytes().all(|b| b.is_ascii_digit())).map(str::to_string);
            let is_page = day.is_none();
            let clipped = is_page && is_clipped(if vault.is_some() { stem } else { &title }, &raw);
            let raw = match vault {
                Some(v) => v.normalize(&raw),
                None => raw,
            };
            // `labels_in` still gets to see the `[[links]]` inside of macros.
            let mut lines = content_lines(&raw, vault.is_some());
            let words: Vec<String> = lines.iter_mut().map(|(_, l)| {
                if vault.is_some() { obsidian::display(l) } else { strip_macros(l).trim_matches([' ', '-']).to_string() }
            }).collect();

            let mut add = |label: &str, text: &str| {
                let Some((root, sub)) = split_label(label) else { return };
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
            for (i, (depth, line)) in lines.iter().enumerate() {
                let labels = labels_in(line);
                if labels.is_empty() {
                    continue;
                }
                // Often the label is a heading, and the words are nested under it.
                let mut text = words[i].clone();
                if without_labels(&text).chars().count() < 25 {
                    let nested = (i + 1..lines.len()).take_while(|&k| lines[k].0 > *depth);
                    for k in nested.take(8).filter(|&k| !words[k].is_empty()) {
                        text += " / ";
                        text += &words[k];
                    }
                }
                for label in labels {
                    add(&label, &text);
                }
            }
            let parts = text_parts(&words, SORT_CHARS);
            let log = is_page && (is_log(&raw) || (vault.is_some() && obsidian::dated_list(&lines)));
            let lines = lines
                .iter()
                .zip(words)
                .map(|((depth, line), words)| Line { depth: *depth, words, labels: labels_in(line).iter().flat_map(|l| paths(l)).collect() })
                .collect();
            notes.push(Note { rel_path, year, title, clipped, log, lines, parts });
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
        Corpus { notes, labels, obsidian: vault.is_some() }
    }

    /// Whether the user filed this page under the topic: `Pet/food` under `Pet`. For a topic
    /// of the user, a part of the title is its name or one of its words: `Games/Dota2`.
    fn is_own_page(&self, t: &Topic, n: usize) -> bool {
        let note = &self.notes[n];
        let Some((root, _)) = split_label(&note.title).filter(|_| note.year.is_none()) else { return false };
        let named = |part: &str| part == t.name.to_lowercase() || t.words.iter().any(|w| *w == part);
        let under = || paths(&note.title).iter().any(|p| t.words.contains(p));
        if t.is_mine() && (note.title.to_lowercase().split('/').any(|part| named(part.trim())) || under()) {
            return true;
        }
        t.labels.iter().any(|&l| self.labels[l].name.to_lowercase() == root.to_lowercase())
    }

    /// The pages the user filed under the topic.
    pub(super) fn own_pages(&self, t: &Topic) -> BTreeSet<usize> {
        self.all_notes(t).into_iter().filter(|&n| self.is_own_page(t, n)).collect()
    }

    /// The notes that have each of these words, in their text or the title of a page.
    pub(super) fn with_words(&self, words: &[String]) -> Vec<BTreeSet<usize>> {
        let words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let mut found = vec![BTreeSet::new(); words.len()];
        self.each_text(|n, text, labels| {
            let low = text.to_lowercase();
            for (word, notes) in words.iter().zip(&mut found) {
                if !notes.contains(&n) && is_about(&low, labels, word) {
                    notes.insert(n);
                }
            }
        });
        found
    }

    /// How the notes mostly write this, as `Dota2` for "dota2". `None` if it is in none.
    pub(super) fn spelled(&self, text: &str) -> Option<String> {
        let wanted = text.to_lowercase();
        let mut found = BTreeMap::new();
        self.each_text(|_, text, _| {
            let low = text.to_lowercase();
            let Some(at) = place_of(&low, &wanted).filter(|_| low.len() == text.len()) else { return };
            if let Some(as_written) = text.get(at..at + wanted.len()) {
                *found.entry(as_written.to_string()).or_default() += 1;
            }
        });
        most_used(found).into_iter().next()
    }

    /// Every line of every note and the titles of pages, with their labels.
    fn each_text<'a>(&'a self, mut f: impl FnMut(usize, &'a str, &[String])) {
        for (n, note) in self.notes.iter().enumerate() {
            if note.year.is_none() {
                f(n, &note.title, &paths(&note.title));
            }
            note.lines.iter().for_each(|l| f(n, &l.words, &l.labels));
        }
    }

    /// What the notes say that have one of the words: the lines with it and what is nested
    /// under them, or all of a page with one in its title.
    fn by_words(&self, words: &[String]) -> BTreeMap<usize, Vec<String>> {
        let has = |text: &str, labels: &[String]| {
            let low = text.to_lowercase();
            words.iter().any(|w| is_about(&low, labels, w))
        };
        let longest = words.iter().filter(|w| !w.contains('/')).map(|w| w.chars().count()).max().unwrap_or_default();
        let bare = |l: &Line| without_labels(&l.words).chars().count() < longest + 4 && has(&l.words, &l.labels);
        let mut found = BTreeMap::new();
        for (n, note) in self.notes.iter().enumerate() {
            if note.year.is_none() && has(&note.title, &paths(&note.title)) {
                found.insert(n, self.own_passages(note));
                continue;
            }
            let take = with_nested(&note.lines, |l| has(&l.words, &l.labels));
            if !take.is_empty() {
                found.insert(n, around(&note.lines, take, bare, self.obsidian));
            }
        }
        found
    }

    /// Adds the topics that the user defined. One that there is already, as the model found it
    /// too, gets the notes it doesn't have. No other topic loses a note to them.
    pub(super) fn add_own(&self, topics: &mut Vec<Topic>, own: &[Own], memory: &Memory) {
        for o in own {
            let words: Vec<String> = o.words.iter().map(|w| w.to_lowercase()).collect();
            let found = self.by_words(&words);
            if let Some(t) = position(topics, &o.name) {
                let labelled = self.notes_of(&topics[t].labels);
                for (n, texts) in found.into_iter().filter(|(n, _)| !labelled.contains(n)) {
                    topics[t].by_text.entry(n).or_insert(texts);
                }
                topics[t].words = words;
            } else {
                let about = memory.pages.get(&o.name).filter(|p| p.words == words).map_or(String::new(), |p| p.about.clone());
                let (labels, by_text) = (Vec::new(), found);
                topics.push(Topic { name: o.name.clone(), about, kind: Kind::Personal, labels, by_text, words, described_at: 0 });
            }
        }
    }

    /// The topic that has most of the notes of this one, if that is at least half of them:
    /// `Games` for `Dota2`.
    pub(super) fn parent<'a>(&self, t: &Topic, topics: impl Iterator<Item = &'a Topic>) -> Option<&'a Topic> {
        let notes = self.all_notes(t);
        let shared = |p: &Topic| self.all_notes(p).intersection(&notes).count();
        let best = topics.filter(|p| !p.is_mine()).map(|p| (shared(p), p)).max_by_key(|(n, _)| *n)?;
        (2 * best.0 >= notes.len()).then_some(best.1)
    }

    /// The labels of a topic in lowercase, as they are in `Line`.
    fn lowercase_labels(&self, t: &Topic) -> HashSet<String> {
        self.label_names(t).map(str::to_lowercase).collect()
    }

    /// What the notes of a topic say about it, as `(note, text)`: all of the pages
    /// the user filed there, the lines around a label in other notes, and the texts
    /// that were sorted into it.
    pub(super) fn passages(&self, t: &Topic) -> Vec<(usize, String)> {
        let names = self.lowercase_labels(t);
        let mut found = Vec::new();
        for n in self.all_notes(t) {
            let note = &self.notes[n];
            let texts = if self.is_own_page(t, n) {
                self.own_passages(note)
            } else if let Some(texts) = t.by_text.get(&n) {
                texts.clone()
            } else {
                around_labels(&note.lines, &names, self.obsidian)
            };
            found.extend(texts.into_iter().map(|text| (n, text)));
        }
        found
    }

    /// Give each Markdown section its own entry budget. Keep the original
    /// packing for sorting loose notes, whose answers are keyed by text.
    fn own_passages(&self, note: &Note) -> Vec<String> {
        if !self.obsidian {
            return note.parts.clone();
        }
        note.lines.chunk_by(|_, next| next.depth > 6).flat_map(|section| {
            // The model has three entries per passage. A heading and the first
            // two dates can use them all before the latest result is reached.
            let mut words = Vec::new();
            let mut parts = Vec::new();
            let mut dates = 0;
            for line in section {
                if obsidian::dated_row(&line.words) {
                    if dates == 2 {
                        parts.extend(text_parts(&words, SORT_CHARS));
                        words.clear();
                        dates = 0;
                    }
                    dates += 1;
                }
                words.push(line.words.clone());
            }
            parts.extend(text_parts(&words, SORT_CHARS));
            parts
        }).collect()
    }

    /// The sub-topics with at least `SUB_TOPIC_MIN_NOTES` notes, biggest first.
    pub(super) fn sub_topics(&self, t: &Topic) -> Vec<SubTopic> {
        let roots = self.lowercase_labels(t);
        let mut found: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        for n in self.notes_of(&t.labels) {
            let note = &self.notes[n];
            let title = if note.year.is_none() { paths(&note.title) } else { Vec::new() };
            for path in note.lines.iter().flat_map(|l| &l.labels).chain(&title) {
                // A folder index such as Coffee/Coffee belongs to the parent.
                if path.split_once('/').is_some_and(|(root, sub)| roots.contains(root) && !(self.obsidian && root == sub)) {
                    found.entry(path.clone()).or_default().insert(n);
                }
            }
        }
        let mut subs: Vec<SubTopic> = found
            .into_iter()
            .filter(|(_, notes)| notes.len() >= SUB_TOPIC_MIN_NOTES)
            .map(|(path, notes)| SubTopic { name: self.sub_name(t, &path), path, notes })
            .collect();
        subs.sort_by(|a, b| b.notes.len().cmp(&a.notes.len()).then_with(|| a.name.cmp(&b.name)));
        subs
    }

    /// The path as the user writes it, without the name of the topic.
    fn sub_name(&self, t: &Topic, path: &str) -> String {
        let (root, sub) = path.split_once('/').unwrap_or((path, ""));
        let depth = sub.split('/').count();
        let start = |s: &String| s.split('/').map(str::trim).filter(|p| !p.is_empty()).take(depth).collect::<Vec<_>>().join("/");
        let label = t.labels.iter().map(|&l| &self.labels[l]).find(|l| l.name.to_lowercase() == root);
        let spelled = label.and_then(|l| l.subs.iter().map(start).find(|s| s.to_lowercase() == sub));
        let spelled = spelled.unwrap_or_else(|| sub.to_string());
        match label {
            Some(l) if root != t.name.to_lowercase() => format!("{}/{spelled}", l.name),
            _ => spelled,
        }
    }

    /// The label of a sub-topic, as the user writes it: what a page of its own is found by.
    pub(super) fn sub_label(&self, t: &Topic, s: &SubTopic) -> String {
        if s.name.to_lowercase() == s.path { s.name.clone() } else { format!("{}/{}", t.name, s.name) }
    }

    /// Like `passages`, for a sub-topic.
    pub(super) fn sub_passages(&self, s: &SubTopic) -> Vec<(usize, String)> {
        let names = HashSet::from([s.path.clone()]);
        let texts = |&n: &usize| {
            let lines = &self.notes[n].lines;
            let texts = if self.is_under(n, s) { self.own_passages(&self.notes[n]) } else { around_labels(lines, &names, self.obsidian) };
            texts.into_iter().map(move |text| (n, text))
        };
        s.notes.iter().flat_map(texts).collect()
    }

    /// Whether it is a page of the sub-topic: `Travel/Cruise` itself, or below it.
    pub(super) fn is_under(&self, n: usize, s: &SubTopic) -> bool {
        self.notes[n].year.is_none() && paths(&self.notes[n].title).contains(&s.path)
    }

    pub(super) fn label_names<'a>(&'a self, t: &'a Topic) -> impl Iterator<Item = &'a str> {
        t.labels.iter().map(|&l| self.labels[l].name.as_str())
    }

    pub(super) fn is_clipped(&self, n: usize) -> bool {
        self.notes[n].clipped
    }

    pub(super) fn is_log(&self, n: usize) -> bool {
        self.notes[n].log
    }

    pub(super) fn is_day(&self, n: usize) -> bool {
        self.notes[n].year.is_some()
    }

    /// The title without the website an article was clipped from: "Why … - 知乎" is not
    /// about that website, but was filed with the notes about it.
    pub(super) fn subject(&self, n: usize) -> &str {
        let title = self.title(n);
        match title.rsplit_once(" - ") {
            Some((subject, site)) if self.is_clipped(n) && site.chars().count() <= 20 => subject,
            _ => title,
        }
    }

    pub(super) fn title(&self, n: usize) -> &str {
        &self.notes[n].title
    }

    pub(super) fn rel_path(&self, n: usize) -> &str {
        &self.notes[n].rel_path
    }

    /// Sorts the newest diary day first, and pages last.
    pub(super) fn age(&self, notes: &BTreeSet<usize>) -> std::cmp::Reverse<Option<usize>> {
        std::cmp::Reverse(notes.iter().copied().filter(|&n| self.notes[n].year.is_some()).max())
    }

    fn notes_of(&self, labels: &[usize]) -> BTreeSet<usize> {
        labels.iter().flat_map(|&l| self.labels[l].notes.iter().copied()).collect()
    }

    fn count(&self, labels: &[usize]) -> usize {
        self.notes_of(labels).len()
    }

    /// The notes a topic leads to: through its labels, and by their text.
    pub(super) fn all_notes(&self, t: &Topic) -> BTreeSet<usize> {
        self.notes_of(&t.labels).into_iter().chain(t.by_text.keys().copied()).collect()
    }

    /// Big enough for a section of its own on the page.
    pub(super) fn is_listed(&self, t: &Topic) -> bool {
        !t.words.is_empty() || self.all_notes(t).len() >= PAGE_MIN_NOTES
    }

    /// A folder alone isn't a link target in Obsidian. Prefer its index note,
    /// then an actual note in it. A tag may have no corresponding file.
    fn label_link(&self, name: &str) -> String {
        if !self.obsidian {
            return format!("[[{name}]]");
        }
        let index = format!("{name}/{name}");
        let folder = format!("{name}/");
        let titles = self.notes.iter().map(|n| &n.title);
        let target = titles.clone().find(|t| **t == index || *t == name)
            .or_else(|| titles.clone().find(|t| t.starts_with(&folder)));
        match target {
            Some(t) if t == name => format!("[[{name}]]"),
            Some(t) => format!("[[{t}|{name}]]"),
            None => name.to_string(),
        }
    }

    /// `[[links]]` to notes, diary days first and the newest of them on top.
    pub(super) fn links(&self, notes: &BTreeSet<usize>) -> String {
        let (days, pages): (Vec<usize>, Vec<usize>) = notes.iter().partition(|&&n| self.notes[n].year.is_some());
        let link = |n: usize| format!("[[{}]]", self.notes[n].title);
        days.into_iter().rev().chain(pages).map(link).collect::<Vec<_>>().join(" ")
    }

    /// The topics in `memory` whose labels are still in use, without the notes that
    /// are there by their text.
    fn known_topics(&self, memory: &Memory) -> Vec<Topic> {
        let at: HashMap<String, usize> =
            self.labels.iter().enumerate().map(|(i, l)| (l.name.to_lowercase(), i)).collect();
        let mut topics: Vec<Topic> = Vec::new();
        for k in &memory.topics {
            let labels: Vec<usize> = k
                .labels
                .iter()
                .filter_map(|l| at.get(&l.to_lowercase()).copied())
                .filter(|&l| !keeps_order(&self.labels[l].name))
                .collect();
            if !labels.is_empty() {
                topics.push(Topic {
                    name: k.name.clone(),
                    about: k.about.clone(),
                    kind: k.kind,
                    labels,
                    by_text: BTreeMap::new(),
                    words: Vec::new(),
                    described_at: k.described_at,
                });
            }
        }
        topics
    }

    fn reached(&self, topics: &[Topic]) -> BTreeSet<usize> {
        topics.iter().filter(|t| self.is_listed(t)).flat_map(|t| self.all_notes(t)).collect()
    }

    /// Which texts are sorted into which topics, see `Builder::sort_by_text`.
    fn unsorted(&self, topics: &[Topic]) -> Unsorted {
        let open = (0..topics.len()).filter(|&t| self.count(&topics[t].labels) >= OWN_TOPIC_MIN_NOTES).collect();
        let enough = |parts: &[String]| parts.iter().map(|p| p.chars().count()).sum::<usize>() >= SORT_MIN_CHARS;
        let by_label = self.reached(topics);
        let listed_labels: HashSet<String> =
            topics.iter().filter(|t| self.is_listed(t)).flat_map(|t| self.lowercase_labels(t)).collect();
        let (mut loose, mut loose_texts, mut day_texts) = (BTreeSet::new(), Vec::new(), Vec::new());
        for (n, note) in self.notes.iter().enumerate() {
            if !by_label.contains(&n) {
                if enough(&note.parts) {
                    loose.insert(n);
                    loose_texts.extend(note.parts.iter().map(|p| (n, p.clone())));
                }
            } else if note.year.is_some() {
                let under_label = labelled(&note.lines, &listed_labels);
                let rest = note.lines.iter().enumerate().filter(|(i, l)| !under_label.contains(i) && !l.words.is_empty());
                let rest = text_parts(&rest.map(|(_, l)| l.words.clone()).collect::<Vec<_>>(), DAY_CHARS);
                if enough(&rest) {
                    day_texts.extend(rest.into_iter().map(|p| (n, p)));
                }
            }
        }
        Unsorted { open, loose, loose_texts, day_texts }
    }

    /// Adds the notes to those of the `open` topics that `memory` has their texts under.
    fn place<'a>(
        &self,
        topics: &mut [Topic],
        open: &[usize],
        texts: impl Iterator<Item = &'a (usize, String)>,
        memory: &Memory,
    ) {
        for (n, text) in texts {
            let Some(sorted) = memory.texts.get(&text_key(&self.notes[*n].title, text)) else { continue };
            for &t in open {
                let topic = &mut topics[t];
                if sorted.topics.contains(&topic.name) && !topic.labels.iter().any(|&l| self.labels[l].notes.contains(n)) {
                    topic.by_text.entry(*n).or_default().push(text.clone());
                }
            }
        }
    }

    /// The topics as they are remembered, with the notes they have now. Nothing is
    /// asked: new labels and new texts without a label are missing until the next run.
    pub(super) fn recall(&self, memory: &Memory) -> Vec<Topic> {
        let mut topics = self.known_topics(memory);
        let texts = self.unsorted(&topics);
        self.place(&mut topics, &texts.open, texts.loose_texts.iter().chain(&texts.day_texts), memory);
        topics
    }

    /// The day of a diary note as `2026-12-31`. `None` for a page.
    pub(super) fn date(&self, n: usize) -> Option<String> {
        let note = &self.notes[n];
        note.year.as_ref()?;
        Some(note.rel_path.rsplit('/').next()?.strip_suffix(".md")?.replace('_', "-"))
    }

    /// The user's words in a note, from the start.
    pub(super) fn start_of(&self, n: usize) -> &str {
        self.notes[n].parts.first().map_or("", String::as_str)
    }

    pub(super) fn len(&self) -> usize {
        self.notes.len()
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
        let e = &self.labels[l].excerpts;
        let n = n.min(e.len());
        (0..n).map(|i| &e[i * e.len() / n]).collect()
    }

    /// The same, with other excerpts for each `vote` as far as there are any.
    fn sample_vote(&self, l: usize, n: usize, vote: usize) -> Vec<&(usize, String)> {
        let e = &self.labels[l].excerpts;
        let n = n.min((e.len() * 7 / 10).max(5)).min(e.len());
        (0..n).map(|i| &e[(VOTES * i + vote) * e.len() / (VOTES * n)]).collect()
    }
}

// ----------------------------------------------------------------- the topics

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(super) enum Kind {
    Personal,
    Record,
    Reference,
}

#[derive(Debug)]
pub(super) struct Topic {
    pub(super) name: String,
    pub(super) about: String,
    pub(super) kind: Kind,
    labels: Vec<usize>,
    /// Notes without one of the labels, with the texts that put them here.
    by_text: BTreeMap<usize, Vec<String>>,
    /// What the user said that its notes have, in lowercase. Only for a topic they defined.
    pub(super) words: Vec<String>,
    /// How many labelled notes it had when it was described.
    described_at: usize,
}

impl Topic {
    /// Whether it is there only because the user defined it.
    pub(super) fn is_mine(&self) -> bool {
        self.labels.is_empty()
    }
}

/// What the chat model sorts by its text.
struct Unsorted {
    /// The topics it can choose from, by their position.
    open: Vec<usize>,
    /// The notes that no listed topic reaches through a label.
    loose: BTreeSet<usize>,
    /// `(note, text)`
    loose_texts: Vec<(usize, String)>,
    day_texts: Vec<(usize, String)>,
}

#[derive(Default)]
pub struct TopicList {
    pub(super) topics: Vec<Topic>,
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

fn quote(excerpts: Vec<&(usize, String)>) -> String {
    let lines: Vec<String> = excerpts.iter().map(|(_, t)| format!("- {}", clip(t, 200))).collect();
    if lines.is_empty() { "- (no text, only the label)".to_string() } else { lines.join("\n") }
}

fn position(topics: &[Topic], name: &str) -> Option<usize> {
    let k = name.to_lowercase();
    topics.iter().position(|t| t.name.to_lowercase() == k)
}

fn keeps_order(label: &str) -> bool {
    ALWAYS_BOOKKEEPING.contains(&label.to_lowercase().as_str())
}

/// What a topic is about, and which kind it is.
async fn described<A: Ask>(llm: &A, name: &str, excerpts: &str) -> Result<(String, Kind), String> {
    let reply = llm.ask(&DESCRIBE.replace("{topic}", name), &clip(excerpts, MAX_EXCERPT_CHARS), 150).await?;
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
    Ok((clip(field("ABOUT").unwrap_or_default().trim_end_matches('.'), 240), kind))
}

/// Describes a topic of the user from notes of all its years, unless `memory` knows.
pub async fn describe_own<A: Ask>(corpus: &Corpus, list: &mut TopicList, name: &str, llm: &A, memory: &mut Memory) -> Result<(), String> {
    let Some(t) = list.topics.iter_mut().find(|t| t.name == name && t.is_mine() && t.about.is_empty()) else { return Ok(()) };
    let passages = corpus.passages(t);
    let step = passages.len().div_ceil(SAMPLED).max(1);
    let lines: Vec<String> = passages.iter().step_by(step).map(|(n, p)| format!("({}) {}", corpus.title(*n), clip(p, 260))).collect();
    t.about = described(llm, name, &lines.join("\n")).await?.0;
    let known = memory.pages.entry(name.to_string()).or_default();
    (known.about, known.words) = (t.about.clone(), t.words.clone());
    Ok(())
}

struct Builder<'a, A: Ask> {
    c: &'a Corpus,
    llm: &'a A,
    progress: Progress<'a>,
}

/// Asks only about what `memory` doesn't know yet, and adds the answers to it.
pub async fn build<A: Ask>(
    corpus: &Corpus,
    llm: &A,
    memory: &mut Memory,
    progress: Progress<'_>,
) -> Result<TopicList, String> {
    if corpus.labels.is_empty() {
        return Err(format!("no link or tag is used in {LABEL_MIN_NOTES} or more notes, so there is nothing to build topics from"));
    }
    Builder { c: corpus, llm, progress }.run(memory).await
}

impl<A: Ask> Builder<'_, A> {
    fn name(&self, l: usize) -> &str {
        &self.c.labels[l].name
    }

    async fn run(&self, memory: &mut Memory) -> Result<TopicList, String> {
        let (mut topics, mut bookkeeping) =
            if memory.topics.is_empty() { self.start_over().await? } else { self.update(memory).await? };
        bookkeeping.sort(); // biggest first
        let unplaced = (0..self.c.labels.len())
            .filter(|l| !topics.iter().any(|t| t.labels.contains(l)) && !bookkeeping.contains(l))
            .collect();
        topics.sort_by(|a, b| self.c.count(&b.labels).cmp(&self.c.count(&a.labels)).then_with(|| a.name.cmp(&b.name)));
        self.remember(&topics, &bookkeeping, memory);
        let unplaced_notes = self.sort_by_text(&mut topics, memory).await?;
        Ok(TopicList { topics, unplaced, bookkeeping, unplaced_notes })
    }

    /// The topics, and the labels that only keep order.
    async fn start_over(&self) -> Result<(Vec<Topic>, Vec<usize>), String> {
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
        self.join_doubles(&mut topics, None).await?;

        Ok((topics, bookkeeping))
    }

    /// The remembered topics, with the labels that are new or have grown a lot.
    async fn update(&self, memory: &Memory) -> Result<(Vec<Topic>, Vec<usize>), String> {
        let mut topics = self.c.known_topics(memory);
        let left: HashMap<String, &LeftLabel> = memory.left.iter().map(|l| (l.name.to_lowercase(), l)).collect();
        let (mut bookkeeping, mut open) = (Vec::new(), Vec::new());
        for l in (0..self.c.labels.len()).filter(|l| !topics.iter().any(|t| t.labels.contains(l))) {
            let n = self.c.labels[l].notes.len();
            match left.get(&self.name(l).to_lowercase()) {
                Some(k) if n < 2 * k.asked_at && (n < OWN_TOPIC_MIN_NOTES || k.asked_at >= OWN_TOPIC_MIN_NOTES) => {
                    if k.bookkeeping {
                        bookkeeping.push(l);
                    }
                }
                _ => open.push(l),
            }
        }

        let (big, mut small): (Vec<usize>, Vec<usize>) =
            open.into_iter().partition(|&l| self.c.labels[l].notes.len() >= OWN_TOPIC_MIN_NOTES);
        let subjects = self.subjects(&big, &mut small, &mut bookkeeping).await?;
        let mut fresh: Vec<String> = Vec::new();
        for &l in &subjects {
            if position(&topics, self.name(l)).is_none() {
                topics.push(self.read(self.name(l), vec![l]).await?.0);
                fresh.push(self.name(l).to_string());
            }
        }
        if !fresh.is_empty() {
            (self.progress)("Checking for doubles", 0, 1);
            self.join_doubles(&mut topics, Some(&fresh)).await?;
        }

        let names: Vec<String> = topics.iter().map(|t| t.name.clone()).collect();
        let mut changed: BTreeSet<usize> = BTreeSet::new();
        for (l, name) in self.file(&small, &names, &mut bookkeeping).await? {
            let Some(t) = position(&topics, &name) else { continue };
            if self.belongs(l, &topics[t].name, topics[t].labels[0]).await? {
                topics[t].labels.push(l);
                changed.insert(t);
            }
        }
        changed.extend((0..topics.len()).filter(|&t| 4 * self.c.count(&topics[t].labels) >= 5 * topics[t].described_at.max(1)));
        for (i, &t) in changed.iter().enumerate() {
            (self.progress)("Reading notes", i, changed.len());
            topics[t] = self.about(&topics[t].name, topics[t].labels.clone()).await?;
        }
        Ok((topics, bookkeeping))
    }

    fn remember(&self, topics: &[Topic], bookkeeping: &[usize], memory: &mut Memory) {
        let before: HashMap<String, usize> = memory.left.iter().map(|l| (l.name.to_lowercase(), l.asked_at)).collect();
        memory.topics = topics
            .iter()
            .map(|t| KnownTopic {
                name: t.name.clone(),
                about: t.about.clone(),
                kind: t.kind,
                labels: t.labels.iter().map(|&l| self.name(l).to_string()).collect(),
                described_at: t.described_at,
            })
            .collect();
        memory.left = (0..self.c.labels.len())
            .filter(|l| !topics.iter().any(|t| t.labels.contains(l)))
            .map(|l| {
                let n = self.c.labels[l].notes.len();
                // The count from when it was asked about, or it would never double.
                let asked_at = match before.get(&self.name(l).to_lowercase()) {
                    Some(&then) if n < 2 * then && (n < OWN_TOPIC_MIN_NOTES || then >= OWN_TOPIC_MIN_NOTES) => then,
                    _ => n,
                };
                LeftLabel { name: self.name(l).to_string(), bookkeeping: bookkeeping.contains(&l), asked_at }
            })
            .collect();
    }

    /// Adds the notes to topics whose label they don't have, by what they say:
    ///
    /// - the loose notes, those that no listed topic reaches through a label. Topics
    ///   that are still too small for the page take part: `Health` can have ten
    ///   labelled notes and many more that only talk about it;
    /// - the other diary days, without the lines around their labels. A day labelled
    ///   `Gym` can go on about something else. Pages are mostly about one thing.
    ///
    /// Returns the notes that end up in no listed topic.
    async fn sort_by_text(&self, topics: &mut [Topic], memory: &mut Memory) -> Result<BTreeSet<usize>, String> {
        let Unsorted { open, mut loose, loose_texts, day_texts } = self.c.unsorted(topics);
        if open.is_empty() {
            return Ok(loose);
        }
        let list: Vec<String> = open.iter().map(|&t| format!("- {}: {}", topics[t].name, topics[t].about)).collect();
        let names: Vec<String> = open.iter().map(|&t| topics[t].name.clone()).collect();
        for (step, prompt, texts) in
            [("Sorting loose notes", SORT, &loose_texts), ("Sorting labelled days", SORT_DAYS, &day_texts)]
        {
            self.sort_texts(step, &prompt.replace("{topics}", &list.join("\n")), texts, &names, memory).await?;
        }

        self.c.place(topics, &open, loose_texts.iter().chain(&day_texts), memory);
        let key = |n: usize, text: &str| text_key(self.c.title(n), text);
        // Also what is not asked about now: a label can come and go.
        let all = self.c.notes.iter().enumerate().flat_map(|(n, note)| note.parts.iter().map(move |p| (n, p)));
        memory.keep_only(&all.chain(day_texts.iter().map(|(n, p)| (*n, p))).map(|(n, p)| key(n, p)).collect());
        let listed = self.c.reached(topics);
        loose.retain(|n| !listed.contains(n));
        Ok(loose)
    }

    /// Asks which of the topics `names` the `(note, text)` belong to, and remembers the
    /// answers. Texts it knows are not sorted again, unless there is a topic they could
    /// not choose then.
    async fn sort_texts(
        &self,
        step: &str,
        system: &str,
        texts: &[(usize, String)],
        names: &[String],
        memory: &mut Memory,
    ) -> Result<(), String> {
        let key = |i: usize| text_key(&self.c.notes[texts[i].0].title, &texts[i].1);
        let mut unanswered: BTreeSet<usize> = (0..texts.len()).filter(|&i| !memory.knows(&key(i), names)).collect();
        let choice = memory.list_id(names);
        // The model sometimes skips a part or garbles a whole reply: ask again, once.
        for _ in 0..2 {
            let todo: Vec<usize> = unanswered.iter().copied().collect();
            let batches: Vec<_> = todo.chunks(SORT_BATCH).collect();
            for (b, batch) in batches.iter().enumerate() {
                (self.progress)(step, b, batches.len());
                let parts: Vec<String> = batch
                    .iter()
                    .enumerate()
                    .map(|(k, &i)| format!("{}. ({}) {}", k + 1, self.c.notes[texts[i].0].title, texts[i].1))
                    .collect();
                let reply = self.llm.ask(system, &parts.join("\n\n"), 500).await?;
                for (number, answer) in numbered(&reply) {
                    let Some(&i) = number.checked_sub(1).and_then(|k| batch.get(k)) else { continue };
                    unanswered.remove(&i);
                    let answer: Vec<String> = answer
                        .iter()
                        .take(MAX_TOPICS_PER_PART)
                        .filter_map(|a| names.iter().find(|n| n.to_lowercase() == *a).cloned())
                        .collect();
                    memory.sorted(key(i), choice, answer);
                }
            }
        }
        Ok(())
    }

    /// Every label with enough notes is a candidate, unless its notes show that
    /// it only keeps order. Asking for a list of topics instead doesn't work:
    /// one answer to one question can skip a subject with a hundred notes.
    /// The smaller labels are then filed under the candidates, or left over.
    async fn candidates(&self) -> Result<(Vec<(String, Vec<usize>)>, Vec<usize>), String> {
        let (big, mut small): (Vec<usize>, Vec<usize>) =
            (0..self.c.labels.len()).partition(|&l| self.c.labels[l].notes.len() >= OWN_TOPIC_MIN_NOTES);
        let mut bookkeeping = Vec::new();
        let subjects = self.subjects(&big, &mut small, &mut bookkeeping).await?;
        let mut groups: Vec<(String, Vec<usize>)> =
            subjects.into_iter().map(|l| (self.name(l).to_string(), vec![l])).collect();
        debug!("candidates: {:?}", groups.iter().map(|g| &g.0).collect::<Vec<_>>());
        if groups.is_empty() {
            return Err(format!("no subject has {OWN_TOPIC_MIN_NOTES} notes or more"));
        }
        let names: Vec<String> = groups.iter().map(|g| g.0.clone()).collect();
        for (l, name) in self.file(&small, &names, &mut bookkeeping).await? {
            if let Some(g) = names.iter().position(|n| *n == name) {
                groups[g].1.push(l);
            }
        }
        Ok((groups, bookkeeping))
    }

    /// Those of the `big` labels that are a subject. The rest is bookkeeping, or
    /// with few notes, where the answer is less sure, gets another chance as `small`.
    async fn subjects(
        &self,
        big: &[usize],
        small: &mut Vec<usize>,
        bookkeeping: &mut Vec<usize>,
    ) -> Result<Vec<usize>, String> {
        let mut subjects = Vec::new();
        for (i, &l) in big.iter().enumerate() {
            (self.progress)("Checking candidates", i, big.len());
            let known = keeps_order(self.name(l));
            if !known && self.is_subject(l).await? {
                subjects.push(l);
            } else if known || self.c.labels[l].notes.len() >= STANDS_ALONE_NOTES {
                bookkeeping.push(l);
            } else {
                small.push(l);
            }
        }
        Ok(subjects)
    }

    /// Finds one of the `topics` for each label, if there is one.
    async fn file(
        &self,
        labels: &[usize],
        topics: &[String],
        bookkeeping: &mut Vec<usize>,
    ) -> Result<Vec<(usize, String)>, String> {
        let names: Vec<&str> = topics.iter().map(String::as_str).chain([BOOKKEEPING]).collect();
        let system = FILE.replace("{topics}", &names.join("; "));
        let mut filed = Vec::new();
        let batches: Vec<_> = labels.chunks(ASSIGN_BATCH).collect();
        for (i, batch) in batches.iter().enumerate() {
            (self.progress)("Sorting small labels", i, batches.len());
            let list: Vec<String> = batch.iter().map(|&l| self.c.describe(l)).collect();
            let reply = self.llm.ask(&system, &list.join("\n"), 1500).await?;
            let got: HashMap<String, String> = arrows(&reply)
                .into_iter()
                .map(|(a, b)| (a.split(" | ").next().unwrap_or("").trim().to_lowercase(), b.to_lowercase()))
                .collect();
            for &l in *batch {
                let Some(topic) = got.get(&self.name(l).to_lowercase()) else { continue };
                if *topic == BOOKKEEPING.to_lowercase() {
                    bookkeeping.push(l);
                } else if let Some(t) = topics.iter().find(|t| t.to_lowercase() == *topic) {
                    filed.push((l, t.clone()));
                }
            }
        }
        Ok(filed)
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

    /// Describes a topic, after throwing out the labels whose notes turn out to be
    /// about something else.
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
        Ok((self.about(name, keep).await?, out))
    }

    /// Reads excerpts to describe a topic. Its main label comes first.
    async fn about(&self, name: &str, labels: Vec<usize>) -> Result<Topic, String> {
        let mut excerpts = String::new();
        for (i, &l) in labels.iter().take(12).enumerate() {
            for (note, text) in self.c.sample(l, if i == 0 { 10 } else { 3 }) {
                let path = &self.c.notes[*note].rel_path;
                let stem = path.rsplit('/').next().unwrap_or(path).trim_end_matches(".md");
                excerpts += &format!("({stem}) {text}\n");
            }
        }
        let (about, kind) = described(self.llm, name, &excerpts).await?;
        let described_at = self.c.count(&labels);
        Ok(Topic { name: name.to_string(), about, kind, labels, by_text: BTreeMap::new(), words: Vec::new(), described_at })
    }

    fn quote(&self, l: usize, n: usize) -> String {
        quote(self.c.sample(l, n))
    }

    async fn yes(&self, system: &str, user: &str) -> Result<bool, String> {
        let reply = self.llm.ask(system, user, 5).await?;
        Ok(reply.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase().starts_with("yes"))
    }

    /// Either mistake shows on the page, a lost `Nix` as much as a topic made of
    /// `I DONT KNOW`, so the majority of several answers counts.
    async fn is_subject(&self, l: usize) -> Result<bool, String> {
        let (mut yes, mut no) = (0, 0);
        while yes.max(no) <= VOTES / 2 {
            let lines = quote(self.c.sample_vote(l, 10, yes + no));
            let user = format!("LABEL: {}\nNotes under it:\n{lines}", self.c.describe(l));
            if self.yes(SUBJECT, &user).await? { yes += 1 } else { no += 1 }
        }
        debug!("is {} a subject? {yes} yes, {no} no", self.name(l));
        Ok(yes > no)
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

    /// The same subject under two names, judged on the descriptions. With `fresh`,
    /// only pairs with one of these topics are joined.
    async fn join_doubles(&self, topics: &mut Vec<Topic>, fresh: Option<&[String]>) -> Result<(), String> {
        let list: Vec<String> = topics.iter().map(|t| format!("{}: {}", t.name, t.about)).collect();
        let reply = self.llm.ask(DOUBLES, &list.join("\n"), 200).await?;
        for line in reply.lines() {
            let Some((a, b)) = line.split_once(" + ") else { continue };
            let find = |s: &str| position(topics, s.trim_matches([' ', '-', '*']));
            let (Some(a), Some(b)) = (find(a), find(b)) else { continue };
            if a == b || fresh.is_some_and(|f| !f.contains(&topics[a].name) && !f.contains(&topics[b].name)) {
                continue;
            }
            let stands_alone = |t: usize| self.c.count(&topics[t].labels) >= STANDS_ALONE_NOTES;
            if stands_alone(a) && stands_alone(b) {
                continue;
            }
            let (big, small) =
                if self.c.count(&topics[a].labels) >= self.c.count(&topics[b].labels) { (a, b) } else { (b, a) };
            let mut labels = topics[big].labels.clone();
            labels.extend(&topics[small].labels);
            let name = topics[big].name.clone();
            let (joined, out) = self.read(&name, labels).await?;
            if out.is_empty() {
                debug!("{} joins {}", topics[small].name, topics[big].name);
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
pub(super) fn folded(indent: &str, title: &str, inside: &str) -> String {
    format!("{indent}- {title}\n{indent}  collapsed:: true\n{indent}\t- {inside}\n")
}

impl TopicList {
    pub(super) fn find(&self, name: &str) -> Option<&Topic> {
        self.topics.iter().find(|t| t.name == name)
    }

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

    /// Shared outline. `has_page` says whether a generated page exists for a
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
                let labels: Vec<String> = t.labels.iter().map(|&l| c.label_link(&c.labels[l].name)).collect();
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
                    o += &format!("\t\t{}\n", page_link(&t.name));
                }
                if !more.is_empty() {
                    o += &folded("\t\t", &format!("{} more {}", more.len(), plural(more.len(), "label")), &more.join(" "));
                }
                if !t.by_text.is_empty() {
                    // Without links: they put a block of a hundred dates under the linked
                    // references of every other diary day. The panel shows these notes.
                    o += &match t.by_text.len() {
                        1 => "\t\t- 1 more note, found by its text\n".to_string(),
                        n => format!("\t\t- {n} more notes, found by their text\n"),
                    };
                }
            }
        }
        let small = self.topics.iter().filter(|t| !c.is_listed(t)).map(|t| (&t.name, c.count(&t.labels)));
        let unplaced = self.unplaced.iter().map(|&l| (&c.labels[l].name, c.labels[l].notes.len()));
        let mut seen = HashSet::new();
        let rest: Vec<String> =
            small.chain(unplaced).filter(|t| seen.insert(t.0)).map(|(n, k)| format!("{} ({k})", c.label_link(n))).collect();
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

/// The line of a topic that leads to its generated page.
fn page_link(topic: &str) -> String {
    format!("- Page: [[{KB_NAMESPACE}/{topic}]]")
}

/// The `Topic` page `list` with the link to the new page of `topic`, everything else as
/// it is. `None` if there is nothing to add: it has the link, or doesn't list the topic.
pub fn with_page_link(list: &str, topic: &str) -> Option<String> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let is_block = |line: &str| line.trim_start().starts_with("- ") || line.starts_with("## ");
    let mut lines: Vec<&str> = list.lines().collect();
    let title = format!("- **{topic}**");
    let at = lines.iter().position(|l| l.trim() == title)?;
    let end = (at + 1..lines.len()).find(|&i| is_block(lines[i]) && indent(lines[i]) <= indent(lines[at])).unwrap_or(lines.len());
    let link = page_link(topic);
    if lines[at..end].iter().any(|l| l.contains(&link)) {
        return None;
    }
    let counts = (at + 1..end).find(|&i| lines[i].contains(" · start from "))?;
    // Keep any Logseq block properties attached to the count. In Markdown
    // the link belongs before the blank line separating two sections.
    let next = (counts + 1..end).find(|&i| is_block(lines[i]) || lines[i].trim().is_empty()).unwrap_or(end);
    let line = format!("{}{link}", &lines[counts][..indent(lines[counts])]);
    lines.insert(next, &line);
    Some(lines.join("\n") + "\n")
}

/// Heads the pages of the topics that the user defined.
const OWN_HEADING: &str = "## Your own topics";

/// The same for a topic of the user, which the list doesn't have.
pub fn with_own_link(list: &str, topic: &str) -> Option<String> {
    let link = page_link(topic);
    if list.lines().any(|l| l.trim() == link) {
        return None;
    }
    let mut lines: Vec<String> = list.lines().map(str::to_string).collect();
    let is = |line: &str, heading: &str| line.trim_start_matches("- ").trim_end() == heading;
    // In a vault the sections are headings, with a blank line before and after.
    let vault = list.lines().any(|l| l.starts_with("## "));
    if let Some(at) = lines.iter().position(|l| is(l, OWN_HEADING)) {
        let next = (at + 1..lines.len()).find(|&i| !lines[i].trim().is_empty() && !lines[i].trim_start().contains("::")).unwrap_or(lines.len());
        lines.insert(next, if vault { link } else { format!("\t{link}") });
    } else {
        let at = lines.iter().position(|l| is(l, "## Not used yet")).unwrap_or(lines.len());
        let section = if vault { vec![OWN_HEADING.into(), String::new(), link, String::new()] } else { vec![format!("- {OWN_HEADING}"), format!("\t{link}")] };
        lines.splice(at..at, section);
    }
    Some(lines.join("\n") + "\n")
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

const SORT_DAYS: &str = r#"Each numbered text is a part of a diary day from a person's private notes: thoughts, records and to-dos about different things. Say which of these topics it says something about.
Topics:
{topics}

Go through it line by line: one line or a single to-do about a topic is enough, for example "DONE book the dentist" for a topic about health. Name every such topic, at most four. Do not name a topic that is only from a similar field, or that you would have to guess. Write "None" if there is none.
Output one line per text and nothing else: the text's number, "=>", and the topics separated by ";". For example:
1 => Topic A
2 => None
3 => Topic B; Topic C"#;

/// A question the model is asked, for showing it to the user.
#[derive(serde::Serialize)]
pub struct Prompt {
    pub(super) step: &'static str,
    pub(super) when: &'static str,
    pub(super) text: &'static str,
}

/// All of them, in the order they are used. A later run asks only about what is new.
pub const PROMPTS: [Prompt; 9] = [
    Prompt { step: "Is it a subject?", when: "For each label with 10 or more notes, sent with up to 10 lines from them. Asked three to five times with other lines; the majority counts.", text: SUBJECT },
    Prompt { step: "Sort the small labels", when: "For the labels with 5 to 9 notes, 20 at a time. Sent with their counts.", text: FILE },
    Prompt { step: "Merge topics", when: "Once, with the names of all topics. Two topics with 20 or more notes are never merged.", text: MERGE },
    Prompt { step: "Does a label belong?", when: "For each further label of a topic. Sent with up to 6 lines from each side.", text: BELONGS },
    Prompt { step: "Describe a topic", when: "Once for each topic. Sent with up to 6,000 characters from its notes.", text: DESCRIBE },
    Prompt { step: "Place what is left over", when: "Once, if some labels did not belong to their topic.", text: PLACE },
    Prompt { step: "Find doubles", when: "Once, with the descriptions of all topics.", text: DOUBLES },
    Prompt { step: "Sort loose notes", when: "For the notes no topic reaches through a label, 10 at a time. Long notes are sent in parts of 600 characters.", text: SORT },
    Prompt { step: "Sort labelled days", when: "For diary days that have the label of a topic, 10 parts of 300 characters at a time. The lines around the labels are left out.", text: SORT_DAYS },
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
        build(c, s, &mut Memory::default(), &|_, _, _| {}).await.unwrap().render(c, |t| t == "Games")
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
        assert_eq!(content_lines(raw, false), [(0, "a line".to_string()), (0, "std::vec is fine".to_string())]);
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
    async fn the_majority_says_what_is_a_subject() {
        struct Unsure(Mutex<BTreeMap<String, Vec<String>>>);
        impl Ask for Unsure {
            async fn ask(&self, system: &str, user: &str, n: u32) -> Result<String, String> {
                if system != SUBJECT {
                    return Script::default().ask(system, user, n).await;
                }
                let label = user["LABEL: ".len()..].split(" |").next().unwrap().to_string();
                let mut asked = self.0.lock().unwrap();
                let votes = asked.entry(label.clone()).or_default();
                votes.push(user.to_string());
                let answers = match label.as_str() {
                    "Games" => ["no", "yes", "no", "yes", "yes"],
                    "Tea" => ["yes", "no", "no", "yes", "no"],
                    _ => ["yes", "yes", "yes", "not asked", "not asked"],
                };
                Ok(answers[votes.len() - 1].to_string())
            }
        }
        let (c, s) = (corpus(), Unsure(Mutex::default()));
        let p = build(&c, &s, &mut Memory::default(), &|_, _, _| {}).await.unwrap().render(&c, |_| false);
        assert!(p.contains("- **Games**") && !p.contains("- **Tea**"), "{p}");
        let asked = s.0.lock().unwrap();
        assert_eq!((asked["Games"].len(), asked["Tea"].len(), asked["Go"].len()), (5, 5, 3));
        let different: HashSet<&String> = asked["Games"].iter().chain(&asked["Tea"]).collect();
        assert!(different.len() >= 6, "the votes should see different notes");
    }

    /// Answers by what a text says, and counts the questions by kind.
    #[derive(Default)]
    struct Honest(Mutex<Vec<(&'static str, String)>>);

    impl Honest {
        /// The questions since the last call.
        fn asked(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().drain(..).map(|q| q.0).collect()
        }
    }

    impl Ask for Honest {
        async fn ask(&self, system: &str, user: &str, n: u32) -> Result<String, String> {
            let kind = [("Each numbered", "sort"), ("A person uses", "subject"), ("You see excerpts", "describe")]
                .into_iter()
                .find_map(|(start, kind)| system.starts_with(start).then_some(kind))
                .unwrap_or("other");
            self.0.lock().unwrap().push((kind, user.to_string()));
            if kind != "sort" {
                return Script { merge: "", ..Script::default() }.ask(system, user, n).await;
            }
            let line = |(i, text): (usize, &str)| {
                let topics: Vec<&str> = [("kettle", "Tea"), ("boss", "Games"), ("dentist", "Health")]
                    .into_iter()
                    .filter(|(word, topic)| text.contains(word) && system.contains(&format!("- {topic}: ")))
                    .map(|(_, topic)| topic)
                    .collect();
                format!("{} => {}\n", i + 1, if topics.is_empty() { "None".to_string() } else { topics.join("; ") })
            };
            Ok(user.split("\n\n").enumerate().map(line).collect())
        }
    }

    #[tokio::test]
    async fn a_second_run_only_asks_about_what_is_new() {
        let games = |i: usize| journal(i, &format!("- [[Games]] played level {i} tonight and liked it\n"));
        let tea = |i: usize| journal(i, &format!("- #Tea brewed batch {i} a little too long again\n"));
        let health = |i: usize| journal(i, &format!("- [[Health]] saw the dentist about tooth {i}, it went well\n"));
        let gtd = |i: usize| journal(i, &format!("- [[Habit]] tick number {i}, as on every other day\n"));
        let mut files: Vec<_> = (0..20).map(games).chain((20..36).map(tea)).chain((40..52).map(gtd)).collect();
        files.push(journal(60, "- a new kettle, after the dentist said less coffee\n"));
        let (llm, mut memory) = (Honest::default(), Memory::default());
        let run = async |files: &Vec<(String, String)>, memory: &mut Memory| {
            let c = Corpus::from_notes(files.clone());
            build(&c, &llm, memory, &|_, _, _| {}).await.unwrap().render(&c, |_| false)
        };

        let first = run(&files, &mut memory).await;
        assert!(first.contains("**Games**") && first.contains("\t\t- 1 more note, found by its text\n") && first.contains("bookkeeping: Habit"), "{first}");
        assert!(llm.asked().len() > 5);

        // Nothing is new: no question, the same page.
        assert_eq!(run(&files, &mut memory).await, first);
        assert_eq!(llm.asked(), Vec::<&str>::new());

        // One more day: one question.
        files.push(journal(61, "- the last boss is really hard, tried it all evening\n"));
        let p = run(&files, &mut memory).await;
        assert_eq!(p.matches("\t\t- 1 more note, found by its text\n").count(), 2, "{p}");
        assert_eq!(llm.asked(), ["sort"]);

        // A new subject. The old texts are asked about once more, now with Health.
        files.extend((70..81).map(health));
        files.extend((90..94).map(|i| journal(i, &format!("- called the dentist again about the bill of day {i}\n"))));
        let p = run(&files, &mut memory).await;
        assert!(p.contains("**Health**") && p.contains("\t\t- 11 notes, ") && p.contains("\t\t- 5 more notes, found by their text\n"), "{p}");
        let asked = llm.asked();
        assert_eq!(asked.iter().filter(|k| **k == "subject").count(), 3, "{asked:?}");
        assert_eq!(asked.iter().filter(|k| **k == "describe").count(), 1, "{asked:?}");
        assert_eq!(run(&files, &mut memory).await, p);
        assert_eq!(llm.asked(), Vec::<&str>::new());
    }

    #[tokio::test]
    async fn labels_that_were_left_out_get_another_chance_once_they_have_grown() {
        let files = |go: usize| -> Vec<_> {
            let games = (0..20).map(|i| journal(i, &format!("- [[Games]] played level {i} tonight and liked it\n")));
            games.chain((30..30 + go).map(|i| journal(i, &format!("- #Go chapter {i} about goroutines and channels\n")))).collect()
        };
        let mut memory = Memory::default();
        let no = Script { subject: "Go: no", merge: "", ..Default::default() };
        let yes = Script { merge: "", ..Default::default() };
        let mut run = async |go: usize, llm: &Script| {
            let c = Corpus::from_notes(files(go));
            let l = build(&c, llm, &mut memory, &|_, _, _| {}).await.unwrap();
            let asked = llm.asked.lock().unwrap().drain(..).filter(|u| u.starts_with("LABEL: Go |")).count();
            (l.topics.iter().any(|t| t.name == "Go"), asked)
        };
        assert_eq!(run(12, &no).await, (false, 3));
        assert_eq!(run(20, &yes).await, (false, 0));
        assert_eq!(run(23, &yes).await, (false, 0)); // still counted from the 12
        assert_eq!(run(24, &yes).await, (true, 3));
        assert_eq!(run(26, &no).await, (true, 0));
    }

    #[test]
    fn sub_topics_are_found_at_every_level() {
        let day = |i: usize, text: &str| (format!("journals/2025_01_{i:02}.md"), text.to_string());
        let mut files: Vec<_> = (1..=5).map(|i| day(i, "- rent\n- [[Travel/Cruise/HAL]] booked\n\t- cabin\n")).collect();
        files.push(day(6, "- #travel/cruise too expensive\n"));
        files.push(day(7, "- [[Travel/Air]] late\n- [[Cruise/HAL]]\n"));
        files.push(("pages/Travel___Cruise.md".into(), "- my own\n- words\n".into()));
        files.extend((10..15).map(|i| day(i, "- [[Trip/Bus]] was full\n")));
        let c = Corpus::from_notes(files);
        let labels = ["Travel", "Trip"].map(|n| c.labels.iter().position(|l| l.name == n).unwrap()).to_vec();
        let t = Topic {
            name: "Travel".into(),
            about: String::new(),
            kind: Kind::Record,
            labels,
            by_text: BTreeMap::new(),
            words: Vec::new(),
            described_at: 13,
        };
        let subs = c.sub_topics(&t);
        let shape: Vec<_> = subs.iter().map(|s| (s.name.as_str(), s.notes.len())).collect();
        assert_eq!(shape, [("Cruise", 7), ("Cruise/HAL", 5), ("Trip/Bus", 5)]); // `Air` is too small
        let said = c.sub_passages(&subs[0]);
        assert_eq!(said[0].1, "[[Travel/Cruise/HAL]] booked / cabin");
        assert_eq!(said.last().unwrap().1, "my own / words");
        assert!(c.is_under(said.last().unwrap().0, &subs[0]) && !c.is_under(said.last().unwrap().0, &subs[1]));

        // As topics of the user they have the same notes, and say the same.
        assert_eq!(subs.iter().map(|s| c.sub_label(&t, s)).collect::<Vec<_>>(), ["Travel/Cruise", "Travel/Cruise/HAL", "Trip/Bus"]);
        let own: Vec<Own> = subs.iter().map(|s| Own { name: s.name.replace('/', " "), words: vec![c.sub_label(&t, s)] }).collect();
        let mut topics = Vec::new();
        c.add_own(&mut topics, &own, &Memory::new("m"));
        for (t, s) in topics.iter().zip(&subs) {
            assert_eq!((c.all_notes(t), c.passages(t)), (s.notes.clone(), c.sub_passages(s)), "{}", t.name);
        }
    }

    #[test]
    fn a_page_that_lists_things_by_date_is_a_log() {
        let dated = |n: usize| (1..=n).map(|i| format!("- [[Jan {i}th, 2025]] applied for a card\n\t- [[Mar {i}th, 2025]] got it\n")).collect::<String>();
        let other = |n: usize| "- something else\n\t- [[Mar 5th, 2025]]\n- \n".repeat(n);
        assert!(is_log(&dated(4)) && is_log(&(dated(4) + &other(12))));
        assert!(!is_log(&dated(3)) && !is_log(&(dated(4) + &other(13))) && !is_log(&other(20)));
    }

    #[test]
    fn the_subject_of_an_article_is_not_its_website() {
        let clip = "---\nsource: https://example.org/a\n---\n- text\n";
        let files = [("pages/Dogs at work - why not - 知乎.md", clip), ("pages/Dogs - Berlin.md", "- my own\n"), ("pages/Dogs.md", clip)];
        let c = Corpus::from_notes(files.map(|(f, t)| (f.to_string(), t.to_string())));
        assert_eq!([0, 1, 2].map(|n| c.subject(n)), ["Dogs at work - why not", "Dogs - Berlin", "Dogs"]);
    }

    #[test]
    fn texts_by_others_are_told_from_the_users_own() {
        assert!(is_clipped("996 - 知乎", "---\ncreated: 2021-11-11\nsource: https://www.zhihu.com/question/1\nauthor: E\n---\n# 996\n"));
        assert!(is_clipped("996 - 知乎", "---\r\ncreated: 2021-11-11\r\nsource: https://www.zhihu.com/question/1\r\n---\n\n- # 996"));
        assert!(is_clipped("@GhostCell: separating", "url:: https://dl.acm.org/\n- notes\n"));
        assert!(!is_clipped("Wi-Fi", "---\ntags: net\n---\nsource: https://example.org\n"));
        assert!(!is_clipped("Wi-Fi", "source:: https://example.org\n- [[Pet]]\n"));
        assert!(!is_clipped("Wi-Fi", "---\nsource: my own head\n---\n"));
    }

    #[test]
    fn a_page_link_is_added_to_its_topic_only() {
        let list = "fsq-topics:: 2\n\n- ## Records\n\t- **Pet food**\n\t\t- About Pet\n\t\t- 20 notes, 3 diary days · start from [[Pet]]\n\t- **Pet**\n\t  collapsed:: true\n\t\t- 30 notes, 9 diary days · start from [[Pet]]\n\t\t  id:: 1\n\t\t- 5 more notes, found by their text\n- ## Not used yet\n\t- Too small: [[Go]] (3)\n";
        let linked = with_page_link(list, "Pet").unwrap();
        let line = "\t\t- Page: [[fireSeqSearchKnowledgeBase/Pet]]\n";
        assert_eq!(linked, list.replace("id:: 1\n", &format!("id:: 1\n{line}")));
        assert_eq!((with_page_link(&linked, "Pet"), with_page_link(list, "Go")), (None, None));
        // The last block of a page, as Logseq saves it: without a line break at the end.
        let last = "\t- **Tea**\n\t\t- 20 notes, 3 diary days · start from [[Tea]]";
        assert_eq!(with_page_link(last, "Tea").unwrap(), format!("{last}\n\t\t- Page: [[fireSeqSearchKnowledgeBase/Tea]]\n"));
    }

    #[test]
    fn long_notes_are_split_and_nothing_is_lost() {
        let line = |c: char, n: usize| c.to_string().repeat(n);
        assert_eq!(text_parts(&[], SORT_CHARS), Vec::<String>::new());
        assert_eq!(text_parts(&["Journal Template".into(), "[[Habit/WakeUp]] ✔️".into(), "买菜".into()], SORT_CHARS), ["买菜"]);
        // 400 + 300 don't fit together, 300 + 200 do; 1300 is cut, its short rest isn't left alone.
        let parts = text_parts(&[line('一', 400), line('b', 300), line('c', 200), line('d', 1230)], SORT_CHARS);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[1], format!("{} / {}", line('b', 300), line('c', 200)));
        assert_eq!(parts[2..], [line('d', 600), format!("{} / {}", line('d', 600), line('d', 30))]);
    }

    #[test]
    fn a_long_list_of_short_lines_is_split_too() {
        let todos: Vec<String> = (0..100).map(|i| format!("DONE errand number {i}")).collect();
        let parts = text_parts(&todos, SORT_CHARS);
        assert!(parts.len() >= 3 && parts.iter().all(|p| p.chars().count() < SORT_CHARS + SORT_MIN_CHARS + 3), "{parts:?}");
        assert_eq!(parts.join(" / "), todos.join(" / "));
    }

    #[tokio::test]
    async fn a_labelled_day_is_found_for_what_else_it_says() {
        let day = |i: usize, label: &str| journal(i, &format!("- [[{label}]] number {i}, a longer line about it\n"));
        let mut files: Vec<_> = (0..20).map(|i| day(i, "Tea")).chain((30..50).map(|i| day(i, "Games"))).collect();
        files[3].1 += "\t- brewed it with cold water\n- played until midnight, and it was worth every minute\n- DONE call the bank\n";
        files.push(("pages/Tea.md".into(), "- notes on tea\n- a game is mentioned on this page too, in a line of its own\n".into()));
        let c = Corpus::from_notes(files);
        let s = Script { merge: "", sort: "1 => Games; Tea", ..Default::default() };
        let mut memory = Memory::default();
        let list = build(&c, &s, &mut memory, &|_, _, _| {}).await.unwrap();

        let asked = s.asked.lock().unwrap().iter().filter(|u| u.starts_with("1. (")).cloned().collect::<Vec<_>>();
        let rest = "played until midnight, and it was worth every minute / DONE call the bank";
        assert_eq!(asked, [format!("1. (Jan 4th, 2025) {rest}")]);
        let games = list.find("Games").unwrap();
        assert_eq!(games.by_text, BTreeMap::from([(3, vec![rest.to_string()])]));
        assert!(list.find("Tea").unwrap().by_text.is_empty());
        // Its own page gets to read that part of the day, and nothing else of it.
        let read: Vec<String> = c.passages(games).into_iter().filter(|p| p.0 == 3).map(|p| p.1).collect();
        assert_eq!(read, [rest]);
        let page = list.render(&c, |_| false);
        assert!(page.contains("\t\t- 1 more note, found by its text\n") && !page.contains("[[Jan 4th, 2025]]"), "{page}");

        let again = Script { merge: "", ..Default::default() };
        build(&c, &again, &mut memory, &|_, _, _| {}).await.unwrap();
        assert!(again.asked.lock().unwrap().is_empty());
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
        let list = build(&c, &Reader, &mut Memory::default(), &|_, _, _| {}).await.unwrap();
        for t in ["Games", "Tea"] {
            assert_eq!(list.find(t).unwrap().by_text.keys().copied().collect::<Vec<_>>(), [36], "{t}");
        }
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
            build(&c, &Reader, &mut Memory::default(), &|_, _, _| {}).await.unwrap().render(&c, |_| false)
        };
        let p = page(5).await;
        assert!(p.contains("\t- **Health**\n") && p.contains("\t\t- 10 notes, ") && p.contains("\t\t- 5 more notes, found by their text\n"), "{p}");
        assert!(!p.contains("Not used yet"), "{p}");
        // Too few: the topic is only named, and its notes are listed as the rest.
        let p = page(4).await;
        assert!(!p.contains("**Health**") && p.contains("[[Health]] (10)"), "{p}");
        assert!(p.contains("\t- Loose notes that fit no listed topic: 14\n"), "{p}");
    }

    #[test]
    fn a_label_used_as_a_heading_brings_the_lines_under_it() {
        let raw = "- [[Ann]]\n\t- she likes compilers\n\t\t- and dislikes linters\n- not about her\n- [[Ann]] and I talked for hours about compilers\n\t- until midnight\n";
        let c = Corpus::from_notes((0..5).map(|i| journal(i, raw)));
        let texts: BTreeSet<&str> = c.labels[0].excerpts.iter().map(|e| e.1.as_str()).collect();
        let expected = ["[[Ann]] / she likes compilers / and dislikes linters", "[[Ann]] and I talked for hours about compilers"];
        assert_eq!(texts, BTreeSet::from(expected));
    }

    #[tokio::test]
    async fn a_to_do_list_is_no_topic_even_if_it_is_remembered_as_one() {
        let day = |i: usize, label: &str| journal(i, &format!("- [[{label}]] number {i}, a longer line about it\n"));
        let c = Corpus::from_notes((0..25).map(|i| day(i, "Travel")).chain((30..55).map(|i| day(i, "GTD"))));
        let mut memory = Memory::default();
        let topic = |name: &str| KnownTopic {
            name: name.to_string(),
            about: String::new(),
            kind: Kind::Record,
            labels: vec![name.to_string()],
            described_at: 25,
        };
        memory.topics = vec![topic("GTD"), topic("Travel")];
        for _ in 0..2 {
            let s = Script { merge: "", ..Default::default() };
            let l = build(&c, &s, &mut memory, &|_, _, _| {}).await.unwrap();
            assert_eq!(l.topics.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Travel"]);
            assert_eq!(l.bookkeeping.len(), 1);
            memory = Memory::default(); // and the same from scratch
        }
    }

    #[tokio::test]
    async fn two_big_topics_are_never_joined() {
        let day = |i: usize, label: &str| journal(i, &format!("- [[{label}]] number {i}, a longer line about it\n"));
        let run = async |miles: usize| {
            let c = Corpus::from_notes((0..25).map(|i| day(i, "Travel")).chain((30..30 + miles).map(|i| day(i, "Miles"))));
            let s = Script { merge: "", doubles: "Travel + Miles", ..Default::default() };
            build(&c, &s, &mut Memory::default(), &|_, _, _| {}).await.unwrap().topics.len()
        };
        assert_eq!((run(20).await, run(19).await), (2, 1));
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
        let list = build(&c, &s, &mut Memory::default(), &|_, _, _| {}).await.unwrap();
        let p = list.render(&c, |_| false);
        let title = |i: usize| c.notes[i].title.clone();
        // Note 1 of both batches and of the second round.
        for t in ["Games", "Tea"] {
            assert_eq!(list.find(t).unwrap().by_text.keys().copied().collect::<Vec<_>>(), [36, 39, 46], "{t}");
        }
        // Counted, but without links: each would be a backlink on a diary day.
        assert_eq!(p.matches("\t\t- 3 more notes, found by their text\n").count(), 2, "{p}");
        assert!([36, 39, 46].iter().all(|&i| !p.contains(&title(i))), "{p}");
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
        assert!(build(&c, &Script::default(), &mut Memory::default(), &|_, _, _| {}).await.is_err());
        let s = Script { subject: "no", ..Default::default() };
        assert!(build(&corpus(), &s, &mut Memory::default(), &|_, _, _| {}).await.is_err());
    }

    /// Days of games, of which some have "zelda" and only one the label of it, and a page.
    fn zelda() -> Corpus {
        let mut files: Vec<_> = (0..12).map(|i| journal(i, &format!("- rent paid\n- [[Games]] level {i}\n\t- of Zelda2, too hard\n- called home\n"))).collect();
        files.push(journal(12, "- [[Games/Zelda2]]\n- sold the cartridge\n- rent\n"));
        files.push(journal(13, "- 塞尔达 with a friend\n"));
        files.push(journal(14, "- europe trip\n"));
        files.push(("pages/Games___Zelda2.md".into(), "- where the shrines are\n".into()));
        files.push(("pages/Why zelda is hard.md".into(), "- an article\n".into()));
        Corpus::from_notes(files)
    }

    fn mine(words: &[&str]) -> Own {
        Own { name: "Zelda2".into(), words: words.iter().map(|w| w.to_string()).collect() }
    }

    #[test]
    fn a_topic_of_the_user_has_the_notes_with_its_words_and_takes_none_away() {
        let c = zelda();
        let memory: Memory = serde_json::from_str(
            r#"{"model":"m","topics":[{"name":"Games","about":"","kind":"Personal","labels":["Games"],"described_at":13}],"left":[],"lists":{},"texts":{}}"#,
        )
        .unwrap();
        let games = c.all_notes(&c.recall(&memory)[0]);
        let mut topics = c.recall(&memory);
        c.add_own(&mut topics, &[mine(&["Zelda", "塞尔达", "eu"])], &memory);
        assert_eq!(c.all_notes(&topics[0]), games, "an overlap is fine");
        let t = &topics[1];
        assert_eq!((t.name.as_str(), t.is_mine(), c.is_listed(t)), ("Zelda2", true, true));
        assert_eq!(c.all_notes(t).len(), 16, "\"eu\" is not in europe");
        let titles = |notes: BTreeSet<usize>| notes.into_iter().map(|n| c.title(n).to_string()).collect::<Vec<_>>();
        assert_eq!(titles(c.own_pages(t)), ["Games/Zelda2"]);
        assert_eq!(c.parent(t, topics.iter()).map(|p| p.name.as_str()), Some("Games"));

        let said: HashMap<String, String> = c.passages(t).into_iter().map(|(n, text)| (c.title(n).to_string(), text)).collect();
        assert_eq!(said["Jan 1st, 2025"], "of Zelda2, too hard", "not the rent");
        assert_eq!(said["Jan 13th, 2025"], "[[Games/Zelda2]] / sold the cartridge / rent", "a word alone heads the next lines");
        assert_eq!((said["Games/Zelda2"].as_str(), said["Why zelda is hard"].as_str()), ("where the shrines are", "an article"));

        // Found by the model as well: then it has the notes of both.
        let mut topics = c.recall(&memory);
        c.add_own(&mut topics, &[Own { name: "games".into(), words: vec!["塞尔达".into()] }], &memory);
        assert_eq!((topics.len(), c.all_notes(&topics[0]).len()), (1, games.len() + 1));
        assert!(!topics[0].is_mine() && c.passages(&topics[0]).iter().any(|(_, text)| text.starts_with("塞尔达")));
        // One that has little to do with any other.
        c.add_own(&mut topics, &[Own { name: "Trips".into(), words: vec!["europe".into()] }], &memory);
        assert!(c.parent(&topics[1], topics.iter()).is_none());
    }

    #[tokio::test]
    async fn a_topic_of_the_user_is_described_once_for_the_same_words() {
        let (c, s, mut memory) = (zelda(), Script::default(), Memory::new("m"));
        for (words, asked) in [(["zelda"], 1), (["zelda"], 1), (["塞尔达"], 2)] {
            let mut list = TopicList::default();
            c.add_own(&mut list.topics, &[mine(&words)], &memory);
            describe_own(&c, &mut list, "Zelda2", &s, &mut memory).await.unwrap();
            assert_eq!((list.find("Zelda2").unwrap().about.as_str(), s.asked.lock().unwrap().len()), ("What I noted about it", asked));
        }
    }

    #[test]
    fn pages_of_the_users_topics_are_linked_from_the_list() {
        let link = "- Page: [[fireSeqSearchKnowledgeBase/Zelda2]]";
        let list = "- ## Records\n\t- **Tea**\n- ## Not used yet\n\t- x\n";
        let one = with_own_link(list, "Zelda2").unwrap();
        assert_eq!(one, format!("- ## Records\n\t- **Tea**\n- ## Your own topics\n\t{link}\n- ## Not used yet\n\t- x\n"));
        assert_eq!(with_own_link(&one, "Zelda2"), None);
        let two = with_own_link(&one.replace("topics\n", "topics\n  collapsed:: true\n"), "Go").unwrap();
        assert!(two.contains(&format!("topics\n  collapsed:: true\n\t- Page: [[fireSeqSearchKnowledgeBase/Go]]\n\t{link}\n- ## Not")), "{two}");
        let vault = with_own_link("---\na: b\n---\n\n## Records\n\n- **Tea**\n\n## Not used yet\n\n- x\n", "Zelda2").unwrap();
        assert_eq!(vault, format!("---\na: b\n---\n\n## Records\n\n- **Tea**\n\n## Your own topics\n\n{link}\n\n## Not used yet\n\n- x\n"));
        assert!(with_own_link(&vault, "Go").unwrap().contains(&format!("topics\n\n- Page: [[fireSeqSearchKnowledgeBase/Go]]\n{link}\n")));
    }
}
