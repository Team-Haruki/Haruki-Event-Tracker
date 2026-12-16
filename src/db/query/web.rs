//! Public leaderboard query surface. Rank windows, commit-cut snapshots,
//! player growth and profile search have separate query builders.

mod growth;
mod snapshot;
mod users;
mod window;
#[cfg(test)]
pub(super) use self::growth::{
    PlayerGrowthRow, earliest_player_rows_select, legacy_player_rows_select,
};
pub use self::growth::{fetch_top_player_growths, fetch_world_bloom_top_player_growths};
pub use self::snapshot::{
    RankSnapshotCut, is_missing_table_error, latest_rank_cut, rank_snapshot_rows, user_rank_as_of,
    world_bloom_rank_snapshot_rows,
};
pub use self::users::{UserSearchRow, WebUserSearchFilter, search_users};
pub(super) use self::window::latest_rank_window_select;
use self::window::{common_time_window, latest_world_bloom_rank_window_select};
#[cfg(test)]
pub(super) use self::window::{
    grouped_latest_rank, grouped_latest_world_bloom_rank, latest_rank_window_join,
    latest_world_bloom_rank_window_join,
};
pub use crate::db::query::trace::WebTraceFilter;

use crate::db::engine::DatabaseEngine;
use crate::db::entity::{event, event_users, time_id, world_bloom};
use crate::db::query::edge::and_where_time_id_within;
use crate::db::query::trace::{TraceSubject, fetch_trace};
use crate::db::query::user::PublicUserIdMode;
use crate::db::table_name::{TableKind, intern};
use crate::model::api::{
    RecordedRankData, RecordedRankingSchema, RecordedUserNameSchema,
    RecordedWorldBloomRankingSchema, WebRankingItemSchema,
};
use crate::model::enums::SekaiServerRegion;
use sea_orm::sea_query::{Alias, Expr, IntoCondition, Order, Query, SelectStatement, SimpleExpr};
use sea_orm::{DbErr, ExprTrait, FromQueryResult};

#[derive(Debug, Clone)]
pub struct WebRankingFilter {
    pub rank_min: Option<i64>,
    pub rank_max: Option<i64>,
    /// Restrict to exactly these ranks. Cheaper than a `rank_min..=rank_max`
    /// span when only a few scattered ranks are wanted (ranking lines,
    /// snapshots), since the window subquery then groups over just those.
    pub rank_in: Option<Vec<i64>>,
    pub score_min: Option<i64>,
    pub score_max: Option<i64>,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
    pub before: Option<i64>,
    pub after: Option<i64>,
    pub timestamp: Option<i64>,
    /// Commit cut for rank windows: rows with a larger `time_id` are
    /// ignored, as if not yet written (see [`latest_rank_cut`]). `None`
    /// means unpinned, not a version.
    pub as_of_time_id: Option<i64>,
    pub cursor: Option<WebRankingCursor>,
    pub limit: u64,
}

impl WebRankingFilter {
    fn is_rank_window(&self) -> bool {
        self.rank_min.is_some() || self.rank_max.is_some() || self.rank_in.is_some()
    }

