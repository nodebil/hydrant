use std::cell::Cell;
use std::io::Read;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Transformation, Window, canvas, div, prelude::*, px,
    radians, svg,
};
use hydra_core::repacks;
use hydrant::{fmhy, sources, steam};
use serde_json::{Map, Value, json};

use super::GamePage;
use super::download_flow::{repack_row, repack_text};
use crate::app::{tr, tr_with};
use crate::assets::icon;
use crate::components::focus::keyboard_button;
use crate::components::skeleton::skeleton;
use crate::components::{ButtonTheme, button};
use crate::services::{features, prefs};
use crate::theme::{self, Tween, ease, hex, white};
use crate::ui_thread;

const MAX_PAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
const FMHY_INTERVAL: Duration = Duration::from_secs(60 * 60);
const FMHY_TIMEOUT: Duration = Duration::from_secs(10);

static FMHY_ASKED: Mutex<Option<Instant>> = Mutex::new(None);

pub(super) struct LiveSources {
    drawer: Tween,
    height: Rc<Cell<f32>>,
    available: Cell<Option<(u64, bool)>>,
    generation: u64,
    running: Option<sources::Search>,
    started: Instant,
    searched: bool,
    searching: Vec<&'static str>,
    failed: Vec<&'static str>,
    unsupported: Vec<&'static str>,
    locked: Vec<&'static str>,
    found: Vec<Value>,
    builds: hydrant::ranking::Builds,
    trailer_held: bool,
}

impl Default for LiveSources {
    fn default() -> Self {
        LiveSources {
            drawer: Tween::new(0.0, 300.0, ease),
            height: Rc::default(),
            available: Cell::new(None),
            generation: 0,
            running: None,
            started: Instant::now(),
            searched: false,
            searching: Vec::new(),
            failed: Vec::new(),
            unsupported: Vec::new(),
            locked: Vec::new(),
            found: Vec::new(),
            builds: Default::default(),
            trailer_held: false,
        }
    }
}

impl LiveSources {
    fn finished(&mut self, name: &'static str, result: Result<Vec<Value>, String>) {
        self.searching.retain(|n| *n != name);
        let ms = self.started.elapsed().as_millis();
        match result {
            Err(error) => {
                log::warn!("[Hydrant] {name} could not search ({ms} ms): {error}");
                self.failed.push(name);
            }
            Ok(options) => {
                let count = options.len();
                let multipart = features::enabled("MULTIPART_HOSTER_DOWNLOADS");
                let options = repacks::filter_downloadable(
                    options,
                    multipart,
                    &features::enabled_downloaders(),
                );
                let usable = options.len();
                log::info!("[Hydrant] {name}: {usable} of {count} results usable ({ms} ms)");
                if count > 0 && usable == 0 {
                    self.unsupported.push(name);
                }
                self.found.extend(options);
                hydrant::ranking::newest_first(&mut self.found, &self.builds);
            }
        }
    }
}

fn turned_on() -> Vec<&'static dyn sources::Source> {
    let mut sources = sources::all();
    if !sources.is_empty() {
        let preferences = prefs::get();
        sources.retain(|source| sources::is_on(source.name(), &preferences));
    }
    sources
}

fn available(shop: &str, cache: &Cell<Option<(u64, bool)>>) -> bool {
    if matches!(shop, "custom" | "launchbox") {
        return false;
    }
    let revision = prefs::revision();
    if let Some((cached, on)) = cache.get()
        && cached == revision
    {
        return on;
    }
    let on = !turned_on().is_empty();
    cache.set(Some((revision, on)));
    on
}

fn fetch(url: &str) -> Result<String, String> {
    let mut wait = Duration::from_millis(500);
    for _ in 0..2 {
        match try_fetch(url, wait) {
            Err((_, Some(asked))) => std::thread::sleep(asked),
            result => return result.map_err(|(error, _)| error),
        }
        wait *= 2;
    }
    try_fetch(url, wait).map_err(|(error, _)| error)
}

