//! SteamGG: a WordPress site searched through its REST API, with the RSS
//! feed as the fallback search and the post page parsed for its hoster
//! buttons.

use std::collections::HashSet;
use std::sync::LazyLock;

use dom_query::Document;
use regex::Regex;
use serde_json::Value;
use url::Url;

use crate::browser;
use crate::feed;
use crate::html;
use crate::sources::{Entry, Game, Source, Tools};
use crate::titles;

const HOST: &str = "steamgg.net";
const BASE_URL: &str = "https://steamgg.net";
const SEARCH_PAGE_SIZE: usize = 100;

static FREE_DOWNLOAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s*free download\b.*$").expect("free download suffix"));

const HOSTS: [&[&str]; 8] = [
    &["gofile.io"],
    &["datanodes.to"],
    &["akirabox.to", "akirabox.com"],
    &["pixeldrain.com"],
    &["vikingfile.com", "vik1ngfile.site", "vik1ngf1le.online"],
    &["rootz.so"],
    &["filekeeper.net"],
    &["buzzheavier.com", "bzzhr.to", "bzzhr.co"],
];

struct Hit {
    title: String,
    url: String,
    build: Option<String>,
}

#[derive(Debug, Default)]
struct GameInfo {
    links: Vec<String>,
    updated: Option<String>,
}

pub struct SteamGG;

pub static STEAMGG: SteamGG = SteamGG;

