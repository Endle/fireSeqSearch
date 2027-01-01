//! The parts of a chunk that a search can show. A search shows the one that is closest to
//! the question, so each needs an embedding. Embedding those of ten hits took a search 3 to
//! 5 seconds on a CPU, while the ranking takes milliseconds. So the indexer prepares them.

use std::collections::HashMap;

use crate::indexer::chunker::split_into_obsidian_units;
use crate::indexer::pipeline::embed_chunks;
use crate::llm_backend::LlmBackend;
use crate::note_intake::{is_stub_unit, split_into_top_level_units, NotebookSoftware};

/// Hash of the embedded text, so an unchanged bullet keeps its embedding when its note
/// changes.
pub type Key = [u8; 32];

pub struct Snippet {
    pub key: Key,
    pub shown: String,
    /// `shown` under the page title, like the chunks themselves. So a short bullet that
    /// fits the title wins, which is what we want.
    embedded: String,
}

/// The bullets (Logseq) or sections (Obsidian) of a chunk. If there is only one, it is
/// shown without a comparison and needs no embedding.
pub fn snippets(software: &NotebookSoftware, page_title: &str, chunk_text: &str) -> Vec<Snippet> {
    let body = strip_title_prefix(chunk_text, page_title);
    let shown: Vec<String> = match software {
        NotebookSoftware::Logseq => {
            split_into_top_level_units(body).iter().filter(|u| !is_stub_unit(u)).map(|u| u.join("\n")).collect()
        }
        NotebookSoftware::Obsidian => {
            // Obsidian chunks aren't bullet trees. Split on `#` headings; if the chunk has
            // none, the whole body is the unit.
            let units = split_into_obsidian_units(body);
            let units = if units.is_empty() { vec![body.to_string()] } else { units };
            // A heading alone says nothing that the page title doesn't. Its text was an
            // image, or fell into the next unit.
            let units = units.iter().map(|u| u.trim_end().to_string());
            units.filter(|u| !u.trim().is_empty() && !heading_only(u)).collect()
        }
    };
    let snippet = |shown: String| {
        let embedded = format!("# {page_title}\n\n{shown}");
        Snippet { key: *blake3::hash(embedded.as_bytes()).as_bytes(), shown, embedded }
    };
    shown.into_iter().map(snippet).collect()
}

pub async fn embed_snippets(backend: &LlmBackend, all: &[&Snippet]) -> Result<HashMap<Key, Vec<f32>>, String> {
    let texts: Vec<String> = all.iter().map(|s| s.embedded.clone()).collect();
    let embeddings = embed_chunks(backend, &texts).await?;
    if embeddings.len() != all.len() {
        return Err(format!("expected {} snippet embeddings, got {}", all.len(), embeddings.len()));
    }
    Ok(all.iter().map(|s| s.key).zip(embeddings).collect())
}

/// True if `unit` is either a single ATX heading line, or a heading line
/// followed only by blank lines. Used to discard heading-only sections from
/// snippet candidates in the Obsidian path.
fn heading_only(unit: &str) -> bool {
    let mut saw_heading = false;
    for line in unit.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if !saw_heading {
            let after_hashes = t.trim_start_matches('#');
            let is_heading = after_hashes.len() < t.len()
                && matches!(after_hashes.chars().next(), Some(' ') | Some('\t'));
            if !is_heading {
                return false;
            }
            saw_heading = true;
        } else {
            // Any non-blank line after the heading means there's a body.
            return false;
        }
    }
    saw_heading
}

/// Strip the `# {page_title}\n\n` prefix the chunker prepends, returning the
/// raw body. Falls back to the original string if the prefix isn't present.
fn strip_title_prefix<'a>(chunk_text: &'a str, page_title: &str) -> &'a str {
    let prefix = format!("# {}\n\n", page_title);
    chunk_text.strip_prefix(&prefix).unwrap_or(chunk_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bullet_keeps_its_key_when_others_change() {
        let of = |title: &str, body: &str| snippets(&NotebookSoftware::Logseq, title, &format!("# {title}\n\n{body}"));
        let old = of("Pet", "- walk\n\t- in the park\n- food\n-\n");
        assert_eq!(old.iter().map(|s| s.shown.as_str()).collect::<Vec<_>>(), ["- walk\n\t- in the park", "- food"]);
        let new = of("Pet", "- food\n- walk");
        assert!(new[0].key == old[1].key && new[1].key != old[0].key);
        assert!(of("Shop", "- food")[0].key != new[0].key, "the title is part of it");
    }

    #[test]
    fn heading_only_detects_heading_with_no_body() {
        assert!(heading_only("## Calculations from Transit Observations"));
        assert!(heading_only("## Calculations\n\n"));
        assert!(heading_only("   ### Heading with leading ws  "));
        // Heading + body line → not heading-only.
        assert!(!heading_only("## H\nbody text"));
        assert!(!heading_only("## H\n\nbody text"));
        // Not a heading at all.
        assert!(!heading_only("body text"));
        assert!(!heading_only("#tag is not a heading"));
        // Empty.
        assert!(!heading_only(""));
        assert!(!heading_only("   \n\n"));
    }
}