fn try_fetch(url: &str, wait: Duration) -> Result<String, (String, Option<Duration>)> {
    let response = hydra_store::http_client()
        .get(url)
        .header("user-agent", hydrant::browser::USER_AGENT)
        .send()
        .map_err(|error| {
            let again = error.is_timeout() || error.is_connect();
            (error.to_string(), again.then_some(wait))
        })?;
    let status = response.status();
    if !status.is_success() {
        let asked = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()?.parse().ok())
            .map(Duration::from_secs);
        let wait = asked.unwrap_or(wait);
        let busy = matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504);
        let again = busy && wait <= MAX_RETRY_WAIT;
        return Err((format!("HTTP {status} for {url}"), again.then_some(wait)));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PAGE_BYTES)
    {
        return Err((format!("{url} is too large for a page"), None));
    }
    let mut page = Vec::new();
    response
        .take(MAX_PAGE_BYTES + 1)
        .read_to_end(&mut page)
        .map_err(|error| (error.to_string(), None))?;
    if page.len() as u64 > MAX_PAGE_BYTES {
        return Err((format!("{url} is too large for a page"), None));
    }
    Ok(String::from_utf8_lossy(&page).into_owned())
}

fn unlisted_on_fmhy() -> Option<Vec<&'static str>> {
    let read = |url: &str| {
        hydra_store::http_client()
            .get(url)
            .timeout(FMHY_TIMEOUT)
            .send()?
            .error_for_status()?
            .text()
    };
    let unlisted = fmhy::PAGES.iter().find_map(|url| match read(url) {
        Ok(page) => fmhy::unlisted(&page),
        Err(error) => {
            log::warn!("[Hydrant] FMHY didn't answer: {error}");
            None
        }
    });
    log::info!("[Hydrant] Not on FMHY: {unlisted:?}");
    unlisted
}

fn names(key: &str, names: &[&str]) -> Option<SharedString> {
    (!names.is_empty()).then(|| tr_with(key, &[("names", names.join(", ").into())]))
}

impl GamePage {
    pub(super) fn has_download_options(&self) -> bool {
        self.download
            .repacks_state
            .as_ref()
            .is_some_and(|r| !r.list.is_empty())
            || available(&self.route.shop, &self.live_sources.available)
    }

    /// The trailer waits while the download options cover it and, muted, while
    /// it is scrolled away. `on_screen` is only true once the frame is drawn.
    pub(super) fn hold_trailer(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.on_next_frame(window, |page, window, cx| {
            let Some(player) = page.player.as_mut() else {
                return;
            };
            let unseen = page.download.is_open() || (player.muted && !player.on_screen());
            let hold = unseen && prefs::tweak_on(hydrant::Tweak::PauseTrailer);
            if hold && player.playing {
                player.pause();
                page.live_sources.trailer_held = true;
            } else if !hold
                && window.is_window_active()
                && std::mem::take(&mut page.live_sources.trailer_held)
            {
                player.play();
                cx.notify();
            }
        });
    }

    /// FMHY goes first: a site that lost its address must not even be asked.
    fn search_live_sources(&mut self, cx: &mut Context<Self>) {
        let live = &mut self.live_sources;
        live.generation += 1;
        live.started = Instant::now();
        live.searched = true;
        live.running = None;
        live.searching = turned_on().iter().map(|source| source.name()).collect();
        live.failed.clear();
        live.unsupported.clear();
        live.locked.clear();
        live.found.clear();
        let generation = live.generation;
        let weak = cx.entity().downgrade();
        std::thread::spawn(move || {
            let mut asked = FMHY_ASKED.lock().unwrap_or_else(PoisonError::into_inner);
            let due = asked.is_none_or(|at| at.elapsed() >= FMHY_INTERVAL);
            let unlisted = due.then(unlisted_on_fmhy).flatten();
            if due {
                *asked = Some(Instant::now());
            }
            ui_thread::invoke(move |cx| {
                if let Some(unlisted) = unlisted.map(|names| json!(names))
                    && prefs::get().get(fmhy::UNLISTED) != Some(&unlisted)
                {
                    let patch = Map::from_iter([(fmhy::UNLISTED.to_string(), unlisted)]);
                    prefs::update(patch, cx);
                }
                let _ = weak.update(cx, |page, cx| {
                    if page.live_sources.generation == generation {
                        page.search_unlocked_sources(cx);
                    }
                });
            });
        });
        self.search_steam_builds(cx);
        cx.notify();
    }

