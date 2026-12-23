//! SteamRip: a WordPress site whose posts carry the download links. The WP
//! REST API answers in JSON first; when it is blocked or changes shape, the
//! hidden browser reads the search and game pages instead.

use std::collections::HashSet;
use std::fmt;
use std::sync::LazyLock;

use dom_query::{Document, NodeRef};
use regex::Regex;
use serde_json::Value;
use url::Url;

use crate::browser::{self, Session};
use crate::html;
use crate::sources::{Entry, Game, Source, Tools};
use crate::titles;

const HOST: &str = "steamrip.com";
const BASE_URL: &str = "https://steamrip.com";
const PAGE_ATTEMPTS: usize = 2;
const API_PAGE_SIZE: usize = 20;
const API_MATCH_LIMIT: usize = 10;
const API_FIELDS: &str = "id,link,title,content,acf,modified_gmt,modified";

static BLOCKED_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)just a moment|checking your browser|verify you are human|attention required|you have been blocked|403 forbidden|error code: 10\d\d|too many requests")
        .expect("blocked page pattern")
});
static FREE_DOWNLOAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s*free download\b.*$").expect("free download suffix"));
static STEAMRIP_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s*[-–—|:]\s*steamrip\s*$").expect("SteamRIP suffix"));
static PART_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.*?)\.part(\d+)\.(rar|zip|7z)$").expect("part file pattern")
});

struct Hoster {
    id: &'static str,
    hosts: &'static [&'static str],
}

