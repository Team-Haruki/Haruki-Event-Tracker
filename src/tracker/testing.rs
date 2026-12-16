//! In-memory tracker adapters for failure injection and commit ordering tests.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::DateTime;
use redis::RedisError;
use sea_orm::DbErr;

use crate::db::query::batch::{EventWriteState, FlushBatch, FlushOutcome};
use crate::model::enums::SekaiUnit;
use crate::model::enums::{SekaiEventStatus, SekaiEventType, SekaiServerRegion as Region};
use crate::model::event::{Event, EventStatus, WorldBloomChapterStatus};
use crate::model::sekai::PlayerRankingSchema;
use crate::model::sekai::{BorderRankingResponse, Top100RankingResponse};
use crate::model::tracker::{PlayerEventRankingRecordSchema, RankState};
use crate::privacy::UidAnonymizer;
use crate::sekai_api::error::SekaiApiError;
use crate::tracker::deps::{
    CheckpointStore, RankingSource, RankingWriter, TrackerDeps, UpdateSink,
};

#[derive(Debug, PartialEq)]
enum Action {
    Prepare(i64),
    Fetch(i64),
    Heartbeat(i64, i16),
    Begin(i64),
    Commit(i64, Vec<(i64, i64)>),
    Abort(i64),
    Finish(i64, Option<String>),
    Profiles(i64),
    Ranks(i64),
    Border(String),
    Notify(i64, Option<i64>),
    End(i64),
}
use Action::*;

#[derive(Default)]
struct State {
    now: i64,
    score: i64,
    fail_top: bool,
    fail_border: bool,
    border_calls: usize,
    flushes: usize,
    fail_flush: Option<usize>,
    writes_disabled: bool,
    fail_profiles: bool,
    fail_ranks: bool,
    version: i64,
    ranks: HashMap<i64, HashMap<i64, RankState>>,
    ended: HashSet<i64>,
    hashes: HashMap<String, [u8; 32]>,
    log: Vec<Action>,
    /// Per upkeep call: whether a push was the last thing before it.
    upkeep_after_notify: Vec<bool>,
}

#[derive(Default)]
pub(super) struct Memory(Mutex<State>);

