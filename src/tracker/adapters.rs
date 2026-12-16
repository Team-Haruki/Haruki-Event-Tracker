//! Production I/O bindings and compatibility constructors.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use redis::{RedisError, aio::ConnectionManager};
use sea_orm::DbErr;

use super::base::{EventTrackerBase, TrackerTuning};
use super::daemon::HarukiEventTracker;
use super::deps::{CheckpointStore, RankingSource, RankingWriter, TrackerDeps, UpdateSink};
use super::invalidation::CacheInvalidation;
use super::{cache, state};
use crate::db::engine::DatabaseEngine;
use crate::db::privacy::ensure_user_table_extensions;
use crate::db::query::batch::{EventWriteState, FlushBatch, FlushOutcome};
use crate::db::query::heartbeat::{fetch_latest_heartbeat, write_heartbeat};
use crate::db::schema::create_event_tables;
use crate::masterdata::ParseError;
use crate::model::enums::{SekaiEventType, SekaiServerRegion};
use crate::model::event::WorldBloomChapterStatus;
use crate::model::sekai::{BorderRankingResponse, Top100RankingResponse};
use crate::model::tracker::{PlayerEventRankingRecordSchema, RankState};
use crate::privacy::UidAnonymizer;
use crate::realtime::{RealtimeHub, RealtimeTopic};
use crate::sekai_api::client::HarukiSekaiAPIClient;
use crate::sekai_api::error::SekaiApiError;

impl HarukiEventTracker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        server: SekaiServerRegion,
        api: HarukiSekaiAPIClient,
        redis: redis::aio::ConnectionManager,
        invalidation: CacheInvalidation,
        db: Arc<DatabaseEngine>,
        realtime: RealtimeHub,
        anonymizer: UidAnonymizer,
        tuning: TrackerTuning,
        master_dir: impl AsRef<str>,
    ) -> Result<Self, ParseError> {
        Self::with_deps(
            server,
            TrackerDeps::production(api, redis, db, invalidation, Some(realtime), anonymizer),
            tuning,
            master_dir,
        )
    }
}

impl EventTrackerBase {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        server: SekaiServerRegion,
        event_id: i64,
        event_type: SekaiEventType,
        is_event_ended: bool,
        db: Arc<DatabaseEngine>,
        redis: redis::aio::ConnectionManager,
        invalidation: CacheInvalidation,
        api: HarukiSekaiAPIClient,
        anonymizer: UidAnonymizer,
        tuning: TrackerTuning,
        world_bloom_statuses: HashMap<i64, WorldBloomChapterStatus>,
    ) -> Self {
        Self::with_deps(
            server,
            event_id,
            event_type,
            is_event_ended,
            TrackerDeps::production(api, redis, db, invalidation, None, anonymizer),
            tuning,
            world_bloom_statuses,
        )
    }
}

impl TrackerDeps {
    pub(crate) fn production(
        api: HarukiSekaiAPIClient,
        redis: ConnectionManager,
        db: Arc<DatabaseEngine>,
        invalidation: CacheInvalidation,
        realtime: Option<RealtimeHub>,
        anonymizer: UidAnonymizer,
    ) -> Self {
        Self {
            source: Arc::new(api),
            checkpoints: Arc::new(redis),
            writer: db.clone(),
            updates: Arc::new(LiveUpdates {
                db,
                invalidation,
                realtime,
            }),
            clock: Arc::new(Utc::now),
            anonymizer,
        }
    }
}

#[async_trait]
impl RankingSource for HarukiSekaiAPIClient {
    async fn top100(
        &self,
        server: SekaiServerRegion,
        event: i64,
    ) -> Result<Top100RankingResponse, SekaiApiError> {
        self.get_top100(server, event).await
    }
    async fn border(
        &self,
        server: SekaiServerRegion,
        event: i64,
    ) -> Result<([u8; 32], BorderRankingResponse), SekaiApiError> {
        self.get_border(server, event).await
    }
}

#[async_trait]
impl CheckpointStore for ConnectionManager {
    async fn ended(&self, server: SekaiServerRegion, event: i64) -> Result<bool, RedisError> {
        state::check_event_ended_flag(&mut self.clone(), server, event).await
    }
    async fn mark_ended(&self, server: SekaiServerRegion, event: i64) -> Result<(), RedisError> {
        state::set_event_ended_flag(&mut self.clone(), server, event).await
    }
    async fn load_ranks(
        &self,
        server: SekaiServerRegion,
        event: i64,
    ) -> Result<HashMap<i64, RankState>, RedisError> {
        state::load_rank_state(&mut self.clone(), server, event).await
    }
    async fn save_ranks(
        &self,
        server: SekaiServerRegion,
        event: i64,
        changed: &HashMap<i64, RankState>,
    ) -> Result<(), RedisError> {
        state::save_rank_state(&mut self.clone(), server, event, changed).await
    }
    async fn border_matches(&self, key: &str, hash: &[u8; 32]) -> Result<bool, RedisError> {
        cache::check_cache(&mut self.clone(), key, hash).await
    }
    async fn save_border(&self, key: &str, hash: &[u8; 32]) -> Result<(), RedisError> {
        cache::store_cache(&mut self.clone(), key, hash).await
    }
}

