//! GameBounty: its search and post JSON API. Mirror links come wrapped in
//! the site's own /api/dl/<slug>/<base64> path, one mirror per hoster with
//! its parts in order.

use std::collections::HashSet;
use std::sync::LazyLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::Value;
use url::Url;

use crate::browser;
use crate::html;
use crate::sources::{Entry, Game, Source, Tools};
use crate::titles;

const HOST: &str = "gamebounty.st";
const BASE_URL: &str = "https://gamebounty.st";
const SEARCH_PAGE_SIZE: usize = 100;

static SLUG_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z0-9][a-z0-9-]*$").expect("slug pattern"));
static PART_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.part(\d+)\.(?:rar|zip|7z)$").expect("part file pattern")
});

const HOSTS: [&[&str]; 7] = [
    &["gofile.io"],
    &["vikingfile.com", "vik1ngfile.site", "vik1ngf1le.online"],
    &[
        "fileditchfiles.st",
        "itsfileditchfiles.st",
        "fileditchfiles.me",
        "fileditch.com",
    ],
    &["pixeldrain.com"],
    &["datanodes.to"],
    &["filesyard.com"],
    &["dropdrive.rip"],
];

struct SearchResult {
    title: String,
    slug: String,
    app_id: Option<u64>,
    version: Option<String>,
    size: Option<String>,
    updated: Option<String>,
}

struct Hit {
    title: String,
    url: String,
    build: Option<String>,
    size: Option<String>,
    updated: Option<String>,
}

#[derive(Debug, Default)]
struct GameInfo {
    size: Option<String>,
    build: Option<String>,
    updated: Option<String>,
    links: Vec<Vec<String>>,
}

pub struct GameBounty;

pub static GAMEBOUNTY: GameBounty = GameBounty;

