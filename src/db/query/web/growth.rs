use crate::db::engine::DatabaseEngine;
use crate::db::entity::time_id;
use crate::db::query::edge::{Edge, EdgeSpec, TimeWindow, edge_keys_select};
use crate::db::table_name::{TableKind, intern};
use crate::model::api::TopRankingPlayerGrowthSchema;
use sea_orm::sea_query::{Alias, Expr, JoinType, Order, Query, SelectStatement};
use sea_orm::{DatabaseBackend, DbErr, ExprTrait, FromQueryResult};
use std::collections::HashMap;

use super::{RankingPageRow, WorldBloomRankingPageRow};

#[derive(Debug, FromQueryResult)]
pub(in crate::db::query) struct PlayerGrowthRow {
    pub(in crate::db::query) user_id_key: i64,
    pub(in crate::db::query) timestamp: i64,
    pub(in crate::db::query) score: i64,
}

/// Each top player's earliest row in `[start_time, end_time]`: one
/// `(user_id_key, time_id)` edge probe per player (`db::query::edge`) joined
/// back for the score and timestamp. Only the earliest row is used by the
/// growth, so the window's other rows are never read.
pub(in crate::db::query) fn earliest_player_rows_select(
    backend: DatabaseBackend,
    tbl: &'static str,
    time_tbl: &'static str,
    character_id: Option<i64>,
    user_keys: &[i64],
    start_time: i64,
    end_time: Option<i64>,
) -> SelectStatement {
    let mut keys = user_keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    let edge = edge_keys_select(&EdgeSpec {
        backend,
        tbl,
        time_tbl,
        key_col: "user_id_key",
        keys: &keys,
        character_id,
        edge: Edge::Earliest,
        window: TimeWindow::new(Some(start_time), end_time),
        score_min: None,
        score_max: None,
        max_time_id: None,
    });
    let rows = Alias::new(tbl);
    let times = Alias::new(time_tbl);
    let edge_tbl = Alias::new("edge");
    let key_col = Alias::new("user_id_key");
    let tid_col = Alias::new("time_id");
    let mut stmt = Query::select();
    stmt.expr_as(Expr::col((rows.clone(), key_col.clone())), key_col.clone())
        .expr_as(
            Expr::col((times.clone(), time_id::Column::Timestamp)),
            Alias::new("timestamp"),
        )
        .expr_as(
            Expr::col((rows.clone(), Alias::new("score"))),
            Alias::new("score"),
        )
        .from(rows.clone())
        .join_subquery(
            JoinType::InnerJoin,
            edge,
            edge_tbl.clone(),
            Expr::col((rows.clone(), key_col.clone()))
                .equals((edge_tbl.clone(), key_col.clone()))
                .and(
                    Expr::col((rows.clone(), tid_col.clone())).equals((edge_tbl, tid_col.clone())),
                ),
        )
        .inner_join(
            times.clone(),
            Expr::col((rows.clone(), tid_col)).equals((times.clone(), time_id::Column::TimeId)),
        );
    if let Some(character_id) = character_id {
        stmt.and_where(Expr::col((rows.clone(), Alias::new("character_id"))).eq(character_id));
    }
    stmt.order_by((rows, key_col), Order::Asc)
        .order_by((times, time_id::Column::Timestamp), Order::Asc)
        .to_owned()
}

/// The pre-`edge` player-growth query (every row of every top player in
/// the window), kept as the reference for the equivalence tests.
#[cfg(test)]
pub(in crate::db::query) fn legacy_player_rows_select(
    tbl: &'static str,
    time_tbl: &'static str,
    character_id: Option<i64>,
    user_keys: &[i64],
    start_time: i64,
    end_time: Option<i64>,
) -> SelectStatement {
    let rows = Alias::new(tbl);
    let times = Alias::new(time_tbl);
    let mut stmt = Query::select();
    stmt.expr_as(
        Expr::col((rows.clone(), Alias::new("user_id_key"))),
        Alias::new("user_id_key"),
    )
    .expr_as(
        Expr::col((times.clone(), time_id::Column::Timestamp)),
        Alias::new("timestamp"),
    )
    .expr_as(
        Expr::col((rows.clone(), Alias::new("score"))),
        Alias::new("score"),
    )
    .from(rows.clone())
    .inner_join(
        times.clone(),
        Expr::col((rows.clone(), Alias::new("time_id")))
            .equals((times.clone(), time_id::Column::TimeId)),
    );
    if let Some(character_id) = character_id {
        stmt.and_where(Expr::col((rows.clone(), Alias::new("character_id"))).eq(character_id));
    }
    stmt.and_where(Expr::col((rows.clone(), Alias::new("user_id_key"))).is_in(user_keys.to_vec()))
        .and_where(Expr::col((times.clone(), time_id::Column::Timestamp)).gte(start_time));
    if let Some(end_time) = end_time {
        stmt.and_where(Expr::col((times.clone(), time_id::Column::Timestamp)).lte(end_time));
    }
    stmt.order_by((rows, Alias::new("user_id_key")), Order::Asc)
        .order_by((times, time_id::Column::Timestamp), Order::Asc)
        .to_owned()
}

