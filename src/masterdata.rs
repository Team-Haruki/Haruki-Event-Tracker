//! `EventDataParser` — reads `events.json` / `worldBlooms.json` from the
//! per-server master data directory and produces an `EventStatus` for the
//! current real-world wallclock. Direct port of `tracker/eventparser.go`.
//!
//! The Go version exposed a generic hash-cached `LoadData(path) interface{}`
//! that turned out to be dead code (no caller); we drop it.
//!
//! Parsed documents are cached against a storage fingerprint (stat/HEAD:
//! last-modified + size + etag): the per-tick cost is one metadata probe
//! instead of a full read + multi-MB JSON parse — which matters double when
//! `master_data_dir` is a remote (S3/HTTP) location. Status computation is
//! pure wallclock math and still runs on every call.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use thiserror::Error;

use crate::model::enums::{
    SekaiEventStatus, SekaiEventType, SekaiServerRegion, SekaiWorldBloomType,
};
use crate::model::event::{Event, EventStatus, WorldBloom, WorldBloomChapterStatus};
use crate::storage::{StorageError, StorageRoot};

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("read master data file `{path}`: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parse master data file `{path}`: {source}")]
    Parse {
        path: String,
        #[source]
        source: sonic_rs::Error,
    },
    #[error("master data storage: {0}")]
    Storage(#[source] Box<StorageError>),
}

impl From<StorageError> for ParseError {
    fn from(source: StorageError) -> Self {
        Self::Storage(Box::new(source))
    }
}

type Fingerprint = (Option<i64>, u64, Option<String>);

/// Minimum spacing between storage fingerprint probes. At second-level
/// tracker cadence a stat/HEAD per tick is pure overhead (master data
/// changes at most a few times a day); within this window the cached
/// document is served without touching storage.
const STAT_MIN_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct CachedDoc<T> {
    fingerprint: Fingerprint,
    checked_at: Instant,
    value: Arc<T>,
}

#[derive(Debug, Clone)]
pub struct EventDataParser {
    server: SekaiServerRegion,
    master_data: StorageRoot,
    events_cache: Arc<Mutex<Option<CachedDoc<Vec<Event>>>>>,
    chapters_cache: Arc<Mutex<Option<CachedDoc<Vec<WorldBloom>>>>>,
}

impl EventDataParser {
    pub fn new(server: SekaiServerRegion, master_dir: impl AsRef<str>) -> Result<Self, ParseError> {
        Ok(Self {
            server,
            master_data: StorageRoot::from_dir_location(master_dir.as_ref())?,
            events_cache: Arc::default(),
            chapters_cache: Arc::default(),
        })
    }

    pub fn server(&self) -> SekaiServerRegion {
        self.server
    }

