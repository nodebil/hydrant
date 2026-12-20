//! FitGirl Repacks: its WordPress REST API, searched by title, with the post's
//! direct hoster links and torrent magnet.

use std::collections::HashSet;
use std::sync::LazyLock;

use dom_query::Document;
use regex::Regex;
use serde_json::Value;
use url::Url;

use crate::browser;
use crate::html;
use crate::sources::{Entry, Game, Source, Tools};
use crate::titles;

const BASE_URL: &str = "https://fitgirl-repacks.site";
const SEARCH_PAGE_SIZE: usize = 20;
const MATCH_LIMIT: usize = 5;
const REPOST_CATEGORY: &str = "5";

static SLUG_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z0-9][a-z0-9-]*$").expect("slug pattern"));
static PART_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)\.part(\d+)\.(?:rar|zip|7z)$").expect("part file pattern")
});
static NEXT_HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<h[1-6][\s>]").expect("heading pattern"));
static VERSION_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:,\s*|\s+)(?:v\d+(?:\.\d+)*|build\s+\d[\d.]*|version\s+\d[\d.]*)")
        .expect("version marker")
});
static PATCH_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:patch|update)\s+from\b").expect("patch title"));
static PATCH_SLUG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)-(?:patch|update)-from-").expect("patch slug"));

/// Supported direct hosts, in the order they appear on FitGirl.
const HOSTERS: [&str; 3] = ["datanodes.to", "fuckingfast.co", "filekeeper.net"];

#[derive(Debug, Default)]
struct PostInfo {
    links: Vec<Vec<String>>,
    size: Option<String>,
}

struct Hit {
    title: String,
    slug: String,
    uploaded: Option<String>,
}

pub struct FitGirl;

pub static FITGIRL: FitGirl = FitGirl;

