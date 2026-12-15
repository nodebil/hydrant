//! Hydrant sources: code that looks a game up live from its download options,
//! next to Hydra's own download source lists.
//!
//! To add one, implement [`Source`] in a file of its own and list it in
//! [`SOURCES`]; [`Example`] is the smallest one that works. Each result names
//! its source and opens in Hydra's own download window. Links Hydra has no
//! downloader for are dropped. Without sources the section stays hidden.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

/// The sources this build searches. Hydrant ships none.
const SOURCES: &[&dyn Source] = &[];

/// How long a source may take before it counts as failed.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// The game whose download options are open.
#[derive(Clone, Debug)]
pub struct Game {
    /// "steam", "epic" or "launchbox".
    pub shop: String,
    /// The shop's id, such as the Steam app id.
    pub object_id: String,
    pub title: String,
}

/// One download a source found.
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub title: String,
    /// Magnets or file host links, each one the whole download.
    pub links: Vec<String>,
    /// As people read it: "1.2 GB".
    pub size: Option<String>,
    /// ISO 8601: "2026-12-15T00:00:00.000Z".
    pub uploaded: Option<String>,
}

/// Fetches a page's text. Sources go through it so tests can hand them saved
/// answers instead.
pub type Get = dyn Fn(&str) -> Result<String, String> + Send + Sync;

pub trait Source: Send + Sync {
    /// Shown on every result.
    fn name(&self) -> &'static str;

    /// Runs on its own thread and may block. No results is `Ok` and empty;
    /// the error only reaches the log.
    fn search(&self, game: &Game, get: &Get) -> Result<Vec<Entry>, String>;
}

/// `HYDRANT_EXAMPLE_SOURCE=1` adds [`Example`], to see the section at work.
pub fn all() -> Vec<&'static dyn Source> {
    let mut sources = SOURCES.to_vec();
    if std::env::var_os("HYDRANT_EXAMPLE_SOURCE").is_some() {
        sources.push(&Example);
    }
    sources
}

/// Searches `sources` side by side. `done` gets each one's name and download
/// options (in the shape Hydra's API sends them) once, as it finishes, fails
/// or runs out of time.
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

/// `None` without a title or a link.
fn option(source: &str, entry: Entry) -> Option<Value> {
    let mut links: Vec<&str> = Vec::new();
    for link in entry.links.iter().map(|link| link.trim()) {
        if !link.is_empty() && !links.contains(&link) {
            links.push(link);
        }
    }
    let title = entry.title.trim();
    (!title.is_empty() && !links.is_empty()).then(|| {
        json!({
            "title": title,
            "uris": links,
            "unavailableUris": [],
            "fileSize": entry.size,
            "uploadDate": entry.uploaded,
            "downloadSourceName": source,
        })
    })
}

/// A free film from the Internet Archive, whatever the game.
struct Example;

impl Source for Example {
    fn name(&self) -> &'static str {
        "Example"
    }

    fn search(&self, game: &Game, _get: &Get) -> Result<Vec<Entry>, String> {
        Ok(vec![Entry {
            title: format!("Big Buck Bunny (example result for {})", game.title),
            links: vec![
                "https://archive.org/download/BigBuckBunny_124/Content/big_buck_bunny_720p_surround.mp4"
                    .into(),
            ],
            size: Some("59 MB".into()),
            uploaded: Some("2008-05-20T00:00:00.000Z".into()),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a test source does is its name.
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
                links: vec![get(&game.object_id)?],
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
        // ends once every source has answered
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

    #[test]
    fn drops_results_nobody_could_download() {
        let entry = |title: &str, links: &[&str]| Entry {
            title: title.into(),
            links: links.iter().map(|link| link.to_string()).collect(),
            ..Entry::default()
        };
        assert_eq!(option("s", entry(" ", &["magnet:?a"])), None);
        assert_eq!(option("s", entry("Game", &["", " "])), None);
        let kept = option(
            "s",
            entry(" Game ", &["magnet:?a", " magnet:?a ", "magnet:?b"]),
        );
        let kept = kept.unwrap();
        assert_eq!(kept["title"], "Game");
        assert_eq!(kept["uris"], json!(["magnet:?a", "magnet:?b"]));
    }

    #[test]
    fn ships_no_sources() {
        assert!(SOURCES.is_empty());
    }
}
