//! Keeps what the user changed on the page of a topic when it is written again.
//!
//! It works like a merge in git. `base` is the page as the server alone would have
//! written it the last time, `yours` is the page as it is now, and `fresh` is what the
//! server would write today. What differs between the first two is from the user, and is
//! done to the third. Nothing else has to be remembered: the page shows what was changed.
//!
//! All of it works on outlines as Logseq writes them. `obsidian::outline` makes one from a
//! page of a vault, and `obsidian::markdown` turns the result into a page again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use regex::Regex;

use super::obsidian;
use super::view::{self, plain, COUNT, LINKS_AT_END, PROPERTY};

/// A line that was worded differently counts as the same one from here on.
const SIMILAR: f32 = 0.5;

lazy_static! {
    /// Written by `TopicPage::finish`, with a number that changes.
    pub(super) static ref WITHOUT_ENTRY: Regex = Regex::new(r"^\d+ more notes? (has|have) no entry$").unwrap();
}

/// A block of Logseq, with its lines as they are in the file but for the indentation.
#[derive(Clone, Debug)]
pub(super) struct Block {
    pub lines: Vec<String>,
    pub children: Vec<Block>,
}

impl Block {
    /// Without its properties.
    pub fn text(&self) -> String {
        let text: Vec<&str> = self.lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty() && !PROPERTY.is_match(l)).collect();
        text.join(" ")
    }

    pub fn write(&self, depth: usize, out: &mut String) {
        let indent = "\t".repeat(depth);
        for (i, line) in self.lines.iter().enumerate() {
            match (i, line.is_empty()) {
                (0, _) => *out += &format!("{indent}- {line}\n"),
                (_, true) => *out += "\n",
                _ => *out += &format!("{indent}  {line}\n"),
            }
        }
        self.children.iter().for_each(|c| c.write(depth + 1, out));
    }
}

/// Whether a block of code starts or ends here. "```x = 1```" is all of one.
pub(super) fn is_fence(line: &str) -> bool {
    line.starts_with("~~~") || line.starts_with("```") && line.matches("```").count() % 2 == 1
}

/// The blocks of a page, and the lines above the first one: its properties.
pub(super) fn blocks(page: &str) -> (Vec<String>, Vec<Block>) {
    let mut above = Vec::new();
    let mut flat: Vec<(usize, Vec<String>)> = Vec::new();
    let mut in_code = false;
    for line in page.lines() {
        let text = line.trim_start();
        let indent = line.len() - text.len();
        let start = text.strip_prefix("- ").or((text == "-").then_some("")).filter(|_| !in_code);
        in_code ^= is_fence(start.unwrap_or(text).trim_start_matches(obsidian::NO_BULLET));
        match (start, flat.last_mut()) {
            (Some(start), _) => flat.push((indent, vec![start.trim_end().to_string()])),
            (None, None) if text.is_empty() => {}
            (None, None) if PROPERTY.is_match(text) => above.push(text.trim_end().to_string()),
            (None, None) => flat.push((0, vec![text.trim_end().to_string()])),
            (None, Some((bullet, lines))) => {
                // Code keeps the indentation of its own.
                let own = line.char_indices().take_while(|(i, c)| *i < *bullet + 2 && c.is_whitespace()).count();
                lines.push(line.chars().skip(own).collect::<String>().trim_end().to_string());
            }
        }
    }
    for (_, lines) in &mut flat {
        while lines.len() > 1 && lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
    }
    (above, nest(&flat))
}

fn nest(flat: &[(usize, Vec<String>)]) -> Vec<Block> {
    let mut found = Vec::new();
    let mut i = 0;
    while let Some((indent, lines)) = flat.get(i) {
        let end = flat.iter().skip(i + 1).position(|(d, _)| d <= indent).map_or(flat.len(), |k| i + 1 + k);
        found.push(Block { lines: lines.clone(), children: nest(&flat[i + 1..end]) });
        i = end;
    }
    found
}

/// The names of the section and the part that something is in. Empty at the top of the page.
type Path = Vec<String>;

/// `[[text]]`. In a vault the text can also have a heading and other words to show, so
/// what counts is the note it leads to.
#[derive(Clone, Debug)]
struct Link {
    /// In lower case.
    note: String,
    text: String,
}

impl Link {
    /// The server never writes more than the name of the note.
    fn is_typed(&self) -> bool {
        self.text.to_lowercase() != self.note
    }
}

impl PartialEq for Link {
    fn eq(&self, other: &Link) -> bool {
        self.note == other.note
    }
}

fn links(text: &str, obsidian: bool) -> Vec<Link> {
    let note = |l: &str| if obsidian { obsidian::target(l) } else { l }.to_lowercase();
    view::links(text, false).into_iter().map(|text| Link { note: note(&text), text }).collect()
}

