//! `HarukiEventTracker` — per-server orchestrator scheduled by gocron in
//! Go, by `tokio_cron_scheduler` here. Wraps `EventTrackerBase` with the
//! "current event" lifecycle: detect the active event from master data,
//! re-init when the event id rolls forward, handle ended/aggregating
//! short-circuits, and drive the per-chapter World Bloom finalization.
//!
//! Direct port of `tracker/tracker.go`. Owned as
//! `Arc<tokio::sync::Mutex<HarukiEventTracker>>` so the scheduler tick
//! can borrow it mutably for one full pass.

use std::collections::HashMap;

use super::deps::TrackerDeps;
use crate::masterdata::{EventDataParser, ParseError};
use crate::model::enums::{
    SekaiEventStatus, SekaiEventType, SekaiServerRegion, SekaiWorldBloomType,
};
use crate::model::event::{EventStatus, WorldBloomChapterStatus};
use crate::tracker::base::{EventTrackerBase, TrackerError, TrackerTuning};

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("master data: {0}")]
    Parse(#[from] ParseError),
    #[error("tracker: {0}")]
    Tracker(#[from] TrackerError),
    #[error("no active event for server {0}")]
    NoActiveEvent(SekaiServerRegion),
}

pub struct HarukiEventTracker {
    server: SekaiServerRegion,
    deps: TrackerDeps,
    tuning: TrackerTuning,
    parser: EventDataParser,
    inner: Option<EventTrackerBase>,
    stopped: bool,
}

impl HarukiEventTracker {
    pub(crate) fn with_deps(
        server: SekaiServerRegion,
        deps: TrackerDeps,
        tuning: TrackerTuning,
        master_dir: impl AsRef<str>,
    ) -> Result<Self, ParseError> {
        Ok(Self {
            server,
            parser: EventDataParser::new(server, master_dir)?,
            deps,
            tuning,
            inner: None,
            stopped: false,
        })
    }

    pub fn server(&self) -> SekaiServerRegion {
        self.server
    }

    /// Shared handle on the master-data parser (its caches are `Arc`s, so a
    /// clone invalidates the same cache the daemon reads).
    pub fn parser(&self) -> EventDataParser {
        self.parser.clone()
    }

    /// Build a fresh `EventTrackerBase` for the currently-active event and
    /// run its initialization. Mirrors Go `HarukiEventTracker.Init`.
    #[tracing::instrument(skip(self), fields(server = %self.server))]
    pub async fn init(&mut self) -> Result<(), DaemonError> {
        let event = self
            .parser
            .current_event_with_clock(self.deps.clock.as_ref())
            .await?
            .ok_or(DaemonError::NoActiveEvent(self.server))?;
        self.init_event(&event).await
    }

    async fn init_event(&mut self, event: &EventStatus) -> Result<(), DaemonError> {
        if let Some(previous) = self.inner.as_mut() {
            previous.flush_buffered_samples().await?;
        }
        self.warn_about_unknown_types(event).await;
        let is_event_ended = event.event_status == SekaiEventStatus::Ended;
        let mut base = EventTrackerBase::with_deps(
            self.server,
            event.event_id,
            event.event_type,
            is_event_ended,
            self.deps.clone(),
            self.tuning,
            event.chapter_statuses.clone(),
        );
        base.init().await?;
        self.inner = Some(base);
        Ok(())
    }

    /// Says once per event which part of it this build leaves out.
    async fn warn_about_unknown_types(&self, event: &EventStatus) {
        let event_id = event.event_id;
        match event.event_type {
            SekaiEventType::Unknown => {
                tracing::warn!(
                    event_id,
                    "unknown event type, tracking only the total ranking"
                );
            }
            SekaiEventType::WorldBloom => {
                let Ok(chapters) = self.parser.load_world_bloom_chapter_data().await else {
                    return;
                };
                let skipped = chapters
                    .iter()
                    .filter(|c| c.event_id == event_id)
                    .filter(|c| c.world_bloom_chapter_type == SekaiWorldBloomType::Unknown)
                    .count();
                if skipped > 0 {
                    tracing::warn!(
                        event_id,
                        skipped,
                        "World Bloom chapters of an unknown type are not tracked"
                    );
                }
            }
            SekaiEventType::Marathon | SekaiEventType::CheerfulCarnival => {}
        }
    }

    /// Scheduler entry-point. One tracker tick. Logs errors instead of
    /// surfacing them so a single bad fetch doesn't kill the schedule.
    #[tracing::instrument(skip(self), fields(server = %self.server))]
    pub async fn track_ranking_data(&mut self) {
        // A cron callback already dispatched before shutdown may still acquire the lock.
        if self.stopped {
            return;
        }
        let event = match self
            .parser
            .current_event_with_clock(self.deps.clock.as_ref())
            .await
        {
            Ok(Some(e)) => e,
            Ok(None) => {
                tracing::debug!("no active event, skipping tick");
                return;
            }
            Err(err) => {
                tracing::error!(%err, "failed to read current event status");
                return;
            }
        };

        let need_init = match self.inner.as_ref() {
            None => true,
            Some(base) if base.event_id() < event.event_id => {
                tracing::info!(
                    new_event_id = event.event_id,
                    old_event_id = base.event_id(),
                    "new event detected, switching tracker"
                );
                true
            }
            Some(base) if base.event_id() > event.event_id => {
                tracing::warn!(
                    current = base.event_id(),
                    observed = event.event_id,
                    "ignoring older master event"
                );
                return;
            }
            _ => false,
        };
        if need_init && let Err(err) = self.init_event(&event).await {
            tracing::error!(%err, "tracker init failed");
            return;
        }

        if self.handle_tracker_match(&event).await {
            return;
        }

        let Some(base) = self.inner.as_mut() else {
            return;
        };
        tracing::debug!(event_id = event.event_id, "tracking ranking data");
        if let Err(err) = base.record_ranking_data(false, false).await {
            tracing::error!(%err, event_id = event.event_id, "record_ranking_data failed")
        }
    }

    /// Returns `true` when the caller should skip the main
    /// `record_ranking_data` for this tick (event already done /
    /// aggregating / just finalized).
    async fn handle_tracker_match(&mut self, event: &EventStatus) -> bool {
        let Some(base) = self.inner.as_mut() else {
            return false;
        };
        if base.is_event_ended() {
            if let Err(err) = base.refresh_after_end().await {
                tracing::error!(
                    %err,
                    event_id = event.event_id,
                    "post-end refresh failed"
                );
            }
            return true;
        }
        if event.event_status == SekaiEventStatus::Aggregating {
            tracing::debug!(event_id = event.event_id, "event aggregating, skipping");
            // Samples buffered before the cutoff must not wait for the final record.
            if let Err(err) = base.flush_buffered_samples().await {
                tracing::error!(
                    %err,
                    event_id = event.event_id,
                    "failed to flush buffered samples while aggregating"
                );
            }
            return true;
        }
        if Self::handle_event_ended(base, event).await {
            return true;
        }
        if event.event_type == SekaiEventType::WorldBloom {
            Self::handle_world_bloom(base, event).await;
        }
        false
    }

    async fn handle_event_ended(base: &mut EventTrackerBase, event: &EventStatus) -> bool {
        if event.event_status != SekaiEventStatus::Ended || base.is_event_ended() {
            return false;
        }
        tracing::info!(event_id = event.event_id, "event ended, finalizing");
        if let Err(err) = base.record_ranking_data(false, true).await {
            tracing::error!(%err, event_id = event.event_id, "final record_ranking_data failed");
            return true;
        }
        base.set_event_ended(true).await;
        true
    }

    async fn handle_world_bloom(base: &mut EventTrackerBase, event: &EventStatus) {
        if !world_bloom_statuses_equal(base.world_bloom_statuses(), &event.chapter_statuses) {
            base.set_world_bloom_statuses(event.chapter_statuses.clone());
        }

        // Iterate every chapter — overlap periods are intentional in Go.
        for (&character_id, detail) in &event.chapter_statuses {
            Self::handle_world_bloom_chapter(base, event, character_id, detail).await;
        }
    }

    async fn handle_world_bloom_chapter(
        base: &mut EventTrackerBase,
        event: &EventStatus,
        character_id: i64,
        detail: &WorldBloomChapterStatus,
    ) -> bool {
        match detail.chapter_status {
            SekaiEventStatus::NotStarted => false,
            SekaiEventStatus::Aggregating => {
                tracing::info!(
                    event_id = event.event_id,
                    character_id,
                    "WB chapter aggregating, skipping"
                );
                false
            }
            SekaiEventStatus::Ended => {
                if base.is_world_bloom_chapter_ended(character_id) {
                    return false;
                }
                tracing::info!(
                    event_id = event.event_id,
                    character_id,
                    "WB chapter ended, finalizing"
                );
                if let Err(err) = base.record_ranking_data(true, true).await {
                    tracing::error!(
                        %err,
                        event_id = event.event_id,
                        character_id,
                        "WB final record_ranking_data failed"
                    );
                    return false;
                }
                base.set_world_bloom_chapter_ended(character_id, true);
                true
            }
            _ => false,
        }
    }

    /// Drain the inner tracker's pending write buffer. Called from graceful
    /// shutdown so buffered samples survive a restart.
    pub async fn flush_on_shutdown(&mut self) {
        if let Err(err) = self.stop_and_flush().await {
            tracing::error!(%err,"shutdown flush failed after retry");
        }
    }

    pub(crate) async fn stop_and_flush(&mut self) -> Result<(), TrackerError> {
        self.stopped = true;
        if let Some(base) = self.inner.as_mut() {
            base.drain_on_shutdown().await?;
        }
        Ok(())
    }
}

fn world_bloom_statuses_equal(
    a: &HashMap<i64, WorldBloomChapterStatus>,
    b: &HashMap<i64, WorldBloomChapterStatus>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, v)| {
        b.get(k).is_some_and(|bv| {
            v.server == bv.server
                && v.event_id == bv.event_id
                && v.character_id == bv.character_id
                && v.chapter_status == bv.chapter_status
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::testing::{Memory, event_status};

    fn chapter(
        event_id: i64,
        character_id: i64,
        status: SekaiEventStatus,
    ) -> WorldBloomChapterStatus {
        WorldBloomChapterStatus {
            server: SekaiServerRegion::Jp,
            event_id,
            character_id,
            chapter_status: status,
        }
    }

    #[test]
    fn world_bloom_status_comparison_checks_every_field() {
        let original = HashMap::from([(10, chapter(1, 10, SekaiEventStatus::Ongoing))]);
        assert!(world_bloom_statuses_equal(&original, &original));
        assert!(!world_bloom_statuses_equal(&original, &HashMap::new()));
        for changed in [
            chapter(2, 10, SekaiEventStatus::Ongoing),
            chapter(1, 11, SekaiEventStatus::Ongoing),
            chapter(1, 10, SekaiEventStatus::Ended),
            WorldBloomChapterStatus {
                server: SekaiServerRegion::En,
                ..chapter(1, 10, SekaiEventStatus::Ongoing)
            },
        ] {
            assert!(!world_bloom_statuses_equal(
                &original,
                &HashMap::from([(10, changed)])
            ));
        }
    }

    #[tokio::test]
    async fn daemon_handles_empty_master_data_and_aggregating_events() {
        let root = std::env::temp_dir().join(format!("haruki-daemon-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("events.json"), "[]").unwrap();
        std::fs::write(root.join("worldBlooms.json"), "[]").unwrap();

        let mut daemon = HarukiEventTracker::with_deps(
            SekaiServerRegion::Jp,
            Memory::fixture_deps(),
            TrackerTuning::default(),
            root.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(daemon.server(), SekaiServerRegion::Jp);
        assert!(matches!(
            daemon.init().await,
            Err(DaemonError::NoActiveEvent(_))
        ));
        daemon.track_ranking_data().await;

        let event_id = 100;
        let aggregating = event_status(
            event_id,
            SekaiEventType::Marathon,
            SekaiEventStatus::Aggregating,
            HashMap::new(),
        );
        daemon.init_event(&aggregating).await.unwrap();
        assert!(daemon.handle_tracker_match(&aggregating).await);
        let ongoing = event_status(
            event_id,
            SekaiEventType::Marathon,
            SekaiEventStatus::Ongoing,
            HashMap::new(),
        );
        assert!(!daemon.handle_tracker_match(&ongoing).await);
        daemon.inner = None;
        assert!(!daemon.handle_tracker_match(&ongoing).await);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn world_bloom_helpers_skip_inactive_chapters() {
        let event_id = 200;
        let mut base = EventTrackerBase::with_deps(
            SekaiServerRegion::Jp,
            event_id,
            SekaiEventType::WorldBloom,
            false,
            Memory::fixture_deps(),
            TrackerTuning::default(),
            HashMap::new(),
        );
        let statuses = HashMap::from([
            (10, chapter(event_id, 10, SekaiEventStatus::NotStarted)),
            (11, chapter(event_id, 11, SekaiEventStatus::Aggregating)),
        ]);
        let event = event_status(
            event_id,
            SekaiEventType::WorldBloom,
            SekaiEventStatus::Ongoing,
            statuses,
        );
        HarukiEventTracker::handle_world_bloom(&mut base, &event).await;
        assert!(!HarukiEventTracker::handle_event_ended(&mut base, &event).await);
        assert!(
            !HarukiEventTracker::handle_world_bloom_chapter(
                &mut base,
                &event,
                10,
                &chapter(event_id, 10, SekaiEventStatus::NotStarted),
            )
            .await
        );
    }
}
