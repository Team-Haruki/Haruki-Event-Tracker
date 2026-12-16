//! Release benchmark of the writer transaction, including commit and the PostgreSQL LSN.
//! Use a new SQLite file or a disposable, empty PostgreSQL database. Tables are left for inspection.
//! cargo run --release --example write_bench -- sqlite /tmp/fresh.sqlite
//! cargo run --release --example write_bench -- sqlite-wal /tmp/fresh-wal.sqlite
//! HET_BENCH_PG_URL=... cargo run --release --example write_bench -- postgres
//!
//! Append `bulk 300` for three batch sizes or `indexes 48` for WAL per row
//! (sqlite-wal or a dedicated PostgreSQL instance with no concurrent writes).
//! sqlite-wal checkpoints between flushes, outside the timed commit, as the
//! tracker does. Set HET_BENCH_WAL_PAGES to time commit-time checkpoints at
//! that threshold instead.
//! With --features write-timing, use `profile 300` for per-stage timings.
//! Use `profile-small 1200` to isolate 112-row writes from larger batches.

#[path = "write_bench/indexes.rs"]
mod indexes;
#[cfg(feature = "write-timing")]
#[path = "write_bench/profile.rs"]
mod profile;

use indexes::{Layout, LogStart};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use haruki_event_tracker::db::engine::{DatabaseEngine, EngineRole};
use haruki_event_tracker::db::query::batch::{
    EventWriteState, FlushBatch, SampleRow, UserDimRow, WorldBloomSampleRow,
};
use haruki_event_tracker::db::schema::create_event_tables;
use haruki_event_tracker::db::table_name::{TableKind, intern};
use haruki_event_tracker::model::db_config::DbConfig;
use haruki_event_tracker::model::enums::SekaiServerRegion;
use haruki_event_tracker::model::tracker::{PlayerEventRankingRecordSchema, PlayerProfileSchema};
use haruki_event_tracker::privacy::UidAnonymizer;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

const SERVER: SekaiServerRegion = SekaiServerRegion::Jp;
const USERS: i64 = 112;
const FIRST_UID: i64 = 123_456_789_000_000_000;
const WARMUP: usize = 6;

#[derive(Clone, Copy, Debug)]
enum Workload {
    Steady,
    Profiles,
    Coalesced,
    Large,
    Chapter,
    Newcomer,
}

fn profile(event: i64, uid: i64, tick: usize, anon: &UidAnonymizer) -> UserDimRow {
    UserDimRow::from_record(
        SERVER,
        event,
        anon,
        &PlayerEventRankingRecordSchema {
            timestamp: 0,
            user_id: uid.to_string(),
            name: format!("player-{uid}"),
            score: 0,
            rank: 0,
            cheerful_team_id: Some(1),
            profile: PlayerProfileSchema {
                profile_word: Some(format!("{}-{tick}", "ハルキ".repeat(30))),
                ..Default::default()
            },
        },
    )
}

async fn count(engine: &DatabaseEngine, kind: TableKind, event: i64) -> Result<i64> {
    let table = intern(kind, event);
    let row = engine
        .conn()
        .query_one_raw(Statement::from_string(
            engine.backend(),
            format!("SELECT COUNT(*) AS n FROM {table}"),
        ))
        .await?
        .context("missing count")?;
    Ok(row.try_get("", "n")?)
}