/// Mostly an entry. Also any other line that is not a heading.
struct Item {
    path: Path,
    words: String,
    links: Vec<Link>,
    block: Block,
    /// Somewhere below another item: the user put it there, and it is kept with that one.
    inside: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Node {
    Item(usize),
    Heading(Path),
}

#[derive(Default)]
struct Page {
    obsidian: bool,
    items: Vec<Item>,
    headings: BTreeMap<Path, Block>,
    /// What is in each section, in order.
    nodes: Vec<(Path, Node)>,
}

fn name(heading: &str) -> String {
    plain(&COUNT.replace(heading.trim_start_matches('#').trim(), ""))
}

impl Page {
    /// An outline, whose links are those of a vault if it is for `obsidian`.
    fn read(outline: &str, obsidian: bool) -> Page {
        let mut page = Page { obsidian, ..Page::default() };
        let has_links = |b: &Block| !view::links(&b.text(), false).is_empty();
        for block in blocks(outline).1 {
            let text = block.text();
            if view::section_title(&text).is_some() {
                let section = vec![name(&text)];
                page.heading(&[], &section, &block);
                for b in block.children {
                    let text = b.text();
                    // A part of a long section is a name with entries below it.
                    if has_links(&b) || !b.children.iter().any(has_links) {
                        page.item(&section, b, false);
                        continue;
                    }
                    let part = vec![section[0].clone(), name(&text)];
                    page.heading(&section, &part, &b);
                    b.children.into_iter().for_each(|c| page.item(&part, c, false));
                }
            } else if !block.children.is_empty() || !WITHOUT_ENTRY.is_match(&text) && !block.lines.iter().all(String::is_empty) {
                page.item(&Vec::new(), block, false);
            }
        }
        page
    }

    fn heading(&mut self, within: &[String], path: &Path, block: &Block) {
        if !self.headings.contains_key(path) {
            self.headings.insert(path.clone(), Block { lines: block.lines.clone(), children: Vec::new() });
            self.nodes.push((within.to_vec(), Node::Heading(path.clone())));
        }
    }

    fn item(&mut self, path: &Path, block: Block, inside: bool) {
        let text = block.text();
        let links = links(&text, self.obsidian);
        let names = || links.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(", ");
        let words = Some(plain(&LINKS_AT_END.replace(&text, ""))).filter(|w| !w.is_empty()).unwrap_or_else(names);
        let children = block.children.clone();
        if !inside {
            self.nodes.push((path.clone(), Node::Item(self.items.len())));
        }
        self.items.push(Item { path: path.clone(), words, links, block, inside });
        children.into_iter().for_each(|c| self.item(path, c, true));
    }
}

/// From 0 to 1: how many pairs of neighbouring characters they share.
fn similarity(a: &str, b: &str) -> f32 {
    let pairs = |s: &str| {
        let chars: Vec<char> = s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        let mut found: HashMap<(char, char), usize> = HashMap::new();
        chars.windows(2).for_each(|w| *found.entry((w[0], w[1])).or_default() += 1);
        found
    };
    let (a, b) = (pairs(a), pairs(b));
    let all: usize = a.values().chain(b.values()).sum();
    let shared: usize = a.iter().map(|(p, n)| n.min(b.get(p).unwrap_or(&0))).sum();
    if all == 0 { 0.0 } else { 2.0 * shared as f32 / all as f32 }
}

/// For each of `a`, which of `b` has the same words.
fn same_words(a: &[Item], b: &[Item]) -> Vec<Option<usize>> {
    let mut by_words: HashMap<&str, Vec<usize>> = HashMap::new();
    b.iter().enumerate().for_each(|(j, y)| by_words.entry(&y.words).or_default().push(j));
    let mut free: HashSet<usize> = (0..b.len()).collect();
    let mut found: Vec<Option<usize>> = Vec::new();
    for x in a {
        let all = by_words.get(x.words.as_str()).into_iter().flatten().filter(|&j| free.contains(j));
        let j = all.copied().min_by_key(|&j| b[j].path != x.path); // the first one, if there are several
        j.iter().for_each(|j| { free.remove(j); });
        found.push(j);
    }
    found
}

/// For the rest of `a`, the most similar one of `b` that leads to the same note, if
/// `fits` says so.
fn similar_words(a: &[Item], b: &[Item], found: &mut [Option<usize>], fits: impl Fn(&Item, &Item, f32) -> bool) {
    let taken: HashSet<usize> = found.iter().flatten().copied().collect();
    let mut free: HashSet<usize> = (0..b.len()).filter(|j| !taken.contains(j)).collect();
    let mut close: Vec<(bool, f32, usize, usize)> = Vec::new();
    for (i, x) in a.iter().enumerate().filter(|(i, _)| found[*i].is_none()) {
        for &j in free.iter().filter(|&&j| b[j].links.iter().any(|l| x.links.contains(l))) {
            let s = similarity(&x.words, &b[j].words);
            if fits(x, &b[j], s) {
                close.push((x.path == b[j].path, s, i, j));
            }
        }
    }
    close.sort_by(|p, q| q.1.total_cmp(&p.1).then(q.0.cmp(&p.0)).then((p.2, p.3).cmp(&(q.2, q.3))));
    for (_, _, i, j) in close {
        if found[i].is_none() && free.remove(&j) {
            found[i] = Some(j);
        }
    }
}

/// What the user did to a page.
pub(super) struct Edits {
    base: Page,
    yours: Page,
    /// For each item of `base`, which one of `yours` it is now. `None` if it was deleted.
    now: Vec<Option<usize>>,
    /// The other way round. `None` for lines of the user's own.
    before: Vec<Option<usize>>,
    /// Where the headings of `base` are now.
    renamed: BTreeMap<Path, Path>,
}

impl Edits {
    /// `base` and `yours` are pages as they are in the notebook.
    pub fn find(base: &str, yours: &str, obsidian: bool) -> Edits {
        let read = |page: &str| {
            if obsidian { Page::read(&obsidian::outline(page), true) } else { Page::read(page, false) }
        };
        let (base, yours) = (read(base), read(yours));
        let mut now = same_words(&base.items, &yours.items);
        let before = vec![None; yours.items.len()];
        let mut edits = Edits { now: now.clone(), before, base, yours, renamed: BTreeMap::new() };
        edits.find_headings();
        // In the same section, a line about the same note is a new wording, whatever it says.
        similar_words(&edits.base.items, &edits.yours.items, &mut now, |b, y, s| edits.place(&b.path) == y.path || s >= SIMILAR);
        now.iter().enumerate().for_each(|(b, y)| y.iter().for_each(|&y| edits.before[y] = Some(b)));
        edits.now = now;
        edits.find_headings();
        edits
    }