    /// Drop both cached documents so the next tick re-reads them, bypassing
    /// the stat throttle. Driven by the registry's `master-updated` webhook.
    pub fn invalidate(&self) {
        *self
            .events_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .chapters_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub async fn load_event_data(&self) -> Result<Arc<Vec<Event>>, ParseError> {
        self.load_json_cached("events.json", &self.events_cache)
            .await
    }

    pub async fn load_world_bloom_chapter_data(&self) -> Result<Arc<Vec<WorldBloom>>, ParseError> {
        self.load_json_cached("worldBlooms.json", &self.chapters_cache)
            .await
    }

    /// Returns one `WorldBloomChapterStatus` per `game_character_id` for
    /// the given `event_id`, skipping the `Finale` chapter (which is the
    /// joint chapter, not a per-character one) and chapters of an unknown type.
    #[tracing::instrument(skip(self), fields(server = %self.server, event_id))]
    pub async fn get_world_bloom_character_statuses(
        &self,
        event_id: i64,
    ) -> Result<HashMap<i64, WorldBloomChapterStatus>, ParseError> {
        self.chapter_statuses_at(event_id, Utc::now().timestamp_millis())
            .await
    }

    async fn chapter_statuses_at(
        &self,
        event_id: i64,
        now: i64,
    ) -> Result<HashMap<i64, WorldBloomChapterStatus>, ParseError> {
        let chapters = self.load_world_bloom_chapter_data().await?;
        let mut out = HashMap::new();
        for chapter in chapters.iter() {
            if chapter.event_id != event_id {
                continue;
            }
            if chapter.world_bloom_chapter_type != SekaiWorldBloomType::GameCharacter {
                continue;
            }
            let status = if chapter.chapter_end_at <= now {
                SekaiEventStatus::Ended
            } else if chapter.aggregate_at < now && now < chapter.chapter_end_at {
                SekaiEventStatus::Aggregating
            } else if chapter.chapter_start_at < now && now < chapter.aggregate_at {
                SekaiEventStatus::Ongoing
            } else {
                SekaiEventStatus::NotStarted
            };
            out.insert(
                chapter.game_character_id,
                WorldBloomChapterStatus {
                    server: self.server,
                    event_id,
                    character_id: chapter.game_character_id,
                    chapter_status: status,
                },
            );
        }
        Ok(out)
    }

    /// Walks `events.json` and returns the `EventStatus` for the first
    /// event whose `start_at < now < closed_at` window covers the current
    /// wallclock — matches Go's `GetCurrentEventStatus`. `Ok(None)` means
    /// no event is active.
    #[tracing::instrument(skip(self), fields(server = %self.server))]
    pub async fn get_current_event_status(&self) -> Result<Option<EventStatus>, ParseError> {
        self.current_event_with_clock(Utc::now).await
    }

    pub(crate) async fn current_event_with_clock(
        &self,
        clock: impl FnOnce() -> chrono::DateTime<Utc>,
    ) -> Result<Option<EventStatus>, ParseError> {
        let events = self.load_event_data().await?;
        let now = clock().timestamp_millis();
        for event in events.iter() {
            if !(event.start_at < now && now < event.closed_at) {
                continue;
            }
            let mut remain = String::new();
            let status = if event.start_at < now && now < event.aggregate_at {
                let remain_secs = (event.aggregate_at - now) / 1000;
                remain = event_time_remain(remain_secs as f64, true, self.server);
                SekaiEventStatus::Ongoing
            } else if event.aggregate_at < now && now < event.aggregate_at + 600_000 {
                SekaiEventStatus::Aggregating
            } else {
                SekaiEventStatus::Ended
            };
            let chapter_statuses = if event.event_type == SekaiEventType::WorldBloom {
                self.chapter_statuses_at(event.id, now).await?
            } else {
                HashMap::new()
            };
            return Ok(Some(EventStatus {
                server: self.server,
                event_id: event.id,
                event_type: event.event_type,
                event_status: status,
                remain,
                assetbundle_name: event.assetbundle_name.clone(),
                chapter_statuses,
                detail: event.clone(),
            }));
        }
        Ok(None)
    }

    /// Serve the parsed document from cache while the storage fingerprint
    /// is unchanged. A backend that reports neither last-modified nor etag
    /// (or a failing stat) degrades to reading every call.
    async fn load_json_cached<T: for<'de> serde::Deserialize<'de>>(
        &self,
        path: &str,
        cache: &Mutex<Option<CachedDoc<T>>>,
    ) -> Result<Arc<T>, ParseError> {
        {
            let cached = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(doc) = cached.as_ref()
                && doc.checked_at.elapsed() < STAT_MIN_INTERVAL
            {
                return Ok(doc.value.clone());
            }
        }
        let fingerprint = match self.master_data.fingerprint(path).await {
            Ok(fp @ ((Some(_), _, _) | (_, _, Some(_)))) => Some(fp),
            Ok(_) => None,
            Err(err) => {
                tracing::debug!(%err, path, "master data stat failed; reading directly");
                None
            }
        };
        if let Some(fingerprint) = &fingerprint {
            let mut cached = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(doc) = cached.as_mut()
                && &doc.fingerprint == fingerprint
            {
                doc.checked_at = Instant::now();
                return Ok(doc.value.clone());
            }
        }
        let value: Arc<T> = Arc::new(self.load_json(path).await?);
        if let Some(fingerprint) = fingerprint {
            *cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CachedDoc {
                fingerprint,
                checked_at: Instant::now(),
                value: value.clone(),
            });
        }
        Ok(value)
    }

