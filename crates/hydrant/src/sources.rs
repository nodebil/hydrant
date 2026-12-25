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
//! [`Source::host`] is the address FMHY lists the site under: `fmhy.rs` locks a
//! source whose address isn't there. [`read_each`] keeps one unreadable result
//! from costing the others, and `hosts.rs` lists the file hosts a source may
//! link to.
//!
//! `Tools::get` already retries when a site is busy and stops with the search.
//! [`Tools::browser`] is a hidden page only for sources that need it: it opens
//! on the first navigate and closes itself after an idle while. Results are
//! sorted by how well their title fits the game; [`titles::similarity`] tells
//! a source the same. The list then shows the newest of all sources first, so
//! fill in [`Entry::build`] and [`Entry::uploaded`] when the site has them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::browser::Browser;
use crate::fitgirl::FITGIRL;
use crate::gamebounty::GAMEBOUNTY;
use crate::steamgg::STEAMGG;
use crate::steamrip::STEAMRIP;
use crate::titles;

pub(crate) const SOURCES: &[&dyn Source] = &[&STEAMRIP, &STEAMGG, &GAMEBOUNTY, &FITGIRL];

pub const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct Game {
    /// "steam" or "epic"
    pub shop: String,
    pub object_id: String,
    pub title: String,
}

impl Game {
    pub fn steam_app_id(&self) -> Option<u64> {
        (self.shop == "steam")
            .then(|| self.object_id.parse().ok())
            .flatten()
    }
}

/// One file in a hoster's selectable file list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HosterFile {
    pub url: String,
    pub name: String,
    /// Optional files start unselected; the rest are always downloaded.
    pub optional: bool,
    /// In bytes, when the source knows it.
    pub size: Option<u64>,
}

/// The selectable files of one hoster link (`uri` is its base link).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HosterFiles {
    pub uri: String,
    pub files: Vec<HosterFile>,
}

/// The option's `hosterFiles`, as [`option`] writes them (empty when absent
/// or malformed).
pub fn hoster_files(option: &Map<String, Value>) -> Vec<HosterFiles> {
    let Some(entries) = option.get("hosterFiles").and_then(Value::as_array) else {
        return Vec::new();
    };
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    entries
        .iter()
        .filter_map(|entry| {
            let uri = text(entry, "uri")?;
            let files: Vec<HosterFile> = entry
                .get("files")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|file| {
                    let url = text(file, "url")?;
                    Some(HosterFile {
                        name: text(file, "name").unwrap_or_else(|| url.clone()),
                        url,
                        optional: file.get("optional").and_then(Value::as_bool) == Some(true),
                        size: file.get("size").and_then(Value::as_u64),
                    })
                })
                .collect();
            (!files.is_empty()).then_some(HosterFiles { uri, files })
        })
        .collect()
}

/// The required (non-optional) files' indices.
pub fn required_files(files: &[HosterFile]) -> Vec<i64> {
    files
        .iter()
        .enumerate()
        .filter(|(_, file)| !file.optional)
        .map(|(index, _)| index as i64)
        .collect()
}

/// The selected files' URLs in file order, the required ones always among
/// them (`None`: only those).
pub fn selected_urls(files: &[HosterFile], selected: Option<&[i64]>) -> Vec<String> {
    let mut indices = selected.map(<[i64]>::to_vec).unwrap_or_default();
    indices.extend(required_files(files));
    indices.sort_unstable();
    indices.dedup();
    indices
        .into_iter()
        .filter_map(|index| usize::try_from(index).ok())
        .filter_map(|index| files.get(index))
        .map(|file| file.url.clone())
        .collect()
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
    /// Per-hoster file lists the download settings modal can show.
    pub hoster_files: Vec<HosterFiles>,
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

    fn host(&self) -> &'static str;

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

/// The archive and part number a link or file name ends with:
/// "game.rar" and 2 for "https://host/1/GAME.part2.rar".
pub fn part_file(name: &str) -> Option<(String, usize)> {
    static PART: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)([^/#]+)\.part(\d+)\.(rar|zip|7z)(?:[?#]|$)").expect("part file pattern")
    });
    let found = PART.captures(name)?;
    let archive = format!("{}.{}", &found[1], &found[3]).to_lowercase();
    Some((archive, found[2].parse().ok()?))
}

/// Reads every hit; one that fails or has no links costs only itself.
pub fn read_each<T>(
    source: &str,
    hits: Vec<T>,
    url: fn(&T) -> &str,
    read: impl Fn(&T) -> Result<Entry, String>,
) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut first_error = None;
    for hit in &hits {
        match read(hit) {
            Ok(entry) if entry.links.is_empty() => {}
            Ok(entry) => entries.push(entry),
            Err(error) => {
                log::warn!("[Hydrant] {source} skipping {}: {error}", url(hit));
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) if entries.is_empty() => Err(error),
        _ => Ok(entries),
    }
}

