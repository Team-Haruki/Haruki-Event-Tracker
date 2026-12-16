use crate::db::engine::DatabaseEngine;
use crate::db::entity::event_users;
use crate::db::query::user::PublicUserIdMode;
use crate::db::table_name::{TableKind, intern};
use crate::model::api::RecordedUserNameSchema;
use sea_orm::sea_query::{Alias, Expr, LikeExpr, Order, Query};
use sea_orm::{DbErr, ExprTrait, FromQueryResult};

use super::parse_json_array;

#[derive(Debug, Clone)]
pub struct WebUserSearchFilter {
    pub unique_id: Option<String>,
    pub name: Option<String>,
    pub profile_word: Option<String>,
    pub card_id: Option<i64>,
    pub card_level: Option<i64>,
    pub card_master_rank: Option<i64>,
    pub card_special_training_status: Option<String>,
    pub card_default_image: Option<String>,
    pub cheerful_team_id: Option<i64>,
    pub cursor: Option<i64>,
    pub limit: u64,
}

#[tracing::instrument(skip(engine, filter), fields(event_id))]
pub async fn search_users(
    engine: &DatabaseEngine,
    event_id: i64,
    filter: &WebUserSearchFilter,
    mode: PublicUserIdMode,
) -> Result<(Vec<RecordedUserNameSchema>, Option<i64>), DbErr> {
    let table = Alias::new(intern(TableKind::EventUsers, event_id));
    let mut stmt = Query::select()
        .expr_as(Expr::col(mode.output_column()), Alias::new("user_id"))
        .column(event_users::Column::Name)
        .column(event_users::Column::CheerfulTeamId)
        .column(event_users::Column::CardId)
        .column(event_users::Column::CardLevel)
        .column(event_users::Column::CardMasterRank)
        .column(event_users::Column::CardSpecialTrainingStatus)
        .column(event_users::Column::CardDefaultImage)
        .column(event_users::Column::ProfileWord)
        .column(event_users::Column::ProfileHonorsJson)
        .column(event_users::Column::HonorMissionsJson)
        .column(event_users::Column::PlayerFramesJson)
        .column(event_users::Column::UserIdKey)
        .from(table)
        .to_owned();

    if let Some(unique_id) = filter.unique_id.as_deref() {
        stmt.and_where(Expr::col(event_users::Column::UniqueId).eq(unique_id));
    }
    if let Some(name) = filter.name.as_deref() {
        stmt.and_where(Expr::col(event_users::Column::Name).like(literal_substring(name)));
    }
    if let Some(profile_word) = filter.profile_word.as_deref() {
        stmt.and_where(
            Expr::col(event_users::Column::ProfileWord).like(literal_substring(profile_word)),
        );
    }
    if let Some(card_id) = filter.card_id {
        stmt.and_where(Expr::col(event_users::Column::CardId).eq(card_id));
    }
    if let Some(card_level) = filter.card_level {
        stmt.and_where(Expr::col(event_users::Column::CardLevel).eq(card_level));
    }
    if let Some(card_master_rank) = filter.card_master_rank {
        stmt.and_where(Expr::col(event_users::Column::CardMasterRank).eq(card_master_rank));
    }
    if let Some(status) = filter.card_special_training_status.as_deref() {
        stmt.and_where(Expr::col(event_users::Column::CardSpecialTrainingStatus).eq(status));
    }
    if let Some(image) = filter.card_default_image.as_deref() {
        stmt.and_where(Expr::col(event_users::Column::CardDefaultImage).eq(image));
    }
    if let Some(team) = filter.cheerful_team_id {
        stmt.and_where(Expr::col(event_users::Column::CheerfulTeamId).eq(team));
    }
    if let Some(cursor) = filter.cursor {
        stmt.and_where(Expr::col(event_users::Column::UserIdKey).gt(cursor));
    }

    stmt.order_by(event_users::Column::UserIdKey, Order::Asc)
        .limit(filter.limit + 1);

    let backend = engine.backend();
    let mut rows = UserSearchRow::find_by_statement(backend.build(&stmt))
        .all(engine.conn())
        .await?;
    let next_cursor = if rows.len() > filter.limit as usize {
        rows.truncate(filter.limit as usize);
        rows.last().map(|row| row.user_id_key)
    } else {
        None
    };
    Ok((
        rows.into_iter().map(UserSearchRow::into_schema).collect(),
        next_cursor,
    ))
}

fn literal_substring(value: &str) -> LikeExpr {
    let mut pattern = String::with_capacity(value.len() + 2);
    pattern.push('%');
    for ch in value.chars() {
        if matches!(ch, '%' | '_' | '!') {
            pattern.push('!');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    LikeExpr::new(pattern).escape('!')
}

#[derive(Debug, FromQueryResult)]
pub struct UserSearchRow {
    pub user_id: String,
    pub name: String,
    pub cheerful_team_id: Option<i64>,
    pub card_id: Option<i64>,
    pub card_level: Option<i64>,
    pub card_master_rank: Option<i64>,
    pub card_special_training_status: Option<String>,
    pub card_default_image: Option<String>,
    pub profile_word: Option<String>,
    pub profile_honors_json: Option<String>,
    pub honor_missions_json: Option<String>,
    pub player_frames_json: Option<String>,
    pub user_id_key: i64,
}

impl UserSearchRow {
    fn into_schema(self) -> RecordedUserNameSchema {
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
