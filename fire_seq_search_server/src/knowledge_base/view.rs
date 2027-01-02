//! What the panel shows: the topic list, and one topic with its notes and its
//! page. It is put together from the notes, the remembered answers and the generated
//! pages, so it is there at once: no model is asked.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use regex::Regex;

use super::edits::Edits;
use super::memory::{text_key, Memory};
use super::obsidian;
use super::own::Own;
use super::repeats::REPEATED;
use super::topics::{Corpus, Kind, SubTopic, Topic};
use super::KB_NAMESPACE;
use crate::word_search::has_word;

const SNIPPET_CHARS: usize = 300;
const OWN_PAGES: &str = "Your pages";
/// Headed the notes without an entry, until 2027-01-01.
const NOTHING_FOUND: &str = "Nothing found in these notes";

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct TopicRow {
    pub name: String,
    /// The section of the `Topic` page. `None` if it is no longer listed there and
    /// only its page is left.
    pub(super) kind: Option<Kind>,
    pub notes: Option<usize>,
    pub page: bool,
    pub subs: Vec<SubRow>,
    /// What its notes have, if the user defined it.
    pub words: Vec<String>,
    /// The topic that most of its notes are in as well, for one that only the user defined.
    pub under: Option<String>,
}

/// A sub-topic, like `Train` in `Travel`. Biggest first.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SubRow {
    pub name: String,
    pub notes: usize,
}