    fn find_headings(&mut self) {
        self.renamed.clear();
        for path in self.base.headings.keys() {
            let to = self.heading_now(path);
            self.renamed.insert(path.clone(), to);
        }
    }

    /// A heading that isn't there any more was renamed, or joined with another one, if
    /// most of its entries are together somewhere else. Sections come before their parts.
    fn heading_now(&self, path: &Path) -> Path {
        let mut same = self.renamed.get(&path[..1].to_vec()).cloned().unwrap_or_else(|| path[..1].to_vec());
        same.extend_from_slice(&path[1..]);
        if self.yours.headings.contains_key(&same) {
            return same;
        }
        let mut places: BTreeMap<&[String], usize> = BTreeMap::new();
        let inside = self.base.items.iter().zip(&self.now).filter(|(b, _)| b.path.starts_with(path));
        for y in inside.filter_map(|(_, y)| y.map(|y| &self.yours.items[y])) {
            *places.entry(&y.path[..y.path.len().min(path.len())]).or_default() += 1;
        }
        let all: usize = places.values().sum();
        let most = places.into_iter().find(|(p, n)| !p.is_empty() && 2 * n > all);
        most.map_or(same, |(p, _)| p.to_vec())
    }

    /// Where the user would look for what the server puts under `path`.
    fn place(&self, path: &Path) -> Path {
        match self.renamed.get(path) {
            Some(to) => to.clone(),
            None if path.len() > 1 => [self.place(&path[..1].to_vec()), path[1..].to_vec()].concat(),
            None => path.clone(),
        }
    }

    fn moved(&self, b: usize, y: usize) -> bool {
        self.yours.items[y].inside || self.yours.items[y].path != self.place(&self.base.items[b].path)
    }

    fn reworded(&self, b: usize, y: usize) -> bool {
        let (b, y) = (&self.base.items[b], &self.yours.items[y]);
        let gone = |a: &[Link], b: &[Link]| a.iter().any(|l| !b.contains(l));
        b.words != y.words || gone(&b.links, &y.links) || gone(&y.links, &b.links) || y.links.iter().any(Link::is_typed) || !y.block.children.is_empty()
    }

    /// The headings that are there only because of the user.
    fn own_headings(&self) -> impl Iterator<Item = &Path> {
        let known: HashSet<&Path> = self.renamed.values().chain(self.renamed.keys()).collect();
        self.yours.headings.keys().filter(move |p| !known.contains(p))
    }

    /// How many lines the user changed, added, moved or removed. Folding a block doesn't count.
    pub fn count(&self) -> usize {
        let changed = |(b, y): (usize, &Option<usize>)| y.is_none_or(|y| self.moved(b, y) || self.reworded(b, y));
        let lines = self.now.iter().enumerate().filter(|&e| changed(e)).count();
        let own = self.before.iter().zip(&self.yours.items).filter(|(b, y)| b.is_none() && !y.inside).count();
        let renamed = self.renamed.iter().filter(|(from, to)| from.last() != to.last()).count();
        lines + own + renamed + self.own_headings().count()
    }
}

/// The properties the user gave the page, in Logseq.
pub(super) fn own_properties(yours: &str) -> Vec<String> {
    blocks(yours).0.into_iter().filter(|l| !l.starts_with("fsq-")).collect()
}

/// The entries of an outline, and the notes it links to, in lower case.
pub(super) fn entries_and_links(outline: &str, obsidian: bool) -> (usize, HashSet<String>) {
    let page = Page::read(outline, obsidian);
    let entries = page.items.iter().filter(|i| !i.path.is_empty() && !i.inside && !i.links.is_empty()).count();
    (entries, page.items.iter().flat_map(|i| &i.links).map(|l| l.note.clone()).collect())
}

/// Where things go on the new page. The server can name its sections anew, and then one of
/// them is followed to where most of its entries are now.
struct Places<'a> {
    edits: &'a Edits,
    fresh: &'a Page,
    /// From the headings of `base` that are not in `fresh`.
    follow: BTreeMap<&'a Path, Path>,
    /// From headings of `fresh` to where they are on the new page.
    fresh_at: BTreeMap<Path, Path>,
    taken: HashSet<Path>,
}

