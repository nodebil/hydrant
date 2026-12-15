//! What the Hydrant fork adds to Hydra. Logic lives here, so upstream's files
//! only need small hooks and this crate's tests run without the UI's native
//! libraries.

use serde_json::{Map, Value};

pub mod sources;
pub mod steam;

/// The name people see.
pub const NAME: &str = "Hydrant";
/// Windows groups the windows, the taskbar pin and the notifications by it.
pub const APP_ID: &str = "dev.nodebil.hydrant";
/// Hydrant's folder in the platform's config folder, apart from Hydra's.
pub const DATA_FOLDER: &str = "hydrant";

/// What Hydrant changes in Hydra. Each is a switch on Settings' Hydrant
/// page, which lists [`Tweak::ALL`], and is on until the user turns it off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tweak {
    SteamInfo,
    HideLeaderboards,
    HideRankingCard,
    HideFeedback,
}

impl Tweak {
    pub const ALL: [Tweak; 4] = [
        Tweak::SteamInfo,
        Tweak::HideLeaderboards,
        Tweak::HideRankingCard,
        Tweak::HideFeedback,
    ];

    /// Its key in the user preferences.
    pub fn key(self) -> &'static str {
        match self {
            Tweak::SteamInfo => "hydrantSteamInfo",
            Tweak::HideLeaderboards => "hydrantHideLeaderboards",
            Tweak::HideRankingCard => "hydrantHideRankingCard",
            Tweak::HideFeedback => "hydrantHideFeedback",
        }
    }

    /// Its label's translation key.
    pub fn label(self) -> &'static str {
        match self {
            Tweak::SteamInfo => "hydrant.steam_info",
            Tweak::HideLeaderboards => "hydrant.hide_leaderboards",
            Tweak::HideRankingCard => "hydrant.hide_ranking_card",
            Tweak::HideFeedback => "hydrant.hide_feedback",
        }
    }

    pub fn is_on(self, preferences: &Map<String, Value>) -> bool {
        preferences
            .get(self.key())
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn tweaks_are_on_until_turned_off() {
        for tweak in Tweak::ALL {
            let stored = |value: Value| Map::from_iter([(tweak.key().to_string(), value)]);
            assert!(tweak.is_on(&Map::new()));
            assert!(tweak.is_on(&stored(json!("off"))));
            assert!(!tweak.is_on(&stored(json!(false))));
        }
    }

    #[test]
    fn every_tweak_has_a_label() {
        let locale: Value =
            serde_json::from_str(include_str!("../../../assets/locales/en/translation.json"))
                .unwrap();
        for tweak in Tweak::ALL {
            let pointer = format!("/{}", tweak.label().replace('.', "/"));
            assert!(locale.pointer(&pointer).is_some(), "{pointer}");
        }
    }
}