const HOSTERS: [Hoster; 4] = [
    Hoster {
        id: "gofile",
        hosts: &["gofile.io"],
    },
    Hoster {
        id: "buzzheavier",
        hosts: &["buzzheavier.com", "bzzhr.to", "bzzhr.co"],
    },
    Hoster {
        id: "fileditch",
        hosts: &[
            "fileditchfiles.st",
            "itsfileditchfiles.st",
            "fileditchfiles.me",
            "fileditch.com",
        ],
    },
    Hoster {
        id: "megadb",
        hosts: &["megadb.net"],
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum PageError {
    Blocked,
    Parse(&'static str),
    Other(String),
}

impl PageError {
    fn retryable(&self, html: &str) -> bool {
        match self {
            PageError::Parse(_) => true,
            // Empty pages recover on a new page; challenge and WAF pages do
            // not.
            PageError::Blocked => !blocked_text(html),
            PageError::Other(_) => false,
        }
    }
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PageError::Blocked => f.write_str("SteamRip returned an empty or blocked page."),
            PageError::Parse(message) => f.write_str(message),
            PageError::Other(message) => f.write_str(message),
        }
    }
}

#[derive(Debug, Default)]
struct GameInfo {
    size: Option<String>,
    build: Option<String>,
    updated: Option<String>,
    links: Vec<Vec<String>>,
}

#[derive(Debug)]
struct Hit {
    title: String,
    url: String,
    build: Option<String>,
    size: Option<String>,
}

#[derive(Debug)]
struct ApiPost {
    id: Option<u64>,
    link: String,
    title: String,
    content: Option<String>,
    steam_app_id: Option<u64>,
    updated: Option<String>,
}

/// SteamRip, the first Hydrant source.
pub struct SteamRip;

pub static STEAMRIP: SteamRip = SteamRip;

impl Source for SteamRip {
    fn name(&self) -> &'static str {
        "SteamRip"
    }

    fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
        let expected_app_id = if game.shop == "steam" {
            game.object_id.parse::<u64>().ok()
        } else {
            None
        };
        match search_api(tools, game, expected_app_id) {
            Ok(entries) => return Ok(entries),
            Err(error) if error == "stopped" => return Err(error),
            Err(error) => log::warn!("[Hydrant] SteamRip API failed: {error}"),
        }
        let page_url = search_page_url(&game.title);
        let hits = read_parsed_page(tools, &page_url, "search", |html| {
            parse_search(html, &game.title, &page_url)
        })
        .map_err(|error| error.to_string())?;
        let mut entries = Vec::new();
        let mut first_error: Option<String> = None;
        for hit in hits {
            let info = match read_parsed_page(tools, &hit.url, "scrape", |html| {
                parse_game(html, &hit.url, expected_app_id)
            }) {
                Ok(info) => info,
                Err(error) => {
                    log::warn!("[Hydrant] SteamRip skipping {}: {error}", hit.url);
                    first_error.get_or_insert_with(|| error.to_string());
                    continue;
                }
            };
            if info.links.is_empty() {
                continue;
            }
            entries.push(Entry {
                title: hit.title,
                links: info.links,
                size: info.size.or(hit.size),
                uploaded: info.updated,
                build: hit.build.or(info.build),
                ..Entry::default()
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

fn clean_text(text: &str) -> Option<String> {
    let text = collapse(text);
    (!text.is_empty()).then_some(text)
}

fn blocked_text(text: &str) -> bool {
    BLOCKED_TEXT.is_match(text)
}

fn readable(document: &Document) -> Result<(), PageError> {
    let title = clean_text(&document.select("title").text()).unwrap_or_default();
    let body = clean_text(&document.select("body").text());
    if body.is_none() || blocked_text(&format!("{title}\n{}", body.unwrap_or_default())) {
        return Err(PageError::Blocked);
    }
    Ok(())
}

fn clean_title(value: &str) -> String {
    let value = STEAMRIP_SUFFIX.replace(value, "");
    let value = FREE_DOWNLOAD.replace(&value, "");
    value.trim().to_string()
}

fn find_hoster(host: &str) -> Option<&'static Hoster> {
    HOSTERS
        .iter()
        .find(|hoster| browser::host_allowed(host, hoster.hosts))
}

fn is_heading(name: &str) -> bool {
    name.len() == 2
        && name.starts_with('h')
        && matches!(name.as_bytes()[1], b'1'..=b'6')
}

fn parse_search(html: &str, requested_title: &str, page_url: &str) -> Result<Vec<Hit>, PageError> {
    let document = Document::from(html);
    readable(&document)?;
    let cards = document.select("div.slide");
    if cards.length() == 0 {
        let title = clean_text(&document.select("h1.page-title").text()).unwrap_or_default();
        if title.to_lowercase().contains("nothing found") {
            return Ok(Vec::new());
        }
        return Err(PageError::Parse("SteamRip search results markup changed."));
    }
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let mut parsed = 0usize;
    for card in cards.iter() {
        let href = card
            .select("a.all-over-thumb-link")
            .first()
            .attr("href")
            .map(|value| value.trim().to_string());
        let card_title = clean_text(&card.select("h2.thumb-title a").first().text())
            .or_else(|| clean_text(&card.select("a.all-over-thumb-link").first().text()));
        let url = href.as_deref().and_then(|href| {
            let url = html::absolute_url(href, page_url)?;
            let parsed = browser::parse_http(&url)?;
            browser::host_allowed(parsed.host_str().unwrap_or_default(), &[HOST]).then_some(url)
        });
        let (Some(title), Some(url)) = (card_title, url) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        parsed += 1;
        let match_title = clean_title(&title);
        if !titles::confident(requested_title, &match_title) {
            continue;
        }
        let build = clean_text(&card.select("span.tagmetafield").first().text())
            .and_then(|text| html::extract_build(&text));
        let size = clean_text(&card.select("span.game-meta-line").first().text())
            .and_then(|text| html::extract_size(&text));
        hits.push(Hit {
            title,
            url,
            build,
            size,
        });
    }
    if parsed == 0 {
        return Err(PageError::Parse("SteamRip search result cards could not be read."));
    }
    Ok(hits)
}

fn find_info_list(document: &Document) -> Option<NodeRef<'_>> {
    for heading in document.select("h1, h2, h3, h4, h5, h6").iter() {
        if collapse(&heading.text()).to_uppercase() == "GAME INFO" {
            return heading
                .nodes()
                .first()
                .and_then(|node| node.next_element_sibling());
        }
    }
    None
}

fn starts_with_word(text: &str, word: &str) -> bool {
    text.strip_prefix(word)
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
}

fn read_info_list(info_list: &NodeRef) -> (Option<String>, Option<String>) {
    let mut size = None;
    let mut build = None;
    for item in info_list.descendants() {
        if !item.is_element() || !item.has_name("li") {
            continue;
        }
        let Some(text) = clean_text(&item.text()) else {
            continue;
        };
        let lower = text.to_ascii_lowercase();
        if starts_with_word(&lower, "game size") {
            size = html::extract_size(&text);
        } else if starts_with_word(&lower, "version") {
            build = html::extract_build(&text);
        }
    }
    (size, build)
}

fn read_hoster_links(info_list: &NodeRef, page_url: &str) -> Vec<(&'static Hoster, String)> {
    let mut links = Vec::new();
    let mut sibling = info_list.next_element_sibling();
    while let Some(node) = sibling {
        let name = node
            .node_name()
            .map(|name| name.to_ascii_lowercase())
            .unwrap_or_default();
        if is_heading(&name) {
            break;
        }
        for anchor in node.descendants() {
            if !anchor.is_element() || !anchor.has_name("a") {
                continue;
            }
            let shortc = anchor.attr("class").is_some_and(|class| {
                class
                    .split_whitespace()
                    .any(|word| word == "shortc-button")
            });
            if !shortc {
                continue;
            }
            let Some(href) = anchor.attr("href").map(|href| href.trim().to_string()) else {
                continue;
            };
            let Some(url) = html::absolute_url(&href, page_url) else {
                continue;
            };
            let Some(parsed) = browser::parse_http(&url) else {
                continue;
            };
            let Some(hoster) = find_hoster(parsed.host_str().unwrap_or_default()) else {
                continue;
            };
            links.push((hoster, url));
        }
        sibling = node.next_element_sibling();
    }
    links
}

fn group_links(links: Vec<(&'static Hoster, String)>) -> Vec<Vec<String>> {
    let mut singles = Vec::new();
    let mut groups: Vec<(String, Vec<(u32, String)>)> = Vec::new();
    for (hoster, url) in links {
        let file_name = Url::parse(&url)
            .ok()
            .and_then(|parsed| {
                parsed
                    .path_segments()
                    .and_then(|mut parts| parts.next_back().map(str::to_string))
            })
            .unwrap_or_default();
        let Some(parts) = PART_FILE.captures(&file_name) else {
            singles.push(url);
            continue;
        };
        let key = format!(
            "{}:{}.{}",
            hoster.id,
            parts[1].to_lowercase(),
            parts[3].to_lowercase()
        );
        let part = parts[2].parse::<u32>().unwrap_or(0);
        match groups.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, group)) => group.push((part, url)),
            None => groups.push((key, vec![(part, url)])),
        }
    }
    let mut links: Vec<Vec<String>> = singles.into_iter().map(|url| vec![url]).collect();
    for (_, mut group) in groups {
        group.sort_by_key(|(part, _)| *part);
        links.push(group.into_iter().map(|(_, url)| url).collect());
    }
    links
}