impl<'a> Places<'a> {
    /// `known` says which item of `base` each one of `fresh` is.
    fn find(edits: &'a Edits, fresh: &'a Page, known: &[Option<usize>]) -> Places<'a> {
        let mut follow = BTreeMap::new();
        // The name the user gave a section before the server named it anew.
        let mut user_named: BTreeMap<&[String], &Path> = BTreeMap::new();
        for path in edits.base.headings.keys().filter(|p| !fresh.headings.contains_key(*p)) {
            let all = edits.base.items.iter().filter(|b| b.path.starts_with(path)).count();
            let mut counts: BTreeMap<&[String], usize> = BTreeMap::new();
            for (f, b) in fresh.items.iter().zip(known) {
                if b.is_some_and(|b| edits.base.items[b].path.starts_with(path)) {
                    *counts.entry(&f.path[..f.path.len().min(path.len())]).or_default() += 1;
                }
            }
            let Some((to, n)) = counts.into_iter().find(|(p, n)| !p.is_empty() && 2 * n > all) else { continue };
            follow.insert(path, to.to_vec());
            let size = fresh.items.iter().filter(|f| f.path.starts_with(to)).count();
            if edits.renamed[path] != *path && 2 * n > size {
                user_named.insert(to, &edits.renamed[path]);
            }
        }
        let mut places = Places { edits, fresh, follow, fresh_at: BTreeMap::new(), taken: HashSet::new() };
        let (sections, parts): (Vec<&Path>, Vec<&Path>) = fresh.headings.keys().partition(|p| p.len() == 1);
        for path in sections.into_iter().chain(parts) {
            let to = match user_named.get(&path[..]) {
                Some(&to) => to.clone(),
                None if path.len() > 1 && !edits.renamed.contains_key(path) => [&places.fresh_at[&path[..1]], &path[1..]].concat(),
                None => edits.place(path),
            };
            // A part is where the user has it, but that section can have another name now.
            let to = if path.len() > 1 && !places.taken.contains(&to[..1]) {
                [places.of_yours(&to[..1].to_vec()), to[1..].to_vec()].concat()
            } else {
                to
            };
            places.taken.insert(to.clone());
            places.fresh_at.insert(path.clone(), to);
        }
        places
    }

    /// For a path in `fresh`.
    fn of_fresh(&self, path: &Path) -> Path {
        self.fresh_at.get(path).unwrap_or(path).clone()
    }

    /// For a path in `yours`.
    fn of_yours(&self, path: &Path) -> Path {
        if path.is_empty() || self.taken.contains(path) {
            return path.clone();
        }
        match self.follow.get(path).filter(|_| self.edits.renamed[path] == *path) {
            Some(to) => self.of_fresh(to),
            None if path.len() > 1 => [self.of_yours(&path[..1].to_vec()), path[1..].to_vec()].concat(),
            None => path.clone(),
        }
    }
}

/// A line of the new page, and which one of `yours` and of `fresh` it is.
struct Line {
    path: Path,
    block: Block,
    yours: Option<usize>,
    fresh: Option<usize>,
}

impl Edits {
    /// `fresh` with the user's edits, all in outlines. `anew` if the model was asked
    /// everything again, so that it says the same in other words.
    pub fn merge(&self, fresh: &str, anew: bool) -> String {
        let edits = self;
        let (base, yours) = (&edits.base, &edits.yours);
        let fresh = Page::read(fresh, yours.obsidian);
        let mut known = same_words(&fresh.items, &base.items);
        similar_words(&fresh.items, &base.items, &mut known, |_, _, s| s >= SIMILAR);
        if anew {
            // What it says about a note now is what the user kept of it, and then what they deleted.
            let kept: HashSet<&str> = base.items.iter().zip(&edits.now).filter(|(_, y)| y.is_some()).map(|(b, _)| b.words.as_str()).collect();
            similar_words(&fresh.items, &base.items, &mut known, |_, b, _| kept.contains(b.words.as_str()));
            similar_words(&fresh.items, &base.items, &mut known, |_, _, _| true);
        }
        let places = Places::find(edits, &fresh, &known);

        let mut lines: Vec<Line> = Vec::new();
        let mut current: HashSet<usize> = HashSet::new(); // the items of `base` that are still there
        for (f, item) in fresh.items.iter().enumerate() {
            let Some(b) = known[f] else {
                let typed = |(b, y): (&Option<usize>, &Item)| b.is_none() && y.words == item.words;
                if !edits.before.iter().zip(&yours.items).any(typed) {
                    lines.push(Line { path: places.of_fresh(&item.path), block: item.block.clone(), yours: None, fresh: Some(f) });
                }
                continue;
            };
            current.insert(b);
            let Some(y) = edits.now[b].filter(|&y| !yours.items[y].inside) else { continue };
            let was = &base.items[b].path;
            // What is in a section that the user named stays there, also if the server has other sections now.
            let stays = edits.place(was) != *was && !fresh.headings.contains_key(was);
            let path = if edits.moved(b, y) || stays { places.of_yours(&yours.items[y].path) } else { places.of_fresh(&item.path) };
            let block = reword(&base.items[b], &yours.items[y], item);
            lines.push(Line { path, block, yours: Some(y), fresh: Some(f) });
        }
        for (y, item) in yours.items.iter().enumerate().filter(|(_, i)| !i.inside) {
            let keep = match edits.before[y] {
                None => true,
                Some(b) => !current.contains(&b) && (edits.moved(b, y) || edits.reworded(b, y)),
            };
            if keep {
                lines.push(Line { path: places.of_yours(&item.path), block: item.block.clone(), yours: Some(y), fresh: None });
            }
        }
        // Those that the user worded stay, also if nothing is left below them.
        let theirs: HashSet<&String> = base.headings.keys().filter_map(|p| p.last()).collect();
        let worded = yours.headings.keys().filter(|p| !p.last().is_some_and(|name| theirs.contains(name)));
        let places_of = worded.map(|p| places.of_yours(p)).chain(lines.iter().map(|l| l.path.clone()));
        let headings: BTreeSet<Path> = places_of.flat_map(|p| (1..=p.len()).map(move |n| p[..n].to_vec())).collect();
        let mut body = String::new();
        Merged { places, lines, headings }.write(&Vec::new(), &mut body);
        body
    }
}

