//! Puts the most up-to-date search results on top.
//!
//! Steam build numbers only compare with each other, and so do versions. Steam
//! knows the build of some versions; the upload dates decide the rest.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::html::extract_build;

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bv(\d+(?:\.\d+)*)").expect("version pattern"));

/// Steam's build of each version ([`parse_version`]).
pub type Builds = HashMap<Vec<u64>, u64>;

pub fn newest_first(options: &mut [Value], builds: &Builds) {
    options.sort_by_key(|option| Reverse(uploaded(option)));
    let versions: Vec<_> = options.iter().filter_map(version).collect();
    let unclear = |a: &Vec<u64>| versions.iter().any(|b| unclear(a, b));
    let clear = !versions.iter().any(unclear);
    let build =
        |option: &Value| steam_build(option).or_else(|| builds.get(&version(option)?).copied());
    // A version with a known build is in both orders, so one can undo the other.
    for _ in 0..options.len() {
        if clear {
            arrange(options, version);
        }
        arrange(options, build);
    }
}

/// Sorts the options that have a key among the places they already hold.
fn arrange<K: Ord>(options: &mut [Value], key: impl Fn(&Value) -> Option<K>) {
    let places: Vec<usize> = (0..options.len())
        .filter(|place| key(&options[*place]).is_some())
        .collect();
    let mut sorted: Vec<Value> = places.iter().map(|place| options[*place].take()).collect();
    sorted.sort_by_key(|option| Reverse(key(option)));
    for (place, option) in places.into_iter().zip(sorted) {
        options[place] = option;
    }
}

fn text<'a>(option: &'a Value, key: &str) -> &'a str {
    option[key].as_str().unwrap_or_default().trim()
}

/// Every source gives UTC, so "2026-12-15T10:20:30" sorts as text.
fn uploaded(option: &Value) -> String {
    text(option, "uploadDate").chars().take(19).collect()
}

/// Shorter numbers are the developer's own, not Steam's.
fn steam_build(option: &Value) -> Option<u64> {
    let in_title = extract_build(text(option, "title")).unwrap_or_default();
    [text(option, "build"), &in_title]
        .into_iter()
        .filter(|build| build.len() >= 7)
        .find_map(|build| build.parse().ok())
}

fn version(option: &Value) -> Option<Vec<u64>> {
    if steam_build(option).is_some() {
        return None;
    }
    let build = text(option, "build").trim_start_matches(['v', 'V']);
    let found = match build.contains('.') {
        true => build,
        false => VERSION.captures(text(option, "title"))?.get(1)?.as_str(),
    };
    parse_version(found)
}

/// "1.6.0" is 1.6.
pub fn parse_version(text: &str) -> Option<Vec<u64>> {
    let mut parts: Vec<u64> = text
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// 2.5 is newer than 2.31 in some games and older in others.
fn unclear(a: &[u64], b: &[u64]) -> bool {
    let ([a, x], [b, y]) = (a, b) else {
        return false;
    };
    a == b && x.cmp(y) != x.to_string().cmp(&y.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sorted(options: &[(&str, &str, &str)]) -> Vec<String> {
        sorted_with(&[], options)
    }

    fn sorted_with(builds: &[(&[u64], u64)], options: &[(&str, &str, &str)]) -> Vec<String> {
        let mut options: Vec<Value> = options
            .iter()
            .map(|(title, build, date)| {
                json!({ "title": title, "build": build, "uploadDate": date })
            })
            .collect();
        let builds = builds
            .iter()
            .map(|(version, build)| (version.to_vec(), *build));
        newest_first(&mut options, &builds.collect());
        let titles = options.iter().map(|option| text(option, "title").into());
        titles.collect()
    }

    #[test]
    fn builds_and_versions_beat_dates() {
        let found = sorted(&[
            (
                "old build, page edited later",
                "22818764",
                "2026-12-20T00:00:00Z",
            ),
            ("Game – v1.6.9", "", "2026-11-02T00:00:00Z"),
            ("new build", "25827938", "2026-10-01T00:00:00Z"),
            ("Game – v1.6.15 Build 24079", "", "2026-11-01T00:00:00Z"),
            ("no version or date", "", ""),
        ]);
        assert_eq!(
            found,
            [
                "new build",
                "Game – v1.6.15 Build 24079",
                "Game – v1.6.9",
                "old build, page edited later",
                "no version or date",
            ]
        );
    }

    #[test]
    fn dates_decide_between_unclear_versions() {
        let found = sorted(&[
            ("Cyberpunk 2077 – v2.31", "", "2025-09-11T00:00:00Z"),
            ("Cyberpunk 2077 – v2.5", "", "2026-10-25T00:00:00Z"),
        ]);
        assert_eq!(found, ["Cyberpunk 2077 – v2.5", "Cyberpunk 2077 – v2.31"]);
    }

    #[test]
    fn steams_builds_place_versions_between_builds() {
        let found = sorted_with(
            &[
                (&[2, 5], 26101278),
                (&[2, 51], 27201887),
                (&[2, 31], 19939064),
            ],
            &[
                ("v2.31, page edited later", "v2.31", "2026-12-20T00:00:00Z"),
                ("v2.5", "v2.5", "2026-12-19T00:00:00Z"),
                ("build", "26161058", "2026-12-04T00:00:00Z"),
                ("v2.51", "v2.51", "2026-12-01T00:00:00Z"),
            ],
        );
        assert_eq!(
            found,
            ["v2.51", "build", "v2.5", "v2.31, page edited later"]
        );
        let found = sorted_with(
            &[(&[1, 6, 15], 16817296)],
            &[
                ("build of 1.6.7", "14198126", "2026-12-20T00:00:00Z"),
                ("v1.6.16, not on Steam", "v1.6.16", "2026-12-19T00:00:00Z"),
                ("v1.6.15", "v1.6.15", "2026-12-18T00:00:00Z"),
            ],
        );
        assert_eq!(
            found,
            ["v1.6.16, not on Steam", "v1.6.15", "build of 1.6.7"]
        );
    }
}
