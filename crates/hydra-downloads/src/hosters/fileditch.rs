//! Fileditch file pages sit behind a WASM proof of work and fill the
//! download control with a signed link on a rotating host. A hidden browser
//! page passes both; SteamRip-hosted uploads redirect to the posting site
//! without a referer, so retry once with that uploader origin as referer.

use std::time::Duration;

use dom_query::Document;
use reqwest::Url;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::fuckingfast::{self, Browser};
use crate::errors::{DlError, DlResult, key};

const DOMAINS: [&str; 3] = ["fileditchfiles.st", "itsfileditchfiles.st", "fileditchfiles.me"];
const PAGE_TIMEOUT: Duration = Duration::from_secs(45);
const LINK_TIMEOUT: Duration = Duration::from_secs(15);
const PAGE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const DOWNLOAD_LINK_SELECTOR: &str = "div.controls a[download]";
const NOT_FOUND_SELECTOR: &str = "div.gone";

const PAGE_READY_SCRIPT: &str = r#"Boolean(
  document.querySelector("div.controls a[download]") ||
  document.querySelector("div.gone")
)"#;
const HTML_SCRIPT: &str = "document.documentElement ? document.documentElement.outerHTML : \"\"";
const LOCATION_SCRIPT: &str = "location.href";
const REQUEST_LINK_SCRIPT: &str = r#"(() => {
  const link = document.querySelector("div.controls a[download]");
  if (link) link.dispatchEvent(new PointerEvent("pointerenter"));
  return true;
})()"#;
const READ_LINK_SCRIPT: &str = r#"(() => {
  const link = document.querySelector("div.controls a[download]");
  return link ? link.getAttribute("href") : null;
})()"#;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Page {
    pub has_download_link: bool,
    pub not_found: bool,
}

fn unavailable() -> DlError {
    DlError::msg(key::HOSTER_UNLOCK_UNAVAILABLE)
}

/// HTTPS Fileditch file hosts and their subdomains.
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

/// The signed direct link rotates across hosts: accept only a clean HTTPS
/// public host (no credentials, IPs or local names).
pub fn is_direct_download_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    !host.is_empty()
        && host != "localhost"
        && !host.ends_with(".local")
        && host.parse::<std::net::IpAddr>().is_err()
}

pub fn parse_page(html: &str) -> Page {
    let document = Document::from(html);
    Page {
        has_download_link: document.try_select(DOWNLOAD_LINK_SELECTOR).is_some(),
        not_found: document.try_select(NOT_FOUND_SELECTOR).is_some(),
    }
}

async fn received<T>(receiver: oneshot::Receiver<T>, deadline: Instant) -> DlResult<T> {
    match tokio::time::timeout_at(deadline, receiver).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) | Err(_) => Err(unavailable()),
    }
}

