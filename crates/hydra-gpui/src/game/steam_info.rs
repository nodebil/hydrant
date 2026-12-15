//! Hydrant: what Steam says about a Steam game, its review score and players
//! now in the sidebar and its reviews under Hydra's own. `hydrant::steam`
//! reads the answers.

use std::collections::HashSet;
use std::time::Instant;

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px, svg,
};
use hydrant::steam::{self, Filter, Page, Review, Summary};
use serde_json::Value;

use super::{GamePage, data, widgets};
use crate::assets::icon;
use crate::components::focus::{keyboard_button, keyboard_link};
use crate::services::checkout::open_external;
use crate::theme::{self, hex, white};

#[derive(Default)]
pub(super) struct SteamInfo {
    opened: bool,
    summary: Option<Summary>,
    players: Option<u64>,
    filter: Filter,
    reviews: Vec<Review>,
    cursor: Option<String>,
    loading: bool,
    failed: bool,
    /// The latest reviews request; older answers are dropped.
    request: u64,
    unfolded: HashSet<String>,
}

pub enum Answer {
    Summary(Option<Summary>),
    Players(Option<u64>),
    Reviews { request: u64, page: Option<Page> },
}

fn fetch(
    tx: data::Tx,
    url: &'static str,
    query: (&'static str, String),
    answer: impl FnOnce(Option<Value>) -> Answer + Send + 'static,
) {
    std::thread::spawn(move || {
        let url = reqwest::Url::parse_with_params(url, [query]).expect("a Steam address");
        let body = hydra_store::http_client()
            .get(url)
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.json())
            .inspect_err(|error| log::warn!("[Hydrant] Steam didn't answer: {error}"))
            .ok();
        let _ = tx.unbounded_send(data::Msg::Steam(answer(body)));
    });
}

fn tr(key: &str) -> SharedString {
    crate::app::i18n().t(&format!("hydrant.{key}")).into()
}

fn number(value: u64) -> String {
    crate::app::i18n().format_number(value as f64)
}

/// Steam's colors for a score: blue from 70%, yellow from 40%, else red.
fn score_color(percent: u64) -> gpui::Rgba {
    hex(match percent {
        70.. => 0x66c0f4,
        40.. => 0xd9b471,
        _ => 0xe06c50,
    })
}

impl GamePage {
    /// The game's Steam id while the switch is on, its data asked for once.
    fn steam_app(&mut self) -> Option<u64> {
        if self.route.shop != "steam"
            || !hydrant::Tweak::SteamInfo.is_on(&crate::services::prefs::get())
        {
            return None;
        }
        let app_id: u64 = self.route.object_id.parse().ok()?;
        if !self.steam.opened {
            self.steam.opened = true;
            fetch(
                self.tx.clone(),
                steam::REVIEWS_URL,
                ("input_json", steam::summary_query(app_id).to_string()),
                |body| Answer::Summary(body.as_ref().and_then(steam::parse_summary)),
            );
            fetch(
                self.tx.clone(),
                steam::PLAYERS_URL,
                ("appid", app_id.to_string()),
                |body| Answer::Players(body.as_ref().and_then(steam::parse_players)),
            );
            self.steam_load_reviews(app_id);
        }
        Some(app_id)
    }

    /// The next page, from the first when there is no cursor.
    fn steam_load_reviews(&mut self, app_id: u64) {
        let info = &mut self.steam;
        info.request += 1;
        info.loading = true;
        info.failed = false;
        let request = info.request;
        let cursor = info.cursor.as_deref().unwrap_or_default();
        let query = steam::reviews_query(app_id, info.filter, cursor).to_string();
        fetch(
            self.tx.clone(),
            steam::REVIEWS_URL,
            ("input_json", query),
            move |body| Answer::Reviews {
                request,
                page: body.as_ref().and_then(steam::parse_reviews),
            },
        );
    }

