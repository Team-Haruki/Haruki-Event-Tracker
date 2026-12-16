//! Compatibility queries for unmounted Rust entry points.
use super::overview::{build_overview, build_world_bloom_overview};
use super::response_cache::{cached, cached_overview_bytes, cached_trace_bytes};
use super::util::user_cache_key;
use crate::api::cache::CachedJson;
use crate::api::error::ApiError;
use crate::api::extract::{ApiAudience, prepare_audience_user_id_mode, resolve_region_engine};
use crate::api::state::QueryState;
use crate::db::query::web::{
    RankSnapshotCut, WebRankingCursor, WebRankingFilter, WebTraceFilter, search_rankings,
    search_user_trace, search_world_bloom_rankings, search_world_bloom_user_trace,
};
use crate::model::api::{
    RecordedRankData, UserAllRankingDataQueryResponseSchema, WebRankingPageSchema,
};
use bytes::Bytes;

pub(in crate::api) async fn rankings(
    state: &QueryState,
    server: &str,
    event_id: i64,
    character_id: Option<i64>,
    filter: WebRankingFilter,
) -> Result<Bytes, ApiError> {
    let (region, engine) = resolve_region_engine(state, server)?;
    let suffix = match character_id {
        Some(id) => format!("web:v2:wb:{id}:rankings:{}", filter.cache_key()),
        None => format!("web:v2:rankings:{}", filter.cache_key()),
    };
    let fetch = async {
        let mode =
            prepare_audience_user_id_mode(state, &engine, region, event_id, ApiAudience::Web)
                .await?;
        let (items, cursor) = match character_id {
            Some(id) => search_world_bloom_rankings(&engine, event_id, id, &filter, mode).await?,
            None => search_rankings(&engine, event_id, &filter, mode).await?,
        };
        Ok(WebRankingPageSchema {
            items,
            next_cursor: cursor.map(encode_ranking_cursor),
        })
    };
    cached(state, server, event_id, suffix, fetch).await
}

pub(in crate::api) async fn user_trace(
    state: &QueryState,
    server: &str,
    event_id: i64,
    character_id: Option<i64>,
    user_id: &str,
    filter: WebTraceFilter,
) -> Result<Bytes, ApiError> {
    let (region, engine) = resolve_region_engine(state, server)?;
    let subject = user_cache_key(ApiAudience::Web, user_id);
    let suffix = match character_id {
        Some(id) => format!("web:wb:{id}:trace:user:{subject}:{}", filter.cache_key()),
        None => format!("web:trace:user:{subject}:{}", filter.cache_key()),
    };
    let fetch = async {
        let mode =
            prepare_audience_user_id_mode(state, &engine, region, event_id, ApiAudience::Web)
                .await?;
        let _permit = state.query_limiter().acquire_trace(region).await?;
        let rank_data = match character_id {
            Some(id) => {
                search_world_bloom_user_trace(&engine, region, event_id, id, user_id, &filter, mode)
                    .await?
            }
            None => search_user_trace(&engine, region, event_id, user_id, &filter, mode).await?,
        };
        not_found_if_empty(&rank_data)?;
        Ok(UserAllRankingDataQueryResponseSchema {
            rank_data,
            user_data: None,
        })
    };
    cached_trace_bytes(state, server, event_id, suffix, fetch).await
}

pub(in crate::api) async fn overview(
    state: &QueryState,
    server: &str,
    event_id: i64,
    character_id: Option<i64>,
    interval: i64,
    at: Option<i64>,
    prefer_gzip: bool,
) -> Result<CachedJson, ApiError> {
    let suffix = match character_id {
        Some(id) => format!("web:overview:v2:wb:{id}:interval={interval}:at={at:?}"),
        None => format!("web:overview:v2:interval={interval}:at={at:?}"),
    };
    let fetch = async {
        let (region, engine) = resolve_region_engine(state, server)?;
        let mode =
            prepare_audience_user_id_mode(state, &engine, region, event_id, ApiAudience::Web)
                .await?;
        let cut = RankSnapshotCut {
            at,
            as_of_time_id: None,
        };
        match character_id {
            Some(id) => {
                build_world_bloom_overview(&engine, event_id, id, mode, interval, cut).await
            }
            None => build_overview(&engine, event_id, mode, interval, cut).await,
        }
    };
    cached_overview_bytes(
        state,
        server,
        event_id,
        suffix,
        at.is_some(),
        prefer_gzip,
        fetch,
    )
    .await
}

impl WebRankingFilter {
    fn cache_key(&self) -> String {
        format!(
            "rankMin={:?}:rankMax={:?}:scoreMin={:?}:scoreMax={:?}:start={:?}:end={:?}:before={:?}:after={:?}:timestamp={:?}:cursor={:?}:limit={}",
            self.rank_min,
            self.rank_max,
            self.score_min,
            self.score_max,
            self.start_time,
            self.end_time,
            self.before,
            self.after,
            self.timestamp,
            self.cursor,
            self.limit
        )
    }
}

impl WebTraceFilter {
    fn cache_key(&self) -> String {
        format!(
            "start={:?}:end={:?}:cursor={:?}:limit={:?}",
            self.start_time, self.end_time, self.cursor, self.limit
        )
    }
}

pub(in crate::api) fn encode_ranking_cursor(cursor: WebRankingCursor) -> String {
    format!(
        "{}:{}:{}",
        cursor.timestamp, cursor.rank, cursor.user_id_key
    )
}

fn not_found_if_empty(items: &[RecordedRankData]) -> Result<(), ApiError> {
    if items.is_empty() {
        Err(ApiError::NotFound)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_empty_traces_return_not_found() {
        assert!(not_found_if_empty(&[]).is_err());
        assert!(
            not_found_if_empty(&[RecordedRankData::Normal(
                crate::model::api::RecordedRankingSchema {
                    user_id: String::new(),
                    score: 0,
                    rank: 1,
                    timestamp: 0,
                },
            )])
            .is_ok()
        );
    }
}
