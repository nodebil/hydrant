use ::hydrant::{Tweak, sources};

use super::*;

impl SettingsPage {
    pub(super) fn hydrant_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = prefs::get();
        let switches = Tweak::ALL.map(|tweak| {
            let on = tweak.is_on(&preferences);
            checkbox(tweak.key(), on, tr(tweak.label()), false)
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.set_pref(tweak.key(), json!(!on), cx);
                }))
                .map(group_checkbox)
        });
        let sources: Vec<_> = sources::all()
            .iter()
            .map(|source| {
                let name = source.name();
                let on = sources::is_on(name, &preferences);
                checkbox(name, on, name, false)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        let value = sources::toggled(name, &prefs::get());
                        page.set_pref(sources::TURNED_OFF, value, cx);
                    }))
                    .map(group_checkbox)
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(tr("hydrant.description"))
            .child(group(tr("hydrant.tweaks")).children(switches))
            .when(!sources.is_empty(), |d| {
                d.child(group(tr("hydrant.live_title")).children(sources))
            })
            .into_any_element()
    }
}
