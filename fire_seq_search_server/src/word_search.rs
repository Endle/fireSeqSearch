//! Finds chunks by the words of a question, as plain search engines do (BM25).
//!
//! Every search reads all the text. That is fast enough for a notebook, and there is no
//! index to keep in step with the notes.

use std::collections::HashMap;

use crate::indexer::store::ChunkDetail;

/// How soon more of the same word stops to count, and how much a long chunk is held back.
/// The usual values.
const K1: f32 = 1.2;
const B: f32 = 0.75;

/// A question this long can be the beginning of a word, as people search while they type, and
/// it is worth finding inside of one. A shorter one is in too many: "ai" is in "email".
const PART_OF_A_WORD: usize = 4;

#[derive(Debug, PartialEq)]
pub struct WordMatch {
    pub chunk_id: i64,
    /// The question is the title of the note, or its last part, as in `Travel/Cruise`.
    pub is_title: bool,
    /// The chunk has the question word for word, and not as the inside of other words.
    pub verbatim: bool,
    /// How much of the question is in the chunk, up to 1. A rare word is a bigger part of the
    /// question than a common one, and a word that no note has is the biggest. So a few
    /// common words in common don't make a note a good match.
    pub share: f32,
}

/// Chunks with words of the question, best first. Those that have it word for word come
/// before the others. That also finds words that aren't typed to their end yet. Those that
/// only have it inside of a word, like "book" in "facebook", come last.
pub fn word_search(question: &str, chunks: &[ChunkDetail]) -> Vec<WordMatch> {
    let question = question.trim().to_lowercase();
    if !says_something(&question) {
        return Vec::new();
    }
    let mut wanted: HashMap<&str, usize> = HashMap::new();
    for_each_word(&question, |w| {
        let next = wanted.len();
        wanted.entry(w).or_insert(next);
    });

    struct Seen {
        chunk_id: i64,
        is_title: bool,
        verbatim: f32,
        inside: bool,
        counts: Vec<u32>,
        words: u32,
    }
    let title = spelled_out(&question);
    let mut total_words = 0u64;
    let mut in_chunks = vec![0u32; wanted.len()];
    let mut seen: Vec<Seen> = Vec::new();
    for c in chunks {
        let text = c.text.to_lowercase();
        let (mut counts, mut words) = (vec![0u32; wanted.len()], 0);
        for_each_word(&text, |w| {
            words += 1;
            if let Some(&i) = wanted.get(w) {
                counts[i] += 1;
            }
        });
        total_words += u64::from(words);
        for (n, count) in in_chunks.iter_mut().zip(&counts) {
            *n += u32::from(*count > 0);
        }
        let verbatim = verbatim_score(&question, &text);
        let inside = question.chars().count() >= PART_OF_A_WORD && text.contains(&question);
        if verbatim > 0.0 || inside || counts.iter().any(|n| *n > 0) {
            let is_title = !title.is_empty() && has_title(&text, &title);
            seen.push(Seen { chunk_id: c.id, is_title, verbatim, inside, counts, words });
        }
    }

    let average = total_words as f32 / chunks.len().max(1) as f32;
    let weights: Vec<f32> =
        in_chunks.iter().map(|&n| (1.0 + (chunks.len() as f32 - n as f32 + 0.5) / (n as f32 + 0.5)).ln()).collect();
    let whole: f32 = weights.iter().sum();
    let mut found: Vec<(f32, f32, WordMatch)> = seen
        .into_iter()
        .map(|s| {
            let (mut score, mut share) = (0.0, 0.0);
            for (weight, count) in weights.iter().zip(&s.counts).filter(|(_, n)| **n > 0) {
                let n = *count as f32;
                score += weight * n * (K1 + 1.0) / (n + K1 * (1.0 - B + B * s.words as f32 / average));
                share += weight / whole;
            }
            let verbatim = s.verbatim > 0.0;
            let share = if verbatim || s.inside { 1.0 } else { share };
            (s.verbatim, score, WordMatch { chunk_id: s.chunk_id, is_title: s.is_title, verbatim, share })
        })
        .collect();
    found.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.total_cmp(&a.1)).then(a.2.chunk_id.cmp(&b.2.chunk_id)));
    found.into_iter().map(|(_, _, m)| m).collect()
}