impl Source for GameBounty {
    fn name(&self) -> &'static str {
        "GameBounty"
    }

    fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
        let expected_app_id = if game.shop == "steam" {
            game.object_id.parse::<u64>().ok()
        } else {
            None
        };
        let search_url = search_url(&game.title);
        let body = tools.get(&search_url)?;
        let hits = parse_search_json(&body, &game.title, expected_app_id)?;
        let mut entries = Vec::new();
        let mut first_error: Option<String> = None;
        for hit in hits {
            let slug = match read_hit_slug(&hit.url) {
                Ok(slug) => slug,
                Err(error) => {
                    log::warn!("[GameBounty] Skipping {}: {error}", hit.url);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let body = match tools.get(&post_url(&slug)) {
                Ok(body) => body,
                Err(error) => {
                    log::warn!("[GameBounty] Skipping {}: {error}", hit.url);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let info = match parse_post_json(&body, &hit.url, expected_app_id) {
                Ok(info) => info,
                Err(error) => {
                    log::warn!("[GameBounty] Skipping {}: {error}", hit.url);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            if info.links.is_empty() {
                continue;
            }
            entries.push(Entry {
                title: hit.title,
                links: info.links,
                size: hit.size.or(info.size),
                uploaded: hit.updated.or(info.updated),
                build: hit.build.or(info.build),
            });
        }
        if entries.is_empty()
            && let Some(error) = first_error
        {
            return Err(error);
        }
        Ok(entries)
    }
}

fn read_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn read_app_id(value: Option<&Value>) -> Option<u64> {
    const MAX_SAFE: u64 = 9_007_199_254_740_991;
    let value = value?;
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>()
        .ok()
        .filter(|id| *id > 0 && *id <= MAX_SAFE)
}

fn find_hosts(name: &str) -> Option<&'static [&'static str]> {
    HOSTS
        .iter()
        .copied()
        .find(|hosts| browser::host_allowed(name, hosts))
}

fn search_url(title: &str) -> String {
    let mut url =
        Url::parse(&format!("{BASE_URL}/api/v1/search")).expect("GameBounty search URL");
    url.query_pairs_mut()
        .append_pair("q", title)
        .append_pair("page", "1")
        .append_pair("size", &SEARCH_PAGE_SIZE.to_string())
        .append_pair("sort", "relevance");
    url.to_string()
}

fn post_url(slug: &str) -> String {
    format!("{BASE_URL}/api/v1/posts/{slug}")
}

fn page_url(slug: &str) -> String {
    format!("{BASE_URL}/{slug}")
}

fn read_search_result(value: &Value) -> Option<SearchResult> {
    let title = read_string(value.get("title"))?;
    let slug = read_string(value.get("slug"))?;
    if !SLUG_PATTERN.is_match(&slug) {
        return None;
    }
    let size = read_string(value.get("size_human")).and_then(|size| html::extract_size(&size));
    let updated = read_string(value.get("updated_at"))
        .or_else(|| read_string(value.get("created_at")));
    Some(SearchResult {
        title,
        slug,
        app_id: read_app_id(value.get("appid")),
        version: read_string(value.get("version")),
        size,
        updated,
    })
}

fn parse_search_json(
    json: &str,
    requested_title: &str,
    expected_app_id: Option<u64>,
) -> Result<Vec<Hit>, String> {
    let payload: Value = serde_json::from_str(json)
        .map_err(|_| "GameBounty search returned invalid JSON.".to_string())?;
    let results = payload
        .get("data")
        .and_then(|data| data.get("results"))
        .and_then(Value::as_array)
        .ok_or_else(|| "GameBounty search results are missing.".to_string())?;
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let mut parsed = 0usize;
    for value in results {
        let Some(result) = read_search_result(value) else {
            continue;
        };
        if !seen.insert(result.slug.clone()) {
            continue;
        }
        parsed += 1;
        let app_id_matches =
            expected_app_id.is_some() && result.app_id == expected_app_id;
        if expected_app_id.is_some() && result.app_id.is_some() && !app_id_matches {
            continue;
        }
        if !app_id_matches && !titles::confident(requested_title, &result.title) {
            continue;
        }
        let build = result.version.as_deref().and_then(html::extract_build);
        hits.push(Hit {
            title: result.title,
            url: page_url(&result.slug),
            build,
            size: result.size,
            updated: result.updated,
        });
    }
    if parsed == 0 && !results.is_empty() {
        return Err("GameBounty search results could not be read.".to_string());
    }
    Ok(hits)
}

fn decode_base64(value: &str) -> Option<String> {
    let fixed: String = value
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let mut padded = fixed;
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn decode_hoster_url(value: &Value, page_url: &str) -> Option<String> {
    let raw = read_string(Some(value))?;
    let wrapper = browser::parse_http(&html::absolute_url(&raw, page_url)?)?;
    if !browser::host_allowed(wrapper.host_str().unwrap_or_default(), &[HOST]) {
        return None;
    }
    let segments: Vec<&str> = wrapper
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    if segments.len() != 4 || segments[0] != "api" || segments[1] != "dl" {
        return None;
    }
    decode_base64(segments[3]).filter(|decoded| !decoded.is_empty())
}

fn read_mirror_link(value: &Value, page_url: &str, hoster_hosts: &[&str]) -> Option<String> {
    let decoded = decode_hoster_url(value.get("url")?, page_url)?;
    let url = browser::parse_http(&decoded)?;
    if !browser::host_allowed(url.host_str().unwrap_or_default(), hoster_hosts) {
        return None;
    }
    Some(url.to_string())
}

fn order_mirror_urls(urls: Vec<String>) -> Vec<String> {
    let mut unique = Vec::new();
    for url in urls {
        if !unique.contains(&url) {
            unique.push(url);
        }
    }
    let parts: Vec<Option<u32>> = unique
        .iter()
        .map(|url| {
            let parsed = Url::parse(url).ok()?;
            let found = PART_FILE.captures(parsed.path())?;
            found[1].parse::<u32>().ok()
        })
        .collect();
    if parts.iter().any(Option::is_none) {
        return unique;
    }
    let mut pairs: Vec<(u32, String)> = parts
        .into_iter()
        .map(Option::unwrap)
        .zip(unique)
        .collect();
    pairs.sort_by_key(|(part, _)| *part);
    pairs.into_iter().map(|(_, url)| url).collect()
}

fn parse_post_json(
    json: &str,
    page_url: &str,
    expected_app_id: Option<u64>,
) -> Result<GameInfo, String> {
    let payload: Value = serde_json::from_str(json)
        .map_err(|_| "GameBounty post returned invalid JSON.".to_string())?;
    let post = payload
        .get("data")
        .filter(|data| data.is_object())
        .ok_or_else(|| "GameBounty post data is missing.".to_string())?;
    let app_id = read_app_id(post.get("appid"));
    if let (Some(expected), Some(app_id)) = (expected_app_id, app_id)
        && expected != app_id
    {
        return Ok(GameInfo::default());
    }
    let container = post
        .get("container")
        .and_then(|container| container.get("data"))
        .filter(|data| data.is_object())
        .ok_or_else(|| "GameBounty post container is missing.".to_string())?;
    let mirrors = container
        .get("mirrors")
        .and_then(Value::as_array)
        .ok_or_else(|| "GameBounty post mirrors are missing.".to_string())?;
    let size = read_string(container.get("sizeHuman")).and_then(|size| html::extract_size(&size));
    let build = read_string(post.get("version")).and_then(|version| html::extract_build(&version));
    let updated = read_string(post.get("updated_at"))
        .or_else(|| read_string(post.get("created_at")));
    let mut links = Vec::new();
    let mut readable = 0usize;
    for mirror in mirrors {
        let Some(mirror) = mirror.as_object() else {
            continue;
        };
        let name = read_string(mirror.get("name"));
        let mirror_links = mirror.get("links").and_then(Value::as_array);
        let (Some(name), Some(mirror_links)) = (name, mirror_links) else {
            continue;
        };
        readable += 1;
        let Some(hoster_hosts) = find_hosts(&name) else {
            continue;
        };
        let mut urls = Vec::new();
        let mut complete = true;
        for link in mirror_links {
            let Some(url) = read_mirror_link(link, page_url, hoster_hosts) else {
                complete = false;
                break;
            };
            urls.push(url);
        }
        if !complete || urls.is_empty() {
            continue;
        }
        let ordered = order_mirror_urls(urls);
        if ordered.len() > 1 {
            links.push(ordered);
        } else if let Some(url) = ordered.into_iter().next() {
            links.push(vec![url]);
        }
    }
    if readable == 0 && !mirrors.is_empty() {
        return Err("GameBounty post mirrors could not be read.".to_string());
    }
    Ok(GameInfo {
        size,
        build,
        updated,
        links,
    })
}

fn read_hit_slug(hit_url: &str) -> Result<String, String> {
    let invalid = || "The GameBounty hit is not a provider game page.".to_string();
    let url = browser::parse_http(hit_url).ok_or_else(invalid)?;
    if !browser::host_allowed(url.host_str().unwrap_or_default(), &[HOST]) {
        return Err(invalid());
    }
    let slug = url
        .path_segments()
        .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
        .ok_or_else(invalid)?;
    if !SLUG_PATTERN.is_match(slug) {
        return Err(invalid());
    }
    Ok(slug.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;

    use super::*;
    use crate::browser::Browser;

    const PAGE_URL: &str = "https://gamebounty.st/elden-ring";
    const VIKING: [&str; 3] = [
        "https://vikingfile.com/f/AEFf8Qld6Z",
        "https://vikingfile.com/f/Mb0nGnpe7M",
        "https://vikingfile.com/f/hjnJFoaCtt",
    ];
    const FILEDITCH: [&str; 3] = [
        "https://itsfileditchfiles.st/balpha36/b9cf5e9d2b26178d85b8/ELDEN%20RING.part1.rar",
        "https://itsfileditchfiles.st/balpha36/f7e61afef35d766d40fa/ELDEN%20RING.part2.rar",
        "https://itsfileditchfiles.st/balpha36/0f824f501e7fe7994854/ELDEN%20RING.part3.rar",
    ];

    struct UnusedBrowser;

    impl Browser for UnusedBrowser {
        fn load(&self, _: &str, _: &[&str]) -> Result<(), String> {
            Err("browser not used".into())
        }

        fn eval(&self, _: &str) -> Result<String, String> {
            Err("browser not used".into())
        }

        fn close(&self) {}

        fn close_when_idle(&self, _: Duration) {}
    }

    fn game() -> Game {
        Game {
            shop: "steam".into(),
            object_id: "1245620".into(),
            title: "ELDEN RING".into(),
        }
    }

    fn wrapper(hoster_url: &str, slug: &str) -> String {
        format!(
            "https://gamebounty.st/api/dl/{slug}/{}",
            STANDARD.encode(hoster_url)
        )
    }

    fn search_json() -> String {
        json!({
            "success": true,
            "data": {
                "results": [
                    {
                        "title": "ELDEN RING",
                        "slug": "elden-ring",
                        "appid": "1245620",
                        "version": "Build 25827938",
                        "size_human": "67.5GB",
                        "updated_at": "2026-08-08T17:33:49.576Z"
                    },
                    {
                        "title": "ELDEN RING NIGHTREIGN",
                        "slug": "elden-ring-nightreign",
                        "appid": "2622380",
                        "version": "Build 22818764",
                        "size_human": "26.5GB"
                    },
                    {
                        "title": "Dead Space",
                        "slug": "dead-space",
                        "appid": "1693980",
                        "version": "Build 10602756",
                        "size_human": "34.4GB"
                    },
                    {
                        "title": "Dead Space (2008)",
                        "slug": "dead-space-2008",
                        "appid": "17470",
                        "version": "Build 252137",
                        "size_human": "7.9GB"
                    },
                    {
                        "title": "Marvel’s Spider-Man Remastered",
                        "slug": "marvel-s-spider-man-remastered",
                        "appid": "1817070",
                        "version": "Build 23986256",
                        "size_human": "69.4 GB"
                    },
                    {
                        "title": "Broken result",
                        "slug": "../elden-ring",
                        "appid": "1245620",
                        "version": "Build 1"
                    }
                ]
            }
        })
        .to_string()
    }

    fn post_json(mirrors: Value) -> String {
        json!({
            "success": true,
            "data": {
                "appid": "1245620",
                "version": "Build 1",
                "updated_at": "2026-08-08T17:33:49.576Z",
                "container": {
                    "success": true,
                    "data": { "sizeHuman": "1 GB", "mirrors": mirrors }
                }
            }
        })
        .to_string()
    }

    #[test]
    fn search_matches_games_by_title_and_app_id() {
        let json = search_json();
        let hits = parse_search_json(&json, "ELDEN RING", Some(1245620)).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "ELDEN RING");
        assert_eq!(hits[0].url, PAGE_URL);
        assert_eq!(hits[0].build.as_deref(), Some("25827938"));
        assert_eq!(hits[0].size.as_deref(), Some("67.5 GB"));
        assert_eq!(hits[0].updated.as_deref(), Some("2026-08-08T17:33:49.576Z"));

        let dead_space =
            parse_search_json(&json, "Dead Space (2023)", Some(1693980)).unwrap();
        assert_eq!(
            dead_space.iter().map(|hit| hit.url.as_str()).collect::<Vec<_>>(),
            ["https://gamebounty.st/dead-space"]
        );
        assert_eq!(dead_space[0].build.as_deref(), Some("10602756"));

        let spider = parse_search_json(
            &json,
            "Marvel's Spider-Man Remastered",
            Some(1817070),
        )
        .unwrap();
        assert_eq!(spider.len(), 1);
        assert_eq!(
            spider[0].url,
            "https://gamebounty.st/marvel-s-spider-man-remastered"
        );
        assert_eq!(spider[0].size.as_deref(), Some("69.4 GB"));

        let edition = parse_search_json(
            &json,
            "Elden Ring Shadow of the Erdtree Edition",
            Some(1245620),
        )
        .unwrap();
        assert_eq!(
            edition.iter().map(|hit| hit.url.as_str()).collect::<Vec<_>>(),
            [PAGE_URL]
        );
    }

    #[test]
    fn search_edge_cases() {
        assert!(parse_search_json(
            &json!({ "success": true, "data": { "results": [] } }).to_string(),
            "ELDEN RING",
            None
        )
        .unwrap()
        .is_empty());
        assert!(parse_search_json("<html>", "ELDEN RING", None).is_err());
        assert!(parse_search_json(
            &json!({ "success": false, "error": { "code": "NOT_FOUND" } }).to_string(),
            "ELDEN RING",
            None
        )
        .is_err());
        assert!(parse_search_json(
            &json!({ "success": true, "data": { "results": {} } }).to_string(),
            "ELDEN RING",
            None
        )
        .is_err());
        assert!(parse_search_json(
            &json!({ "success": true, "data": { "results": [{}] } }).to_string(),
            "ELDEN RING",
            None
        )
        .is_err());
        let invalid_slug = json!({
            "success": true,
            "data": { "results": [
                { "title": "ELDEN RING", "slug": "../elden-ring", "appid": "1245620" },
                { "title": "ELDEN RING", "slug": "elden-ring", "appid": "1245620" }
            ]}
        })
        .to_string();
        let hits = parse_search_json(&invalid_slug, "ELDEN RING", Some(1245620)).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.url.as_str()).collect::<Vec<_>>(),
            [PAGE_URL]
        );
    }

    #[test]
    fn post_decodes_wrappers_and_groups_parts() {
        let viking_links: Vec<Value> = VIKING
            .iter()
            .map(|url| json!({ "url": wrapper(url, "elden-ring") }))
            .collect();
        let fileditch_links: Vec<Value> = [FILEDITCH[2], FILEDITCH[1], FILEDITCH[0]]
            .iter()
            .map(|url| json!({ "url": wrapper(url, "elden-ring") }))
            .collect();
        let json = post_json(json!([
            { "name": "vikingfile.com", "links": viking_links },
            { "name": "itsfileditchfiles.st", "links": fileditch_links },
            {
                "name": "filesyard.com",
                "links": [{ "url": wrapper("https://filesyard.com/f/abc", "elden-ring") }]
            },
            {
                "name": "dropdrive.rip",
                "links": [{ "url": wrapper("https://dropdrive.rip/d/PDpph34i", "elden-ring") }]
            }
        ]));
        let info = parse_post_json(&json, PAGE_URL, Some(1245620)).unwrap();
        assert_eq!(info.size.as_deref(), Some("1 GB"));
        assert_eq!(info.build.as_deref(), Some("1"));
        assert_eq!(info.updated.as_deref(), Some("2026-08-08T17:33:49.576Z"));
        assert_eq!(info.links.len(), 4);
        assert_eq!(info.links[3], vec!["https://dropdrive.rip/d/PDpph34i".to_string()]);
        assert_eq!(
            info.links[0],
            VIKING.iter().map(|url| url.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(
            info.links[1],
            FILEDITCH.iter().map(|url| url.to_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn post_drops_incomplete_foreign_and_unknown_mirrors() {
        let json = post_json(json!([
            {
                "name": "vikingfile.com",
                "links": [
                    { "url": wrapper(VIKING[0], "elden-ring") },
                    { "url": format!("https://gamebounty.st.evil.test/api/dl/elden-ring/{}", STANDARD.encode(VIKING[1])) }
                ]
            },
            { "name": "gofile.io", "links": [{ "url": wrapper(VIKING[0], "elden-ring") }] },
            {
                "name": "fileditchfiles.st",
                "links": [
                    { "url": wrapper("https://fileditchfiles.st/beta42/d12/Dead_Space.part2.rar", "elden-ring") },
                    { "url": wrapper("https://fileditchfiles.st/beta42/23a/Dead_Space.part1.rar", "elden-ring") }
                ]
            },
            { "name": "rosseta.xyz", "links": [{ "url": wrapper("https://rosseta.xyz/f/abc", "elden-ring") }] }
        ]));
        let info = parse_post_json(&json, PAGE_URL, Some(1245620)).unwrap();
        assert_eq!(info.links.len(), 1);
        assert_eq!(
            info.links[0],
            vec![
                "https://fileditchfiles.st/beta42/23a/Dead_Space.part1.rar".to_string(),
                "https://fileditchfiles.st/beta42/d12/Dead_Space.part2.rar".to_string(),
            ]
        );
    }

    #[test]
    fn post_single_link_mismatch_no_mirrors_and_drift() {
        let single = post_json(json!([
            { "name": "vikingfile.com", "links": [{ "url": wrapper(VIKING[0], "elden-ring") }] }
        ]));
        let info = parse_post_json(&single, PAGE_URL, Some(1245620)).unwrap();
        assert_eq!(info.links, vec![vec![VIKING[0].to_string()]]);

        let mismatch = post_json(json!([
            { "name": "gofile.io", "links": [{ "url": wrapper("https://gofile.io/d/abc", "elden-ring") }] }
        ]));
        assert!(
            parse_post_json(&mismatch, PAGE_URL, Some(17470))
                .unwrap()
                .links
                .is_empty()
        );
        let no_mirrors = post_json(json!([]));
        let info = parse_post_json(&no_mirrors, "https://gamebounty.st/boxroom", Some(4335460));
        // appid in post is 1245620, so mismatch with 4335460 returns empty
        assert!(info.unwrap().links.is_empty());

        assert!(parse_post_json("<html>", PAGE_URL, None).is_err());
        assert!(parse_post_json(&json!({ "data": {} }).to_string(), PAGE_URL, None).is_err());
        assert!(
            parse_post_json(
                &json!({ "data": { "container": { "data": { "mirrors": "all" } } } }).to_string(),
                PAGE_URL,
                None
            )
            .is_err()
        );
        assert!(parse_post_json(&post_json(json!([{}])), PAGE_URL, None).is_err());
    }

    #[test]
    fn hit_urls_must_be_provider_game_pages() {
        assert_eq!(read_hit_slug(PAGE_URL).unwrap(), "elden-ring");
        assert!(read_hit_slug("https://gamebounty.st.evil.test/elden-ring").is_err());
        assert!(read_hit_slug("https://gamebounty.st/").is_err());
        assert!(read_hit_slug("https://gamebounty.st/bad_slug").is_err());
    }

    #[test]
    fn search_flow_fetches_search_then_post() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let search = search_json();
        let viking_links: Vec<Value> = VIKING
            .iter()
            .map(|url| json!({ "url": wrapper(url, "elden-ring") }))
            .collect();
        let post = post_json(json!([
            { "name": "vikingfile.com", "links": viking_links }
        ]));
        let tools = Tools::new(
            Arc::new(move |url: &str| {
                recorded.lock().unwrap().push(url.to_string());
                if url.contains("/api/v1/search") {
                    Ok(search.clone())
                } else if url == "https://gamebounty.st/api/v1/posts/elden-ring" {
                    Ok(post.clone())
                } else {
                    Err(format!("unexpected URL {url}"))
                }
            }),
            Arc::new(UnusedBrowser),
        );
        let entries = GAMEBOUNTY.search(&game(), &tools).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "ELDEN RING");
        assert_eq!(entries[0].size.as_deref(), Some("67.5 GB"));
        assert_eq!(entries[0].build.as_deref(), Some("25827938"));
        assert_eq!(entries[0].uploaded.as_deref(), Some("2026-08-08T17:33:49.576Z"));
        assert_eq!(
            entries[0].links,
            vec![VIKING.iter().map(|url| url.to_string()).collect::<Vec<_>>()]
        );
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].starts_with("https://gamebounty.st/api/v1/search?"));
        assert!(calls[0].contains("q=ELDEN+RING"));
        assert!(calls[0].contains("sort=relevance"));
        assert_eq!(calls[1], "https://gamebounty.st/api/v1/posts/elden-ring");
    }

    #[test]
    fn search_flow_drops_posts_without_links_and_keeps_errors() {
        struct NoBrowser;
        impl Browser for NoBrowser {
            fn load(&self, _: &str, _: &[&str]) -> Result<(), String> {
                Err("unused".into())
            }
            fn eval(&self, _: &str) -> Result<String, String> {
                Err("unused".into())
            }
            fn close(&self) {}
            fn close_when_idle(&self, _: Duration) {}
        }
        let search = search_json();
        let tools = Tools::new(
            Arc::new(move |url: &str| {
                if url.contains("/api/v1/search") {
                    Ok(search.clone())
                } else {
                    Ok(post_json(json!([])))
                }
            }),
            Arc::new(NoBrowser),
        );
        assert!(GAMEBOUNTY.search(&game(), &tools).unwrap().is_empty());

        let tools = Tools::new(
            Arc::new(|_: &str| Err("HTTP 403 for api".into())),
            Arc::new(NoBrowser),
        );
        let error = GAMEBOUNTY.search(&game(), &tools).unwrap_err();
        assert!(error.contains("403"), "{error}");
    }

    #[test]
    fn search_skips_a_broken_post_when_another_one_works() {
        let search = json!({
            "success": true,
            "data": { "results": [
                { "title": "ELDEN RING", "slug": "elden-ring", "appid": "1245620" },
                { "title": "ELDEN RING", "slug": "elden-ring-2", "appid": "1245620" }
            ]}
        })
        .to_string();
        let post = post_json(json!([
            {
                "name": "vikingfile.com",
                "links": [{ "url": wrapper(VIKING[0], "elden-ring") }]
            }
        ]));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let tools = Tools::new(
            Arc::new(move |url: &str| {
                seen.lock().unwrap().push(url.to_string());
                if url.contains("/api/v1/search") {
                    Ok(search.clone())
                } else if url.ends_with("/elden-ring") {
                    Ok(post.clone())
                } else {
                    Err("HTTP 502 for post".into())
                }
            }),
            Arc::new(UnusedBrowser),
        );
        let entries = GAMEBOUNTY.search(&game(), &tools).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].links, vec![vec![VIKING[0].to_string()]]);
        assert_eq!(calls.lock().unwrap().len(), 3);
    }
}
