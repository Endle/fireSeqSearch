//! Finds the entries of a page that say the same again and again, such as "3rd reload in
//! April" and "4th reload in May". They would bury the others, so the page folds them.
//!
//! Done by counting words, without a model: an entry is a repeat if, without its numbers
//! and dates, every word of it is in some of the others too. So "Alder: delivered"
//! and "Birch: delivered" are none: the name says something of its own.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use regex::Regex;

/// In front of the name of a group, in its heading.
pub const REPEATED: &str = "Repeated: ";
/// Fewer than this aren't worth a fold.
const MIN_REPEATS: usize = 8;
/// So many entries of a group have each of its words. With 2, different things that were
/// each written down twice were already a group.
const MIN_SHARED: usize = 3;

/// The words of an entry without what only tells one time from the next. Chinese isn't
/// written in words, so there it is all pairs of neighbouring characters.
fn words(entry: &str) -> Vec<String> {
    lazy_static! {
        static ref WHEN: Regex = Regex::new(concat!(
            r"(?i)\b(jan(uary)?|feb(ruary)?|mar(ch)?|apr(il)?|may|june?|july?|aug(ust)?|sept?(ember)?|oct(ober)?",
            r"|nov(ember)?|dec(ember)?|first|second|third|fourth|last|this month|\d+(st|nd|rd|th))\b",
            r"|[一二三四五六七八九十\d]+(月份?|日|号)|第[一二三四五六七八九十\d]+[次笔]|[当本上]个?月"
        ))
        .unwrap();
        static ref WORD: Regex = Regex::new(r"(\p{Han}+)|[\p{Alphabetic}--\p{Han}]+").unwrap();
    }
    let mut found = Vec::new();
    for c in WORD.captures_iter(&WHEN.replace_all(entry, " ")) {
        let chars: Vec<char> = c[0].chars().collect();
        if c.get(1).is_some() && chars.len() > 1 {
            found.extend(chars.windows(2).map(|pair| pair.iter().collect::<String>()));
        } else {
            found.push(c[0].to_string());
        }
    }
    found
}

/// The groups, biggest first, each with a name and its entries in the order they came.
pub fn find<'e>(entries: &[&'e str]) -> Vec<(String, Vec<&'e str>)> {
    let mut left: Vec<(&str, BTreeSet<String>)> =
        entries.iter().map(|e| (*e, words(e).iter().map(|w| w.to_lowercase()).collect())).collect();
    let mut groups = Vec::new();
    while let Some(group) = biggest(&left) {
        let mut i = 0..;
        let (group, rest): (Vec<_>, Vec<_>) = left.into_iter().partition(|_| group.contains(&i.next().unwrap()));
        groups.push((name(&group), group.iter().map(|(e, _)| *e).collect()));
        left = rest;
    }
    groups
}

/// The most entries that have one word in common, and no word that few of them have.
fn biggest(entries: &[(&str, BTreeSet<String>)]) -> Option<BTreeSet<usize>> {
    let mut with: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
    for (i, (_, words)) in entries.iter().enumerate() {
        words.iter().for_each(|w| { with.entry(w).or_default().insert(i); });
    }
    let common = |mut group: BTreeSet<usize>| loop {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        group.iter().flat_map(|&i| &entries[i].1).for_each(|w| *counts.entry(w).or_default() += 1);
        let before = group.len();
        group.retain(|&i| entries[i].1.iter().all(|w| counts[w.as_str()] >= MIN_SHARED));
        if group.len() == before {
            return group;
        }
    };
    let groups = with.into_values().filter(|g| g.len() >= MIN_REPEATS).map(common);
    groups.filter(|g| g.len() >= MIN_REPEATS).max_by_key(BTreeSet::len)
}

/// The words that all of them have, as the first one writes them.
fn name(group: &[(&str, BTreeSet<String>)]) -> String {
    let mut name = String::new();
    for word in words(group[0].0).iter().filter(|w| group.iter().all(|(_, words)| words.contains(&w.to_lowercase()))) {
        let first = word.chars().next().filter(|c| !c.is_ascii());
        if first.is_some() && name.chars().last() == first {
            name.extend(word.chars().skip(1)); // the next pair of characters
        } else {
            name += if name.is_empty() { "" } else { " " };
            name += word;
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOADS: [&str; 10] = [
        "LoadCard: 2nd reload in May at Corner Shop",
        "LoadCard: 4th reload in April",
        "LoadCard: 3rd use in Dec at Corner Shop",
        "LoadCard：本月第4次充值",
        "loadcard九月第三次充值400",
        "LoadCard: 7月第1次充值",
        "LoadCard: 1st use in Jan",
        "LoadCard: 4th use in Feb, corner shop",
        "LoadCard: April 19th reload at Corner Shop",
        "LoadCard: 2nd use in November",
    ];

    #[test]
    fn the_same_again_is_one_group_in_any_language() {
        let others = ["LoadCard充值失败并退款", "LoadCard: 3rd use near the library", "LoadCard fees compared", "Shop: new opening hours in May"];
        let all: Vec<&str> = LOADS[..5].iter().chain(&others).chain(&LOADS[5..]).copied().collect();
        // What says anything more stays out, and so visible.
        assert_eq!(find(&all), [("LoadCard".to_string(), LOADS.to_vec())]);
    }

    #[test]
    fn different_things_of_one_kind_are_no_repeats() {
        let firms = ["Alder", "Birch", "Cedar", "Dogwood", "Elm", "Fir", "Ginkgo", "Hazel", "Ivy", "Juniper"];
        let orders: Vec<String> = firms.iter().flat_map(|f| [format!("{f}: delivered Sep 7th 2023"), format!("{f}: Sep 7th 2023 delivered")]).collect();
        assert!(find(&orders.iter().map(String::as_str).collect::<Vec<_>>()).is_empty());
        let dishes = ["牛肉面味道不错", "豆腐脑味道不错", "炒河粉味道不错", "小笼包味道不错", "酸辣粉味道不错", "煎饼果子味道不错", "肠粉味道不错", "烧鹅味道不错"];
        assert!(find(&dishes).is_empty());
        assert!(find(&LOADS[..7]).is_empty(), "too few");
    }

    #[test]
    fn two_groups_get_names_from_what_they_share() {
        let walks: Vec<String> = (1..=9).map(|i| format!("{i}月{i}日早上遛狗{}", ["", "半小时"][i % 2])).collect();
        let all: Vec<&str> = walks.iter().map(String::as_str).chain(LOADS).collect();
        let names: Vec<(String, usize)> = find(&all).into_iter().map(|(n, g)| (n, g.len())).collect();
        assert_eq!(names, [("LoadCard".to_string(), 10), ("早上遛狗".to_string(), 9)]);
    }

    #[test]
    fn names_that_start_like_a_month_are_kept() {
        assert_eq!(words("Marriott in March, second Mayor of Sept"), ["Marriott", "in", "Mayor", "of"]);
        assert_eq!(words("PC卡: 9月第2笔交易"), ["PC", "卡", "交易"]);
    }
}
