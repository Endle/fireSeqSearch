use std::collections::HashMap;

use log::info;

use crate::config::ServerInformation;
use crate::indexer::snippets::{embed_snippets, snippets, Key, Snippet};
use crate::indexer::store::{ChunkDetail, NoteDetail};
use crate::indexer::{IndexerHandle, Store};
use crate::llm_backend::LlmBackend;
use crate::note_intake::NotebookSoftware;
use crate::post_query::app_uri::generate_uri_v2;

/// Hard cap on displayed snippet length. Long enough for a parent bullet plus
/// several descendants; short enough that result cards don't explode.
const SNIPPET_MAX_CHARS: usize = 500;

/// Reciprocal Rank Fusion constant. 60 is the canonical value from the
/// original Cormack et al. paper; it just works across most retrieval-system
/// pairs without per-system calibration, which is the whole point of using
/// RRF over weighted-score fusion.
const RRF_K: f32 = 60.0;

/// Top-N kept per ranking before fusion. Wide enough that the right chunk
/// almost always lands in at least one list; narrow enough that a low-relevance
/// chunk at rank 199 contributes ≤1/(60+199) ≈ 0.004 to the fused score, which
/// is dominated by any chunk that ranks well in the other list.
const RANK_DEPTH: usize = 200;

/// From this similarity on, the best match is probably about the question; below it
/// we treat the source set as "loosely related" and switch to the low-confidence
/// answer mode of `/ask`. Measured with bge-m3 on the author's notebook:
/// 43 of 45 questions about the notes reach 0.54 and 41 reach 0.56, against 5 and 1
/// of 24 questions about things that aren't in them. The fused `score` can't tell
/// these apart: some note always ranks first.
pub const CONFIDENT_SIMILARITY: f32 = 0.55;

#[derive(serde::Serialize)]
pub struct PageHit {
    pub title: String,
    pub logseq_uri: String,
    pub score: f32,
    pub top_snippet: String,
    pub chunk_id: i64,
    /// Cosine similarity of the shown chunk, or 1 if it contains the query word
    /// for word. Unlike `score`, which only knows ranks, this says how good a match is.
    #[serde(skip)]
    pub similarity: f32,
    /// Whether it is probably about the question, see `CONFIDENT_SIMILARITY`.
    pub near: bool,
}