/// The line as the user left it, with the notes that came since.
fn reword(base: &Item, yours: &Item, fresh: &Item) -> Block {
    let mut block = yours.block.clone();
    let add = |line: &str, links: Vec<&Link>| links.iter().fold(line.to_string(), |line, l| format!("{line} [[{}]]", l.text).trim_start().to_string());
    block.lines[0] = if yours.words == base.words {
        let words = LINKS_AT_END.replace(&fresh.block.lines[0], "");
        // The user can have added a heading or other words to a link.
        let as_typed = |l| yours.links.iter().find(|y| *y == l && y.is_typed()).unwrap_or(l);
        let theirs = fresh.links.iter().filter(|l| !base.links.contains(l) || yours.links.contains(l)).map(as_typed);
        let own = yours.links.iter().filter(|l| !base.links.contains(l) && !fresh.links.contains(l));
        add(&words, theirs.chain(own).collect())
    } else {
        add(&block.lines[0], fresh.links.iter().filter(|l| !base.links.contains(l) && !yours.links.contains(l)).collect())
    };
    block
}

struct Merged<'a> {
    places: Places<'a>,
    lines: Vec<Line>,
    headings: BTreeSet<Path>,
}

impl Merged<'_> {
    fn write(&self, path: &Path, out: &mut String) {
        for node in self.order(path) {
            match node {
                Node::Item(l) => self.lines[l].block.write(path.len(), out),
                Node::Heading(p) => {
                    self.heading(&p).write(path.len(), out);
                    self.write(&p, out);
                }
            }
        }
    }

    /// With the number of its entries, unless the user took the number away.
    fn heading(&self, path: &Path) -> Block {
        let theirs = || self.places.fresh.headings.iter().find(|(p, _)| self.places.of_fresh(p) == *path).map(|(_, b)| b);
        let yours = &self.places.edits.yours.headings;
        // A part that the user made or named, in a section that has another name now.
        let followed = || yours.iter().find(|(p, _)| p.last() == path.last() && self.places.of_yours(p) == *path).map(|(_, b)| b);
        let block = yours.get(path).or_else(followed).or_else(theirs).cloned();
        let mut block = block.unwrap_or(Block { lines: vec![path[path.len() - 1].clone()], children: Vec::new() });
        let inside = self.lines.iter().filter(|l| l.path.starts_with(path) && !view::links(&l.block.text(), false).is_empty()).count();
        block.lines[0] = COUNT.replace(&block.lines[0], format!(" ({inside})")).into_owned();
        block
    }

    /// What is in a section: as the server orders it, with what the user put there after
    /// the line it was put after. Or the other way round, if the user changed the order.
    fn order(&self, path: &Path) -> Vec<Node> {
        let Places { edits, fresh, .. } = &self.places;
        let heading = |p: Path| (p[..p.len() - 1] == path[..] && self.headings.contains(&p)).then_some(Node::Heading(p));
        let lines: Vec<(usize, &Line)> = self.lines.iter().enumerate().filter(|(_, l)| l.path == *path).collect();
        let index = |of: fn(&Line) -> Option<usize>| -> HashMap<usize, Node> {
            lines.iter().filter_map(|(i, l)| Some((of(l)?, Node::Item(*i)))).collect()
        };
        let (by_fresh, by_yours) = (index(|l| l.fresh), index(|l| l.yours));
        let all = |page: &Page, place: &dyn Fn(&Path) -> Path, find: &dyn Fn(usize) -> Option<Node>| {
            let mut found: Vec<Node> = Vec::new();
            for (within, node) in &page.nodes {
                let node = match node {
                    Node::Heading(p) => heading(place(p)),
                    // The user can have moved it here from another section.
                    Node::Item(i) => find(*i).filter(|_| place(within) == *path),
                };
                found.extend(node.filter(|n| !found.contains(n)));
            }
            found
        };
        let theirs = all(fresh, &|p| self.places.of_fresh(p), &|f| by_fresh.get(&f).cloned());
        let now = all(&edits.yours, &|p| self.places.of_yours(p), &|y| by_yours.get(&y).cloned());
        let before = all(&edits.base, &|p| self.places.of_yours(&edits.place(p)), &|b| by_yours.get(&edits.now[b]?).cloned());
        let sorted_by_user = !before.iter().filter(|n| now.contains(n)).eq(now.iter().filter(|n| before.contains(n)));
        let mut all = if sorted_by_user { weave(now, theirs) } else { weave(theirs, now) };
        // Whatever goes wrong above, nothing is left out.
        let headings = self.headings.iter().cloned().filter_map(heading);
        for node in headings.chain(lines.iter().map(|(i, _)| Node::Item(*i))) {
            if !all.contains(&node) {
                all.push(node);
            }
        }
        all
    }
}

