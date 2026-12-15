//! RSS and Atom feeds: the fallback search ladder of sources whose WordPress
//! REST API is blocked or changes shape.

use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub title: String,
    pub url: String,
}

fn text_of(node: roxmltree::Node<'_, '_>) -> String {
    node.descendants()
        .filter(|child| child.is_text())
        .filter_map(|child| child.text())
        .collect()
}

fn element_name(node: roxmltree::Node<'_, '_>) -> String {
    node.tag_name().name().to_ascii_lowercase()
}

/// The entries of an RSS 2.0, RDF or Atom feed, resolved against `feed_url`.
/// Links outside HTTP(S), without a title, or repeated are dropped.
pub fn parse(xml: &str, feed_url: &str) -> Result<Vec<Entry>, String> {
    let document = roxmltree::Document::parse(xml)
        .map_err(|_| "The provider feed is not readable.".to_string())?;
    let root = document.root_element();
    let name = element_name(root);
    let is_feed = name == "rss"
        || name == "feed"
        || name == "rdf:rdf"
        || (name == "rdf"
            && root.tag_name().namespace()
                == Some("http://www.w3.org/1999/02/22-rdf-syntax-ns#"));
    if !is_feed {
        return Err("The provider feed is not readable.".into());
    }
    let base = Url::parse(feed_url).map_err(|_| "The provider feed URL is invalid.".to_string())?;
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in root.descendants().filter(|node| {
        node.is_element() && matches!(element_name(*node).as_str(), "item" | "entry")
    }) {
        let title = item
            .descendants()
            .find(|node| node.is_element() && element_name(*node) == "title")
            .map(text_of)
            .map(|title| title.trim().to_string())
            .unwrap_or_default();
        let link = item
            .descendants()
            .find(|node| node.is_element() && element_name(*node) == "link");
        let href = link
            .map(|node| {
                node.attribute("href")
                    .map(str::to_string)
                    .unwrap_or_else(|| text_of(node))
            })
            .map(|href| href.trim().to_string())
            .unwrap_or_default();
        if title.is_empty() || href.is_empty() {
            continue;
        }
        let Ok(url) = base.join(&href) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let url = url.to_string();
        if !seen.insert(url.clone()) {
            continue;
        }
        entries.push(Entry { title, url });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <title>SteamGG</title>
  <item>
    <title>Elden Ring &#8211; Build-23850278</title>
    <link>https://steamgg.net/elden-ring-deluxe-edition-download/</link>
  </item>
  <item>
    <title>Elden Ring</title>
    <link>https://steamgg.net/elden-ring-deluxe-edition-download/</link>
  </item>
  <item><title>Missing link</title></item>
  <item><title>Not a web link</title><link>javascript:alert(1)</link></item>
</channel></rss>"#;

    const ATOM: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>SteamGG</title>
  <entry>
    <title>Prison Architect</title>
    <link href="/prison-architect-free-download/"/>
  </entry>
</feed>"#;

    const FEED_URL: &str = "https://steamgg.net/feed/rss/?s=elden+ring";

    #[test]
    fn reads_rss_items_and_drops_bad_or_repeated_ones() {
        assert_eq!(
            parse(RSS, FEED_URL).unwrap(),
            vec![Entry {
                title: "Elden Ring – Build-23850278".into(),
                url: "https://steamgg.net/elden-ring-deluxe-edition-download/".into(),
            }]
        );
    }

    #[test]
    fn reads_atom_entries_with_href_links() {
        assert_eq!(
            parse(ATOM, FEED_URL).unwrap(),
            vec![Entry {
                title: "Prison Architect".into(),
                url: "https://steamgg.net/prison-architect-free-download/".into(),
            }]
        );
    }

    #[test]
    fn rejects_html_and_malformed_feeds() {
        assert!(parse("<html><body>Just a moment...</body></html>", FEED_URL).is_err());
        assert!(parse("<rss><channel>", FEED_URL).is_err());
    }
}