pub async fn semantic_query(
    term: &str,
    backend: &LlmBackend,
    indexer: &IndexerHandle,
    store: &Store,
    min_score: f32,
    server_info: &ServerInformation,
) -> Result<Vec<PageHit>, String> {
    let embeddings = backend
        .embed(&[term.to_string()])
        .await
        .map_err(|e| e.to_string())?;
    let query_emb = embeddings
        .into_iter()
        .next()
        .ok_or_else(|| "no embedding returned".to_string())?;

    // ---- Dense pass ---------------------------------------------------
    // bge-m3 returns L2-normalised vectors, so dot product == cosine similarity.
    let vec = indexer.vec.read().await;
    let mut dense_scored: Vec<(f32, i64)> = vec
        .iter()
        .map(|(id, emb)| (dot(emb, &query_emb), *id))
        .collect();
    let chunk_total = vec.len();
    drop(vec);
    dense_scored
        .sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let top_chunk_score = dense_scored.first().map(|(s, _)| *s).unwrap_or(0.0);
    // Gate dense's contribution by min_score: anything below threshold is
    // semantically too weak to be worth ranking even at the bottom of the
    // top-200. The lexical pass still gets a chance to surface these chunks
    // if they're a strong literal/page-level match.
    dense_scored.retain(|(s, _)| *s >= min_score);
    dense_scored.truncate(RANK_DEPTH);
    let similarity: HashMap<i64, f32> = dense_scored.iter().map(|(s, id)| (*id, *s)).collect();
    let dense_rank: HashMap<i64, usize> = dense_scored
        .iter()
        .enumerate()
        .map(|(i, (_, id))| (*id, i))
        .collect();

    // ---- Lexical pass -------------------------------------------------
    // Substring scan: cheap at this scale and dodges every CJK-tokenizer
    // gotcha in SQLite FTS5. Solves the bare-keyword failure mode (e.g.
    // 2-char queries like `日本`) that dense retrieval can't because a
    // bare-token query embedding doesn't sit near any specific chunk's
    // topic-mixture vector. See PROGRESS.md / hybrid-retrieval notes.
    let all_chunks: Vec<ChunkDetail> =
        if should_run_lexical(term) {
            store.get_all_chunks().map_err(|e| e.to_string())?
        } else {
            Vec::new()
        };
    let mut lex_scored: Vec<(f32, i64)> = Vec::new();
    let mut top_lex_score = 0.0f32;
    if !all_chunks.is_empty() {
        let q_lower = term.to_lowercase();
        for c in &all_chunks {
            let s = lexical_score(&q_lower, &c.text);
            if s > 0.0 {
                if s > top_lex_score {
                    top_lex_score = s;
                }
                lex_scored.push((s, c.id));
            }
        }
        lex_scored
            .sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        lex_scored.truncate(RANK_DEPTH);
    }
    let lex_rank: HashMap<i64, usize> = lex_scored
        .iter()
        .enumerate()
        .map(|(i, (_, id))| (*id, i))
        .collect();

    // ---- Build chunk-detail lookup for every candidate ----------------
    // Dense candidates that aren't in `all_chunks` (because lexical was
    // skipped) need their detail fetched. When lexical ran, `all_chunks`
    // already covers everything.
    let id_to_detail: HashMap<i64, ChunkDetail> = if !all_chunks.is_empty() {
        all_chunks.into_iter().map(|c| (c.id, c)).collect()
    } else {
        let ids: Vec<i64> = dense_rank.keys().copied().collect();
        store
            .get_chunks_by_ids(&ids)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|c| (c.id, c))
            .collect()
    };

    // ---- Per-chunk RRF, projected to per-note --------------------------
    // For each candidate chunk: RRF score = 1/(k + dense_rank) + 1/(k + lex_rank),
    // with absent ranks contributing 0. Then per note, take the chunk with
    // the highest RRF as the display anchor.
    let candidate_chunks: std::collections::BTreeSet<i64> =
        dense_rank.keys().chain(lex_rank.keys()).copied().collect();
    let mut note_best_chunk: HashMap<i64, (f32, i64)> = HashMap::new();
    for cid in &candidate_chunks {
        let d = dense_rank
            .get(cid)
            .map(|r| 1.0 / (RRF_K + *r as f32))
            .unwrap_or(0.0);
        let l = lex_rank
            .get(cid)
            .map(|r| 1.0 / (RRF_K + *r as f32))
            .unwrap_or(0.0);
        let rrf = d + l;
        if let Some(detail) = id_to_detail.get(cid) {
            let entry = note_best_chunk
                .entry(detail.note_id)
                .or_insert((rrf, *cid));
            if rrf > entry.0 {
                *entry = (rrf, *cid);
            }
        }
    }

    let mut note_hits: Vec<(f32, i64, i64)> =
        note_best_chunk.iter().map(|(note_id, (rrf, chunk_id))| (*rrf, *note_id, *chunk_id)).collect();

    info!(
        "hybrid retrieval: chunks={} dense_kept={} (top={:.3}, ≥{:.3}) lex_kept={} (top={:.3}) → fused notes={}",
        chunk_total,
        dense_rank.len(),
        top_chunk_score,
        min_score,
        lex_rank.len(),
        top_lex_score,
        note_hits.len(),
    );

    if note_hits.is_empty() {
        return Ok(vec![]);
    }
    // Equal scores are common: the same rank, one in each list. The closer one goes first.
    let closeness = |chunk_id: &i64| similarity.get(chunk_id).copied().unwrap_or(0.0);
    note_hits.sort_by(|a, b| {
        b.0.total_cmp(&a.0).then_with(|| closeness(&b.2).total_cmp(&closeness(&a.2))).then(a.1.cmp(&b.1))
    });
    note_hits.truncate(10);

    let note_ids: Vec<i64> = note_hits.iter().map(|(_, note_id, _)| *note_id).collect();
    let note_details = store.get_notes_by_ids(&note_ids).map_err(|e| e.to_string())?;
    let note_map: HashMap<i64, &NoteDetail> =
        note_details.iter().map(|n| (n.id, n)).collect();

    // Split each anchor chunk back into the top-level bullets the chunker packed in,
    // and show the one that is closest to the query.
    let snippet_map = select_snippets(
        &note_hits,
        &id_to_detail,
        &note_map,
        backend,
        store,
        &query_emb,
        &server_info.software,
    )
        .await
        .map_err(|e| e.to_string())?;

    let mut result = Vec::new();
    for (score, note_id, chunk_id) in &note_hits {
        let note = match note_map.get(note_id) {
            Some(n) => n,
            None => continue,
        };
        let Some(chunk) = id_to_detail.get(chunk_id) else { continue };
        let snippet = snippet_map
            .get(chunk_id)
            .cloned()
            .unwrap_or_else(|| first_content_line(&chunk.text, &note.page_title));
        let logseq_uri = generate_uri_v2(&note.page_title, &note.rel_path, server_info);
        info!(
            "hit: page={:?} score={:.3} chunk_id={} chunk_text={:?}",
            note.page_title,
            score,
            chunk_id,
            preview(&chunk.text, 200),
        );

        let similarity =
            if lex_rank.contains_key(chunk_id) { 1.0 } else { similarity.get(chunk_id).copied().unwrap_or(0.0) };
        result.push(PageHit {
            title: note.page_title.clone(),
            logseq_uri,
            score: *score,
            top_snippet: truncate_chars(&snippet, SNIPPET_MAX_CHARS),
            chunk_id: *chunk_id,
            similarity,
            near: similarity >= CONFIDENT_SIMILARITY,
        });
    }

    Ok(result)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// Lexical match score: log-normalized term frequency, length-normalized.
