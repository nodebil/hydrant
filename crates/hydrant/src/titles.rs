use std::collections::BTreeSet;

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

const IGNORED: &[&str] = &[
    "a",
    "an",
    "and",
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
    "of",
    "premium",
    "special",
    "standard",
    "the",
    "ultimate",
    "year",
];

/// 0 to 1. Titles with different numbers or release years are different games.
pub fn similarity(wanted: &str, found: &str) -> f32 {
    let years = (release_year(wanted), release_year(found));
    if matches!(years, (Some(a), Some(b)) if a != b) {
        return 0.0;
    }
    let (wanted, found) = (words(wanted), words(found));
    let numbers = |words: &BTreeSet<String>| -> Vec<String> {
        words.iter().filter(|w| is_number(w)).cloned().collect()
    };
    if wanted.is_empty() || found.is_empty() || numbers(&wanted) != numbers(&found) {
        return 0.0;
    }
    let shared = wanted.intersection(&found).count() as f32;
    shared * shared / (wanted.len() * found.len()) as f32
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

fn words(title: &str) -> BTreeSet<String> {
    let title = match release_year(title) {
        Some(year) => title
            .replace(&format!("({year})"), " ")
            .replace(&format!("[{year}]"), " "),
        None => title.to_string(),
    };
    let title: String = title
        .nfkd()
        .filter(|c| !is_combining_mark(*c) && !matches!(c, '\'' | '’' | ','))
        .flat_map(char::to_lowercase)
        .collect();
    let mut words = BTreeSet::new();
    let mut after_build = false;
    for token in title.split(|c: char| !c.is_alphanumeric() && c != '.') {
        let token = token.trim_matches('.');
        if token.is_empty() {
            continue;
        }
        let version = token.strip_prefix('v').unwrap_or(token);
        let numeric = version.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        let is_version = numeric && (after_build || version != token || version.contains('.'));
        after_build = matches!(token, "build" | "version" | "update");
        if after_build || is_version || (numeric && token.len() > 4) {
            continue;
        }
        let parts = token.split('.').filter(|part| !IGNORED.contains(part));
        words.extend(parts.map(str::to_string));
    }
    words.remove("");
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_the_same_game_through_decoration() {
        for (wanted, found) in [
            ("Stardew Valley", "Stardew Valley (v1.6.15)"),
            ("Stardew Valley", "STARDEW VALLEY Build 16826310"),
            (
                "The Witcher 3: Wild Hunt",
                "Witcher 3 - Wild Hunt GOTY Edition",
            ),
            ("Pokémon Café", "Pokemon Cafe"),
            ("Baldur's Gate 3", "Baldur’s Gate 3 Digital Deluxe"),
            ("DOOM (2016)", "Doom"),
            ("Warhammer 40,000: Darktide", "Warhammer 40000 Darktide"),
            ("Cyberpunk 2077", "Cyberpunk 2077 v2.31"),
        ] {
            assert_eq!(similarity(wanted, found), 1.0, "{wanted} / {found}");
        }
    }

    #[test]
    fn tells_different_games_apart() {
        for (wanted, found) in [
            ("Portal", "Portal 2"),
            ("Cyberpunk 2077", "Cyberpunk"),
            ("DOOM (2016)", "DOOM (1993)"),
            ("Hades", "Stardew Valley"),
            ("Hades", ""),
            ("The Ultimate", "The Ultimate"),
        ] {
            assert_eq!(similarity(wanted, found), 0.0, "{wanted} / {found}");
        }
        let soundtrack = similarity("Stardew Valley", "Stardew Valley Soundtrack");
        assert!(soundtrack > 0.0 && soundtrack < 1.0);
    }
}
