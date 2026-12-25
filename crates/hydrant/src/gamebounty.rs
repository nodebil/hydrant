//! GameBounty: its search and post JSON API. Mirror links come wrapped in
//! the site's own /api/dl/<slug>/<base64> path, one mirror per hoster with
//! its parts in order.

use std::collections::HashSet;

use base64::Engine as _;
use serde_json::Value;
use url::Url;

use crate::browser;
use crate::hosts;
use crate::html;
use crate::json;
use crate::sources::{self, Entry, Game, Source, Tools, read_each};
use crate::titles;

const HOST: &str = "gamebounty.st";
const BASE_URL: &str = "https://gamebounty.st";
const SEARCH_PAGE_SIZE: usize = 100;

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
    slug: String,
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

    fn host(&self) -> &'static str {
        HOST
    }

    fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
        let app_id = game.steam_app_id();
        let body = tools.get(&search_url(&game.title))?;
        let hits = parse_search_json(&body, &game.title, app_id)?;
        read_each(
            self.name(),
            hits,
            |hit| &hit.slug,
            |hit| {
                let body = tools.get(&post_url(&hit.slug))?;
                let info = parse_post_json(&body, &page_url(&hit.slug), app_id)?;
                Ok(Entry {
                    title: hit.title.clone(),
                    links: info.links,
                    size: hit.size.clone().or(info.size),
                    uploaded: hit.updated.clone().or(info.updated),
                    build: hit.build.clone().or(info.build),
                    ..Entry::default()
                })
            },
        )
    }
}

fn search_url(title: &str) -> String {
    let mut url =
        Url::parse(&format!("{BASE_URL}/api/v1/search")).expect("GameBounty search URL");
    url.query_pairs_mut()
        .append_pair("q", &titles::without_marks(title))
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
    let title = json::text(value.get("title"))?;
    let slug = json::slug(value.get("slug"))?;
    let size = json::text(value.get("size_human")).and_then(|size| html::extract_size(&size));
    let updated =
        json::text(value.get("updated_at")).or_else(|| json::text(value.get("created_at")));
    Some(SearchResult {
        title,
        slug,
        app_id: json::id(value.get("appid")),
        version: json::text(value.get("version")),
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
            slug: result.slug,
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
    let raw = json::text(Some(value))?;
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

fn order_mirror_urls(mut urls: Vec<String>) -> Vec<String> {
    let part = |url: &String| sources::part_file(url).map(|(_, part)| part);
    if urls.iter().all(|url| part(url).is_some()) {
        urls.sort_by_key(part);
    }
    urls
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
    let app_id = json::id(post.get("appid"));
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
    let size = json::text(container.get("sizeHuman")).and_then(|size| html::extract_size(&size));
    let build = json::text(post.get("version")).and_then(|version| html::extract_build(&version));
    let updated = json::text(post.get("updated_at")).or_else(|| json::text(post.get("created_at")));
    let mut links = Vec::new();
    let mut readable = 0usize;
    for mirror in mirrors {
        let Some(mirror) = mirror.as_object() else {
            continue;
        };
        let name = json::text(mirror.get("name"));
        let mirror_links = mirror.get("links").and_then(Value::as_array);
        let (Some(name), Some(mirror_links)) = (name, mirror_links) else {
            continue;
        };
        readable += 1;
        let Some(hoster_hosts) = hosts::find(&name) else {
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
        links.push(order_mirror_urls(urls));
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

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;

    use super::*;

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
        assert_eq!(hits[0].slug, "elden-ring");
        assert_eq!(hits[0].build.as_deref(), Some("25827938"));
        assert_eq!(hits[0].size.as_deref(), Some("67.5 GB"));
        assert_eq!(hits[0].updated.as_deref(), Some("2026-08-08T17:33:49.576Z"));

        let dead_space =
            parse_search_json(&json, "Dead Space (2023)", Some(1693980)).unwrap();
        assert_eq!(
            dead_space
                .iter()
                .map(|hit| hit.slug.as_str())
                .collect::<Vec<_>>(),
            ["dead-space"]
        );
        assert_eq!(dead_space[0].build.as_deref(), Some("10602756"));

        let spider = parse_search_json(
            &json,
            "Marvel's Spider-Man Remastered",
            Some(1817070),
        )
        .unwrap();
        assert_eq!(spider.len(), 1);
        assert_eq!(spider[0].slug, "marvel-s-spider-man-remastered");
        assert_eq!(spider[0].size.as_deref(), Some("69.4 GB"));

        let edition = parse_search_json(
            &json,
            "Elden Ring Shadow of the Erdtree Edition",
            Some(1245620),
        )
        .unwrap();
        assert_eq!(
            edition
                .iter()
                .map(|hit| hit.slug.as_str())
                .collect::<Vec<_>>(),
            ["elden-ring"]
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
}
