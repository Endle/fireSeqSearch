use std::collections::HashMap;

use log::info;

use crate::config::ServerInformation;
use crate::indexer::snippets::{embed_snippets, snippets, Key, Snippet};
use crate::indexer::store::{ChunkDetail, NoteDetail};
use crate::indexer::{IndexerHandle, Store};
use crate::llm_backend::LlmBackend;
use crate::note_intake::NotebookSoftware;
use crate::post_query::app_uri::generate_uri_v2;
use crate::word_search::{word_search, WordMatch};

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

/// More than the best place in both rankings gives, so a note that has the question as its
/// title is always first.
const TITLE_BONUS: f32 = 2.0 / RRF_K;

/// The notes of an ordinary search.
pub const SEARCH_HITS: usize = 10;

/// From this similarity on, the best match is probably about the question; below it
/// we treat the source set as "loosely related" and switch to the low-confidence
/// answer mode of `/ask`. Measured with bge-m3 on the author's notebook:
/// 43 of 45 questions about the notes reach 0.54 and 41 reach 0.56, against 5 and 1
/// of 24 questions about things that aren't in them. The fused `score` can't tell
/// these apart: some note always ranks first.
pub const CONFIDENT_SIMILARITY: f32 = 0.55;

#[derive(Clone, Debug, serde::Serialize)]
pub struct PageHit {
    pub title: String,
    /// Inside the notebook.
    #[serde(skip)]
    pub rel_path: String,
    pub logseq_uri: String,
    pub score: f32,
    pub top_snippet: String,
    pub chunk_id: i64,
    /// Cosine similarity of the shown chunk, or 1 if it contains the query word
    /// for word or has it as its title. Unlike `score`, which only knows ranks, this says how good a match is.
    #[serde(skip)]
    pub similarity: f32,
    /// Whether it is probably about the question, see `CONFIDENT_SIMILARITY`.
    pub near: bool,
}

/// The best `limit` notes for a question, best first.
pub async fn semantic_query(
    term: &str,
    limit: usize,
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
    // top-200. The word search can still bring up these chunks.
    dense_scored.retain(|(s, _)| *s >= min_score);
    dense_scored.truncate(RANK_DEPTH);
    let similarity: HashMap<i64, f32> = dense_scored.iter().map(|(s, id)| (*id, *s)).collect();
    let dense_rank: HashMap<i64, usize> = dense_scored
        .iter()
        .enumerate()
        .map(|(i, (_, id))| (*id, i))
        .collect();

    // ---- Word pass ----------------------------------------------------
    // Finds names and exact terms, which an embedding blurs.
    let all_chunks = store.get_all_chunks().map_err(|e| e.to_string())?;
    let word_matches = word_search(term, &all_chunks);
    let word_rank = word_ranks(&word_matches);
    let id_to_detail: HashMap<i64, ChunkDetail> = all_chunks.into_iter().map(|c| (c.id, c)).collect();

    // ---- Per-chunk RRF, projected to per-note --------------------------
    // For each candidate chunk: RRF score = 1/(k + dense_rank) + share/(k + word_rank),
    // with absent ranks contributing 0. `share` is how much of the question the chunk has:
    // without it, a question in the other language ranks by a few common words. Then per
    // note, take the chunk with the highest RRF as the display anchor.
    let candidate_chunks: std::collections::BTreeSet<i64> =
        dense_rank.keys().chain(word_rank.keys()).copied().collect();
    let mut note_best_chunk: HashMap<i64, (f32, i64)> = HashMap::new();
    for cid in &candidate_chunks {
        let d = dense_rank
            .get(cid)
            .map(|r| 1.0 / (RRF_K + *r as f32))
            .unwrap_or(0.0);
        let w = word_rank
            .get(cid)
            .map(|(r, m)| m.share / (RRF_K + *r as f32) + if m.is_title { TITLE_BONUS } else { 0.0 })
            .unwrap_or(0.0);
        let rrf = d + w;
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
        "hybrid retrieval: chunks={} dense_kept={} (top={:.3}, ≥{:.3}) word_kept={} (top share={:.2}) → fused notes={}",
        chunk_total,
        dense_rank.len(),
        top_chunk_score,
        min_score,
        word_rank.len(),
        word_matches.first().map_or(0.0, |m| m.share),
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
    note_hits.truncate(limit);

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
            if word_rank.get(chunk_id).is_some_and(|(_, m)| m.verbatim || m.is_title) { 1.0 } else { similarity.get(chunk_id).copied().unwrap_or(0.0) };
        result.push(PageHit {
            title: note.page_title.clone(),
            rel_path: note.rel_path.clone(),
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

/// The place of each of the first `RANK_DEPTH` chunks. Also of those with the question as their
/// title, wherever they are: a long note that says a common word once is far down.
fn word_ranks(matches: &[WordMatch]) -> HashMap<i64, (usize, &WordMatch)> {
    let ranked = matches.iter().enumerate().filter(|(rank, m)| *rank < RANK_DEPTH || m.is_title);
    ranked.map(|(rank, m)| (m.chunk_id, (rank, m))).collect()
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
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
    fn a_note_with_the_question_as_its_title_keeps_its_rank() {
        let chunk = |id: i64, text: String| ChunkDetail { id, note_id: id, text };
        let mut chunks: Vec<ChunkDetail> = (1..=300).map(|id| chunk(id, format!("# Day {id}\n\n- travel plans"))).collect();
        chunks.push(chunk(999, format!("# Travel\n\n- {}", "a long list of places ".repeat(50))));
        let matches = word_search("travel", &chunks);
        let ranks = word_ranks(&matches);
        assert_eq!(ranks.len(), RANK_DEPTH + 1);
        let (rank, found) = ranks[&999];
        assert!(rank > RANK_DEPTH && found.is_title, "a long note is far down");
    }
}
