//! World Bloom per-character ranking queries (Go:
//! `FetchLatestWorldBloomRanking`, `FetchAllWorldBloomRankings`,
//! `FetchLatestWorldBloomRankingByRank`, `FetchAllWorldBloomRankingsByRank`).
//!
//! Same join shape as `ranking.rs` but against `wl_<id>` and selecting an
//! extra `character_id` column.

use sea_orm::sea_query::{Alias, Expr, Order, Query, SelectStatement};
use sea_orm::{DbErr, ExprTrait, FromQueryResult};

use crate::db::engine::DatabaseEngine;
use crate::db::entity::{event_users, time_id, world_bloom};
use crate::db::query::keys::col_in_keys;
use crate::db::query::user::{PublicUserIdMode, user_key_lookup};
use crate::db::table_name::{TableKind, intern};
use crate::model::enums::SekaiServerRegion;
use crate::model::ranking::RecordedWorldBloomRankingSchema;

pub(super) fn wl_select(event_id: i64, mode: PublicUserIdMode) -> SelectStatement {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let users_tbl = Alias::new(intern(TableKind::EventUsers, event_id));

    Query::select()
        .expr_as(
            Expr::col((time_tbl.clone(), time_id::Column::Timestamp)),
            Alias::new("timestamp"),
        )
        .expr_as(
            Expr::col((users_tbl.clone(), mode.output_column())),
            Alias::new("user_id"),
        )
        .expr_as(
            Expr::col((wl_tbl.clone(), world_bloom::Column::Score)),
            Alias::new("score"),
        )
        .expr_as(
            Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)),
            Alias::new("rank"),
        )
        .expr_as(
            Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)),
            Alias::new("character_id"),
        )
        .from(wl_tbl.clone())
        .inner_join(
            time_tbl.clone(),
            Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId))
                .equals((time_tbl.clone(), time_id::Column::TimeId)),
        )
        .inner_join(
            users_tbl.clone(),
            Expr::col((wl_tbl.clone(), world_bloom::Column::UserIdKey))
                .equals((users_tbl.clone(), event_users::Column::UserIdKey)),
        )
        .to_owned()
}

#[tracing::instrument(skip(engine, user_id), fields(event_id, character_id))]
pub async fn fetch_latest_world_bloom_ranking(
    engine: &DatabaseEngine,
    event_id: i64,
    user_id: &str,
    character_id: i64,
    mode: PublicUserIdMode,
) -> Result<Option<RecordedWorldBloomRankingSchema>, DbErr> {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    // Ordering by the World Bloom table's own `time_id` (an invariant keeps
    // it in `timestamp` order — see `ranking.rs`) lets the
    // `(character_id, *, time_id)` indexes provide the order; the player's
    // key is resolved first (`user_key_lookup`) so the probe is constant.
    let stmt = wl_select(event_id, mode)
        .and_where(
            Expr::col((wl_tbl.clone(), world_bloom::Column::UserIdKey))
                .eq(user_key_lookup(event_id, user_id, mode)),
        )
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)).eq(character_id))
        .order_by((wl_tbl, world_bloom::Column::TimeId), Order::Desc)
        .limit(1)
        .to_owned();

    let backend = engine.backend();
    RecordedWorldBloomRankingSchema::find_by_statement(backend.build(&stmt))
        .one(engine.conn())
        .await
}

/// A player's whole chapter history, oldest first, through the trace query
/// (see `ranking::fetch_all_rankings`).
#[tracing::instrument(skip(engine, user_id), fields(event_id, character_id))]
pub async fn fetch_all_world_bloom_rankings(
    engine: &DatabaseEngine,
    region: SekaiServerRegion,
    event_id: i64,
    user_id: &str,
    character_id: i64,
    mode: PublicUserIdMode,
) -> Result<Vec<RecordedWorldBloomRankingSchema>, DbErr> {
    let rows = crate::db::query::web::search_world_bloom_user_trace(
        engine,
        region,
        event_id,
        character_id,
        user_id,
        &crate::db::query::web::WebTraceFilter::unbounded(),
        mode,
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| match row {
            crate::model::ranking::RecordedRankData::WorldBloom(row) => row,
            crate::model::ranking::RecordedRankData::Normal(row) => {
                RecordedWorldBloomRankingSchema {
                    timestamp: row.timestamp,
                    user_id: row.user_id,
                    score: row.score,
                    rank: row.rank,
                    character_id: Some(character_id),
                }
            }
        })
        .collect())
}

#[tracing::instrument(skip(engine), fields(event_id, rank, character_id))]
pub async fn fetch_latest_world_bloom_ranking_by_rank(
    engine: &DatabaseEngine,
    event_id: i64,
    rank: i64,
    character_id: i64,
    mode: PublicUserIdMode,
) -> Result<Option<RecordedWorldBloomRankingSchema>, DbErr> {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let stmt = wl_select(event_id, mode)
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)).eq(rank))
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)).eq(character_id))
        .order_by((wl_tbl, world_bloom::Column::TimeId), Order::Desc)
        .limit(1)
        .to_owned();

    let backend = engine.backend();
    RecordedWorldBloomRankingSchema::find_by_statement(backend.build(&stmt))
        .one(engine.conn())
        .await
}

#[tracing::instrument(skip(engine), fields(event_id, rank, character_id))]
pub async fn fetch_all_world_bloom_rankings_by_rank(
    engine: &DatabaseEngine,
    event_id: i64,
    rank: i64,
    character_id: i64,
    mode: PublicUserIdMode,
) -> Result<Vec<RecordedWorldBloomRankingSchema>, DbErr> {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let stmt = wl_select(event_id, mode)
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)).eq(rank))
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)).eq(character_id))
        .order_by((wl_tbl, world_bloom::Column::TimeId), Order::Asc)
        .to_owned();

    let backend = engine.backend();
    RecordedWorldBloomRankingSchema::find_by_statement(backend.build(&stmt))
        .all(engine.conn())
        .await
}

#[tracing::instrument(skip(engine, ranks), fields(event_id, n = ranks.len(), character_id))]
pub async fn fetch_all_world_bloom_rankings_by_ranks(
    engine: &DatabaseEngine,
    event_id: i64,
    ranks: &[i64],
    character_id: i64,
    mode: PublicUserIdMode,
) -> Result<Vec<RecordedWorldBloomRankingSchema>, DbErr> {
    if ranks.is_empty() {
        return Ok(Vec::new());
    }

    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let stmt = wl_select(event_id, mode)
        .and_where(col_in_keys(
            engine.backend(),
            Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)),
            ranks,
        ))
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)).eq(character_id))
        .order_by((wl_tbl.clone(), world_bloom::Column::Rank), Order::Asc)
        .order_by((wl_tbl, world_bloom::Column::TimeId), Order::Asc)
        .to_owned();

    let backend = engine.backend();
    RecordedWorldBloomRankingSchema::find_by_statement(backend.build(&stmt))
        .all(engine.conn())
        .await
}
