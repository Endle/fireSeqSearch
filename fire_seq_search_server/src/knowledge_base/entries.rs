//! Builds the page of one topic, like the index at the back of a book: entries of a
//! few words, each with links to the notes it comes from, sorted into sections.
//!
//! Nothing is summarised. The model says in a few words what a passage mentions,
//! names the sections and files the entries; the links are added by code. A note that
//! gave no entry is listed at the end, so a mistake of the model hides nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use log::debug;
use regex::Regex;

use super::edits;
use super::memory::{text_key, KnownPage, Memory, Sections};
use super::repeats::{self, REPEATED};
use super::topics::{Ask, Corpus, Progress, Prompt, Topic, TopicList};

const PASSAGE_BATCH: usize = 8;
const MAX_ENTRIES_PER_PASSAGE: usize = 3;
/// For a whole note. An entry leads to a note and doesn't retell it, but a diary day can
/// be about several things.
const MAX_ENTRIES_PER_PAGE: usize = 3;
const MAX_ENTRIES_PER_DAY: usize = 6;
/// A list of trips or applications: each is looked for by its name.
const MAX_ENTRIES_PER_LOG: usize = 12;
const FILE_BATCH: usize = 25;
const MAX_SECTIONS: usize = 8;
/// For an answer that can't be used.
const TRIES: usize = 3;
const MAX_NAME_CHARS: usize = 50;
/// Twelve long words.
const MAX_ENTRY_CHARS: usize = 110;
/// A longer section is divided once more.
const LONG_SECTION: usize = 30;
/// Enough to name the sections; more entries than this are sampled.
const MAX_ENTRIES_CHARS: usize = 9000;
const LABELS_NAMED: usize = 8;
const OTHER: &str = "Other";
/// What the model calls a section for what fits nowhere, in lower case.
const LEFTOVERS: [&str; 7] = ["other", "others", "misc", "miscellaneous", "其他", "其它", "杂项"];
/// Of the title of a note, next to its entry.
const MAX_TITLE_CHARS: usize = 60;

pub struct TopicPage {
    /// As the server would have it.
    pub body: String,
    /// The titles of the topic's notes, in lowercase.
    notes: BTreeSet<String>,
}

pub struct Finished {
    pub body: String,
    pub entries: usize,
    /// Notes it leads to by an entry or as one of the user's pages.
    pub reached: usize,
    pub notes: usize,
}

impl TopicPage {
    /// Counts what is in the `body`, which can have the user's edits.
    pub fn finish(&self, mut body: String) -> Finished {
        let (entries, links) = edits::entries_and_links(&body);
        let (notes, reached) = (self.notes.len(), self.notes.iter().filter(|n| links.contains(*n)).count());
        // Without links, like the long lists on `Topic`. The panel shows these notes.
        body += &match notes - reached {
            0 => String::new(),
            1 => "- 1 more note has no entry\n".to_string(),
            n => format!("- {n} more notes have no entry\n"),
        };
        Finished { body, entries, reached, notes }
    }
}

/// Asks only about passages and entries `memory` doesn't know, and adds the answers.
/// `None` if there is no such topic.
pub async fn write<A: Ask>(
    corpus: &Corpus,
    list: &TopicList,
    name: &str,
    llm: &A,
    memory: &mut Memory,
    progress: Progress<'_>,
) -> Result<Option<TopicPage>, String> {
    let Some(topic) = list.find(name) else { return Ok(None) };
    let passages = corpus.passages(topic);
    let mut known = memory.pages.remove(name).unwrap_or_default();
    let w = Writer { c: corpus, t: topic, llm, progress };
    let page = w.run(&passages, &mut known).await;
    memory.pages.insert(name.to_string(), known);
    page.map(Some)
}

struct Passage<'a> {
    note: usize,
    key: String,
    text: &'a str,
}

struct Writer<'a, A: Ask> {
    c: &'a Corpus,
    t: &'a Topic,
    llm: &'a A,
    progress: Progress<'a>,
}

/// An entry as it goes onto the page. Whatever Logseq would act on is taken out: a
/// copied `TODO` would turn up in the user's task queries.
fn plain(entry: &str, topic: &str) -> Option<String> {
    lazy_static! {
        static ref TASK: Regex =
            Regex::new(r"^(TODO|DOING|DONE|LATER|NOW|WAITING|WAIT|IN-PROGRESS|CANCELED|CANCELLED)\b[\s:：]*").unwrap();
        static ref MARKUP: Regex = Regex::new(r"\[\[|\]\]|\(\(|\)\)|\{\{|\}\}|(^|\s)#+").unwrap();
        static ref PREFIX: Regex = Regex::new(r"^([^:：]{1,60})[:：]\s*(\S.*)$").unwrap();
        static ref WS: Regex = Regex::new(r"\s+").unwrap();
    }
    let trim = |s: &str| {
        let s = s.trim_matches([' ', '.', '。', '`', '*', '-']);
        // Quotes around all of it, but not those of a first word.
        let inside = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')).filter(|s| !s.contains('"'));
        inside.unwrap_or(s).to_string()
    };
    let mut s = trim(&MARKUP.replace_all(entry, "$1").replace("::", ":"));
    // "Hakobi: …" or "Hakobi/food: …" on every line of the page called Hakobi.
    if let Some(c) = PREFIX.captures(&s) {
        if c[1].split('/').next().unwrap_or_default().trim().to_lowercase() == topic.to_lowercase() {
            s = c[2].to_string();
        }
    }
    s = trim(&TASK.replace(&s, ""));
    s = WS.replace_all(&s, " ").into_owned();
    (!s.is_empty() && !says_none(&s)).then_some(s)
}

