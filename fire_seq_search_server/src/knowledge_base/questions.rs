//! Finds what the page of a topic has about a question. The model sees the entries of the
//! page and answers with their numbers; the words and the links come from the page. So it
//! can miss something, but it can't make anything up.
//!
//! Which topic a question is about is decided by the notes that the search finds: their
//! topics were right in 85 of 100 searches, those that the model chose itself in 64.
//!
//! The model also picks from the notes that a search finds, in the same way. That finds other
//! notes than the page does. It is a question of its own: with both lists in one prompt, the
//! model took fewer than from either.

use std::collections::HashSet;

use super::topics::{Ask, Prompt};
use super::view::{Entry, NoteRow, Section, TopicView};
use crate::semantic_query::PageHit;

const ASK: &str = "You see the index of a person's private notes about one subject. Each numbered entry \
stands for a passage in their notes. They ask a question. Which entries lead to something about it? \
Answer with two lines, each with the numbers of entries separated by commas, best first:
YES: entries that are about what they ask
MAYBE: entries where the passage may have something about it, at most 10
Leave out entries that are only about the same subject. If a line has none, write: none";

const PICK: &str = "You see passages from a person's private notes that a search found. They ask a question. \
Which passages say something about it? Answer with two lines, each with the numbers of passages separated by \
commas, best first:
YES: passages that are about what they ask
MAYBE: passages that may have something about it, at most 10
Leave out passages that are only about the same subject. If a line has none, write: none";

pub const PROMPTS: [Prompt; 2] = [
    Prompt {
        step: "Ask a page",
        when: "For each question, with all entries of the page. The answer has only their numbers.",
        text: ASK,
    },
    Prompt {
        step: "Pick from the search results",
        when: "After that, with the best passage of each of the 60 notes that the search puts first.",
        text: PICK,
    },
];

/// Notes of a search that the model picks from. Of the notes that were looked for, 90% are among them.
pub const PICK_FROM: usize = 60;
const MAX_PASSAGE_CHARS: usize = 300;

const MAX_PICKED: usize = 40;
const MAX_MAYBE: usize = 10;
/// For that many numbers of up to three digits.
const MAX_TOKENS: u32 = 300;
const MAX_QUESTION_CHARS: usize = 500;

#[derive(Debug, Default, serde::Serialize)]
pub struct Answer {
    /// `None` if the question fits none.
    pub topic: Option<String>,
    /// Title of the topic's page. Without a page there are no entries.
    pub page: Option<String>,
    /// Best first.
    pub entries: Vec<Entry>,
    /// Those that the model wasn't sure about.
    pub maybe: Vec<Entry>,
    /// The notes behind the entries.
    pub list: Vec<NoteRow>,
    /// More topics that the question may be about, the likeliest first.
    pub others: Vec<String>,
}

/// Entries that all say the same are left out, as one can't be better than another.
fn entries(sections: Vec<Section>) -> Vec<(String, Entry)> {
    let sections = sections.into_iter().filter(|s| !s.repeated);
    sections.flat_map(|s| s.entries.into_iter().map(move |e| (s.name.clone(), e))).collect()
}

/// The page comes before the question, so that a model server that keeps what it has read can
/// use that for the next question.
fn prompt(topic: &str, entries: &[(String, Entry)], question: &str) -> String {
    let mut text = format!("# {topic}\n");
    let mut last = "";
    for (i, (section, entry)) in entries.iter().enumerate() {
        if section != last {
            text += &format!("## {section}\n");
            last = section;
        }
        text += &format!("{}. {}\n", i + 1, entry.text);
    }
    let question: String = question.trim().chars().take(MAX_QUESTION_CHARS).collect();
    text + &format!("\nQuestion: {question}")
}

