//! Obsidian input for the label index. A note's identity is its full vault path,
//! even when a link to it uses a short name, a heading, a block ID or an alias.

use std::collections::HashMap;
use std::path::Path;

use regex::Regex;

lazy_static! {
    static ref LINK: Regex = Regex::new(r"!?\[\[([^\[\]\n]+)\]\]").unwrap();
}

#[derive(Default)]
pub(super) struct Vault {
    // An ambiguous basename can't safely be assigned to either folder.
    short: HashMap<String, Option<String>>,
    templates: Option<String>,
    // Only blocks from the files the walker returned. Never open a path
    // supplied in a link. Duplicate IDs within one note are ambiguous.
    blocks: HashMap<String, Option<String>>,
}

impl Vault {
    pub fn new(root: &Path, paths: impl Iterator<Item = String>) -> Self {
        let config = std::fs::read(root.join(".obsidian/templates.json")).ok();
        let settings = config.and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
        let templates = settings
            .as_ref()
            .and_then(|s| s["folder"].as_str())
            .map(|s| s.trim_matches('/'))
            .filter(|s| !s.is_empty())
            .map(|s| format!("{s}/"));
        let mut vault = Self {
            short: HashMap::new(),
            templates,
            blocks: HashMap::new(),
        };
        for path in paths {
            if vault.template(&path) {
                continue;
            }
            let title = path.strip_suffix(".md").unwrap_or(&path);
            let stem = title.rsplit('/').next().unwrap();
            vault
                .short
                .entry(stem.to_lowercase())
                .and_modify(|v| *v = None)
                .or_insert_with(|| Some(title.to_string()));
        }
        vault
    }

    pub fn template(&self, path: &str) -> bool {
        self.templates
            .as_ref()
            .is_some_and(|folder| path.starts_with(folder))
    }

    fn clean(raw: &str) -> String {
        lazy_static! {
            static ref FENCE: Regex = Regex::new(r"(?ms)^ *```.*?^ *``` *$").unwrap();
            static ref HEADER: Regex = Regex::new(r"(?s)\A---\n(.*?)\n---(?:\n|$)").unwrap();
        }
        let raw = raw.replace("\r\n", "\n");
        let raw = HEADER.replace(&raw, |c: &regex::Captures| frontmatter_tags(&c[1]));
        FENCE.replace_all(&raw, "").into_owned()
    }

    pub fn index_blocks(&mut self, path: &str, raw: &str) {
        if self.template(path) || !raw.contains('^') {
            return;
        }
        lazy_static! {
            static ref ID: Regex =
                Regex::new(r"(?m)^([^\n]+?)[ \t]+\^([a-zA-Z0-9-]+)[ \t]*$").unwrap();
        }
        let title = path.strip_suffix(".md").unwrap_or(path);
        for c in ID.captures_iter(&Self::clean(raw)) {
            let text = c[1].trim();
            if !text.is_empty() {
                self.blocks
                    .entry(format!("{title}#^{}", &c[2]))
                    .and_modify(|slot| *slot = None)
                    .or_insert_with(|| Some(text.strip_prefix("- ").unwrap_or(text).to_string()));
            }
        }
    }

    /// Leave the canonical target for the label index. Day links still count
    /// towards detecting dated logs, but never turn the Daily folder into a topic.
    pub fn normalize(&self, raw: &str) -> String {
        lazy_static! {
            static ref BLOCK: Regex =
                Regex::new(r"(?m)(?:^|[ \t]+)\^[a-zA-Z0-9-]+[ \t]*$").unwrap();
        }
        let raw = Self::clean(raw);
        let raw = BLOCK.replace_all(&raw, "");
        self.links(&raw, true)
    }

