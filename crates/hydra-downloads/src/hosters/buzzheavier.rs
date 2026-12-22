//! Buzzheavier file pages sit behind Cloudflare; a hidden browser page
//! passes it, reads the signed download path from the download button, and
//! requests it with HX-Request. The signed direct URL arrives in HX-Redirect.
//! Referer-protected files first redirect to the uploader's site; the retry
//! sends that site as the referer.

use std::time::Duration;

use dom_query::Document;
use reqwest::Url;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::fuckingfast::{self, Browser};
use crate::errors::{DlError, DlResult, key};

const DOMAINS: [&str; 3] = ["buzzheavier.com", "bzzhr.to", "bzzhr.co"];
const PAGE_TIMEOUT: Duration = Duration::from_secs(45);
const PAGE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const LINK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_BUTTON_SELECTOR: &str = "a.download-btn[hx-get]";
const NOT_FOUND_SELECTOR: &str = r#"[hx-get="/notfound/recovery"]"#;

const PAGE_READY_SCRIPT: &str = r#"(() => {
  if (document.querySelector('a.download-btn[hx-get]')) return true;
  if (document.querySelector('[hx-get="/notfound/recovery"]')) return true;
  return false;
})()"#;
const HTML_SCRIPT: &str = "document.documentElement ? document.documentElement.outerHTML : \"\"";
const LOCATION_SCRIPT: &str = "location.href";
const READ_LINK_SCRIPT: &str = "window.__hydraBuzzheavierLink ?? null";

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Page {
    pub download_path: Option<String>,
    pub not_found: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkResponse {
    status: u16,
    redirect: Option<String>,
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unavailable() -> DlError {
    DlError::msg(key::HOSTER_UNLOCK_UNAVAILABLE)
}

/// HTTPS Buzzheavier hosts and their subdomains (the direct link is on one).
pub fn is_host(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| {
                let host = host.to_ascii_lowercase();
                DOMAINS
                    .iter()
                    .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
            })
    })
}

/// Only an HTTPS uploader origin is used as the retry referer.
fn uploader_origin(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

pub fn parse_page(html: &str) -> Page {
    let document = Document::from(html);
    let download_path = document
        .try_select(DOWNLOAD_BUTTON_SELECTOR)
        .and_then(|button| button.first().attr("hx-get").map(|value| value.trim().to_string()))
        .filter(|path| path.starts_with('/') && !path.starts_with("//"));
    if let Some(download_path) = download_path {
        return Page {
            download_path: Some(download_path),
            not_found: false,
        };
    }
    let title = collapse(&document.select("title").text());
    let not_found = title.eq_ignore_ascii_case("not found")
        || document.try_select(NOT_FOUND_SELECTOR).is_some()
        || document
            .select("body")
            .text()
            .to_lowercase()
            .contains("returned to the void");
    Page {
        download_path: None,
        not_found,
    }
}

fn request_direct_link_script(path: &str) -> String {
    let quoted = serde_json::to_string(path).unwrap_or_default();
    format!(
        r#"(() => {{
  window.__hydraBuzzheavierLink = null;
  fetch({quoted}, {{
    method: "GET",
    headers: {{ "HX-Request": "true" }},
  }}).then(
    (response) => {{ window.__hydraBuzzheavierLink = {{ status: response.status, redirect: response.headers.get("HX-Redirect") }}; }},
    () => {{ window.__hydraBuzzheavierLink = {{ status: 0, redirect: null }}; }}
  );
  return true;
}})()"#
    )
}

