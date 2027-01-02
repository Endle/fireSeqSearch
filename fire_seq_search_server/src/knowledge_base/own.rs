//! Topics that the user defines: a name, and the words that its notes have. That is for
//! what has too few labels to be found as a topic, like a game that is mentioned in 30
//! diary days and labelled in 3.
//!
//! They are lines of a page, `Hades2: hades, hades2`, which the user can edit. So they are in
//! the notebook and survive a start over, another model and another computer.
//!
//! Such a topic takes nothing from the others: a note can be in `Games` and in `Hades2`.

use super::topics::{Ask, Corpus, Prompt, SUB_TOPIC_MIN_NOTES};
use crate::word_search::{has_word, says_something};

/// The page with the lines.
pub const MY_TOPICS: &str = "My topics";
/// Without a colon, so that it isn't read as a topic.
const EXPLAINED: &str = "- One topic on each line. First its name and a colon, then the words that its notes have, with commas between them.\n";
const MAX_NAME_CHARS: usize = 50;
const MAX_WORDS: usize = 20;
/// A word of the model that is in this many times more notes than the name itself means
/// something else, or what the thing belongs to: "PS" for a program called PaperSort.
const MUCH_MORE: usize = 5;
/// Two letters mean all sorts of things: "PM" for a game called Paper Mill.
const MUCH_MORE_OF_TWO_LETTERS: usize = 2;

const TERMS: &str = r#"Somebody looks for all notes about one thing in their own private notes. These are in Chinese and English, often mixed, and name the same thing in different ways. Write the words to look for.
Write other names of exactly this thing: the short name people use, the name without its version number, the abbreviation and the full name, the Chinese and the English name. Each should be as short as possible, mostly a single word: "zelda" and not "zelda walkthrough". Leave out what it belongs to or is used for, things of the same kind, and words that are common in other notes.
Answer with one line: at most 8 words, separated by commas, and nothing else."#;

pub const PROMPTS: [Prompt; 1] = [Prompt {
    step: "Other words for a name",
    when: "When something like a name is searched with Enter, to offer a page about it. The words are counted in the notes, and those in none, or in many more than the name, are left out.",
    text: TERMS,
}];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Own {
    pub name: String,
    pub words: Vec<String>,
}

/// A topic that could be made, for the user to look at first.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Offer {
    pub name: String,
    pub words: Vec<Word>,
    /// With at least one of the words.
    pub notes: usize,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Word {
    pub word: String,
    pub notes: usize,
}

/// Without doubles, and without what would be in every note.
pub fn clean_words<'a>(words: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for w in words {
        let w = w.split_whitespace().collect::<Vec<_>>().join(" ");
        let w = w.trim_matches(['"', '“', '”', '`', '*', '.', '。']).trim();
        if says_something(w) && w.chars().count() <= MAX_NAME_CHARS && !found.iter().any(|f| f.to_lowercase() == w.to_lowercase()) {
            found.push(w.to_string());
        }
    }
    found.truncate(MAX_WORDS);
    found
}

fn split_words(text: &str) -> Vec<String> {
    clean_words(text.split([',', '，', '、', ';', '；']))
}

/// As it can stand in a line and be the title of a page. Which characters a file can have
/// is for `Pages::file` to say.
pub fn clean_name(name: &str) -> Option<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let fits = (1..=MAX_NAME_CHARS).contains(&name.chars().count());
    let usable = !name.contains(['[', ']', '/', '\\', ':', '：', '*', '`']) && !name.contains(char::is_control);
    let reserved = ["Topic", MY_TOPICS].iter().any(|r| r.eq_ignore_ascii_case(&name));
    let starts = name.chars().next().is_some_and(char::is_alphanumeric);
    (fits && usable && starts && !reserved).then_some(name)
}

fn parse_line(line: &str) -> Option<Own> {
    let line = line.trim_start().trim_start_matches(['-', '*', '+']).trim_start();
    let (name, words) = line.split_once([':', '：'])?;
    if words.starts_with(':') {
        return None; // a property of Logseq
    }
    let name = clean_name(name.trim_matches(['*', '[', ']', '`', ' ']))?;
    let words = split_words(words);
    (!words.is_empty()).then_some(Own { name, words })
}

/// Where the lines begin, after the properties of a vault's page.
fn properties_end(text: &str) -> usize {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next().filter(|l| l.trim_end() == "---") else { return 0 };
    let mut at = first.len();
    for l in lines {
        at += l.len();
        if l.trim_end() == "---" {
            return at;
        }
    }
    0
}