/// Mimics BM25's saturation without needing IDF / inverted index. `query`
/// is already lowercased by the caller; `chunk_text` is lowercased here.
/// Returns 0.0 if the query doesn't appear in the chunk.
fn lexical_score(query_lower: &str, chunk_text: &str) -> f32 {
    if query_lower.is_empty() {
        return 0.0;
    }
    let lowered = chunk_text.to_lowercase();
    let tf = lowered.matches(query_lower).count();
    if tf == 0 {
        return 0.0;
    }
    (1.0 + tf as f32).ln() / (1.0 + chunk_text.chars().count() as f32).ln()
}

/// Decide whether to run the lexical pass. 1-char ASCII queries (`"a"`,
/// `"C"`) match thousands of chunks and contribute noise via RRF; we skip
/// them. 1-char CJK queries are kept because a single Han character is a
/// meaningful concept word.
fn should_run_lexical(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut chars = trimmed.chars();
    let first = match chars.next() {
        Some(c) => c,
        None => return false,
    };
    if chars.next().is_some() {
        // 2+ chars: always run
        return true;
    }
    // Exactly 1 char: only run if it's a CJK/Hangul/Kana ideograph or syllable.
    is_cjk_meaningful_char(first)
}

fn is_cjk_meaningful_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x4E00..=0x9FFF       // CJK Unified Ideographs
        | 0x3400..=0x4DBF     // CJK Extension A
        | 0x20000..=0x2A6DF   // CJK Extension B
        | 0x3040..=0x309F     // Hiragana
        | 0x30A0..=0x30FF     // Katakana
        | 0xAC00..=0xD7AF     // Hangul Syllables
    )
}

fn preview(s: &str, max_chars: usize) -> String {
    let cleaned = s.replace('\n', " ⏎ ");
    if cleaned.chars().count() <= max_chars {
        cleaned
    } else {
        let truncated: String = cleaned.chars().take(max_chars).collect();
        format!("{}…", truncated)
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max_chars).collect();
        format!("{}…", truncated)
    }
}

