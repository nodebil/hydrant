//! FilesYard: a file page counts down, then a POST to /downloading returns
//! a short-lived signed URL on dl.filesyard.com.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use dom_query::Document;
use regex::Regex;
use reqwest::Url;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use crate::errors::{DlError, DlResult, key};
use crate::user_agent;

const HOST: &str = "filesyard.com";
const BASE_URL: &str = "https://filesyard.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

static CAPTCHA_ON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"window\.captchaRequired\s*=\s*true").expect("captcha pattern"));
static COUNTDOWN_BY_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"window\.countdownByFile\s*=\s*\{([^}]*)\}").expect("countdown map"));
static COUNTDOWN_ENTRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(\d+)"\s*:\s*(\d+)"#).expect("countdown entry"));
static COUNTDOWN_DEFAULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"window\.countdownSeconds\s*=\s*(\d+)").expect("countdown default")
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub url: String,
    pub filename: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePage {
    pub file_id: String,
    pub stat_id: String,
    pub file_link: String,
    pub filename: Option<String>,
    pub countdown: Duration,
    pub captcha: bool,
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_attr(selection: &dom_query::Selection, name: &str) -> Option<String> {
    selection
        .attr(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub fn is_host(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| {
                let host = host.to_ascii_lowercase();
                host == HOST || host.ends_with(&format!(".{HOST}"))
            })
    })
}

fn is_download_url(value: &str) -> bool {
    is_host(value)
}

fn file_slug(uri: &str) -> DlResult<String> {
    let invalid = || DlError::msg("Invalid FilesYard URL");
    let url = Url::parse(uri).map_err(|_| invalid())?;
    if !is_host(uri) {
        return Err(invalid());
    }
    let segments: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    if segments.len() != 2 || segments[0] != "f" || segments[1].is_empty() {
        return Err(invalid());
    }
    Ok(segments[1].to_string())
}

fn countdown_seconds(html: &str, file_id: &str) -> u64 {
    if let Some(map) = COUNTDOWN_BY_FILE.captures(html) {
        for entry in COUNTDOWN_ENTRY.captures_iter(&map[1]) {
            if &entry[1] == file_id {
                return entry[2].parse().unwrap_or(0);
            }
        }
    }
    COUNTDOWN_DEFAULT
        .captures(html)
        .and_then(|found| found[1].parse().ok())
        .unwrap_or(5)
}

