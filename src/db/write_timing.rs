//! Opt-in probes for a single benchmark flush on a warm connection.
//! PostgreSQL needs an aligned event on PG 18+ with track_wal_io_timing.
use sea_orm::{DbErr, QueryResult};
use std::cell::Cell;
use std::future::Future;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default, Debug)]
pub struct Timing {
    pub pool: Option<Duration>,
    pub sql: Option<Duration>,
    pub commit: Option<Duration>,
    /// Counters visible at the end of the *previous* simple query.
    pub previous_wal: Option<Wal>,
    acquiring: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
pub struct Wal {
    pub pid: i32,
    pub syncs: i64,
    pub sync_ms: f64,
    pub init_sync_ms: f64,
    pub write_ms: f64,
    pub init_ms: f64,
    pub init_writes: i64,
}

tokio::task_local! {
    static CURRENT: Cell<Timing>;
}

pub async fn capture<T>(flush: impl Future<Output = T>) -> (T, Timing) {
    CURRENT
        .scope(Cell::default(), async {
            let result = flush.await;
            (result, CURRENT.with(Cell::get))
        })
        .await
}

fn update(f: impl FnOnce(&mut Timing)) {
    let _ = CURRENT.try_with(|cell| {
        let mut t = cell.get();
        f(&mut t);
        cell.set(t);
    });
}

pub(crate) fn acquiring() {
    update(|t| t.acquiring = Some(Instant::now()));
}

pub(crate) fn acquired() {
    update(|t| t.pool = t.acquiring.take().map(|start| start.elapsed()));
}

pub(crate) fn statement(elapsed: Duration) {
    update(|t| *t.sql.get_or_insert(Duration::ZERO) += elapsed);
}

pub(crate) fn committed(elapsed: Duration) {
    update(|t| t.commit = Some(elapsed));
}

const CLOCK: &str = "(extract(epoch FROM clock_timestamp()) * 1000000)::bigint AS stamp";
pub const WAL_SQL: &str = "SELECT pg_backend_pid() AS pid, \
    sum(fsyncs)::bigint AS fsyncs, sum(fsync_time) AS fsync_time, \
    max(fsync_time) FILTER (WHERE context='init') AS init_fsync_time, \
    max(write_time) FILTER (WHERE context='normal') AS write_time, \
    max(write_time) FILTER (WHERE context='init') AS init_time, \
    max(writes) FILTER (WHERE context='init') AS init_writes \
    FROM pg_stat_get_backend_io(pg_backend_pid()) WHERE object='wal'";

pub(crate) fn stamp(sql: &mut String) {
    if CURRENT.try_with(|_| ()).is_ok() {
        sql.push_str("; SELECT ");
        sql.push_str(CLOCK);
    }
}

pub(crate) fn finish(sql: &mut String) {
    if CURRENT.try_with(|_| ()).is_ok() {
        sql.push_str(", ");
        sql.push_str(CLOCK);
        // Publish local backend counters at ReadyForQuery without adding a round trip.
        sql.push_str("; SELECT pg_stat_force_next_flush(); ");
        sql.push_str(WAL_SQL);
    }
}

impl Wal {
    pub fn read(row: &QueryResult) -> Result<Self, DbErr> {
        Ok(Self {
            pid: row.try_get("", "pid")?,
            syncs: row.try_get("", "fsyncs")?,
            sync_ms: row.try_get("", "fsync_time")?,
            init_sync_ms: row.try_get("", "init_fsync_time")?,
            write_ms: row.try_get("", "write_time")?,
            init_ms: row.try_get("", "init_time")?,
            init_writes: row.try_get("", "init_writes")?,
        })
    }
}

pub(crate) fn parse_reply(mut rows: Vec<QueryResult>) -> Result<Vec<QueryResult>, DbErr> {
    if CURRENT.try_with(|_| ()).is_err() {
        return Ok(rows);
    }
    let missing = || DbErr::Custom("incomplete PostgreSQL timing reply".into());
    if rows.len() < 5 {
        return Err(missing());
    }
    let wal = Wal::read(&rows.pop().ok_or_else(missing)?)?;
    rows.pop(); // pg_stat_force_next_flush
    let lsn = rows.pop().ok_or_else(missing)?;
    let end: i64 = lsn.try_get("", "stamp")?;
    let middle: i64 = rows.pop().ok_or_else(missing)?.try_get("", "stamp")?;
    let start: i64 = rows.remove(0).try_get("", "stamp")?;
    if !(0..=middle).contains(&start) || middle > end {
        return Err(DbErr::Custom("PostgreSQL clock moved backwards".into()));
    }
    statement(Duration::from_micros((middle - start) as u64));
    committed(Duration::from_micros((end - middle) as u64));
    update(|t| t.previous_wal = Some(wal));
    rows.push(lsn);
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nested_probes_are_isolated_and_disabled_by_default() {
        let mut sql = String::new();
        stamp(&mut sql);
        finish(&mut sql);
        assert!(sql.is_empty());
        let (inner, outer) = capture(async {
            statement(Duration::from_millis(1));
            let (_, inner) = capture(async {
                stamp(&mut sql);
                finish(&mut sql);
                statement(Duration::from_millis(8));
            })
            .await;
            statement(Duration::from_millis(2));
            inner
        })
        .await;
        assert_eq!(outer.sql, Some(Duration::from_millis(3)));
        assert_eq!(inner.sql, Some(Duration::from_millis(8)));
        assert!(sql.contains(WAL_SQL));
        assert!(parse_reply(Vec::new()).unwrap().is_empty());
        assert!(capture(async { parse_reply(Vec::new()) }).await.0.is_err());
    }
}