    fn has_time_filter(&self) -> bool {
        self.start_time.is_some()
            || self.end_time.is_some()
            || self.before.is_some()
            || self.after.is_some()
            || self.timestamp.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebRankingCursor {
    pub timestamp: i64,
    pub rank: i64,
    pub user_id_key: i64,
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct RankingPageRow {
    timestamp: i64,
    user_id: String,
    user_id_key: i64,
    score: i64,
    rank: i64,
    name: String,
    cheerful_team_id: Option<i64>,
    card_id: Option<i64>,
    card_level: Option<i64>,
    card_master_rank: Option<i64>,
    card_special_training_status: Option<String>,
    card_default_image: Option<String>,
    profile_word: Option<String>,
    profile_honors_json: Option<String>,
    honor_missions_json: Option<String>,
    player_frames_json: Option<String>,
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct WorldBloomRankingPageRow {
    timestamp: i64,
    user_id: String,
    user_id_key: i64,
    score: i64,
    rank: i64,
    character_id: Option<i64>,
    name: String,
    cheerful_team_id: Option<i64>,
    card_id: Option<i64>,
    card_level: Option<i64>,
    card_master_rank: Option<i64>,
    card_special_training_status: Option<String>,
    card_default_image: Option<String>,
    profile_word: Option<String>,
    profile_honors_json: Option<String>,
    honor_missions_json: Option<String>,
    player_frames_json: Option<String>,
}

impl RankingPageRow {
    fn cursor(&self) -> WebRankingCursor {
        WebRankingCursor {
            timestamp: self.timestamp,
            rank: self.rank,
            user_id_key: self.user_id_key,
        }
    }

    pub fn into_web_item(self) -> WebRankingItemSchema {
        let rank_data = RecordedRankData::Normal(self.clone_rank_schema());
        WebRankingItemSchema {
            rank_data,
            user_data: Some(self.into_user_schema()),
        }
    }

    pub fn user_id_key(&self) -> i64 {
        self.user_id_key
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn rank(&self) -> i64 {
        self.rank
    }

    pub fn score(&self) -> i64 {
        self.score
    }

    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }

    fn clone_rank_schema(&self) -> RecordedRankingSchema {
        RecordedRankingSchema {
            timestamp: self.timestamp,
            user_id: self.user_id.clone(),
            score: self.score,
            rank: self.rank,
        }
    }

    fn into_user_schema(self) -> RecordedUserNameSchema {
        RecordedUserNameSchema {
            user_id: self.user_id,
            name: self.name,
            cheerful_team_id: self.cheerful_team_id,
            card_id: self.card_id,
            card_level: self.card_level,
            card_master_rank: self.card_master_rank,
            card_special_training_status: self.card_special_training_status,
            card_default_image: self.card_default_image,
            profile_word: self.profile_word,
            profile_honors: parse_json_array(self.profile_honors_json.as_deref()),
            user_honor_missions: parse_json_array(self.honor_missions_json.as_deref()),
            user_player_frames: parse_json_array(self.player_frames_json.as_deref()),
        }
    }
}

impl WorldBloomRankingPageRow {
    fn cursor(&self) -> WebRankingCursor {
        WebRankingCursor {
            timestamp: self.timestamp,
            rank: self.rank,
            user_id_key: self.user_id_key,
        }
    }

    pub fn into_web_item(self) -> WebRankingItemSchema {
        let rank_data = RecordedRankData::WorldBloom(self.clone_rank_schema());
        WebRankingItemSchema {
            rank_data,
            user_data: Some(self.into_user_schema()),
        }
    }

    pub fn user_id_key(&self) -> i64 {
        self.user_id_key
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn rank(&self) -> i64 {
        self.rank
    }

    pub fn score(&self) -> i64 {
        self.score
    }

    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }

    pub fn character_id(&self) -> Option<i64> {
        self.character_id
    }

    fn clone_rank_schema(&self) -> RecordedWorldBloomRankingSchema {
        RecordedWorldBloomRankingSchema {
            timestamp: self.timestamp,
            user_id: self.user_id.clone(),
            score: self.score,
            rank: self.rank,
            character_id: self.character_id,
        }
    }

    fn into_user_schema(self) -> RecordedUserNameSchema {
        RecordedUserNameSchema {
            user_id: self.user_id,
            name: self.name,
            cheerful_team_id: self.cheerful_team_id,
            card_id: self.card_id,
            card_level: self.card_level,
            card_master_rank: self.card_master_rank,
            card_special_training_status: self.card_special_training_status,
            card_default_image: self.card_default_image,
            profile_word: self.profile_word,
            profile_honors: parse_json_array(self.profile_honors_json.as_deref()),
            user_honor_missions: parse_json_array(self.honor_missions_json.as_deref()),
            user_player_frames: parse_json_array(self.player_frames_json.as_deref()),
        }
    }
}

/// Which users-table columns a page row carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserProjection {
    /// Name and the whole profile (card, word, honours, missions, frames —
    /// three of them multi-KB JSON blobs): what web pages show.
    Profile,
    /// Name only; the profile fields come back empty. For consumers that
    /// never look at them (cloud snapshots), so the blobs are not read
    /// from the users table, decoded, or cached.
    NameOnly,
}

fn select_user_profile_columns(
    stmt: &mut SelectStatement,
    users_tbl: Alias,
    projection: UserProjection,
) {
    stmt.expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::Name)),
        Alias::new("name"),
    );
    if projection == UserProjection::NameOnly {
        // Typed NULL parameters: the row decoder still sees every column,
        // and a bare `NULL` literal would be text-typed on PostgreSQL.
        for (col, null) in [
            ("cheerful_team_id", Expr::val(None::<i64>)),
            ("card_id", Expr::val(None::<i64>)),
            ("card_level", Expr::val(None::<i64>)),
            ("card_master_rank", Expr::val(None::<i64>)),
            ("card_special_training_status", Expr::val(None::<String>)),
            ("card_default_image", Expr::val(None::<String>)),
            ("profile_word", Expr::val(None::<String>)),
            ("profile_honors_json", Expr::val(None::<String>)),
            ("honor_missions_json", Expr::val(None::<String>)),
            ("player_frames_json", Expr::val(None::<String>)),
        ] {
            stmt.expr_as(null, Alias::new(col));
        }
        return;
    }
    stmt.expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::CheerfulTeamId)),
        Alias::new("cheerful_team_id"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::CardId)),
        Alias::new("card_id"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::CardLevel)),
        Alias::new("card_level"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::CardMasterRank)),
        Alias::new("card_master_rank"),
    )
    .expr_as(
        Expr::col((
            users_tbl.clone(),
            event_users::Column::CardSpecialTrainingStatus,
        )),
        Alias::new("card_special_training_status"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::CardDefaultImage)),
        Alias::new("card_default_image"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::ProfileWord)),
        Alias::new("profile_word"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::ProfileHonorsJson)),
        Alias::new("profile_honors_json"),
    )
    .expr_as(
        Expr::col((users_tbl.clone(), event_users::Column::HonorMissionsJson)),
        Alias::new("honor_missions_json"),
    )
    .expr_as(
        Expr::col((users_tbl, event_users::Column::PlayerFramesJson)),
        Alias::new("player_frames_json"),
    );
}

