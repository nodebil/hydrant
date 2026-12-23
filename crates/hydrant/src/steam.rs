use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::ranking::{Builds, parse_version};

pub const REVIEWS_URL: &str = "https://api.steampowered.com/IUserReviewsService/GetAppReviews/v1/";
pub const PLAYERS_URL: &str =
    "https://api.steampowered.com/ISteamUserStats/GetNumberOfCurrentPlayers/v1/";

const PAGE_SIZE: u32 = 10;

pub fn store_url(app_id: u64) -> String {
    format!("https://store.steampowered.com/app/{app_id}/")
}

pub fn patch_notes_url(app_id: u64) -> String {
    format!(
        "https://store.steampowered.com/events/ajaxgetpartnereventspageable/\
         ?clan_accountid=0&appid={app_id}&offset=0&count=100&l=english"
    )
}

/// The build each version came out with, from the patch notes that name both.
pub fn parse_builds(body: &Value) -> Builds {
    static VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d+(?:\.\d+)+").expect("version pattern"));
    let mut builds: Builds = HashMap::new();
    for event in body["events"].as_array().into_iter().flatten() {
        let title = event["event_name"].as_str().unwrap_or_default();
        // "1.2 Update Fixes v1.2.4.0" is about 1.2.4.0.
        let longest = VERSION
            .find_iter(title)
            .map(|found| found.as_str())
            .min_by_key(|found| std::cmp::Reverse(found.len()));
        // An anniversary post names an old version next to the current build.
        if title.to_lowercase().contains("anniversary") {
            continue;
        }
        if let (Some(version), Some(build)) = (
            longest.and_then(parse_version),
            event["build_id"].as_u64().filter(|build| *build > 0),
        ) {
            let first = builds.entry(version).or_insert(build);
            *first = build.min(*first);
        }
    }
    builds
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Positive,
    Negative,
}

pub fn summary_query(app_id: u64) -> Value {
    json!({ "appid": app_id, "languages": ["all"], "num_per_page": 1 })
}

