use crate::api::error::ApiError;
use crate::db::engine::DatabaseEngine;
use crate::db::query::growth::{
    fetch_ranking_score_growths, fetch_world_bloom_ranking_score_growths,
};
use crate::db::query::heartbeat::fetch_latest_heartbeat_before;
use crate::db::query::lines::{fetch_ranking_lines_at, fetch_world_bloom_ranking_lines_at};
use crate::db::query::user::PublicUserIdMode;
use crate::db::query::web::{
    RankSnapshotCut, UserProjection, fetch_top_player_growths,
    fetch_world_bloom_top_player_growths, rank_snapshot_rows, world_bloom_rank_snapshot_rows,
};
use crate::model::api::{EventStatusResponseSchema, WebOverviewSchema};
use crate::model::enums::{
    SEKAI_EVENT_RANKING_LINES_NORMAL, SEKAI_EVENT_RANKING_LINES_WORLD_BLOOM,
};
use chrono::Utc;

const TOP_RANK_LIMIT: i64 = 100;

pub async fn build_overview(
    engine: &DatabaseEngine,
    event_id: i64,
    mode: PublicUserIdMode,
    interval: i64,
    cut: RankSnapshotCut,
) -> Result<WebOverviewSchema, ApiError> {
    let end_time = cut.at.unwrap_or_else(|| Utc::now().timestamp());
    build_overview_until(engine, event_id, mode, interval, cut, end_time).await
}

/// `build_overview` with the growth window ending at `end_time` instead of
/// the wall clock (versioned parts pass the cut's as-of time).
pub async fn build_overview_until(
    engine: &DatabaseEngine,
    event_id: i64,
    mode: PublicUserIdMode,
    interval: i64,
    cut: RankSnapshotCut,
    end_time: i64,
) -> Result<WebOverviewSchema, ApiError> {
    let at = cut.at;
    let top_rows = rank_snapshot_rows(
        engine,
        event_id,
        &top_ranks(),
        cut,
        mode,
        UserProjection::Profile,
    )
    .await?;
    let start_time = end_time - interval;
    let growth_ranks = overview_growth_ranks(SEKAI_EVENT_RANKING_LINES_NORMAL);
    let (top_player_growths, border_lines, rank_growths, status) = tokio::try_join!(
        async {
            fetch_top_player_growths(engine, event_id, &top_rows, start_time, Some(end_time))
                .await
                .map_err(ApiError::from)
        },
        async {
            fetch_ranking_lines_at(
                engine,
                event_id,
                border_ranks(SEKAI_EVENT_RANKING_LINES_NORMAL),
                cut,
            )
            .await
            .map_err(ApiError::from)
        },
        async {
            fetch_ranking_score_growths(engine, event_id, &growth_ranks, start_time, Some(end_time))
                .await
                .map_err(ApiError::from)
        },
        overview_status(engine, event_id, at),
    )?;

    Ok(WebOverviewSchema {
        top_rankings: top_rows
            .into_iter()
            .map(crate::db::query::web::RankingPageRow::into_web_item)
            .collect(),
        top_player_growths,
        top_rank_growths: filter_growths(&rank_growths, |rank| rank <= TOP_RANK_LIMIT),
        border_lines,
        border_growths: filter_growths(&rank_growths, |rank| rank > TOP_RANK_LIMIT),
        status,
        interval_seconds: interval,
    })
}

pub async fn build_world_bloom_overview(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: i64,
    mode: PublicUserIdMode,
    interval: i64,
    cut: RankSnapshotCut,
) -> Result<WebOverviewSchema, ApiError> {
    let end_time = cut.at.unwrap_or_else(|| Utc::now().timestamp());
    build_world_bloom_overview_until(
        engine,
        event_id,
        character_id,
        mode,
        interval,
        cut,
        end_time,
    )
    .await
}

/// `build_world_bloom_overview` with an explicit window end (see
/// `build_overview_until`).
pub async fn build_world_bloom_overview_until(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: i64,
    mode: PublicUserIdMode,
    interval: i64,
    cut: RankSnapshotCut,
    end_time: i64,
) -> Result<WebOverviewSchema, ApiError> {
    let at = cut.at;
    let top_rows = world_bloom_rank_snapshot_rows(
        engine,
        event_id,
        character_id,
        &top_ranks(),
        cut,
        mode,
        UserProjection::Profile,
    )
    .await?;
    let start_time = end_time - interval;
    let growth_ranks = overview_growth_ranks(SEKAI_EVENT_RANKING_LINES_WORLD_BLOOM);
    let (top_player_growths, border_lines, rank_growths, status) = tokio::try_join!(
        async {
            fetch_world_bloom_top_player_growths(
                engine,
                event_id,
                character_id,
                &top_rows,
                start_time,
                Some(end_time),
            )
            .await
            .map_err(ApiError::from)
        },
        async {
            fetch_world_bloom_ranking_lines_at(
                engine,
                event_id,
                character_id,
                border_ranks(SEKAI_EVENT_RANKING_LINES_WORLD_BLOOM),
                cut,
            )
            .await
            .map_err(ApiError::from)
        },
        async {
            fetch_world_bloom_ranking_score_growths(
                engine,
                event_id,
                character_id,
                &growth_ranks,
                start_time,
                Some(end_time),
            )
            .await
            .map_err(ApiError::from)
        },
        overview_status(engine, event_id, at),
    )?;

    Ok(WebOverviewSchema {
        top_rankings: top_rows
            .into_iter()
            .map(crate::db::query::web::WorldBloomRankingPageRow::into_web_item)
            .collect(),
        top_player_growths,
        top_rank_growths: filter_growths(&rank_growths, |rank| rank <= TOP_RANK_LIMIT),
        border_lines,
        border_growths: filter_growths(&rank_growths, |rank| rank > TOP_RANK_LIMIT),
        status,
        interval_seconds: interval,
    })
}

fn top_ranks() -> Vec<i64> {
    (1..=TOP_RANK_LIMIT).collect()
}

fn border_ranks(ranks: &'static [i64]) -> &'static [i64] {
    ranks
        .iter()
        .position(|rank| *rank > TOP_RANK_LIMIT)
        .map_or(&[], |index| &ranks[index..])
}

fn overview_growth_ranks(ranks: &[i64]) -> Vec<i64> {
    let mut overview_ranks: Vec<i64> = (1..=TOP_RANK_LIMIT).chain(ranks.iter().copied()).collect();
    overview_ranks.sort_unstable();
    overview_ranks.dedup();
    overview_ranks
}

fn filter_growths(
    growths: &[crate::model::api::RankingScoreGrowthSchema],
    keep: impl Fn(i64) -> bool,
) -> Vec<crate::model::api::RankingScoreGrowthSchema> {
    growths
        .iter()
        .filter(|growth| keep(growth.rank))
        .cloned()
        .collect()
}

pub(crate) async fn overview_status(
    engine: &DatabaseEngine,
    event_id: i64,
    at: Option<i64>,
) -> Result<Option<EventStatusResponseSchema>, ApiError> {
    let Some((timestamp, status)) = fetch_latest_heartbeat_before(engine, event_id, at).await?
    else {
        return Ok(None);
    };
    let status_desc = if status == 0 { "OK" } else { "Error" };
    let now = at.unwrap_or_else(|| Utc::now().timestamp());
    Ok(Some(EventStatusResponseSchema {
        timestamp,
        status,
        status_desc: status_desc.to_owned(),
        time_ago: now - timestamp,
    }))
}