fn read_game_info(
    document: &Document,
    page_url: &str,
    expected_app_id: Option<u64>,
    page_app_id: Option<u64>,
) -> Result<GameInfo, PageError> {
    if let (Some(expected), Some(page)) = (expected_app_id, page_app_id)
        && expected != page
    {
        return Ok(GameInfo::default());
    }
    let info_list =
        find_info_list(document).ok_or(PageError::Parse("SteamRip GAME INFO block is missing."))?;
    let (size, build) = read_info_list(&info_list);
    let size = size.ok_or(PageError::Parse("SteamRip game size is missing."))?;
    let raw_links = read_hoster_links(&info_list, page_url);
    if raw_links.is_empty() {
        return Err(PageError::Parse("SteamRip download links are missing."));
    }
    Ok(GameInfo {
        size: Some(size),
        build,
        updated: html::page_updated(document),
        links: group_links(raw_links),
    })
}

fn page_steam_app_id(document: &Document, in_article: bool) -> Option<u64> {
    let href = if in_article {
        match document.try_select("article#the-post") {
            Some(article) => article
                .first()
                .select("a[href*='steamdb.info/app/']")
                .first()
                .attr("href")
                .map(|href| href.to_string()),
            None => document
                .try_select("a[href*='steamdb.info/app/']")
                .and_then(|links| links.first().attr("href").map(|href| href.to_string())),
        }
    } else {
        document
            .try_select("a[href*='steamdb.info/app/']")
            .and_then(|links| links.first().attr("href").map(|href| href.to_string()))
    };
    href.as_deref().and_then(titles::steam_app_id)
}