fn parse_page(html: &str, expected_link: &str) -> DlResult<FilePage> {
    let document = Document::from(html);
    if document.try_select(".dl-error-card").is_some() {
        return Err(DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
    }
    let buttons = document.select("button.download-button[data-file-id]");
    let mut chosen = None;
    for button in buttons.iter() {
        let button = button.first();
        let file_link = clean_attr(&button, "data-file-link").unwrap_or_default();
        if file_link == expected_link {
            chosen = Some(button);
            break;
        }
        if chosen.is_none() {
            chosen = Some(button);
        }
    }
    let Some(button) = chosen else {
        return Err(DlError::msg("FilesYard download button is missing."));
    };
    let file_id = clean_attr(&button, "data-file-id")
        .ok_or_else(|| DlError::msg("FilesYard file id is missing."))?;
    let stat_id = clean_attr(&button, "data-stat-id")
        .ok_or_else(|| DlError::msg("FilesYard stat id is missing."))?;
    let file_link = clean_attr(&button, "data-file-link")
        .ok_or_else(|| DlError::msg("FilesYard file link is missing."))?;
    let filename = clean_attr(&button, "data-file-name").or_else(|| {
        document
            .try_select("h1.dlx-file-name")
            .map(|heading| collapse(&heading.first().text()))
            .filter(|name| !name.is_empty())
    });
    Ok(FilePage {
        countdown: Duration::from_secs(countdown_seconds(html, &file_id)),
        captcha: CAPTCHA_ON.is_match(html) || html.contains("data-captcha=\"on\""),
        file_id,
        stat_id,
        file_link,
        filename,
    })
}

fn cookie_header(headers: &HeaderMap) -> Option<String> {
    let mut cookies = BTreeMap::new();
    for value in headers.get_all("set-cookie").iter() {
        let Ok(text) = value.to_str() else { continue };
        let pair = text.split(';').next().unwrap_or_default();
        if let Some(separator) = pair.find('=')
            && separator > 0
        {
            cookies.insert(
                pair[..separator].to_string(),
                pair[separator + 1..].to_string(),
            );
        }
    }
    (!cookies.is_empty()).then(|| {
        cookies
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

fn unavailable() -> DlError {
    DlError::msg(key::HOSTER_UNLOCK_UNAVAILABLE)
}

fn ticket_url(body: &Value) -> Option<String> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    body.get("download_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| is_download_url(url))
        .map(str::to_string)
}

pub async fn resolve(uri: &str) -> DlResult<Resolved> {
    let slug = file_slug(uri)?;
    let page_url = format!("{BASE_URL}/f/{slug}");
    let response = super::client()
        .get(&page_url)
        .header("User-Agent", user_agent::browser())
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await?;
    let status = response.status().as_u16();
    if status == 404 || status == 410 {
        return Err(DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
    }
    if status >= 400 {
        return Err(DlError::Http { status, body: None });
    }
    let cookies = cookie_header(response.headers());
    let page = parse_page(&response.text().await?, &slug)?;
    if page.captcha {
        log::warn!("[FilesYard] This page requires a Turnstile token.");
        return Err(unavailable());
    }
    tokio::time::sleep(page.countdown + Duration::from_secs(1)).await;
    let body = json!({
        "u_id": page.file_id,
        "s_id": page.stat_id,
        "file_link": page.file_link,
    });
    let mut request = super::client()
        .post(format!("{BASE_URL}/downloading"))
        .header("User-Agent", user_agent::browser())
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Origin", BASE_URL)
        .header("Referer", &page_url)
        .timeout(REQUEST_TIMEOUT)
        .json(&body);
    if let Some(cookie) = cookies {
        request = request.header("Cookie", cookie);
    }
    let response = request.send().await?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status == 404 || status == 410 {
        return Err(DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
    }
    if status >= 400 || parsed.get("success").and_then(Value::as_bool) != Some(true) {
        log::warn!("[FilesYard] Could not start the download (HTTP {status}): {text}");
        return Err(unavailable());
    }
    let Some(url) = ticket_url(&parsed) else {
        log::warn!("[FilesYard] Unexpected download answer: {text}");
        return Err(unavailable());
    };
    log::info!("[FilesYard] Successfully extracted direct link");
    Ok(Resolved {
        url,
        filename: page.filename,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLUG: &str = "2eG76Z9grx";
    const PAGE_URL: &str = "https://filesyard.com/f/2eG76Z9grx";
    const PAGE_HTML: &str = r##"<!doctype html>
<html><body>
<div id="file-card-11749" data-captcha="off">
  <h1 class="dlx-file-name">Our Home My Keeper.7z</h1>
  <button type="button" class="download-button-11749 download-button dl-btn"
    data-file-id="11749" data-file-name="Our Home My Keeper.7z"
    data-stat-id="1030966" data-file-link="2eG76Z9grx">Download</button>
</div>
<script>
  window.captchaRequired = false;
  window.countdownSeconds = 5;
  window.countdownByFile = {"11749":7};
</script>
</body></html>"##;

    #[test]
    fn reads_file_ids_filename_and_countdown() {
        let page = parse_page(PAGE_HTML, SLUG).unwrap();
        assert_eq!(page.file_id, "11749");
        assert_eq!(page.stat_id, "1030966");
        assert_eq!(page.file_link, SLUG);
        assert_eq!(page.filename.as_deref(), Some("Our Home My Keeper.7z"));
        assert_eq!(page.countdown, Duration::from_secs(7));
        assert!(!page.captcha);

        let fallback = PAGE_HTML.replace(r#"{"11749":7}"#, "{}");
        assert_eq!(
            parse_page(&fallback, SLUG).unwrap().countdown,
            Duration::from_secs(5)
        );
        let captcha = PAGE_HTML.replace("window.captchaRequired = false", "window.captchaRequired = true");
        assert!(parse_page(&captcha, SLUG).unwrap().captcha);
    }

    #[test]
    fn missing_error_and_drift_pages() {
        let error = parse_page(
            r##"<html><body><section class="dl-error-card"><p class="dl-error-msg">File not found</p></section></body></html>"##,
            SLUG,
        )
        .unwrap_err();
        assert!(error.is(key::HOSTER_UNLOCK_FILE_NOT_FOUND));

        let drift = parse_page("<html><body>No button</body></html>", SLUG).unwrap_err();
        assert!(drift.message().contains("button"));
    }

    #[test]
    fn accepts_only_filesyard_page_urls() {
        assert_eq!(file_slug(PAGE_URL).unwrap(), SLUG);
        assert_eq!(
            file_slug("https://filesyard.com/f/2eG76Z9grx?ignored=1#frag").unwrap(),
            SLUG
        );
        assert!(file_slug("http://filesyard.com/f/2eG76Z9grx").is_err());
        assert!(file_slug("https://filesyard.com.evil.test/f/2eG76Z9grx").is_err());
        assert!(file_slug("https://filesyard.com/download/2eG76Z9grx").is_err());
        assert!(file_slug("https://filesyard.com/f/").is_err());
    }

    #[test]
    fn validates_the_signed_download_url() {
        assert!(is_download_url(
            "https://dl.filesyard.com/d/eyJ2IjoyLCJ0IjoiYWJjIn0.sig"
        ));
        assert!(is_download_url("https://filesyard.com/d/abc"));
        assert!(!is_download_url("http://dl.filesyard.com/d/abc"));
        assert!(!is_download_url("https://dl.filesyard.com.evil.test/d/abc"));
        assert_eq!(
            ticket_url(&json!({
                "success": true,
                "download_url": "https://dl.filesyard.com/d/token"
            }))
            .as_deref(),
            Some("https://dl.filesyard.com/d/token")
        );
        assert_eq!(
            ticket_url(&json!({
                "success": true,
                "download_url": "https://evil.test/d/token"
            })),
            None
        );
        assert_eq!(
            ticket_url(&json!({
                "success": false,
                "error": "page-used",
                "message": "This download page has expired."
            })),
            None
        );
    }

    #[test]
    fn collects_response_cookies() {
        use reqwest::header::HeaderValue;
        let mut headers = HeaderMap::new();
        headers.append("set-cookie", HeaderValue::from_static("XSRF-TOKEN=abc%3D; expires=Wed, 16 Dec 2026 01:00:00 GMT; path=/; secure"));
        headers.append("set-cookie", HeaderValue::from_static("filesyard_session=def; path=/; httponly"));
        let cookie = cookie_header(&headers).unwrap();
        assert!(cookie.contains("XSRF-TOKEN=abc%3D"));
        assert!(cookie.contains("filesyard_session=def"));
    }
}