/// "None", also with the reason in front: "BookReview, not BlogDraft → None".
fn says_none(entry: &str) -> bool {
    let e = entry.to_lowercase();
    e == "none" || ["→ none", "-> none", "=> none"].iter().any(|n| e.ends_with(n))
}

/// `3 => a; b` lines as `(2, "a; b")`. Models also write `**3.** a; b`, or repeat the
/// title: `3. (Jan 5th, 2025) => a`.
fn answers(reply: &str) -> impl Iterator<Item = (usize, &str)> {
    lazy_static! {
        static ref LINE: Regex =
            Regex::new(r"^\W*(\d+)[\s*]*([.:：)])?[\s*]*(?:\([^=]*\)\s*)?(=>|->|→)?\s*(.*)$").unwrap();
    }
    reply.lines().filter_map(|l| {
        let c = LINE.captures(l)?;
        c.get(2).or(c.get(3))?; // or it is a sentence that starts with a number
        Some((c[1].parse::<usize>().ok()?.checked_sub(1)?, c.get(4)?.as_str().trim()))
    })
}

/// `2. Food` without the number.
fn without_number(line: &str) -> std::borrow::Cow<'_, str> {
    lazy_static! {
        static ref NUMBER: Regex = Regex::new(r"^\W*\d+[.)]\s+").unwrap();
    }
    NUMBER.replace(line, "")
}

/// `name: what belongs in it` lines. One without the second half is no section: a name
/// alone can be misread, and the model's own thoughts have none.
fn section_names(reply: &str) -> (Vec<String>, Vec<String>) {
    let (mut names, mut about) = (Vec::<String>::new(), Vec::new());
    for line in reply.lines() {
        let line = without_number(line);
        let Some((name, what)) = line.split_once([':', '：']) else { continue };
        let (Some(name), Some(what)) = (plain(name, ""), plain(what, "")) else { continue };
        let lower = name.to_lowercase();
        let double = names.iter().any(|n| n.to_lowercase() == lower);
        if !double && !LEFTOVERS.contains(&lower.as_str()) && name.chars().count() < MAX_NAME_CHARS {
            names.push(name);
            about.push(what);
        }
    }
    names.truncate(MAX_SECTIONS);
    about.truncate(MAX_SECTIONS);
    (names, about)
}

/// Sometimes the model thinks out loud instead, and is cut off: "The entries cover these
/// major themes: * Growing up** - turning thirty,". Those would be kept as names for good.
fn usable(s: &Sections) -> bool {
    let cut_off = |n: &String| n.contains("**") || n.ends_with([',', '，', '、']);
    s.names.len() > 1 && s.names.len() == s.about.len() && !s.names.iter().any(cut_off)
}

/// The same for the entries of one note: "The user wants me to condense these entries …".
fn usable_entries(entries: &[String]) -> bool {
    let is_entry = |e: &String| e.chars().count() <= MAX_ENTRY_CHARS && !e.ends_with([':', '：']);
    !entries.is_empty() && entries.iter().all(is_entry)
}

/// Evenly spread, so that the names fit the end of a long list as well.
fn sample<S: AsRef<str>>(entries: &[S]) -> String {
    let size: usize = entries.iter().map(|e| e.as_ref().chars().count() + 1).sum();
    let step = size.div_ceil(MAX_ENTRIES_CHARS).max(1);
    entries.iter().step_by(step).map(AsRef::as_ref).collect::<Vec<&str>>().join("\n")
}

