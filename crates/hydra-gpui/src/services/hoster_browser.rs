//! FuckingFast's hidden page: a hidden webview host (webview_host.rs) with
//! its own "persist:hydra-fuckingfast" profile and new windows denied.
//! hydra-downloads drives it through the `Browser` trait to pass
//! FuckingFast's Cloudflare check and read the download link; the file
//! itself downloads without it.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{App, Task};
use hydra_downloads::hosters::fuckingfast::Browser;
use tokio::sync::oneshot;

use super::webview_host::{self, Host, Spec};
use crate::ui_thread;

type Job = Box<dyn FnOnce(Option<&Host>)>;

thread_local! {
    static OPEN: RefCell<Option<Host>> = const { RefCell::new(None) };
    /// Work waiting for the webview to be created.
    static WAITING: RefCell<Option<Vec<Job>>> = const { RefCell::new(None) };
    /// The navigation whose load is awaited.
    static LOADING: RefCell<Option<oneshot::Sender<Result<(), String>>>> = const { RefCell::new(None) };
    /// Whether the load answers on document commit instead of load finish.
    static EARLY: RefCell<bool> = const { RefCell::new(false) };
    static IDLE: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
    static DATA_DIR: RefCell<PathBuf> = const { RefCell::new(PathBuf::new()) };
}

/// The webview the downloads crate talks to (calls hop to the UI thread).
struct WebviewBrowser;

impl Browser for WebviewBrowser {
    fn load(&self, url: String) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        ui_thread::invoke(move |cx| load(url, tx, cx));
        rx
    }

    fn load_early(&self, url: String) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        ui_thread::invoke(move |cx| load_mode(url, true, tx, cx));
        rx
    }

    fn load_with_origin_referer(
        &self,
        url: String,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        ui_thread::invoke(move |cx| load_with_origin_referer(url, tx, cx));
        rx
    }

    fn eval(&self, script: String) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        ui_thread::invoke(move |cx| eval(script, tx, cx));
        rx
    }

    fn close(&self) {
        ui_thread::invoke(close);
    }

    fn close_when_idle(&self, after: Duration) {
        ui_thread::invoke(move |cx| {
            let task = cx.spawn(async move |cx| {
                cx.background_executor().timer(after).await;
                let _ = cx.update(close);
            });
            IDLE.with(|i| *i.borrow_mut() = Some(task));
        });
    }
}

/// Installs the browser.
pub fn init(user_data: &Path) {
    // a "persist:<name>" profile lives in <userData>/Partitions/<name>
    let partition = hydra_downloads::hosters::fuckingfast::PARTITION
        .trim_start_matches("persist:")
        .to_string();
    DATA_DIR.with(|d| *d.borrow_mut() = user_data.join("Partitions").join(partition));
    hydra_downloads::hosters::fuckingfast::set_browser(Arc::new(WebviewBrowser));
}

/// Runs `job` with the webview, creating it first if needed.
fn with_webview(job: impl FnOnce(Option<&Host>) + 'static, cx: &mut App) {
    IDLE.with(|i| i.borrow_mut().take());
    if OPEN.with(|o| o.borrow().is_some()) {
        OPEN.with(|o| job(o.borrow().as_ref()));
        return;
    }
    let creating = WAITING.with(|w| {
        let mut w = w.borrow_mut();
        match w.as_mut() {
            Some(queue) => {
                queue.push(Box::new(job));
                true
            }
            None => {
                *w = Some(vec![Box::new(job)]);
                false
            }
        }
    });
    if !creating {
        create(cx);
    }
}

fn create(cx: &mut App) {
    let spec = Spec {
        title: hydrant::NAME.into(),
        size: (800.0, 600.0),
        hidden: true,
        overlay: false,
        screen: None,
        surface: "hoster_page",
        profile: Some(DATA_DIR.with(|d| d.borrow().clone())),
        on_closed: None,
    };
    webview_host::create(
        spec,
        Box::new(|builder| {
            builder
                .with_url("about:blank")
                .with_devtools(false)
                // new windows are denied
                .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
                .with_on_page_load_handler(|event, url| {
                    // the starting about:blank isn't the page a load waits for
                    if url == "about:blank" {
                        return;
                    }
                    let early = EARLY.with(|e| *e.borrow());
                    let ready = match event {
                        wry::PageLoadEvent::Started => early,
                        wry::PageLoadEvent::Finished => !early,
                    };
                    if ready {
                        ui_thread::invoke(|_| {
                            if let Some(tx) = LOADING.with(|l| l.borrow_mut().take()) {
                                let _ = tx.send(Ok(()));
                            }
                        });
                    }
                })
        }),
        cx,
        |result, _cx| finish_creating(result),
    );
}

