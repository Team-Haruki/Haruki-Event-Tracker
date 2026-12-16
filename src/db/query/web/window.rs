use crate::db::entity::{event, event_users, time_id, world_bloom};
use crate::db::query::edge::{
    Edge, EdgeSpec, TimeWindow, and_where_time_id_within, edge_keys_select, time_id_upper_bound,
};
use crate::db::query::keys::col_in_keys;
use crate::db::query::user::PublicUserIdMode;
use crate::db::table_name::{TableKind, intern};
use sea_orm::sea_query::{
    Alias, Expr, IntoCondition, JoinType, Order, Query, SelectStatement, SimpleExpr,
};
use sea_orm::{DatabaseBackend, ExprTrait};

use super::{UserProjection, WebRankingFilter, select_user_profile_columns};

fn apply_rank_window_time_filters(
    stmt: &mut SelectStatement,
    timestamp_col: SimpleExpr,
    filter: &WebRankingFilter,
) {
    if let Some(start_time) = filter.start_time {
        stmt.and_where(timestamp_col.clone().gte(start_time));
    }
    if let Some(end_time) = filter.end_time {
        stmt.and_where(timestamp_col.clone().lte(end_time));
    }
    if let Some(before) = filter.before {
        stmt.and_where(timestamp_col.clone().lte(before));
    }
    if let Some(after) = filter.after {
        stmt.and_where(timestamp_col.clone().gte(after));
    }
    if let Some(timestamp) = filter.timestamp {
        stmt.and_where(timestamp_col.lte(timestamp));
    }
}

fn apply_rank_window_score_filters(
    stmt: &mut SelectStatement,
    score_col: SimpleExpr,
    filter: &WebRankingFilter,
) {
    if let Some(score_min) = filter.score_min {
        stmt.and_where(score_col.clone().gte(score_min));
    }
    if let Some(score_max) = filter.score_max {
        stmt.and_where(score_col.lte(score_max));
    }
}

fn apply_rank_window_outer_filters(
    stmt: &mut SelectStatement,
    score_col: SimpleExpr,
    rank_col: SimpleExpr,
    user_key_col: SimpleExpr,
    filter: &WebRankingFilter,
) {
    if let Some(score_min) = filter.score_min {
        stmt.and_where(score_col.clone().gte(score_min));
    }
    if let Some(score_max) = filter.score_max {
        stmt.and_where(score_col.lte(score_max));
    }
    if let Some(cursor) = filter.cursor {
        stmt.and_where(
            Expr::expr(rank_col.clone())
                .gt(cursor.rank)
                .or(Expr::expr(rank_col)
                    .eq(cursor.rank)
                    .and(Expr::expr(user_key_col).gt(cursor.user_id_key)))
                .into_condition()
                .into(),
        );
    }
}

/// Widest `rank_min..=rank_max` span resolved by per-rank edge probes;
/// wider or open-ended windows fall back to the grouped form.
const MAX_ENUMERATED_RANK_SPAN: i64 = 1000;

/// The exact rank set a rank window can match, when it is small enough to
/// probe rank by rank (`db::query::edge`).
fn window_rank_keys(filter: &WebRankingFilter) -> Option<Vec<i64>> {
    let in_bounds = |rank: &i64| {
        filter.rank_min.is_none_or(|min| *rank >= min)
            && filter.rank_max.is_none_or(|max| *rank <= max)
    };
    if let Some(ranks) = &filter.rank_in {
        let mut ranks: Vec<i64> = ranks.iter().copied().filter(in_bounds).collect();
        ranks.sort_unstable();
        ranks.dedup();
        return Some(ranks);
    }
    let (min, max) = (filter.rank_min?, filter.rank_max?);
    if max < min {
        return Some(Vec::new());
    }
    (max.checked_sub(min)? < MAX_ENUMERATED_RANK_SPAN).then(|| (min..=max).collect())
}

/// The rank-window time filters as one inclusive window (`timestamp` means
/// "as of", i.e. an upper bound).
fn rank_window_time_window(filter: &WebRankingFilter) -> TimeWindow {
    TimeWindow::new(filter.start_time, filter.end_time)
        .with_start(filter.after)
        .with_end(filter.before)
        .with_end(filter.timestamp)
}

/// The non-window search's time filters as one inclusive window; a cursor
/// only continues with rows at or before its timestamp.
pub(super) fn common_time_window(filter: &WebRankingFilter) -> TimeWindow {
    rank_window_time_window(filter)
        .with_start(filter.timestamp)
        .with_end(filter.cursor.map(|cursor| cursor.timestamp))
}

