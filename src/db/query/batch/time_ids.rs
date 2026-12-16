use crate::db::engine::DatabaseEngine;
use crate::db::entity::time_id::{self, time_id_for_timestamp};
use crate::db::query::alignment::time_ids_are_timestamps;
use sea_orm::sea_query::{Alias, Expr, OnConflict, Query};
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, ExprTrait, FromQueryResult};
use std::collections::HashMap;

#[derive(FromQueryResult)]
struct TimeIdRow {
    time_id: i64,
    timestamp: i64,
}

/// Look up `time_id` per timestamp, inserting status-zero rows for
/// timestamps not yet present. Extends the `timestamp -> time_id` map.
///
/// This is the legacy-table path: a table that still carries
/// sequence-numbered rows has to be read back, because an existing row's
/// id is reused as-is. Tables where every row already has
/// `time_id == timestamp` skip the two lookups (see
/// [`resolve_time_ids`]).
///
/// New rows get `time_id_for_timestamp` as their id rather than the
/// sequence: a coalesced flush carries a whole window of timestamps, the
/// main and World Bloom batches allocate separately, and a heartbeat can
/// land while earlier samples are still buffered — with sequence ids each
/// of those could hand a later sample a smaller id.
async fn batch_get_or_create_time_ids<C: ConnectionTrait>(
    conn: &C,
    backend: DatabaseBackend,
    table_name: &str,
    timestamps: &[i64],
    out: &mut HashMap<i64, i64>,
) -> Result<(), DbErr> {
    let select_by_ts = |ts: Vec<i64>| {
        Query::select()
            .expr_as(Expr::col(time_id::Column::TimeId), Alias::new("time_id"))
            .expr_as(
                Expr::col(time_id::Column::Timestamp),
                Alias::new("timestamp"),
            )
            .from(Alias::new(table_name))
            .and_where(Expr::col(time_id::Column::Timestamp).is_in(ts))
            .to_owned()
    };

    let sel = select_by_ts(timestamps.to_vec());
    for row in TimeIdRow::find_by_statement(backend.build(&sel))
        .all(conn)
        .await?
    {
        out.insert(row.timestamp, row.time_id);
    }

    let missing: Vec<i64> = timestamps
        .iter()
        .copied()
        .filter(|ts| !out.contains_key(ts))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    insert_time_rows(conn, table_name, &missing, 0).await?;

    let sel = select_by_ts(missing);
    for row in TimeIdRow::find_by_statement(backend.build(&sel))
        .all(conn)
        .await?
    {
        out.insert(row.timestamp, row.time_id);
    }
    Ok(())
}

/// One multi-row, conflict-ignoring insert of `time_id = timestamp` rows.
async fn insert_time_rows<C: ConnectionTrait>(
    conn: &C,
    table_name: &str,
    timestamps: &[i64],
    status: i16,
) -> Result<(), DbErr> {
    let mut ins = Query::insert();
    ins.into_table(Alias::new(table_name)).columns([
        time_id::Column::TimeId,
        time_id::Column::Timestamp,
        time_id::Column::Status,
    ]);
    for &ts in timestamps {
        ins.values_panic([time_id_for_timestamp(ts).into(), ts.into(), status.into()]);
    }
    ins.on_conflict(
        OnConflict::column(time_id::Column::Timestamp)
            .do_nothing_on([time_id::Column::Timestamp])
            .to_owned(),
    );
    conn.execute(&ins).await?;
    Ok(())
}

/// Samples arrive in runs. Main and chapter timestamps may overlap or
/// arrive out of order, so sort just the run boundaries.
pub(super) fn sample_timestamps(values: impl Iterator<Item = i64>) -> Vec<i64> {
    let mut times = Vec::new();
    for ts in values {
        if times.last() != Some(&ts) {
            times.push(ts);
        }
    }
    times.sort_unstable();
    times.dedup();
    times
}

pub(super) enum TimeIds {
    Aligned,
    Legacy(HashMap<i64, i64>),
}

impl TimeIds {
    pub(super) fn get(&self, ts: i64) -> Result<i64, DbErr> {
        match self {
            Self::Aligned => Ok(time_id_for_timestamp(ts)),
            Self::Legacy(ids) => ids
                .get(&ts)
                .copied()
                .ok_or_else(|| DbErr::Custom("missing time_id lookup".into())),
        }
    }
}

pub(super) async fn resolve_time_ids<C: ConnectionTrait>(
    conn: &C,
    engine: &DatabaseEngine,
    event_id: i64,
    table_name: &str,
    timestamps: &[i64],
) -> Result<TimeIds, DbErr> {
    // A backlog can contain one timestamp per row. Bound both the legacy
    // IN lists and the three binds per inserted time row.
    let chunks = timestamps.chunks(super::SAMPLE_CHUNK);
    if time_ids_are_timestamps(engine, conn, event_id).await? {
        for chunk in chunks {
            insert_time_rows(conn, table_name, chunk, 0).await?;
        }
        Ok(TimeIds::Aligned)
    } else {
        let mut ids = HashMap::with_capacity(timestamps.len());
        for chunk in chunks {
            batch_get_or_create_time_ids(conn, engine.backend(), table_name, chunk, &mut ids)
                .await?;
        }
        if ids.len() != timestamps.len() {
            return Err(DbErr::Custom(format!(
                "inserted time_id rows vanished ({} of {} resolved)",
                ids.len(),
                timestamps.len()
            )));
        }
        Ok(TimeIds::Legacy(ids))
    }
}

#[cfg(test)]
pub(super) async fn time_rows_by_id(engine: &DatabaseEngine, event_id: i64) -> Vec<(i64, i64)> {
    use crate::db::table_name::{TableKind, intern};
    use sea_orm::sea_query::Order;
    let stmt = Query::select()
        .expr_as(Expr::col(time_id::Column::TimeId), Alias::new("time_id"))
        .expr_as(
            Expr::col(time_id::Column::Timestamp),
            Alias::new("timestamp"),
        )
        .from(Alias::new(intern(TableKind::TimeId, event_id)))
        .order_by(time_id::Column::TimeId, Order::Asc)
        .to_owned();
    TimeIdRow::find_by_statement(engine.backend().build(&stmt))
        .all(engine.conn())
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.time_id, row.timestamp))
        .collect()
}