impl Source for FitGirl {
    fn name(&self) -> &'static str {
        "FitGirl"
    }

    fn search(&self, game: &Game, tools: &Tools) -> Result<Vec<Entry>, String> {
        let hits = search_hits(tools, &game.title)?;
        let mut entries = Vec::new();
        let mut first_error: Option<String> = None;
        for hit in hits.iter().take(MATCH_LIMIT) {
            let body = match tools.get(&post_url(&hit.slug)) {
                Ok(body) => body,
                Err(error) => {
                    log::warn!("[FitGirl] Skipping post {}: {error}", hit.slug);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let post = match parse_post_json(&body) {
                Ok(post) => post,
                Err(error) => {
                    log::warn!("[FitGirl] Skipping post {}: {error}", hit.slug);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            if post.info.links.is_empty() {
                continue;
            }
            entries.push(Entry {
                title: post.title,
                links: post.info.links,
                size: post.info.size,
                uploaded: post.uploaded.or_else(|| hit.uploaded.clone()),
                build: None,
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

fn decode_text(value: &str) -> String {
    html::decode_text(value).unwrap_or_else(|| value.trim().to_string())
}

fn search_url(query: &str) -> String {
    let mut url = Url::parse(&format!("{BASE_URL}/wp-json/wp/v2/posts"))
        .expect("FitGirl search URL");
    url.query_pairs_mut()
        .append_pair("categories", REPOST_CATEGORY)
        .append_pair("search_columns[]", "post_title")
        .append_pair("orderby", "relevance")
        .append_pair("per_page", &SEARCH_PAGE_SIZE.to_string())
        .append_pair("_fields", "id,date_gmt,slug,link,title")
        .append_pair("search", query);
    url.to_string()
}

fn post_url(slug: &str) -> String {
    let mut url = Url::parse(&format!("{BASE_URL}/wp-json/wp/v2/posts"))
        .expect("FitGirl post URL");
    url.query_pairs_mut()
        .append_pair("slug", slug)
        .append_pair("_fields", "id,date_gmt,modified_gmt,slug,link,title,content");
    url.to_string()
}

fn compact(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn title_variants(title: &str) -> Vec<String> {
    let title = title.trim();
    let mut variants = vec![title.to_string()];
    // FitGirl appends editions/DLC lists after a spaced dash or a plus.
    for separator in [" – ", " — ", " - ", " + "] {
        if let Some((head, _)) = title.split_once(separator) {
            let head = head.trim();
            if !head.is_empty() {
                variants.push(head.to_string());
            }
        }
    }
    if let Some(marker) = VERSION_MARKER.find(title) {
        let head = title[..marker.start()].trim();
        if !head.is_empty() {
            variants.push(head.to_string());
        }
    }
    variants
}

fn matches_title(wanted: &str, post_title: &str, slug: &str) -> bool {
    let post_title = decode_text(post_title);
    if PATCH_TITLE.is_match(&post_title) || PATCH_SLUG.is_match(slug) {
        return false;
    }
    if compact(wanted) == compact(slug) {
        return true;
    }
    title_variants(&post_title)
        .iter()
        .any(|variant| titles::confident(wanted, variant))
}

fn parse_hit(value: &Value) -> Option<Hit> {
    let title = read_string(value.get("title").and_then(|t| t.get("rendered")))?;
    let slug = read_string(value.get("slug"))?;
    if !SLUG_PATTERN.is_match(&slug) {
        return None;
    }
    let uploaded = read_string(value.get("date_gmt")).map(|date| {
        if date.ends_with('Z') {
            date
        } else {
            format!("{date}Z")
        }
    });
    Some(Hit {
        title,
        slug,
        uploaded,
    })
}

fn search_queries(title: &str) -> Vec<String> {
    let mut queries = Vec::new();
    let normalized = titles::search_query(title);
    for query in [
        normalized.clone(),
        title.trim().to_string(),
        normalized
            .split_whitespace()
            .next()
            .map(str::to_string)
            .unwrap_or_default(),
    ] {
        let query = query.trim();
        if !query.is_empty() && !queries.iter().any(|q: &String| q == query) {
            queries.push(query.to_string());
        }
    }
    queries
}

fn search_hits(tools: &Tools, wanted: &str) -> Result<Vec<Hit>, String> {
    let mut first_error: Option<String> = None;
    for query in search_queries(wanted) {
        let body = match tools.get(&search_url(&query)) {
            Ok(body) => body,
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        let mut hits = parse_search_json(&body, wanted)?;
        if !hits.is_empty() {
            hits.sort_by(|a, b| {
                titles::similarity(wanted, &decode_text(&b.title))
                    .total_cmp(&titles::similarity(wanted, &decode_text(&a.title)))
            });
            return Ok(hits);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(Vec::new())
}

fn parse_search_json(json: &str, wanted: &str) -> Result<Vec<Hit>, String> {
    let payload: Value = serde_json::from_str(json)
        .map_err(|_| "FitGirl search returned invalid JSON.".to_string())?;
    let results = payload
        .as_array()
        .ok_or_else(|| "FitGirl search results are missing.".to_string())?;
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for value in results {
        let Some(hit) = parse_hit(value) else {
            continue;
        };
        if !seen.insert(hit.slug.clone()) {
            continue;
        }
        if !matches_title(wanted, &hit.title, &hit.slug) {
            continue;
        }
        hits.push(hit);
    }
    Ok(hits)
}

struct Post {
    title: String,
    uploaded: Option<String>,
    info: PostInfo,
}

fn parse_post_json(json: &str) -> Result<Post, String> {
    let payload: Value = serde_json::from_str(json)
        .map_err(|_| "FitGirl post returned invalid JSON.".to_string())?;
    let post = payload
        .as_array()
        .and_then(|items| items.first())
        .ok_or_else(|| "FitGirl post was not found.".to_string())?;
    let title = read_string(post.get("title").and_then(|t| t.get("rendered")))
        .map(|title| decode_text(&title))
        .ok_or_else(|| "FitGirl post title is missing.".to_string())?;
    let content = read_string(post.get("content").and_then(|c| c.get("rendered")))
        .ok_or_else(|| "FitGirl post content is missing.".to_string())?;
    let uploaded = read_string(post.get("date_gmt")).map(|date| {
        if date.ends_with('Z') {
            date
        } else {
            format!("{date}Z")
        }
    });
    Ok(Post {
        title,
        uploaded,
        info: parse_html(&content),
    })
}

fn heading_section<'a>(html: &'a str, heading: &str) -> Option<&'a str> {
    let lower = html.to_ascii_lowercase();
    let needle = heading.to_ascii_lowercase();
    let start = lower.find(&needle)?;
    let after = start + needle.len();
    let rest = &html[after..];
    let end = NEXT_HEADING.find(rest).map_or(rest.len(), |found| found.start());
    Some(&html[start..after + end])
}

fn decode_attr(value: &str) -> String {
    html::decode_text(value).unwrap_or_else(|| value.trim().to_string())
}

fn hrefs(section: &str) -> Vec<String> {
    let document = Document::from(section);
    document
        .select("a")
        .iter()
        .filter_map(|anchor| anchor.attr("href").map(|href| decode_attr(&href)))
        .collect()
}

fn decode_percent(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push((high * 16 + low) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn link_filename(url: &Url) -> Option<String> {
    if let Some(fragment) = url.fragment().filter(|f| !f.is_empty()) {
        let fragment = decode_percent(fragment);
        if fragment.contains('.') {
            return Some(fragment);
        }
    }
    let segment = url.path_segments()?.filter(|s| !s.is_empty()).next_back()?;
    let segment = decode_percent(segment);
    segment.contains('.').then_some(segment)
}

fn hoster_for(host: &str) -> Option<&'static str> {
    HOSTERS
        .iter()
        .copied()
        .find(|hoster| browser::host_allowed(host, &[*hoster]))
}

fn archive_part(filename: &str) -> Option<(String, Option<u32>)> {
    if let Some(captures) = PART_FILE.captures(filename) {
        let key = captures.get(1)?.as_str().to_string();
        let part = captures.get(2)?.as_str().parse::<u32>().ok()?;
        return Some((key, Some(part)));
    }
    let lower = filename.to_ascii_lowercase();
    (lower.ends_with(".rar") || lower.ends_with(".zip") || lower.ends_with(".7z"))
        .then(|| (filename.to_string(), None))
}

#[derive(Default)]
struct Archive {
    key: String,
    parts: Vec<(Option<u32>, String)>,
    seen: HashSet<String>,
}

#[derive(Default)]
struct HostLinks {
    host: &'static str,
    archives: Vec<Archive>,
}

fn base_group(host: &HostLinks) -> Option<Vec<String>> {
    let mut best: Option<&Archive> = None;
    for archive in &host.archives {
        let score = (
            archive.key.to_ascii_lowercase().contains("fitgirl-repacks.site"),
            archive.parts.len(),
        );
        let replace = match best {
            None => true,
            Some(current) => {
                score
                    > (
                        current.key.to_ascii_lowercase().contains("fitgirl-repacks.site"),
                        current.parts.len(),
                    )
            }
        };
        if replace {
            best = Some(archive);
        }
    }
    let archive = best?;
    let has_numbers = archive.parts.iter().any(|(part, _)| part.is_some());
    if !has_numbers {
        return (archive.parts.len() == 1).then(|| vec![archive.parts[0].1.clone()]);
    }
    if archive.parts.iter().any(|(part, _)| part.is_none()) {
        return None;
    }
    let mut parts = archive.parts.clone();
    parts.sort_by_key(|(part, _)| *part);
    let mut seen_numbers = HashSet::new();
    for (index, (part, _)) in parts.iter().enumerate() {
        let number = (*part)?;
        if number != (index as u32) + 1 || !seen_numbers.insert(number) {
            return None;
        }
    }
    Some(parts.into_iter().map(|(_, url)| url).collect())
}

fn direct_groups(html: &str) -> Vec<Vec<String>> {
    let Some(section) = heading_section(html, "Download Mirrors (Direct Links)") else {
        return Vec::new();
    };
    let mut hosts: Vec<HostLinks> = Vec::new();
    for href in hrefs(section) {
        let Ok(url) = Url::parse(&href) else {
            continue;
        };
        if url.scheme() != "https" {
            continue;
        }
        let Some(host) = url.host_str().and_then(hoster_for) else {
            continue;
        };
        let Some(filename) = link_filename(&url) else {
            continue;
        };
        if filename.to_ascii_lowercase().starts_with("fg-") {
            continue;
        }
        let Some((key, part)) = archive_part(&filename) else {
            continue;
        };
        let index = match hosts.iter().position(|entry| entry.host == host) {
            Some(index) => index,
            None => {
                hosts.push(HostLinks {
                    host,
                    archives: Vec::new(),
                });
                hosts.len() - 1
            }
        };
        let host_links = &mut hosts[index];
        let key_lower = key.to_ascii_lowercase();
        let archive_index = match host_links
            .archives
            .iter()
            .position(|archive| archive.key.to_ascii_lowercase() == key_lower)
        {
            Some(index) => index,
            None => {
                host_links.archives.push(Archive {
                    key,
                    ..Archive::default()
                });
                host_links.archives.len() - 1
            }
        };
        let archive = &mut host_links.archives[archive_index];
        if archive.seen.insert(url.to_string()) {
            archive.parts.push((part, url.to_string()));
        }
    }
    hosts.iter().filter_map(base_group).collect()
}

fn valid_magnet(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    if !lower.starts_with("magnet:?") {
        return false;
    }
    let Some(start) = lower.find("xt=urn:btih:") else {
        return false;
    };
    let hash: String = lower[start + "xt=urn:btih:".len()..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    (hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        || (hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn torrent_magnet(html: &str) -> Option<String> {
    let section = heading_section(html, "Download Mirrors (Torrent)")?;
    hrefs(section)
        .into_iter()
        .map(|href| href.trim().to_string())
        .find(|href| valid_magnet(href))
}

fn repack_size(html: &str) -> Option<String> {
    let document = Document::from(html);
    let text = document.select("body").text().to_string();
    let lower = text.to_ascii_lowercase();
    let index = lower.find("repack size")?;
    let tail: String = text[index..].chars().take(120).collect();
    html::extract_size(&tail)
}

fn parse_html(html: &str) -> PostInfo {
    let mut links = direct_groups(html);
    if let Some(magnet) = torrent_magnet(html) {
        links.push(vec![magnet]);
    }
    PostInfo {
        links,
        size: repack_size(html),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::browser::Browser;

    const TITLE: &str =
        "Red Dead Redemption 2: Ultimate Edition &#8211; Build 1491.50 + UE Unlocker + Bonus Content";
    const SLUG: &str = "red-dead-redemption-2";
    const PAGE_URL: &str = "https://fitgirl-repacks.site/red-dead-redemption-2/";
    const MAGNET: &str = "magnet:?xt=urn:btih:18A89755E51616C9E8E904FF360E364DEB4B0922&dn=Red+Dead+Redemption+2&tr=udp%3A%2F%2Ftracker.test%3A6969";

    const POST_HTML: &str = r#"<h3>#1623 Updated Red Dead Redemption 2</h3>
<p>Original Size: <strong>119.4 GB</strong><br />Repack Size: <strong>68.8 GB</strong></p>
<h3>Download Mirrors (Direct Links)</h3>
<ul>
<li><a href="https://paste.fitgirl-repacks.site/?abc#def">Filehoster: DataNodes</a>
<a href="https://datanodes.to/u2/RDR2_Updated_Setup_Files.part2.rar">new</a>
<a href="https://datanodes.to/u1/RDR2_Updated_Setup_Files.part1.rar">new</a>
<a href="https://datanodes.to/m2/RDR2_--_fitgirl-repacks.site_--_.part002.rar">p2</a>
<a href="https://datanodes.to/m1/RDR2_--_fitgirl-repacks.site_--_.part001.rar">p1</a>
<a href="https://datanodes.to/m3/RDR2_--_fitgirl-repacks.site_--_.part003.rar">p3</a>
<a href="https://datanodes.to/opt/fg-optional-bonus.bin">opt</a>
<a href="https://datanodes.to.evil.test/m1/RDR2_--_fitgirl-repacks.site_--_.part001.rar">evil</a>
<li><a href="https://paste.fitgirl-repacks.site/?abc#def">Filehoster: FuckingFast</a>
<a href="https://fuckingfast.co/f3#RDR2_--_fitgirl-repacks.site_--_.part003.rar">p3</a>
<a href="https://fuckingfast.co/f1#RDR2_--_fitgirl-repacks.site_--_.part001.rar">p1</a>
<a href="https://fuckingfast.co/f2#RDR2_--_fitgirl-repacks.site_--_.part002.rar">p2</a>
<a href="https://fuckingfast.co/opt#fg-selective-english-vo.bin">vo</a>
<li><a href="https://filekeeper.net/k1/RDR2_--_fitgirl-repacks.site_--_.part001.rar">p1</a>
<a href="https://filekeeper.net/k2/RDR2_--_fitgirl-repacks.site_--_.part002.rar">p2</a>
<a href="https://filekeeper.net/k3/RDR2_--_fitgirl-repacks.site_--_.part003.rar">p3</a>
</ul>
<h3>Download Mirrors (Torrent)</h3>
<a href="magnet:?xt=urn:btih:18A89755E51616C9E8E904FF360E364DEB4B0922&#038;dn=Red+Dead+Redemption+2&#038;tr=udp%3A%2F%2Ftracker.test%3A6969">magnet</a>
<a href="https://paste.fitgirl-repacks.site/?abc#def">.torrent file only</a>
<a href="magnet:?xt=urn:btih:18a89755e51616c9e8e904ff360e364deb4b0922&#038;dn=other">magnet</a>
<h3>Repack Features</h3>"#;

    fn game(title: &str) -> Game {
        Game {
            shop: "steam".into(),
            object_id: "1174180".into(),
            title: title.into(),
        }
    }

    struct NoBrowser;

    impl Browser for NoBrowser {
        fn load(&self, _: &str, _: &[&str]) -> Result<(), String> {
            Err("browser not used".into())
        }

        fn eval(&self, _: &str) -> Result<String, String> {
            Err("browser not used".into())
        }

        fn close(&self) {}

        fn close_when_idle(&self, _: Duration) {}
    }

    fn post_json(content: &str) -> String {
        json!([{
            "id": 15694,
            "date_gmt": "2024-05-02T07:00:53",
            "slug": SLUG,
            "link": PAGE_URL,
            "title": { "rendered": TITLE },
            "content": { "rendered": content }
        }])
        .to_string()
    }

    fn search_json() -> String {
        json!([{
            "id": 15694,
            "date_gmt": "2024-05-02T07:00:53",
            "slug": SLUG,
            "link": PAGE_URL,
            "title": { "rendered": TITLE }
        }])
        .to_string()
    }

    #[test]
    fn parses_the_base_mirrors_and_the_magnet() {
        let info = parse_html(POST_HTML);
        assert_eq!(
            info.links,
            vec![
                vec![
                    "https://datanodes.to/m1/RDR2_--_fitgirl-repacks.site_--_.part001.rar".to_string(),
                    "https://datanodes.to/m2/RDR2_--_fitgirl-repacks.site_--_.part002.rar".to_string(),
                    "https://datanodes.to/m3/RDR2_--_fitgirl-repacks.site_--_.part003.rar".to_string(),
                ],
                vec![
                    "https://fuckingfast.co/f1#RDR2_--_fitgirl-repacks.site_--_.part001.rar".to_string(),
                    "https://fuckingfast.co/f2#RDR2_--_fitgirl-repacks.site_--_.part002.rar".to_string(),
                    "https://fuckingfast.co/f3#RDR2_--_fitgirl-repacks.site_--_.part003.rar".to_string(),
                ],
                vec![
                    "https://filekeeper.net/k1/RDR2_--_fitgirl-repacks.site_--_.part001.rar".to_string(),
                    "https://filekeeper.net/k2/RDR2_--_fitgirl-repacks.site_--_.part002.rar".to_string(),
                    "https://filekeeper.net/k3/RDR2_--_fitgirl-repacks.site_--_.part003.rar".to_string(),
                ],
                vec![MAGNET.to_string()],
            ]
        );
        assert_eq!(info.size.as_deref(), Some("68.8 GB"));
    }

    #[test]
    fn keeps_single_file_mirrors_and_ignores_incomplete_parts() {
        let single = r#"<h3>Download Mirrors (Direct Links)</h3>
<a href="https://datanodes.to/a/Game_--_fitgirl-repacks.site_--_.rar">Filehoster: DataNodes</a>
<a href="https://fuckingfast.co/a#Game_--_fitgirl-repacks.site_--_.rar">Filehoster: FuckingFast</a>
<a href="https://filekeeper.net/a/Game_--_fitgirl-repacks.site_--_.rar">Filehoster: FileKeeper.net</a>
<h3>Download Mirrors (Torrent)</h3>
<a href="magnet:?xt=urn:btih:1111111111111111111111111111111111111111&dn=x">magnet</a>
<h3>Repack Features</h3>"#;
        let info = parse_html(single);
        assert_eq!(info.links.len(), 4);
        assert_eq!(info.links[0], vec!["https://datanodes.to/a/Game_--_fitgirl-repacks.site_--_.rar".to_string()]);
        assert_eq!(info.links[1], vec!["https://fuckingfast.co/a#Game_--_fitgirl-repacks.site_--_.rar".to_string()]);
        assert_eq!(info.links[2], vec!["https://filekeeper.net/a/Game_--_fitgirl-repacks.site_--_.rar".to_string()]);
        assert_eq!(info.links[3], vec!["magnet:?xt=urn:btih:1111111111111111111111111111111111111111&dn=x".to_string()]);

        let broken = r#"<h3>Download Mirrors (Direct Links)</h3>
<a href="https://datanodes.to/1/Game_--_fitgirl-repacks.site_--_.part1.rar">p1</a>
<a href="https://datanodes.to/3/Game_--_fitgirl-repacks.site_--_.part3.rar">p3</a>
<h3>Download Mirrors (Torrent)</h3>
<a href="magnet:?xt=urn:btih:2222222222222222222222222222222222222222&dn=x">magnet</a>
<h3>Repack Features</h3>"#;
        let info = parse_html(broken);
        assert_eq!(info.links.len(), 1);
        assert!(info.links[0][0].starts_with("magnet:?"));
    }

    #[test]
    fn matches_decorated_and_patch_titles() {
        assert!(matches_title("Red Dead Redemption 2", TITLE, SLUG));
        assert!(matches_title(
            "Cyberpunk 2077",
            "Cyberpunk 2077: Ultimate Edition &#8211; v2.5 + All DLCs + Bonus Content + REDmod",
            "cyberpunk-2077"
        ));
        assert!(matches_title(
            "ELDEN RING",
            "ELDEN RING: Shadow of the Erdtree Deluxe Edition, v1.12/v1.12.1 + 9 DLCs/Bonuses",
            "elden-ring"
        ));
        assert!(matches_title(
            "High On Life 2",
            "High On Life 2, v266656 + Pre-order Bonus DLC",
            "high-on-life-2"
        ));
        assert!(!matches_title(
            "ELDEN RING",
            "ELDEN RING NIGHTREIGN: Deluxe Edition, v1.03/v1.03.1 + 5 DLCs/Bonuses",
            "elden-ring-nightreign"
        ));
        assert!(matches_title(
            "The Last of Us™ Part I",
            "The Last of Us: Part I &#8211; Digital Deluxe Edition &#8211; v1.1.3 + 2 DLCs + Bonus Content",
            "the-last-of-us-part-1"
        ));
        assert!(!matches_title(
            "The Last of Us™ Part I",
            "The Last of Us: Part II &#8211; Remastered, v1.0.10402.1014 + DLC + Bonus OST",
            "the-last-of-us-part-2-remastered"
        ));
        assert_eq!(search_queries("The Last of Us™ Part I")[0], "last us part i");
        assert!(!matches_title(
            "The Witcher 3: Wild Hunt",
            "The Witcher 3: Wild Hunt &#8211; Patch from v1.21 to v1.22",
            "the-witcher-3-wild-hunt-patch-from-v1-21-to-v1-22"
        ));
    }

    #[test]
    fn parses_post_json_metadata() {
        let post = parse_post_json(&post_json(POST_HTML)).unwrap();
        assert_eq!(
            post.title,
            "Red Dead Redemption 2: Ultimate Edition – Build 1491.50 + UE Unlocker + Bonus Content"
        );
        assert_eq!(post.uploaded.as_deref(), Some("2024-05-02T07:00:53Z"));
        assert_eq!(post.info.size.as_deref(), Some("68.8 GB"));
        assert_eq!(post.info.links.len(), 4);
    }

    #[test]
    fn search_flow_fetches_post_content() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let search = search_json();
        let post = post_json(POST_HTML);
        let tools = Tools::new(
            Arc::new(move |url: &str| {
                recorded.lock().unwrap().push(url.to_string());
                if url.contains("search=") {
                    Ok(search.clone())
                } else {
                    Ok(post.clone())
                }
            }),
            Arc::new(NoBrowser),
        );
        let entries = FITGIRL.search(&game("Red Dead Redemption 2"), &tools).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size.as_deref(), Some("68.8 GB"));
        assert_eq!(entries[0].links.len(), 4);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].contains("categories=5"));
        assert!(calls[0].contains("search_columns%5B%5D=post_title"));
        assert!(calls[0].contains("orderby=relevance"));
        assert!(calls[0].contains("search=red+dead+redemption+2"));
        assert!(calls[1].contains("slug=red-dead-redemption-2"));
    }

    #[test]
    fn no_matches_returns_empty_and_bad_json_errors() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let tools = Tools::new(
            Arc::new(move |_: &str| {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok("[]".into())
            }),
            Arc::new(NoBrowser),
        );
        assert!(FITGIRL.search(&game("No Such Game"), &tools).unwrap().is_empty());
        assert!(calls.load(Ordering::Relaxed) >= 1);

        let tools = Tools::new(
            Arc::new(|_: &str| Ok("<html>challenge</html>".into())),
            Arc::new(NoBrowser),
        );
        assert!(FITGIRL.search(&game("Red Dead Redemption 2"), &tools).is_err());
    }
}