#[async_trait]
impl RankingWriter for DatabaseEngine {
    async fn prepare(
        &self,
        server: SekaiServerRegion,
        event: i64,
        world_bloom: bool,
        anonymizer: &UidAnonymizer,
    ) -> Result<Option<i64>, DbErr> {
        create_event_tables(self, server, event, world_bloom).await?;
        ensure_user_table_extensions(self, server, event, anonymizer).await?;
        Ok(fetch_latest_heartbeat(self, event)
            .await?
            .map(|(timestamp, _)| timestamp))
    }
    async fn heartbeat(&self, event: i64, timestamp: i64, status: i16) -> Result<(), DbErr> {
        write_heartbeat(self, event, timestamp, status).await
    }
    async fn flush(
        &self,
        batch: FlushBatch<'_>,
        state: &mut EventWriteState,
    ) -> Result<FlushOutcome, DbErr> {
        state.flush(self, batch).await
    }
    async fn refresh_profiles(
        &self,
        server: SekaiServerRegion,
        anonymizer: &UidAnonymizer,
        records: &[PlayerEventRankingRecordSchema],
        state: &mut EventWriteState,
    ) -> Result<(), DbErr> {
        state
            .refresh_profiles(self, server, anonymizer, records)
            .await
    }
    async fn upkeep(&self) {
        if let Err(err) = self.checkpoint_wal_if_due().await {
            tracing::warn!(%err, "deferred SQLite WAL checkpoint failed");
        }
    }
}

struct LiveUpdates {
    db: Arc<DatabaseEngine>,
    invalidation: CacheInvalidation,
    realtime: Option<RealtimeHub>,
}

#[async_trait]
impl UpdateSink for LiveUpdates {
    async fn begin(&self, server: SekaiServerRegion, event: i64) {
        self.invalidation.clone().begin(server, event).await;
    }
    async fn abort(&self, server: SekaiServerRegion, event: i64, message: &'static str) {
        self.invalidation
            .clone()
            .abort(server, event, message)
            .await;
    }
    async fn finish(
        &self,
        server: SekaiServerRegion,
        event: i64,
        lsn: Option<String>,
        timestamp: i64,
        message: &'static str,
    ) -> Option<i64> {
        self.invalidation
            .clone()
            .finish_at(server, event, &self.db, lsn, timestamp, message)
            .await
    }
    fn notify(&self, server: SekaiServerRegion, event: i64, timestamp: i64, version: Option<i64>) {
        if let Some(hub) = &self.realtime {
            hub.notify_update(RealtimeTopic::new(server, event), timestamp, version);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realtime::RealtimeMessage;
    use crate::tracker::testing::Memory;

    #[tokio::test]
    async fn redis_checkpoints_and_realtime_observe_the_sqlite_commit() {
        let Ok(url) = std::env::var("HARUKI_COVERAGE_REDIS_URL") else {
            return;
        };
        let mut redis = ConnectionManager::new(redis::Client::open(url).unwrap())
            .await
            .unwrap();
        let db = Arc::new(crate::db::query::web::tests::sqlite_engine().await);
        let realtime = RealtimeHub::new();
        let mut rx = realtime.subscribe();
        let mut deps = TrackerDeps::production(
            HarukiSekaiAPIClient::new("http://127.0.0.1", "").unwrap(),
            redis.clone(),
            db.clone(),
            CacheInvalidation::LocalRedis(redis.clone()),
            Some(realtime),
            UidAnonymizer::disabled(),
        );
        let fake = Memory::fixture_deps();
        deps.source = fake.source;
        deps.clock = fake.clock;
        let event = Utc::now().timestamp_micros();
        let server = SekaiServerRegion::Jp;
        let mut tracker = EventTrackerBase::with_deps(
            server,
            event,
            SekaiEventType::Marathon,
            false,
            deps,
            TrackerTuning::default(),
            HashMap::new(),
        );
        tracker.init().await.unwrap();
        assert!(tracker.record_ranking_data(false, false).await.unwrap());
        let RealtimeMessage::Updated {
            topic,
            timestamp,
            version,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected update")
        };
        assert_eq!(topic, RealtimeTopic::new(server, event));
        assert_eq!(version, Some(1));
        assert_eq!(
            fetch_latest_heartbeat(&db, event).await.unwrap(),
            Some((timestamp, 0))
        );
        assert_eq!(
            state::load_rank_state(&mut redis, server, event)
                .await
                .unwrap()[&1]
                .score,
            100
        );
        assert!(
            cache::check_cache(
                &mut redis,
                &format!("jp-event-{event}-main-border"),
                &[5; 32]
            )
            .await
            .unwrap()
        );
        assert!(!tracker.record_ranking_data(false, false).await.unwrap());
        assert!(rx.try_recv().is_err());
    }
}