    fn links(&self, raw: &str, expand: bool) -> String {
        LINK.replace_all(raw, |c: &regex::Captures| {
            let target = target(&c[1]);
            let path = self
                .short
                .get(&target.to_lowercase())
                .and_then(Option::as_deref)
                .unwrap_or(target);
            let stem = path.rsplit('/').next().unwrap();
            if self.template(path) {
                return c[1]
                    .split_once('|')
                    .map_or(stem, |(_, alias)| alias.trim())
                    .to_string();
            }
            if path.is_empty() || attachment(path) {
                return String::new();
            }
            let name = if day(stem) { stem } else { path };
            let link = match c[1].split_once('|').map(|(_, alias)| alias.trim()) {
                Some(alias) if !alias.is_empty() => format!("[[{name}|{alias}]]"),
                _ => format!("[[{name}]]"),
            };
            // One hop only. A normal link to a block is still just a link.
            if expand && c[0].starts_with('!') {
                if let Some((_, id)) = c[1]
                    .split('|')
                    .next()
                    .unwrap()
                    .trim_end_matches('\\')
                    .split_once("#^")
                {
                    if let Some(Some(text)) = self.blocks.get(&format!("{path}#^{id}")) {
                        return format!("!{link} · {}", self.links(text, false));
                    }
                }
            }
            link
        })
        .into_owned()
    }
}

/// Keep the path for the shared label parser and the displayed words for
/// passages. A day alias can name an event, so keep it alongside the date.
pub(super) fn display(line: &mut String) -> String {
    let words = LINK
        .replace_all(line, |c: &regex::Captures| {
            let (name, alias) = c[1].split_once('|').unwrap_or((&c[1], ""));
            if day(name) && !alias.is_empty() {
                format!("{alias} ({name})")
            } else if let Some((folder, stem)) = name.split_once('/') {
                // "Shopping log" alone can mean several stores. Keep the folder
                // for a basename link, even if its author spelled out that alias.
                let basename = stem.rsplit('/').next().unwrap();
                if (alias.is_empty() || alias == basename) && !basename.eq_ignore_ascii_case(folder)
                {
                    format!("{basename} ({folder})")
                } else if alias.is_empty() {
                    basename.to_string()
                } else {
                    alias.to_string()
                }
            } else if !alias.is_empty() {
                alias.to_string()
            } else {
                name.rsplit('/').next().unwrap().to_string()
            }
        })
        .into_owned();
    if line.contains('|') {
        *line = LINK
            .replace_all(line, |c: &regex::Captures| format!("[[{}]]", target(&c[1])))
            .into_owned();
    }
    words
}

/// Lists can elaborate a preceding paragraph and retain their indentation.
pub(super) fn depth(line: &str, indent: usize) -> usize {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if indent <= 3
        && (1..=6).contains(&hashes)
        && trimmed[hashes..].starts_with(char::is_whitespace)
    {
        return hashes;
    }
    let bullet = ["- ", "* ", "+ "].iter().any(|b| trimmed.starts_with(b));
    // A standalone transclusion can introduce the author's own comments.
    // Keep those until the next embed or Markdown heading.
    if trimmed.starts_with("![[") {
        return 7 + indent;
    }
    8 + indent + usize::from(bullet)
}

/// A day link at the beginning of a rendered line, with or without a short alias.
pub(super) fn dated_row(line: &str) -> bool {
    lazy_static! {
        static ref ROW: Regex = Regex::new(r"^(?:[^()]{1,20} \()?\d{4}-\d\d-\d\d\b").unwrap();
    }
    ROW.is_match(line)
}

/// Count distinct dated rows, including standalone dates and itinerary bullets.
pub(super) fn dated_list(lines: &[(usize, String)]) -> bool {
    lazy_static! {
        static ref DATE: Regex = Regex::new(
            r"(?i)^(?:#{1,6} )?(\d{4}-\d\d-\d\d|(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun|Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{1,2})\b|\[\[(\d{4}-\d\d-\d\d)\]\]"
        )
        .unwrap();
    }
    let days: std::collections::HashSet<_> = lines
        .iter()
        .filter_map(|(_, line)| {
            let c = DATE.captures(line)?;
            Some(c.get(1).or_else(|| c.get(2))?.as_str())
        })
        .collect();
    days.len() >= 4 && days.len() * 4 >= lines.iter().filter(|(d, _)| *d >= 7).count()
}