/// The topics on the page. If one is there twice, the first counts.
pub fn parse(text: &str) -> Vec<Own> {
    let mut found: Vec<Own> = Vec::new();
    for own in text[properties_end(text)..].lines().filter_map(parse_line) {
        if !found.iter().any(|f| f.name.to_lowercase() == own.name.to_lowercase()) {
            found.push(own);
        }
    }
    found
}

/// The page with this topic: its line is replaced, or a new one added. The rest stays.
pub fn with_topic(text: &str, own: &Own) -> String {
    let start = properties_end(text);
    let (mut page, mut done) = (text[..start].to_string(), false);
    let line = format!("{}: {}", own.name, own.words.join(", "));
    for l in text[start..].lines() {
        if !done && parse_line(l).is_some_and(|o| o.name.to_lowercase() == own.name.to_lowercase()) {
            let bullet = l.len() - l.trim_start().trim_start_matches(['-', '*', '+']).trim_start().len();
            page += &l[..bullet];
            page += &line;
            done = true;
        } else {
            page += l;
        }
        page += "\n";
    }
    if page.trim().is_empty() {
        page = EXPLAINED.to_string();
    }
    if !done {
        page += &format!("- {line}\n");
    }
    page
}

/// Whether somebody typed the name of a thing, and not a question or a description. What the
/// model thinks of for those are words that are in all sorts of notes.
fn is_name(text: &str) -> bool {
    const ASKING: [&str; 30] = [
        "what", "which", "who", "whom", "whose", "when", "where", "why", "how", "did", "do", "does", "is", "are", "was",
        "were", "can", "could", "should", "would", "have", "has", "had", "i", "me", "my", "we", "our", "about", "the",
    ];
    const ASKING_ZH: [&str; 12] = ["什么", "哪", "怎么", "怎样", "如何", "吗", "谁", "多少", "几个", "为何", "我", "的"];
    let low = text.to_lowercase();
    let latin: Vec<&str> = low.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let others = low.chars().filter(|c| c.is_alphanumeric() && !c.is_ascii()).count();
    !low.contains(['?', '？', '!', '！', '。', ',', '，', '\n'])
        && latin.len() <= 3
        && others <= 8
        && !latin.iter().any(|w| ASKING.contains(w))
        && !ASKING_ZH.iter().any(|w| low.contains(w))
}