fn parse_link_response(value: &Value) -> Option<LinkResponse> {
    Some(LinkResponse {
        status: value.get("status")?.as_u64()?.try_into().ok()?,
        redirect: value
            .get("redirect")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

async fn received<T>(receiver: oneshot::Receiver<T>, deadline: Instant) -> DlResult<T> {
    match tokio::time::timeout_at(deadline, receiver).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) | Err(_) => Err(unavailable()),
    }
}

/// Waits for the file page. Some hosts redirect to the uploader only after
/// their bot check: that address is returned instead.
async fn wait_for_page(browser: &dyn Browser, deadline: Instant) -> DlResult<Option<String>> {
    while Instant::now() < deadline {
        match received(browser.eval(PAGE_READY_SCRIPT.to_string()), deadline).await {
            Ok(Ok(json)) => {
                if serde_json::from_str::<Value>(&json)
                    .ok()
                    .and_then(|value| value.as_bool())
                    == Some(true)
                {
                    return Ok(None);
                }
            }
            Ok(Err(_)) => {}
            Err(_) => break,
        }
        if let Some(current) = read_location(browser, deadline).await
            && !is_host(&current)
        {
            return Ok(Some(current));
        }
        tokio::time::sleep(PAGE_POLL_INTERVAL).await;
    }
    Err(unavailable())
}

async fn read_location(browser: &dyn Browser, deadline: Instant) -> Option<String> {
    let until = deadline.min(Instant::now() + Duration::from_secs(3));
    loop {
        if let Ok(Ok(json)) = received(browser.eval(LOCATION_SCRIPT.to_string()), until).await
            && let Ok(location) = serde_json::from_str::<String>(&json)
            && !location.is_empty()
            && location != "about:blank"
        {
            return Some(location);
        }
        if Instant::now() >= until {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// After the referer retry, wait briefly for the file host to become the
/// current page; a late navigation event from the uploader must not fail it.
async fn wait_for_file_host(browser: &dyn Browser, deadline: Instant) -> bool {
    let until = deadline.min(Instant::now() + Duration::from_secs(5));
    loop {
        if let Some(location) = read_location(browser, until).await
            && is_host(&location)
        {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn read_html(browser: &dyn Browser, deadline: Instant) -> DlResult<String> {
    let json = received(browser.eval(HTML_SCRIPT.to_string()), deadline)
        .await?
        .map_err(|_| unavailable())?;
    serde_json::from_str::<String>(&json).map_err(|_| unavailable())
}

async fn request_link(
    browser: &dyn Browser,
    path: &str,
    deadline: Instant,
) -> DlResult<LinkResponse> {
    received(browser.eval(request_direct_link_script(path)), deadline)
        .await?
        .map_err(|_| unavailable())?;
    let link_deadline = deadline.min(Instant::now() + LINK_TIMEOUT);
    while Instant::now() < link_deadline {
        let json = received(browser.eval(READ_LINK_SCRIPT.to_string()), link_deadline)
            .await?
            .map_err(|_| unavailable())?;
        if let Ok(value) = serde_json::from_str::<Value>(&json)
            && !value.is_null()
        {
            return parse_link_response(&value).ok_or_else(unavailable);
        }
        tokio::time::sleep(PAGE_POLL_INTERVAL).await;
    }
    Err(unavailable())
}

async fn resolve(browser: &dyn Browser, uri: &str) -> DlResult<String> {
    let deadline = Instant::now() + PAGE_TIMEOUT;
    let page_url = uri.split('#').next().unwrap_or(uri).to_string();
    log::info!("[Buzzheavier] Starting download link extraction for: {uri}");

    match received(browser.load_early(page_url.clone()), deadline).await? {
        Ok(()) => {}
        Err(_) => return Err(unavailable()),
    }

    // Referer-protected files redirect to the site that posted them; retry
    // from there with that origin as the referer.
    let mut left = wait_for_page(browser, deadline).await;
    if let Ok(Some(current)) = &left {
        let Some(origin) = uploader_origin(current) else {
            log::error!("[Buzzheavier] The page could not be opened.");
            return Err(unavailable());
        };
        log::info!("[Buzzheavier] Retrying with the uploader referer: {origin}");
        received(browser.load_with_origin_referer(page_url), deadline)
            .await?
            .map_err(|_| unavailable())?;
        if wait_for_file_host(browser, deadline).await {
            left = wait_for_page(browser, deadline).await;
        }
    }
    match left {
        Ok(None) => {}
        Ok(Some(_)) => {
            log::error!("[Buzzheavier] Still redirected away from the file page.");
            return Err(unavailable());
        }
        Err(error) => {
            let shown = fuckingfast::shown_page(browser).await;
            log::error!("[Buzzheavier] Page did not become readable. It shows: {shown}");
            return Err(error);
        }
    }
    let html = match read_html(browser, deadline).await {
        Ok(html) => html,
        Err(_) => {
            log::error!("[Buzzheavier] Page could not be read.");
            return Err(unavailable());
        }
    };
    let page = parse_page(&html);
    if page.not_found {
        return Err(DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
    }
    let Some(download_path) = page.download_path else {
        log::error!("[Buzzheavier] Download button is missing from the page.");
        return Err(unavailable());
    };

    let response = request_link(browser, &download_path, deadline).await?;
    let Some(url) = response.redirect.filter(|url| is_host(url)) else {
        log::error!(
            "[Buzzheavier] Download request returned no usable link (HTTP {}).",
            response.status
        );
        return Err(unavailable());
    };
    log::info!("[Buzzheavier] Successfully extracted direct link");
    Ok(url)
}

async fn resolve_and_close(browser: &dyn Browser, uri: &str) -> DlResult<String> {
    let result = resolve(browser, uri).await;
    match &result {
        Ok(_) => browser.close_when_idle(fuckingfast::WINDOW_IDLE_CLOSE),
        Err(_) => browser.close(),
    }
    result
}

pub async fn download_url(uri: &str) -> DlResult<String> {
    if !is_host(uri) {
        return Err(DlError::msg("Invalid Buzzheavier URL"));
    }
    let browser = fuckingfast::browser().ok_or_else(unavailable)?;
    let _turn = fuckingfast::queue().lock().await;
    resolve_and_close(browser.as_ref(), uri).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE_URL: &str = "https://buzzheavier.com/redacted123";

    const FILE_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <title>Hydrant.Audit.part1.rar</title>
  </head>
  <body>
    <h1>Hydrant.Audit.part1.rar</h1>
    <p>0 downloads - 0 views - Uploaded November 15, 2026</p>
    <div class="download-row">
      <a
        class="download-btn gay-button"
        hx-get="/redacted123/download?t=MTc5NDcwMTU5NjgzMg.redacted"
        onclick="copyDownloadLink('/redacted123/download?t=MTc5NDcwMTU5NjgzMg.redacted')"
        >Download File</a
      >
      <a
        class="download-btn gay-button"
        hx-get="/redacted123/download?t=MTc5NDcwMTU5NjgzMg.redacted&amp;alt=true"
        >Slow? Try mirror 2</a
      >
    </div>
  </body>
</html>"#;
    const NOT_FOUND_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <title>Not Found</title>
  </head>
  <body>
    <h1>Not Found</h1>
    <p>Whatever lived here has returned to the void.</p>
    <a hx-get="/notfound/recovery">Try recovering this file</a>
  </body>
</html>"#;
    const DRIFT_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <title>A file</title>
  </head>
  <body>
    <h1>A file</h1>
    <p>The download controls have changed.</p>
  </body>
</html>"#;

    #[test]
    fn reads_live_not_found_and_drift_pages() {
        let page = parse_page(FILE_HTML);
        assert_eq!(
            page.download_path.as_deref(),
            Some("/redacted123/download?t=MTc5NDcwMTU5NjgzMg.redacted")
        );
        assert!(!page.not_found);

        let not_found = parse_page(NOT_FOUND_HTML);
        assert_eq!(not_found.download_path, None);
        assert!(not_found.not_found);

        let drifted = parse_page(DRIFT_HTML);
        assert_eq!(drifted.download_path, None);
        assert!(!drifted.not_found);
    }

    #[test]
    fn accepts_only_https_buzzheavier_hosts() {
        assert!(is_host(PAGE_URL));
        assert!(is_host("https://bzzhr.to/kgze9ln1colu"));
        assert!(is_host("https://ts.bzzhr.co/d/redacted123?v=redacted"));
        assert!(!is_host("https://buzzheavier.com.evil.test/file"));
        assert!(!is_host("http://ts.buzzheavier.com/d/x"));
        assert!(!is_host("https://example.com/file"));
        assert_eq!(
            uploader_origin("https://steamrip.com/game/").as_deref(),
            Some("https://steamrip.com")
        );
        assert_eq!(uploader_origin("http://steamrip.com/"), None);
    }
}