async fn run(
    engine: &DatabaseEngine,
    event: i64,
    workload: Workload,
    runs: usize,
    layout: Option<Layout>,
    profiling: bool,
    deferred: bool,
) -> Result<()> {
    #[cfg(feature = "write-timing")]
    let mut timings = Vec::with_capacity(if profiling { runs } else { 0 });
    let chapter = matches!(workload, Workload::Chapter | Workload::Newcomer);
    let samples = match workload {
        Workload::Coalesced => 8,
        Workload::Large => 18,
        _ => 1,
    };
    if let Some(layout) = layout {
        layout.prepare(engine, event).await?;
    } else {
        create_event_tables(engine, SERVER, event, chapter).await?;
    }
    let mut log = None;
    let anon = UidAnonymizer::enabled("synthetic-benchmark");
    let mut state = EventWriteState::new(event);
    let mut elapsed = Vec::with_capacity(runs);
    let mut checkpoints = Vec::new();
    let mut total_rows = 0;
    for tick in 0..WARMUP + runs {
        let mut main = Vec::new();
        let mut world_bloom = Vec::new();
        let mut profiles = HashMap::new();
        for offset in 0..samples {
            let ts = 1_750_000_000 + tick as i64 * samples + offset;
            for rank in 1..=USERS {
                let uid = FIRST_UID + rank;
                if tick == 0 || (matches!(workload, Workload::Profiles) && rank <= 6) {
                    profiles.insert(uid, profile(event, uid, tick, &anon));
                }
                let row = SampleRow {
                    timestamp: ts,
                    uid,
                    score: ts - rank,
                    rank,
                };
                main.push(row);
                if chapter && rank <= 100 {
                    let mut row = row;
                    if matches!(workload, Workload::Newcomer) && rank == 100 {
                        row.uid = FIRST_UID + USERS + tick as i64 + 1;
                        profiles.insert(row.uid, profile(event, row.uid, tick, &anon));
                    }
                    world_bloom.push(WorldBloomSampleRow {
                        row,
                        character_id: 17,
                    });
                }
            }
        }
        let batch = FlushBatch {
            main: &main,
            world_bloom: &world_bloom,
            profiles: &profiles,
        };
        if tick == WARMUP && layout.is_some() {
            log = Some(LogStart::measure(engine).await?);
        }
        let flush = state.flush(engine, batch);
        let (outcome, duration) = match profiling {
            #[cfg(feature = "write-timing")]
            true => {
                let (result, sample) = profile::measure(flush).await?;
                let duration = sample.total;
                if tick >= WARMUP {
                    timings.push(sample);
                }
                (result, duration)
            }
            _ => {
                let start = Instant::now();
                (flush.await?, start.elapsed())
            }
        };
        ensure!(outcome.main_rows == main.len() && outcome.world_bloom_rows == world_bloom.len());
        ensure!(engine.backend() != DatabaseBackend::Postgres || outcome.lsn.is_some());
        if tick >= WARMUP {
            elapsed.push(duration);
            total_rows += main.len() + world_bloom.len();
        }
        if deferred && std::env::var_os("HET_BENCH_SAMPLES").is_some() {
            println!("flush {workload:?} {tick} {}", duration.as_nanos());
        }
        if deferred {
            let start = Instant::now();
            let done = engine.checkpoint_wal_if_due().await?;
            if let Some(checkpoint) = done {
                ensure!(
                    checkpoint.complete(),
                    "checkpoint left frames: {checkpoint:?}"
                );
                if std::env::var_os("HET_BENCH_SAMPLES").is_some() {
                    println!(
                        "checkpoint {workload:?} {tick} {} {}",
                        checkpoint.frames,
                        start.elapsed().as_nanos()
                    );
                }
                if tick >= WARMUP {
                    checkpoints.push(start.elapsed());
                }
            }
        }
    }
    #[cfg(feature = "write-timing")]
    if profiling {
        profile::report(engine, workload, timings).await?;
    }
    let label = if let (Some(layout), Some(log)) = (layout, log) {
        let bytes = log.bytes(engine).await?;
        ensure!(bytes > 0);
        format!(
            "{layout:?} wal_bytes_per_row={:.2}",
            bytes as f64 / total_rows as f64
        )
    } else {
        format!("{workload:?}")
    };
    let ticks = (WARMUP + runs) as i64;
    ensure!(count(engine, TableKind::Event, event).await? == ticks * samples * USERS);
    ensure!(count(engine, TableKind::TimeId, event).await? == ticks * samples);
    let users = USERS
        + if matches!(workload, Workload::Newcomer) {
            ticks
        } else {
            0
        };
    ensure!(count(engine, TableKind::EventUsers, event).await? == users);
    ensure!(state.memo().len() as i64 == users);
    if chapter {
        ensure!(count(engine, TableKind::WorldBloom, event).await? == ticks * 100);
    }
    elapsed.sort_unstable();
    let seconds = elapsed.iter().sum::<Duration>().as_secs_f64();
    let ms = |percent: usize| elapsed[(runs * percent).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    print!(
        "{label} rows/flush={} runs={runs} p50_ms={:.4} p95_ms={:.4} p99_ms={:.4} max_ms={:.4} rows/s={:.0}",
        total_rows / runs,
        ms(50),
        ms(95),
        ms(99),
        ms(100),
        total_rows as f64 / seconds
    );
    if deferred {
        // Untimed above: the tracker runs these after publishing the flush.
        let upkeep = checkpoints.iter().sum::<Duration>().as_secs_f64();
        let max = checkpoints.iter().max().copied().unwrap_or_default();
        print!(
            " checkpoints={} checkpoint_mean_ms={:.4} checkpoint_max_ms={:.4} rows/s_with_checkpoints={:.0}",
            checkpoints.len(),
            upkeep * 1000.0 / checkpoints.len().max(1) as f64,
            max.as_secs_f64() * 1000.0,
            total_rows as f64 / (seconds + upkeep)
        );
    }
    println!();
    Ok(())
}

#[tokio::main(worker_threads = 4)]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .context("specify sqlite <new file>, sqlite-wal <new file> or postgres")?;
    let sqlite_wal = mode == "sqlite-wal";
    let path = match mode.as_str() {
        "sqlite" | "sqlite-wal" => Some(args.next().context("new SQLite file required")?),
        "postgres" => None,
        _ => bail!("expected sqlite, sqlite-wal or postgres"),
    };
    let suite = args.next().unwrap_or_else(|| "default".into());
    let default_runs = match suite.as_str() {
        "default" => 100,
        "bulk" => 300,
        "profile" | "profile-small" => {
            ensure!(
                cfg!(feature = "write-timing"),
                "profile requires --features write-timing"
            );
            if suite == "profile-small" { 1200 } else { 300 }
        }
        "indexes" => {
            ensure!(
                sqlite_wal || path.is_none(),
                "indexes needs sqlite-wal or postgres"
            );
            48
        }
        _ => bail!("unknown suite, use default, bulk, profile, profile-small or indexes"),
    };
    let runs = args
        .next()
        .map(|v| v.parse::<usize>())
        .transpose()?
        .unwrap_or(default_runs);
    ensure!(
        (1..=10000).contains(&runs) && args.next().is_none(),
        "expected 1 to 10000 runs"
    );
    let (dialect, dsn) = if let Some(path) = path {
        ensure!(!path.contains(['?', '#', '%']), "use a plain file path");
        tokio::fs::File::create_new(&path).await?;
        ("sqlite", format!("sqlite://{path}"))
    } else {
        let url = std::env::var("HET_BENCH_PG_URL").context("disposable database required")?;
        ensure!(url.starts_with("postgres://") || url.starts_with("postgresql://"));
        ("postgres", url)
    };
    let engine = DatabaseEngine::connect(
        &DbConfig {
            dialect: dialect.into(),
            dsn,
            sqlite_wal,
            max_open_conns: 1,
            max_idle_conns: 1,
            ..Default::default()
        },
        EngineRole::Writer,
    )
    .await?;
    let profiling = matches!(suite.as_str(), "profile" | "profile-small");
    let inline_checkpoints = std::env::var_os("HET_BENCH_WAL_PAGES").is_some();
    let deferred = sqlite_wal && suite != "indexes" && !inline_checkpoints;
    if engine.backend() == DatabaseBackend::Sqlite {
        let settings = engine
            .conn()
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT journal_mode, synchronous FROM pragma_journal_mode, pragma_synchronous",
            ))
            .await?
            .context("SQLite settings unavailable")?;
        let journal: String = settings.try_get("", "journal_mode")?;
        let sync: i64 = settings.try_get("", "synchronous")?;
        if let Ok(value) = std::env::var("HET_BENCH_WAL_PAGES") {
            let pages = value.parse::<u32>()?;
            ensure!(sqlite_wal && suite != "indexes" && (1..=65536).contains(&pages));
            indexes::scalar(&engine, &format!("PRAGMA wal_autocheckpoint={pages}")).await?;
            // The engine's WAL size cap belongs to the deferred checkpoints.
            indexes::scalar(&engine, "PRAGMA journal_size_limit=-1").await?;
        }
        let pages = indexes::scalar(&engine, "PRAGMA wal_autocheckpoint").await?;
        if let Ok(value) = std::env::var("HET_BENCH_CACHE_KIB") {
            let kib = value.parse::<u32>()?;
            ensure!(sqlite_wal && suite != "indexes" && (1..=65536).contains(&kib));
            engine
                .conn()
                .execute_unprepared(&format!("PRAGMA cache_size=-{kib}"))
                .await?;
        }
        let cache = indexes::scalar(&engine, "PRAGMA cache_size").await?;
        println!(
            "SQLite journal_mode={journal} synchronous={sync} wal_autocheckpoint={pages} cache_size={cache} checkpoints={}",
            if deferred {
                "between-flushes"
            } else {
                "at-commit"
            }
        );
        ensure!(!sqlite_wal || journal == "wal");
        ensure!(sync >= 2, "expected at least FULL synchronization");
    }
    #[cfg(feature = "write-timing")]
    if profiling && engine.backend() == DatabaseBackend::Postgres {
        profile::check_postgres(&engine).await?;
    }
    let event = chrono::Utc::now().timestamp_micros();
    if suite == "indexes" {
        let mut layouts = vec![
            Layout::Primary,
            Layout::Lookup,
            Layout::Paged,
            Layout::Scored,
        ];
        if dialect == "postgres" {
            layouts.extend([Layout::Plain, Layout::Overlap]);
        }
        for (index, layout) in layouts.into_iter().enumerate() {
            run(
                &engine,
                event + index as i64,
                Workload::Coalesced,
                runs,
                Some(layout),
                false,
                false,
            )
            .await?;
        }
    } else {
        use Workload::*;
        let workloads: &[Workload] = if suite == "profile-small" {
            &[Steady]
        } else if suite == "bulk" || profiling {
            &[Steady, Coalesced, Large]
        } else {
            &[Steady, Profiles, Coalesced, Chapter, Newcomer]
        };
        for (index, &workload) in workloads.iter().enumerate() {
            run(
                &engine,
                event + index as i64,
                workload,
                runs,
                None,
                profiling,
                deferred,
            )
            .await?;
        }
    }
    engine.close().await?;
    Ok(())
}