fn finish_creating(result: Result<Host, String>) {
    match result {
        Ok(host) => OPEN.with(|o| *o.borrow_mut() = Some(host)),
        Err(error) => log::error!("[FuckingFast] Could not open the hoster page: {error}"),
    }
    let jobs = WAITING.with(|w| w.borrow_mut().take()).unwrap_or_default();
    OPEN.with(|o| {
        let open = o.borrow();
        for job in jobs {
            job(open.as_ref());
        }
    });
}

/// Load `url`: answers once the page finished loading, or at document
/// commit when `early` is set.
fn load_mode(url: String, early: bool, tx: oneshot::Sender<Result<(), String>>, cx: &mut App) {
    with_webview(
        move |open| {
            let Some(open) = open else {
                let _ = tx.send(Err("The hoster page could not be opened.".into()));
                return;
            };
            LOADING.with(|l| *l.borrow_mut() = Some(tx));
            EARLY.with(|e| *e.borrow_mut() = early);
            if let Err(error) = open.webview.load_url(&url)
                && let Some(tx) = LOADING.with(|l| l.borrow_mut().take())
            {
                let _ = tx.send(Err(error.to_string()));
            }
        },
        cx,
    );
}

/// Load `url`: answers once the page finished loading.
fn load(url: String, tx: oneshot::Sender<Result<(), String>>, cx: &mut App) {
    load_mode(url, false, tx, cx);
}

/// Follow `url` with the current page's origin as the Referer: WebView2's
/// navigation headers drop the Referer and pages can send a same-origin
/// Referrer-Policy, so click a link whose referrer policy overrides both.
fn load_with_origin_referer(
    url: String,
    tx: oneshot::Sender<Result<(), String>>,
    cx: &mut App,
) {
    with_webview(
        move |open| {
            let Some(open) = open else {
                let _ = tx.send(Err("The hoster page could not be opened.".into()));
                return;
            };
            LOADING.with(|l| *l.borrow_mut() = Some(tx));
            EARLY.with(|e| *e.borrow_mut() = true);
            let href = serde_json::to_string(&url).unwrap_or_default();
            let script = format!(
                r#"(() => {{
  const link = document.createElement("a");
  link.href = {href};
  link.referrerPolicy = "origin";
  link.textContent = "download";
  const root = document.body || document.documentElement;
  if (root) root.appendChild(link);
  link.click();
  return true;
}})()"#
            );
            if let Err(error) = open.webview.evaluate_script(&script)
                && let Some(tx) = LOADING.with(|l| l.borrow_mut().take())
            {
                let _ = tx.send(Err(error.to_string()));
            }
        },
        cx,
    );
}

/// Run `script` in the page: the result as JSON text.
fn eval(script: String, tx: oneshot::Sender<Result<String, String>>, cx: &mut App) {
    with_webview(
        move |open| {
            let Some(open) = open else {
                let _ = tx.send(Err("The hoster page could not be opened.".into()));
                return;
            };
            let reply = Arc::new(Mutex::new(Some(tx)));
            let callback_reply = reply.clone();
            let result =
                open.webview
                    .evaluate_script_with_callback(&script, move |json: String| {
                        if let Some(tx) = callback_reply.lock().ok().and_then(|mut t| t.take()) {
                            let _ = tx.send(Ok(json));
                        }
                    });
            if let Err(error) = result
                && let Some(tx) = reply.lock().ok().and_then(|mut t| t.take())
            {
                let _ = tx.send(Err(error.to_string()));
            }
        },
        cx,
    );
}

/// Close the page: a failed one may hold a stale challenge; start fresh.
fn close(cx: &mut App) {
    IDLE.with(|i| i.borrow_mut().take());
    LOADING.with(|l| l.borrow_mut().take());
    if let Some(host) = OPEN.with(|o| o.borrow_mut().take()) {
        host.close(cx);
    }
}

/// Dev hook (HYDRA_DEV_HOSTER_PAGE=<url>): load a page in the hidden
/// webview and print its title, to check the host works.
pub fn dev_probe(url: String, cx: &mut App) {
    let (tx, rx) = oneshot::channel();
    load(url, tx, cx);
    cx.spawn(async move |cx| {
        let loaded = rx.await;
        eprintln!("[hoster-browser] probe: load {loaded:?}");
        let (tx, rx) = oneshot::channel();
        let _ = cx.update(|cx| eval("document.title".into(), tx, cx));
        eprintln!("[hoster-browser] probe: title {:?}", rx.await);
        let _ = cx.update(close);
    })
    .detach();
}