pub fn reviews_query(app_id: u64, filter: Filter, cursor: &str) -> Value {
    json!({
        "appid": app_id,
        "languages": ["english"],
        "review_type": filter as u8,
        "num_per_page": PAGE_SIZE,
        "cursor": if cursor.is_empty() { "*" } else { cursor },
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub label: String,
    pub positive: u64,
    pub total: u64,
}

impl Summary {
    pub fn percent(&self) -> u64 {
        self.positive * 100 / self.total.max(1)
    }
}

pub fn parse_summary(body: &Value) -> Option<Summary> {
    let summary = body.pointer("/response/query_summary")?;
    let total = summary.get("total_reviews")?.as_u64().filter(|n| *n > 0)?;
    Some(Summary {
        label: summary.get("review_score_desc")?.as_str()?.to_string(),
        positive: summary.get("total_positive")?.as_u64()?,
        total,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    pub id: String,
    pub author: u64,
    pub recommended: bool,
    pub text: String,
    pub created_ms: i64,
    pub hours: f64,
    pub helpful: u64,
}

impl Review {
    pub fn url(&self, app_id: u64) -> String {
        let author = self.author;
        format!("https://steamcommunity.com/profiles/{author}/recommended/{app_id}/")
    }

    pub fn excerpt(&self) -> Option<String> {
        const CHARS: usize = 500;
        const LINES: usize = 8;
        let text = self.text.as_str();
        let chars = text.char_indices().nth(CHARS).map(|(at, _)| at);
        let lines = text.match_indices('\n').nth(LINES - 1).map(|(at, _)| at);
        let mut start = &text[..chars.into_iter().chain(lines).min()?];
        if lines != Some(start.len())
            && let Some(at) = start.rfind(char::is_whitespace)
        {
            start = &start[..at];
        }
        Some(format!("{}…", start.trim_end()))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub reviews: Vec<Review>,
    pub cursor: Option<String>,
}

pub fn parse_reviews(body: &Value) -> Option<Page> {
    let response = body.get("response")?.as_object()?;
    let reviews = response
        .get("reviews")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(parse_review).collect())
        .unwrap_or_default();
    let cursor = response.get("cursor").and_then(Value::as_str);
    Some(Page {
        reviews,
        cursor: cursor.map(str::to_string),
    })
}

fn parse_review(review: &Value) -> Option<Review> {
    let author = review.get("author")?;
    let minutes = author
        .get("playtime_at_review")
        .or_else(|| author.get("playtime_forever"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Some(Review {
        id: review.get("recommendationid")?.as_str()?.to_string(),
        author: author.get("steamid")?.as_str()?.parse().ok()?,
        recommended: review
            .get("voted_up")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        text: plain_text(review.get("review")?.as_str()?),
        created_ms: review.get("timestamp_created")?.as_i64()? * 1000,
        hours: minutes / 60.0,
        helpful: review.get("votes_up").and_then(Value::as_u64).unwrap_or(0),
    })
}

pub fn parse_players(body: &Value) -> Option<u64> {
    body.pointer("/response/player_count")?.as_u64()
}

fn plain_text(markup: &str) -> String {
    const TAGS: [&str; 21] = [
        "b", "i", "u", "strike", "s", "h1", "h2", "h3", "hr", "list", "olist", "*", "url", "quote",
        "code", "noparse", "table", "tr", "td", "th", "p",
    ];
    let mut out = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(start) = rest.find('[') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest.find(']') else { break };
        let tag = rest[1..end].to_ascii_lowercase();
        let name = tag.trim_start_matches('/');
        let name = name.split(['=', ' ']).next().unwrap_or(name);
        let after = &rest[end + 1..];
        if tag == "spoiler" {
            out.push_str("[spoiler]");
            let close = "[/spoiler]";
            rest = match after.to_ascii_lowercase().find(close) {
                Some(at) => &after[at + close.len()..],
                None => "",
            };
        } else if TAGS.contains(&name) {
            match tag.as_str() {
                "*" => out.push_str("• "),
                "/td" | "/th" => out.push(' '),
                _ => {}
            }
            rest = after;
        } else {
            out.push('[');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);

    let mut text = String::with_capacity(out.len());
    let mut blank = false;
    for line in out.lines().map(str::trim) {
        if line.is_empty() {
            blank = !text.is_empty();
            continue;
        }
        if !text.is_empty() {
            text.push_str(if blank { "\n\n" } else { "\n" });
        }
        text.push_str(line);
        blank = false;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_reviews_and_skips_broken_ones() {
        let body = json!({ "response": { "cursor": "AoIF+/==", "reviews": [
            {
                "recommendationid": "240398173",
                "author": { "steamid": "76561199472623145", "playtime_forever": 900, "playtime_at_review": 90 },
                "review": "[b]Great[/b] game",
                "timestamp_created": 1794882755, "voted_up": true, "votes_up": 184,
            },
            { "recommendationid": "2", "author": { "steamid": "../evil" }, "review": "", "timestamp_created": 1 },
        ]}});
        let page = parse_reviews(&body).unwrap();
        assert_eq!(page.cursor.as_deref(), Some("AoIF+/=="));
        let [review] = page.reviews.as_slice() else {
            panic!("{:?}", page.reviews)
        };
        assert_eq!(review.text, "Great game");
        assert_eq!((review.hours, review.helpful), (1.5, 184));
        assert!(review.recommended);
        assert_eq!(
            review.url(413150),
            "https://steamcommunity.com/profiles/76561199472623145/recommended/413150/"
        );
        assert_eq!(
            parse_reviews(&json!({ "response": {} })),
            Some(Page::default())
        );
        assert_eq!(parse_reviews(&json!({})), None);
    }

    #[test]
    fn reads_which_build_a_version_came_out_with() {
        let event = |build: Value, title: &str| json!({ "build_id": build, "event_name": title });
        let body = json!({ "events": [
            event(json!(24656030), "Satisfactory 1.0 - 2nd Anniversary!"),
            event(json!(24656030), "1.2 Update Fixes v1.2.4.0"),
            event(json!(23300430), "Satisfactory 1.2 Update out now!"),
            event(json!(22365252), "Update 1.2 is out now on Experimental!"),
            event(json!(14198126), "1.6.7 -- Fixes a bug in 1.6.6"),
            event(json!(null), "1.6.8 Update"),
            event(json!(0), "1.6.9 Update Now Available"),
            event(json!(7), "PC Hotfix"),
        ]});
        assert_eq!(
            parse_builds(&body),
            HashMap::from([
                (vec![1, 2, 4], 24656030),
                (vec![1, 2], 22365252),
                (vec![1, 6, 7], 14198126),
            ])
        );
        assert_eq!(parse_builds(&json!({})), HashMap::new());
    }

    #[test]
    fn drops_markup_and_hides_spoilers() {
        for (markup, text) in [
            (
                "[h1]Good[/h1]\r\n\r\n\r\n[list]\n[*]Fun\n[*] Cheap\n[/list]",
                "Good\n\n• Fun\n•  Cheap",
            ),
            ("[url=https://a.b/c]link[/url] [10/10] [", "link [10/10] ["),
            (
                "The end: [SPOILER]żółw dies[/Spoiler]!",
                "The end: [spoiler]!",
            ),
            ("[spoiler]never closed", "[spoiler]"),
        ] {
            assert_eq!(plain_text(markup), text);
        }
    }
}
