//! Linux: the hidden page runs in the helper process hoster_browser starts
//! (`--hoster-page-helper`). The first load starts one helper for Hydrant
//! sources; every source shares it and it is stopped when idle.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use hydrant::browser::{self, Browser};
use serde_json::{Value, json};

use crate::services::hoster_browser::PAGE_HELPER_ARG;

const PROFILE: &str = "hydrant-sources";

static PROFILE_DIR: OnceLock<PathBuf> = OnceLock::new();
static STATE: Mutex<State> = Mutex::new(State {
    helper: None,
    generation: 0,
});

pub struct WebviewBrowser;

pub fn init(user_data: &Path) {
    let _ = PROFILE_DIR.set(user_data.join("Partitions").join(PROFILE));
}

pub fn browser() -> Arc<dyn Browser> {
    Arc::new(WebviewBrowser)
}

struct Helper {
    child: Child,
    input: ChildStdin,
    replies: mpsc::Receiver<Result<String, String>>,
}

struct State {
    helper: Option<Helper>,
    generation: u64,
}

impl Helper {
    fn start() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|error| error.to_string())?;
        let profile = PROFILE_DIR
            .get()
            .cloned()
            .unwrap_or_else(|| std::env::temp_dir().join(PROFILE));
        let mut command: Command = hydra_core::process::command(exe);
        command
            .arg(PAGE_HELPER_ARG)
            .arg(profile)
            .arg(browser::USER_AGENT)
            .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
            .env("WEBKIT_DISABLE_COMPOSITING_MODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("the hidden page helper didn't start: {error}"))?;
        let input = child
            .stdin
            .take()
            .ok_or("the hidden page helper has no input")?;
        let output = child
            .stdout
            .take()
            .ok_or("the hidden page helper has no output")?;
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let reply = serde_json::from_str::<Result<String, String>>(&line)
                    .unwrap_or_else(|_| Err("the hidden page helper sent nonsense".into()));
                if tx.send(reply).is_err() {
                    break;
                }
            }
        });
        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if !line.trim().is_empty() {
                        log::warn!("[Hydrant webview] {line}");
                    }
                }
            });
        }
        Ok(Self {
            child,
            input,
            replies,
        })
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn stop_helper() {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    state.generation += 1;
    if let Some(mut helper) = state.helper.take() {
        helper.stop();
    }
}

fn request(make: impl FnOnce() -> Value, open_page: bool) -> Result<String, String> {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    state.generation += 1;
    if state.helper.is_none() {
        if !open_page {
            return Err("the hidden page is not open".into());
        }
        state.helper = Some(Helper::start()?);
    }
    let request = make();
    let helper = state.helper.as_mut().expect("helper");
    let mut line = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    line.push(b'\n');
    let result = helper
        .input
        .write_all(&line)
        .and_then(|_| helper.input.flush())
        .map_err(|error| error.to_string())
        .and_then(|_| match helper.replies.recv_timeout(browser::TIMEOUT) {
            Ok(reply) => reply,
            Err(_) => Err("the hidden page did not answer in time".into()),
        });
    if let Err(error) = &result {
        if let Some(mut helper) = state.helper.take() {
            helper.stop();
        }
        log::warn!("[Hydrant] hidden page: {error}");
    }
    result
}

impl Browser for WebviewBrowser {
    fn load(&self, url: &str, allowed_hosts: &[&str]) -> Result<(), String> {
        if !browser::url_allowed(url, allowed_hosts) {
            return Err("the page URL is not allowed".into());
        }
        let hosts: Vec<&str> = allowed_hosts.to_vec();
        request(
            || json!({ "LoadAllowed": { "url": url, "hosts": hosts } }),
            true,
        )
        .map(|_| ())
    }

    fn eval(&self, script: &str) -> Result<String, String> {
        request(|| json!({ "Eval": script }), false)
    }

    fn close(&self) {
        stop_helper();
    }

    fn close_when_idle(&self, after: Duration) {
        let generation = {
            let state = STATE.lock().unwrap_or_else(|error| error.into_inner());
            if state.helper.is_none() {
                return;
            }
            state.generation
        };
        std::thread::spawn(move || {
            std::thread::sleep(after);
            let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
            if state.generation == generation
                && let Some(mut helper) = state.helper.take()
            {
                state.generation += 1;
                helper.stop();
            }
        });
    }
}