/// The entries on the two lines of a reply, without numbers of no entry. Without the second
/// line, all are on the first.
fn picked(reply: &str, entries: usize) -> [Vec<usize>; 2] {
    let reply = reply.to_ascii_uppercase();
    let (yes, maybe) = reply.split_once("MAYBE").unwrap_or((&reply, ""));
    let mut seen = HashSet::new();
    [(yes, MAX_PICKED), (maybe, MAX_MAYBE)].map(|(line, most)| {
        let numbers = line.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<usize>().ok());
        numbers.filter(|n| (1..=entries).contains(n) && seen.insert(*n)).map(|n| n - 1).take(most).collect()
    })
}

pub async fn ask<A: Ask>(llm: &A, view: TopicView, question: &str) -> Result<Answer, String> {
    let topic = Some(view.name.clone());
    let Some(page) = view.page else { return Ok(Answer { topic, ..Default::default() }) };
    let entries = entries(page.sections);
    let picked = match entries.len() {
        0 => Default::default(),
        n => picked(&llm.ask(ASK, &prompt(&view.name, &entries, question), MAX_TOKENS).await?, n),
    };
    let mut entries: Vec<Option<Entry>> = entries.into_iter().map(|(_, e)| Some(e)).collect();
    let [entries, maybe]: [Vec<Entry>; 2] = picked.map(|p| p.into_iter().filter_map(|i| entries[i].take()).collect());
    let named: HashSet<&str> = entries.iter().chain(&maybe).flat_map(|e| &e.notes).map(String::as_str).collect();
    let list = view.list.into_iter().filter(|n| named.contains(n.title.as_str())).collect();
    Ok(Answer { topic, page: Some(page.title), entries, maybe, list, others: Vec::new() })
}

/// What the model picked from the results of a search, best first.
#[derive(Debug, Default, serde::Serialize)]
pub struct Picks {
    pub yes: Vec<PageHit>,
    /// Those that it wasn't sure about.
    pub maybe: Vec<PageHit>,
}

/// On one line. An address says little for its length.
fn passage(hit: &PageHit) -> String {
    let words = hit.top_snippet.split_whitespace().map(|w| match w.find("http://").or_else(|| w.find("https://")) {
        Some(at) => format!("{}(link)", &w[..at]),
        None => w.to_string(),
    });
    let text: String = words.collect::<Vec<_>>().join(" ").chars().take(MAX_PASSAGE_CHARS).collect();
    format!("{}: {text}", hit.title.replace("___", "/"))
}

