//! Hydrant: the "Hydrant sources" section on top of the Download options window.
//! `hydrant::sources` does the searching.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Transformation, canvas, div, prelude::*, px, radians, svg,
};
use hydra_core::repacks;
use hydrant::sources;
use serde_json::Value;

use super::GamePage;
use super::download_flow::{repack_row, repack_text};
use crate::app::{tr, tr_with};
use crate::assets::icon;
use crate::components::focus::keyboard_button;
use crate::components::{ButtonTheme, button};
use crate::theme::{self, Tween, ease, hex, white};
use crate::{services::features, ui_thread};

pub(super) struct LiveSources {
    /// 0 closed, 1 open.
    drawer: Tween,
    /// The content's full height, as last drawn.
    height: Rc<Cell<f32>>,
    /// The latest search; answers of older ones are dropped.
    generation: u64,
    searched: bool,
    /// Sources still looking.
    searching: Vec<&'static str>,
    failed: Vec<&'static str>,
    /// Sources whose every link is one Hydra can't download.
    unsupported: Vec<&'static str>,
    found: Vec<Value>,
}

impl Default for LiveSources {
    fn default() -> Self {
        LiveSources {
            drawer: Tween::new(0.0, 300.0, ease),
            height: Rc::default(),
            generation: 0,
            searched: false,
            searching: Vec::new(),
            failed: Vec::new(),
            unsupported: Vec::new(),
            found: Vec::new(),
        }
    }
}

impl LiveSources {
    fn finished(&mut self, name: &'static str, result: Result<Vec<Value>, String>) {
        self.searching.retain(|n| *n != name);
        match result {
            Err(error) => {
                log::warn!("[Hydrant] {name} could not search: {error}");
                self.failed.push(name);
            }
            Ok(options) => {
                let any = !options.is_empty();
                let multipart = features::enabled("MULTIPART_HOSTER_DOWNLOADS");
                let options = repacks::filter_downloadable(
                    options,
                    multipart,
                    &features::enabled_downloaders(),
                );
                if any && options.is_empty() {
                    self.unsupported.push(name);
                }
                self.found.extend(options);
            }
        }
    }
}

/// Custom games have no download options at all.
fn available(shop: &str) -> bool {
    shop != "custom" && !sources::all().is_empty()
}

fn names(key: &str, names: &[&str]) -> Option<SharedString> {
    (!names.is_empty()).then(|| tr_with(key, &[("names", names.join(", ").into())]))
}

impl GamePage {
    /// Whether the Download options window has anything to offer: Hydra's
    /// options, or live sources to search.
    pub(super) fn has_download_options(&self) -> bool {
        self.download
            .repacks_state
            .as_ref()
            .is_some_and(|r| !r.list.is_empty())
            || available(&self.route.shop)
    }

    fn search_live_sources(&mut self, cx: &mut Context<Self>) {
        let sources = sources::all();
        let live = &mut self.live_sources;
        live.generation += 1;
        live.searched = true;
        live.searching = sources.iter().map(|source| source.name()).collect();
        live.failed.clear();
        live.unsupported.clear();
        live.found.clear();
        let generation = live.generation;
        let game = sources::Game {
            shop: self.route.shop.clone(),
            object_id: self.route.object_id.clone(),
            title: self.title.to_string(),
        };
        let get = |url: &str| {
            hydra_store::http_client()
                .get(url)
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.text())
                .map_err(|error| error.to_string())
        };
        let weak = cx.entity().downgrade();
        sources::search(
            sources,
            game,
            Arc::new(get),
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
        );
        cx.notify();
    }

    pub(super) fn render_live_sources(
        &mut self,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !available(&self.route.shop) {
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
            let empty = !busy && quiet && live.unsupported.is_empty();
            let notes = [
                names("hydrant.live_searching", &live.searching),
                names("hydrant.live_failed", &live.failed),
                names("hydrant.live_unsupported", &live.unsupported),
                empty.then(|| tr("hydrant.live_empty")),
            ];
            let rows: Vec<_> = live
                .found
                .iter()
                .enumerate()
                .map(|(i, option)| result_row(i, option, cx))
                .collect();
            let again = if busy {
                button("live-sources-stop", ButtonTheme::Outline)
                    .label(tr("hydrant.live_stop"))
                    .on_click(cx.listener(|page: &mut GamePage, _, _, cx| {
                        page.live_sources.generation += 1;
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
                .children(notes.into_iter().flatten().map(|note| div().child(note)))
                .child(div().flex().child(again))
        });
        // While it slides, only the part that is out already shows.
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

/// A found download, looking and opening like Hydra's own options.
fn result_row(index: usize, option: &Value, cx: &mut Context<GamePage>) -> AnyElement {
    let text = |key: &str| {
        let text = option.get(key).and_then(Value::as_str).unwrap_or_default();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let uploaded = hydra_core::library::parse_iso_millis(&text("uploadDate"))
        .map(|ms| hydra_i18n::date::format_date(crate::app::i18n().language(), ms))
        .unwrap_or_default();
    let info = [text("downloadSourceName"), text("fileSize"), uploaded]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" - ");
    let picked = option.clone();
    keyboard_button(div().id(("live-source-result", index)).map(repack_row))
        .on_click(cx.listener(move |page, _, _, cx| page.open_settings(picked.clone(), cx)))
        .child(
            div()
                .text_size(px(theme::BUTTON_SIZE))
                .text_color(hex(theme::MUTED))
                .map(|d| repack_text(d, false))
                .child(text("title")),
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
