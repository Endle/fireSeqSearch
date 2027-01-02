//! What the chat model answered before, so that the next run only asks about what
//! has changed. That makes a run short, and it keeps the topics steady: asked
//! again about slightly different notes, a model moves a third of them around.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use log::warn;
use serde::{Deserialize, Serialize};

use super::topics::Kind;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    /// Another model sees things differently, so its answers aren't mixed in.
    model: String,
    pub(super) topics: Vec<KnownTopic>,
    /// Labels in no topic.
    pub(super) left: Vec<LeftLabel>,
    /// The topic lists that texts were sorted into.
    pub(super) lists: BTreeMap<u32, Vec<String>>,
    /// Sorted texts, by `text_key`.
    pub(super) texts: BTreeMap<String, SortedText>,
    /// The pages of single topics, by the name of the topic.
    #[serde(default)]
    pub(super) pages: BTreeMap<String, KnownPage>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct KnownPage {
    /// Only for a topic of the user: what it is about, and the words it had then.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub about: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<String>,
    /// The entries written for each passage, by `text_key`.
    pub entries: BTreeMap<String, Vec<String>>,
    /// The same for passages that were asked about once more, for a short mention.
    #[serde(default)]
    pub mentions: BTreeMap<String, Vec<String>>,
    /// What the many entries of one note were replaced by, by `text_key` of them.
    #[serde(default)]
    pub combined: BTreeMap<String, Vec<String>>,
    /// How the page is divided, under `""`, and how its long sections are.
    pub sections: BTreeMap<String, Sections>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Sections {
    pub names: Vec<String>,
    /// What belongs in each of them. Earlier versions didn't ask for it.
    #[serde(default)]
    pub about: Vec<String>,
    /// How many entries there were when the names were chosen.
    pub named_at: usize,
    /// Entry → name of its section.
    pub filed: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct KnownTopic {
    pub name: String,
    pub about: String,
    pub kind: Kind,
    pub labels: Vec<String>,
    /// How many labelled notes it had when it was described.
    pub described_at: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct LeftLabel {
    pub name: String,
    pub bookkeeping: bool,
    /// How many notes it had when the model was asked.
    pub asked_at: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct SortedText {
    /// Which of the `lists` it was sorted into.
    pub list: u32,
    pub topics: Vec<String>,
}

impl SortedText {
    /// Also if it was found to fit nowhere.
    fn has_one_of(&self, topics: &[String]) -> bool {
        self.topics.is_empty() || self.topics.iter().any(|t| topics.contains(t))
    }
}

pub(super) fn text_key(title: &str, text: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(title.as_bytes()).update(b"\0").update(text.as_bytes());
    h.finalize().to_hex()[..24].to_string()
}

impl Memory {
    pub fn new(model: &str) -> Self {
        Memory { model: model.to_string(), ..Default::default() }
    }

    /// Empty if there is no usable file, or if it holds another model's answers.
    pub fn load(path: &Path, model: &str) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!("knowledge base: starting over, {} can't be read: {e}", path.display());
                }
                return Self::new(model);
            }
        };
        match serde_json::from_str::<Memory>(&text) {
            Ok(m) if m.model == model => m,
            Ok(m) => {
                warn!("knowledge base: starting over, the earlier answers are from {}", m.model);
                Self::new(model)
            }
            Err(e) => {
                warn!("knowledge base: starting over, {} is damaged: {e}", path.display());
                Self::new(model)
            }
        }
    }

    /// Forgets everything about the topics. The pages of single topics stay: each has
    /// a start over of its own.
    pub fn forget_topics(&mut self) {
        *self = Memory { model: std::mem::take(&mut self.model), pages: std::mem::take(&mut self.pages), ..Default::default() };
    }

    pub fn forget_page(&mut self, topic: &str) {
        self.pages.remove(topic);
    }

    /// The topic of this name as it is written, upper and lower case ignored.
    pub fn topic(&self, name: &str) -> Option<&str> {
        let name = name.to_lowercase();
        self.topics.iter().map(|t| t.name.as_str()).find(|t| t.to_lowercase() == name)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, serde_json::to_vec(self)?)?;
        std::fs::rename(temp, path)
    }

    /// Whether this text was sorted with all of `topics` to choose from, and still
    /// has one of those it was given.
    pub(super) fn knows(&self, key: &str, topics: &[String]) -> bool {
        let Some(text) = self.texts.get(key) else { return false };
        let Some(choice) = self.lists.get(&text.list) else { return false };
        topics.iter().all(|t| choice.contains(t)) && text.has_one_of(topics)
    }

    /// The number of this topic list, which is new unless it is the latest one.
    pub(super) fn list_id(&mut self, topics: &[String]) -> u32 {
        if let Some((&id, last)) = self.lists.last_key_value() {
            if last == topics {
                return id;
            }
        }
        let id = self.lists.last_key_value().map_or(0, |(id, _)| id + 1);
        self.lists.insert(id, topics.to_vec());
        id
    }

    /// Remembers where a text belongs. If it was sorted before, only the topics it
    /// could not choose then are added: the rest of the answer stands, unless none
    /// of its topics is left.
    pub(super) fn sorted(&mut self, key: String, list: u32, topics: Vec<String>) {
        let now = self.lists.get(&list).cloned().unwrap_or_default();
        let answer = match self.texts.remove(&key).filter(|old| old.has_one_of(&now)) {
            Some(mut old) => {
                let choice = self.lists.get(&old.list).cloned().unwrap_or_default();
                for t in topics {
                    if !choice.contains(&t) && !old.topics.contains(&t) {
                        old.topics.push(t);
                    }
                }
                SortedText { list, topics: old.topics }
            }
            None => SortedText { list, topics }, // new, or as good as new
        };
        self.texts.insert(key, answer);
    }

    /// Forgets texts that are no longer in the notes.
    pub(super) fn keep_only(&mut self, keys: &BTreeSet<String>) {
        self.texts.retain(|k, _| keys.contains(k));
        let used: BTreeSet<u32> = self.texts.values().map(|t| t.list).collect();
        self.lists.retain(|id, _| used.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(s: &str) -> Vec<String> {
        s.split(' ').filter(|s| !s.is_empty()).map(str::to_string).collect()
    }

    #[test]
    fn a_new_topic_is_added_to_an_old_answer_and_changes_nothing_else() {
        let mut m = Memory::new("a");
        let list = m.list_id(&names("Food Games"));
        m.sorted("k".into(), list, names("Food"));
        assert!(m.knows("k", &names("Food")) && m.knows("k", &names("Games Food")) && !m.knows("other", &names("Food")));
        assert_eq!(m.list_id(&names("Food Games")), list);

        assert!(!m.knows("k", &names("Food Games Health")));
        let list = m.list_id(&names("Food Games Health"));
        // This time the model says Games instead of Food. Only Health is news.
        m.sorted("k".into(), list, names("Games Health"));
        assert_eq!(m.texts["k"].topics, names("Food Health"));
        assert!(m.knows("k", &names("Food Games Health")));

        // Food and Health are gone: ask again, and take the whole answer.
        assert!(m.knows("k", &names("Food Games")));
        assert!(!m.knows("k", &names("Games")));
        let list = m.list_id(&names("Games"));
        m.sorted("k".into(), list, names("Games"));
        assert_eq!(m.texts["k"].topics, names("Games"));

        m.keep_only(&BTreeSet::from(["k".to_string()]));
        assert_eq!(m.lists.len(), 1);
        m.keep_only(&BTreeSet::new());
        assert!(m.texts.is_empty() && m.lists.is_empty());
    }

    #[test]
    fn it_survives_a_restart_but_not_another_model_or_a_damaged_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("notes.kb_memory.json");
        assert_eq!(Memory::load(&path, "a"), Memory::new("a"));
        let mut m = Memory::new("a");
        m.topics.push(KnownTopic { name: "Tea".into(), about: "茶".into(), kind: Kind::Record, labels: names("Tea"), described_at: 16 });
        let list = m.list_id(&names("Tea"));
        m.sorted(text_key("Jan 1st, 2025", "a kettle"), list, names("Tea"));
        m.save(&path).unwrap();
        assert_eq!(Memory::load(&path, "a"), m);
        assert_eq!(Memory::load(&path, "b"), Memory::new("b"));
        std::fs::write(&path, "{\"model\":").unwrap();
        assert_eq!(Memory::load(&path, "a"), Memory::new("a"));
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }
}