fn limit_rank_window(filter: &WebRankingFilter) -> u64 {
    filter.limit + 1
}

/// Drops a rank's latest row when its player has a newer row (at another
/// rank) inside the same cut, i.e. the rank's occupant is stale.
///
/// The writer stores only changed ranks, so "latest row per rank" can name
/// a player who has since moved: the rank that player left is rewritten
/// only once the diff sees its new occupant. Showing the stale identity
/// would list one player on two ranks, so the rank is omitted instead —
/// callers already treat a missing rank as unknown. One
/// `(user_id_key, time_id)` index probe per returned row. The check ignores
/// `score_min` / `score_max`: with a score filter, a rank whose player has
/// since moved is dropped even when the newer row is outside the score
/// range (before this, such searches could return the stale occupant).
fn and_where_not_superseded(
    stmt: &mut SelectStatement,
    event_id: i64,
    tbl: &'static str,
    character_id: Option<i64>,
    filter: &WebRankingFilter,
) {
    let outer = Alias::new(tbl);
    let newer = Alias::new("superseding");
    let time_id_col = Alias::new("time_id");
    let user_col = Alias::new("user_id_key");
    let mut probe = Query::select();
    probe
        .expr(Expr::val(1i64))
        .from_as(Alias::new(tbl), newer.clone())
        .and_where(Expr::col((newer.clone(), user_col.clone())).equals((outer.clone(), user_col)))
        .and_where(
            Expr::col((newer.clone(), time_id_col.clone()))
                .gt(Expr::col((outer.clone(), time_id_col.clone()))),
        );
    if character_id.is_some() {
        let character_col = Alias::new("character_id");
        probe.and_where(
            Expr::col((newer.clone(), character_col.clone())).equals((outer, character_col)),
        );
    }
    if let Some(cut) = filter.as_of_time_id {
        probe.and_where(Expr::col((newer.clone(), time_id_col.clone())).lte(cut));
    }
    if let Some(end) = rank_window_time_window(filter).end {
        probe.and_where(Expr::col((newer, time_id_col)).lte(time_id_upper_bound(
            intern(TableKind::TimeId, event_id),
            end,
        )));
    }
    stmt.and_where(Expr::exists(probe.to_owned()).not());
}

pub(in crate::db::query) fn latest_rank_window_select(
    backend: DatabaseBackend,
    event_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
    projection: UserProjection,
) -> SelectStatement {
    let latest = match window_rank_keys(filter) {
        Some(ranks) => edge_keys_select(&EdgeSpec {
            backend,
            tbl: intern(TableKind::Event, event_id),
            time_tbl: intern(TableKind::TimeId, event_id),
            key_col: "rank",
            keys: &ranks,
            character_id: None,
            edge: Edge::Latest,
            window: rank_window_time_window(filter),
            score_min: filter.score_min,
            score_max: filter.score_max,
            max_time_id: filter.as_of_time_id,
        }),
        None => grouped_latest_rank(backend, event_id, filter, true),
    };
    latest_rank_window_join(event_id, filter, mode, projection, latest)
}

