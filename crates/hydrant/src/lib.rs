use serde_json::{Map, Value};

pub mod browser;
pub mod feed;
pub mod fitgirl;
pub mod gamebounty;
pub mod hosts;
pub mod html;
pub mod json;
pub mod ranking;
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
    SteamBuilds,
    PauseTrailer,
    HideLeaderboards,
    HideRankingCard,
    HideFeedback,
}

impl Tweak {
    pub const ALL: [Tweak; 7] = [
        Tweak::FastDownloads,
        Tweak::SteamInfo,
        Tweak::SteamBuilds,
        Tweak::PauseTrailer,
        Tweak::HideLeaderboards,
        Tweak::HideRankingCard,
        Tweak::HideFeedback,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Tweak::FastDownloads => "hydrantFastDownloads",
            Tweak::SteamInfo => "hydrantSteamInfo",
            Tweak::SteamBuilds => "hydrantSteamBuilds",
            Tweak::PauseTrailer => "hydrantPauseTrailer",
            Tweak::HideLeaderboards => "hydrantHideLeaderboards",
            Tweak::HideRankingCard => "hydrantHideRankingCard",
            Tweak::HideFeedback => "hydrantHideFeedback",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tweak::FastDownloads => "hydrant.fast_downloads",
            Tweak::SteamInfo => "hydrant.steam_info",
            Tweak::SteamBuilds => "hydrant.steam_builds",
            Tweak::PauseTrailer => "hydrant.pause_trailer",
            Tweak::HideLeaderboards => "hydrant.hide_leaderboards",
            Tweak::HideRankingCard => "hydrant.hide_ranking_card",
            Tweak::HideFeedback => "hydrant.hide_feedback",
        }
    }

    /// A line under the label that says more, for the tweaks that need one.
    pub fn hint(self) -> Option<&'static str> {
        match self {
            Tweak::FastDownloads => Some("hydrant.fast_downloads_hint"),
            Tweak::SteamBuilds => Some("hydrant.steam_builds_hint"),
            _ => None,
        }
    }

    fn default_on(self) -> bool {
        !matches!(
            self,
            Tweak::HideLeaderboards | Tweak::HideRankingCard | Tweak::HideFeedback
        )
    }

    pub fn is_on(self, preferences: &Map<String, Value>) -> bool {
        preferences
            .get(self.key())
            .and_then(Value::as_bool)
            .unwrap_or(self.default_on())
    }
}
