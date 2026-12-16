//! MegaDB: the file page names the post's origin in its referer, sets a
//! filehosting cookie and makes the download wait out a countdown before the
//! final link redirects to an fs*.megadb.xyz host.

use std::sync::{LazyLock, OnceLock};
use std::time::Duration;

use regex::Regex;
use reqwest::Url;
use reqwest::header::HeaderMap;
use reqwest::redirect::Policy;

use crate::errors::{DlError, DlResult, key};
use crate::user_agent;

const HOST: &str = "megadb.net";
const FILE_HOST_SUFFIX: &str = ".megadb.xyz";
/// MegaDB links come from SteamRip (the only source that uses this hoster).
const REFERERS: [&str; 1] = ["https://steamrip.com/"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const ATTEMPTS: usize = 2;

static FINAL_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"finalDownloadUrl\s*=\s*['"]([^'"]+)['"]"#).expect("MegaDB URL pattern")
});
static COUNTDOWN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"var\s+seconds\s*=\s*(\d+)").expect("MegaDB countdown pattern")
});

/// A MegaDB page on `https://megadb.net` (or a subdomain).
pub fn is_host(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https" && url.host_str().is_some_and(|host| host_allowed(host))
    })
}

fn host_allowed(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == HOST || host.ends_with(&format!(".{HOST}"))
}

/// A MegaDB file host: `https://fs*.megadb.xyz/...`.
pub fn is_file_host(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| {
                host.to_ascii_lowercase()
                    .trim_end_matches('.')
                    .ends_with(FILE_HOST_SUFFIX)
            })
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub pt: Option<String>,
    pub not_found: bool,
    pub referrer_error: bool,
    pub countdown: Duration,
}

/// Reads the file page (or its error pages).
pub fn parse_page(html: &str) -> Page {
    let seconds = COUNTDOWN
        .captures(html)
        .and_then(|found| found[1].parse::<u64>().ok())
        .unwrap_or(10)
        .clamp(10, 30);
    let lower = html.to_ascii_lowercase();
    Page {
        pt: FINAL_URL
            .captures(html)
            .map(|found| found[1].to_string()),
        not_found: ["file not found", "no longer available", "has been removed"]
            .iter()
            .any(|phrase| lower.contains(phrase)),
        referrer_error: lower.contains("referrer not allowed"),
        countdown: Duration::from_secs(seconds),
    }
}

fn page_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie = headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    (!cookie.is_empty()).then_some(cookie)
}

fn redirect_target(pt: &str, location: &str) -> Option<String> {
    let target = Url::parse(pt).ok()?.join(location).ok()?;
    is_file_host(target.as_str()).then(|| target.to_string())
}

fn no_redirect() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(user_agent::browser())
            .connect_timeout(Duration::from_secs(20))
            .redirect(Policy::none())
            .build()
            .expect("MegaDB client")
    })
}

/// The file link when this referer is approved, `None` when it is not (or
/// the page was not the file page); a removed file is an error at once.
async fn resolve_with_referer(uri: &str, referer: &str) -> DlResult<Option<String>> {
    let response = super::client()
        .get(uri)
        .header("User-Agent", user_agent::browser())
        .header("Referer", referer)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await?;
    let cookie = page_cookie(response.headers());
    let page = parse_page(&response.text().await?);
    // The error page contains both strings; a wrong referer must try the next
    // origin, not report a removed file.
    if page.referrer_error {
        return Ok(None);
    }
    if page.not_found {
        return Err(DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
    }
    let (Some(pt), Some(cookie)) = (page.pt, cookie) else {
        return Ok(None);
    };
    if !is_host(&pt) {
        log::warn!("[MegaDB] Ignoring a download token on an unexpected host.");
        return Ok(None);
    }
    tokio::time::sleep(page.countdown + Duration::from_secs(2)).await;
    let response = no_redirect()
        .get(&pt)
        .header("User-Agent", user_agent::browser())
        .header("Referer", referer)
        .header("Cookie", cookie)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await?;
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok());
    Ok(response.status().is_redirection()
        .then_some(location)
        .flatten()
        .and_then(|location| redirect_target(&pt, location)))
}

