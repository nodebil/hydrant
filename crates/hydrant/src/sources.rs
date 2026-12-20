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
//!
//! `Tools::get` already retries when a site is busy and stops with the search.
//! [`Tools::browser`] is a hidden page only for sources that need it: it opens
//! on the first navigate and closes itself after an idle while. Results are
//! sorted by how well their title fits the game; [`titles::similarity`] tells
//! a source the same.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::browser::Browser;
use crate::fitgirl::FITGIRL;
use crate::gamebounty::GAMEBOUNTY;
use crate::steamgg::STEAMGG;
use crate::steamrip::STEAMRIP;
use crate::titles;

const SOURCES: &[&dyn Source] = &[&STEAMRIP, &STEAMGG, &GAMEBOUNTY, &FITGIRL];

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
    /// "25827938"
    pub build: Option<String>,
}

pub type Get = dyn Fn(&str) -> Result<String, String> + Send + Sync;

/// What a source can use besides the game: HTTP pages and the hidden browser.
pub struct Tools {
    get: Arc<Get>,
    browser: Arc<dyn Browser>,
}

impl Tools {
    pub fn new(get: Arc<Get>, browser: Arc<dyn Browser>) -> Self {
        Self { get, browser }
    }

    /// Fetches a page's text. Retries busy sites, caps the size and stops when
    /// the search is dropped.
    pub fn get(&self, url: &str) -> Result<String, String> {
        (self.get)(url)
    }

    /// The hidden browser page. It opens only when a source loads a page in
    /// it; sources take turns on it.
    pub fn browser(&self) -> &dyn Browser {
        self.browser.as_ref()
    }
}

pub trait Source: Send + Sync {
    fn name(&self) -> &'static str;

    fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String>;
}

pub fn all() -> Vec<&'static dyn Source> {
    let mut sources = SOURCES.to_vec();
    if std::env::var_os("HYDRANT_EXAMPLE_SOURCE").is_some() {
        sources.push(&Example);
    }
    sources
}

pub const TURNED_OFF: &str = "hydrantSourcesOff";

fn turned_off(preferences: &Map<String, Value>) -> Vec<&str> {
    let names = preferences.get(TURNED_OFF).and_then(Value::as_array);
    names
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

pub fn is_on(name: &str, preferences: &Map<String, Value>) -> bool {
    !turned_off(preferences).contains(&name)
}

pub fn toggled(name: &str, preferences: &Map<String, Value>) -> Value {
    let mut names = turned_off(preferences);
    if is_on(name, preferences) {
        names.push(name);
    } else {
        names.retain(|off| *off != name);
    }
    json!(names)
}

#[must_use = "the search stops when this is dropped"]
pub struct Search(Arc<AtomicBool>);

impl Drop for Search {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct GuardedBrowser {
    inner: Arc<dyn Browser>,
    stopped: Arc<AtomicBool>,
    late: Arc<AtomicBool>,
}

impl GuardedBrowser {
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed) || self.late.load(Ordering::Relaxed)
    }
}

impl Browser for GuardedBrowser {
    fn load(&self, url: &str, allowed_hosts: &[&str]) -> Result<(), String> {
        if self.stopped() {
            return Err("stopped".into());
        }
        self.inner.load(url, allowed_hosts)
    }

    fn eval(&self, script: &str) -> Result<String, String> {
        if self.stopped() {
            return Err("stopped".into());
        }
        self.inner.eval(script)
    }

    fn close(&self) {
        self.inner.close();
    }

    fn close_when_idle(&self, after: Duration) {
        self.inner.close_when_idle(after);
    }
}

pub fn search(
    sources: Vec<&'static dyn Source>,
    game: Game,
    get: Arc<Get>,
    browser: Arc<dyn Browser>,
    timeout: Duration,
    done: impl Fn(&'static str, Result<Vec<Value>, String>) + Send + Sync + 'static,
) -> Search {
    let done = Arc::new(done);
    let stopped = Arc::new(AtomicBool::new(false));
    for source in sources {
        let (game, get, done, browser) = (
            game.clone(),
            get.clone(),
            done.clone(),
            browser.clone(),
        );
        let stopped = stopped.clone();
        std::thread::spawn(move || {
            let (tx, rx) = mpsc::channel();
            let late = Arc::new(AtomicBool::new(false));
            let title = game.title.clone();
            let over = late.clone();
            std::thread::spawn(move || {
                let get_stopped = stopped.clone();
                let get_late = over.clone();
                let get: Arc<Get> = Arc::new(move |url: &str| {
                    if get_stopped.load(Ordering::Relaxed) || get_late.load(Ordering::Relaxed) {
                        return Err("stopped".into());
                    }
                    get(url)
                });
                let browser: Arc<dyn Browser> = Arc::new(GuardedBrowser {
                    inner: browser,
                    stopped,
                    late: over,
                });
                let tools = Tools { get, browser };
                let _ = tx.send(source.search(&game, &tools));
            });
            let found = match rx.recv_timeout(timeout) {
                Ok(found) => found,
                Err(mpsc::RecvTimeoutError::Timeout) => Err("took too long".into()),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err("crashed".into()),
            };
            late.store(true, Ordering::Relaxed);
            done(
                source.name(),
                found.map(|entries| options(source.name(), &title, entries)),
            );
        });
    }
    Search(stopped)
}

fn options(source: &str, title: &str, mut entries: Vec<Entry>) -> Vec<Value> {
    entries.sort_by(|a, b| {
        titles::similarity(title, &b.title).total_cmp(&titles::similarity(title, &a.title))
    });
    let mut options: Vec<Value> = Vec::new();
    for option in entries
        .into_iter()
        .filter_map(|entry| option(source, entry))
    {
        let same = |other: &Value| {
            other["uris"] == option["uris"] && other["uriGroups"] == option["uriGroups"]
        };
        if !options.iter().any(same) {
            options.push(option);
        }
    }
    options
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
            "build": entry.build,
            "downloadSourceName": source,
        })
    })
}