impl<A: Ask> Writer<'_, A> {
    async fn run(&self, passages: &[(usize, String)], known: &mut KnownPage) -> Result<TopicPage, String> {
        let passages: Vec<Passage> = passages
            .iter()
            .map(|(n, text)| Passage { note: *n, key: text_key(self.c.title(*n), text), text })
            .collect();
        let keys: HashSet<&str> = passages.iter().map(|p| p.key.as_str()).collect();
        known.entries.retain(|k, _| keys.contains(k.as_str()));
        known.mentions.retain(|k, _| keys.contains(k.as_str()));

        let all: Vec<&Passage> = passages.iter().collect();
        self.read("Reading its notes", ENTRIES, &all, &mut known.entries).await?;
        // A lone "pet food pickup" among ten other to-dos is easily passed over. So a
        // note that gave nothing is read again, for a short mention only.
        let own = self.c.own_pages(self.t);
        let has_entry = |p: &&Passage| known.entries.get(&p.key).is_some_and(|e| !e.is_empty());
        let spoken: BTreeSet<usize> = all.iter().copied().filter(has_entry).map(|p| p.note).chain(own.iter().copied()).collect();
        let silent: Vec<&Passage> = all.iter().copied().filter(|p| !spoken.contains(&p.note)).collect();
        self.read("Looking for short mentions", MENTIONS, &silent, &mut known.mentions).await?;

        let mut said: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
        for p in &passages {
            for e in [&known.entries, &known.mentions].into_iter().filter_map(|m| m.get(&p.key)).flatten() {
                let entries = said.entry(p.note).or_default();
                if !entries.contains(&e.as_str()) && !says_none(e) {
                    entries.push(e);
                }
            }
        }
        let combined = self.combine(&said, &mut known.combined).await?;
        for (n, entries) in &combined {
            said.insert(*n, entries.iter().map(String::as_str).collect());
        }
        // Two notes can say the same.
        let mut found: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
        for (n, entries) in &said {
            for e in entries {
                found.entry(e).or_default().insert(*n);
            }
        }
        let mut entries: Vec<&str> = found.keys().copied().collect();
        entries.sort_by_key(|e| self.c.age(&found[e]));
        // One of them is filed for the whole group, if possible one that was filed before.
        let filed = known.sections.get("").map(|s| &s.filed);
        let was_filed = |e: &&&str| filed.is_some_and(|f| f.contains_key(**e));
        let repeats: BTreeMap<&str, (String, Vec<&str>)> = repeats::find(&entries)
            .into_iter()
            .filter_map(|g| Some((*g.1.iter().rev().find(was_filed).or(g.1.last())?, g)))
            .collect();
        let others: HashSet<&str> = repeats.iter().flat_map(|(one, g)| g.1.iter().filter(move |e| *e != one)).copied().collect();
        entries.retain(|e| !others.contains(e));

        let mut used = BTreeMap::new();
        let mut body = String::new();
        let rows = |entries: &[&str], indent: &str| -> String {
            entries.iter().map(|e| format!("{indent}- {e} {}\n", self.c.links(&found[e]))).collect()
        };
        for (section, inside) in self.divide("", &entries, &found, &mut known.sections, &mut used).await? {
            let (groups, inside): (Vec<&str>, Vec<&str>) = inside.into_iter().partition(|e| repeats.contains_key(e));
            let repeated: usize = groups.iter().map(|g| repeats[g].1.len()).sum();
            body += &format!("- ## {section} ({})\n", inside.len() + repeated);
            let parts = if inside.len() > LONG_SECTION {
                self.divide(&section, &inside, &found, &mut known.sections, &mut used).await?
            } else {
                Vec::new()
            };
            if parts.len() < 3 {
                body += &rows(&inside, "\t");
            } else {
                for (part, inside) in parts {
                    body += &format!("\t- **{part}** ({})\n{}", inside.len(), rows(&inside, "\t\t"));
                }
            }
            for (name, same) in groups.iter().map(|g| &repeats[g]) {
                let count = same.len();
                body += &format!("\t- **{REPEATED}{name}** ({count})\n\t  collapsed:: true\n{}", rows(same, "\t\t"));
            }
        }
        known.sections = used;

        let notes = self.c.all_notes(self.t).into_iter().map(|n| self.c.title(n).to_lowercase()).collect();
        let mut start = String::new();
        if !self.t.about.is_empty() {
            start += &format!("- {}\n", self.t.about);
        }
        if !own.is_empty() {
            start += &format!("- Your pages: {}\n", self.c.links(&own));
        }
        Ok(TopicPage { body: start + &body, notes })
    }

    /// Asks for the entries of the `passages` that `known` doesn't have, and adds them.
    async fn read(
        &self,
        step: &str,
        prompt: &str,
        passages: &[&Passage<'_>],
        known: &mut BTreeMap<String, Vec<String>>,
    ) -> Result<(), String> {
        let names: Vec<&str> = self.c.label_names(self.t).filter(|l| *l != self.t.name).take(LABELS_NAMED).collect();
        let also = if names.is_empty() { String::new() } else { format!(" It includes: {}.", names.join(", ")) };
        let system = prompt
            .replace("{topic}", &self.t.name)
            .replace("{about}", self.t.about.trim_end_matches('.'))
            .replace("{also}", &also);
        // The model sometimes skips a passage: ask again, once.
        for _ in 0..2 {
            let todo: Vec<&&Passage> = passages.iter().filter(|p| !known.contains_key(&p.key)).collect();
            let batches: Vec<_> = todo.chunks(PASSAGE_BATCH).collect();
            for (b, batch) in batches.iter().enumerate() {
                (self.progress)(step, b, batches.len());
                let texts: Vec<String> = batch
                    .iter()
                    .enumerate()
                    .map(|(k, p)| format!("{}. ({}) {}", k + 1, self.c.title(p.note), p.text))
                    .collect();
                let reply = self.llm.ask(&system, &texts.join("\n\n"), 700).await?;
                for (k, answer) in answers(&reply) {
                    let Some(p) = batch.get(k) else { continue };
                    let mut entries: Vec<String> = Vec::new();
                    for e in answer.split([';', '；']).filter_map(|e| plain(e, &self.t.name)) {
                        if !entries.contains(&e) && entries.len() < MAX_ENTRIES_PER_PASSAGE {
                            entries.push(e);
                        }
                    }
                    known.insert(p.key.clone(), entries);
                }
            }
        }
        Ok(())
    }

    /// A long note is read in parts, and each part gives entries of its own. So those of
    /// one note are looked at together, and replaced if there are too many. Returns only
    /// these notes. Without a usable answer a note keeps what it has.
    async fn combine(
        &self,
        said: &BTreeMap<usize, Vec<&str>>,
        known: &mut BTreeMap<String, Vec<String>>,
    ) -> Result<BTreeMap<usize, Vec<String>>, String> {
        let limit = |n: usize| match n {
            _ if self.c.is_clipped(n) => (1, ARTICLE),
            _ if self.c.is_day(n) => (MAX_ENTRIES_PER_DAY, DAY),
            _ if self.c.is_log(n) => (MAX_ENTRIES_PER_LOG, LOG),
            _ => (MAX_ENTRIES_PER_PAGE, PAGE),
        };
        let key = |n: usize, entries: &[&str]| text_key(self.c.title(n), &format!("{}\n{}", limit(n).0, entries.join("\n")));
        let many: Vec<(usize, &[&str], String)> = said
            .iter()
            .filter(|(n, entries)| entries.len() > limit(**n).0)
            .map(|(n, entries)| (*n, entries.as_slice(), key(*n, entries)))
            .collect();
        known.retain(|k, e| many.iter().any(|m| m.2 == *k && usable_entries(e)));
        let todo: Vec<_> = many.iter().filter(|m| !known.contains_key(&m.2)).collect();
        for (i, (n, entries, key)) in todo.iter().enumerate() {
            (self.progress)("Combining the entries of long notes", i, todo.len());
            let (max, kind) = limit(*n);
            let system = COMBINE
                .replace("{kind}", kind)
                .replace("{max}", &max.to_string())
                .replace("{topic}", &self.t.name)
                .replace("{title}", self.c.title(*n));
            // The same question gets the same answer, so it is asked in another order.
            let mut order = entries.to_vec();
            for _ in 0..TRIES {
                let reply = self.llm.ask(&system, &sample(&order), 60 + 40 * max as u32).await?;
                let mut fewer: Vec<String> = Vec::new();
                for e in reply.lines().filter_map(|l| plain(&without_number(l), &self.t.name)) {
                    if !fewer.contains(&e) {
                        fewer.push(e);
                    }
                }
                if usable_entries(&fewer) {
                    fewer.truncate(max);
                    known.insert(key.clone(), fewer);
                    break;
                }
                debug!("no usable entries for {}: {reply:?}", self.c.title(*n));
                order.rotate_left(entries.len() / TRIES);
            }
        }
        Ok(many.iter().filter_map(|(n, _, key)| Some((*n, known.get(key)?.clone()))).collect())
    }

    /// The entries in sections, each in the order they came. `within` is the section
    /// being divided, or `""` for the page. What was filed before stays where it is,
    /// until there is half as much again: then the sections are named anew.
    async fn divide<'e>(
        &self,
        within: &str,
        entries: &[&'e str],
        found: &BTreeMap<&str, BTreeSet<usize>>,
        before: &mut BTreeMap<String, Sections>,
        used: &mut BTreeMap<String, Sections>,
    ) -> Result<Vec<(String, Vec<&'e str>)>, String> {
        let mut s = before.remove(within).unwrap_or_default();
        let title = if within.is_empty() { self.t.name.clone() } else { format!("{}: {within}", self.t.name) };
        // "规模比2小很多" says little by itself. The title of its note tells more, even if it
        // is only a date: the entries of one day often belong together.
        let from = |e: &str| {
            let title: String = found[e].last().map_or("", |n| self.c.subject(*n)).chars().take(MAX_TITLE_CHARS).collect();
            format!("{e} (from \"{title}\")")
        };
        if !entries.is_empty() && (!usable(&s) || 2 * entries.len() >= 3 * s.named_at) {
            s = Sections { named_at: entries.len(), ..Default::default() };
            // The same question gets the same answer, so it is asked in another order.
            let mut order: Vec<String> = entries.iter().map(|e| from(e)).collect();
            for i in 0..TRIES {
                (self.progress)("Naming the sections", i, TRIES);
                let reply = self.llm.ask(&SECTIONS.replace("{topic}", &title), &sample(&order), 500).await?;
                let (names, about) = section_names(&reply);
                let pairs = names.into_iter().zip(about).filter(|(n, _)| *n != self.t.name && n != within);
                (s.names, s.about) = pairs.unzip();
                if usable(&s) {
                    break;
                }
                (s.names, s.about) = Default::default();
                debug!("no usable sections for {title}: {reply:?}");
                order.rotate_left(entries.len() / TRIES);
            }
        }
        s.filed.retain(|e, _| entries.contains(&e.as_str()));
        let list: Vec<String> = s.names.iter().zip(&s.about).map(|(n, what)| format!("- {n}: {what}")).collect();
        let system = FILE_ENTRIES.replace("{topic}", &title).replace("{sections}", &list.join("\n"));
        for size in [FILE_BATCH, FILE_BATCH / 2] {
            let todo: Vec<&str> = entries.iter().copied().filter(|e| !s.filed.contains_key(*e)).collect();
            if s.names.is_empty() || todo.is_empty() {
                break;
            }
            let batches: Vec<_> = todo.chunks(size).collect();
            for (b, batch) in batches.iter().enumerate() {
                (self.progress)("Filing the entries", b, batches.len());
                let numbered: Vec<String> = batch.iter().enumerate().map(|(k, e)| format!("{}. {}", k + 1, from(e))).collect();
                let reply = self.llm.ask(&system, &numbered.join("\n"), 700).await?;
                let mut lost = batch.len();
                let mut given: Vec<(usize, &str)> = answers(&reply).collect();
                if given.is_empty() && batch.len() == 1 {
                    given.push((0, reply.trim())); // one entry often gets an answer without a number
                }
                for (k, answer) in given {
                    let Some(entry) = batch.get(k) else { continue };
                    let answer = plain(answer, "").unwrap_or_default().to_lowercase();
                    let other = OTHER.to_string();
                    // Some answers repeat what belongs in the section.
                    let name = answer.split([':', '：']).next().unwrap_or_default().trim();
                    let to = s.names.iter().chain([&other]).find(|n| n.to_lowercase() == name);
                    if let Some(to) = to.cloned() {
                        s.filed.insert(entry.to_string(), to);
                        lost = lost.saturating_sub(1);
                    }
                }
                if lost > 0 {
                    debug!("{lost} of {} entries of {title} were not filed: {reply:?}", batch.len());
                }
            }
        }
        let other = OTHER.to_string();
        let sections = s
            .names
            .iter()
            .chain([&other])
            .map(|name| {
                let is_here = |e: &&&str| s.filed.get(**e).unwrap_or(&other) == name;
                (name.clone(), entries.iter().filter(is_here).copied().collect::<Vec<_>>())
            })
            .filter(|(_, inside)| !inside.is_empty())
            .collect();
        used.insert(within.to_string(), s);
        Ok(sections)
    }
}