fn ranking_select(event_id: i64, mode: PublicUserIdMode) -> SelectStatement {
    let event_tbl = Alias::new(intern(TableKind::Event, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let users_tbl = Alias::new(intern(TableKind::EventUsers, event_id));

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
    select_user_profile_columns(&mut stmt, users_tbl.clone(), UserProjection::Profile);
    stmt.from(event_tbl.clone())
        .inner_join(
            time_tbl.clone(),
            Expr::col((event_tbl.clone(), event::Column::TimeId))
                .equals((time_tbl.clone(), time_id::Column::TimeId)),
        )
        .inner_join(
            users_tbl.clone(),
            Expr::col((event_tbl.clone(), event::Column::UserIdKey))
                .equals((users_tbl.clone(), event_users::Column::UserIdKey)),
        )
        .to_owned()
}

fn world_bloom_select(event_id: i64, mode: PublicUserIdMode) -> SelectStatement {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let users_tbl = Alias::new(intern(TableKind::EventUsers, event_id));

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
    select_user_profile_columns(&mut stmt, users_tbl.clone(), UserProjection::Profile);
    stmt.from(wl_tbl.clone())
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

fn apply_common_filters(
    stmt: &mut SelectStatement,
    score_col: SimpleExpr,
    rank_col: SimpleExpr,
    timestamp_col: SimpleExpr,
    user_key_col: SimpleExpr,
    filter: &WebRankingFilter,
) {
    if let Some(rank_min) = filter.rank_min {
        stmt.and_where(rank_col.clone().gte(rank_min));
    }
    if let Some(rank_max) = filter.rank_max {
        stmt.and_where(rank_col.clone().lte(rank_max));
    }
    if let Some(score_min) = filter.score_min {
        stmt.and_where(score_col.clone().gte(score_min));
    }
    if let Some(score_max) = filter.score_max {
        stmt.and_where(score_col.clone().lte(score_max));
    }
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
        stmt.and_where(timestamp_col.clone().eq(timestamp));
    }
    if let Some(cursor) = filter.cursor {
        stmt.and_where(
            Expr::expr(timestamp_col.clone())
                .lt(cursor.timestamp)
                .or(Expr::expr(timestamp_col.clone())
                    .eq(cursor.timestamp)
                    .and(Expr::expr(rank_col.clone()).gt(cursor.rank)))
                .or(Expr::expr(timestamp_col)
                    .eq(cursor.timestamp)
                    .and(Expr::expr(rank_col).eq(cursor.rank))
                    .and(Expr::expr(user_key_col).gt(cursor.user_id_key)))
                .into_condition()
                .into(),
        );
    }
}

#[tracing::instrument(skip(engine, filter), fields(event_id))]
pub async fn search_rankings(
    engine: &DatabaseEngine,
    event_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
) -> Result<(Vec<WebRankingItemSchema>, Option<WebRankingCursor>), DbErr> {
    let (rows, next_cursor) = search_ranking_rows(engine, event_id, filter, mode).await?;
    Ok((
        rows.into_iter()
            .map(RankingPageRow::into_web_item)
            .collect(),
        next_cursor,
    ))
}

#[tracing::instrument(skip(engine, filter), fields(event_id))]
pub async fn search_ranking_rows(
    engine: &DatabaseEngine,
    event_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
) -> Result<(Vec<RankingPageRow>, Option<WebRankingCursor>), DbErr> {
    let event_tbl = Alias::new(intern(TableKind::Event, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let users_tbl = Alias::new(intern(TableKind::EventUsers, event_id));
    let stmt = if filter.is_rank_window() {
        latest_rank_window_select(
            engine.backend(),
            event_id,
            filter,
            mode,
            UserProjection::Profile,
        )
    } else {
        let mut stmt = ranking_select(event_id, mode);
        apply_common_filters(
            &mut stmt,
            Expr::col((event_tbl.clone(), event::Column::Score)),
            Expr::col((event_tbl.clone(), event::Column::Rank)),
            Expr::col((time_tbl.clone(), time_id::Column::Timestamp)),
            Expr::col((users_tbl, event_users::Column::UserIdKey)),
            filter,
        );
        and_where_time_id_within(
            &mut stmt,
            Expr::col((event_tbl.clone(), event::Column::TimeId)),
            intern(TableKind::TimeId, event_id),
            common_time_window(filter),
        );
        // `time_id` order == `timestamp` order is an invariant (see
        // `ranking.rs`), so ordering by the ranking table's own column lets
        // the `(time_id, rank)` index provide the order without a
        // join-then-sort.
        stmt.order_by((event_tbl.clone(), event::Column::TimeId), Order::Desc)
            .order_by((event_tbl.clone(), event::Column::Rank), Order::Asc)
            .order_by((event_tbl, event::Column::UserIdKey), Order::Asc)
            .limit(filter.limit + 1)
            .to_owned()
    };

    let backend = engine.backend();
    let mut rows = RankingPageRow::find_by_statement(backend.build(&stmt))
        .all(engine.conn())
        .await?;
    // The cursor predicates are strict, so it names the last row returned.
    let next_cursor = if rows.len() > filter.limit as usize {
        rows.truncate(filter.limit as usize);
        rows.last().map(|row| row.cursor())
    } else {
        None
    };
    Ok((rows, next_cursor))
}

#[tracing::instrument(skip(engine, filter), fields(event_id, character_id))]
pub async fn search_world_bloom_rankings(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
) -> Result<(Vec<WebRankingItemSchema>, Option<WebRankingCursor>), DbErr> {
    let (rows, next_cursor) =
        search_world_bloom_ranking_rows(engine, event_id, character_id, filter, mode).await?;
    Ok((
        rows.into_iter()
            .map(WorldBloomRankingPageRow::into_web_item)
            .collect(),
        next_cursor,
    ))
}

#[tracing::instrument(skip(engine, filter), fields(event_id, character_id))]
pub async fn search_world_bloom_ranking_rows(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: i64,
    filter: &WebRankingFilter,
    mode: PublicUserIdMode,
) -> Result<(Vec<WorldBloomRankingPageRow>, Option<WebRankingCursor>), DbErr> {
    let wl_tbl = Alias::new(intern(TableKind::WorldBloom, event_id));
    let time_tbl = Alias::new(intern(TableKind::TimeId, event_id));
    let users_tbl = Alias::new(intern(TableKind::EventUsers, event_id));
    let stmt = if filter.is_rank_window() {
        latest_world_bloom_rank_window_select(
            engine.backend(),
            event_id,
            character_id,
            filter,
            mode,
            UserProjection::Profile,
        )
    } else {
        let mut stmt = world_bloom_select(event_id, mode);
        stmt.and_where(
            Expr::col((wl_tbl.clone(), world_bloom::Column::CharacterId)).eq(character_id),
        );
        apply_common_filters(
            &mut stmt,
            Expr::col((wl_tbl.clone(), world_bloom::Column::Score)),
            Expr::col((wl_tbl.clone(), world_bloom::Column::Rank)),
            Expr::col((time_tbl.clone(), time_id::Column::Timestamp)),
            Expr::col((users_tbl, event_users::Column::UserIdKey)),
            filter,
        );
        and_where_time_id_within(
            &mut stmt,
            Expr::col((wl_tbl.clone(), world_bloom::Column::TimeId)),
            intern(TableKind::TimeId, event_id),
            common_time_window(filter),
        );
        stmt.order_by((wl_tbl.clone(), world_bloom::Column::TimeId), Order::Desc)
            .order_by((wl_tbl.clone(), world_bloom::Column::Rank), Order::Asc)
            .order_by((wl_tbl, world_bloom::Column::UserIdKey), Order::Asc)
            .limit(filter.limit + 1)
            .to_owned()
    };

    let backend = engine.backend();
    let mut rows = WorldBloomRankingPageRow::find_by_statement(backend.build(&stmt))
        .all(engine.conn())
        .await?;
    // The cursor predicates are strict, so it names the last row returned.
    let next_cursor = if rows.len() > filter.limit as usize {
        rows.truncate(filter.limit as usize);
        rows.last().map(|row| row.cursor())
    } else {
        None
    };
    Ok((rows, next_cursor))
}

/// A player's rows (the public id in `mode`), oldest first, in `filter`.
/// See `db::query::trace` for the query shape and the `region` cache key.
#[tracing::instrument(skip(engine, filter, user_id), fields(region = %region, event_id))]
pub async fn search_user_trace(
    engine: &DatabaseEngine,
    region: SekaiServerRegion,
    event_id: i64,
    user_id: &str,
    filter: &WebTraceFilter,
    mode: PublicUserIdMode,
) -> Result<Vec<RecordedRankData>, DbErr> {
    fetch_trace(
        engine,
        region,
        event_id,
        None,
        TraceSubject::User(user_id),
        filter,
        mode,
    )
    .await
}

#[tracing::instrument(skip(engine, filter, user_id), fields(region = %region, event_id, character_id))]
pub async fn search_world_bloom_user_trace(
    engine: &DatabaseEngine,
    region: SekaiServerRegion,
    event_id: i64,
    character_id: i64,
    user_id: &str,
    filter: &WebTraceFilter,
    mode: PublicUserIdMode,
) -> Result<Vec<RecordedRankData>, DbErr> {
    fetch_trace(
        engine,
        region,
        event_id,
        Some(character_id),
        TraceSubject::User(user_id),
        filter,
        mode,
    )
    .await
}

/// Every row stored at `rank`, whoever held it, oldest first.
#[tracing::instrument(skip(engine, filter), fields(region = %region, event_id, rank))]
pub async fn search_rank_trace(
    engine: &DatabaseEngine,
    region: SekaiServerRegion,
    event_id: i64,
    rank: i64,
    filter: &WebTraceFilter,
    mode: PublicUserIdMode,
) -> Result<Vec<RecordedRankData>, DbErr> {
    fetch_trace(
        engine,
        region,
        event_id,
        None,
        TraceSubject::Rank(rank),
        filter,
        mode,
    )
    .await
}

#[tracing::instrument(skip(engine, filter), fields(region = %region, event_id, character_id, rank))]
pub async fn search_world_bloom_rank_trace(
    engine: &DatabaseEngine,
    region: SekaiServerRegion,
    event_id: i64,
    character_id: i64,
    rank: i64,
    filter: &WebTraceFilter,
    mode: PublicUserIdMode,
) -> Result<Vec<RecordedRankData>, DbErr> {
    fetch_trace(
        engine,
        region,
        event_id,
        Some(character_id),
        TraceSubject::Rank(rank),
        filter,
        mode,
    )
    .await
}

fn parse_json_array<T>(raw: Option<&str>) -> Vec<T>
where
    T: serde::de::DeserializeOwned,
{
    raw.and_then(|s| sonic_rs::from_str(s).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod snapshot_tests;

#[cfg(test)]
pub(crate) mod tests;
