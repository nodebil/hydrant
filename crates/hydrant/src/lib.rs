use serde_json::{Map, Value};

pub mod browser;
pub mod feed;
pub mod fitgirl;
pub mod gamebounty;
pub mod html;
pub mod sources;
pub mod steam;
pub mod steamgg;
pub mod steamrip;
pub mod titles;

pub const NAME: &str = "Hydrant";
pub const APP_ID: &str = "dev.nodebil.hydrant";
pub const DATA_FOLDER: &str = "hydrant";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tweak {
    FastDownloads,
    SteamInfo,
    HideLeaderboards,
    HideRankingCard,
    HideFeedback,
}

impl Tweak {
    pub const ALL: [Tweak; 5] = [
        Tweak::FastDownloads,
        Tweak::SteamInfo,
        Tweak::HideLeaderboards,
        Tweak::HideRankingCard,
        Tweak::HideFeedback,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Tweak::FastDownloads => "hydrantFastDownloads",
            Tweak::SteamInfo => "hydrantSteamInfo",
            Tweak::HideLeaderboards => "hydrantHideLeaderboards",
            Tweak::HideRankingCard => "hydrantHideRankingCard",
            Tweak::HideFeedback => "hydrantHideFeedback",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tweak::FastDownloads => "hydrant.fast_downloads",
            Tweak::SteamInfo => "hydrant.steam_info",
            Tweak::HideLeaderboards => "hydrant.hide_leaderboards",
            Tweak::HideRankingCard => "hydrant.hide_ranking_card",
            Tweak::HideFeedback => "hydrant.hide_feedback",
        }
    }

    /// A line under the label that says more, for the tweaks that need one.
    pub fn hint(self) -> Option<&'static str> {
        match self {
            Tweak::FastDownloads => Some("hydrant.fast_downloads_hint"),
            _ => None,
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
        for key in Tweak::ALL
            .iter()
            .flat_map(|tweak| [Some(tweak.label()), tweak.hint()])
            .flatten()
        {
            let pointer = format!("/{}", key.replace('.', "/"));
            assert!(locale.pointer(&pointer).is_some(), "{pointer}");
        }
    }
}