    fn search_unlocked_sources(&mut self, cx: &mut Context<Self>) {
        let preferences = prefs::get();
        let (locked, sources): (Vec<_>, Vec<_>) = turned_on()
            .into_iter()
            .partition(|source| fmhy::is_locked(source.name(), &preferences));
        let live = &mut self.live_sources;
        live.locked = locked.iter().map(|source| source.name()).collect();
        live.searching = sources.iter().map(|source| source.name()).collect();
        cx.notify();
        if sources.is_empty() {
            return;
        }
        let generation = live.generation;
        let game = sources::Game {
            shop: self.route.shop.clone(),
            object_id: self.route.object_id.clone(),
            title: self.title.to_string(),
        };
        let weak = cx.entity().downgrade();
        self.live_sources.running = Some(sources::search(
            sources,
            game,
            Arc::new(fetch),
            crate::services::hydrant_browser::browser(),
            sources::TIMEOUT,
            move |name, result| {
                let weak = weak.clone();
                ui_thread::invoke(move |cx| {
                    let _ = weak.update(cx, |page, cx| {
                        if page.live_sources.generation == generation {
                            page.live_sources.finished(name, result);
                            cx.notify();
                        }
                    });
                });
            },
        ));
    }

    fn search_steam_builds(&mut self, cx: &mut Context<Self>) {
        self.live_sources.builds.clear();
        if self.route.shop != "steam" || !prefs::tweak_on(hydrant::Tweak::SteamBuilds) {
            return;
        }
        let Ok(app_id) = self.route.object_id.parse() else {
            return;
        };
        let generation = self.live_sources.generation;
        let weak = cx.entity().downgrade();
        std::thread::spawn(move || {
            let answer = fetch(&steam::patch_notes_url(app_id))
                .and_then(|body| serde_json::from_str(&body).map_err(|error| error.to_string()));
            let builds = match answer {
                Ok(body) => steam::parse_builds(&body),
                Err(error) => {
                    log::warn!("[Hydrant] Steam's builds didn't load: {error}");
                    return;
                }
            };
            log::info!("[Hydrant] Steam named {} versions' builds", builds.len());
            ui_thread::invoke(move |cx| {
                let _ = weak.update(cx, |page, cx| {
                    let live = &mut page.live_sources;
                    if live.generation == generation {
                        live.builds = builds;
                        hydrant::ranking::newest_first(&mut live.found, &live.builds);
                        cx.notify();
                    }
                });
            });
        });
    }

    pub(super) fn render_live_sources(
        &mut self,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !available(&self.route.shop, &self.live_sources.available) {
            return None;
        }
        let live = &self.live_sources;
        let moving = live.drawer.running(now);
        let shown = live.drawer.value(now);
        self.needs_frame |= moving;
        let header = keyboard_button(div().id("live-sources"))
            .flex()
            .items_center()
            .justify_between()
            .p(px(16.))
            .rounded(px(8.))
            .cursor_pointer()
            .hover(|s| s.bg(white(0.05)))
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_color(hex(theme::MUTED))
                    .child(tr("hydrant.live_title")),
            )
            .child(
                svg()
                    .path(icon("chevron-down"))
                    .size(px(16.))
                    .text_color(hex(theme::BODY))
                    .with_transformation(Transformation::rotate(radians(
                        std::f32::consts::PI * shown,
                    ))),
            )
            .on_click(cx.listener(|page, _, _, cx| {
                let drawer = &mut page.live_sources.drawer;
                drawer.set(1.0 - drawer.target(), Instant::now());
                if !page.live_sources.searched {
                    page.search_live_sources(cx);
                }
                cx.notify();
            }));

