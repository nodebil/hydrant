use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

const IGNORED: &[&str] = &["a", "an", "and", "of", "the"];

/// Only at the end of a title: "Gold Rush" isn't "Rush".
const EDITION: &[&str] = &[
    "anniversary",
    "collector",
    "collectors",
    "complete",
    "definitive",
    "deluxe",
    "digital",
    "edition",
    "enhanced",
    "game",
    "gold",
    "goty",
    "legendary",
    "limited",
    "premium",
    "remake",
    "remaster",
    "remastered",
    "special",
    "standard",
    "ultimate",
    "year",
];

/// "R.E.P.O.", "L.A."
static DOTTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\p{L}\.){2,}(?:\p{L}\b)?").expect("dotted name"));

/// "v 1.6.15"
static SPACED_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bv\s+(\d+\.\d|\d{5})").expect("spaced version"));

/// 0 to 1. Titles with different numbers or release years are different games.
pub fn similarity(wanted: &str, found: &str) -> f32 {
    let years = (release_year(wanted), release_year(found));
    if matches!(years, (Some(a), Some(b)) if a != b) {
        return 0.0;
    }
    // "Modern Warfare 2 (2009)" isn't "Modern Warfare II".
    let as_written = years.0.is_some() != years.1.is_some();
    let words = |title| -> Vec<String> {
        let numeral = if as_written { |word| word } else { numeral };
        tokens(title).into_iter().map(numeral).collect()
    };
    let (wanted, found) = (words(wanted), words(found));
    let same_letters = wanted.concat() == found.concat();
    let (wanted, found): (BTreeSet<_>, BTreeSet<_>) =
        (wanted.into_iter().collect(), found.into_iter().collect());
    let numbers = |words: &BTreeSet<String>| -> Vec<String> {
        words.iter().filter(|w| is_number(w)).cloned().collect()
    };
    if wanted.is_empty() || found.is_empty() || numbers(&wanted) != numbers(&found) {
        return 0.0;
    }
    if same_letters {
        return 1.0;
    }
    let shared = wanted.intersection(&found).count() as f32;
    shared * shared / (wanted.len() * found.len()) as f32
}

/// The title's search terms: lowercase, without editions, versions, years or
/// numbers that look like builds.
pub fn normalized(title: &str) -> String {
    tokens(title).join(" ")
}

/// The query for a site's title search: [`normalized`], else the trimmed title.
///
/// Some sites write "STALKER" for "S.T.A.L.K.E.R.", so a dotted name is left
/// out when the title has other words to find it by. It keeps its dots
/// otherwise: the sites ignore single letters.
pub fn search_query(title: &str) -> String {
    let normalized = normalized(&DOTTED.replace_all(title, " "));
    if let Some(dotted) = DOTTED.find(title)
        && !normalized
            .split(' ')
            .any(|word| word.len() > 2 && !is_number(word))
    {
        let dotted = dotted.as_str().trim_end_matches('.').to_lowercase();
        return format!("{dotted} {normalized}").trim().to_string();
    }
    if normalized.is_empty() {
        title.trim().to_string()
    } else {
        normalized
    }
}

pub fn without_marks(title: &str) -> String {
    title.replace(['™', '℠', '®', '©'], "")
}

/// The part of a post's title before "Free Download".
pub fn before_free_download(title: &str) -> &str {
    static SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\s*free download\b.*$").expect("free download suffix"));
    let end = SUFFIX
        .find(title)
        .map_or(title.len(), |found| found.start());
    title[..end].trim()
}

/// A match close enough to be the same game.
pub fn confident(wanted: &str, found: &str) -> bool {
    similarity(wanted, found) >= 0.8
}

/// A Steam app id from a store, community, SteamDB or run-game URL, or one of
/// the query parameters.
pub fn steam_app_id(value: &str) -> Option<u64> {
    static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"store\.steampowered\.com/app/(\d+)",
            r"steamcommunity\.com/app/(\d+)",
            r"steamdb\.info/app/(\d+)",
            r"steam://rungameid/(\d+)",
            r"[?&](?:appid|steamAppId)=(\d+)",
        ]
        .into_iter()
        .map(|pattern| Regex::new(&format!("(?i){pattern}")).expect("Steam app id pattern"))
        .collect()
    });
    PATTERNS.iter().find_map(|pattern| {
        let digits = pattern.captures(value)?.get(1)?.as_str();
        digits.parse::<u64>().ok().filter(|id| *id > 0)
    })
}

fn is_number(word: &str) -> bool {
    word.bytes().all(|b| b.is_ascii_digit())
}

fn release_year(title: &str) -> Option<&str> {
    title.split(['(', '[']).skip(1).find_map(|rest| {
        let (year, _) = rest.split_once([')', ']'])?;
        (year.len() == 4 && is_number(year)).then_some(year)
    })
}