// ---------------------------------------------------------------- the prompts

const ENTRIES: &str = r#"You make the index of one person's private notes, like the index at the back of a book. This part is about "{topic}": {about}.{also}
For each numbered passage, write index entries for what it says about this topic. An entry names the thing and what is said about it, in 3 to 12 words, for example "剑星：画面晃动" or "Costco card: price after renewal". Use the language and the names of the passage. Do not judge the writer, do not give advice, and do not add anything that is not in the passage. At most 3 entries for one passage, the most specific ones. Leave out everything that is not about "{topic}". If nothing in the passage is, write None.
Output one line per passage and nothing else: the number, "=>", and the entries separated by ";". For example:
1 => first entry; second entry
2 => None"#;

const MENTIONS: &str = r#"Each numbered passage is from one person's private notes and was filed under "{topic}": {about}.{also}
At first sight nothing in it is about that, but a short mention counts too, such as a single to-do. Copy the few words of the passage that have to do with "{topic}", 2 to 12 words, without changing them. At most 2 such mentions for one passage. Do not copy anything else. If there really is none, write None.
Output one line per passage and nothing else: the number, "=>", and the mentions separated by ";". For example:
1 => first mention
2 => None"#;

const COMBINE: &str = r#"The index entries below all come from one note, "{title}", and stand on a page about "{topic}". They are too many: an index leads to a note, it does not retell it. Replace them by at most {max} that say what the note is about, so that its owner recognises it. {kind}
An entry names a subject and what about it, in 3 to 12 words, for example "剑星：画面晃动" or "Costco card: price after renewal". Leave out single arguments and details. Never join two unrelated things in one entry, and do not add anything that is not in the entries. Use the language of the entries.
Output one entry per line and nothing else."#;