/// Nearly every note has any one letter in it. A single Chinese character is a word.
pub fn says_something(question: &str) -> bool {
    let mut chars = question.chars();
    match (chars.next(), chars.next()) {
        (None, _) => false,
        (Some(c), None) => without_spaces(c),
        _ => true,
    }
}

/// `Proton-Proton Chain` is `proton proton chain`. `text` is in lowercase.
fn spelled_out(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Whether a chunk, which starts with the title of its note, is from a note called `title`.
fn has_title(chunk: &str, title: &str) -> bool {
    let Some(line) = chunk.lines().next().and_then(|l| l.strip_prefix("# ")) else { return false };
    let last = line.rsplit('/').next().unwrap_or(line).rsplit("___").next().unwrap_or(line);
    spelled_out(line) == title || spelled_out(last) == title
}

/// Whether the letter next to a word makes it a longer one.
fn in_word(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() && !without_spaces(c))
}

/// How often `text` has the whole question as words of its own, for its length. Both in lowercase.
fn verbatim_score(question: &str, text: &str) -> f32 {
    let starts = in_word(question.chars().next());
    let ends = in_word(question.chars().next_back()) && question.chars().count() < PART_OF_A_WORD;
    let alone = |at: usize| {
        let (before, after) = (&text[..at], &text[at + question.len()..]);
        !(starts && in_word(before.chars().next_back()) || ends && in_word(after.chars().next()))
    };
    match text.match_indices(question).filter(|(at, _)| alone(*at)).count() {
        0 => 0.0,
        n => (1.0 + n as f32).ln() / (1.0 + text.chars().count() as f32).ln(),
    }
}

/// Whether `text` has this name of something, and not as a part of another word. If it isn't
/// very short, a number or a plural can follow: "dota" is in "dota2" and "tire" in "tires", but
/// not in "tired", and "eu" is not in "eu4". Both in lowercase.
pub fn has_word(text: &str, word: &str) -> bool {
    place_of(text, word).is_some()
}

/// The first place of `word` in `text`, in the same way.
pub fn place_of(text: &str, word: &str) -> Option<usize> {
    let (starts, ends) = (in_word(word.chars().next()), in_word(word.chars().next_back()));
    let fits = |at: usize| {
        let (before, mut after) = (&text[..at], &text[at + word.len()..]);
        if word.chars().count() >= PART_OF_A_WORD {
            let digits = after.trim_start_matches(|c: char| c.is_ascii_digit());
            after = if digits.len() < after.len() { digits } else { after.strip_prefix('s').unwrap_or(after) };
        }
        !(starts && in_word(before.chars().next_back()) || ends && in_word(after.chars().next()))
    };
    text.match_indices(word).map(|(at, _)| at).find(|at| fits(*at))
}

/// Calls `f` for each word. Chinese, Japanese and Korean are cut into pairs of neighbouring
/// characters, as where a word ends can't be seen there.
fn for_each_word<'a>(text: &'a str, mut f: impl FnMut(&'a str)) {
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let mut end = start + c.len_utf8();
        if without_spaces(c) {
            let mut before = start;
            let mut alone = true;
            while let Some((at, next)) = chars.next_if(|(_, c)| without_spaces(*c)) {
                f(&text[before..at + next.len_utf8()]);
                (before, alone) = (at, false);
            }
            if alone {
                f(&text[start..end]);
            }
        } else if c.is_alphanumeric() {
            while let Some((at, next)) = chars.next_if(|(_, c)| c.is_alphanumeric() && !without_spaces(*c)) {
                end = at + next.len_utf8();
            }
            f(&text[start..end]);
        }
    }
}