/// Goes only by the file names in the links; links without one are trusted.
fn misses_a_part(links: &[String]) -> bool {
    let mut archives: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for link in links {
        let Some((name, part)) = part_file(link) else {
            return false;
        };
        archives.entry(name).or_default().insert(part);
    }
    archives
        .values()
        .any(|parts| parts.last() != Some(&parts.len()))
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
        if parts.iter().any(String::is_empty) || misses_a_part(&parts) {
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
        let mut value = json!({
            "title": title,
            "uris": links,
            "uriGroups": groups,
            "unavailableUris": [],
            "fileSize": entry.size,
            "uploadDate": entry.uploaded,
            "build": entry.build,
            "downloadSourceName": source,
        });
        let hoster_files: Vec<Value> = entry
            .hoster_files
            .iter()
            .filter(|hoster| !hoster.uri.trim().is_empty() && !hoster.files.is_empty())
            .map(|hoster| {
                json!({
                    "uri": hoster.uri,
                    "files": hoster.files.iter().map(|file| json!({
                        "url": file.url,
                        "name": file.name,
                        "optional": file.optional,
                        "size": file.size,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        if !hoster_files.is_empty() {
            value["hosterFiles"] = Value::Array(hoster_files);
        }
        value
    })
}

struct Example;

impl Source for Example {
    fn name(&self) -> &'static str {
        "Example"
    }

    fn host(&self) -> &'static str {
        "archive.org"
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
            ..Entry::default()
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

        fn host(&self) -> &'static str {
            "example.test"
        }

        fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
            match self.0 {
                "crashes" => panic!("on purpose"),
                "hangs" => std::thread::sleep(Duration::from_secs(30)),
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
            Duration::from_secs(3),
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
    fn hoster_file_lists_read_back_as_written() {
        let mut written = entry(
            "Game",
            &[&["https://datanodes.to/a/part01.rar"], &["magnet:?a"]],
        );
        written.hoster_files.push(HosterFiles {
            uri: "https://datanodes.to/a/part01.rar".into(),
            files: vec![
                HosterFile {
                    url: "https://datanodes.to/a/part01.rar".into(),
                    name: "part01.rar".into(),
                    optional: false,
                    size: None,
                },
                HosterFile {
                    url: "https://datanodes.to/c/fg-optional-bonus.bin".into(),
                    name: "fg-optional-bonus.bin".into(),
                    optional: true,
                    size: Some(2048),
                },
            ],
        });
        let value = option("s", written).unwrap();
        let read = hoster_files(value.as_object().unwrap());
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].uri, "https://datanodes.to/a/part01.rar");
        assert_eq!(read[0].files[1].name, "fg-optional-bonus.bin");
        assert!(read[0].files[1].optional);
        assert_eq!(read[0].files[1].size, Some(2048));
        assert_eq!(read[0].files[0].size, None);
        // a required file can't be left out, an optional one can be added
        assert_eq!(
            selected_urls(&read[0].files, Some(&[])),
            vec!["https://datanodes.to/a/part01.rar".to_string()]
        );
        assert_eq!(
            selected_urls(&read[0].files, Some(&[1, 1, 7, -1])),
            vec![
                "https://datanodes.to/a/part01.rar".to_string(),
                "https://datanodes.to/c/fg-optional-bonus.bin".to_string(),
            ]
        );
        assert!(
            option("s", entry("Game", &[&["magnet:?a"]]))
                .unwrap()
                .get("hosterFiles")
                .is_none()
        );
    }

    #[test]
    fn keeps_parts_together_and_in_order() {
        let links: &[&[&str]] = &[&["magnet:?a"], &["part2", "part1", " part2 ", "part3"]];
        let kept = option("s", entry("Game", links)).unwrap();
        assert_eq!(kept["uris"], json!(["magnet:?a"]));
        assert_eq!(kept["uriGroups"], json!([["part2", "part1", "part3"]]));
    }

    #[test]
    fn a_missing_part_shows_only_where_links_name_their_parts() {
        let offered = |group: &[&str]| option("s", entry("Game", &[group])).is_some();
        assert!(offered(&[
            "https://a.b/1/G.part1.rar",
            "https://a.b/2/G.part2.rar"
        ]));
        assert!(!offered(&[
            "https://a.b/1/G.part1.rar",
            "https://a.b/3/G.part3.rar"
        ]));
        assert!(!offered(&["https://a.b/2#G.part02.rar"]));
        assert!(!offered(&["https://a.b/2/G.part2.rar?x=1"]));
        assert!(offered(&[
            "https://a.b/f/AEFf8Qld6Z",
            "https://a.b/f/hjnJFoaCtt"
        ]));
        assert!(offered(&[
            "https://a.b/1/G.part1.rar",
            "https://a.b/f/x",
            "https://a.b/3/G.part3.rar"
        ]));
        assert!(offered(&[
            "https://a.b/1/G.part1.rar",
            "https://a.b/2/g.part2.rar",
            "https://a.b/1/DLC.part1.rar"
        ]));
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
            fn host(&self) -> &'static str {
                "example.test"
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
}