/// The `{kind}` of note.
const ARTICLE: &str = "The note is an article or a paper by someone else, and its title is shown already: do not repeat the title, but name what it talks about, not what it claims.";
const PAGE: &str = "If the note is about one thing, write one entry.";
const LOG: &str = "The note is a list of several things, such as trips, orders or experiments. Its owner looks for one of them by its name. So each entry names one or two of them and says what about them. An entry that only names a kind of thing, like \"orders\" or \"prices of parts\", is useless. Take the most important ones, and leave out the rest.";
const DAY: &str = "The note is a day in a diary, which can be about several unrelated things: each of them keeps an entry. Only join entries about the same thing.";

const SECTIONS: &str = r#"Below are the entries of one person's page about "{topic}", each with the note it is from. Name the 3 to 8 sections that a reader would look under. A section should hold several entries, and together they should cover nearly all. Use short plain names, in the language of most entries. A name alone can be misread, so say for each section what kind of thing belongs in it, in 5 to 15 words. Describe the kind, do not list single entries. Do not make a section for mixed or leftover things: those go under "Other" by themselves.
Output one section per line and nothing else, in the form: name: what belongs in it"#;

const FILE_ENTRIES: &str = r#"File each numbered entry of a page about "{topic}" under exactly one of these sections:
{sections}
A section holds only what its name says: file an entry there only if somebody who looks for it would open that section. Write "Other" for all the rest, even if that is many. Output one line per entry and nothing else, in the form: number => section"#;

