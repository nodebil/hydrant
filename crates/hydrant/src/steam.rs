//! Steam's public review and player count answers. Neither needs a key.

use serde_json::{Value, json};

/// Takes its parameters as JSON in `input_json` ([`summary_query`],
/// [`reviews_query`]). It replaced store.steampowered.com/appreviews, which
/// Valve turned off in October 2026.
pub const REVIEWS_URL: &str = "https://api.steampowered.com/IUserReviewsService/GetAppReviews/v1/";
/// Takes the game as `appid`.
pub const PLAYERS_URL: &str =
    "https://api.steampowered.com/ISteamUserStats/GetNumberOfCurrentPlayers/v1/";

const PAGE_SIZE: u32 = 10;

pub fn store_url(app_id: u64) -> String {
    format!("https://store.steampowered.com/app/{app_id}/")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Positive,
    Negative,
}

/// Every language's reviews from Steam buyers: the totals on the store page.
pub fn summary_query(app_id: u64) -> Value {
    json!({ "appid": app_id, "languages": ["all"], "num_per_page": 1 })
}

/// A page of the most helpful English reviews; an empty `cursor` is the first.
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
    /// Steam's verdict, such as "Very Positive".
    pub label: String,
    pub positive: u64,
    pub total: u64,
}

impl Summary {
    /// Rounded down, as on the store page.
    pub fn percent(&self) -> u64 {
        self.positive * 100 / self.total.max(1)
    }
}

/// `None` for a game without reviews.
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

    /// The start of a long review; `None` when it is short enough as it is.
    pub fn excerpt(&self) -> Option<String> {
        const CHARS: usize = 500;
        const LINES: usize = 8;
        let text = self.text.as_str();
        let chars = text.char_indices().nth(CHARS).map(|(at, _)| at);
        let lines = text.match_indices('\n').nth(LINES - 1).map(|(at, _)| at);
        let mut start = &text[..chars.into_iter().chain(lines).min()?];
        // Not in the middle of a word.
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
    /// Asks for the next page.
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
        // Protobuf JSON may leave out false and zero.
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

/// A review without Steam's `[b]` style markup. Spoilers stay hidden.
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
            // Tags are ASCII, so lowercasing keeps the byte positions.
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
    fn reads_steams_summary() {
        let body = json!({ "response": { "query_summary": {
            "num_reviews": 1, "review_score": 9,
            "review_score_desc": "Overwhelmingly Positive",
            "total_positive": 896732, "total_negative": 13353, "total_reviews": 910085,
        }}});
        let summary = parse_summary(&body).unwrap();
        assert_eq!(summary.label, "Overwhelmingly Positive");
        assert_eq!((summary.percent(), summary.total), (98, 910085));

        // an unknown game, a later page, and a game nobody reviewed
        for body in [
            json!({ "response": {} }),
            json!({ "response": { "query_summary": { "num_reviews": 5 } } }),
            json!({ "response": { "query_summary": {
                "review_score_desc": "No user reviews", "total_positive": 0, "total_reviews": 0,
            }}}),
        ] {
            assert_eq!(parse_summary(&body), None);
        }
    }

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
    fn shortens_long_reviews() {
        let excerpt = |text: String| {
            Review {
                id: String::new(),
                author: 0,
                recommended: true,
                text,
                created_ms: 0,
                hours: 0.0,
                helpful: 0,
            }
            .excerpt()
        };
        assert_eq!(excerpt("Short.\nAnd fine.".into()), None);
        assert_eq!(excerpt("ż".repeat(500)), None);
        assert_eq!(
            excerpt("żółw ".repeat(200)),
            Some(format!("{}…", "żółw ".repeat(100).trim_end()))
        );
        assert_eq!(
            excerpt("word\n".repeat(20)),
            Some(format!("{}…", "word\n".repeat(8).trim_end()))
        );
        // one endless word still gets cut
        assert_eq!(
            excerpt("ż".repeat(900)),
            Some(format!("{}…", "ż".repeat(500)))
        );
    }

    #[test]
    fn asks_for_one_kind_of_review() {
        let first = reviews_query(1, Filter::Negative, "");
        assert_eq!(
            (&first["review_type"], &first["cursor"]),
            (&json!(2), &json!("*"))
        );
        assert_eq!(reviews_query(1, Filter::All, "AoI=")["cursor"], "AoI=");
    }

    #[test]
    fn reads_the_player_count() {
        let body = json!({ "response": { "player_count": 34973, "result": 1 } });
        assert_eq!(parse_players(&body), Some(34973));
        assert_eq!(
            parse_players(&json!({ "response": { "result": 42 } })),
            None
        );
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
