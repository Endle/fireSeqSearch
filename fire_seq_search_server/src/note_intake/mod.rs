//! First-phase note ingestion: receive raw note-app markdown bytes from the
//! walker, and normalize the dialect-specific syntax (Logseq macros and bullet
//! grammar, Obsidian frontmatter, image embeds, …) into clean text.
//!
//! This layer is deliberately decoupled from the query / embedding / storage /
//! LLM concerns. It only knows about notebook dialects. Supporting a new
//! notebook app or a new Logseq macro means a localized edit here.

use regex::Regex;

pub mod logseq;
pub mod obsidian;

pub use logseq::{is_stub_unit, split_into_top_level_units, strip_macros};

/// Which notebook app a vault belongs to. Drives dialect-specific behavior
/// in this module and (via re-export) elsewhere in the crate.
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub enum NotebookSoftware {
    Logseq,
    Obsidian,
}

/// Strip dialect-specific syntax from raw note markdown, leaving text that
/// downstream stages (the chunker) can consume directly.
///
/// Runs a small shared pass (frontmatter, image embeds — both dialects use
/// them) and then dispatches to the per-flavour strip function. Adding a new
/// dialect rule belongs in the matching submodule, not here.
pub fn preprocess(software: &NotebookSoftware, raw: &str) -> String {
    let s = shared_strip(raw);
    match software {
        NotebookSoftware::Logseq => logseq::strip(&s),
        NotebookSoftware::Obsidian => obsidian::strip(&s),
    }
}

/// Pass shared between dialects: YAML frontmatter and image embeds. Both
/// Logseq and Obsidian files can carry these, so handling them once before
/// the per-flavour strip avoids duplication.
fn shared_strip(raw: &str) -> String {
    lazy_static! {
        static ref FRONTMATTER: Regex = Regex::new(r"(?s)\A---\n.*?\n---\n?").unwrap();
        // Image embeds in both syntaxes contribute nothing to retrieval and
        // crowd snippets — an Obsidian page that starts with
        // `![[diagram.svg|align:center|550]]` would otherwise return the embed
        // markup as its top_snippet. We strip the whole embed (alt text
        // included for the standard MD form), not just the URL, because the
        // alt is usually a filename like "Pasted image 20240101.png" — noise.
        static ref IMG_WIKI: Regex = Regex::new(r"!\[\[[^\]]*\]\]").unwrap();
        static ref IMG_MD: Regex = Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap();
    }
    let s = FRONTMATTER.replace(raw, "");
    let s = IMG_WIKI.replace_all(&s, "");
    IMG_MD.replace_all(&s, "").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGSEQ: &NotebookSoftware = &NotebookSoftware::Logseq;
    const OBSIDIAN: &NotebookSoftware = &NotebookSoftware::Obsidian;

    #[test]
    fn obsidian_frontmatter_stripped_by_shared_pass() {
        let md = "---\ntitle: Foo\n---\nBody.\n";
        let out = preprocess(OBSIDIAN, md);
        assert!(!out.contains("title: Foo"));
        assert!(out.contains("Body."));
    }

    #[test]
    fn image_embeds_stripped_for_both_dialects() {
        let md = "![[diagram.svg]] some prose\n";
        assert!(!preprocess(LOGSEQ, md).contains("diagram.svg"));
        assert!(!preprocess(OBSIDIAN, md).contains("diagram.svg"));
    }
}
