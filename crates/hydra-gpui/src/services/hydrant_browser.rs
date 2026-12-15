//! Hydrant sources' hidden page: a hidden webview host (webview_host.rs) with
//! its own profile. Nothing opens until a source loads a page in it, and it
//! closes itself after being unused; hydrant::browser drives it from worker
//! threads.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use gpui::{App, Task};
use hydrant::browser::{self, Browser};

use super::webview_host::{self, Host, Spec};
use crate::ui_thread;

const PROFILE: &str = "hydrant-sources";

type Job = Box<dyn FnOnce(Option<&Host>)>;

thread_local! {
    static OPEN: RefCell<Option<Host>> = const { RefCell::new(None) };
    /// Requests waiting for the webview to be created.
    static WAITING: RefCell<Option<Vec<Job>>> = const { RefCell::new(None) };
    /// The load whose finished event is awaited.
    static LOADING: RefCell<Option<mpsc::Sender<Result<(), String>>>> = const { RefCell::new(None) };
    static IDLE: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
    static DATA_DIR: RefCell<PathBuf> = const { RefCell::new(PathBuf::new()) };
    static ALLOWED: RefCell<Arc<Mutex<Vec<String>>>> =
        RefCell::new(Arc::new(Mutex::new(Vec::new())));
}

pub struct WebviewBrowser;

pub fn init(user_data: &Path) {
    DATA_DIR.with(|dir| *dir.borrow_mut() = user_data.join("Partitions").join(PROFILE));
}

pub fn browser() -> Arc<dyn Browser> {
    Arc::new(WebviewBrowser)
}

impl Browser for WebviewBrowser {
    fn load(&self, url: &str, allowed_hosts: &[&str]) -> Result<(), String> {
        if !browser::url_allowed(url, allowed_hosts) {
            return Err("the page URL is not allowed".into());
        }
        let (tx, rx) = mpsc::channel();
        let url = url.to_string();
        let hosts: Vec<String> = allowed_hosts.iter().map(|host| host.to_string()).collect();
        ui_thread::invoke(move |cx| start_load(url, hosts, tx, cx));
        match rx.recv_timeout(browser::TIMEOUT) {
            Ok(result) => result,
            Err(_) => {
                ui_thread::invoke(close);
                Err("the hidden page did not load in time".into())
            }
        }
    }

    fn eval(&self, script: &str) -> Result<String, String> {
        let (tx, rx) = mpsc::channel();
        let script = script.to_string();
        ui_thread::invoke(move |cx| eval(script, tx, cx));
        match rx.recv_timeout(browser::TIMEOUT) {
            Ok(result) => result,
            Err(_) => {
                ui_thread::invoke(close);
                Err("the hidden page did not answer in time".into())
            }
        }
    }

    fn close(&self) {
        ui_thread::invoke(close);
    }

    fn close_when_idle(&self, after: Duration) {
        ui_thread::invoke(move |cx| close_later(after, cx));
    }
}

fn with_webview(job: impl FnOnce(Option<&Host>) + 'static, cx: &mut App) {
    IDLE.with(|idle| idle.borrow_mut().take());
    if OPEN.with(|open| open.borrow().is_some()) {
        OPEN.with(|open| job(open.borrow().as_ref()));
        return;
    }
    let creating = WAITING.with(|waiting| {
        let mut waiting = waiting.borrow_mut();
        match waiting.as_mut() {
            Some(queue) => {
                queue.push(Box::new(job));
                true
            }
            None => {
                *waiting = Some(vec![Box::new(job)]);
                false
            }
        }
    });
    if !creating {
        create(cx);
    }
}

fn create(cx: &mut App) {
    let allowed = ALLOWED.with(|allowed| allowed.borrow().clone());
    let spec = Spec {
        title: hydrant::NAME.into(),
        size: (1024.0, 768.0),
        hidden: true,
        overlay: false,
        screen: None,
        surface: "hydrant_page",
        profile: Some(DATA_DIR.with(|dir| dir.borrow().clone())),
        on_closed: None,
    };
    webview_host::create(
        spec,
        Box::new(move |builder| {
            builder
                .with_url("about:blank")
                .with_user_agent(browser::USER_AGENT)
                .with_devtools(false)
                .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
                .with_download_started_handler(|_, _| false)
                .with_navigation_handler(move |url| {
                    if url == "about:blank" {
                        return true;
                    }
                    let hosts = allowed.lock().unwrap_or_else(|error| error.into_inner());
                    let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
                    browser::url_allowed(&url, &hosts)
                })
                .with_on_page_load_handler(|event, url| {
                    if matches!(event, wry::PageLoadEvent::Finished) && url != "about:blank" {
                        ui_thread::invoke(|_| {
                            if let Some(tx) = LOADING.with(|loading| loading.borrow_mut().take()) {
                                let _ = tx.send(Ok(()));
                            }
                        });
                    }
                })
        }),
        cx,
        finish_creating,
    );
}

fn finish_creating(result: Result<Host, String>, _cx: &mut App) {
    match result {
        Ok(host) => OPEN.with(|open| *open.borrow_mut() = Some(host)),
        Err(error) => log::error!("[Hydrant] Could not open the hidden page: {error}"),
    }
    let jobs = WAITING.with(|waiting| waiting.borrow_mut().take()).unwrap_or_default();
    OPEN.with(|open| {
        let open = open.borrow();
        for job in jobs {
            job(open.as_ref());
        }
    });
}

fn start_load(
    url: String,
    hosts: Vec<String>,
    tx: mpsc::Sender<Result<(), String>>,
    cx: &mut App,
) {
    with_webview(
        move |open| {
            let Some(open) = open else {
                let _ = tx.send(Err("the hidden page could not be opened".into()));
                return;
            };
            ALLOWED.with(|allowed| {
                *allowed.borrow().lock().unwrap_or_else(|error| error.into_inner()) = hosts;
            });
            LOADING.with(|loading| *loading.borrow_mut() = Some(tx));
            if let Err(error) = open.webview.load_url(&url)
                && let Some(tx) = LOADING.with(|loading| loading.borrow_mut().take())
            {
                let _ = tx.send(Err(error.to_string()));
            }
        },
        cx,
    );
}

fn eval(script: String, tx: mpsc::Sender<Result<String, String>>, cx: &mut App) {
    with_webview(
        move |open| {
            let Some(open) = open else {
                let _ = tx.send(Err("the hidden page is not open".into()));
                return;
            };
            let sender = Arc::new(Mutex::new(Some(tx)));
            let callback = sender.clone();
            if let Err(error) = open
                .webview
                .evaluate_script_with_callback(&script, move |json: String| {
                    if let Some(tx) = callback.lock().ok().and_then(|mut sender| sender.take()) {
                        let _ = tx.send(Ok(json));
                    }
                })
                && let Some(tx) = sender.lock().ok().and_then(|mut sender| sender.take())
            {
                let _ = tx.send(Err(error.to_string()));
            }
        },
        cx,
    );
}

fn close(cx: &mut App) {
    IDLE.with(|idle| idle.borrow_mut().take());
    LOADING.with(|loading| loading.borrow_mut().take());
    if let Some(host) = OPEN.with(|open| open.borrow_mut().take()) {
        host.close(cx);
    }
}

fn close_later(after: Duration, cx: &mut App) {
    if OPEN.with(|open| open.borrow().is_none()) {
        return;
    }
    IDLE.with(|idle| idle.borrow_mut().take());
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(after).await;
        let _ = cx.update(close);
    });
    IDLE.with(|idle| *idle.borrow_mut() = Some(task));
}