impl Source for SteamGG {
    fn name(&self) -> &'static str {
        "SteamGG"
    }

    fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
        let expected_app_id = if game.shop == "steam" {
            game.object_id.parse::<u64>().ok()
        } else {
            None
        };
        let hits = search_hits(tools, &game.title)?;
        let mut entries = Vec::new();
        let mut first_error: Option<String> = None;
        for hit in hits {
            let page = match tools.get(&hit.url) {
                Ok(page) => page,
                Err(error) => {
                    log::warn!("[SteamGG] Skipping {}: {error}", hit.url);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let info = match parse_game(&page, &hit.url, expected_app_id) {
                Ok(info) => info,
                Err(error) => {
                    log::warn!("[SteamGG] Skipping {}: {error}", hit.url);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            if info.links.is_empty() {
                continue;
            }
            entries.push(Entry {
                title: hit.title,
                links: info.links.into_iter().map(|url| vec![url]).collect(),
                size: None,
                uploaded: info.updated,
                build: hit.build,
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

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_title(value: &str) -> String {
    FREE_DOWNLOAD.replace(value, "").trim().to_string()
}

fn supported_host(host: &str) -> bool {
    HOSTS.iter().any(|hosts| browser::host_allowed(host, hosts))
}

fn non_game_button(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["update", "language", "patch"].iter().any(|word| {
        lower.strip_prefix(word).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_')
        })
    })
}

fn search_url(title: &str) -> String {
    let mut url =
        Url::parse(&format!("{BASE_URL}/wp-json/wp/v2/posts")).expect("SteamGG API URL");
    url.query_pairs_mut()
        .append_pair("per_page", &SEARCH_PAGE_SIZE.to_string())
        .append_pair("page", "1")
        .append_pair("orderby", "relevance")
        .append_pair("search", &titles::search_query(title))
        .append_pair("_fields", "id,link,title");
    url.to_string()
}

fn feed_url(title: &str) -> String {
    let mut url = Url::parse(&format!("{BASE_URL}/feed/rss/")).expect("SteamGG feed URL");
    url.query_pairs_mut()
        .append_pair("s", &titles::search_query(title));
    url.to_string()
}

fn to_hit(title: &str, url: &str, requested_title: &str) -> Option<Hit> {
    let match_title = clean_title(title);
    if !titles::confident(requested_title, &match_title) {
        return None;
    }
    Some(Hit {
        title: title.to_string(),
        url: url.to_string(),
        build: html::extract_build(title),
    })
}

fn read_post(value: &Value) -> Option<(String, String)> {
    let link = value.get("link")?.as_str()?;
    let rendered = value.get("title")?.get("rendered")?.as_str()?;
    let url = html::absolute_url(link, BASE_URL)?;
    let parsed = browser::parse_http(&url)?;
    if !browser::host_allowed(parsed.host_str().unwrap_or_default(), &[HOST]) {
        return None;
    }
    let title = html::decode_text(rendered)?;
    if title.is_empty() {
        return None;
    }
    Some((title, parsed.to_string()))
}

fn parse_search_json(json: &str, requested_title: &str) -> Result<Vec<Hit>, String> {
    let value: Value = serde_json::from_str(json)
        .map_err(|_| "SteamGG search returned invalid JSON.".to_string())?;
    let Value::Array(items) = value else {
        return Err("SteamGG search response is not a list.".into());
    };
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let mut parsed = 0usize;
    for item in &items {
        let Some((title, url)) = read_post(item) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        parsed += 1;
        if let Some(hit) = to_hit(&title, &url, requested_title) {
            hits.push(hit);
        }
    }
    if parsed == 0 && !items.is_empty() {
        return Err("SteamGG search results could not be read.".into());
    }
    Ok(hits)
}

fn search_rest(tools: &Tools, title: &str) -> Result<Vec<Hit>, String> {
    let body = tools.get(&search_url(title))?;
    parse_search_json(&body, title)
}

fn search_feed(tools: &Tools, title: &str) -> Result<Vec<Hit>, String> {
    let url = feed_url(title);
    let body = tools.get(&url)?;
    let entries = feed::parse(&body, &url)?;
    let mut hits = Vec::new();
    for entry in entries {
        let Some(parsed) = browser::parse_http(&entry.url) else {
            continue;
        };
        if !browser::host_allowed(parsed.host_str().unwrap_or_default(), &[HOST]) {
            continue;
        }
        if let Some(hit) = to_hit(&entry.title, parsed.as_str(), title) {
            hits.push(hit);
        }
    }
    Ok(hits)
}

fn search_hits(tools: &Tools, title: &str) -> Result<Vec<Hit>, String> {
    let rest_error = match search_rest(tools, title) {
        Ok(hits) => return Ok(hits),
        Err(error) => error,
    };
    if rest_error == "stopped" {
        return Err(rest_error);
    }
    match search_feed(tools, title) {
        Ok(hits) => Ok(hits),
        Err(error) if error == "stopped" => Err(error),
        Err(error) => {
            log::warn!("[Hydrant] SteamGG feed fallback failed: {error}");
            Err(rest_error)
        }
    }
}

fn parse_game(
    html_text: &str,
    page_url: &str,
    expected_app_id: Option<u64>,
) -> Result<GameInfo, String> {
    let document = Document::from(html_text);
    let Some(root) = document.try_select("div.blog-post") else {
        return Err("SteamGG post body is missing.".into());
    };
    let root = root.first();
    let mut page_app_ids = Vec::new();
    for anchor in root
        .select("a[href*='store.steampowered.com/app/']")
        .iter()
    {
        if let Some(href) = anchor.attr("href") {
            let href = href.to_string();
            if let Some(id) = titles::steam_app_id(&href) {
                page_app_ids.push(id);
            }
        }
    }
    if let Some(expected) = expected_app_id
        && !page_app_ids.is_empty()
        && !page_app_ids.contains(&expected)
    {
        return Ok(GameInfo::default());
    }
    let buttons = root.select("a.vc_btn3-color-success");
    if buttons.length() == 0 {
        return Err("SteamGG download buttons are missing.".into());
    }
    let mut links = Vec::new();
    for button in buttons.iter() {
        if non_game_button(&collapse(&button.text())) {
            continue;
        }
        let Some(href) = button.attr("href").map(|href| href.trim().to_string()) else {
            continue;
        };
        let Some(url) = html::absolute_url(&href, page_url) else {
            continue;
        };
        let Some(parsed) = browser::parse_http(&url) else {
            continue;
        };
        if !supported_host(parsed.host_str().unwrap_or_default()) {
            continue;
        }
        links.push(url);
    }
    Ok(GameInfo {
        links,
        updated: html::page_updated(&document),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::browser::Browser;
    use std::time::Duration;

    const GAME_HTML: &str = r#"<!doctype html>
<html><head><title>Elden Ring - SteamGG</title>
<meta property="article:modified_time" content="2026-12-14T08:00:00+00:00"></head>
<body><div class="col-lg-8 main-content"><div class="blog-post">
  <div class="blog-content">
    <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://gofile.io/d/2Vv1FdiG">GoFile</a>
    <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://datanodes.to/8klfc4vk981c">Datanode</a>
    <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://akirabox.com/7d5GLZPej3xR/file">Akira</a>
    <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://filekeeper.net/ootrrmoqg8hn/ELDEN_RING.zip">FileK</a>
    <p><a href="https://store.steampowered.com/app/1245620/ELDEN_RING/">Steam Store</a></p>
  </div>
</div><aside class="sidebar"><a class="vc_btn3-color-success" href="https://example.test/not-the-post">Sidebar</a></aside></div>
</body></html>"#;

    const GAME_UPDATE_HTML: &str = r#"<!doctype html>
<html><head><title>Cyberpunk - SteamGG</title></head>
<body><div class="blog-post"><div class="blog-content">
  <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://datanodes.to/n6wur3vcf474">UPDATE</a>
  <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://gofile.io/d/F33MYTWf">GoFile</a>
  <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://datanodes.to/pgcrvmx2tyw2">Datanode</a>
  <a class="vc_general vc_btn3 vc_btn3-color-success" href="https://filekeeper.net/dzc5uol8s2pb/Cyberpunk.zip">FileK</a>
  <a href="https://store.steampowered.com/app/1091500/Cyberpunk_2077/">Steam Store</a>
</div></div></body></html>"#;

    const MISSING_BUTTONS: &str = r#"<html><body><div class="blog-post">
      <div class="blog-content"><p>About the game.</p></div>
    </div></body></html>"#;

    const DRIFT: &str = r#"<html><body><div class="blog-content-title"><h2>Page not found</h2></div></body></html>"#;

    const FEED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>ELDEN RING - SteamGG</title>
<item><title>Elden Ring Deluxe Edition Free Download [Tarnished Pack/All DLCs/Build-23850278]</title>
<link>https://steamgg.net/elden-ring-deluxe-edition-download/</link></item>
<item><title>ELDEN RING NIGHTREIGN Free Download [v1.03.03+All DLCs+Online]</title>
<link>https://steamgg.net/elden-ring-online/</link></item>
</channel></rss>"#;

    const GAME_URL: &str = "https://steamgg.net/elden-ring-deluxe-edition-download/";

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

    fn make_tools(
        get: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static,
    ) -> Tools {
        Tools::new(Arc::new(get), Arc::new(UnusedBrowser))
    }

    fn game() -> Game {
        Game {
            shop: "steam".into(),
            object_id: "1245620".into(),
            title: "ELDEN RING".into(),
        }
    }

    fn search_json() -> String {
        json!([
            {
                "id": 4015,
                "link": GAME_URL,
                "title": { "rendered": "Elden Ring Deluxe Edition Free Download [Tarnished Pack/All DLCs/Build-23850278]" }
            },
            {
                "id": 72456,
                "link": "https://steamgg.net/elden-ring-online/",
                "title": { "rendered": "ELDEN RING NIGHTREIGN Free Download [v1.03.03+All DLCs+Online]" }
            },
            {
                "id": 81226,
                "link": "https://steamgg.net/dead-space-remake-free-download/",
                "title": { "rendered": "Dead Space Remake Free Download [v1.1.14.17871/CRACKFIX+1 DLC]" }
            },
            {
                "id": 2596,
                "link": "https://steamgg.net/marvels-spider-man-remastered-free-download-v12/",
                "title": { "rendered": "Marvel&#8217;s Spider Man Remastered Free Download [Build-23986256]" }
            },
            {
                "id": 2602,
                "link": "https://steamgg.net/dead-space-free-download-v1/",
                "title": { "rendered": "Dead Space Free Download" }
            }
        ])
        .to_string()
    }

    #[test]
    fn matches_titles_builds_and_rejects_sequels() {
        let json = search_json();
        let hits = parse_search_json(&json, "ELDEN RING").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, GAME_URL);
        assert_eq!(hits[0].build.as_deref(), Some("23850278"));

        let dead_space = parse_search_json(&json, "Dead Space (2023)").unwrap();
        assert_eq!(
            dead_space.iter().map(|hit| hit.url.as_str()).collect::<Vec<_>>(),
            [
                "https://steamgg.net/dead-space-remake-free-download/",
                "https://steamgg.net/dead-space-free-download-v1/",
            ]
        );
        assert_eq!(dead_space[0].build.as_deref(), Some("v1.1.14.17871"));

        let spider = parse_search_json(&json, "Marvel's Spider-Man Remastered").unwrap();
        assert_eq!(spider.len(), 1);
        assert_eq!(
            spider[0].title,
            "Marvel’s Spider Man Remastered Free Download [Build-23986256]"
        );
        assert_eq!(spider[0].build.as_deref(), Some("23986256"));
    }

    #[test]
    fn search_json_edge_cases() {
        assert!(parse_search_json("[]", "ELDEN RING").unwrap().is_empty());
        assert!(parse_search_json("<html>", "ELDEN RING").is_err());
        assert!(parse_search_json("{\"code\":\"rest_no_route\"}", "ELDEN RING").is_err());
        assert!(parse_search_json(
            &json!([{ "link": "https://steamgg.net/game/" }]).to_string(),
            "ELDEN RING"
        )
        .is_err());
        let mixed = json!([
            {
                "link": "https://steamgg.net.evil.test/elden-ring-deluxe-edition-download/",
                "title": { "rendered": "Elden Ring Deluxe Edition Free Download" }
            },
            {
                "link": GAME_URL,
                "title": { "rendered": "Elden Ring Deluxe Edition Free Download" }
            }
        ])
        .to_string();
        assert_eq!(
            parse_search_json(&mixed, "ELDEN RING")
                .unwrap()
                .iter()
                .map(|hit| hit.url.as_str())
                .collect::<Vec<_>>(),
            [GAME_URL]
        );
    }

    #[test]
    fn reads_only_supported_primary_buttons_and_skips_updates() {
        let info = parse_game(GAME_HTML, GAME_URL, Some(1245620)).unwrap();
        assert_eq!(
            info.links,
            vec![
                "https://gofile.io/d/2Vv1FdiG".to_string(),
                "https://datanodes.to/8klfc4vk981c".to_string(),
                "https://akirabox.com/7d5GLZPej3xR/file".to_string(),
                "https://filekeeper.net/ootrrmoqg8hn/ELDEN_RING.zip".to_string(),
            ]
        );
        assert_eq!(
            info.updated.as_deref(),
            Some("2026-12-14T08:00:00+00:00")
        );
        let update = parse_game(
            GAME_UPDATE_HTML,
            "https://steamgg.net/cyberpunk/",
            Some(1091500),
        )
        .unwrap();
        assert_eq!(
            update.links,
            vec![
                "https://gofile.io/d/F33MYTWf".to_string(),
                "https://datanodes.to/pgcrvmx2tyw2".to_string(),
                "https://filekeeper.net/dzc5uol8s2pb/Cyberpunk.zip".to_string(),
            ]
        );
        let mismatch = parse_game(GAME_HTML, GAME_URL, Some(17470)).unwrap();
        assert!(mismatch.links.is_empty());
    }

    #[test]
    fn missing_post_body_or_buttons_are_parse_errors() {
        assert!(parse_game(DRIFT, GAME_URL, None).unwrap_err().contains("post body"));
        assert!(parse_game(MISSING_BUTTONS, GAME_URL, None)
            .unwrap_err()
            .contains("buttons"));
    }

    #[test]
    fn rest_search_scrapes_matching_game_page() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let json = search_json();
        let tools = make_tools(move |url: &str| {
            recorded.lock().unwrap().push(url.to_string());
            if url.contains("/wp-json/") {
                Ok(json.clone())
            } else if url == GAME_URL {
                Ok(GAME_HTML.into())
            } else {
                Err(format!("unexpected URL {url}"))
            }
        });
        let entries = STEAMGG.search(&game(), &tools).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Elden Ring Deluxe Edition Free Download [Tarnished Pack/All DLCs/Build-23850278]");
        assert_eq!(entries[0].links.len(), 4);
        assert_eq!(entries[0].build.as_deref(), Some("23850278"));
        assert_eq!(entries[0].uploaded.as_deref(), Some("2026-12-14T08:00:00+00:00"));
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].starts_with("https://steamgg.net/wp-json/wp/v2/posts?"));
        assert!(calls[0].contains("orderby=relevance"));
        assert!(calls[0].contains("search=elden+ring"));
        assert_eq!(calls[1], GAME_URL);
    }

    #[test]
    fn falls_back_to_rss_when_rest_fails() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let tools = make_tools(move |url: &str| {
            recorded.lock().unwrap().push(url.to_string());
            if url.contains("/wp-json/") {
                Err("HTTP 403 for api".into())
            } else if url.contains("/feed/rss/") {
                Ok(FEED.into())
            } else if url == GAME_URL {
                Ok(GAME_HTML.into())
            } else {
                Err(format!("unexpected URL {url}"))
            }
        });
        let entries = STEAMGG.search(&game(), &tools).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].build.as_deref(), Some("23850278"));
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[1].starts_with("https://steamgg.net/feed/rss/?s=elden+ring"));
        assert_eq!(calls[2], GAME_URL);
    }

    #[test]
    fn empty_rest_answer_returns_early_without_feed_or_pages() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let tools = make_tools(move |url: &str| {
            recorded.lock().unwrap().push(url.to_string());
            Ok("[]".into())
        });
        assert!(STEAMGG.search(&game(), &tools).unwrap().is_empty());
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn keeps_the_rest_error_when_feed_fallback_fails() {
        let tools = make_tools(|url: &str| {
            if url.contains("/wp-json/") {
                Err("HTTP 403 for api".into())
            } else {
                Err("HTTP 404 for feed".into())
            }
        });
        let error = STEAMGG.search(&game(), &tools).unwrap_err();
        assert!(error.contains("403"), "{error}");
    }

    #[test]
    fn skips_off_host_feed_entries() {
        let off_host = FEED.replace(GAME_URL, "https://steamgg.net.evil.test/game/");
        let tools = make_tools(move |url: &str| {
            if url.contains("/wp-json/") {
                Err("HTTP 403 for api".into())
            } else if url.contains("/feed/rss/") {
                Ok(off_host.clone())
            } else {
                Err(format!("unexpected URL {url}"))
            }
        });
        assert!(STEAMGG.search(&game(), &tools).unwrap().is_empty());
    }

    #[test]
    fn search_skips_a_broken_page_when_another_one_works() {
        let json = json!([
            {
                "id": 1,
                "link": GAME_URL,
                "title": { "rendered": "Elden Ring Deluxe Edition Free Download" }
            },
            {
                "id": 2,
                "link": "https://steamgg.net/broken/",
                "title": { "rendered": "Elden Ring Deluxe Edition Free Download" }
            }
        ])
        .to_string();
        let tools = make_tools(move |url: &str| {
            if url.contains("/wp-json/") {
                Ok(json.clone())
            } else if url == GAME_URL {
                Ok(GAME_HTML.into())
            } else {
                Err("HTTP 502 for page".into())
            }
        });
        let entries = STEAMGG.search(&game(), &tools).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Elden Ring Deluxe Edition Free Download");
    }

    #[test]
    fn searches_the_last_of_us_without_trademark_symbols() {
        let wanted = "The Last of Us™ Part I";
        assert!(search_url(wanted).contains("search=last+us+part+i"));
        assert!(feed_url(wanted).ends_with("?s=last+us+part+i"));
        assert!(to_hit(
            "The Last of Us Part I Free Download [v1.1.5.0/Build-18995818]",
            "https://steamgg.net/the-last-of-us-part-i/",
            wanted
        )
        .is_some());
        assert!(to_hit(
            "The Last of Us Part II Remastered Free Download [v1.6/Build-19297819]",
            "https://steamgg.net/the-last-of-us-part-ii-remastered/",
            wanted
        )
        .is_none());
    }
}