struct Example;

impl Source for Example {
    fn name(&self) -> &'static str {
        "Example"
    }

    fn search(&self, game: &Game, _tools: &Tools) -> Result<Vec<Entry>, String> {
        Ok(vec![Entry {
            title: format!("Big Buck Bunny (example result for {})", game.title),
            links: vec![vec![
                "https://archive.org/download/BigBuckBunny_124/Content/big_buck_bunny_720p_surround.mp4"
                    .into(),
            ]],
            size: Some("59 MB".into()),
            uploaded: Some("2008-05-20T00:00:00.000Z".into()),
            build: None,
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoBrowser;

    impl Browser for NoBrowser {
        fn load(&self, _: &str, _: &[&str]) -> Result<(), String> {
            Err("no hidden page".into())
        }

        fn eval(&self, _: &str) -> Result<String, String> {
            Err("no hidden page".into())
        }

        fn close(&self) {}

        fn close_when_idle(&self, _: Duration) {}
    }

    fn no_browser() -> Arc<dyn Browser> {
        Arc::new(NoBrowser)
    }

    struct Fake(&'static str);

    impl Source for Fake {
        fn name(&self) -> &'static str {
            self.0
        }

        fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
            match self.0 {
                "crashes" => panic!("on purpose"),
                "hangs" => std::thread::sleep(Duration::from_secs(5)),
                _ => {}
            }
            Ok(vec![Entry {
                title: game.title.clone(),
                links: vec![vec![tools.get(&game.object_id)?]],
                ..Entry::default()
            }])
        }
    }

    #[test]
    fn every_source_answers_once_whatever_the_others_do() {
        let (tx, rx) = mpsc::channel();
        let _search = search(
            vec![&Fake("works"), &Fake("crashes"), &Fake("hangs")],
            Game {
                shop: "steam".into(),
                object_id: "413150".into(),
                title: "Stardew Valley".into(),
            },
            Arc::new(|id: &str| Ok(format!("magnet:?xt={id}"))),
            no_browser(),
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
    fn puts_the_best_title_first_and_drops_repeats() {
        let found = vec![
            entry("Portal 2", &[&["magnet:?b"]]),
            entry("Portal again", &[&["magnet:?a"]]),
            entry("Portal", &[&["magnet:?a"]]),
        ];
        let options = options("s", "Portal", found);
        let titles: Vec<_> = options.iter().map(|option| &option["title"]).collect();
        assert_eq!(titles, ["Portal", "Portal 2"]);
    }

    fn game() -> Game {
        Game {
            shop: "steam".into(),
            object_id: "1".into(),
            title: "Game".into(),
        }
    }

    #[test]
    fn a_stopped_search_fetches_nothing_more() {
        struct Patient(mpsc::Sender<Result<String, String>>);
        impl Source for Patient {
            fn name(&self) -> &'static str {
                "patient"
            }
            fn search(&self, _: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
                std::thread::sleep(Duration::from_millis(200));
                self.0.send(tools.get("url")).unwrap();
                Ok(Vec::new())
            }
        }
        let (tx, rx) = mpsc::channel();
        let get = Arc::new(|_: &str| Ok("page".to_string()));
        let source: &'static Patient = Box::leak(Box::new(Patient(tx)));
        drop(search(
            vec![source],
            game(),
            get,
            no_browser(),
            TIMEOUT,
            |_, _| {},
        ));
        assert_eq!(rx.recv().unwrap(), Err("stopped".to_string()));
    }

    #[test]
    fn a_stopped_search_opens_no_page() {
        struct Curious(mpsc::Sender<Result<(), String>>);
        impl Source for Curious {
            fn name(&self) -> &'static str {
                "curious"
            }
            fn search(&self, _: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
                std::thread::sleep(Duration::from_millis(200));
                self.0
                    .send(tools.browser().load("https://example.com/", &["example.com"]))
                    .unwrap();
                Ok(Vec::new())
            }
        }
        let (tx, rx) = mpsc::channel();
        let source: &'static Curious = Box::leak(Box::new(Curious(tx)));
        drop(search(
            vec![source],
            game(),
            Arc::new(|_: &str| Ok(String::new())),
            no_browser(),
            TIMEOUT,
            |_, _| {},
        ));
        assert_eq!(rx.recv().unwrap(), Err("stopped".to_string()));
    }

    #[test]
    fn sources_are_on_until_turned_off() {
        let mut preferences = Map::new();
        assert!(is_on("a", &preferences));
        preferences.insert(TURNED_OFF.into(), toggled("a", &preferences));
        assert!(!is_on("a", &preferences) && is_on("b", &preferences));
        preferences.insert(TURNED_OFF.into(), toggled("a", &preferences));
        assert!(is_on("a", &preferences));
    }

    #[test]
    fn ships_the_sources() {
        let names: Vec<_> = SOURCES.iter().map(|source| source.name()).collect();
        assert_eq!(names, ["SteamRip", "SteamGG", "GameBounty", "FitGirl"]);
    }
}
