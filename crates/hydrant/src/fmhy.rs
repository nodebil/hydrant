use serde_json::{Map, Value};

use crate::sources::SOURCES;

/// The website stands in when GitHub doesn't answer: FMHY's API reads GitHub too.
pub const PAGES: [&str; 2] = [
    "https://raw.githubusercontent.com/fmhy/edit/main/docs/gaming.md",
    "https://fmhy.net/gaming",
];

pub const UNLISTED: &str = "hydrantSourcesUnlisted";

pub fn is_locked(source: &str, preferences: &Map<String, Value>) -> bool {
    preferences
        .get(UNLISTED)
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|name| name == source))
}

/// `None` when the page has none of them: rebuilt, not every site gone at once.
pub fn unlisted(page: &str) -> Option<Vec<&'static str>> {
    let page = page.to_lowercase();
    let missing: Vec<_> = SOURCES
        .iter()
        .filter(|source| !links_to(&page, source.host()))
        .map(|source| source.name())
        .collect();
    (missing.len() < SOURCES.len()).then_some(missing)
}

fn links_to(page: &str, host: &str) -> bool {
    page.match_indices(host).any(|(at, _)| {
        let before = &page[..at];
        let after = page[at + host.len()..].chars().next();
        (before.ends_with("//") || before.ends_with("//www."))
            && !after.is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '-'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "
* ⭐ **[SteamRIP](https://steamrip.com/)** - Download / PW: `steamrip.com`
* ⭐ **[GameBounty](https://gamebounty.st/)** - Download / Pre-installed
* [SteamGG](https://steamgg.net/) - Download / Pre-Installed
* ⭐ **[FitGirl Repacks](https://fitgirl-repacks.site/)** - Download / Torrent
";

    #[test]
    fn locks_only_a_source_whose_own_address_is_gone() {
        assert_eq!(unlisted(PAGE), Some(vec![]));
        let site = r#"<a href="https://www.SteamRIP.com">1</a> <a href="https://steamgg.net/">2</a>
            <a href="https://gamebounty.st">3</a> <a href="https://fitgirl-repacks.site/">4</a>"#;
        assert_eq!(unlisted(site), Some(vec![]));

        let moved = PAGE.replace("gamebounty.st", "gamebounty.world");
        assert_eq!(unlisted(&moved), Some(vec!["GameBounty"]));
        let copied = PAGE.replace("https://steamrip.com/", "https://steamrip.com.example/");
        assert_eq!(unlisted(&copied), Some(vec!["SteamRip"]));

        assert_eq!(unlisted("<h1>The games moved to another page</h1>"), None);
    }
}
