use crate::db::engine::DatabaseEngine;
use crate::db::entity::world_bloom;
use crate::db::query::edge::time_id_upper_bound;
use crate::db::query::user::{PublicUserIdMode, user_key_lookup};
use crate::db::table_name::{TableKind, intern};
use sea_orm::sea_query::{Alias, Expr, Order, Query};
use sea_orm::{DbErr, ExprTrait, FromQueryResult};

use super::{
    RankingPageRow, UserProjection, WebRankingFilter, WorldBloomRankingPageRow,
    latest_rank_window_select, latest_world_bloom_rank_window_select,
};

/// The commit cut a set of "current" rank views should share: the newest
/// `time_id` in the ranking table (World Bloom: in the chapter).
///
/// A flush commits its whole buffer in one transaction and every later
/// flush only carries later samples, so no row at or below this id can
/// still be on its way: queries bounded by it read one fully-flushed state
/// no matter when they run. Pinning it per cache epoch
/// (`api::leaderboard::snapshot::resolve_rank_cut`)
/// makes separate requests agree on that state. `None` for an empty table.
#[tracing::instrument(skip(engine), fields(event_id, character_id))]
pub async fn latest_rank_cut(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: Option<i64>,
) -> Result<Option<i64>, DbErr> {
    #[derive(FromQueryResult)]
    struct CutRow {
        time_id: Option<i64>,
    }
    let (tbl, time_col) = match character_id {
        Some(_) => (
            Alias::new(intern(TableKind::WorldBloom, event_id)),
            Alias::new("time_id"),
        ),
        None => (
            Alias::new(intern(TableKind::Event, event_id)),
            Alias::new("time_id"),
        ),
    };
    let mut stmt = Query::select();
    stmt.expr_as(
        Expr::col((tbl.clone(), time_col)).max(),
        Alias::new("time_id"),
    )
    .from(tbl.clone());
    if let Some(character_id) = character_id {
        stmt.and_where(Expr::col((tbl, world_bloom::Column::CharacterId)).eq(character_id));
    }
    let row = CutRow::find_by_statement(engine.backend().build(&stmt))
        .one(engine.conn())
        .await?;
    Ok(row.and_then(|row| row.time_id))
}

/// Which state of the ranking a rank snapshot reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RankSnapshotCut {
    /// Replay point: rows sampled after this timestamp are ignored.
    pub at: Option<i64>,
    /// Commit cut from [`latest_rank_cut`]. `None` (no rows yet, table not
    /// created, or a replay `at`) means the read is unpinned: callers may
    /// key caches on it but must not present it as a data version or ETag.
    pub as_of_time_id: Option<i64>,
}

/// `true` for "table does not exist" on PostgreSQL, SQLite and MySQL — an
/// event whose tables the tracker has not created yet.
pub fn is_missing_table_error(err: &DbErr) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("no such table")
        || (msg.contains("relation") && msg.contains("does not exist"))
        || msg.contains("42p01")
        || (msg.contains("1146") && msg.contains("doesn't exist"))
}

fn rank_snapshot_filter(ranks: &[i64], cut: RankSnapshotCut) -> WebRankingFilter {
    WebRankingFilter {
        rank_min: None,
        rank_max: None,
        rank_in: Some(ranks.to_vec()),
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: cut.at,
        as_of_time_id: cut.as_of_time_id,
        cursor: None,
        limit: ranks.len() as u64,
    }
}

/// Keeps one row per rank and per player. The query already guarantees
/// both (a player's row is dropped unless it is their newest), so this only
/// guards against same-`(rank, time_id)` pairs a pre-fix writer could have
/// stored; rows arrive ordered by rank, and the first one wins.
fn dedupe_snapshot<R>(rows: Vec<R>, rank: impl Fn(&R) -> i64, user: impl Fn(&R) -> i64) -> Vec<R> {
    let mut ranks = std::collections::HashSet::with_capacity(rows.len());
    let mut users = std::collections::HashSet::with_capacity(rows.len());
    rows.into_iter()
        .filter(|row| {
            let (rank, user) = (rank(row), user(row));
            if ranks.contains(&rank) || users.contains(&user) {
                return false;
            }
            ranks.insert(rank);
            users.insert(user);
            true
        })
        .collect()
}

