//! Small HTML helpers for sources: CSS selectors and URL joins.

use dom_query::Document;
use url::Url;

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
        assert_eq!(absolute_url("javascript:alert(1)", "https://steamrip.com/"), None);
        assert_eq!(decode_text(" War &amp; Peace ").as_deref(), Some("War & Peace"));
    }
}