/// `MAX(time_id) GROUP BY rank`: the fallback for rank windows too wide
/// (or open-ended) to enumerate; cost grows with the ranks' history.
/// `derive_time_id_bounds` adds the `time_id` range implied by the time
/// filters (off only for the pre-`edge` reference in tests).
pub(in crate::db::query) fn grouped_latest_rank(
    backend: DatabaseBackend,
    event_id: i64,
    filter: &WebRankingFilter,
    derive_time_id_bounds: bool,
) -> SelectStatement {
    let event_tbl = Alias::new(intern(TableKind::Event, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let mut latest = Query::select();
    latest
        .expr_as(
            Expr::col((event_tbl.clone(), event::Column::Rank)),
            Alias::new("rank"),
        )
        .expr_as(
            Expr::col((event_tbl.clone(), event::Column::TimeId)).max(),
            Alias::new("time_id"),
        )
        .from(event_tbl.clone());
    // The time table is only needed to translate time filters into
    // `time_id`s; without them, `MAX(time_id) GROUP BY rank` runs entirely
    // on the `(rank, time_id)` index instead of probing the time table for
    // every history row in the rank range.
    if filter.has_time_filter() {
        latest.inner_join(
            time_tbl.clone(),
            Expr::col((event_tbl.clone(), event::Column::TimeId))
                .equals((time_tbl.clone(), time_id::Column::TimeId)),
        );
        apply_rank_window_time_filters(
            &mut latest,
            Expr::col((time_tbl.clone(), time_id::Column::Timestamp)),
            filter,
        );
        if derive_time_id_bounds {
            and_where_time_id_within(
                &mut latest,
                Expr::col((event_tbl.clone(), event::Column::TimeId)),
                intern(TableKind::TimeId, event_id),
                rank_window_time_window(filter),
            );
        }
    }
    if let Some(rank_min) = filter.rank_min {
        latest.and_where(Expr::col((event_tbl.clone(), event::Column::Rank)).gte(rank_min));
    }
    if let Some(rank_max) = filter.rank_max {
        latest.and_where(Expr::col((event_tbl.clone(), event::Column::Rank)).lte(rank_max));
    }
    if let Some(ranks) = &filter.rank_in {
        latest.and_where(col_in_keys(
            backend,
            Expr::col((event_tbl.clone(), event::Column::Rank)),
            ranks,
        ));
    }
    if let Some(cut) = filter.as_of_time_id {
        latest.and_where(Expr::col((event_tbl.clone(), event::Column::TimeId)).lte(cut));
    }
    apply_rank_window_score_filters(
        &mut latest,
        Expr::col((event_tbl.clone(), event::Column::Score)),
        filter,
    );
    latest.group_by_col((event_tbl, event::Column::Rank));
    latest.to_owned()
}

pub(in crate::db::query) fn latest_rank_window_join(
    event_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
    projection: UserProjection,
    latest: SelectStatement,
) -> SelectStatement {
    let event_tbl = Alias::new(intern(TableKind::Event, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let users_tbl = Alias::new(intern(TableKind::EventUsers, event_id));
    let latest_tbl = Alias::new("latest_rank");

    let mut stmt = Query::select();
    stmt.expr_as(
        Expr::col((time_tbl.clone(), time_id::Column::Timestamp)),
        Alias::new("timestamp"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), mode.output_column())),
        Alias::new("user_id"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::UserIdKey)),
        Alias::new("user_id_key"),
    )
    .expr_as(
        Expr::col((event_tbl.clone(), event::Column::Score)),
        Alias::new("score"),
    )
    .expr_as(
        Expr::col((event_tbl.clone(), event::Column::Rank)),
        Alias::new("rank"),
    );
    select_user_profile_columns(&mut stmt, users_tbl.clone(), projection);
    stmt.from(event_tbl.clone())
        .inner_join(
            time_tbl.clone(),
            Expr::col((event_tbl.clone(), event::Column::TimeId))
                .equals((time_tbl.clone(), time_id::Column::TimeId)),
        )
        .join_subquery(
            JoinType::InnerJoin,
            latest,
            latest_tbl.clone(),
            Expr::col((event_tbl.clone(), event::Column::Rank))
                .equals((latest_tbl.clone(), Alias::new("rank")))
                .and(
                    Expr::col((event_tbl.clone(), event::Column::TimeId))
                        .equals((latest_tbl, Alias::new("time_id"))),
                ),
        )
        .inner_join(
            users_tbl.clone(),
            Expr::col((event_tbl.clone(), event::Column::UserIdKey))
                .equals((users_tbl.clone(), event_users::Column::UserIdKey)),
        );

    and_where_not_superseded(
        &mut stmt,
        event_id,
        intern(TableKind::Event, event_id),
        None,
        filter,
    );
    apply_rank_window_outer_filters(
        &mut stmt,
        Expr::col((event_tbl.clone(), event::Column::Score)),
        Expr::col((event_tbl.clone(), event::Column::Rank)),
        Expr::col((event_tbl.clone(), event::Column::UserIdKey)),
        filter,
    );
    stmt.order_by((event_tbl.clone(), event::Column::Rank), Order::Asc)
        .order_by((event_tbl, event::Column::UserIdKey), Order::Asc)
        .limit(limit_rank_window(filter))
        .to_owned()
}

pub(super) fn latest_world_bloom_rank_window_select(
    backend: DatabaseBackend,
    event_id: i64,
    character_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
    projection: UserProjection,
) -> SelectStatement {
    let latest = match window_rank_keys(filter) {
        Some(ranks) => edge_keys_select(&EdgeSpec {
            backend,
            tbl: intern(TableKind::WorldBloom, event_id),
            time_tbl: intern(TableKind::TimeId, event_id),
            key_col: "rank",
            keys: &ranks,
            character_id: Some(character_id),
            edge: Edge::Latest,
            window: rank_window_time_window(filter),
            score_min: filter.score_min,
            score_max: filter.score_max,
            max_time_id: filter.as_of_time_id,
        }),
        None => grouped_latest_world_bloom_rank(backend, event_id, character_id, filter, true),
    };
    latest_world_bloom_rank_window_join(event_id, character_id, filter, mode, projection, latest)
}

pub(in crate::db::query) fn grouped_latest_world_bloom_rank(
    backend: DatabaseBackend,
    event_id: i64,
    character_id: i64,
    filter: &WebRankingFilter,
    derive_time_id_bounds: bool,
) -> SelectStatement {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let mut latest = Query::select();
    latest
        .expr_as(
            Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)),
            Alias::new("rank"),
        )
        .expr_as(
            Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId)).max(),
            Alias::new("time_id"),
        )
        .from(wl_tbl.clone())
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)).eq(character_id));
    if filter.has_time_filter() {
        latest.inner_join(
            time_tbl.clone(),
            Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId))
                .equals((time_tbl.clone(), time_id::Column::TimeId)),
        );
        apply_rank_window_time_filters(
            &mut latest,
            Expr::col((time_tbl.clone(), time_id::Column::Timestamp)),
            filter,
        );
        if derive_time_id_bounds {
            and_where_time_id_within(
                &mut latest,
                Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId)),
                intern(TableKind::TimeId, event_id),
                rank_window_time_window(filter),
            );
        }
    }
    if let Some(rank_min) = filter.rank_min {
        latest.and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)).gte(rank_min));
    }
    if let Some(rank_max) = filter.rank_max {
        latest.and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)).lte(rank_max));
    }
    if let Some(ranks) = &filter.rank_in {
        latest.and_where(col_in_keys(
            backend,
            Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)),
            ranks,
        ));
    }
    if let Some(cut) = filter.as_of_time_id {
        latest.and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId)).lte(cut));
    }
    apply_rank_window_score_filters(
        &mut latest,
        Expr::col((wl_tbl.clone(), world_bloom::Column::Score)),
        filter,
    );
    latest.group_by_col((wl_tbl, world_bloom::Column::Rank));
    latest.to_owned()
}