pub(super) fn target(link: &str) -> &str {
    let path = link
        .split(['|', '#'])
        .next()
        .unwrap()
        .trim()
        .trim_end_matches('\\') // escaped pipe in a Markdown table
        .trim_start_matches('/');
    path.strip_suffix(".md").unwrap_or(path)
}

pub(super) fn day(stem: &str) -> bool {
    stem.len() == 10 && stem.parse::<jiff::civil::Date>().is_ok()
}

fn attachment(path: &str) -> bool {
    matches!(
        path.rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "pdf" | "mp3" | "mp4" | "canvas")
    )
}

// Common inline and multi-line tags properties. Other properties aren't prose.
fn frontmatter_tags(header: &str) -> String {
    let mut tags = String::new();
    let mut in_tags = false;
    for line in header.lines() {
        let values = if let Some(values) = line.strip_prefix("tags:") {
            in_tags = true;
            values.trim().trim_matches(['[', ']'])
        } else if in_tags && line.trim_start().starts_with("- ") {
            line.trim_start()[2..].trim()
        } else {
            in_tags = false;
            continue;
        };
        for item in values.split(',') {
            let tag = item
                .trim()
                .trim_matches(['"', '\''])
                .trim_start_matches('#');
            if !tag.is_empty() && !tag.eq_ignore_ascii_case("journal") {
                tags.push_str(&format!("#{tag} "));
            }
        }
    }
    if !tags.is_empty() {
        tags.push('\n');
    }
    tags
}

