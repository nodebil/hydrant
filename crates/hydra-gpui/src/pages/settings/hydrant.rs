use ::hydrant::{Tweak, fmhy, sources};
use crate::components::menu_surface;
use crate::keybinds;

use super::*;

pub(super) fn pages() -> [(&'static str, SharedString, &'static str); 3] {
    [
        ("hydrant", tr("hydrant.sources_downloads"), "hydrant"),
        ("hydrant_interface", tr("hydrant.interface"), "hydrant"),
        ("hydrant_keybinds", tr("hydrant.keybinds"), "hydrant"),
    ]
}

pub(super) fn group_label(group: &str) -> SharedString {
    match group {
        "hydrant" => tr("hydrant.title"),
        _ => tr("settings.classics_group"),
    }
}

/// Hydra's category list never scrolls: with our pages it no longer fits a
/// small window.
pub(super) fn scrolling_list(
    list: gpui::Stateful<gpui::Div>,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> gpui::Div {
    let scroll = window
        .use_keyed_state("settings-sidebar-scroll", cx, |_, _| {
            gpui::ScrollHandle::new()
        })
        .read(cx)
        .clone();
    menu_surface::scroll_list(
        "settings-sidebar-list",
        list.h_full(),
        Some(&scroll),
        window,
        cx,
    )
    .flex_none()
    .on_scroll_wheel(move |_, _, cx| {
        if scroll.max_offset().y > px(0.) {
            cx.stop_propagation();
        }
    })
}

fn untitled_group() -> Group {
    Group {
        div: div()
            .pt(px(12.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .map(group_box),
        rows: 1,
    }
}

fn keybind_error(error: keybinds::Invalid) -> SharedString {
    match error {
        keybinds::Invalid::ModifierRequired => tr("hydrant.keybind_needs_modifier"),
        keybinds::Invalid::Reserved => tr("hydrant.keybind_reserved"),
        keybinds::Invalid::Duplicate(action) => tr_with(
            "hydrant.keybind_duplicate",
            &[("action", tr(action.label()).to_string().into())],
        ),
    }
}

/// A switch with a line under its label, drawn as Hydra's own settings draw
/// theirs (`SettingsPage::hinted`).
fn hinted_switch(
    key: &'static str,
    on: bool,
    label: SharedString,
    hint: SharedString,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("hinted-{key}")))
        .flex()
        .items_start()
        .gap(px(8.))
        .map(group_checkbox)
        .cursor_pointer()
        .child(checkbox(
            SharedString::from(format!("hinted-box-{key}")),
            on,
            "",
            false,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(
                    div()
                        .min_h(px(21.))
                        .text_color(hex(theme::BODY))
                        .child(label),
                )
                .child(
                    div()
                        .min_h(px(19.))
                        .text_size(px(theme::SMALL_SIZE))
                        .text_color(theme::with_alpha(hex(theme::BODY), 0.6))
                        .child(hint),
                ),
        )
}

pub(super) struct KeybindState {
    pub(super) focus: gpui::FocusHandle,
    pub(super) recording: Option<keybinds::Action>,
    pub(super) error: Option<SharedString>,
}

impl KeybindState {
    pub(super) fn new(focus: gpui::FocusHandle) -> Self {
        Self {
            focus,
            recording: None,
            error: None,
        }
    }

    /// Stops recording, if it was: the shortcuts are live again. Returns
    /// whether a recording was stopped.
    pub(super) fn stop(&mut self) -> bool {
        self.error = None;
        if self.recording.take().is_some() {
            keybinds::set_recording(false);
            true
        } else {
            false
        }
    }
}

impl SettingsPage {
    fn switches<const N: usize>(tweaks: [Tweak; N], cx: &mut Context<Self>) -> [AnyElement; N] {
        let preferences = prefs::get();
        tweaks.map(|tweak| {
            let on = tweak.is_on(&preferences);
            let toggle = cx.listener(move |page: &mut SettingsPage, _, _, cx| {
                page.set_pref(tweak.key(), json!(!on), cx);
                if tweak == Tweak::FastDownloads {
                    hydra_downloads::http::use_hydra_engine(on);
                }
            });
            match tweak.hint() {
                Some(hint) => hinted_switch(tweak.key(), on, tr(tweak.label()), tr(hint))
                    .on_click(toggle)
                    .into_any_element(),
                None => checkbox(tweak.key(), on, tr(tweak.label()), false)
                    .on_click(toggle)
                    .map(group_checkbox)
                    .into_any_element(),
            }
        })
    }

    fn source_switches(cx: &mut Context<Self>) -> Vec<gpui::Stateful<gpui::Div>> {
        let preferences = prefs::get();
        sources::all()
            .iter()
            .map(|source| {
                let name = source.name();
                if fmhy::is_locked(name, &preferences) {
                    return div()
                        .id(name)
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(checkbox("locked", false, name, true).line_through())
                        .child(
                            div()
                                .pl(px(28.))
                                .text_size(px(theme::SMALL_SIZE))
                                .text_color(theme::with_alpha(hex(theme::BODY), 0.6))
                                .child(tr("hydrant.source_locked")),
                        )
                        .map(group_checkbox);
                }
                let on = sources::is_on(name, &preferences);
                checkbox(name, on, name, false)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        let value = sources::toggled(name, &prefs::get());
                        page.set_pref(sources::TURNED_OFF, value, cx);
                    }))
                    .map(group_checkbox)
            })
            .collect()
    }

    fn keybinds(&self, cx: &mut Context<Self>) -> gpui::Div {
        let preferences = prefs::get();
        let recording = self.hydrant_keybinds.recording;
        let keybind_rows: Vec<AnyElement> = keybinds::Action::ALL
            .iter()
            .map(|action| {
                let action = *action;
                let keys = keybinds::binding(action, &preferences);
                let is_recording = recording == Some(action);
                let keycap = div()
                    .id(SharedString::from(format!("keybind-{}", action.id())))
                    .h(px(32.))
                    .px(px(13.))
                    .rounded(px(6.))
                    .border_1()
                    .border_b(px(3.))
                    .border_color(if is_recording {
                        hex(0xdadbe1)
                    } else {
                        theme::border()
                    })
                    .bg(hex(theme::DARK_BACKGROUND))
                    .shadow(vec![gpui::BoxShadow::new(px(0.), px(2.), black(0.35))])
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(hex(theme::MUTED))
                    .font_weight(FontWeight::BOLD)
                    .relative()
                    .transitions(|t| {
                        t.border_color(millis(200).with_easing(ease))
                            .top(millis(80).with_easing(ease))
                            .h(millis(80).with_easing(ease))
                            .border_b(millis(80).with_easing(ease))
                    })
                    .cursor_pointer()
                    .hover(|s| s.border_color(white(0.5)))
                    .active(|s| {
                        s.top(px(2.))
                            .h(px(30.))
                            .border_b(px(1.))
                            .shadow(Vec::new())
                    })
                    .on_click(cx.listener(move |page, _, window, cx| {
                        if page.hydrant_keybinds.recording == Some(action) {
                            page.hydrant_keybinds.stop();
                            cx.notify();
                            return;
                        }
                        page.hydrant_keybinds.error = None;
                        page.hydrant_keybinds.recording = Some(action);
                        keybinds::set_recording(true);
                        window.focus(&page.hydrant_keybinds.focus, cx);
                        cx.notify();
                    }))
                    .child(if is_recording {
                        tr("hydrant.keybind_recording")
                    } else {
                        SharedString::from(keybinds::format(&keys))
                    });
                let reset = (keys != action.default_keys() && !is_recording).then(|| {
                    button(
                        SharedString::from(format!("keybind-reset-{}", action.id())),
                        ButtonTheme::Outline,
                    )
                    .small(true)
                    .label(tr("hydrant.keybind_reset"))
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.hydrant_keybinds.error = None;
                        if let Err(error) =
                            keybinds::set_binding(action, action.default_keys(), cx)
                        {
                            page.hydrant_keybinds.error = Some(keybind_error(error));
                        }
                        cx.notify();
                    }))
                });
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(div().text_color(hex(theme::BODY)).child(tr(action.label())))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(keycap)
                            .when_some(reset, |d, reset| d.child(reset)),
                    )
                    .into_any_element()
            })
            .collect();
        let error = self.hydrant_keybinds.error.clone();
        untitled_group()
            .children(keybind_rows)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .h(px(32.))
                    .text_color(hex(theme::BODY))
                    .child(tr("hydrant.keybind_sidebar_pages"))
                    .child(div().font_weight(FontWeight::BOLD).child("Ctrl + 1, 2, 3…")),
            )
            .child(
                div()
                    .text_size(px(theme::SMALL_SIZE))
                    .text_color(hex(theme::MUTED))
                    .child(tr("hydrant.keybind_hint")),
            )
            .when_some(error, |d, error| {
                d.child(
                    div()
                        .text_size(px(theme::SMALL_SIZE))
                        .text_color(hex(theme::ERROR))
                        .child(error),
                )
            })
            .into_element()
            .track_focus(&self.hydrant_keybinds.focus)
            .on_key_down(cx.listener(|page, ev: &gpui::KeyDownEvent, _, cx| {
                if page.hydrant_keybinds.recording.is_none() {
                    return;
                }
                cx.stop_propagation();
                let key = ev.keystroke.key.as_str();
                if key == "escape" {
                    page.hydrant_keybinds.stop();
                    cx.notify();
                    return;
                }
                if keybinds::is_modifier_key(key) {
                    return;
                }
                let Some(keys) = keybinds::shortcut_from_key(key, ev.keystroke.modifiers) else {
                    page.hydrant_keybinds.error = Some(tr("hydrant.keybind_needs_modifier"));
                    cx.notify();
                    return;
                };
                let Some(action) = page.hydrant_keybinds.recording else {
                    return;
                };
                match keybinds::validate(action, &keys, &prefs::get()) {
                    Ok(keys) => {
                        page.hydrant_keybinds.recording = None;
                        page.hydrant_keybinds.error = None;
                        keybinds::set_recording(false);
                        if let Err(error) = keybinds::set_binding(action, &keys, cx) {
                            page.hydrant_keybinds.error = Some(keybind_error(error));
                        }
                        cx.notify();
                    }
                    Err(error) => {
                        page.hydrant_keybinds.error = Some(keybind_error(error));
                        cx.notify();
                    }
                }
            }))
    }

    pub(super) fn hydrant_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .map(|page| match self.category {
                "hydrant_interface" => {
                    page.child(tr("hydrant.description"))
                        .child(untitled_group().children(Self::switches(
                            [
                                Tweak::SteamInfo,
                                Tweak::PauseTrailer,
                                Tweak::HideRankingCard,
                                Tweak::HideLeaderboards,
                                Tweak::HideFeedback,
                            ],
                            cx,
                        )))
                }
                "hydrant_keybinds" => page.child(self.keybinds(cx)),
                _ => page
                    .child(tr("hydrant.description"))
                    .child(
                        group(tr("hydrant.live_title"))
                            .children(Self::source_switches(cx))
                            .children(Self::switches([Tweak::SteamBuilds], cx)),
                    )
                    .child(
                        group(tr("hydrant.downloads"))
                            .children(Self::switches([Tweak::FastDownloads], cx)),
                    ),
            })
            .child(
                div()
                    .pt(px(8.))
                    .text_size(px(theme::SMALL_SIZE))
                    .text_color(hex(theme::MUTED))
                    .child(format!(
                        "{} {}",
                        ::hydrant::NAME,
                        hydra_core::config::app_version()
                    )),
            )
            .into_any_element()
    }
}
