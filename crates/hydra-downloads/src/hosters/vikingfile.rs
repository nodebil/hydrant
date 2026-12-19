//! VikingFile's free file page: a hidden browser page resolves the link after
//! its non-interactive Turnstile check.

use std::time::Duration;

use dom_query::Document;
use reqwest::Url;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::fuckingfast::{self, Browser};
use crate::errors::{DlError, DlResult, key};

const DOMAINS: [&str; 3] = ["vikingfile.com", "vik1ngfile.site", "vik1ngf1le.online"];
const PAGE_TIMEOUT: Duration = Duration::from_secs(45);
const PAGE_POLL_INTERVAL: Duration = Duration::from_millis(200);

const PAGE_READY_SCRIPT: &str = r##"(() => {
  if (document.title === "File not found") return true;
  if (document.querySelector("a#download-link[href]")) return true;
  const link = document.querySelector("#download-link");
  return Boolean(link && (link.textContent || "").trim().startsWith("Error"));
})()"##;
const HTML_SCRIPT: &str = "document.documentElement ? document.documentElement.outerHTML : \"\"";

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Page {
    pub download_url: Option<String>,
    pub not_found: bool,
    pub error: bool,
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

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

/// The direct link, or a removed/waiting/error page.
pub fn parse_page(html: &str) -> Page {
    let document = Document::from(html);
    let title = collapse(&document.select("title").text());
    let link = document.try_select("a#download-link");
    let download_url = link
        .as_ref()
        .and_then(|link| link.first().attr("href"))
        .map(|href| href.trim().to_string())
        .filter(|href| !href.is_empty());
    let error = link
        .as_ref()
        .is_some_and(|link| collapse(&link.first().text()).starts_with("Error"));
    Page {
        download_url,
        not_found: title == "File not found",
        error,
    }
}

fn unavailable() -> DlError {
    DlError::msg(key::HOSTER_UNLOCK_UNAVAILABLE)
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

async fn read_html(browser: &dyn Browser, deadline: Instant) -> DlResult<String> {
    let json = received(browser.eval(HTML_SCRIPT.to_string()), deadline)
        .await?
        .map_err(|_| unavailable())?;
    serde_json::from_str::<String>(&json).map_err(|_| unavailable())
}

async fn resolve(browser: &dyn Browser, uri: &str) -> DlResult<String> {
    let deadline = Instant::now() + PAGE_TIMEOUT;
    let page_url = uri.split('#').next().unwrap_or(uri).to_string();
    log::info!("[VikingFile] Starting download link extraction for: {uri}");
    match received(browser.load_early(page_url.clone()), deadline).await? {
        Ok(()) => {}
        Err(_) => return Err(unavailable()),
    }
    wait_for_page(browser, deadline).await?;
    let html = read_html(browser, deadline).await?;
    let page = parse_page(&html);
    if page.not_found {
        return Err(DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
    }
    if page.error {
        log::error!("[VikingFile] The page reported an error.");
        return Err(unavailable());
    }
    match page
        .download_url
        .as_deref()
        .and_then(|href| direct_url(&page_url, href))
    {
        Some(url) => {
            log::info!("[VikingFile] Successfully extracted direct link");
            Ok(url)
        }
        None => {
            log::error!("[VikingFile] Download link is missing or unsafe.");
            Err(unavailable())
        }
    }
}

fn direct_url(page_url: &str, href: &str) -> Option<String> {
    let url = Url::parse(page_url).ok()?.join(href.trim()).ok()?;
    is_host(url.as_str()).then(|| url.to_string())
}

pub async fn download_url(uri: &str) -> DlResult<String> {
    if !is_host(uri) {
        return Err(DlError::msg("Invalid VikingFile URL"));
    }
    let browser = fuckingfast::browser().ok_or_else(unavailable)?;
    let _turn = fuckingfast::queue().lock().await;
    let result = resolve(browser.as_ref(), uri).await;
    match &result {
        Ok(_) => browser.close_when_idle(fuckingfast::WINDOW_IDLE_CLOSE),
        Err(_) => browser.close(),
    }
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const PAGE_URL: &str = "https://vikingfile.com/f/redacted123";
    const DIRECT_URL: &str = "https://vikingfile.com/d/redacted123/Hydrant.Audit.part1.rar";

    const FILE_HTML: &str = r#"<!doctype html>
<html><head><title>Hydrant.Audit.part1.rar</title></head>
<body><h1>Hydrant.Audit.part1.rar</h1><p>1.24 GB</p>
<a id="download-link" rel="noopener noreferrer" class="button"
   href="https://vikingfile.com/d/redacted123/Hydrant.Audit.part1.rar">Download</a>
</body></html>"#;

    const DRIFT_HTML: &str = r#"<!doctype html>
<html><head><title>Hydrant.Audit.part1.rar</title></head>
<body><h1>Hydrant.Audit.part1.rar</h1>
<a id="download-link">Generating download link </a></body></html>"#;

    const ERROR_HTML: &str = r#"<!doctype html>
<html><head><title>Hydrant.Audit.part1.rar</title></head>
<body><h1>Hydrant.Audit.part1.rar</h1>
<a id="download-link">Error : File is temporarily unavailable</a></body></html>"#;

    const NOT_FOUND_HTML: &str = r#"<!doctype html>
<html><head><title>File not found</title></head>
<body><h1>File not found</h1></body></html>"#;

    #[test]
    fn parses_the_file_and_error_pages() {
        assert_eq!(
            parse_page(FILE_HTML),
            Page {
                download_url: Some(DIRECT_URL.into()),
                not_found: false,
                error: false,
            }
        );
        assert_eq!(
            parse_page(NOT_FOUND_HTML),
            Page {
                download_url: None,
                not_found: true,
                error: false,
            }
        );
        assert_eq!(
            parse_page(DRIFT_HTML),
            Page {
                download_url: None,
                not_found: false,
                error: false,
            }
        );
        assert_eq!(
            parse_page(ERROR_HTML),
            Page {
                download_url: None,
                not_found: false,
                error: true,
            }
        );
    }

    #[test]
    fn accepts_only_https_vikingfile_hosts() {
        assert!(is_host(PAGE_URL));
        assert!(is_host("https://vik1ngfile.site/f/redacted123"));
        assert!(is_host("https://vik1ngf1le.online/f/redacted123"));
        assert!(!is_host("https://vikingfile.com.evil.test/f/redacted123"));
        assert!(!is_host("http://vikingfile.com/f/redacted123"));
        assert!(!is_host("https://example.com/f/redacted123"));
        assert_eq!(
            direct_url(PAGE_URL, "/d/redacted123/Hydrant.Audit.part1.rar").as_deref(),
            Some(DIRECT_URL)
        );
        assert_eq!(direct_url(PAGE_URL, "https://example.com/d/file.rar"), None);
        assert_eq!(direct_url(PAGE_URL, "http://vikingfile.com/d/file.rar"), None);
    }

    struct FakeBrowser {
        html: String,
        closed: AtomicUsize,
    }

    impl Browser for FakeBrowser {
        fn load(&self, _: String) -> oneshot::Receiver<Result<(), String>> {
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Ok(()));
            rx
        }

        fn eval(&self, script: String) -> oneshot::Receiver<Result<String, String>> {
            let (tx, rx) = oneshot::channel();
            let value = if script.contains("outerHTML") {
                serde_json::json!(self.html).to_string()
            } else {
                "true".into()
            };
            let _ = tx.send(Ok(value));
            rx
        }

        fn close(&self) {
            self.closed.fetch_add(1, Ordering::Relaxed);
        }

        fn close_when_idle(&self, _: Duration) {
            self.closed.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn resolves_through_the_hidden_browser_and_closes_it() {
        let fake = Arc::new(FakeBrowser {
            html: FILE_HTML.into(),
            closed: AtomicUsize::new(0),
        });
        fuckingfast::set_browser(fake.clone());
        let url = download_url(&format!("{PAGE_URL}#fragment")).await.unwrap();
        assert_eq!(url, DIRECT_URL);
        assert_eq!(fake.closed.load(Ordering::Relaxed), 1);

        let error = download_url("https://example.com/f/redacted123")
            .await
            .unwrap_err();
        assert_eq!(error.message(), "Invalid VikingFile URL");
    }
}
