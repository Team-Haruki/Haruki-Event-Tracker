use super::{DatabaseBackend, DatabaseEngine, Workload};
use anyhow::{Context, Result, ensure};
use haruki_event_tracker::db::write_timing::{WAL_SQL, Wal, capture};
use sea_orm::{ConnectionTrait, DbErr, Statement};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) struct Sample {
    start_ns: u128,
    pub total: Duration,
    pool: Duration,
    sql: Duration,
    commit: Duration,
    previous: Option<Wal>,
    io: Option<Io>,
}

#[derive(Debug)]
struct Io {
    writes_ms: f64,
    sync_ms: f64,
    init_sync_ms: f64,
    syncs: i64,
    init_ms: f64,
    init_writes: i64,
}

pub(super) async fn check_postgres(engine: &DatabaseEngine) -> Result<()> {
    let row = engine.conn().query_one_raw(Statement::from_string(DatabaseBackend::Postgres,
        "SELECT current_setting('server_version_num')::int AS version, \
         current_setting('track_wal_io_timing') AS timing, current_setting('fsync') AS fsync, \
         current_setting('synchronous_commit') AS sync, current_setting('wal_sync_method') AS method, \
         current_setting('wal_init_zero') AS zero, current_setting('wal_segment_size') AS size"
    )).await?.context("PostgreSQL settings unavailable")?;
    let setting = |key| row.try_get::<String>("", key);
    ensure!(
        row.try_get::<i32>("", "version")? >= 180000 && setting("timing")? == "on",
        "profile requires PostgreSQL 18+ and track_wal_io_timing=on"
    );
    ensure!(
        setting("fsync")? == "on" && setting("sync")? == "on",
        "expected fsync and synchronous_commit enabled"
    );
    println!(
        "PostgreSQL wal_sync_method={} wal_init_zero={} wal_segment_size={}",
        setting("method")?,
        setting("zero")?,
        setting("size")?
    );
    Ok(())
}

fn delta(before: Wal, after: Wal) -> Result<Io> {
    ensure!(before.pid == after.pid, "PostgreSQL backend changed");
    ensure!(
        after.syncs >= before.syncs
            && after.init_ms >= before.init_ms
            && after.init_writes >= before.init_writes
            && after.sync_ms >= before.sync_ms
            && after.init_sync_ms >= before.init_sync_ms
            && after.write_ms >= before.write_ms,
        "WAL statistics reset"
    );
    Ok(Io {
        writes_ms: after.write_ms - before.write_ms,
        sync_ms: after.sync_ms - before.sync_ms,
        init_sync_ms: after.init_sync_ms - before.init_sync_ms,
        syncs: after.syncs - before.syncs,
        init_ms: after.init_ms - before.init_ms,
        init_writes: after.init_writes - before.init_writes,
    })
}

pub(super) async fn measure<T>(
    flush: impl Future<Output = Result<T, DbErr>>,
) -> Result<(T, Sample)> {
    let start_ns = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let start = Instant::now();
    let (outcome, timing) = capture(flush).await;
    let total = start.elapsed();
    Ok((
        outcome?,
        Sample {
            start_ns,
            total,
            pool: timing
                .pool
                .context("missing pool acquisition on warm connection")?,
            sql: timing.sql.context("missing SQL timing")?,
            commit: timing.commit.context("missing commit timing")?,
            previous: timing.previous_wal,
            io: None,
        },
    ))
}

fn attach_io(samples: &mut [Sample], mut after: Wal) -> Result<()> {
    // For query i, use snapshots returned by queries i and i+1.
    for s in samples.iter_mut().rev() {
        let before = s.previous.context("missing PostgreSQL WAL snapshot")?;
        s.io = Some(delta(before, after)?);
        after = before;
    }
    Ok(())
}