    pub(super) fn on_steam(&mut self, answer: Answer) {
        let info = &mut self.steam;
        match answer {
            Answer::Summary(summary) => info.summary = summary,
            Answer::Players(players) => info.players = players,
            Answer::Reviews { request, page } if request == info.request => {
                info.loading = false;
                // The first page: another filter's reviews stood in until now,
                // so the page didn't jump.
                if info.cursor.is_none() {
                    info.reviews.clear();
                }
                let Some(page) = page else {
                    info.failed = true;
                    return;
                };
                let before = info.reviews.len();
                for review in page.reviews {
                    if info.reviews.iter().all(|r| r.id != review.id) {
                        info.reviews.push(review);
                    }
                }
                // Steam keeps sending a cursor after the last page.
                info.cursor = page.cursor.filter(|_| info.reviews.len() > before);
            }
            Answer::Reviews { .. } => {}
        }
    }

    pub(super) fn render_steam_card(
        &mut self,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let app_id = self.steam_app()?;
        let score = self.steam.summary.as_ref().map(|summary| {
            let args = [
                ("percent", summary.percent().to_string().into()),
                ("total", number(summary.total).into()),
            ];
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .font_weight(FontWeight::BOLD)
                        .text_color(score_color(summary.percent()))
                        .child(summary.label.clone()),
                )
                .child(
                    div()
                        .text_size(px(theme::SMALL_SIZE))
                        .text_color(hex(theme::BODY))
                        .child(crate::app::i18n().t_with("hydrant.steam_positive", &args)),
                )
        });
        let players = self.steam.players.map(|players| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            svg()
                                .path(icon("people"))
                                .size(px(18.))
                                .text_color(hex(theme::MUTED)),
                        )
                        .child(
                            div()
                                .text_size(px(theme::SMALL_SIZE))
                                .font_weight(FontWeight::BOLD)
                                .text_color(hex(theme::BODY))
                                .child(tr("steam_players")),
                        ),
                )
                .child(div().text_color(hex(theme::BODY)).child(number(players)))
        });
        let store = keyboard_link(widgets::outline_button(
            "steam-store",
            Some("link-external"),
            Some(tr("steam_store")),
            theme::border(),
        ))
        .on_click(move |_, _, _| open_external(&steam::store_url(app_id)));
        let content = div()
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .children(score)
            .children(players)
            .child(store)
            .into_any_element();
        Some(self.section("steam", "Steam".into(), now, content, cx))
    }

    pub(super) fn render_steam_reviews(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let app_id = self.steam_app()?;
        let info = &self.steam;
        // A game nobody reviewed needs no section.
        if info.summary.is_none()
            && info.filter == Filter::All
            && info.reviews.is_empty()
            && !info.failed
        {
            return None;
        }
        let title = div()
            .text_size(px(20.))
            .font_weight(FontWeight::BOLD)
            .text_color(hex(theme::MUTED))
            .child(tr("steam_reviews"));
        let filters = [
            (Filter::All, "steam_all"),
            (Filter::Positive, "steam_filter_positive"),
            (Filter::Negative, "steam_filter_negative"),
        ]
        .map(|(filter, label)| {
            let active = info.filter == filter;
            keyboard_button(div().id(label))
                .px(px(12.))
                .py(px(4.))
                .rounded(px(6.))
                .text_size(px(theme::SMALL_SIZE))
                .text_color(hex(if active { theme::MUTED } else { theme::SUBTLE }))
                .bg(white(if active { 0.1 } else { 0.0 }))
                .cursor_pointer()
                .hover(|s| s.bg(white(0.1)))
                .child(tr(label))
                .on_click(cx.listener(move |page, _, _, cx| {
                    if page.steam.filter != filter {
                        page.steam.filter = filter;
                        page.steam.cursor = None;
                        page.steam_load_reviews(app_id);
                        page.lazy.invalidate();
                        cx.notify();
                    }
                }))
        });
        let note = if info.loading {
            Some(tr("steam_loading"))
        } else if info.failed {
            Some(tr("steam_failed"))
        } else if info.reviews.is_empty() {
            Some(tr("steam_none"))
        } else {
            None
        };
        let more = match (info.loading, info.failed, &info.cursor) {
            (false, true, _) => Some(tr("steam_retry")),
            (false, false, Some(_)) => Some(tr("steam_more")),
            _ => None,
        }
        .map(|label| {
            keyboard_button(widgets::outline_button(
                "steam-more",
                None,
                Some(label),
                theme::border(),
            ))
            .on_click(cx.listener(move |page, _, _, cx| {
                page.steam_load_reviews(app_id);
                page.lazy.invalidate();
                cx.notify();
            }))
        });

        let outdated = info.loading && info.cursor.is_none();

        // Far from the viewport a review is only its height (lazy.rs).
        let mut cards = Vec::new();
        for review in &self.steam.reviews {
            let part = SharedString::from(format!("steam-review:{}", review.id));
            cards.push(if self.lazy.near(&part) {
                let unfolded = self.steam.unfolded.contains(&review.id);
                let card = review_card(review, app_id, unfolded, cx);
                self.lazy.track(part, card)
            } else {
                self.lazy.placeholder(part)
            });
        }
        Some(
            div()
                .py(px(16.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(title)
                        .child(div().flex().gap(px(4.)).children(filters)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .opacity(if outdated { 0.5 } else { 1.0 })
                        .children(cards),
                )
                .children(note.map(|note| div().text_color(hex(theme::SUBTLE)).child(note)))
                .children(more.map(|more| div().flex().child(more)))
                .into_any_element(),
        )
    }
}

fn review_card(
    review: &Review,
    app_id: u64,
    unfolded: bool,
    cx: &mut Context<GamePage>,
) -> AnyElement {
    let i18n = crate::app::i18n();
    let (verdict, color) = if review.recommended {
        ("steam_recommended", score_color(100))
    } else {
        ("steam_not_recommended", score_color(0))
    };
    let hours = i18n.t_with(
        "hydrant.steam_hours",
        &[("hours", format!("{:.1}", review.hours).into())],
    );
    let date = hydra_i18n::date::format_date(i18n.language(), review.created_ms);
    let helpful = (review.helpful > 0).then(|| {
        i18n.t_with(
            "hydrant.steam_helpful",
            &[("count", number(review.helpful).into())],
        )
    });
    let excerpt = review.excerpt();
    let fold = excerpt.is_some().then(|| {
        let id = review.id.clone();
        keyboard_button(div().id(format!("steam-fold-{id}")))
            .text_color(hex(theme::MUTED))
            .cursor_pointer()
            .hover(|s| s.underline())
            .child(tr(if unfolded { "steam_less" } else { "steam_more" }))
            .on_click(cx.listener(move |page, _, _, cx| {
                if !page.steam.unfolded.remove(&id) {
                    page.steam.unfolded.insert(id.clone());
                }
                page.lazy.invalidate();
                cx.notify();
            }))
    });
    let url = review.url(app_id);
    div()
        .p(px(16.))
        .rounded(px(8.))
        .border_1()
        .border_color(white(0.05))
        .bg(white(0.02))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    keyboard_link(div().id(format!("steam-review-{}", review.id)))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(color)
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .child(tr(verdict))
                        .child(
                            svg()
                                .path(icon("link-external-12"))
                                .size(px(12.))
                                .text_color(color),
                        )
                        .on_click(move |_, _, _| open_external(&url)),
                )
                .child(
                    div()
                        .text_size(px(theme::SMALL_SIZE))
                        .text_color(hex(theme::SUBTLE))
                        .child(date),
                ),
        )
        .child(div().text_color(hex(theme::BODY)).child(match excerpt {
            Some(excerpt) if !unfolded => excerpt,
            _ => review.text.clone(),
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(16.))
                .text_size(px(theme::SMALL_SIZE))
                .text_color(hex(theme::SUBTLE))
                .children(fold)
                .child(hours)
                .children(helpful),
        )
        .into_any_element()
}