/// `list`, and what only `more` has, each after the one it follows there.
fn weave(mut list: Vec<Node>, more: Vec<Node>) -> Vec<Node> {
    for (i, node) in more.iter().enumerate() {
        if !list.contains(node) {
            let at = i.checked_sub(1).and_then(|k| list.iter().position(|n| *n == more[k])).map_or(0, |k| k + 1);
            list.insert(at, node.clone());
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(base: &str, yours: &str, fresh: &str, anew: bool) -> String {
        Edits::find(base, yours, false).merge(fresh, anew)
    }

    fn count(base: &str, yours: &str) -> usize {
        Edits::find(base, yours, false).count()
    }

    const BASE: &str = "- What my dog does
- Your pages: [[Pet]] [[Pet/food]]
- ## Walks (4)
\t- Park: wet [[Jan 2nd, 2026]] [[Jan 5th, 2026]]
\t- River [[Jan 3rd, 2026]]
\t- Beach trip [[Jan 4th, 2026]]
\t- Forest with Mei [[Jan 9th, 2026]]
- ## Food (3)
\t- Blue bag: 90 g a day [[Pet/food]]
\t- Ignored the new kibble [[Jan 3rd, 2026]]
\t- Ate a sock [[Jan 7th, 2026]]
- ## Other (1)
\t- Barked at the mail [[Jan 8th, 2026]]
";

    /// The next version: a new entry, one more note for an old one, and one entry less.
    fn fresh() -> String {
        BASE.replace("(4)\n", "(5)\n\t- Lake at night [[Jan 1st, 2026]]\n")
            .replace("River [[Jan 3rd, 2026]]", "River [[Jan 3rd, 2026]] [[Feb 1st, 2026]]")
            .replace("(3)", "(2)")
            .replace("\t- Ate a sock [[Jan 7th, 2026]]\n", "")
    }

    fn edit(pairs: &[(&str, &str)]) -> String {
        pairs.iter().fold(BASE.to_string(), |page, (from, to)| {
            assert_eq!(page.matches(from).count(), 1, "{from}");
            page.replace(from, to)
        })
    }

    /// Merges, and checks what has to be true for all edits.
    fn merged(yours: &str) -> String {
        let (page, fresh) = (merge(BASE, yours, &fresh(), false), fresh());
        assert_eq!(merge(&fresh, &page, &fresh, false), page, "the edits are still known the next time");
        page
    }

    #[test]
    fn without_edits_the_page_is_what_the_server_wrote() {
        assert_eq!(merged(BASE), fresh());
        assert_eq!(count(BASE, BASE), 0);
    }

    #[test]
    fn without_news_the_page_stays_as_the_user_left_it() {
        let yours = edit(&[
            ("- ## Walks (4)", "- My own summary\n- ## Out and about (4)\n  collapsed:: true"),
            ("\t- River [[Jan 3rd, 2026]]\n", ""),
            ("Beach trip [[Jan 4th, 2026]]", "Beach! [[Jan 4th, 2026]]\n\t  id:: 12-3\n\t  ```\n\t  - no bullet\n\t      x = 1\n\t  ```\n\t\t- with a ball"),
            ("\t- Barked", "\t- Scared of [[Mei]]'s hat\n\t- Barked"),
        ]);
        assert_eq!(merge(BASE, &yours, BASE, false), yours.replace("(4)", "(3)").replace("(1)", "(2)"));
        // One renamed, one reworded, one gone, and two of their own.
        assert_eq!(count(BASE, &yours), 5);
    }

    #[test]
    fn a_deleted_entry_stays_away() {
        let page = merged(&edit(&[("\t- River [[Jan 3rd, 2026]]\n", "")]));
        assert_eq!(page, fresh().replace("\t- River [[Jan 3rd, 2026]] [[Feb 1st, 2026]]\n", "").replace("(5)", "(4)"));
        // The note has changed, and the model says it a little differently.
        let fresh = fresh().replace("River", "River walk");
        let page = merge(BASE, &edit(&[("\t- River [[Jan 3rd, 2026]]\n", "")]), &fresh, false);
        assert!(!page.contains("River"), "{page}");
        // A whole section: only what is new comes back.
        let walks = &BASE[BASE.find("- ## Walks").unwrap()..BASE.find("- ## Food").unwrap()];
        assert!(merged(&edit(&[(walks, "")])).contains("- ## Walks (1)\n\t- Lake at night [[Jan 1st, 2026]]\n- ## Food"));
    }

    #[test]
    fn the_words_of_the_user_stay_and_get_new_notes() {
        let page = merged(&edit(&[("River [[Jan 3rd, 2026]]", "He hates water [[Jan 3rd, 2026]]"), ("Ate a sock", "Ate a sock!")]));
        assert!(page.contains("\t- He hates water [[Jan 3rd, 2026]] [[Feb 1st, 2026]]\n"), "{page}");
        assert!(page.contains("\t- Ate a sock! [[Jan 7th, 2026]]\n"), "no longer among the entries, but the user wrote it");
        assert!(!page.contains("River"));
        // Only the link to one of two notes was removed, and one was added.
        let page = merged(&edit(&[("[[Jan 2nd, 2026]] [[Jan 5th, 2026]]", "[[jan 5th, 2026]] [[Shoes]]")]));
        assert!(page.contains("\t- Park: wet [[Jan 5th, 2026]] [[Shoes]]\n"), "{page}");
    }

    #[test]
    fn a_moved_entry_stays_where_it_was_put() {
        let page = merged(&edit(&[
            ("\t- River [[Jan 3rd, 2026]]\n", ""),
            ("\t- Barked at the mail [[Jan 8th, 2026]]\n", "\t- Barked at the mail [[Jan 8th, 2026]]\n\t- River [[Jan 3rd, 2026]]\n- ## Funny\n\t- Ate a sock [[Jan 7th, 2026]]\n"),
            ("\t- Ignored the new kibble [[Jan 3rd, 2026]]\n\t- Ate a sock [[Jan 7th, 2026]]\n", "\t- Ignored the new kibble [[Jan 3rd, 2026]]\n"),
        ]));
        assert!(page.ends_with("- ## Other (2)\n\t- Barked at the mail [[Jan 8th, 2026]]\n\t- River [[Jan 3rd, 2026]] [[Feb 1st, 2026]]\n- ## Funny\n\t- Ate a sock [[Jan 7th, 2026]]\n"), "{page}");
        // Below another entry.
        let page = merged(&edit(&[("\t- River", "\t\t- River")]));
        assert!(page.contains("[[Jan 5th, 2026]]\n\t\t- River [[Jan 3rd, 2026]]\n") && page.matches("River").count() == 1, "{page}");
    }

    #[test]
    fn the_order_of_the_user_stays() {
        let page = merged(&edit(&[("\t- River [[Jan 3rd, 2026]]\n\t- Beach trip [[Jan 4th, 2026]]\n", "\t- Beach trip [[Jan 4th, 2026]]\n\t- River [[Jan 3rd, 2026]]\n")]));
        let at = |s: &str| page.find(s).unwrap();
        assert!(at("Lake") < at("Park") && at("Park") < at("Beach") && at("Beach") < at("River") && at("River") < at("Forest"), "{page}");
    }

    #[test]
    fn a_renamed_section_gets_what_is_new() {
        let yours = edit(&[("## Walks (4)", "## Out and about")]);
        let page = merged(&yours);
        assert!(page.contains("- ## Out and about\n\t- Lake at night") && !page.contains("Walks"), "{page}");
        assert_eq!(count(BASE, &yours), 1);
        // Two sections made one.
        let page = merged(&edit(&[("- ## Food (3)\n", "")]));
        assert!(page.contains("- ## Walks (7)\n") && !page.contains("Food (") && page.contains("[[Jan 9th, 2026]]\n\t- Blue bag"), "{page}");
    }

    #[test]
    fn edits_stay_when_the_server_names_its_sections_anew() {
        let named_anew = fresh().replace("## Walks", "## Places").replace("## Food", "## Meals");
        let yours = edit(&[("## Walks (4)", "## Out and about"), ("\t- Barked at the mail [[Jan 8th, 2026]]\n", ""), ("\t- Ate a sock", "\t- Barked at the mail [[Jan 8th, 2026]]\n\t- He is picky\n\t- Ate a sock")]);
        let page = merge(BASE, &yours, &named_anew, false);
        // Still the name of the user, for new entries too.
        assert!(page.contains("- ## Out and about\n\t- Lake at night") && !page.contains("Places"), "{page}");
        // What was put under `Food` is under what that is called now.
        assert!(page.ends_with("- ## Meals (3)\n\t- Blue bag: 90 g a day [[Pet/food]]\n\t- Ignored the new kibble [[Jan 3rd, 2026]]\n\t- Barked at the mail [[Jan 8th, 2026]]\n\t- He is picky\n"), "{page}");
        assert_eq!(merge(&named_anew, &page, &named_anew, false), page);
        // So is a part that the user made in it.
        let yours = edit(&[("\t- Ignored the new kibble", "\t- My favourites\n\t\t- Ignored the new kibble")]);
        let page = merge(BASE, &yours, &named_anew, false);
        assert!(page.contains("- ## Meals (2)\n\t- Blue bag: 90 g a day [[Pet/food]]\n\t- My favourites\n\t\t- Ignored the new kibble"), "{page}");
        // Its entries are all over the place now, but what the user named stays together.
        let mixed = BASE.replace("- ## Walks (4)\n", "- ## Food (4)\n").replace("\t- Beach", "- ## Summer (2)\n\t- Beach").replace("- ## Food (3)\n", "");
        let page = merge(BASE, &edit(&[("## Walks (4)", "## Out and about (4)")]), &mixed, false);
        assert!(page.contains("- ## Out and about (4)\n\t- Park"), "{page}");
        assert_eq!(merge(&mixed, &page, &mixed, false), page);
    }

    #[test]
    fn a_long_section_has_parts() {
        let parts = |page: &str| {
            page.replace("\t- Park", "\t- **In town** (2)\n\t\t- Park").replace("\t- River", "\t\t- River").replace("\t- Beach", "\t- **Trips** (2)\n\t\t- Beach").replace("\t- Forest", "\t\t- Forest")
        };
        // The section was divided since. What the user wrote stays above the parts.
        let yours = edit(&[("\t- Forest", "\t- Ask the vet\n\t- Forest"), ("Park: wet", "Park: muddy")]);
        let page = merge(BASE, &yours, &parts(BASE), false);
        assert!(page.contains("\t- **In town** (2)\n\t\t- Park: muddy [[Jan 2nd, 2026]]") && page.contains("\t- Ask the vet\n"), "{page}");
        assert_eq!(merge(&parts(BASE), &page, &parts(BASE), false), page);
        // A part and its section have new names, and an entry went from one part to the other.
        let yours = parts(BASE).replace("**Trips** (2)", "**Far away** (2)").replace("## Walks", "## Out").replace("\t\t- River [[Jan 3rd, 2026]]\n", "")
            .replace("\t\t- Forest", "\t\t- River [[Jan 3rd, 2026]]\n\t\t- Forest");
        let page = merge(&parts(BASE), &yours, &parts(&fresh()), false);
        assert!(page.contains("- ## Out (5)\n") && page.contains("\t- **In town** (1)\n") && page.contains("\t- **Far away** (3)\n\t\t- Beach trip [[Jan 4th, 2026]]\n\t\t- River"), "{page}");
        assert!(!page.contains("Trips") && !page.contains("Walks"));

        // The user named a part, and then the server named both it and its section anew.
        let yours = parts(BASE).replace("**Trips** (2)", "**Far away** (2)\n\t\t- Pack the blanket").replace("\t- **In town** (2)\n", "\t- **In town** (2)\n\t\t- **Mud**\n");
        let fresh = parts(&fresh()).replace("## Walks", "## Outside").replace("**Trips**", "**Journeys**");
        let page = merge(&parts(BASE), &yours, &fresh, false);
        assert!(page.contains("\t- **Far away** (2)\n\t\t- Pack the blanket\n\t\t- Beach trip") && page.contains("- ## Outside (5)\n"), "{page}");
        assert!(!page.contains("Journeys") && !page.contains("Walks"), "{page}");
        assert_eq!(merge(&fresh, &page, &fresh, false), page);
        // The server has nothing for it any more.
        let less = fresh.lines().filter(|l| !["Journeys", "Beach", "Forest"].iter().any(|w| l.contains(w))).map(|l| format!("{l}\n")).collect::<String>();
        let page = merge(&parts(BASE), &yours, &less, false);
        assert!(page.contains("- ## Outside (3)\n") && page.contains("\t- **Far away** (0)\n\t\t- Pack the blanket\n"), "{page}");
    }

    #[test]
    fn edits_survive_when_the_model_starts_over() {
        let other_words = "- About the dog\n- Your pages: [[Pet]] [[Pet/food]]\n- ## Going out (3)\n\t- Wet grass in town [[Jan 2nd, 2026]]\n\t- Swimming [[Jan 3rd, 2026]]\n\t- Sand [[Jan 4th, 2026]]\n";
        let yours = edit(&[("\t- Beach trip [[Jan 4th, 2026]]\n", ""), ("Park: wet", "Our park"), ("\t- River [[Jan 3rd, 2026]]\n", ""), ("\t- Ignored the new kibble [[Jan 3rd, 2026]]\n", "")]);
        let page = merge(BASE, &yours, other_words, true);
        assert_eq!(page, "- About the dog\n- Your pages: [[Pet]] [[Pet/food]]\n- ## Going out (1)\n\t- Our park [[Jan 2nd, 2026]] [[Jan 5th, 2026]]\n");
        // Two entries of a note became one. The user deleted only one of them, so it is the other.
        let two = "- ## Walks (2)\n\t- Cold water [[Jan 3rd, 2026]]\n\t- Long way home [[Jan 3rd, 2026]]\n";
        let yours = two.replace("\t- Cold water [[Jan 3rd, 2026]]\n", "");
        let fresh = "- ## Walks (1)\n\t- Cold swim [[Jan 3rd, 2026]]\n".replace("Cold swim", "Wading in the water");
        assert_eq!(merge(two, &yours, &fresh, true), fresh);
    }

    #[test]
    fn properties_of_the_user_are_found() {
        assert_eq!(own_properties("fsq-generated:: true\ntags:: [[Dog]]\nfsq-entries:: 2\n\n- a:: b\n"), ["tags:: [[Dog]]"]);
        let (entries, links) = entries_and_links(BASE, false);
        assert_eq!((entries, links.len()), (8, 9));
        assert!(links.contains("pet"));
    }
}