/// All of them, in the order they are used. A later run asks only about what is new.
pub const PROMPTS: [Prompt; 5] = [
    Prompt { step: "Write the entries", when: "For what the notes of the topic say, 8 passages of about 600 characters at a time.", text: ENTRIES },
    Prompt { step: "Look for short mentions", when: "For the notes that gave no entry, 8 passages at a time.", text: MENTIONS },
    Prompt { step: "Combine the entries of long notes", when: "For each page with more than 3 entries, each article or paper with more than 1, each diary day with more than 6, and each page that lists things by date with more than 12.", text: COMBINE },
    Prompt { step: "Name the sections", when: "Once, with the entries, and once more for each section with more than 30 of them.", text: SECTIONS },
    Prompt { step: "File the entries", when: "For all entries, 25 at a time.", text: FILE_ENTRIES },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_base::topics;
    use std::sync::Mutex;

    fn day(i: usize, body: &str) -> (String, String) {
        (format!("journals/2025_{:02}_{:02}.md", i / 28 + 1, i % 28 + 1), body.to_string())
    }

    /// So that the walks are no repeats.
    const MET: [&str; 16] =
        ["Ada", "Ben", "Cleo", "Dan", "Eve", "Finn", "Gus", "Hana", "Ian", "Jo", "Kai", "Lena", "Max", "Nora", "Otto", "Pia"];

    /// `Pet` with 16 diary days, two pages of the user's, a price list that mentions
    /// it once, and a day that only talks about it.
    fn notes() -> Vec<(String, String)> {
        let mut files: Vec<_> = (0..16).map(|i| day(i, &format!("- [[Pet]] walk number {i} in the park with {}\n- paid the rent\n", MET[i]))).collect();
        files.push(day(20, "- the vet looked at her paw for a long time and found nothing at all\n"));
        files.push(("pages/Pet___food.md".into(), "- TODO buy the blue bag of food again, she liked it\n".into()));
        files.push(("pages/Pet___license.md".into(), "- silent page about the license and what it costs\n".into()));
        files.push(("pages/prices.md".into(), "- eggs are 3.69 this week at the market\n- toys\n\t- [[Pet]]\n- milk is 5.20\n".into()));
        files
    }

    /// Repeats the words of a passage as its entry, and files entries by their first word.
    #[derive(Default)]
    struct Script {
        asked: Mutex<Vec<(String, String)>>,
        /// Answers the filing question in a form nobody can read.
        garbled: bool,
        /// Thinks out loud when it is first asked for the sections.
        loud: bool,
        /// Answers it without a number if there is only one entry.
        bare: bool,
    }

    impl Script {
        fn asked(&self, prompt: &str) -> Vec<String> {
            self.asked.lock().unwrap().iter().filter(|a| a.0.starts_with(&prompt[..40])).map(|a| a.1.clone()).collect()
        }
    }

    impl Ask for Script {
        async fn ask(&self, system: &str, user: &str, _: u32) -> Result<String, String> {
            // What `/kb/prompts` shows is what is asked.
            let shown = topics::PROMPTS.iter().chain(&PROMPTS).any(|p| p.text.starts_with(&system[..40]));
            assert!(shown, "not in PROMPTS: {}", &system[..40]);
            self.asked.lock().unwrap().push((system.to_string(), user.to_string()));
            let numbered = |f: &dyn Fn(&str) -> String| {
                let line = |(k, l): (usize, &str)| format!("{} => {}", k + 1, f(l.split_once(". ").unwrap().1));
                user.lines().filter(|l| !l.is_empty()).enumerate().map(line).collect::<Vec<_>>().join("\n")
            };
            Ok(if system.starts_with(&ENTRIES[..40]) {
                numbered(&|l| {
                    let text = l.split_once(") ").unwrap().1;
                    if text.contains("silent") || text.contains("brief") { "None".into() } else { format!("Pet: {}", text.replace(';', ",")) }
                })
            } else if system.starts_with(&MENTIONS[..40]) {
                numbered(&|l| if l.contains("brief") { "brief pet food pickup".into() } else { "None".into() })
            } else if system.starts_with(&COMBINE[..40]) {
                assert!(!system.contains('{'), "{system}");
                let max: usize = system.split("at most ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
                let first = self.asked(COMBINE).iter().filter(|u| u.lines().count() == user.lines().count()).count() == 1;
                if self.garbled {
                    "- \n".into()
                } else if self.loud && first {
                    format!("The user wants me to replace these {} entries. Let me think about what the note is about, and which of them belong together.\n\nThinking:", user.lines().count())
                } else { (0..=max).map(|i| format!("{}. Pet: part {i} of {}\n", i + 1, user.lines().count())).collect() }
            } else if system.starts_with(&SECTIONS[..40]) {
                if self.loud && self.asked(SECTIONS).len() == 1 {
                    return Ok("The entries cover these major themes:\n\n*   **Growing up/time** - adult, turning thirty,".to_string());
                }
                "1. Walks: going out with the dog\n- Other: the rest\nPet: all about her\nwalks: again\n**Shopping：** food and toys\n其他：零散".to_string()
            } else if system.starts_with(&FILE_ENTRIES[..40]) {
                if self.garbled {
                    return Ok("I would put them all under Walks".to_string());
                }
                if self.bare && !user.contains('\n') {
                    return Ok("Other".to_string());
                }
                numbered(&|l| if l.contains("walk") { "Walks" } else if l.contains("buy") { "shopping: food and toys" } else { "Other" }.into())
            } else if system.starts_with("Each numbered") {
                (1..=10).map(|i| format!("{i} => Pet\n")).collect()
            } else if system.starts_with("You see excerpts") {
                "ABOUT: What my dog does.\nKIND: personal".to_string()
            } else if system.starts_with("Some of these") {
                "none".to_string()
            } else {
                "yes".to_string()
            })
        }
    }

    async fn page(files: &[(String, String)], s: &Script, memory: &mut Memory) -> Finished {
        let c = Corpus::from_notes(files.iter().cloned());
        let list = topics::build(&c, s, memory, &|_, _, _| {}).await.unwrap();
        let page = write(&c, &list, "Pet", s, memory, &|_, _, _| {}).await.unwrap().unwrap();
        page.finish(page.body.clone())
    }

    #[test]
    fn an_entry_starts_no_task_link_tag_or_property_in_logseq() {
        let p = |s: &str| plain(s, "Pet").unwrap_or_default();
        assert_eq!(p("TODO buy [[Pet/food]] for #dogs"), "buy Pet/food for dogs");
        assert_eq!(p("Pet/health: DONE see the vet."), "see the vet");
        assert_eq!(p("pet：喜欢黄瓜。"), "喜欢黄瓜");
        assert_eq!(p("price:: 72.17"), "price: 72.17");
        assert_eq!(p("Petrol: 30L, C# book"), "Petrol: 30L, C# book");
        assert_eq!((p("\"down\" learned at last"), p("\"down\"")), ("\"down\" learned at last".into(), "down".into()));
        assert_eq!((p("BookReview, not Pet → None"), p("None of them fits")), ("".into(), "None of them fits".into()));
        assert_eq!((p("None"), p(" - "), p("Pet:")), ("".into(), "".into(), "Pet:".into()));
    }

    #[test]
    fn replies_are_read_in_all_their_forms() {
        let a: Vec<_> = answers("1 => a; b\n**2.** c\n3. (Jan 5th, 2025) => d => e\n4: f\n\nnote\n5 dogs\n0 => x").collect();
        assert_eq!(a, [(0, "a; b"), (1, "c"), (2, "d => e"), (3, "f")]);
        let (names, about) = section_names("1. Walks: in the park\n- **Food**: brands\nOther: rest\nfood: again\nToys\n2) 健康：看病：吃药\n**Gym:** hours\n其他：零散");
        assert_eq!(names, ["Walks", "Food", "健康", "Gym"]);
        assert_eq!(about, ["in the park", "brands", "看病：吃药", "hours"]);
    }

    #[tokio::test]
    async fn every_note_is_on_the_page_and_only_what_is_about_the_topic_is_read() {
        let s = Script::default();
        let page = page(&notes(), &s, &mut Memory::default()).await;
        assert_eq!((page.reached, page.notes), (20, 20));
        let c = Corpus::from_notes(notes());
        for n in 0..20 {
            assert!(page.body.contains(&format!("[[{}]]", c.title(n))), "{} is missing:\n{}", c.title(n), page.body);
        }
        let read = s.asked(ENTRIES).join("\n");
        assert!(!read.contains("rent") && !read.contains("eggs") && !read.contains("milk"), "{read}");
        assert!(read.contains("toys") && read.contains("the vet looked"), "{read}");
        assert!(page.body.starts_with("- What my dog does\n- Your pages: [[Pet/food]] [[Pet/license]]\n- ## Walks (16)\n"), "{}", page.body);
        assert!(page.body.contains("- ## Shopping (1)\n\t- buy the blue bag of food again, she liked it [[Pet/food]]\n"), "{}", page.body);
        // The newest day comes first.
        assert!(page.body.find("walk number 15").unwrap() < page.body.find("walk number 2 ").unwrap());
    }

    #[tokio::test]
    async fn notes_without_an_entry_are_read_again_and_then_listed() {
        let mut files = notes();
        files.push(day(30, "- [[Pet]] silent\n"));
        files.push(day(31, "- rent, milk, brief pet food pickup, eggs, and a call to the bank\n"));
        let s = Script::default();
        let page = page(&files, &s, &mut Memory::default()).await;
        assert_eq!((page.reached, page.notes), (21, 22));
        // Only those two notes: the user's own silent page is linked anyway.
        let again = s.asked(MENTIONS).join("\n");
        assert!(again.contains("1. (Feb 3rd, 2025)") && again.contains("2. (Feb 4th, 2025)") && !again.contains("3. "), "{again}");
        assert!(page.body.contains("\t- brief pet food pickup [[Feb 4th, 2025]]\n"), "{}", page.body);
        assert!(page.body.ends_with("- 1 more note has no entry\n"), "{}", page.body);
    }

    #[tokio::test]
    async fn a_second_run_only_asks_about_what_is_new() {
        let mut memory = Memory::default();
        let first = page(&notes(), &Script::default(), &mut memory).await;
        let s = Script::default();
        assert_eq!(page(&notes(), &s, &mut memory).await.body, first.body);
        assert!(s.asked.lock().unwrap().is_empty());

        let mut files = notes();
        files.push(day(31, "- [[Pet]] a late walk under the stars\n"));
        let second = page(&files, &s, &mut memory).await;
        assert_eq!((s.asked(ENTRIES).len(), s.asked(SECTIONS).len(), s.asked(FILE_ENTRIES).len()), (1, 0, 1));
        assert_eq!(s.asked(FILE_ENTRIES), ["1. Pet a late walk under the stars (from \"Feb 4th, 2025\")"]);
        assert!(second.body.contains("- ## Walks (17)\n\t- Pet a late walk under the stars [[Feb 4th, 2025]]\n"), "{}", second.body);

        files.push(day(32, "- [[Pet]] something else entirely happened to her today\n"));
        let s = Script { bare: true, ..Default::default() };
        page(&files, &s, &mut memory).await;
        page(&files, &s, &mut memory).await;
        assert_eq!(s.asked(FILE_ENTRIES), ["1. Pet something else entirely happened to her today (from \"Feb 5th, 2025\")"]);

        memory.forget_page("Pet");
        let s = Script::default();
        page(&files, &s, &mut memory).await;
        assert_eq!((s.asked(ENTRIES).len(), s.asked("Each numbered text is a page, or part of a page").len()), (3, 0));
    }

    #[tokio::test]
    async fn repeats_are_folded_at_the_end_of_their_section() {
        let mut files = notes();
        files.extend((0..9).map(|i| day(40 + i, &format!("- [[Pet]] walk number {i} round the block\n"))));
        let mut memory = Memory::default();
        let s = Script::default();
        let first = page(&files, &s, &mut memory).await;
        let fold = "\t- **Repeated: Pet walk number round the block** (9)\n\t  collapsed:: true\n\t\t- Pet walk number 8 round the block [[";
        assert!(first.body.contains("- ## Walks (25)\n\t- Pet walk number 15 in") && first.body.contains(fold), "{}", first.body);
        assert!(first.body.find("with Ada").unwrap() < first.body.find(fold).unwrap());
        assert_eq!((first.entries, first.reached, first.notes), (19 - 1 + 9 + 1, 29, 29));
        // One stands for all when they are filed.
        assert_eq!(s.asked(FILE_ENTRIES).join("\n").matches("round the block").count(), 1);

        // Another one joins them without a question about its place.
        files.push(day(50, "- [[Pet]] walk number 9 round the block\n"));
        let s = Script::default();
        let second = page(&files, &s, &mut memory).await;
        assert!(second.body.contains("round the block** (10)\n") && s.asked(FILE_ENTRIES).is_empty(), "{}", second.body);

        // The user opened the fold, and deleted a line of it.
        let yours = first.body.replace("\t  collapsed:: true\n", "");
        let line = yours.lines().find(|l| l.contains("number 4 round")).unwrap();
        let merged = edits::merge(&first.body, &yours.replace(&format!("{line}\n"), ""), &second.body, false);
        assert!(merged.contains("round the block** (9)\n\t\t- Pet walk number 9 round") && !merged.contains("number 4 round"), "{merged}");
        assert_eq!(edits::count(&first.body, &yours), 0);
    }

    #[tokio::test]
    async fn entries_that_could_not_be_filed_are_shown_and_asked_about_next_time() {
        let mut memory = Memory::default();
        let bad = Script { garbled: true, ..Default::default() };
        let first = page(&notes(), &bad, &mut memory).await;
        assert!(first.body.contains("- ## Other (19)\n") && !first.body.contains("## Walks"), "{}", first.body);
        assert_eq!(bad.asked(FILE_ENTRIES).len(), 1 + 2); // all at once, then in smaller parts
        let second = page(&notes(), &Script::default(), &mut memory).await;
        assert!(second.body.contains("- ## Walks (16)\n"), "{}", second.body);
    }

    #[test]
    fn long_lists_are_sampled_to_the_end() {
        let entries: Vec<String> = (0..2000).map(|i| format!("entry number {i:04}")).collect();
        let s = sample(&entries.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(s.chars().count() <= MAX_ENTRIES_CHARS && s.contains("number 199"));
    }

    #[tokio::test]
    async fn thinking_out_loud_gives_no_sections() {
        let s = Script { loud: true, ..Default::default() };
        let mut memory = Memory::default();
        let body = page(&notes(), &s, &mut memory).await.body;
        assert!(body.contains("- ## Walks (16)\n") && !body.contains("themes") && !body.contains("Growing"), "{body}");
        let asked = s.asked(SECTIONS);
        assert!(asked.len() == 2 && asked[0] != asked[1], "{asked:?}");

        // Names from an earlier version, which have no explanation, are not kept either.
        let sections = memory.pages.get_mut("Pet").unwrap().sections.get_mut("").unwrap();
        sections.names = vec!["The entries cover these major themes".into(), "Growing up/time".into()];
        sections.about.clear();
        let s = Script::default();
        assert_eq!(page(&notes(), &s, &mut memory).await.body, body);
        assert_eq!(s.asked(SECTIONS).len(), 1);
    }

    #[tokio::test]
    async fn a_long_note_gets_few_entries() {
        let long = |what: &str, n: usize| (0..n).map(|i| format!("- {what} {i} {}\n", "x".repeat(590))).collect::<String>();
        let mut files = notes();
        files.push(("pages/Pet___diary.md".into(), long("page", 4)));
        files.push(("pages/Pet___toys.md".into(), long("toy", 3)));
        files.push(("pages/Pet___trips.md".into(), long("trip on [[Jan 5th, 2025]]", 14)));
        files.push(("pages/Pet___@Barker.md".into(), long("not by Zotero", 1)));
        files.push(("pages/Pet___clip.md".into(), format!("---\nsource: https://example.org/a\n---\n{}", long("article", 2))));
        // The line of the label makes one more.
        files.push(day(31, &format!("- [[Pet]]\n{}", long("day", 6).replace("- ", "\t- "))));
        files.push(day(32, &format!("- [[Pet]]\n{}", long("short day", 5).replace("- ", "\t- "))));
        let mut memory = Memory::default();
        let s = Script::default();
        let first = page(&files, &s, &mut memory).await;
        let of = |title: &str| first.body.lines().filter(|l| l.trim_start().starts_with("- ") && !l.contains("Your pages") && l.contains(&format!("[[{title}]]"))).count();
        assert_eq!((of("Pet/diary"), of("Pet/toys"), of("Pet/clip"), of("Pet/trips")), (3, 3, 1, 12));
        let told = |of: &str| s.asked.lock().unwrap().iter().any(|(system, _)| system.contains(of) && system.contains(LOG));
        assert!(told("\"Pet/trips\"") && !told("\"Pet/diary\""));
        assert_eq!((of("Feb 4th, 2025"), of("Feb 5th, 2025")), (6, 6));
        assert!(first.body.contains("- part 0 of 7 [[Feb 4th, 2025]]\n") && !first.body.contains(" of 6 "));
        assert_eq!(s.asked(COMBINE).len(), 4);
        assert_eq!((first.reached, first.notes), (27, 27));

        let again = Script::default();
        assert_eq!(page(&files, &again, &mut memory).await.body, first.body);
        assert!(again.asked.lock().unwrap().is_empty());

        // Thinking out loud is no entry, neither now nor from an earlier version.
        let s = Script { loud: true, ..Default::default() };
        let mut other = Memory::default();
        assert_eq!(page(&files, &s, &mut other).await.entries, first.entries);
        assert_eq!(s.asked(COMBINE).len(), 8);
        let kept = other.pages.get_mut("Pet").unwrap().combined.values_mut().next().unwrap();
        kept[0] = "Thinking:".into();
        let s = Script::default();
        assert!(!page(&files, &s, &mut other).await.body.contains("Thinking") && s.asked(COMBINE).len() == 1);

        // The same text turns out to be an article.
        for f in files.iter_mut().filter(|f| f.0.ends_with("___diary.md")) {
            f.1 = format!("---\nsource: https://example.org/b\n---\n{}", f.1);
        }
        let less = page(&files, &again, &mut memory).await;
        assert_eq!(less.body.matches("[[Pet/diary]]").count(), 2, "one entry, and the link at the top");

        // No usable answer: nothing is lost, and the next run asks again.
        let s = Script { garbled: true, ..Default::default() };
        let mut memory = Memory::default();
        let all = page(&files, &s, &mut memory).await;
        assert!(all.entries > first.entries && memory.pages["Pet"].combined.is_empty());
    }
}