impl Memory {
    pub(super) fn fixture_deps() -> TrackerDeps {
        let io = Arc::new(Self::default());
        io.state().now = 1_700_000_000;
        io.state().score = 100;
        io.deps()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
    fn actions(&self) -> Vec<Action> {
        std::mem::take(&mut self.state().log)
    }
    fn deps(self: &Arc<Self>) -> TrackerDeps {
        let clock = self.clone();
        TrackerDeps {
            source: self.clone(),
            writer: self.clone(),
            checkpoints: self.clone(),
            updates: self.clone(),
            clock: Arc::new(move || DateTime::from_timestamp(clock.state().now, 0).unwrap()),
            anonymizer: UidAnonymizer::disabled(),
        }
    }
}

fn unavailable() -> SekaiApiError {
    SekaiApiError::Status {
        status: 503,
        url: "fixture".into(),
    }
}

#[async_trait]
impl RankingSource for Memory {
    async fn top100(&self, _: Region, event: i64) -> Result<Top100RankingResponse, SekaiApiError> {
        let mut s = self.state();
        s.log.push(Fetch(event));
        if s.fail_top {
            return Err(unavailable());
        }
        let rankings = vec![ranking(1, 100, s.score)];
        Ok(Top100RankingResponse {
            rankings,
            is_event_aggregate: None,
            user_ranking_status: String::new(),
            user_world_bloom_chapter_rankings: vec![],
        })
    }
    async fn border(
        &self,
        _: Region,
        event: i64,
    ) -> Result<([u8; 32], BorderRankingResponse), SekaiApiError> {
        let mut s = self.state();
        s.border_calls += 1;
        if s.fail_border {
            return Err(unavailable());
        }
        Ok((
            [5; 32],
            BorderRankingResponse {
                event_id: Some(event),
                is_event_aggregate: None,
                border_rankings: vec![],
                user_world_bloom_chapter_ranking_borders: vec![],
            },
        ))
    }
}

#[async_trait]
impl CheckpointStore for Memory {
    async fn ended(&self, _: Region, event: i64) -> Result<bool, RedisError> {
        Ok(self.state().ended.contains(&event))
    }
    async fn mark_ended(&self, _: Region, event: i64) -> Result<(), RedisError> {
        let mut s = self.state();
        s.log.push(End(event));
        s.ended.insert(event);
        Ok(())
    }
    async fn load_ranks(
        &self,
        _: Region,
        event: i64,
    ) -> Result<HashMap<i64, RankState>, RedisError> {
        Ok(self.state().ranks.get(&event).cloned().unwrap_or_default())
    }
    async fn save_ranks(
        &self,
        _: Region,
        event: i64,
        ranks: &HashMap<i64, RankState>,
    ) -> Result<(), RedisError> {
        let mut s = self.state();
        s.log.push(Ranks(event));
        if s.fail_ranks {
            return Err(std::io::Error::other("checkpoint write failed").into());
        }
        s.ranks.entry(event).or_default().extend(ranks.clone());
        Ok(())
    }
    async fn border_matches(&self, key: &str, hash: &[u8; 32]) -> Result<bool, RedisError> {
        Ok(self.state().hashes.get(key) == Some(hash))
    }
    async fn save_border(&self, key: &str, hash: &[u8; 32]) -> Result<(), RedisError> {
        let mut s = self.state();
        s.log.push(Border(key.into()));
        s.hashes.insert(key.into(), *hash);
        Ok(())
    }
}

#[async_trait]
impl RankingWriter for Memory {
    async fn prepare(
        &self,
        _: Region,
        event: i64,
        _: bool,
        _: &UidAnonymizer,
    ) -> Result<Option<i64>, DbErr> {
        self.state().log.push(Prepare(event));
        Ok(None)
    }
    async fn heartbeat(&self, _: i64, timestamp: i64, status: i16) -> Result<(), DbErr> {
        self.state().log.push(Heartbeat(timestamp, status));
        Ok(())
    }
    async fn flush(
        &self,
        batch: FlushBatch<'_>,
        state: &mut EventWriteState,
    ) -> Result<FlushOutcome, DbErr> {
        let mut s = self.state();
        s.flushes += 1;
        if s.writes_disabled || s.fail_flush == Some(s.flushes) {
            return Err(DbErr::Custom("write failed".into()));
        }
        let rows = batch.main.iter().map(|r| (r.timestamp, r.score)).collect();
        s.log.push(Commit(state.event_id(), rows));
        Ok(FlushOutcome {
            main_rows: batch.main.len(),
            world_bloom_rows: batch.world_bloom.len(),
            lsn: Some(format!("0/{}", s.flushes)),
        })
    }
    async fn refresh_profiles(
        &self,
        _: Region,
        _: &UidAnonymizer,
        _: &[PlayerEventRankingRecordSchema],
        state: &mut EventWriteState,
    ) -> Result<(), DbErr> {
        let mut s = self.state();
        if s.fail_profiles {
            return Err(DbErr::Custom("profiles failed".into()));
        }
        s.log.push(Profiles(state.event_id()));
        Ok(())
    }
    async fn upkeep(&self) {
        let mut s = self.state();
        let notified = matches!(s.log.last(), Some(Notify(..)));
        s.upkeep_after_notify.push(notified);
    }
}

#[async_trait]
impl UpdateSink for Memory {
    async fn begin(&self, _: Region, event: i64) {
        self.state().log.push(Begin(event));
    }
    async fn abort(&self, _: Region, event: i64, _: &'static str) {
        self.state().log.push(Abort(event));
    }
    async fn finish(
        &self,
        _: Region,
        event: i64,
        lsn: Option<String>,
        _: i64,
        _: &'static str,
    ) -> Option<i64> {
        let mut s = self.state();
        s.log.push(Finish(event, lsn));
        s.version += 1;
        Some(s.version)
    }
    fn notify(&self, _: Region, event: i64, timestamp: i64, version: Option<i64>) {
        let mut s = self.state();
        assert_eq!(timestamp, s.now);
        s.log.push(Notify(event, version));
    }
}

pub(super) fn ranking(rank: i64, user_id: i64, score: i64) -> PlayerRankingSchema {
    PlayerRankingSchema {
        is_own: None,
        name: Some(format!("player-{user_id}")),
        rank: Some(rank),
        score: Some(score),
        user_id: Some(user_id),
        user_card: None,
        user_profile: None,
        user_profile_honors: Vec::new(),
        user_cheerful_carnival: None,
        user_honor_missions: Vec::new(),
        user_player_frames: Vec::new(),
    }
}

pub(super) fn event_status(
    event_id: i64,
    event_type: SekaiEventType,
    event_status: SekaiEventStatus,
    chapter_statuses: HashMap<i64, WorldBloomChapterStatus>,
) -> EventStatus {
    EventStatus {
        server: Region::Jp,
        event_id,
        event_type,
        event_status,
        remain: String::new(),
        assetbundle_name: "event".into(),
        chapter_statuses,
        detail: Event {
            id: event_id,
            event_type,
            name: "test".into(),
            assetbundle_name: "event".into(),
            bgm_assetbundle_name: String::new(),
            event_only_component_display_start_at: 0,
            start_at: 0,
            aggregate_at: 0,
            ranking_announce_at: 0,
            distribution_start_at: 0,
            event_only_component_display_end_at: 0,
            closed_at: 0,
            distribution_end_at: 0,
            virtual_live_id: 0,
            unit: SekaiUnit::None,
            is_count_leader_character_play: false,
            event_point_assetbundle_name: String::new(),
            standby_screen_display_start_at: 0,
        },
    }
}

mod scenarios;