pub(in crate::db::query) fn latest_world_bloom_rank_window_join(
    event_id: i64,
    character_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
    projection: UserProjection,
    latest: SelectStatement,
) -> SelectStatement {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let users_tbl = Alias::new(intern(TableKind::EventUsers, event_id));
    let latest_tbl = Alias::new("latest_rank");

    let mut stmt = Query::select();
    stmt.expr_as(
        Expr::col((time_tbl.clone(), time_id::Column::Timestamp)),
        Alias::new("timestamp"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), mode.output_column())),
        Alias::new("user_id"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::UserIdKey)),
        Alias::new("user_id_key"),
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
    );
    select_user_profile_columns(&mut stmt, users_tbl.clone(), projection);
    stmt.from(wl_tbl.clone())
        .inner_join(
            time_tbl.clone(),
            Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId))
                .equals((time_tbl.clone(), time_id::Column::TimeId)),
        )
        .join_subquery(
            JoinType::InnerJoin,
            latest,
            latest_tbl.clone(),
            Expr::col((wl_tbl.clone(), world_bloom::Column::Rank))
                .equals((latest_tbl.clone(), Alias::new("rank")))
                .and(
                    Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId))
                        .equals((latest_tbl, Alias::new("time_id"))),
                ),
        )
        .inner_join(
            users_tbl.clone(),
            Expr::col((wl_tbl.clone(), world_bloom::Column::UserIdKey))
                .equals((users_tbl.clone(), event_users::Column::UserIdKey)),
        )
        .and_where(Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)).eq(character_id));

    and_where_not_superseded(
        &mut stmt,
        event_id,
        intern(TableKind::WorldBloom, event_id),
        Some(character_id),
        filter,
    );
    apply_rank_window_outer_filters(
        &mut stmt,
        Expr::col((wl_tbl.clone(), world_bloom::Column::Score)),
        Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)),
        Expr::col((wl_tbl.clone(), world_bloom::Column::UserIdKey)),
        filter,
    );
    stmt.order_by((wl_tbl.clone(), world_bloom::Column::Rank), Order::Asc)
        .order_by((wl_tbl, world_bloom::Column::UserIdKey), Order::Asc)
        .limit(limit_rank_window(filter))
        .to_owned()
}