    async fn load_json<T: for<'de> serde::Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<T, ParseError> {
        let bytes = self.master_data.read(path).await?;
        sonic_rs::from_slice(&bytes).map_err(|source| ParseError::Parse {
            path: path.to_owned(),
            source,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct TimeUnit {
    second: &'static str,
    minute: &'static str,
    hour: &'static str,
    day: &'static str,
}

const TIME_UNITS_JP: TimeUnit = TimeUnit {
    second: "秒",
    minute: "分",
    hour: "小时",
    day: "天",
};
const TIME_UNITS_TW: TimeUnit = TimeUnit {
    second: "秒",
    minute: "分",
    hour: "小時",
    day: "天",
};
const TIME_UNITS_EN: TimeUnit = TimeUnit {
    second: "s",
    minute: "m",
    hour: "h",
    day: "d",
};
const TIME_UNITS_KR: TimeUnit = TimeUnit {
    second: "초",
    minute: "분",
    hour: "시간",
    day: "일",
};

fn time_units(server: SekaiServerRegion) -> TimeUnit {
    // JP and CN share zh-cn-style units; TW gets traditional, EN gets ASCII,
    // KR gets hangul. Matches Go `GetTimeTranslations`.
    match server {
        SekaiServerRegion::Jp | SekaiServerRegion::Cn => TIME_UNITS_JP,
        SekaiServerRegion::Tw => TIME_UNITS_TW,
        SekaiServerRegion::En => TIME_UNITS_EN,
        SekaiServerRegion::Kr => TIME_UNITS_KR,
    }
}

/// Format a "remaining time" string. Recursively splits days/hours/min/sec
/// in the locale of `server`. `show_seconds = false` truncates the trailing
/// seconds component on > 1-minute windows.
pub fn event_time_remain(remain: f64, show_seconds: bool, server: SekaiServerRegion) -> String {
    let t = time_units(server);
    let n = remain as i64;
    if remain < 60.0 {
        if show_seconds {
            return format!("{n}{}", t.second);
        }
        return format!("0{}", t.minute);
    }
    if remain < 3600.0 {
        let minutes = n / 60;
        let seconds = n % 60;
        if show_seconds {
            return format!("{minutes}{}{seconds}{}", t.minute, t.second);
        }
        return format!("{minutes}{}", t.minute);
    }
    if remain < 86_400.0 {
        let hours = n / 3600;
        let rem = n - 3600 * hours;
        let minutes = rem / 60;
        let seconds = rem % 60;
        if show_seconds {
            return format!(
                "{hours}{}{minutes}{}{seconds}{}",
                t.hour, t.minute, t.second
            );
        }
        return format!("{hours}{}{minutes}{}", t.hour, t.minute);
    }
    let days = n / 86_400;
    let rem = (n - 86_400 * days) as f64;
    format!(
        "{days}{}{}",
        t.day,
        event_time_remain(rem, show_seconds, server)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remain_under_minute() {
        assert_eq!(event_time_remain(45.0, true, SekaiServerRegion::En), "45s");
        assert_eq!(event_time_remain(45.0, false, SekaiServerRegion::En), "0m");
    }

    #[tokio::test]
    async fn loads_current_event_from_file_uri_master_data() {
        let dir = std::env::temp_dir().join(format!(
            "haruki-parser-file-uri-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = Utc::now().timestamp_millis();
        let events = format!(
            r#"[{{
                "id": 999998,
                "eventType": "marathon",
                "name": "Smoke",
                "assetbundleName": "smoke",
                "bgmAssetbundleName": "smoke_bgm",
                "eventOnlyComponentDisplayStartAt": {start},
                "startAt": {start},
                "aggregateAt": {aggregate},
                "rankingAnnounceAt": {aggregate},
                "distributionStartAt": {start},
                "eventOnlyComponentDisplayEndAt": {closed},
                "closedAt": {closed},
                "distributionEndAt": {closed},
                "unit": "none"
            }}]"#,
            start = now - 60_000,
            aggregate = now + 600_000,
            closed = now + 1_200_000
        );
        std::fs::write(dir.join("events.json"), events).unwrap();
        std::fs::write(dir.join("worldBlooms.json"), "[]").unwrap();

        let uri = format!("file://{}", dir.display());
        let parser = EventDataParser::new(SekaiServerRegion::Jp, uri).unwrap();
        let event = parser.get_current_event_status().await.unwrap().unwrap();

        assert_eq!(event.event_id, 999998);
        assert_eq!(event.event_status, SekaiEventStatus::Ongoing);

        let _ = std::fs::remove_file(dir.join("events.json"));
        let _ = std::fs::remove_file(dir.join("worldBlooms.json"));
        let _ = std::fs::remove_dir(dir);
    }

    #[tokio::test]
    async fn an_event_with_a_new_unit_does_not_hide_the_current_one() {
        let dir = std::env::temp_dir().join(format!(
            "haruki-parser-new-unit-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = Utc::now().timestamp_millis();
        let entry = |id: i64, unit: &str, start: i64| {
            let aggregate = start + 600_000;
            let closed = start + 1_200_000;
            format!(
                r#"{{
                    "id": {id},
                    "eventType": "marathon",
                    "name": "Smoke",
                    "assetbundleName": "smoke",
                    "bgmAssetbundleName": "smoke_bgm",
                    "eventOnlyComponentDisplayStartAt": {start},
                    "startAt": {start},
                    "aggregateAt": {aggregate},
                    "rankingAnnounceAt": {aggregate},
                    "distributionStartAt": {start},
                    "eventOnlyComponentDisplayEndAt": {closed},
                    "closedAt": {closed},
                    "distributionEndAt": {closed},
                    "unit": "{unit}"
                }}"#
            )
        };
        let current = entry(230, "none", now - 60_000);
        for unit in ["piapro", "some_future_unit"] {
            let upcoming = entry(231, unit, now + 86_400_000);
            std::fs::write(dir.join("events.json"), format!("[{current},{upcoming}]")).unwrap();

            let uri = format!("file://{}", dir.display());
            let parser = EventDataParser::new(SekaiServerRegion::Jp, uri).unwrap();
            let event = parser.get_current_event_status().await.unwrap().unwrap();

            assert_eq!(event.event_id, 230, "{unit}");
            assert_eq!(event.event_status, SekaiEventStatus::Ongoing, "{unit}");
        }

        let _ = std::fs::remove_file(dir.join("events.json"));
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn remain_under_hour() {
        assert_eq!(
            event_time_remain(125.0, true, SekaiServerRegion::En),
            "2m5s"
        );
        assert_eq!(event_time_remain(125.0, false, SekaiServerRegion::En), "2m");
    }

    #[test]
    fn remain_under_day() {
        assert_eq!(
            event_time_remain(3725.0, true, SekaiServerRegion::En),
            "1h2m5s"
        );
    }

    #[test]
    fn remain_multi_day() {
        // 2 days, 3 hours, 4 minutes, 5 seconds = 183_845s
        assert_eq!(
            event_time_remain(183_845.0, true, SekaiServerRegion::En),
            "2d3h4m5s"
        );
    }

    #[test]
    fn remain_locale_jp() {
        assert_eq!(
            event_time_remain(3725.0, true, SekaiServerRegion::Jp),
            "1小时2分5秒"
        );
    }
}