/// Pick the first non-empty line from `text` that isn't the `# {title}` prefix
/// the chunker prepends. Falls back to the first non-empty line, then "".
/// Used as a last-resort when snippet selection has no candidates.
fn first_content_line(text: &str, page_title: &str) -> String {
    let title_line = format!("# {}", page_title);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == title_line {
            continue;
        }
        return line.to_string();
    }
    String::new()
}

/// The bullet or section of each anchor chunk that fits the question best, by chunk id.
/// The indexer prepares their embeddings (`Indexer::prepare_snippets`); what it hasn't
/// come to yet is embedded here, and kept. That takes seconds on a CPU.
async fn select_snippets(
    note_hits: &[(f32, i64, i64)],
    id_to_detail: &HashMap<i64, ChunkDetail>,
    note_map: &HashMap<i64, &NoteDetail>,
    backend: &LlmBackend,
    store: &Store,
    query_emb: &[f32],
    software: &NotebookSoftware,
) -> Result<HashMap<i64, String>, String> {
    let mut best: HashMap<i64, String> = HashMap::new();
    let mut open: Vec<(i64, Vec<Snippet>)> = Vec::new();
    for (_, note_id, chunk_id) in note_hits {
        let (Some(chunk), Some(note)) = (id_to_detail.get(chunk_id), note_map.get(note_id)) else { continue };
        let mut all = snippets(software, &note.page_title, &chunk.text);
        match all.len() {
            0 => {}
            1 => drop(best.insert(*chunk_id, all.remove(0).shown)),
            _ => open.push((*chunk_id, all)),
        }
    }

    let keys: Vec<Key> = open.iter().flat_map(|(_, all)| all.iter().map(|s| s.key)).collect();
    let mut ready = store.get_snippets(&keys).map_err(|e| e.to_string())?;
    let missing: Vec<&Snippet> = open.iter().flat_map(|(_, all)| all).filter(|s| !ready.contains_key(&s.key)).collect();
    if !missing.is_empty() {
        info!("{} of {} snippets were not prepared yet", missing.len(), keys.len());
        let new = embed_snippets(backend, &missing).await?;
        store.add_snippets(&new).map_err(|e| e.to_string())?;
        ready.extend(new);
    }

    for (chunk_id, all) in open {
        let score = |s: &Snippet| ready.get(&s.key).map_or(0.0, |e| dot(e, query_emb));
        let mut top: Option<(f32, Snippet)> = None;
        for s in all {
            let score = score(&s);
            if top.as_ref().is_none_or(|t| score > t.0) {
                top = Some((score, s));
            }
        }
        best.extend(top.map(|(_, s)| (chunk_id, s.shown)));
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_score_counts_occurrences_and_normalizes() {
        let s1 = lexical_score("日本", "去日本旅游，日本的拉面好吃");
        let s0 = lexical_score("日本", "completely unrelated content");
        let s_long = lexical_score(
            "日本",
            &("日本 ".to_string() + &"x".repeat(500)),
        );
        let s_short = lexical_score("日本", "去日本");
        assert!(s1 > 0.0);
        assert_eq!(s0, 0.0);
        // Same TF=1 but shorter chunk should score higher (length normalization).
        assert!(s_short > s_long);
    }

    #[test]
    fn lexical_score_is_case_insensitive_for_ascii() {
        // Caller is expected to pre-lowercase the query.
        let s = lexical_score("japan", "I went to JAPAN last spring");
        assert!(s > 0.0);
    }

    #[test]
    fn should_run_lexical_skips_one_char_ascii() {
        assert!(!should_run_lexical("a"));
        assert!(!should_run_lexical("C"));
        assert!(!should_run_lexical(" a "));
        assert!(!should_run_lexical(""));
    }

    #[test]
    fn should_run_lexical_keeps_one_char_cjk() {
        assert!(should_run_lexical("日"));
        assert!(should_run_lexical("猫"));
        assert!(should_run_lexical("あ"));
    }

    #[test]
    fn should_run_lexical_runs_for_multi_char() {
        assert!(should_run_lexical("日本"));
        assert!(should_run_lexical("japan"));
        assert!(should_run_lexical("ab"));
    }
}