pub async fn download_url(uri: &str) -> DlResult<String> {
    if !is_host(uri) {
        return Err(DlError::msg("Invalid MegaDB URL"));
    }
    for _ in 0..ATTEMPTS {
        for referer in REFERERS {
            if let Some(url) = resolve_with_referer(uri, referer).await? {
                return Ok(url);
            }
        }
    }
    log::error!("[MegaDB] No approved referer or download link was found.");
    Err(DlError::msg(key::HOSTER_UNLOCK_UNAVAILABLE))
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    const PAGE_URL: &str = "https://megadb.net/89bf12c47dbe5b69";
    const PT_URL: &str = "https://megadb.net/89bf12c47dbe5b69?pt=redacted";
    const FILE_URL: &str =
        "https://fs12.megadb.xyz/89bf12c47dbe5b69/FTL-Faster-Than-Light-SteamRIP.com.rar";

    const FILE_PAGE: &str = r#"<html><body>
        <h1>FTL.rar</h1>
        <script>
            var seconds = 10;
            var finalDownloadUrl = "https://megadb.net/89bf12c47dbe5b69?pt=redacted";
        </script>
    </body></html>"#;

    #[test]
    fn reads_the_token_and_countdown() {
        let page = parse_page(FILE_PAGE);
        assert_eq!(
            page,
            Page {
                pt: Some(PT_URL.into()),
                not_found: false,
                referrer_error: false,
                countdown: Duration::from_secs(10),
            }
        );
        assert_eq!(
            parse_page("<script>var seconds = 3;</script>").countdown,
            Duration::from_secs(10)
        );
        assert_eq!(
            parse_page("<script>var seconds = 99;</script>").countdown,
            Duration::from_secs(30)
        );
        assert_eq!(
            parse_page(r#"<script>var finalDownloadUrl = 'https://megadb.net/x?pt=1';</script>"#)
                .pt
                .as_deref(),
            Some("https://megadb.net/x?pt=1")
        );
    }

    #[test]
    fn only_requests_download_tokens_on_megadb() {
        assert!(is_host(PT_URL));
        assert!(!is_host("https://evil.test/89bf12c47dbe5b69?pt=redacted"));
        assert!(!is_host("http://megadb.net/89bf12c47dbe5b69?pt=redacted"));
        assert_eq!(REFERERS, ["https://steamrip.com/"]);
    }

    #[test]
    fn recognizes_the_error_pages() {
        let not_found = parse_page("<h1>FILE NOT FOUND</h1><p>This file is no longer available.</p>");
        assert!(not_found.not_found);
        assert!(!not_found.referrer_error);
        let referrer = parse_page(
            "<h1>FILE NOT FOUND</h1><p>The file does not exist.</p><p>Referrer not allowed.</p>",
        );
        assert!(referrer.referrer_error && referrer.not_found);
    }

    #[test]
    fn accepts_only_megadb_hosts_and_file_hosts() {
        assert!(is_host(PAGE_URL));
        assert!(!is_host("http://megadb.net/89bf12c47dbe5b69"));
        assert!(!is_host("https://megadb.net.evil.test/89bf12c47dbe5b69"));
        assert!(!is_host("https://evil.test/megadb.net/"));

        assert!(is_file_host(FILE_URL));
        assert!(!is_file_host(PAGE_URL));
        assert!(!is_file_host("http://fs12.megadb.xyz/89bf12c47dbe5b69/file.rar"));
        assert!(!is_file_host("https://fs12.megadb.xyz.evil.test/file.rar"));
    }

    #[test]
    fn redirects_only_to_megadb_file_hosts() {
        assert_eq!(redirect_target(PT_URL, FILE_URL).as_deref(), Some(FILE_URL));
        assert_eq!(
            redirect_target("https://megadb.net/x", "/local/path").as_deref(),
            None
        );
        assert_eq!(
            redirect_target(PT_URL, "https://megadb.net/other").as_deref(),
            None
        );
        assert_eq!(
            redirect_target(PT_URL, "https://evil.test/file.rar").as_deref(),
            None
        );
    }

    #[tokio::test]
    async fn rejects_unsupported_urls_before_fetching() {
        let error = download_url("https://megadb.net.evil.test/abc")
            .await
            .unwrap_err();
        assert_eq!(error.message(), "Invalid MegaDB URL");
    }

    #[test]
    fn keeps_the_cookie_pairs_from_the_page() {
        let mut headers = HeaderMap::new();
        headers.append("set-cookie", HeaderValue::from_static("filehosting=abc; Path=/; HttpOnly"));
        headers.append("set-cookie", HeaderValue::from_static("other=1; Path=/"));
        assert_eq!(page_cookie(&headers).as_deref(), Some("filehosting=abc; other=1"));
        assert_eq!(page_cookie(&HeaderMap::new()), None);
    }
}