/// The ranking at one consistent cut: for each requested rank, its latest
/// row within `cut`, unless that row's player has a newer row elsewhere
/// (then the rank is left out rather than show the player twice). Ranks
/// without rows are absent too. Ordered by rank. `projection` picks how
/// much of the users row comes along.
#[tracing::instrument(skip(engine, ranks), fields(event_id, n = ranks.len()))]
pub async fn rank_snapshot_rows(
    engine: &DatabaseEngine,
    event_id: i64,
    ranks: &[i64],
    cut: RankSnapshotCut,
    mode: PublicUserIdMode,
    projection: UserProjection,
) -> Result<Vec<RankingPageRow>, DbErr> {
    if ranks.is_empty() {
        return Ok(Vec::new());
    }
    let filter = rank_snapshot_filter(ranks, cut);
    let stmt = latest_rank_window_select(engine.backend(), event_id, &filter, mode, projection);
    let rows = RankingPageRow::find_by_statement(engine.backend().build(&stmt))
        .all(engine.conn())
        .await?;
    Ok(dedupe_snapshot(rows, |row| row.rank, |row| row.user_id_key))
}

/// [`rank_snapshot_rows`] for one World Bloom chapter.
#[tracing::instrument(skip(engine, ranks), fields(event_id, character_id, n = ranks.len()))]
pub async fn world_bloom_rank_snapshot_rows(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: i64,
    ranks: &[i64],
    cut: RankSnapshotCut,
    mode: PublicUserIdMode,
    projection: UserProjection,
) -> Result<Vec<WorldBloomRankingPageRow>, DbErr> {
    if ranks.is_empty() {
        return Ok(Vec::new());
    }
    let filter = rank_snapshot_filter(ranks, cut);
    let stmt = latest_world_bloom_rank_window_select(
        engine.backend(),
        event_id,
        character_id,
        &filter,
        mode,
        projection,
    );
    let rows = WorldBloomRankingPageRow::find_by_statement(engine.backend().build(&stmt))
        .all(engine.conn())
        .await?;
    Ok(dedupe_snapshot(rows, |row| row.rank, |row| row.user_id_key))
}

/// The rank of `user_id`'s newest row within `cut` (World Bloom: in the
/// chapter), resolved on the `(…, user_id_key, time_id)` index — the lookup
/// that pairs with [`rank_snapshot_rows`] at the same cut.
#[tracing::instrument(skip(engine, user_id), fields(event_id, character_id))]
pub async fn user_rank_as_of(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: Option<i64>,
    user_id: &str,
    cut: RankSnapshotCut,
    mode: PublicUserIdMode,
) -> Result<Option<i64>, DbErr> {
    #[derive(FromQueryResult)]
    struct RankRow {
        rank: i64,
    }
    let tbl = Alias::new(match character_id {
        Some(_) => intern(TableKind::WorldBloom, event_id),
        None => intern(TableKind::Event, event_id),
    });
    let time_id_col = Alias::new("time_id");
    let mut stmt = Query::select();
    stmt.expr_as(
        Expr::col((tbl.clone(), Alias::new("rank"))),
        Alias::new("rank"),
    )
    .from(tbl.clone())
    .and_where(
        Expr::col((tbl.clone(), Alias::new("user_id_key")))
            .eq(user_key_lookup(event_id, user_id, mode)),
    );
    if let Some(character_id) = character_id {
        stmt.and_where(Expr::col((tbl.clone(), Alias::new("character_id"))).eq(character_id));
    }
    if let Some(as_of) = cut.as_of_time_id {
        stmt.and_where(Expr::col((tbl.clone(), time_id_col.clone())).lte(as_of));
    }
    if let Some(at) = cut.at {
        stmt.and_where(
            Expr::col((tbl.clone(), time_id_col.clone()))
                .lte(time_id_upper_bound(intern(TableKind::TimeId, event_id), at)),
        );
    }
    stmt.order_by((tbl, time_id_col), Order::Desc).limit(1);
    let row = RankRow::find_by_statement(engine.backend().build(&stmt))
        .one(engine.conn())
        .await?;
    Ok(row.map(|row| row.rank))
}
