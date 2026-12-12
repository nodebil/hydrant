//! Hydrant's settings page: a switch for each of the fork's tweaks.

use ::hydrant::Tweak;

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
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(tr("hydrant.description"))
            .child(group(tr("hydrant.tweaks")).children(switches))
            .into_any_element()
    }
}