/// Han characters, Hiragana, Katakana and Hangul.
fn without_spaces(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0x20000..=0x2A6DF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<&str> {
        let mut all = Vec::new();
        for_each_word(text, |w| all.push(w));
        all
    }

    fn search(question: &str, texts: &[&str]) -> Vec<(i64, bool, f32)> {
        let chunks: Vec<ChunkDetail> = (1..)
            .zip(texts)
            .map(|(id, t)| ChunkDetail { id, note_id: id, text: t.to_string() })
            .collect();
        word_search(question, &chunks).into_iter().map(|m| (m.chunk_id, m.verbatim, m.share)).collect()
    }

    #[test]
    fn words_of_both_kinds_of_writing() {
        assert_eq!(words("c++, a café in 2024_05"), ["c", "a", "café", "in", "2024", "05"]);
        assert_eq!(words("去日本玩"), ["去日", "日本", "本玩"]);
        assert_eq!(words("买switch游戏 了"), ["买", "switch", "游戏", "了"]);
        assert!(words(" -- ").is_empty());
    }

    #[test]
    fn finds_words_in_any_order() {
        let found = search("noodles in Toronto", &["Toronto: good noodles", "Rain in Ottawa", "Nothing here"]);
        assert_eq!(found.iter().map(|f| f.0).collect::<Vec<_>>(), [1, 2]);
        assert!(!found[0].1);
        assert!(found[0].2 > found[1].2);
    }

    #[test]
    fn a_rare_word_says_more_than_a_common_one() {
        let found = search("walk kennel", &["walk walk walk", "a walk", "the kennel", "walk again"]);
        assert_eq!(found[0].0, 3);
        assert!(found[0].2 > 0.5);
    }

    #[test]
    fn a_word_that_no_note_has_lowers_the_share() {
        let with = |q| search(q, &["an old bike", "a new car"])[0].2;
        assert!((with("bike") - 1.0).abs() < 1e-6);
        assert!(with("bike zeppelin") < 0.5);
    }

    #[test]
    fn the_exact_words_come_first() {
        let found = search("gate change", &["change, gate, change, gate", "after the long wait there was a gate change"]);
        assert_eq!(found.iter().map(|f| (f.0, f.1)).collect::<Vec<_>>(), [(2, true), (1, false)]);
        assert!((found[1].2 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn finds_an_unfinished_word() {
        assert_eq!(search("restau", &["A new restaurant", "Home"]), [(1, true, 1.0)]);
    }

    #[test]
    fn a_short_word_is_not_found_inside_of_others() {
        assert_eq!(search("AI", &["an email that said so", "about ai.", "买ai玩具"]).iter().map(|f| f.0).collect::<Vec<_>>(), [3, 2]);
        assert!(search("go", &["a google account"]).is_empty());
        assert_eq!(search("c++", &["learn c++20"]), [(1, true, 1.0)]);
    }

    #[test]
    fn the_inside_of_a_word_comes_last() {
        let found = search("rent", &["current", "the rent and a lot of other things to pay", "different"]);
        assert_eq!(found, [(2, true, 1.0), (1, false, 1.0), (3, false, 1.0)]);
    }

    #[test]
    fn one_letter_is_not_searched_but_one_character_is() {
        assert!(search("a", &["a b c"]).is_empty());
        assert!(search("  ", &["a b c"]).is_empty());
        assert_eq!(search("猫", &["我的猫很懒", "狗"]), [(1, true, 1.0)]);
    }

    #[test]
    fn a_title_is_known_in_any_spelling() {
        let titled = |question: &str, title: &str| {
            let text = format!("# {title}\n\nsomething about the chain of a cruise");
            word_search(question, &[ChunkDetail { id: 1, note_id: 1, text }])[0].is_title
        };
        assert!(titled("proton proton chain", "Proton-Proton Chain"));
        assert!(titled("Cruise", "Travel/Cruise"));
        assert!(titled("travel/cruise", "Travel___Cruise"));
        assert!(!titled("travel", "Travel/Cruise"));
        assert!(!titled("chain", "Proton-Proton Chain"));
    }

    #[test]
    fn a_shorter_chunk_wins_with_the_same_words() {
        let long = format!("日本 {}", "x ".repeat(500));
        assert_eq!(search("日本", &[&long, "去日本"]).iter().map(|f| f.0).collect::<Vec<_>>(), [2, 1]);
    }

    #[test]
    fn no_chunks_no_matches() {
        assert!(search("anything", &[]).is_empty());
    }

    #[test]
    fn a_name_is_not_found_inside_of_another_word() {
        for (text, word) in [("dota2 after dinner", "dota"), ("two tires", "tire"), ("打dota了", "dota"), ("see [[games/eu4]]", "eu4"), ("去健身房", "健身"), ("the d4-d5", "d4")] {
            assert!(has_word(text, word), "{word} in {text}");
        }
        for (text, word) in [("so tired", "tire"), ("entire", "tire"), ("eu4", "eu"), ("europe", "eu"), ("dota2x", "dota"), ("gyms", "gym")] {
            assert!(!has_word(text, word), "{word} in {text}");
        }
        assert_eq!(place_of("tired of tires", "tire"), Some(9));
    }
}