fn parse_game(
    html: &str,
    page_url: &str,
    expected_app_id: Option<u64>,
) -> Result<GameInfo, PageError> {
    let document = Document::from(html);
    readable(&document)?;
    let title = clean_text(&document.select("h1.entry-title").text());
    if title.is_none() {
        return Ok(GameInfo::default());
    }
    let page_app_id = page_steam_app_id(&document, true);
    read_game_info(&document, page_url, expected_app_id, page_app_id)
}

fn parse_content(
    html: &str,
    page_url: &str,
    expected_app_id: Option<u64>,
    api_app_id: Option<u64>,
) -> Result<GameInfo, PageError> {
    let document = Document::from(html);
    let page_app_id = api_app_id.or_else(|| page_steam_app_id(&document, false));
    read_game_info(&document, page_url, expected_app_id, page_app_id)
}

fn search_page_url(title: &str) -> String {
    let mut url = Url::parse(BASE_URL).expect("SteamRip base URL");
    url.query_pairs_mut()
        .append_pair("s", &titles::search_query(title));
    url.to_string()
}

fn api_search_url(title: &str) -> String {
    let mut url = Url::parse(&format!("{BASE_URL}/wp-json/wp/v2/posts")).expect("SteamRip API URL");
    url.query_pairs_mut()
        .append_pair("per_page", &API_PAGE_SIZE.to_string())
        .append_pair("_fields", API_FIELDS)
        .append_pair("search", &titles::search_query(title))
        .append_pair("search_columns[]", "post_title");
    url.to_string()
}

fn api_full_text_url(title: &str) -> String {
    let mut url = Url::parse(&format!("{BASE_URL}/wp-json/wp/v2/posts")).expect("SteamRip API URL");
    url.query_pairs_mut()
        .append_pair("per_page", &API_PAGE_SIZE.to_string())
        .append_pair("orderby", "relevance")
        .append_pair("_fields", "id,link,title")
        .append_pair("search", &titles::search_query(title));
    url.to_string()
}

fn api_content_url(ids: &[String]) -> String {
    let mut url = Url::parse(&format!("{BASE_URL}/wp-json/wp/v2/posts")).expect("SteamRip API URL");
    url.query_pairs_mut()
        .append_pair("per_page", &API_MATCH_LIMIT.to_string())
        .append_pair("_fields", API_FIELDS)
        .append_pair("include", &ids.join(","));
    url.to_string()
}

fn read_id(value: Option<&Value>) -> Option<u64> {
    const MAX_SAFE: u64 = 9_007_199_254_740_991;
    let value = value?;
    let id = match value {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            text.parse().ok()?
        }
        _ => return None,
    };
    (id > 0 && id <= MAX_SAFE).then_some(id)
}