#[tracing::instrument(skip(engine, top_rows), fields(event_id, top_len = top_rows.len(), start_time))]
pub async fn fetch_top_player_growths(
    engine: &DatabaseEngine,
    event_id: i64,
    top_rows: &[RankingPageRow],
    start_time: i64,
    end_time: Option<i64>,
) -> Result<Vec<TopRankingPlayerGrowthSchema>, DbErr> {
    if top_rows.is_empty() {
        return Ok(Vec::new());
    }
    let user_keys = top_rows
        .iter()
        .map(RankingPageRow::user_id_key)
        .collect::<Vec<_>>();
    let stmt = earliest_player_rows_select(
        engine.backend(),
        intern(TableKind::Event, event_id),
        intern(TableKind::TimeId, event_id),
        None,
        &user_keys,
        start_time,
        end_time,
    );
    let backend = engine.backend();
    let rows = PlayerGrowthRow::find_by_statement(backend.build(&stmt))
        .all(engine.conn())
        .await?;
    Ok(build_top_player_growths(top_rows, rows, None))
}

#[tracing::instrument(skip(engine, top_rows), fields(event_id, character_id, top_len = top_rows.len(), start_time))]
pub async fn fetch_world_bloom_top_player_growths(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: i64,
    top_rows: &[WorldBloomRankingPageRow],
    start_time: i64,
    end_time: Option<i64>,
) -> Result<Vec<TopRankingPlayerGrowthSchema>, DbErr> {
    if top_rows.is_empty() {
        return Ok(Vec::new());
    }
    let user_keys = top_rows
        .iter()
        .map(WorldBloomRankingPageRow::user_id_key)
        .collect::<Vec<_>>();
    let stmt = earliest_player_rows_select(
        engine.backend(),
        intern(TableKind::WorldBloom, event_id),
        intern(TableKind::TimeId, event_id),
        Some(character_id),
        &user_keys,
        start_time,
        end_time,
    );
    let backend = engine.backend();
    let rows = PlayerGrowthRow::find_by_statement(backend.build(&stmt))
        .all(engine.conn())
        .await?;
    Ok(build_wb_top_player_growths(
        top_rows,
        rows,
        Some(character_id),
    ))
}

fn build_top_player_growths(
    top_rows: &[RankingPageRow],
    rows: Vec<PlayerGrowthRow>,
    character_id: Option<i64>,
) -> Vec<TopRankingPlayerGrowthSchema> {
    let earliest = earliest_rows_by_user(&rows);
    top_rows
        .iter()
        .filter_map(|top| {
            build_top_player_growth(
                top.user_id(),
                top.rank(),
                top.score(),
                top.timestamp(),
                character_id,
                earliest.get(&top.user_id_key()).copied(),
            )
        })
        .collect()
}

fn build_wb_top_player_growths(
    top_rows: &[WorldBloomRankingPageRow],
    rows: Vec<PlayerGrowthRow>,
    character_id: Option<i64>,
) -> Vec<TopRankingPlayerGrowthSchema> {
    let earliest = earliest_rows_by_user(&rows);
    top_rows
        .iter()
        .filter_map(|top| {
            build_top_player_growth(
                top.user_id(),
                top.rank(),
                top.score(),
                top.timestamp(),
                character_id.or_else(|| top.character_id()),
                earliest.get(&top.user_id_key()).copied(),
            )
        })
        .collect()
}

/// Rows arrive ordered `(user_id_key ASC, timestamp ASC)`, so the first row
/// seen per user is that user's earliest in the window. Indexing once keeps
/// the per-top-row lookup O(1) instead of rescanning the whole window.
fn earliest_rows_by_user(rows: &[PlayerGrowthRow]) -> HashMap<i64, &PlayerGrowthRow> {
    let mut earliest: HashMap<i64, &PlayerGrowthRow> = HashMap::with_capacity(rows.len().min(128));
    for row in rows {
        earliest.entry(row.user_id_key).or_insert(row);
    }
    earliest
}

fn build_top_player_growth(
    user_id: &str,
    latest_rank: i64,
    latest_score: i64,
    latest_timestamp: i64,
    character_id: Option<i64>,
    earliest: Option<&PlayerGrowthRow>,
) -> Option<TopRankingPlayerGrowthSchema> {
    let earlier = earliest.filter(|row| row.timestamp < latest_timestamp)?;
    Some(TopRankingPlayerGrowthSchema {
        rank: latest_rank,
        user_id: user_id.to_owned(),
        score_latest: latest_score,
        timestamp_latest: latest_timestamp,
        score_earlier: earlier.score,
        timestamp_earlier: earlier.timestamp,
        time_diff: latest_timestamp - earlier.timestamp,
        growth: latest_score - earlier.score,
        character_id,
    })
}
