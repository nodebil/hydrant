//! Small HTML helpers for sources: CSS selectors, URL joins and the
//! build/size strings SteamRip pages use.

use std::sync::LazyLock;

use dom_query::Document;
use regex::Regex;
use url::Url;

static BUILD_PATTERNS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        Regex::new(r"(?i)\b(?:build|version)\s*[-_:.]?\s*(\d[\d.]*)\b")
            .expect("build pattern"),
        Regex::new(r"(?i)\b(v\d+(?:\.\d+)*)\b").expect("version pattern"),
    ]
});

static SIZE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(\d+(?:[.,]\d+)?)\s*(KB|MB|GB|TB|PB|B)\b").expect("size pattern")
});

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of the first element matching `selector`, whitespace collapsed.
pub fn text(html: &str, selector: &str) -> Option<String> {
    let document = Document::from(html);
    let node = document.try_select(selector)?.first();
    let text = collapse(&node.text());
    (!text.is_empty()).then_some(text)
}

/// The trimmed `name` attribute of the first element matching `selector`.
pub fn attr(html: &str, selector: &str, name: &str) -> Option<String> {
    let document = Document::from(html);
    let node = document.try_select(selector)?.first();
    let value = node.attr(name)?.trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// `value` resolved against `base`, when the result is HTTP(S).
pub fn absolute_url(value: &str, base: &str) -> Option<String> {
    let joined = Url::parse(base).ok()?.join(value.trim()).ok()?;
    matches!(joined.scheme(), "http" | "https").then(|| joined.to_string())
}

/// The text of an HTML snippet, with entities decoded and whitespace collapsed.
pub fn decode_text(value: &str) -> Option<String> {
    text(&format!("<body>{value}</body>"), "body")
}

/// The version in a "Build 25827938" or "v1.17.2" text.
pub fn extract_build(value: &str) -> Option<String> {
    BUILD_PATTERNS
        .iter()
        .find_map(|pattern| pattern.captures(value).map(|found| found[1].to_string()))
}

/// The size in a "69.1 GB" text, with the unit uppercased.
pub fn extract_size(value: &str) -> Option<String> {
    let found = SIZE_PATTERN.captures(value)?;
    Some(format!("{} {}", &found[1], found[2].to_uppercase()))
}

/// The page's modified (else published) time from its metadata.
pub fn page_updated(document: &Document) -> Option<String> {
    let properties = [
        "meta[property='article:modified_time']",
        "meta[property='og:updated_time']",
        "meta[property='article:published_time']",
    ];
    for selector in properties {
        if let Some(meta) = document.try_select(selector)
            && let Some(content) = meta.first().attr("content")
        {
            let content = content.trim();
            if !content.is_empty() {
                return Some(content.to_string());
            }
        }
    }
    document
        .try_select("time[datetime]")
        .and_then(|times| times.first().attr("datetime"))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_text_and_attributes() {
        let page = r#"<h1> SteamRip <span>Game</span> </h1>
            <a class="dl" href="/download/one"> Download </a>b"#;
        assert_eq!(text(page, "h1").as_deref(), Some("SteamRip Game"));
        assert_eq!(text(page, "a.dl").as_deref(), Some("Download"));
        assert_eq!(attr(page, "a.dl", "href").as_deref(), Some("/download/one"));
        assert_eq!(text(page, ".missing"), None);
        assert_eq!(attr(page, "a.dl", "missing"), None);
        assert_eq!(text(page, "not a [valid selector"), None);
    }

    #[test]
    fn joins_and_decodes() {
        assert_eq!(
            absolute_url("/files/a.rar", "https://steamrip.com/game/").as_deref(),
            Some("https://steamrip.com/files/a.rar")
        );
        assert_eq!(
            absolute_url("//gofile.io/d/abc", "https://steamrip.com/game/").as_deref(),
            Some("https://gofile.io/d/abc")
        );
        assert_eq!(absolute_url("javascript:alert(1)", "https://steamrip.com/"), None);
        assert_eq!(decode_text(" War &amp; Peace ").as_deref(), Some("War & Peace"));
        assert_eq!(
            decode_text("Marvel&#8217;s Spider-Man").as_deref(),
            Some("Marvel’s Spider-Man")
        );
    }

    #[test]
    fn reads_builds_and_sizes() {
        assert_eq!(extract_build("Version: Build 25827938").as_deref(), Some("25827938"));
        assert_eq!(extract_build("Dead Space 2008 (v1.0.0.222)").as_deref(), Some("v1.0.0.222"));
        assert_eq!(extract_build("nothing here"), None);
        assert_eq!(extract_size("2022 | 69.1 GB").as_deref(), Some("69.1 GB"));
        assert_eq!(extract_size("Game Size: 418.17 MB").as_deref(), Some("418.17 MB"));
        assert_eq!(extract_size("2025 | 26,3 gb").as_deref(), Some("26,3 GB"));
        assert_eq!(extract_size("no size"), None);
    }
}
