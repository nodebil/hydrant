//! Hydrant sources: code that looks a game up live from its download options,
//! next to Hydra's own download source lists.
//!
//! To add one, implement [`Source`] in a file of its own and list it in
//! [`SOURCES`]. [`Example`] is the smallest one that works, and
//! `HYDRANT_EXAMPLE_SOURCE=1` shows it in the app.
//!
//! Each item of [`Entry::links`] is one way to get the whole download: a
//! magnet, a file host link, or every part's link in order. Parts must all be
//! on one host that Hydra can fetch parts from (`MULTIPART_DOWNLOADERS` in
//! hydra-core). Links Hydra can't download are dropped.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

const SOURCES: &[&dyn Source] = &[];

pub const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct Game {
    /// "steam", "epic" or "launchbox"
    pub shop: String,
    pub object_id: String,
    pub title: String,
}

#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub title: String,
    pub links: Vec<Vec<String>>,
    /// "1.2 GB"
    pub size: Option<String>,
    /// "2026-12-15T00:00:00.000Z"
    pub uploaded: Option<String>,
}

pub type Get = dyn Fn(&str) -> Result<String, String> + Send + Sync;

pub trait Source: Send + Sync {
    fn name(&self) -> &'static str;

    fn search(&self, game: &Game, get: &Get) -> Result<Vec<Entry>, String>;
}

pub fn all() -> Vec<&'static dyn Source> {
    let mut sources = SOURCES.to_vec();
    if std::env::var_os("HYDRANT_EXAMPLE_SOURCE").is_some() {
        sources.push(&Example);
    }
    sources
}

pub fn search(
    sources: Vec<&'static dyn Source>,
    game: Game,
    get: Arc<Get>,
    timeout: Duration,
    done: impl Fn(&'static str, Result<Vec<Value>, String>) + Send + Sync + 'static,
) {
    let done = Arc::new(done);
    for source in sources {
        let (game, get, done) = (game.clone(), get.clone(), done.clone());
        std::thread::spawn(move || {
            let (tx, rx) = mpsc::channel();
            // shortcut: a source past its time keeps its thread until it
            // returns; give `Get` a stop flag if sources ever hang for long.
            std::thread::spawn(move || {
                let _ = tx.send(source.search(&game, &*get));
            });
            let found = match rx.recv_timeout(timeout) {
                Ok(found) => found,
                Err(mpsc::RecvTimeoutError::Timeout) => Err("took too long".into()),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err("crashed".into()),
            };
            let options = found.map(|entries| {
                entries
                    .into_iter()
                    .filter_map(|entry| option(source.name(), entry))
                    .collect()
            });
            done(source.name(), options);
        });
    }
}

fn option(source: &str, entry: Entry) -> Option<Value> {
    let mut links: Vec<String> = Vec::new();
    let mut groups: Vec<Vec<String>> = Vec::new();
    for group in &entry.links {
        let mut parts: Vec<String> = Vec::new();
        for part in group.iter().map(|part| part.trim().to_string()) {
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
        // A download missing a part would never extract.
        if parts.iter().any(String::is_empty) {
            continue;
        }
        if parts.len() > 1 {
            groups.push(parts);
        } else if let Some(link) = parts.pop()
            && !links.contains(&link)
        {
            links.push(link);
        }
    }
    let title = entry.title.trim();
    (!title.is_empty() && !(links.is_empty() && groups.is_empty())).then(|| {
        json!({
            "title": title,
            "uris": links,
            "uriGroups": groups,
            "unavailableUris": [],
            "fileSize": entry.size,
            "uploadDate": entry.uploaded,
            "downloadSourceName": source,
        })
    })
}

struct Example;

impl Source for Example {
    fn name(&self) -> &'static str {
        "Example"
    }

    fn search(&self, game: &Game, _get: &Get) -> Result<Vec<Entry>, String> {
        Ok(vec![Entry {
            title: format!("Big Buck Bunny (example result for {})", game.title),
            links: vec![vec![
                "https://archive.org/download/BigBuckBunny_124/Content/big_buck_bunny_720p_surround.mp4"
                    .into(),
            ]],
            size: Some("59 MB".into()),
            uploaded: Some("2008-05-20T00:00:00.000Z".into()),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(&'static str);

    impl Source for Fake {
        fn name(&self) -> &'static str {
            self.0
        }

        fn search(&self, game: &Game, get: &Get) -> Result<Vec<Entry>, String> {
            match self.0 {
                "crashes" => panic!("on purpose"),
                "hangs" => std::thread::sleep(Duration::from_secs(5)),
                _ => {}
            }
            Ok(vec![Entry {
                title: game.title.clone(),
                links: vec![vec![get(&game.object_id)?]],
                ..Entry::default()
            }])
        }
    }

    #[test]
    fn every_source_answers_once_whatever_the_others_do() {
        let (tx, rx) = mpsc::channel();
        search(
            vec![&Fake("works"), &Fake("crashes"), &Fake("hangs")],
            Game {
                shop: "steam".into(),
                object_id: "413150".into(),
                title: "Stardew Valley".into(),
            },
            Arc::new(|id: &str| Ok(format!("magnet:?xt={id}"))),
            Duration::from_millis(300),
            move |name, found| tx.send((name, found)).unwrap(),
        );
        let mut answers: Vec<_> = rx.iter().collect();
        answers.sort_by_key(|(name, _)| *name);
        let [crashes, hangs, works] = answers.as_slice() else {
            panic!("{answers:?}")
        };
        assert_eq!(crashes, &("crashes", Err("crashed".into())));
        assert_eq!(hangs, &("hangs", Err("took too long".into())));
        let options = works.1.as_ref().unwrap();
        assert_eq!(options[0]["title"], "Stardew Valley");
        assert_eq!(options[0]["uris"], json!(["magnet:?xt=413150"]));
        assert_eq!(options[0]["downloadSourceName"], "works");
    }

    fn entry(title: &str, links: &[&[&str]]) -> Entry {
        Entry {
            title: title.into(),
            links: links
                .iter()
                .map(|group| group.iter().map(|link| link.to_string()).collect())
                .collect(),
            ..Entry::default()
        }
    }

    #[test]
    fn drops_results_nobody_could_download() {
        assert_eq!(option("s", entry(" ", &[&["magnet:?a"]])), None);
        assert_eq!(option("s", entry("Game", &[&[""], &[]])), None);
        assert_eq!(option("s", entry("Game", &[&["part1", " "]])), None);
        let links: &[&[&str]] = &[&["magnet:?a"], &[" magnet:?a "], &["magnet:?b"]];
        let kept = option("s", entry(" Game ", links)).unwrap();
        assert_eq!(kept["title"], "Game");
        assert_eq!(kept["uris"], json!(["magnet:?a", "magnet:?b"]));
        assert_eq!(kept["uriGroups"], json!([]));
    }

    #[test]
    fn keeps_parts_together_and_in_order() {
        let links: &[&[&str]] = &[&["magnet:?a"], &["part2", "part1", " part2 ", "part3"]];
        let kept = option("s", entry("Game", links)).unwrap();
        assert_eq!(kept["uris"], json!(["magnet:?a"]));
        assert_eq!(kept["uriGroups"], json!([["part2", "part1", "part3"]]));
    }

    #[test]
    fn ships_no_sources() {
        assert!(SOURCES.is_empty());
    }
}