/// The shared outline has a bullet for every block. In a vault, sections are
/// Markdown headings and the lists under them start at the left margin.
pub(super) fn markdown(model: &str, now: &str, properties: &str, body: &str) -> String {
    let model = serde_json::to_string(model).unwrap();
    let properties = properties.replace(":: ", ": ");
    let mut out = format!(
        "---\nfsq-generated: true\nfsq-model: {model}\nfsq-updated: \"{now}\"\n{properties}\n---\n"
    );
    for line in body.lines() {
        if let Some(heading) = line.strip_prefix("- ## ") {
            out += &format!("\n## {heading}\n\n");
        } else if line.trim() != "collapsed:: true" {
            out += &line
                .strip_prefix('\t')
                .unwrap_or(line)
                .replace('\t', "    ");
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_base::{
        memory::Memory,
        topics::Corpus,
        view::{PageText, Snapshot},
        KbPage, Pages, KB_NAMESPACE,
    };
    use crate::note_intake::NotebookSoftware;
    use std::fs;

    #[test]
    fn labels_from_links_and_properties_skip_dates_attachments_and_queries() {
        let vault = Vault::new(
            Path::new("."),
            ["Coffee/Pour-over.md", "A/Log.md", "B/Log.md"]
                .map(String::from)
                .into_iter(),
        );
        let raw = "---\r\ntags: [journal, Coffee/Beans]\r\nprice: 123\r\n---\r\n\
                   [[Pour-over#Steps|Brew]] ![[Daily/2026-12-13#^shot]] [[Log]] ^block\n\
                   ![[foo.png|200]]\n```query\ntask-todo:\"#now\"\n```";
        assert_eq!(
            vault.normalize(raw).trim(),
            "#Coffee/Beans \n[[Coffee/Pour-over|Brew]] [[2026-12-13]] [[Log]]"
        );
        assert_eq!(
            frontmatter_tags("tags:\n  - tea\n  - 'Coffee/Beans'\nother: foo"),
            "#tea #Coffee/Beans \n"
        );
    }

    #[test]
    fn aliases_preserve_the_target_and_show_the_readers_words() {
        let vault = Vault::new(Path::new("."), ["Games/Console.md".into()].into_iter());
        let mut line = vault.normalize(
            r"| [[Console\|NS2 bundle]] | [[Games/Console#Offers|sale]] | [[Daily/2026-12-11|order]] |",
        );
        assert_eq!(
            display(&mut line),
            "| NS2 bundle | sale | order (2026-12-11) |"
        );
        assert_eq!(
            line,
            "| [[Games/Console]] | [[Games/Console]] | [[2026-12-11]] |"
        );
    }

    #[test]
    fn block_embeds_resolve_only_visited_unique_blocks_for_one_hop() {
        let mut vault = Vault::new(Path::new("."), ["Daily/2026-12-15.md".into()].into_iter());
        vault.index_blocks("Daily/2026-12-15.md",
            "---\nsecret: private ^hidden\n---\n- [[Shop/Log|Shop]] sent $13 ^paid\nA ^copy\nB ^copy\n![[2026-12-15#^paid]] ^indirect\n```query\nprivate ^query\n```");
        let mut line = vault.normalize("![[2026-12-15#^paid]]");
        assert_eq!(display(&mut line), "2026-12-15 · Shop sent $13");
        assert_eq!(line, "[[2026-12-15]] · [[Shop/Log]] sent $13");
        assert_eq!(vault.normalize("[[2026-12-15#^paid]]"), "[[2026-12-15]]");
        for id in ["copy", "hidden", "query", "missing", "indirect"] {
            let link = format!("![[2026-12-15#^{id}]]");
            let text = vault.normalize(&link);
            assert!(
                !text.contains("private")
                    && !text.contains("sent")
                    && !text.contains(" · A")
                    && !text.contains(" · B")
            );
        }
    }

    #[test]
    fn embedded_receipt_includes_the_comment_in_its_section_only() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("2026-12-15.md"),
            "Mei repaid [[Shop/Log|Shop]] $13 ^paid\nUnrelated text",
        )
        .unwrap();
        for i in 1..=4 {
            fs::write(root.path().join(format!("bill{i}.md")),
                "## Bill\n### [[Shop/Log|Shop]] receipt\nCharge $50\n### Repayment\n![[2026-12-15#^paid]]\nNet cost $37\n### Something else\nIgnore this").unwrap();
        }
        let corpus = Corpus::read(root.path(), &NotebookSoftware::Obsidian).unwrap();
        let memory: Memory = serde_json::from_str(r#"{"model":"m","topics":[{"name":"Shop","about":"","kind":"Record","labels":["Shop"],"described_at":5}],"left":[],"lists":{},"texts":{}}"#).unwrap();
        let topics = corpus.recall(&memory);
        let passages = corpus.passages(&topics[0]);
        let parts: Vec<_> = passages
            .iter()
            .filter(|(n, _)| corpus.title(*n) == "bill1")
            .map(|(_, part)| part.as_str())
            .collect();
        assert_eq!(
            parts,
            [
                "## Bill / ### Shop receipt / Charge $50",
                "### Repayment / 2026-12-15 · Mei repaid Shop $13 / Net cost $37"
            ]
        );
    }

    #[test]
    fn dated_rows_count_distinct_days_only() {
        let rows = |lines: [&str; 4]| lines.map(|s| (8, s.to_string()));
        assert!(dated_list(&rows([
            "Sat 12 · drive",
            "Sun 13 · stop",
            "Mon 14 · arrive",
            "Tue 15 · rest"
        ])));
        assert!(!dated_list(&rows(["Sat 12", "Sat 12", "Mon 14", "Tue 15"])));
        assert!(depth("#tag", 0) > 6);
        assert_eq!(depth("### Schedule", 0), 3);
    }

    #[test]
    fn dense_date_sections_keep_the_last_result_in_a_separate_passage() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("Games")).unwrap();
        fs::write(root.path().join("Games/Results.md"),
            "## Time trials\n- [[Daily/2026-12-16|Dec 16]] First\n- [[2026-12-23]] Second\n- [[Daily/2026-12-30|Dec 30]] Personal best\n## Next session\nPractice").unwrap();
        for i in 0..4 {
            fs::write(root.path().join(format!("note{i}.md")), "[[Games/Results]]").unwrap();
        }
        let corpus = Corpus::read(root.path(), &NotebookSoftware::Obsidian).unwrap();
        let memory: Memory = serde_json::from_str(r#"{"model":"m","topics":[{"name":"Games","about":"","kind":"Record","labels":["Games"],"described_at":5}],"left":[],"lists":{},"texts":{}}"#).unwrap();
        let topics = corpus.recall(&memory);
        let passages = corpus.passages(&topics[0]);
        let parts: Vec<_> = passages
            .iter()
            .filter(|(n, _)| corpus.title(*n) == "Games/Results")
            .map(|(_, part)| part.as_str())
            .collect();
        assert_eq!(
            parts,
            [
                "## Time trials / Dec 16 (2026-12-16) First / 2026-12-23 Second",
                "Dec 30 (2026-12-30) Personal best",
                "## Next session / Practice"
            ]
        );
    }

    #[test]
    fn matching_heading_includes_its_body_and_stops_at_a_peer() {
        let root = tempfile::tempdir().unwrap();
        for i in 1..=5 {
            fs::write(root.path().join(format!("receipt{i}.md")),
                "## December\n### [[Shop/Log|Shop]] C1213\nCharged $364.99\n#### Refund\nReceived $13\n### Unrelated\nOther receipt\n").unwrap();
        }
        let corpus = Corpus::read(root.path(), &NotebookSoftware::Obsidian).unwrap();
        let memory: Memory = serde_json::from_str(r#"{"model":"m","topics":[{"name":"Shop","about":"","kind":"Record","labels":["Shop"],"described_at":5}],"left":[],"lists":{},"texts":{}}"#).unwrap();
        let topics = corpus.recall(&memory);
        let passages = corpus.passages(&topics[0]);
        assert_eq!(passages.len(), 5);
        assert_eq!(
            passages[0].1,
            "## December / ### Shop C1213 / Charged $364.99 / #### Refund / Received $13"
        );
    }

    #[test]
    fn vault_pages_use_yaml_headings_and_a_separate_namespace() {
        let root = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir().unwrap();
        let pages = Pages::new(root.path(), &NotebookSoftware::Obsidian);
        for name in ["../secret", "a/b", ".hidden", "bad#heading", "a\\b", ""] {
            assert!(pages.file(name).is_none());
        }
        let topic = KbPage::Of("T&T".into());
        fs::write(root.path().join("T&T.md"), "mine").unwrap();
        let outline =
            "- ## Records\n\t- **T&T**\n\t\t- 15 notes · start from [[T&T/T&T|T&T]]\n- ## Other\n";
        let when = "2027-01-01 10:11:12";
        let list = markdown(
            "qwen: local",
            when,
            "fsq-topics:: 1\nfsq-notes:: 15 of 16",
            outline,
        );
        let result = pages.replace(&KbPage::Topic, &list, backup.path()).unwrap();
        assert_eq!(result.file, format!("{KB_NAMESPACE}/Topic.md"));
        let copy = backup.path().join("copy.md");
        pages.link_from_list(&copy, "T&T").unwrap();
        let text = fs::read_to_string(pages.file("Topic").unwrap()).unwrap();
        assert!(text.contains("    - Page: [[fireSeqSearchKnowledgeBase/T&T]]\n\n## Other"));
        assert!(!text.contains("::"));
        let info = pages.info(&KbPage::Topic).unwrap();
        assert_eq!(
            (info.updated.as_deref(), info.topics, info.notes.as_deref()),
            (Some(when), Some(1), Some("15 of 16"))
        );

        let path = pages.file("T&T").unwrap();
        fs::write(&path, "---\nfsq-generated: true\n---\nmy page").unwrap();
        assert!(pages.check(&topic).is_err());
        let body = markdown(
            "m",
            when,
            "fsq-entries:: 1",
            "- ## Market\n\t- Ginger [[T&T/Market list]]\n",
        );
        fs::write(&path, &body).unwrap();
        assert!(pages.check(&topic).is_ok());
        let written = pages.replace(&topic, &body, backup.path()).unwrap();
        assert_eq!(fs::read_to_string(written.previous.unwrap()).unwrap(), body);
        assert_eq!(pages.infos()[1].entries, Some(1));
        assert_eq!(
            fs::read_to_string(root.path().join("T&T.md")).unwrap(),
            "mine"
        );
        fs::write(pages.file("Topic").unwrap(), "my own list").unwrap();
        assert!(pages.check(&KbPage::Topic).is_err());
        assert!(pages.link_from_list(&copy, "T&T").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn generated_folder_cannot_redirect_writes_outside_the_vault() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join(KB_NAMESPACE)).unwrap();
        let pages = Pages::new(root.path(), &NotebookSoftware::Obsidian);
        assert!(pages.check(&KbPage::Topic).is_err());
        assert!(pages
            .replace(&KbPage::Topic, "hello", outside.path())
            .is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn snapshot_keeps_nested_paths_and_reads_edited_entries() {
        let root = tempfile::tempdir().unwrap();
        let put = |path: &str, body: &str| {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        put(".obsidian/templates.json", r#"{"folder":"Forms"}"#);
        put("Forms/Template.md", "[[Coffee/Coffee]]");
        put("fireSeqSearchKnowledgeBase/Topic.md", "[[Coffee/Coffee]]");
        put("Coffee/Coffee.md", "[[Coffee/Espresso machine]]");
        put("Coffee/Espresso machine.md", "My machine");
        put("Other/Espresso machine.md", "Another machine");
        for i in 1..=15 {
            put(&format!("Daily/2026-12-{i:02}.md"), "---\ntags: [journal]\n---\n[[Coffee/Coffee]]\nBought [[Coffee/Espresso machine#^shot|it]].");
        }
        let corpus = Corpus::read(root.path(), &NotebookSoftware::Obsidian).unwrap();
        assert_eq!(corpus.len(), 18);
        let memory: Memory = serde_json::from_str(r#"{"model":"m","topics":[{"name":"Coffee","about":"","kind":"Personal","labels":["Coffee"],"described_at":17}],"left":[],"lists":{},"texts":{}}"#).unwrap();
        let snapshot = Snapshot::new(corpus, &memory);
        let original = markdown(
            "m",
            "2027-01-01",
            "fsq-entries:: 1",
            "- ## Espresso (1)\n\t- Bought it [[Daily/2026-12-13]]\n",
        );
        let edited = original.replace(
            "Bought it [[Daily/2026-12-13]]",
            "Costco [[Daily/2026-12-13#^shot|Dec 13]]",
        );
        let page = PageText {
            text: edited,
            written: "2027-01-01".into(),
            original: Some(original),
            ours: true,
        };
        let topic = snapshot.topic("Coffee", Some(page)).unwrap();
        assert_eq!(topic.notes, 17);
        assert_eq!(topic.subs.len(), 1);
        assert_eq!(topic.subs[0].name, "Espresso machine");
        assert_eq!(topic.list[1].title, "Coffee/Espresso machine");
        assert_eq!(topic.list[2].date.as_deref(), Some("2026-12-15"));
        assert_eq!(topic.list[2].title, "Daily/2026-12-15");
        let page = topic.page.unwrap();
        assert_eq!(page.edited, 1);
        assert_eq!(page.sections[0].name, "Espresso");
        assert_eq!(page.sections[0].entries[0].notes, ["Daily/2026-12-13"]);
        assert_eq!(page.sections[0].entries[0].text, "Costco");
    }
}