fn tokens(title: &str) -> Vec<String> {
    let title = &DOTTED.replace_all(title, |name: &regex::Captures| name[0].replace('.', ""));
    let title = match release_year(title) {
        Some(year) => title
            .replace(&format!("({year})"), " ")
            .replace(&format!("[{year}]"), " "),
        None => title.to_string(),
    };
    // Trademark/copyright signs must go before NFKD: ™ decomposes to "TM".
    let title: String = without_marks(&title)
        .nfkd()
        .filter(|c| !is_combining_mark(*c) && !matches!(c, '\'' | '’' | ','))
        .flat_map(char::to_lowercase)
        .collect();
    let title = SPACED_VERSION.replace_all(&title, "v$1");
    let mut tokens = Vec::new();
    let mut after_build = false;
    for token in title.split(|c: char| !c.is_alphanumeric() && c != '.') {
        let token = token.trim_matches('.');
        if token.is_empty() {
            continue;
        }
        let version = token.strip_prefix('v').unwrap_or(token);
        let numeric =
            !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        let is_version = numeric && (after_build || version != token || version.contains('.'));
        after_build = matches!(token, "build" | "version" | "update");
        if after_build || is_version || (numeric && token.len() > 4) {
            continue;
        }
        let parts = token.split('.').filter(|part| !IGNORED.contains(part));
        tokens.extend(parts.filter(|part| !part.is_empty()).map(str::to_string));
    }
    while tokens.len() > 1 && tokens.last().is_some_and(|last| EDITION.contains(&&**last)) {
        tokens.pop();
    }
    tokens
}

fn numeral(word: String) -> String {
    let number = match word.as_str() {
        "i" => "1",
        "ii" => "2",
        "iii" => "3",
        "iv" => "4",
        "v" => "5",
        "vi" => "6",
        "vii" => "7",
        "viii" => "8",
        "ix" => "9",
        _ => return word,
    };
    number.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_the_same_game_through_decoration() {
        for (wanted, found) in [
            ("Stardew Valley", "Stardew Valley (v1.6.15)"),
            ("Stardew Valley", "STARDEW VALLEY Build 16826310"),
            ("Stardew Valley", "Stardew Valley v 1.6.15"),
            (
                "The Witcher 3: Wild Hunt",
                "Witcher 3 - Wild Hunt GOTY Edition",
            ),
            ("Pokémon Café", "Pokemon Cafe"),
            ("Baldur's Gate 3", "Baldur’s Gate 3 Digital Deluxe"),
            ("DOOM (2016)", "Doom"),
            ("Warhammer 40,000: Darktide", "Warhammer 40000 Darktide"),
            ("Cyberpunk 2077", "Cyberpunk 2077 v2.31"),
            ("The Last of Us™ Part I", "The Last of Us Part I"),
            ("Final Fantasy VII", "Final Fantasy 7"),
            ("Grand Theft Auto V", "Grand Theft Auto 5 (v1.0.3179)"),
            ("Marvel's Spider-Man 2", "Marvels Spiderman 2"),
            ("Darksiders II", "Dark Siders 2"),
            ("R.E.P.O.", "R.E.P.O. (v0.4.4)"),
            ("L.A. Noire", "LA Noire"),
            ("Legendary", "Legendary Deluxe Edition"),
            (
                "Batman: Arkham City",
                "Batman Arkham City Game of the Year Edition",
            ),
            (
                "S.T.A.L.K.E.R. 2: Heart of Chornobyl",
                "STALKER 2: Heart of Chornobyl",
            ),
        ] {
            assert_eq!(similarity(wanted, found), 1.0, "{wanted} / {found}");
        }
    }

    #[test]
    fn searches_for_dotted_names_in_a_way_sites_find() {
        for (title, query) in [
            ("R.E.P.O.", "r.e.p.o"),
            ("F.E.A.R. 3", "f.e.a.r 3"),
            ("L.A. Noire", "noire"),
            ("S.T.A.L.K.E.R. 2: Heart of Chornobyl", "2 heart chornobyl"),
            ("Portal 2", "portal 2"),
        ] {
            assert_eq!(search_query(title), query);
        }
    }

    #[test]
    fn tells_different_games_apart() {
        for (wanted, found) in [
            ("Portal", "Portal 2"),
            ("Final Fantasy V", "Final Fantasy"),
            ("Cyberpunk 2077", "Cyberpunk"),
            ("DOOM (2016)", "DOOM (1993)"),
            ("Mega Man X", "Mega Man 10"),
            ("Modern Warfare II", "Modern Warfare 2 (2009)"),
            ("The Last of Us Part I", "The Last of Us Part II"),
            ("Ys I", "Ys I II"),
            ("Hades", "Stardew Valley"),
            ("Hades", ""),
        ] {
            assert_eq!(similarity(wanted, found), 0.0, "{wanted} / {found}");
        }
        let soundtrack = similarity("Stardew Valley", "Stardew Valley Soundtrack");
        assert!(soundtrack > 0.0 && soundtrack < 1.0);
        assert!(!confident("Gold Rush: The Game", "Rush"));
    }

    #[test]
    fn ignores_trademark_symbols_in_titles_and_queries() {
        assert_eq!(normalized("The Last of Us™ Part I"), "last us part i");
        assert_eq!(search_query("The Last of Us™ Part I"), "last us part i");
        assert!(confident("The Last of Us™ Part I", "The Last of Us Part I"));
        assert!(!confident(
            "The Last of Us™ Part I",
            "The Last of Us Part II Remastered"
        ));
    }
}