pub async fn pick<A: Ask>(llm: &A, hits: Vec<PageHit>, question: &str) -> Result<Picks, String> {
    if hits.is_empty() {
        return Ok(Picks::default());
    }
    let passages: Vec<_> =
        hits.iter().map(|h| ("Found by search".to_string(), Entry { text: passage(h), notes: Vec::new() })).collect();
    let reply = llm.ask(PICK, &prompt("Search results", &passages, question), MAX_TOKENS).await?;
    let [yes, maybe] = picked(&reply, hits.len()).map(|p| p.into_iter().map(|i| hits[i].clone()).collect());
    Ok(Picks { yes, maybe })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::view::PageView;
    use super::*;

    struct Script(&'static str, Mutex<Vec<String>>);

    impl Ask for Script {
        async fn ask(&self, system: &str, user: &str, _: u32) -> Result<String, String> {
            assert!(PROMPTS.iter().any(|p| p.text == system), "the panel has to show it");
            self.1.lock().unwrap().push(user.to_string());
            Ok(self.0.to_string())
        }
    }

    fn entry(text: &str, note: &str) -> Entry {
        Entry { text: text.into(), notes: vec![note.into()] }
    }

    fn view(with_page: bool) -> TopicView {
        let section = |name: &str, repeated, entries| Section { name: name.into(), repeated, entries };
        let sections = vec![
            section("Food", false, vec![entry("dry food, 90 g a day", "Pet/food"), entry("ate a sock", "Jan 2nd, 2026")]),
            section("Walks", false, vec![entry("afraid of the bridge", "Jan 3rd, 2026")]),
            section("Repeated: Walks", true, vec![entry("walk number 4", "Jan 4th, 2026")]),
        ];
        let row = |title: &str| NoteRow { title: title.into(), date: None, snippet: "…".into() };
        let page = PageView {
            title: "fireSeqSearchKnowledgeBase/Pet".into(),
            written: "2026-01-05".into(),
            fresh: 0,
            edited: 0,
            keeps_edits: true,
            fixed: None,
            sections,
        };
        TopicView {
            name: "Pet".into(),
            sub: None,
            notes: 4,
            subs: vec![],
            list: ["Pet/food", "Jan 2nd, 2026", "Jan 3rd, 2026", "Jan 4th, 2026"].map(row).into(),
            page: with_page.then_some(page),
            words: vec![],
        }
    }

    #[tokio::test]
    async fn an_answer_is_made_of_entries_of_the_page() {
        let llm = Script("YES: 3, 3, 99, 0\nMAYBE: 1, 3", Mutex::default());
        let a = ask(&llm, view(true), " what scares it? ").await.unwrap();
        assert_eq!(a.entries, [entry("afraid of the bridge", "Jan 3rd, 2026")]);
        assert_eq!(a.maybe, [entry("dry food, 90 g a day", "Pet/food")]);
        assert_eq!(a.list.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["Pet/food", "Jan 3rd, 2026"]);
        let asked = llm.1.lock().unwrap();
        assert_eq!(asked[0], "# Pet\n## Food\n1. dry food, 90 g a day\n2. ate a sock\n## Walks\n3. afraid of the bridge\n\nQuestion: what scares it?");
    }

    #[tokio::test]
    async fn nothing_found_is_an_answer_too() {
        let a = ask(&Script("YES: none\nMAYBE: none", Mutex::default()), view(true), "taxes?").await.unwrap();
        assert!(a.entries.is_empty() && a.maybe.is_empty() && a.list.is_empty() && a.page.is_some());
    }

    #[tokio::test]
    async fn without_a_page_the_model_is_not_asked() {
        let llm = Script("1", Mutex::default());
        let a = ask(&llm, view(false), "what scares it?").await.unwrap();
        assert_eq!((a.topic.as_deref(), a.page, a.entries.len()), (Some("Pet"), None, 0));
        assert!(llm.1.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_model_picks_from_what_the_search_found() {
        let hit = |title: &str, text: &str| PageHit {
            title: title.into(),
            rel_path: String::new(),
            logseq_uri: String::new(),
            score: 0.0,
            top_snippet: text.into(),
            chunk_id: 0,
            similarity: 0.0,
            near: true,
        };
        let hits = vec![hit("Pet___food", "- dry food\n  [shop](https://example.com/a?b=c) again"), hit("2026_01_02", "ate a sock"), hit("Tea", &"茶".repeat(400))];
        let llm = Script("YES: 2\nMAYBE: 1, 2, 9", Mutex::default());
        let p = pick(&llm, hits, "what did it eat?").await.unwrap();
        let titles = |hits: &[PageHit]| hits.iter().map(|h| h.title.clone()).collect::<Vec<_>>();
        assert_eq!((titles(&p.yes), titles(&p.maybe)), (vec!["2026_01_02".to_string()], vec!["Pet___food".to_string()]));
        let asked = llm.1.lock().unwrap();
        assert!(asked[0].starts_with("# Search results\n## Found by search\n1. Pet/food: - dry food [shop]((link) again\n2. 2026_01_02: ate a sock\n3. Tea: 茶"));
        assert_eq!(asked[0].matches('茶').count(), MAX_PASSAGE_CHARS);
        assert!(asked[0].ends_with("\n\nQuestion: what did it eat?"));
        drop(asked);
        assert!(pick(&llm, vec![], "what?").await.unwrap().yes.is_empty());
        assert_eq!(llm.1.lock().unwrap().len(), 1, "without results there is nothing to ask");
    }

    #[test]
    fn a_chatty_or_endless_reply_gives_no_more_than_the_limit() {
        assert_eq!(picked("Entries 2 and 5.", 4), [vec![1], vec![]]);
        let all = (1..=100).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
        assert_eq!(picked(&format!("Yes: {all}\nMaybe: {all}"), 200).map(|p| p.len()), [MAX_PICKED, MAX_MAYBE]);
    }
}
