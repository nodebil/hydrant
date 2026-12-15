//! A hidden browser page for sources that need JavaScript or to get past a
//! site's challenge. The page opens on the first use and closes itself after
//! an idle while, so the app pays nothing when no source needs it.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use url::Url;

/// A desktop Chrome user agent: some sites' WAFs reject the app's own.
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// How long the page may take to load or run one script.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// How long the page stays open after a source lets go of it.
pub const IDLE_CLOSE: Duration = Duration::from_secs(60);

/// A hidden page in the app's webview. One page serves every source; its
/// methods are called from worker threads and block until the page answers.
pub trait Browser: Send + Sync {
    /// Opens the page if needed and loads `url`; only http(s) URLs on
    /// `allowed_hosts` (a host or its subdomains) may load.
    fn load(&self, url: &str, allowed_hosts: &[&str]) -> Result<(), String>;
    /// Runs `script` in the page; answers its JSON result as text.
    fn eval(&self, script: &str) -> Result<String, String>;
    /// Closes the page now.
    fn close(&self);
    /// Closes the page after `after` unless it is used again.
    fn close_when_idle(&self, after: Duration);
}

const HTML: &str = "document.documentElement ? document.documentElement.outerHTML : \"\"";

const CHALLENGE: &str = r##"(() => {
  const title = document.title || "";
  const body = document.body ? (document.body.innerText || "").slice(0, 4000) : "";
  const element = document.querySelector("#challenge-form, #cf-challenge-running, #cf-please-wait, .cf-browser-verification, [data-translate='checking_browser']");
  return Boolean(element) || /just a moment|checking your browser|verify you are human|attention required|you have been blocked|403 forbidden/i.test(title + "\n" + body);
})()"##;

static TURN: Mutex<()> = Mutex::new(());

/// One source's hold on the shared hidden page. Sources take turns; the page
/// opens on the first [`Session::navigate`] and stays open for
/// [`IDLE_CLOSE`] after this drops.
pub struct Session<'a> {
    browser: &'a dyn Browser,
    _turn: MutexGuard<'static, ()>,
}

impl<'a> Session<'a> {
    pub fn open(browser: &'a dyn Browser) -> Self {
        let turn = TURN.lock().unwrap_or_else(|error| error.into_inner());
        Self {
            browser,
            _turn: turn,
        }
    }

    /// Loads `url`; only http(s) URLs on `allowed_hosts` are allowed.
    pub fn navigate(&self, url: &str, allowed_hosts: &[&str]) -> Result<(), String> {
        let url = parse_http(url).ok_or("the page URL must use HTTP or HTTPS")?;
        if !host_allowed(url.host_str().unwrap_or_default(), allowed_hosts) {
            return Err("the page host is not allowed".into());
        }
        self.browser.load(url.as_str(), allowed_hosts)
    }

    pub fn evaluate(&self, script: &str) -> Result<Value, String> {
        let json = self.browser.eval(script)?;
        serde_json::from_str(&json).map_err(|error| format!("the page script failed: {error}"))
    }

    pub fn read_html(&self) -> Result<String, String> {
        self.evaluate(HTML)?
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "the page has no HTML".into())
    }

    pub fn detect_cloudflare(&self) -> bool {
        matches!(self.browser.eval(CHALLENGE).as_deref(), Ok("true"))
    }

    pub fn wait_for_selector(&self, selector: &str, timeout: Duration) -> Result<(), String> {
        let quoted = serde_json::to_string(selector).map_err(|error| error.to_string())?;
        self.wait_for(&format!("Boolean(document.querySelector({quoted}))"), timeout)
    }

    /// Polls `script` until it answers true; a Cloudflare challenge is
    /// reported as such instead of a plain timeout.
    pub fn wait_for(&self, script: &str, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            if matches!(self.browser.eval(script).as_deref(), Ok("true")) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250).min(left));
        }
        if self.detect_cloudflare() {
            Err("the page is behind a Cloudflare challenge".into())
        } else {
            Err("the page did not settle in time".into())
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.browser.close_when_idle(IDLE_CLOSE);
    }
}

/// An HTTP or HTTPS URL; anything else is `None`.
pub fn parse_http(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// `host` is one of `allowed` or a subdomain of one.
pub fn host_allowed(host: &str, allowed: &[&str]) -> bool {
    let host = host.to_ascii_lowercase();
    allowed.iter().any(|allowed| {
        let allowed = allowed.to_ascii_lowercase();
        host == allowed || host.ends_with(&format!(".{allowed}"))
    })
}

/// An HTTP(S) URL whose host is allowed.
pub fn url_allowed(value: &str, allowed: &[&str]) -> bool {
    parse_http(value).is_some_and(|url| host_allowed(url.host_str().unwrap_or_default(), allowed))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct Fake {
        loaded: Mutex<Option<String>>,
        html: String,
        challenge: bool,
        idle: Mutex<Option<Duration>>,
    }

    impl Fake {
        fn new(html: &str, challenge: bool) -> Self {
            Self {
                loaded: Mutex::new(None),
                html: html.into(),
                challenge,
                idle: Mutex::new(None),
            }
        }

        fn took_loaded(&self) -> Option<String> {
            self.loaded.lock().unwrap().take()
        }
    }

    impl Browser for Fake {
        fn load(&self, url: &str, _: &[&str]) -> Result<(), String> {
            *self.loaded.lock().unwrap() = Some(url.into());
            Ok(())
        }

        fn eval(&self, script: &str) -> Result<String, String> {
            if script == CHALLENGE {
                return Ok(self.challenge.to_string());
            }
            if script == HTML {
                return Ok(serde_json::json!(self.html).to_string());
            }
            Ok("false".into())
        }

        fn close(&self) {}

        fn close_when_idle(&self, after: Duration) {
            *self.idle.lock().unwrap() = Some(after);
        }
    }

    #[test]
    fn only_http_urls_on_allowed_hosts_navigate() {
        assert!(parse_http("javascript:alert(1)").is_none());
        assert!(parse_http("file:///C:/Windows/win.ini").is_none());
        assert!(host_allowed("cdn.steamrip.com", &["steamrip.com"]));
        assert!(!host_allowed("notsteamrip.com", &["steamrip.com"]));
        assert!(!host_allowed("steamrip.com.evil.test", &["steamrip.com"]));

        let fake = Fake::new("<html></html>", false);
        let session = Session::open(&fake);
        assert!(session.navigate("https://evil.test/", &["steamrip.com"]).is_err());
        assert!(fake.took_loaded().is_none());
        assert!(session.navigate("https://steamrip.com/game/", &["steamrip.com"]).is_ok());
        assert_eq!(fake.took_loaded().as_deref(), Some("https://steamrip.com/game/"));
    }

    #[test]
    fn reads_html_and_spot_cloudflare() {
        let fake = Fake::new("<html><body>Game</body></html>", false);
        {
            let session = Session::open(&fake);
            assert_eq!(session.read_html().unwrap(), "<html><body>Game</body></html>");
            assert!(!session.detect_cloudflare());
        }

        let fake = Fake::new("Just a moment...", true);
        let session = Session::open(&fake);
        assert!(session.wait_for("false", Duration::from_millis(1)).unwrap_err().contains("Cloudflare"));
    }

    #[test]
    fn a_session_closes_the_page_when_idle() {
        let fake = Fake::new("", false);
        {
            let _session = Session::open(&fake);
        }
        assert_eq!(*fake.idle.lock().unwrap(), Some(IDLE_CLOSE));
    }
}