        let content = (moving || shown > 0.0).then(|| {
            let busy = !live.searching.is_empty();
            let quiet = live.found.is_empty() && live.failed.is_empty();
            let stopped = live.running.is_none();
            let empty = !busy && !stopped && quiet && live.unsupported.is_empty();
            let notes = [
                names("hydrant.live_failed", &live.failed),
                names("hydrant.live_unsupported", &live.unsupported),
                names("hydrant.live_locked", &live.locked),
                empty.then(|| tr("hydrant.live_empty")),
            ];
            let rows: Vec<_> = live
                .found
                .iter()
                .enumerate()
                .map(|(i, option)| result_row(i, option, cx))
                .collect();
            let placeholders: Vec<_> = live
                .searching
                .iter()
                .map(|name| placeholder_row(name, live.started))
                .collect();
            let again = if busy {
                button("live-sources-stop", ButtonTheme::Outline)
                    .label(tr("hydrant.live_stop"))
                    .on_click(cx.listener(|page: &mut GamePage, _, _, cx| {
                        page.live_sources.generation += 1;
                        page.live_sources.running = None;
                        page.live_sources.searching.clear();
                        cx.notify();
                    }))
            } else {
                button("live-sources-again", ButtonTheme::Outline)
                    .label(tr("hydrant.live_again"))
                    .on_click(cx.listener(|page: &mut GamePage, _, _, cx| {
                        page.search_live_sources(cx);
                    }))
            };
            div()
                .p(px(16.))
                .pt(px(0.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .text_size(px(theme::SMALL_SIZE))
                .text_color(hex(theme::BODY))
                .child(
                    div()
                        .text_color(hex(theme::SUBTLE))
                        .child(tr("hydrant.live_description")),
                )
                .children(rows)
                .children(placeholders)
                .children(notes.into_iter().flatten().map(|note| div().child(note)))
                .child(div().flex().child(again))
        });
        let content = content.map(|content| {
            let height = live.height.clone();
            let full = height.get();
            div()
                .overflow_hidden()
                .when(moving, |d| d.h(px(full * shown)))
                .child(
                    div().relative().child(content).child(
                        canvas(
                            move |bounds, _, _| height.set(f32::from(bounds.size.height)),
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    ),
                )
        });
        Some(
            div()
                .mb(px(16.))
                .rounded(px(8.))
                .border_1()
                .border_color(theme::border())
                .flex()
                .flex_col()
                .child(header)
                .children(content)
                .into_any_element(),
        )
    }
}

fn title_with_build(title: &str, build: &str) -> String {
    if build.is_empty() || title.to_lowercase().contains(&build.to_lowercase()) {
        title.to_string()
    } else if build.starts_with(['v', 'V']) {
        format!("{title} ({build})")
    } else {
        format!("{title} (Build {build})")
    }
}

fn result_row(index: usize, option: &Value, cx: &mut Context<GamePage>) -> AnyElement {
    let text = |key: &str| {
        let text = option.get(key).and_then(Value::as_str).unwrap_or_default();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let uploaded = hydra_core::library::parse_iso_millis(&text("uploadDate"))
        .map(|ms| hydra_i18n::date::format_date(crate::app::i18n().language(), ms))
        .unwrap_or_default();
    let info = [text("fileSize"), text("downloadSourceName"), uploaded]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" - ");
    let title = title_with_build(&text("title"), &text("build"));
    let picked = option.clone();
    keyboard_button(div().id(("live-source-result", index)).map(repack_row))
        .on_click(cx.listener(move |page, _, _, cx| page.open_settings(picked.clone(), cx)))
        .child(
            div()
                .text_size(px(theme::BUTTON_SIZE))
                .text_color(hex(theme::MUTED))
                .map(|d| repack_text(d, false))
                .child(title),
        )
        .child(
            div()
                .text_size(px(theme::SMALL_SIZE))
                .text_color(hex(theme::BODY))
                .map(|d| repack_text(d, true))
                .child(info),
        )
        .into_any_element()
}

/// As tall as a [`result_row`], so the list doesn't jump when it answers.
fn placeholder_row(name: &'static str, started: Instant) -> AnyElement {
    div()
        .rounded(px(8.))
        .bg(hex(theme::DARK_BACKGROUND))
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .text_size(px(theme::BUTTON_SIZE))
                .relative()
                .child("\u{a0}")
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .child(skeleton(Some(240.), 14., 4., started, hex(0x2a2a2a))),
                ),
        )
        .child(
            div()
                .text_size(px(theme::SMALL_SIZE))
                .text_color(hex(theme::BODY))
                .child(tr_with("hydrant.live_searching", &[("names", name.into())])),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;

    fn serve(answers: &[(&str, &str)]) -> (String, std::thread::JoinHandle<()>) {
        hydra_store::init_tls();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let answers: Vec<String> = answers
            .iter()
            .map(|(head, body)| {
                let length = body.len();
                format!(
                    "HTTP/1.1 {head}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                )
            })
            .collect();
        let server = std::thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = BufReader::new(stream.try_clone().unwrap()).lines();
                while request.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        (url, server)
    }

    #[test]
    fn fetch_refuses_files() {
        let file = "x".repeat(MAX_PAGE_BYTES as usize + 1);
        let (url, server) = serve(&[("200 OK", &file)]);
        assert!(fetch(&url).unwrap_err().contains("too large"));
        server.join().unwrap();
    }
}
