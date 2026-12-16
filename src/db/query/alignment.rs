use sea_orm::sea_query::{Alias, Expr, Query};
use sea_orm::{ConnectionTrait, DbErr, ExprTrait};

use crate::db::engine::DatabaseEngine;
use crate::db::entity::time_id;
use crate::db::table_name::{TableKind, intern};

/// Use the caller's connection so a flush never needs a second pool slot.
pub(super) async fn time_ids_are_timestamps<C: ConnectionTrait>(
    engine: &DatabaseEngine,
    conn: &C,
    event_id: i64,
) -> Result<bool, DbErr> {
    if let Some(aligned) = engine.time_id_alignment(event_id) {
        return Ok(aligned);
    }
    let aligned = probe_time_id_alignment(conn, intern(TableKind::TimeId, event_id)).await?;
    engine.set_time_id_alignment(event_id, aligned);
    tracing::debug!(event_id, aligned, "probed time_id alignment");
    Ok(aligned)
}

/// Whether every row of `event_<id>_time_id` has `time_id == timestamp`.
/// True for every table this writer created; false while legacy
/// sequence-numbered rows remain (until `repair-time-ids` renumbers them).
pub(super) async fn probe_time_id_alignment<C: ConnectionTrait>(
    conn: &C,
    table_name: &str,
) -> Result<bool, DbErr> {
    let sel = Query::select()
        .expr(Expr::val(1))
        .from(Alias::new(table_name))
        .and_where(Expr::col(time_id::Column::TimeId).ne(Expr::col(time_id::Column::Timestamp)))
        .limit(1)
        .to_owned();
    Ok(conn.query_one(&sel).await?.is_none())
}