#[derive(Debug, serde::Serialize)]
pub struct TopicView {
    pub name: String,
    /// Only the notes of this sub-topic are in the `list`, and `page` is left out.
    pub sub: Option<String>,
    pub notes: usize,
    /// Those at every level. Empty for a sub-topic.
    pub subs: Vec<SubRow>,
    /// Pages first, the topic's own before others, then diary days, newest first.
    pub list: Vec<NoteRow>,
    pub page: Option<PageView>,
    /// What its notes have, if the user defined it. Of a sub-topic its label, by which it can
    /// become a topic of the user.
    pub words: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct NoteRow {
    pub title: String,
    /// Of a diary day, like `2026-12-31`.
    pub date: Option<String>,
    /// What the note says about the topic, in the user's words.
    pub snippet: String,
}

#[derive(Debug, serde::Serialize)]
pub struct PageView {
    pub title: String,
    /// The day, like `2026-12-31`.
    pub written: String,
    /// Notes the topic got since then.
    pub fresh: usize,
    /// Lines changed by hand, also before that. 0 if that can't be told.
    pub edited: usize,
    /// They stay when it is written again. If not, it can't be told whether there are any.
    pub keeps_edits: bool,
    /// Why the server won't write it again, if it won't.
    pub fixed: Option<&'static str>,
    pub sections: Vec<Section>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Section {
    pub name: String,
    /// Its entries say the same again and again.
    pub repeated: bool,
    pub entries: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Entry {
    pub text: String,
    /// Titles of notes.
    pub notes: Vec<String>,
}

/// A generated page as it is in the graph.
pub struct PageText {
    pub text: String,
    pub written: String,
    /// The page as the server would have it, without any edits. `None` if that isn't known.
    pub original: Option<String>,
    /// Written in the form of `entries.rs`, so the server may replace it.
    pub ours: bool,
}

pub struct Snapshot {
    corpus: Corpus,
    topics: Vec<Topic>,
    /// Those on the `Topic` page, with their notes.
    listed: Vec<(usize, BTreeSet<usize>)>,
    /// Notes by their title in lowercase.
    titles: HashMap<String, usize>,
    /// Topic → the texts its page was made from, by `text_key`.
    read: HashMap<String, HashSet<String>>,
    /// By the name of their topic.
    subs: HashMap<String, Vec<SubTopic>>,
}

impl Snapshot {
    /// `own` are the topics that the user defined.
    pub fn new(corpus: Corpus, memory: &Memory, own: &[Own]) -> Self {
        let mut topics = corpus.recall(memory);
        corpus.add_own(&mut topics, own, memory);
        let titles = (0..corpus.len()).map(|n| (corpus.title(n).to_lowercase(), n)).collect();
        let read = memory.pages.iter().map(|(name, p)| (name.clone(), p.entries.keys().cloned().collect())).collect();
        let subs = topics.iter().map(|t| (t.name.clone(), corpus.sub_topics(t))).collect();
        let all = topics.iter().enumerate().filter(|(_, t)| corpus.is_listed(t));
        let listed = all.map(|(i, t)| (i, corpus.all_notes(t))).collect();
        Snapshot { corpus, topics, listed, titles, read, subs }
    }

    /// The topics on the `Topic` page, and the `pages` of topics that are no longer on it.
    pub fn topics(&self, pages: &[String]) -> Vec<TopicRow> {
        let count = |t: &Topic| self.corpus.all_notes(t).len();
        let listed: Vec<&Topic> = self.topics.iter().filter(|t| self.corpus.is_listed(t)).collect();
        let gone = pages.iter().filter(|p| !listed.iter().any(|t| t.name == **p)).map(|p| TopicRow {
            name: p.clone(),
            kind: None,
            notes: self.topics.iter().find(|t| t.name == *p).map(count),
            page: true,
            subs: self.sub_rows(p),
            words: Vec::new(),
            under: None,
        });
        let row = |t: &&Topic| TopicRow {
            name: t.name.clone(),
            kind: (!t.is_mine()).then_some(t.kind),
            notes: Some(count(t)),
            page: pages.contains(&t.name),
            subs: self.sub_rows(&t.name),
            words: t.words.clone(),
            under: t.is_mine().then(|| self.corpus.parent(t, listed.iter().copied())).flatten().map(|p| p.name.clone()),
        };
        listed.iter().map(row).chain(gone).collect()
    }

    pub fn corpus(&self) -> &Corpus {
        &self.corpus
    }

    /// Whether the panel has a topic of this name already.
    pub fn has_topic(&self, name: &str) -> bool {
        self.listed.iter().any(|(t, _)| self.topics[*t].name.to_lowercase() == name.trim().to_lowercase())
    }

    /// The topics of notes that a search found, the likeliest first. Each note votes for its
    /// topics, the better it was found the more. `found` has their paths, best first. A
    /// question with a word of a topic of the user is about that.
    pub fn topics_of(&self, question: &str, found: &[String]) -> Vec<String> {
        let question = question.to_lowercase();
        let named = |t: usize| self.topics[t].words.iter().any(|w| has_word(&question, w));
        let mut votes: HashMap<usize, f32> = HashMap::new();
        for (rank, path) in found.iter().map(|p| p.replace('\\', "/")).enumerate() {
            let Some(n) = (0..self.corpus.len()).find(|&n| self.corpus.rel_path(n) == path) else { continue };
            for (t, _) in self.listed.iter().filter(|(_, notes)| notes.contains(&n)) {
                *votes.entry(*t).or_default() += 1.0 / (1.0 + rank as f32);
            }
        }
        let mut best: Vec<(usize, f32)> = votes.into_iter().collect();
        best.sort_by(|a, b| named(b.0).cmp(&named(a.0)).then(b.1.total_cmp(&a.1)).then(a.0.cmp(&b.0)));
        best.into_iter().map(|(t, _)| self.topics[t].name.clone()).collect()
    }

    /// `None` if there is neither a topic nor a page of this name.
    pub fn topic(&self, name: &str, page: Option<PageText>) -> Option<TopicView> {
        let topic = self.topics.iter().find(|t| t.name == name);
        if topic.is_none() && page.is_none() {
            return None;
        }
        let passages = topic.map(|t| self.corpus.passages(t)).unwrap_or_default();
        let read = |n: usize, text: &str| {
            self.read.get(name).is_some_and(|r| r.contains(&text_key(self.corpus.title(n), text)))
        };
        let unread: BTreeSet<usize> = passages.iter().filter(|(n, text)| !read(*n, text)).map(|p| p.0).collect();
        let own = topic.map(|t| self.corpus.own_pages(t)).unwrap_or_default();
        let notes = topic.map(|t| self.corpus.all_notes(t)).unwrap_or_default();
        let page = page.map(|p| self.page(name, p, topic.is_some(), &notes, &unread));

        // A page can lead to notes that are not, or no longer, in the topic.
        let on_page = page.iter().flat_map(|p| &p.sections).flat_map(|s| &s.entries).flat_map(|e| &e.notes);
        let all: BTreeSet<usize> = on_page.filter_map(|t| self.find(t)).chain(notes.iter().copied()).collect();
        let list = self.rows(all, |n| own.contains(&n), passages);
        let notes = if topic.is_some() { notes.len() } else { list.len() };
        let words = topic.map_or(Vec::new(), |t| t.words.clone());
        Some(TopicView { name: name.to_string(), sub: None, notes, subs: self.sub_rows(name), list, page, words })
    }

    /// The notes of a sub-topic, with what they say about that.
    pub fn sub_topic(&self, name: &str, sub: &str) -> Option<TopicView> {
        let s = self.subs.get(name)?.iter().find(|s| s.name == sub)?;
        let list = self.rows(s.notes.clone(), |n| self.corpus.is_under(n, s), self.corpus.sub_passages(s));
        let words = self.topics.iter().find(|t| t.name == name).map(|t| self.corpus.sub_label(t, s)).into_iter().collect();
        let (name, sub) = (name.to_string(), Some(sub.to_string()));
        Some(TopicView { name, sub, notes: list.len(), subs: Vec::new(), list, page: None, words })
    }

    fn sub_rows(&self, topic: &str) -> Vec<SubRow> {
        let row = |s: &SubTopic| SubRow { name: s.name.clone(), notes: s.notes.len() };
        self.subs.get(topic).into_iter().flatten().map(row).collect()
    }

    /// Pages first, those that are `own` before the others, then diary days, newest first.
    fn rows(&self, notes: BTreeSet<usize>, own: impl Fn(usize) -> bool, passages: Vec<(usize, String)>) -> Vec<NoteRow> {
        let mut said: BTreeMap<usize, String> = BTreeMap::new();
        for (n, text) in passages {
            let s = said.entry(n).or_default();
            if s.chars().count() < SNIPPET_CHARS {
                *s += if s.is_empty() { "" } else { " / " };
                *s += &text;
            }
        }
        let (mut pages, mut days): (Vec<usize>, Vec<usize>) = notes.into_iter().partition(|&n| self.corpus.date(n).is_none());
        pages.sort_by_key(|&n| !own(n));
        days.reverse();
        let row = |n: usize| NoteRow {
            title: self.corpus.title(n).to_string(),
            date: self.corpus.date(n),
            snippet: said.get(&n).map_or(self.corpus.start_of(n), String::as_str).chars().take(SNIPPET_CHARS).collect(),
        };
        pages.into_iter().chain(days).map(row).collect()
    }

    fn find(&self, title: &str) -> Option<usize> {
        self.titles.get(&title.to_lowercase()).copied()
    }

    /// `unread` are the notes that say something the page was not made from.
    fn page(&self, name: &str, p: PageText, is_topic: bool, notes: &BTreeSet<usize>, unread: &BTreeSet<usize>) -> PageView {
        let vault = self.corpus.obsidian;
        let outline = if vault { obsidian::outline(&p.text) } else { p.text.clone() };
        let mut sections = sections(&outline, name, vault, |title| self.find(title).is_some());
        for title in sections.iter_mut().flat_map(|s| &mut s.entries).flat_map(|e| &mut e.notes) {
            if let Some(n) = self.find(title) {
                *title = self.corpus.title(n).to_string(); // the user may have typed it in lowercase
            }
        }
        let fresh = if p.ours {
            let known: BTreeSet<usize> =
                links(p.original.as_ref().unwrap_or(&p.text), vault).iter().filter_map(|t| self.find(t)).collect();
            notes.difference(&known).filter(|n| unread.contains(n)).count()
        } else {
            // It never listed the notes it left out. So only what is newer for sure.
            notes.iter().filter(|&&n| self.corpus.date(n).is_some_and(|d| d > p.written)).count()
        };
        PageView {
            title: format!("{KB_NAMESPACE}/{name}"),
            edited: p.original.as_ref().map_or(0, |o| Edits::find(o, &p.text, vault).count()),
            keeps_edits: p.original.is_some(),
            written: p.written,
            fresh,
            fixed: if !p.ours {
                Some("From an earlier version, so it is never replaced.")
            } else if !is_topic {
                Some("No longer a topic, so it can’t be written again.")
            } else {
                None
            },
            sections,
        }
    }
}

lazy_static! {
    static ref LINK: Regex = Regex::new(r"\[\[([^\[\]]+)\]\]").unwrap();
    pub(super) static ref PROPERTY: Regex = Regex::new(r"^[A-Za-z][\w/-]*::(\s|$)").unwrap();
    /// After a heading.
    pub(super) static ref COUNT: Regex = Regex::new(r"\s*[（(]\d+[)）]$").unwrap();
    pub(super) static ref LINKS_AT_END: Regex = Regex::new(r"[\s·]*(\[\[[^\[\]]+\]\]\s*)+$").unwrap();
}

pub(super) fn links(text: &str, obsidian: bool) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for c in LINK.captures_iter(text) {
        let target = if obsidian { obsidian::target(&c[1]) } else { &c[1] };
        if !found.iter().any(|f| f == target) {
            found.push(target.to_string());
        }
    }
    found
}

/// The blocks of an outline as `(depth, text)`, without their properties.
fn blocks(outline: &str) -> Vec<(usize, String)> {
    let mut found: Vec<(usize, String)> = Vec::new();
    for line in outline.lines() {
        let text = line.trim_start();
        if let Some(start) = text.strip_prefix("- ").or((text == "-").then_some("")) {
            let start = if PROPERTY.is_match(start) { "" } else { start };
            found.push((line.len() - text.len(), start.trim_end().to_string()));
        } else if let Some((_, block)) = found.last_mut().filter(|_| !text.is_empty() && !PROPERTY.is_match(text)) {
            *block += " ";
            *block += text.trim_end();
        }
    }
    found
}

/// Words without markup.
pub(super) fn plain(text: &str) -> String {
    LINK.replace_all(text, "$1").replace("**", "").trim_matches([' ', '·', '—', ':', '：', obsidian::NO_BULLET]).to_string()
}

/// In a vault the user can also make one of the first level.
pub(super) fn section_title(text: &str) -> Option<&str> {
    text.strip_prefix("## ").or_else(|| text.strip_prefix("# "))
}

/// The sections of a generated page with their entries, as the user left them. Reads
/// what `entries.rs` writes, and also other pages where a line ends in links to notes.
/// The notes without an entry are left out. A heading that links to a page leads there,
/// if the page `exists`.
fn sections(outline: &str, topic: &str, obsidian: bool, exists: impl Fn(&str) -> bool) -> Vec<Section> {
    let name = |text: &str| plain(&COUNT.replace(text.trim_start_matches('#'), ""));
    let blocks = blocks(outline);
    let mut found: Vec<Section> = Vec::new();
    let mut add = |section: &str, entry: Entry| match found.iter_mut().find(|s| s.name == section) {
        Some(s) => s.entries.push(entry),
        None => found.push(Section {
            name: section.to_string(),
            repeated: section.contains(&format!("· {REPEATED}")),
            entries: vec![entry],
        }),
    };
    let itself = |title: String| Entry { text: title.clone(), notes: vec![title] };
    let mut heading = topic.to_string();
    let mut part: Option<(usize, String)> = None;
    let mut i = 0;
    while let Some((depth, text)) = blocks.get(i) {
        let end = blocks.iter().skip(i + 1).position(|(d, _)| d <= depth).map_or(blocks.len(), |k| i + 1 + k);
        let here = links(text, obsidian);
        i += 1;
        if let Some(title) = section_title(text) {
            if title.starts_with(NOTHING_FOUND) {
                i = end;
                continue;
            }
            heading = name(title);
            part = None;
            here.into_iter().filter(|l| exists(l)).for_each(|l| add(&heading, itself(l)));
        } else if text.starts_with(OWN_PAGES) {
            here.into_iter().for_each(|l| add(OWN_PAGES, itself(l)));
        } else if here.is_empty() {
            if end > i {
                part = Some((*depth, format!("{heading} · {}", name(text)))); // a long section has parts
            }
        } else {
            let section = match &part {
                Some((d, part)) if d < depth => part.clone(),
                _ => heading.clone(),
            };
            let words = plain(&LINKS_AT_END.replace(text, ""));
            let mut notes = here;
            for l in blocks[i..end].iter().flat_map(|(_, t)| links(t, obsidian)) {
                if !notes.contains(&l) {
                    notes.push(l);
                }
            }
            add(&section, Entry { text: if words.is_empty() { notes.join(", ") } else { words }, notes });
            i = end;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::memory::{KnownPage, KnownTopic};
    use super::*;

    const WALK: &str = "we walked along the river for an hour and came back with very wet shoes";

    /// Sixteen days labelled `Pet`, a page under it, and a day that only talks about it.
    fn notes() -> (Corpus, Memory) {
        let mut files: Vec<(String, String)> = (1..=16)
            .map(|d| (format!("journals/2026_01_{d:02}.md"), format!("- rent paid\n- [[Pet]] walk number {d} in the park\n- called home")))
            .collect();
        files.push(("journals/2026_02_01.md".into(), format!("- {WALK}")));
        files.push(("pages/Pet___food.md".into(), "- the blue bag, 90 g a day, mixed with water".into()));
        files.push(("pages/Shoes.md".into(), "- brown ones, size 42".into()));
        let mut memory = Memory::new("m");
        let topic = |name: &str, kind| KnownTopic { name: name.into(), about: String::new(), kind, labels: vec![name.into()], described_at: 16 };
        memory.topics = vec![topic("Pet", Kind::Record), topic("Tea", Kind::Personal)];
        let list = memory.list_id(&["Pet".to_string()]);
        memory.sorted(text_key("Feb 1st, 2026", WALK), list, vec!["Pet".to_string()]);
        (Corpus::from_notes(files), memory)
    }

    fn snapshot() -> Snapshot {
        let (corpus, memory) = notes();
        Snapshot::new(corpus, &memory, &[])
    }

    fn page(text: &str, original: Option<&str>) -> Option<PageText> {
        Some(PageText { text: text.into(), written: "2026-01-15".into(), original: original.map(str::to_string), ours: original.is_some() })
    }

    fn shape(text: &str) -> Vec<(String, Vec<String>)> {
        let entry = |e: Entry| format!("{} > {}", e.text, e.notes.join(" + "));
        sections(text, "Pet", false, |t| t != "Games/HOI4").into_iter().map(|s| (s.name, s.entries.into_iter().map(entry).collect())).collect()
    }

    #[test]
    fn the_list_has_all_notes_of_a_topic_and_keeps_pages_without_one() {
        let row = |name: &str, kind, notes, page| TopicRow { name: name.into(), kind, notes, page, subs: vec![], words: vec![], under: None };
        let s = snapshot();
        assert_eq!(s.topics(&[]), [row("Pet", Some(Kind::Record), Some(18), false)]);
        let pages = ["Pet".to_string(), "Old".to_string()];
        assert_eq!(s.topics(&pages), [row("Pet", Some(Kind::Record), Some(18), true), row("Old", None, None, true)]);
        assert!(serde_json::to_string(&s.topics(&[])).unwrap().contains(r#""kind":"Record""#));
    }

    #[test]
    fn found_notes_vote_for_their_topics() {
        let paths = |p: &[&str]| p.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let s = snapshot();
        assert_eq!(s.topics_of("", &paths(&["pages/Shoes.md", "journals/2026_02_01.md"])), ["Pet"]);
        assert!(s.topics_of("", &paths(&["pages/Shoes.md", "pages/Gone.md"])).is_empty());
    }

    #[test]
    fn a_topic_lists_its_notes_with_what_they_say_about_it() {
        let t = snapshot().topic("Pet", None).unwrap();
        assert_eq!((t.notes, t.list.len()), (18, 18));
        assert_eq!((t.list[0].title.as_str(), t.list[0].date.as_deref()), ("Pet/food", None));
        assert_eq!((t.list[1].title.as_str(), t.list[1].snippet.as_str()), ("Feb 1st, 2026", WALK));
        let newest = &t.list[2];
        assert_eq!((newest.title.as_str(), newest.date.as_deref()), ("Jan 16th, 2026", Some("2026-01-16")));
        assert!(newest.snippet.contains("walk number 16") && !newest.snippet.contains("rent"), "{}", newest.snippet);
        assert!(snapshot().topic("Nope", None).is_none());
    }

    #[test]
    fn a_sub_topic_has_its_own_list() {
        let (_, memory) = notes();
        let mut files: Vec<(String, String)> = (1..=16)
            .map(|d| (format!("journals/2026_01_{d:02}.md"), format!("- [[Pet]] walk\n- {} number {d}", if d < 6 { "[[Pet/Food]] bag" } else { "tea" })))
            .collect();
        files.push(("pages/Pet___food.md".into(), "- the blue bag".into()));
        let s = Snapshot::new(Corpus::from_notes(files), &memory, &[]);
        let food = SubRow { name: "Food".into(), notes: 6 };
        assert_eq!(s.topics(&[])[0].subs, [food.clone()]);
        let all = s.topic("Pet", None).unwrap();
        assert_eq!((all.sub, all.subs, all.notes), (None, vec![food.clone()], 17));
        let t = s.sub_topic("Pet", "Food").unwrap();
        assert_eq!((t.name.as_str(), t.sub.as_deref(), t.notes, t.subs), ("Pet", Some("Food"), 6, vec![]));
        assert_eq!((t.list[0].title.as_str(), t.list[0].snippet.as_str()), ("Pet/food", "the blue bag"));
        assert_eq!((t.list[1].title.as_str(), t.list[1].snippet.as_str()), ("Jan 5th, 2026", "[[Pet/Food]] bag number 5"));
        assert!(s.sub_topic("Pet", "Toys").is_none() && s.sub_topic("Nope", "Food").is_none());
    }

    #[test]
    fn a_page_knows_what_is_new_and_what_was_edited() {
        let days: Vec<String> = (1..=15).map(|d| format!("[[{}]]", snapshot().corpus.title(d - 1))).collect();
        let written = format!(
            "fsq-entries:: 2\n\n- Your pages: [[Pet/food]]\n- ## Walks (2)\n\t- Park [[Jan 2nd, 2026]]\n\t- River [[Jan 3rd, 2026]]\n- ## {NOTHING_FOUND} (9)\n  collapsed:: true\n\t- {}\n",
            days.join(" ")
        );
        let of = |text: &str, original: Option<&str>| snapshot().topic("Pet", page(text, original)).unwrap();
        let p = of(&written, Some(&written)).page.unwrap();
        assert_eq!((p.title.as_str(), p.fresh, p.edited, p.fixed), ("fireSeqSearchKnowledgeBase/Pet", 2, 0, None)); // Jan 16th and Feb 1st
        assert_eq!(p.sections.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Your pages", "Walks"]);

        // Folding is not an edit. One line changed, one added, with a link in lowercase.
        let edited = written
            .replace("- ## Walks (2)", "- ## Walks (2)\n  collapsed:: true")
            .replace("Park [[", "The big park [[")
            .replace("\t- River", "\t- Old shoes [[shoes]]\n\t- River");
        let t = of(&edited, Some(&written));
        assert_eq!(t.page.as_ref().unwrap().edited, 2);
        assert_eq!((t.notes, t.list.len()), (18, 19)); // the page leads to a note outside the topic
        assert_eq!(t.page.unwrap().sections[1].entries[1], Entry { text: "Old shoes".into(), notes: vec!["Shoes".into()] });

        // The page was made from the text of Feb 1st too, which gave no entry.
        let (corpus, mut memory) = notes();
        let read = KnownPage { entries: BTreeMap::from([(text_key("Feb 1st, 2026", WALK), vec![])]), ..Default::default() };
        memory.pages.insert("Pet".to_string(), read);
        let t = Snapshot::new(corpus, &memory, &[]).topic("Pet", page(&written, Some(&written))).unwrap();
        assert_eq!(t.page.unwrap().fresh, 1);

        // From an earlier version: what it left out can't be told from what is new.
        let old = of("fsq-sources:: 2\n- ## Walks\n\t- Park [[Jan 2nd, 2026]]\n", None).page.unwrap();
        assert!(old.fresh == 2 && old.edited == 0 && old.fixed.unwrap().contains("never replaced"));
        // The server's copy is gone, so it can't say that nothing was edited.
        let lost = PageText { ours: true, ..page(&edited, None).unwrap() };
        let lost = snapshot().topic("Pet", Some(lost)).unwrap().page.unwrap();
        assert!(!lost.keeps_edits && lost.fixed.is_none());
        // No longer a topic: the page is all there is.
        let gone = snapshot().topic("Old", page(&written, Some(&written))).unwrap();
        assert!(gone.page.unwrap().fixed.unwrap().contains("No longer"));
        assert_eq!((gone.notes, gone.list.len()), (3, 3));
    }

    #[test]
    fn a_page_is_read_the_way_it_is_written() {
        let text = "fsq-entries:: 4\n\n- What my dog does\n- Your pages: [[Pet]] [[Pet/food]]\n- ## Walks (3)\n\t- **In town** (2)\n\t\t- Park: wet [[Jan 2nd, 2026]] [[Pet/food]]\n\t\t- River [[Jan 3rd, 2026]]\n\t- **Trips** (1)\n\t\t- Beach [[Jan 4th, 2026]]\n- ## Food (1)\n\t- Blue bag [[Pet/food]]\n- ## Nothing found in these notes (1)\n  collapsed:: true\n\t- [[Jan 9th, 2026]]\n";
        let strings = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            shape(text),
            [
                ("Your pages".to_string(), strings(&["Pet > Pet", "Pet/food > Pet/food"])),
                ("Walks · In town".to_string(), strings(&["Park: wet > Jan 2nd, 2026 + Pet/food", "River > Jan 3rd, 2026"])),
                ("Walks · Trips".to_string(), strings(&["Beach > Jan 4th, 2026"])),
                ("Food".to_string(), strings(&["Blue bag > Pet/food"])),
            ]
        );
        let text = "- ## Walks (3)\n\t- Park [[Jan 2nd, 2026]]\n\t- **Repeated: round the block** (2)\n\t  collapsed:: true\n\t\t- 1st [[Jan 3rd, 2026]]\n\t\t- 2nd [[Jan 4th, 2026]]\n";
        let found: Vec<_> = sections(text, "Pet", false, |_| true).into_iter().map(|s| (s.name, s.repeated, s.entries.len())).collect();
        assert_eq!(found, [("Walks".to_string(), false, 1), ("Walks · Repeated: round the block".to_string(), true, 2)]);
    }

    #[test]
    fn pages_in_another_form_can_be_read_too() {
        let text = "fsq-sources:: 3\n- ## 喜欢的（2）\n\t- **Noodle House** · ramen — good [[Jan 2nd, 2026]]\n\t  id:: 1-2\n\t\t- North\n\t\t- > good [[Jan 2nd, 2026]]\n\t\t- > again [[Jan 5th, 2026]]\n\t- **Road trip** [[Jan 3rd, 2026]] – [[Jan 4th, 2026]] — long · [[Travel]]\n- ## [[Games/Chess]]\n\t- [[Jan 6th, 2026]]\n\t- no link here\n- ## [[Games/HOI4]]\n\t- lost [[Jan 7th, 2026]]\n";
        assert_eq!(
            shape(text),
            [
                (
                    "喜欢的".to_string(),
                    vec![
                        "Noodle House · ramen — good > Jan 2nd, 2026 + Jan 5th, 2026".to_string(),
                        "Road trip Jan 3rd, 2026 – Jan 4th, 2026 — long > Jan 3rd, 2026 + Jan 4th, 2026 + Travel".to_string(),
                    ]
                ),
                ("Games/Chess".to_string(), vec!["Games/Chess > Games/Chess".to_string(), "Jan 6th, 2026 > Jan 6th, 2026".to_string()]),
                ("Games/HOI4".to_string(), vec!["lost > Jan 7th, 2026".to_string()]),
            ]
        );
    }

    #[test]
    fn a_topic_of_the_user_is_listed_under_the_one_it_shares_its_notes_with() {
        let (corpus, memory) = notes();
        let own = super::super::own::parse("- River: river\n- Walks: walk number\n- Bags: bag");
        let s = Snapshot::new(corpus, &memory, &own);
        let rows: Vec<_> = s.topics(&["Walks".into()]).into_iter().map(|t| (t.name, t.kind, t.notes, t.page, t.words, t.under)).collect();
        let row = |name: &str, notes, page, word: &str| (name.to_string(), None, Some(notes), page, vec![word.to_string()], Some("Pet".to_string()));
        assert_eq!(rows[0].2, Some(18), "Pet keeps its notes");
        assert_eq!(rows[1..], [row("River", 1, false, "river"), row("Walks", 16, true, "walk number"), row("Bags", 1, false, "bag")]);
        let t = s.topic("River", None).unwrap();
        assert_eq!((t.notes, t.list[0].snippet.as_str(), t.words), (1, WALK, vec!["river".to_string()]));
        assert!(s.has_topic(" walks") && s.has_topic("pet") && !s.has_topic("Tea") && !s.has_topic("walk"));

        // A question with its word is about it, also if Pet has as many of the notes that were found.
        let found = ["journals/2026_01_02.md".to_string()];
        assert_eq!(s.topics_of("when was walk number 2?", &found), ["Walks", "Pet"]);
        assert_eq!(s.topics_of("what about the park?", &found), ["Pet", "Walks"]);
        // It can be written again, unlike the page of a topic that is gone.
        let text = "fsq-entries:: 1\n\n- ## Walks (1)\n\t- one [[Jan 2nd, 2026]]\n";
        assert_eq!(s.topic("Walks", page(text, Some(text))).unwrap().page.unwrap().fixed, None);
    }
}