pub(super) async fn report(
    engine: &DatabaseEngine,
    workload: Workload,
    mut samples: Vec<Sample>,
) -> Result<()> {
    let pg = engine.backend() == DatabaseBackend::Postgres;
    if pg {
        let row = engine
            .conn()
            .query_one_raw(Statement::from_string(DatabaseBackend::Postgres, WAL_SQL))
            .await?
            .context("missing final PostgreSQL WAL statistics")?;
        attach_io(&mut samples, Wal::read(&row)?)?;
    }
    let ms = |d: Duration| d.as_secs_f64() * 1000.;
    if std::env::var_os("HET_BENCH_SAMPLES").is_some() {
        for s in &samples {
            print!(
                "sample {workload:?} {} {} {} {} {}",
                s.start_ns,
                s.total.as_nanos(),
                s.pool.as_nanos(),
                s.sql.as_nanos(),
                s.commit.as_nanos()
            );
            if let Some(io) = &s.io {
                print!(
                    " {:.6} {:.6} {} {:.6} {} {:.6}",
                    io.writes_ms, io.sync_ms, io.syncs, io.init_ms, io.init_writes, io.init_sync_ms
                );
            }
            println!();
        }
    }
    samples.sort_unstable_by_key(|s| std::cmp::Reverse(s.total));
    let tail = &samples[..samples.len().div_ceil(100)];
    let at_p99 = &samples[samples.len() / 100];
    let stage = |name: &str, get: &dyn Fn(&Sample) -> f64| {
        let mut values: Vec<_> = samples.iter().map(get).collect();
        let tail_mean = values[..tail.len()].iter().sum::<f64>() / tail.len() as f64;
        values.sort_unstable_by(f64::total_cmp);
        let p = |pct: usize| values[(values.len() * pct).div_ceil(100) - 1];
        println!(
            "{workload:?} stage={name} p50_ms={:.4} p95_ms={:.4} p99_ms={:.4} slowest_1pct_mean_ms={tail_mean:.4} at_total_p99_ms={:.4}",
            p(50),
            p(95),
            p(99),
            get(at_p99)
        );
    };
    stage("total", &|s| ms(s.total));
    stage("pool", &|s| ms(s.pool));
    stage("sql", &|s| ms(s.sql));
    stage("commit", &|s| ms(s.commit));
    stage("other", &|s| ms(s.total) - ms(s.pool + s.sql + s.commit));
    if pg {
        stage("wal_init_write", &|s| {
            s.io.as_ref().map_or(0., |io| io.init_ms)
        });
        stage("wal_write", &|s| {
            s.io.as_ref().map_or(0., |io| io.writes_ms)
        });
        stage("wal_sync", &|s| s.io.as_ref().map_or(0., |io| io.sync_ms));
        stage("wal_init_sync", &|s| {
            s.io.as_ref().map_or(0., |io| io.init_sync_ms)
        });
        stage("wal_normal_sync", &|s| {
            s.io.as_ref()
                .map_or(0., |io| (io.sync_ms - io.init_sync_ms).max(0.))
        });
        stage("wal_io", &|s| {
            s.io.as_ref()
                .map_or(0., |io| io.writes_ms + io.init_ms + io.sync_ms)
        });
        let initializations = |rows: &[Sample]| {
            rows.iter()
                .filter(|s| s.io.as_ref().is_some_and(|io| io.init_writes > 0))
                .count()
        };
        println!(
            "{workload:?} wal_syncs={} wal_init_batches={} slowest_1pct_init_batches={}",
            samples
                .iter()
                .filter_map(|s| s.io.as_ref())
                .map(|io| io.syncs)
                .sum::<i64>(),
            initializations(&samples),
            initializations(tail)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wal(syncs: i64) -> Wal {
        Wal {
            pid: 123,
            syncs,
            sync_ms: syncs as f64,
            init_sync_ms: 0.,
            write_ms: 2.0 * syncs as f64,
            init_ms: 0.,
            init_writes: 0,
        }
    }

    fn sample(syncs: i64) -> Sample {
        Sample {
            start_ns: 0,
            pool: Duration::ZERO,
            sql: Duration::ZERO,
            commit: Duration::ZERO,
            total: Duration::ZERO,
            previous: Some(wal(syncs)),
            io: None,
        }
    }

    #[test]
    fn segment_sync_is_a_subset_of_total_wal_sync() {
        let before = Wal {
            init_sync_ms: 2.,
            ..wal(5)
        };
        let after = Wal {
            init_sync_ms: 3.5,
            ..wal(7)
        };
        let io = delta(before, after).unwrap();
        assert_eq!(io.sync_ms, 2.);
        assert_eq!(io.init_sync_ms, 1.5);
        assert!(delta(before, wal(7)).is_err());
    }

    #[test]
    fn wal_deltas_use_the_next_reply_including_the_last_read() {
        let mut rows = [sample(20), sample(23), sample(23)];
        attach_io(&mut rows, wal(24)).unwrap();
        assert_eq!(rows.map(|s| s.io.unwrap().syncs), [3, 0, 1]);
        assert!(delta(wal(23), wal(3)).is_err());
        assert!(delta(wal(3), Wal { pid: 999, ..wal(4) }).is_err());
    }
}
