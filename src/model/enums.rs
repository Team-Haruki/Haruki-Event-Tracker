use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SekaiServerRegion {
    Jp,
    En,
    Tw,
    Kr,
    Cn,
}

impl SekaiServerRegion {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Jp => "jp",
            Self::En => "en",
            Self::Tw => "tw",
            Self::Kr => "kr",
            Self::Cn => "cn",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "jp" => Some(Self::Jp),
            "en" => Some(Self::En),
            "tw" => Some(Self::Tw),
            "kr" => Some(Self::Kr),
            "cn" => Some(Self::Cn),
            _ => None,
        }
    }
}

impl fmt::Display for SekaiServerRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SekaiEventType {
    Marathon,
    CheerfulCarnival,
    WorldBloom,
    /// A type this build does not know. Only its total ranking is tracked.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SekaiWorldBloomType {
    GameCharacter,
    Finale,
    /// A type this build does not know. The chapter is not tracked.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SekaiEventStatus {
    NotStarted,
    Ongoing,
    Aggregating,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SekaiEventSpeedType {
    Hourly,
    SemiDaily,
    Daily,
}

/// Unit an event belongs to. Tracking never depends on it, so a value this
/// build does not know becomes `Unknown`: rejecting it would fail the whole
/// `events.json` and stop the region's tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SekaiUnit {
    None,
    LightSound,
    Idol,
    Street,
    ThemePark,
    SchoolRefusal,
    Piapro,
    #[serde(other)]
    Unknown,
}

pub const SEKAI_EVENT_RANKING_LINES_NORMAL: &[i64] = &[
    10, 20, 30, 40, 50, 100, 200, 300, 400, 500, 1000, 1500, 2000, 2500, 3000, 4000, 5000, 10000,
    20000, 30000, 40000, 50000, 100000, 200000, 300000,
];

pub const SEKAI_EVENT_RANKING_LINES_WORLD_BLOOM: &[i64] = &[
    10, 20, 30, 40, 50, 100, 200, 300, 400, 500, 1000, 2000, 3000, 4000, 5000, 7000, 10000, 20000,
    30000, 40000, 50000, 70000, 100000,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_regions_parse_and_display_all_values() {
        for (raw, region) in [
            ("JP", SekaiServerRegion::Jp),
            ("en", SekaiServerRegion::En),
            ("Tw", SekaiServerRegion::Tw),
            ("kr", SekaiServerRegion::Kr),
            ("cn", SekaiServerRegion::Cn),
        ] {
            assert_eq!(SekaiServerRegion::parse(raw), Some(region));
            assert_eq!(region.to_string(), raw.to_ascii_lowercase());
            assert_eq!(region.as_str(), raw.to_ascii_lowercase());
        }
        assert_eq!(SekaiServerRegion::parse("unknown"), None);
    }

    #[test]
    fn units_parse_known_values_and_keep_unknown_ones_readable() {
        for (raw, unit) in [
            ("none", SekaiUnit::None),
            ("light_sound", SekaiUnit::LightSound),
            ("idol", SekaiUnit::Idol),
            ("street", SekaiUnit::Street),
            ("theme_park", SekaiUnit::ThemePark),
            ("school_refusal", SekaiUnit::SchoolRefusal),
            ("piapro", SekaiUnit::Piapro),
            ("some_future_unit", SekaiUnit::Unknown),
        ] {
            let parsed: SekaiUnit = sonic_rs::from_str(&format!("\"{raw}\"")).unwrap();
            assert_eq!(parsed, unit, "{raw}");
        }
    }
}