async fn wait_for_page(browser: &dyn Browser, deadline: Instant) -> DlResult<()> {
    while Instant::now() < deadline {
        match received(browser.eval(PAGE_READY_SCRIPT.to_string()), deadline).await {
            Ok(Ok(json)) => {
                if serde_json::from_str::<Value>(&json)
                    .ok()
                    .and_then(|value| value.as_bool())
                    == Some(true)
                {
                    return Ok(());
                }
            }
            Ok(Err(_)) => {}
            Err(_) => break,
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

async fn request_link(browser: &dyn Browser, deadline: Instant) -> DlResult<String> {
    received(browser.eval(REQUEST_LINK_SCRIPT.to_string()), deadline)
        .await?
        .map_err(|_| unavailable())?;
    let link_deadline = deadline.min(Instant::now() + LINK_TIMEOUT);
    while Instant::now() < link_deadline {
        let json = match received(browser.eval(READ_LINK_SCRIPT.to_string()), link_deadline).await {
            Ok(Ok(json)) => json,
            _ => break,
        };
        if let Ok(value) = serde_json::from_str::<Value>(&json)
            && let Some(href) = value
                .as_str()
                .map(str::trim)
                .filter(|href| !href.is_empty())
        {
            return Ok(href.to_string());
        }
        tokio::time::sleep(PAGE_POLL_INTERVAL).await;
    }
    Err(unavailable())
}

async fn resolve(browser: &dyn Browser, uri: &str) -> DlResult<String> {
    let deadline = Instant::now() + PAGE_TIMEOUT;
    let page_url = uri.split('#').next().unwrap_or(uri).to_string();
    log::info!("[Fileditch] Starting download link extraction for: {uri}");

    match received(browser.load_early(page_url.clone()), deadline).await? {
        Ok(()) => {}
        Err(_) => return Err(unavailable()),
    }

    // Hotlink-protected uploads redirect to the posting site; retry from
    // there with that origin as the referer.
    if let Some(current) = read_location(browser, deadline).await
        && !is_host(&current)
    {
        let Some(origin) = uploader_origin(&current) else {
            return Err(unavailable());
        };
        log::info!("[Fileditch] Retrying with the uploader referer: {origin}");
        received(browser.load_with_origin_referer(page_url), deadline)
            .await?
            .map_err(|_| unavailable())?;
        if !wait_for_file_host(browser, deadline).await {
            log::error!("[Fileditch] Still redirected away from the file page.");
            return Err(unavailable());
        }
    }

    if wait_for_page(browser, deadline).await.is_err() {
        log::error!("[Fileditch] Page did not become readable.");
        return Err(unavailable());
    }
    let html = match read_html(browser, deadline).await {
        Ok(html) => html,
        Err(_) => {
            log::error!("[Fileditch] Page could not be read.");
            return Err(unavailable());
        }
    };
    let page = parse_page(&html);
    if page.not_found {
        return Err(DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
    }
    if !page.has_download_link {
        log::error!("[Fileditch] Download control is missing from the page.");
        return Err(unavailable());
    }

    let link = request_link(browser, deadline).await?;
    if !is_direct_download_url(&link) {
        log::error!("[Fileditch] Download request returned no usable direct link.");
        return Err(unavailable());
    }
    log::info!("[Fileditch] Successfully extracted direct link");
    Ok(link)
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
        return Err(DlError::msg("Invalid Fileditch URL"));
    }
    let browser = fuckingfast::browser().ok_or_else(unavailable)?;
    let _turn = fuckingfast::queue().lock().await;
    resolve_and_close(browser.as_ref(), uri).await
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;

    const PAGE_URL: &str = "https://fileditchfiles.st/balpha8/91a5fd8370b5ab6a24b6/Hydrant.Audit.part1.rar";
    const DIRECT_URL: &str = "https://signed.fileditch.test/MTc5NDc4ODMzMTpyZWRhY3RlZA/Hydrant.Audit.part1.rar";

    const FILE_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <title>Hydrant.Audit.part1.rar</title>
  </head>
  <body>
    <div class="wrap">
      <div id="v0563ca78f6ff94">
        <h1>Hydrant.Audit.part1.rar</h1>
        <p>0 downloads - 0 views - Uploaded November 15, 2026</p>
      </div>
      <div class="controls" id="c0563ca78f6ff94">
        <a
          class="btn btn-main"
          id="d0563ca78f6ff94"
          download=""
          rel="nofollow noopener"
          tabindex="0"
          >Download</a
        >
        <a
          href="https://abuse.fileditch.com/redacted/path/Hydrant.Audit.part1.rar"
          target="_blank"
          class="btn btn-alt"
          >Report</a
        >
      </div>
    </div>
  </body>
</html>"#;
    const NOT_FOUND_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <title>Hydrant.Audit.part1.rar</title>
  </head>
  <body>
    <div class="wrap">
      <div class="gone">
        <h2>The file is unavailable</h2>
        <p>We cannot reach this file right now.</p>
        <div class="gone-path">redacted/path/Hydrant.Audit.part1.rar</div>
      </div>
    </div>
  </body>
</html>"#;
    const DRIFT_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <title>Hydrant.Audit.part1.rar</title>
  </head>
  <body>
    <div class="wrap">
      <h1>Hydrant.Audit.part1.rar</h1>
      <p>The download controls have changed.</p>
    </div>
  </body>
</html>"#;

    struct FakeBrowser {
        current: Mutex<String>,
        locations: Mutex<VecDeque<String>>,
        html: String,
        link: Value,
        loaded: Mutex<Vec<(String, Option<String>)>>,
        requested: std::sync::atomic::AtomicBool,
        closed: AtomicUsize,
    }

    impl FakeBrowser {
        fn new(html: &str, link: Value, locations: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                current: Mutex::new(String::new()),
                locations: Mutex::new(locations.iter().map(|s| s.to_string()).collect()),
                html: html.to_string(),
                link,
                loaded: Mutex::new(Vec::new()),
                requested: std::sync::atomic::AtomicBool::new(false),
                closed: AtomicUsize::new(0),
            })
        }

        fn loaded(&self) -> Vec<(String, Option<String>)> {
            self.loaded.lock().unwrap().clone()
        }
    }

    fn answer<T: serde::Serialize>(value: T) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Ok(serde_json::to_string(&value).unwrap()));
        rx
    }

    impl Browser for FakeBrowser {
        fn load(&self, url: String) -> oneshot::Receiver<Result<(), String>> {
            self.loaded.lock().unwrap().push((url.clone(), None));
            let location = self.locations.lock().unwrap().pop_front().unwrap_or(url);
            *self.current.lock().unwrap() = location;
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Ok(()));
            rx
        }

        fn load_with_origin_referer(
            &self,
            url: String,
        ) -> oneshot::Receiver<Result<(), String>> {
            let referer = uploader_origin(&self.current.lock().unwrap());
            self.loaded.lock().unwrap().push((url.clone(), referer));
            *self.current.lock().unwrap() = url;
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Ok(()));
            rx
        }

        fn eval(&self, script: String) -> oneshot::Receiver<Result<String, String>> {
            if script.contains("location.href") {
                answer(self.current.lock().unwrap().clone())
            } else if script.contains("outerHTML") {
                answer(self.html.clone())
            } else if script.contains("getAttribute(\"href\")") {
                if self.link.is_null() {
                    let (tx, rx) = oneshot::channel();
                    let _ = tx.send(Err("no link".into()));
                    rx
                } else {
                    answer(self.link.clone())
                }
            } else if script.contains("pointerenter") {
                self.requested.store(true, Ordering::Relaxed);
                answer(true)
            } else if script.contains("div.gone") {
                answer(true)
            } else {
                answer(Value::Null)
            }
        }

        fn close(&self) {
            self.closed.fetch_add(1, Ordering::Relaxed);
        }

        fn close_when_idle(&self, _: Duration) {
            self.closed.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn reads_live_not_found_and_drift_pages() {
        assert_eq!(
            parse_page(FILE_HTML),
            Page {
                has_download_link: true,
                not_found: false,
            }
        );
        assert_eq!(
            parse_page(NOT_FOUND_HTML),
            Page {
                has_download_link: false,
                not_found: true,
            }
        );
        assert_eq!(
            parse_page(DRIFT_HTML),
            Page {
                has_download_link: false,
                not_found: false,
            }
        );
    }

    #[test]
    fn accepts_only_fileditch_hosts_and_safe_direct_links() {
        assert!(is_host(PAGE_URL));
        assert!(is_host("https://itsfileditchfiles.st/a/b/file.rar"));
        assert!(is_host("https://fileditchfiles.me/a/b/file.rar"));
        assert!(!is_host("https://fileditchfiles.st.evil.test/a/b/file.rar"));
        assert!(!is_host("https://fileditch.com/a/b/file.rar"));
        assert!(!is_host("http://fileditchfiles.st/a/b/file.rar"));

        assert!(is_direct_download_url(DIRECT_URL));
        for bad in [
            "http://signed.example.test/d/file.rar",
            "https://203.0.113.10/d/file.rar",
            "https://[::1]/d/file.rar",
            "https://intranet.local/d/file.rar",
            "https://user:secret@signed.example.test/d/file.rar",
        ] {
            assert!(!is_direct_download_url(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn resolves_through_the_hidden_browser_and_closes_it() {
        let fake = FakeBrowser::new(FILE_HTML, json!(DIRECT_URL), &[]);
        let page_url = format!("{PAGE_URL}#fragment");
        let url = resolve_and_close(fake.as_ref(), &page_url).await.unwrap();
        assert_eq!(url, DIRECT_URL);
        assert_eq!(fake.loaded(), vec![(PAGE_URL.to_string(), None)]);
        assert!(fake.requested.load(Ordering::Relaxed));
        assert_eq!(fake.closed.load(Ordering::Relaxed), 1);

        let error = download_url("https://example.com/file.rar")
            .await
            .unwrap_err();
        assert_eq!(error.message(), "Invalid Fileditch URL");
    }

    #[tokio::test]
    async fn reports_removed_and_unavailable_pages() {
        let missing = FakeBrowser::new(NOT_FOUND_HTML, json!(DIRECT_URL), &[]);
        let error = resolve_and_close(missing.as_ref(), PAGE_URL)
            .await
            .unwrap_err();
        assert_eq!(error.message(), key::HOSTER_UNLOCK_FILE_NOT_FOUND);
        assert_eq!(missing.closed.load(Ordering::Relaxed), 1);

        let drifted = FakeBrowser::new(DRIFT_HTML, json!(DIRECT_URL), &[]);
        let error = resolve_and_close(drifted.as_ref(), PAGE_URL)
            .await
            .unwrap_err();
        assert_eq!(error.message(), key::HOSTER_UNLOCK_UNAVAILABLE);

        for link in [
            Value::Null,
            json!("http://signed.example.test/d/file.rar"),
            json!("https://203.0.113.10/d/file.rar"),
            json!("https://[::1]/d/file.rar"),
            json!("https://intranet.local/d/file.rar"),
            json!("https://user:secret@signed.example.test/d/file.rar"),
        ] {
            let foreign = FakeBrowser::new(FILE_HTML, link, &[]);
            let error = resolve_and_close(foreign.as_ref(), PAGE_URL)
                .await
                .unwrap_err();
            assert_eq!(error.message(), key::HOSTER_UNLOCK_UNAVAILABLE);
            assert_eq!(foreign.closed.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn retries_with_the_uploader_referer_after_a_redirect() {
        let fake = FakeBrowser::new(
            FILE_HTML,
            json!(DIRECT_URL),
            &["https://steamrip.com/"],
        );
        let url = resolve_and_close(fake.as_ref(), PAGE_URL).await.unwrap();
        assert_eq!(url, DIRECT_URL);
        assert_eq!(
            fake.loaded(),
            vec![
                (PAGE_URL.to_string(), None),
                (PAGE_URL.to_string(), Some("https://steamrip.com".to_string())),
            ]
        );
        assert_eq!(fake.closed.load(Ordering::Relaxed), 1);
    }
}