/// What to look for, and how many notes have it, for something that was typed. The model is
/// asked for other names. `None` if it is no name, or if too few notes have it.
pub async fn offer<A: Ask>(llm: &A, corpus: &Corpus, typed: &str) -> Result<Option<Offer>, String> {
    let Some(name) = clean_name(typed).filter(|n| is_name(n)) else { return Ok(None) };
    let reply = llm.ask(TERMS, &name, 100).await?;
    let typed = clean_words([name.as_str()]);
    // Only the first line: the model sometimes goes on to explain itself.
    let thought_of = split_words(reply.trim().lines().next().unwrap_or_default());
    let words = clean_words(typed.iter().chain(&thought_of).map(String::as_str));
    let mut found: Vec<(String, std::collections::BTreeSet<usize>)> = words.iter().cloned().zip(corpus.with_words(&words)).collect();
    let named = found.iter().filter(|(w, _)| typed.contains(w)).map(|(_, notes)| notes.len()).sum::<usize>();
    let common = |w: &str| {
        let times = if w.is_ascii() && w.len() <= 2 { MUCH_MORE_OF_TWO_LETTERS } else { MUCH_MORE };
        times * named.max(SUB_TOPIC_MIN_NOTES)
    };
    found.retain(|(w, notes)| !notes.is_empty() && (typed.contains(w) || notes.len() <= common(w)));
    // "hades" finds "hades 2 match" too.
    let all: Vec<String> = found.iter().map(|(w, _)| w.to_lowercase()).collect();
    found.retain(|(w, _)| typed.contains(w) || !all.iter().any(|o| *o != w.to_lowercase() && has_word(&w.to_lowercase(), o)));
    found.sort_by_key(|(w, notes)| (!typed.contains(w), std::cmp::Reverse(notes.len())));
    let notes = found.iter().flat_map(|(_, notes)| notes).collect::<std::collections::BTreeSet<_>>().len();
    if notes < SUB_TOPIC_MIN_NOTES {
        return Ok(None);
    }
    let name = corpus.spelled(&name).unwrap_or(name);
    Ok(Some(Offer { name, words: found.into_iter().map(|(word, n)| Word { word, notes: n.len() }).collect(), notes }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Says(&'static str);

    impl Ask for Says {
        async fn ask(&self, system: &str, _: &str, _: u32) -> Result<String, String> {
            assert_eq!(system, PROMPTS[0].text, "the panel has to show it");
            Ok(self.0.to_string())
        }
    }

    fn own(name: &str, words: &[&str]) -> Own {
        Own { name: name.into(), words: words.iter().map(|w| w.to_string()).collect() }
    }

    /// Two days with "zelda2", five with "Zelda", one with 塞尔达, and 50 with "game", 20 of them in the evening.
    fn corpus() -> Corpus {
        let day = |i: usize, text: &str| (format!("journals/2026_{:02}_{:02}.md", i / 28 + 1, i % 28 + 1), format!("- rent\n- {text}"));
        let words = [(0..2, "Zelda2 after dinner"), (2..7, "a level of Zelda"), (7..8, "塞尔达打不过"), (8..28, "a game on a cold evening, 9 pm"), (28..58, "a game of cards")];
        Corpus::from_notes(words.into_iter().flat_map(|(days, text)| days.map(move |i| day(i, text))))
    }

    #[test]
    fn topics_are_lines_that_the_user_can_edit() {
        let text = "id:: 1-2\n- One topic on each line, with its words\n- Hades2: hades, Hades,  哈迪斯 、“h2”\n\t- **Train**： train，火车\n\t  collapsed:: true\n- hades2: twice\n- No words:\n- Topic: x\n- ../etc: passwd\n";
        assert_eq!(parse(text), [own("Hades2", &["hades", "哈迪斯", "h2"]), own("Train", &["train", "火车"])]);
        assert_eq!(parse("---\naliases: mine\n---\nTea: tea\n"), [own("Tea", &["tea"])]);
        assert!(parse(EXPLAINED).is_empty() && parse("").is_empty());

        let first = with_topic("", &own("Tea", &["tea", "茶"]));
        assert_eq!(first, format!("{EXPLAINED}- Tea: tea, 茶\n"));
        let second = with_topic(&first, &own("Hades2", &["hades"]));
        assert_eq!(parse(&second), [own("Tea", &["tea", "茶"]), own("Hades2", &["hades"])]);
        assert_eq!(with_topic("---\na: b\n---\n- mine\n\t- tea: kettle\n- y", &own("Tea", &["tea"])), "---\na: b\n---\n- mine\n\t- Tea: tea\n- y\n");
    }

    #[test]
    fn a_name_can_be_a_page_but_no_path_and_no_page_of_the_server() {
        assert_eq!(clean_name("  Hades  2 ").as_deref(), Some("Hades 2"));
        assert_eq!(clean_name("C#").as_deref(), Some("C#"));
        for bad in ["", "../x", "a/b", "a\\b", ".hidden", "a: b", "[[a]]", "topic", "my Topics", "- a", "a\u{0}b", &"x".repeat(51)] {
            assert_eq!(clean_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_question_is_no_name() {
        for name in ["hades2", "Nikon 相机", "图书馆", "Antique Map Collection", "茶"] {
            assert!(is_name(name), "{name}");
        }
        for other in ["which plants did I water?", "哪些电影还想看", "where to buy paint", "自行车漏气的问题", "tea, coffee", "one two three four"] {
            assert!(!is_name(other), "{other}");
        }
    }

    #[tokio::test]
    async fn words_are_counted_and_those_that_say_nothing_are_left_out() {
        let offer = |reply, typed: &'static str| async move { offer(&Says(reply), &corpus(), typed).await.unwrap() };
        let word = |word: &str, notes| Word { word: word.into(), notes };
        // "zelda 3" is in no note, "game" in most, and "zelda" finds "zelda level" as well.
        let found = offer("Zelda, 塞尔达, zelda level, Zelda 3, game, ZELDA2\nThese are its names, rent", "zelda2").await.unwrap();
        assert_eq!(found.words, [word("zelda2", 2), word("Zelda", 7), word("塞尔达", 1)]);
        assert_eq!((found.name.as_str(), found.notes), ("Zelda2", 8), "as the notes spell it");
        assert_eq!(offer("", "塞尔达").await, None, "too few notes");
        assert_eq!(offer("zelda", "which zelda did I play?").await, None);
        // Both are in 20 notes: fine for a word, too many for two letters.
        assert_eq!(offer("pm, evening", "zelda").await.unwrap().words, [word("zelda", 7), word("evening", 20)]);
        // What was typed counts, however common it is.
        assert_eq!(offer("none", "game").await.unwrap().words, [word("game", 50)]);
    }
}
