//! Per-server I/O shared across event changes. Mutable sampling and retry
//! state stays on the individual event, never on these handles.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use redis::RedisError;
use sea_orm::DbErr;

use crate::db::query::batch::{EventWriteState, FlushBatch, FlushOutcome};
use crate::model::enums::SekaiServerRegion;
use crate::model::sekai::{BorderRankingResponse, Top100RankingResponse};
use crate::model::tracker::{PlayerEventRankingRecordSchema, RankState};
use crate::privacy::UidAnonymizer;
use crate::sekai_api::error::SekaiApiError;

#[derive(Clone)]
pub(crate) struct TrackerDeps {
    pub source: Arc<dyn RankingSource>,
    pub checkpoints: Arc<dyn CheckpointStore>,
    pub writer: Arc<dyn RankingWriter>,
    pub updates: Arc<dyn UpdateSink>,
    pub clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub anonymizer: UidAnonymizer,
}

impl TrackerDeps {
    pub fn now(&self) -> i64 {
        (self.clock)().timestamp()
    }
}

#[async_trait]
pub(crate) trait RankingSource: Send + Sync {
    async fn top100(
        &self,
        server: SekaiServerRegion,
        event: i64,
    ) -> Result<Top100RankingResponse, SekaiApiError>;
    async fn border(
        &self,
        server: SekaiServerRegion,
        event: i64,
    ) -> Result<([u8; 32], BorderRankingResponse), SekaiApiError>;
}

#[async_trait]
pub(crate) trait CheckpointStore: Send + Sync {
    async fn ended(&self, server: SekaiServerRegion, event: i64) -> Result<bool, RedisError>;
    async fn mark_ended(&self, server: SekaiServerRegion, event: i64) -> Result<(), RedisError>;
    async fn load_ranks(
        &self,
        server: SekaiServerRegion,
        event: i64,
    ) -> Result<HashMap<i64, RankState>, RedisError>;
    async fn save_ranks(
        &self,
        server: SekaiServerRegion,
        event: i64,
        changed: &HashMap<i64, RankState>,
    ) -> Result<(), RedisError>;
    async fn border_matches(&self, key: &str, hash: &[u8; 32]) -> Result<bool, RedisError>;
    async fn save_border(&self, key: &str, hash: &[u8; 32]) -> Result<(), RedisError>;
}

#[async_trait]
pub(crate) trait RankingWriter: Send + Sync {
    /// Return the last persisted timestamp so a restart cannot reuse a sample.
    async fn prepare(
        &self,
        server: SekaiServerRegion,
        event: i64,
        world_bloom: bool,
        anonymizer: &UidAnonymizer,
    ) -> Result<Option<i64>, DbErr>;
    async fn heartbeat(&self, event: i64, timestamp: i64, status: i16) -> Result<(), DbErr>;
    /// Implementations may advance the memo and chapter baseline only after commit.
    async fn flush(
        &self,
        batch: FlushBatch<'_>,
        state: &mut EventWriteState,
    ) -> Result<FlushOutcome, DbErr>;
    async fn refresh_profiles(
        &self,
        server: SekaiServerRegion,
        anonymizer: &UidAnonymizer,
        records: &[PlayerEventRankingRecordSchema],
        state: &mut EventWriteState,
    ) -> Result<(), DbErr>;
    /// Deferred storage upkeep. Runs after an operation's updates were
    /// published, so it never delays what clients see.
    async fn upkeep(&self) {}
}

#[async_trait]
pub(crate) trait UpdateSink: Send + Sync {
    async fn begin(&self, server: SekaiServerRegion, event: i64);
    async fn abort(&self, server: SekaiServerRegion, event: i64, message: &'static str);
    async fn finish(
        &self,
        server: SekaiServerRegion,
        event: i64,
        lsn: Option<String>,
        timestamp: i64,
        message: &'static str,
    ) -> Option<i64>;
    fn notify(&self, server: SekaiServerRegion, event: i64, timestamp: i64, version: Option<i64>);
}
