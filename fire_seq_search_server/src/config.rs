//! Application configuration surfaced to both the server's internal code and
//! to clients over `/server_info`. Adding fields is safe, removing or renaming
//! them is a breaking change.

use crate::note_intake::NotebookSoftware;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ServerInformation {
    pub notebook_path: String,
    pub notebook_name: String,
    pub enable_journal_query: bool,
    pub show_top_hits: usize,
    pub show_summary_single_line_chars_limit: usize,
    pub software: NotebookSoftware,
    pub convert_underline_hierarchy: bool,
    pub host: String,
    /// Server version (`crate::VERSION`).
    pub version: String,
    /// Feature list a client can go by, e.g. `["query", "kb"]`. Servers before it
    /// was added only have `/query` for certain.
    pub capabilities: Vec<String>,
}