fn parse_api_post(value: &Value) -> Option<ApiPost> {
    let link_raw = value.get("link")?.as_str()?;
    let link = html::absolute_url(link_raw, BASE_URL)?;
    let parsed = browser::parse_http(&link)?;
    if !browser::host_allowed(parsed.host_str().unwrap_or_default(), &[HOST]) {
        return None;
    }
    let rendered_title = value.get("title")?.get("rendered")?.as_str()?;
    let title = html::decode_text(rendered_title)?;
    if title.is_empty() {
        return None;
    }
    let content = value
        .get("content")
        .and_then(|content| content.get("rendered"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let acf = value.get("acf");
    let updated = value
        .get("modified_gmt")
        .or_else(|| value.get("modified"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|updated| !updated.is_empty())
        .map(str::to_string);
    Some(ApiPost {
        id: read_id(value.get("id")),
        link: parsed.to_string(),
        title,
        content,
        steam_app_id: read_id(acf.and_then(|acf| acf.get("steam_app_id"))),
        updated,
    })
}

fn parse_api_posts(json: &str) -> Result<Vec<ApiPost>, PageError> {
    let value: Value =
        serde_json::from_str(json).map_err(|_| PageError::Parse("SteamRip API returned invalid JSON."))?;
    let Value::Array(items) = value else {
        return Err(PageError::Parse("SteamRip API response is not a list."));
    };
    let mut posts = Vec::new();
    let mut seen = HashSet::new();
    for item in &items {
        let Some(post) = parse_api_post(item) else {
            continue;
        };
        if !seen.insert(post.link.clone()) {
            continue;
        }
        posts.push(post);
    }
    if posts.is_empty() && !items.is_empty() {
        return Err(PageError::Parse("SteamRip API posts could not be read."));
    }
    Ok(posts)
}

fn select_title_matches(posts: Vec<ApiPost>, requested_title: &str) -> Vec<ApiPost> {
    posts
        .into_iter()
        .filter(|post| titles::confident(requested_title, &clean_title(&post.title)))
        .collect()
}

fn api_entry(
    post: &ApiPost,
    requested_title: &str,
    expected_app_id: Option<u64>,
) -> Result<Option<Entry>, PageError> {
    let match_title = clean_title(&post.title);
    if !titles::confident(requested_title, &match_title) {
        return Ok(None);
    }
    let cache_miss_content =
        PageError::Parse("SteamRip API post content is missing.");
    let content = post.content.as_deref().ok_or(cache_miss_content)?;
    let info = parse_content(content, &post.link, expected_app_id, post.steam_app_id)?;
    if info.links.is_empty() {
        return Ok(None);
    }
    Ok(Some(Entry {
        title: post.title.clone(),
        links: info.links,
        size: info.size,
        uploaded: post.updated.clone(),
        build: info.build,
        ..Entry::default()
    }))
}

fn search_api(
    tools: &Tools,
    game: &Game,
    expected_app_id: Option<u64>,
) -> Result<Vec<Entry>, String> {
    let title = &game.title;
    let mut posts = select_title_matches(
        parse_api_posts(&tools.get(&api_search_url(title))?).map_err(|e| e.to_string())?,
        title,
    );
    if posts.is_empty() {
        posts = select_title_matches(
            parse_api_posts(&tools.get(&api_full_text_url(title))?).map_err(|e| e.to_string())?,
            title,
        );
        if posts.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = posts
            .iter()
            .filter_map(|post| post.id.map(|id| id.to_string()))
            .collect();
        if ids.is_empty() {
            return Err(
                PageError::Parse("SteamRip API post ids are missing.").to_string(),
            );
        }
        let include = &ids[..ids.len().min(API_MATCH_LIMIT)];
        posts = parse_api_posts(&tools.get(&api_content_url(include))?)
            .map_err(|e| e.to_string())?;
    }
    let mut entries = Vec::new();
    for post in &posts {
        if let Some(entry) =
            api_entry(post, title, expected_app_id).map_err(|error| error.to_string())?
        {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn read_page(tools: &Tools, url: &str) -> Result<String, PageError> {
    let session = Session::open(tools.browser());
    session
        .navigate(url, &[HOST])
        .map_err(PageError::Other)?;
    if session.detect_cloudflare() {
        return Err(PageError::Other(
            "SteamRip is behind a Cloudflare challenge.".into(),
        ));
    }
    session.read_html().map_err(PageError::Other)
}

fn log_page_failure(phase: &str, attempt: usize, retry: bool, error: &PageError, html: &str) {
    let title = html::text(html, "title").unwrap_or_default();
    let title: String = title.chars().take(200).collect();
    log::warn!(
        "[Hydrant] SteamRip {phase} page failed (attempt {attempt}, retry {retry}): {error}; title {title:?}, {} bytes",
        html.len()
    );
}

fn read_parsed_page<T>(
    tools: &Tools,
    url: &str,
    phase: &str,
    mut parse: impl FnMut(&str) -> Result<T, PageError>,
) -> Result<T, PageError> {
    for attempt in 1..=PAGE_ATTEMPTS {
        let html = match read_page(tools, url) {
            Ok(html) => html,
            Err(error) => {
                tools.browser().close();
                return Err(error);
            }
        };
        match parse(&html) {
            Ok(value) => return Ok(value),
            Err(error) => {
                let retry = attempt < PAGE_ATTEMPTS && error.retryable(&html);
                log_page_failure(phase, attempt, retry, &error, &html);
                tools.browser().close();
                if !retry {
                    return Err(error);
                }
            }
        }
    }
    Err(PageError::Parse("SteamRip page failed."))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_HTML: &str = r#"<!doctype html>
<html><head><title>You searched for dead space - SteamRIP</title></head>
<body><h1 class="page-title">Search Results for: dead space</h1>
<div class="slide">
  <a href="elden-ring-nightreign-free-download/" class="all-over-thumb-link">ELDEN RING NIGHTREIGN Free Download (v1.03.3 + Co-op)</a>
  <h2 class="thumb-title"><a href="elden-ring-nightreign-free-download/">ELDEN RING NIGHTREIGN Free Download (v1.03.3 + Co-op)</a></h2>
  <span class="tagmetafield">Build 22818764</span>
  <span class="game-meta-line">2025 | 26.3 GB</span>
</div>
<div class="slide">
  <a href="elden-ring-de-free-download-1gg/" class="all-over-thumb-link">Elden Ring Deluxe Edition Free Download (v1.17.2)</a>
  <h2 class="thumb-title"><a href="elden-ring-de-free-download-1gg/">Elden Ring Deluxe Edition Free Download (v1.17.2)</a></h2>
  <span class="tagmetafield">Build 25827938</span>
  <span class="game-meta-line">2022 | 69.1 GB</span>
</div>
<div class="slide">
  <a href="dead-space-2023-free-download/" class="all-over-thumb-link">Dead Space (2023) Free Download</a>
  <h2 class="thumb-title"><a href="dead-space-2023-free-download/">Dead Space (2023) Free Download</a></h2>
  <span class="tagmetafield">Build 10602756</span>
  <span class="game-meta-line">2023 | 33.5 GB</span>
</div>
<div class="slide">
  <a href="dead-space-2008-free-download/" class="all-over-thumb-link">Dead Space 2008 Free Download (v1.0.0.222)</a>
  <h2 class="thumb-title"><a href="dead-space-2008-free-download/">Dead Space 2008 Free Download (v1.0.0.222)</a></h2>
  <span class="tagmetafield">v1.0.0.222</span>
  <span class="game-meta-line">2008 | 7.6 GB</span>
</div>
<div class="slide">
  <a href="marvels-spider-man-remastered-free-download/" class="all-over-thumb-link">Marvel&#8217;s Spider-Man Remastered Free Download (v4.630.0.0)</a>
  <h2 class="thumb-title"><a href="marvels-spider-man-remastered-free-download/">Marvel&#8217;s Spider-Man Remastered Free Download (v4.630.0.0)</a></h2>
  <span class="tagmetafield">Build 23986256</span>
  <span class="game-meta-line">2022 | 53.7 GB</span>
</div>
</body></html>"#;

const GAME_HTML: &str = r#"<!doctype html>
<html><head><title>Elden Ring Deluxe Edition Free Download (v1.17.2) - SteamRIP</title>
<meta property="article:modified_time" content="2026-12-15T10:20:30+00:00"></head>
<body><article id="the-post">
  <h1 class="post-title entry-title">Elden Ring Deluxe Edition Free Download (v1.17.2)</h1>
  <a href="//steamdb.info/app/1245620/patchnotes/">View on SteamDB</a>
  <div class="entry-content">
    <h4><span>GAME INFO</span></h4>
    <div class="plus tie-list-shortcode"><ul>
      <li><strong>Genre:</strong> Action, RPG</li>
      <li><strong>Game Size: </strong>69.1 GB</li>
      <li><strong>Version</strong>: Build 25827938</li>
    </ul></div>
    <p><a href="//gofile.io/d/qpvferIa" class="shortc-button medium purple">DOWNLOAD HERE</a></p>
    <p><a href="//bzzhr.to/kgze9ln1colu" class="shortc-button medium purple">DOWNLOAD HERE</a></p>
    <p><a href="//itsfileditchfiles.st/alpha/hash/ELDEN.RING-SteamRIP.com.rar" class="shortc-button medium purple">DOWNLOAD HERE</a></p>
    <h4><span>LANGUAGES</span></h4>
    <p><a href="//bzzhr.to/language-pack" class="shortc-button medium purple">DOWNLOAD HERE</a></p>
  </div>
</article></body></html>"#;

const MULTIPART_HTML: &str = r#"<html><head><title>Game</title></head><body><article id="the-post">
<h1 class="post-title entry-title">Game</h1>
<h4>GAME INFO</h4><div><ul>
  <li><strong>Game Size: </strong>69.1 GB</li>
  <li><strong>Version</strong>: Build 25827938</li>
</ul></div>
<p><a href="//itsfileditchfiles.st/alpha/hash/GAME.part2.rar" class="shortc-button">DOWNLOAD HERE</a></p>
<p><a href="//itsfileditchfiles.st/alpha/hash/GAME.part1.rar" class="shortc-button">DOWNLOAD HERE</a></p>
</article></body></html>"#;

const MEGADB_HTML: &str = r#"<html><head><title>FTL</title></head><body><article id="the-post">
<h1 class="post-title entry-title">FTL Free Download</h1>
<h3>GAME INFO</h3><div><ul>
  <li><strong>Game Size: </strong>418.17 MB</li>
  <li><strong>Version</strong>: Build 10602756</li>
</ul></div>
<p><a href="//megadb.net/89bf12c47dbe5b69" class="shortc-button">DOWNLOAD HERE</a></p>
</article></body></html>"#;

#[test]
fn matches_titles_and_rejects_sequels() {
    let hits = parse_search(SEARCH_HTML, "ELDEN RING", "https://steamrip.com/?s=ELDEN+RING")
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Elden Ring Deluxe Edition Free Download (v1.17.2)");
    assert_eq!(hits[0].url, "https://steamrip.com/elden-ring-de-free-download-1gg/");
    assert_eq!(hits[0].build.as_deref(), Some("25827938"));
    assert_eq!(hits[0].size.as_deref(), Some("69.1 GB"));
}

#[test]
fn reads_primary_links_size_and_build() {
    let info = parse_game(GAME_HTML, "https://steamrip.com/elden-ring/", Some(1245620)).unwrap();
    assert_eq!(info.size.as_deref(), Some("69.1 GB"));
    assert_eq!(info.build.as_deref(), Some("25827938"));
    assert_eq!(info.updated.as_deref(), Some("2026-12-15T10:20:30+00:00"));
    assert_eq!(
        info.links,
        vec![
            vec!["https://gofile.io/d/qpvferIa".to_string()],
            vec!["https://bzzhr.to/kgze9ln1colu".to_string()],
            vec!["https://itsfileditchfiles.st/alpha/hash/ELDEN.RING-SteamRIP.com.rar".to_string()],
        ]
    );
    assert!(info.links.iter().flatten().all(|url| !url.contains("language-pack")));
}

#[test]
fn groups_multipart_parts_in_order_and_keeps_megadb() {
    let multipart = parse_game(MULTIPART_HTML, "https://steamrip.com/game/", None).unwrap();
    assert_eq!(
        multipart.links,
        vec![vec![
            "https://itsfileditchfiles.st/alpha/hash/GAME.part1.rar".to_string(),
            "https://itsfileditchfiles.st/alpha/hash/GAME.part2.rar".to_string(),
        ]]
    );
    let megadb = parse_game(MEGADB_HTML, "https://steamrip.com/ftl/", None).unwrap();
    assert_eq!(
        megadb.links,
        vec![vec!["https://megadb.net/89bf12c47dbe5b69".to_string()]]
    );
}

}
