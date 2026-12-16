//! Transactional batch inserts plus their two helper lookups
//! (Go: `BatchInsertEventRankings`, `BatchInsertWorldBloomRankings`,
//! `batchGetOrCreateTimeIDs`, `batchGetOrCreateUserIDKeys`).
//!
//! One flush is one transaction: the user dimension upsert, the time-id
//! rows and the ranking rows commit together. On PostgreSQL the whole
//! flush — including the post-commit `pg_current_wal_lsn()` the cluster
//! invalidation needs — runs on a single pooled connection through
//! `db::pg_session` (`write_timeout` enforced with a hard close), and on
//! an aligned time table it is one simple-protocol message: `BEGIN`, one
//! statement of data-modifying CTEs (users upsert, time rows, ranking
//! rows), `COMMIT`, the LSN — a single round trip (`postgres::pg_flush_message`).
//! Other dialects (and legacy time tables) use the shared sea-query
//! statement builders inside a transaction.
//!
//! The writer is the only process that writes an event's `users` table,
//! so it remembers what it wrote ([`UserMemo`]): a user whose incoming
//! dimension values match the memo needs neither the read-back nor the
//! upsert, and its `user_id_key` comes from memory.

mod postgres;
#[cfg(test)]
mod tests;
mod time_ids;
mod users;

use self::postgres::flush_on_postgres;
use self::time_ids::{resolve_time_ids, sample_timestamps};
pub use self::users::{UserDimRow, UserMemo, UserMemoEntry, batch_upsert_event_users};
use self::users::{batch_get_or_create_user_id_keys, collect_users, parse_uid};
use std::collections::HashMap;

use sea_orm::sea_query::{Alias, InsertStatement, OnConflict, Query};
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, TransactionTrait};

use crate::db::engine::DatabaseEngine;
use crate::db::entity::{event, world_bloom};
use crate::db::table_name::{TableKind, intern};
use crate::model::enums::SekaiServerRegion;
use crate::model::tracker::{
    PlayerEventRankingRecordSchema, PlayerState, PlayerWorldBloomRankingRecordSchema, WorldBloomKey,
};
use crate::privacy::UidAnonymizer;

/// Profile inserts bind up to 14 values per user.
const INSERT_CHUNK: usize = 500;
/// Up to 10,240 binds for a chapter insert (bundled SQLite allows 32,766).
/// Keep the usual 2,000-row tracker flush in one SQLite worker request per table.
const SAMPLE_CHUNK: usize = 2048;

/// One ranking row as the tracker buffers it: the four stored columns and
/// nothing else, so a backlog costs 32 bytes per row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleRow {
    pub timestamp: i64,
    pub uid: i64,
    pub score: i64,
    pub rank: i64,
}

impl SampleRow {
    pub fn from_record(r: &PlayerEventRankingRecordSchema) -> Result<Self, DbErr> {
        Ok(Self {
            timestamp: r.timestamp,
            uid: parse_uid(&r.user_id)?,
            score: r.score,
            rank: r.rank,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorldBloomSampleRow {
    pub row: SampleRow,
    pub character_id: i64,
}

/// The rows of one flush plus the dimension values they need. `profiles`
/// holds the newest values per uid for every user whose stored row may
/// differ from what the memo holds; a uid absent from it must be in the
/// memo (its key is taken from there and the users table is not touched).
/// The map may be a superset of the users the rows reference.
#[derive(Debug, Clone, Copy)]
pub struct FlushBatch<'a> {
    pub main: &'a [SampleRow],
    pub world_bloom: &'a [WorldBloomSampleRow],
    pub profiles: &'a HashMap<i64, UserDimRow>,
}

impl FlushBatch<'_> {
    pub fn is_empty(&self) -> bool {
        self.main.is_empty() && self.world_bloom.is_empty()
    }

    /// Pending profiles can include users from later chunks. Only take
    /// those referenced here. A warm flush usually has no profiles at all.
    fn offered_users(&self) -> HashMap<i64, &UserDimRow> {
        if self.profiles.is_empty() {
            return HashMap::new();
        }
        let mut users = HashMap::with_capacity(
            self.profiles
                .len()
                .min(self.main.len() + self.world_bloom.len()),
        );
        for uid in self
            .main
            .iter()
            .map(|r| r.uid)
            .chain(self.world_bloom.iter().map(|r| r.row.uid))
        {
            if let Some(info) = self.profiles.get(&uid) {
                users.insert(uid, info);
                if users.len() == self.profiles.len() {
                    break;
                }
            }
        }
        users
    }
}

/// Rows a flush wrote, per table, and (PostgreSQL) the WAL position right
/// after its commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlushOutcome {
    pub main_rows: usize,
    pub world_bloom_rows: usize,
    pub lsn: Option<String>,
}

impl FlushOutcome {
    pub fn wrote_rows(&self) -> bool {
        self.main_rows > 0 || self.world_bloom_rows > 0
    }
}

#[tracing::instrument(skip(engine, anonymizer, records), fields(event_id, n = records.len()))]
pub async fn batch_insert_event_rankings(
    engine: &DatabaseEngine,
    server: SekaiServerRegion,
    event_id: i64,
    anonymizer: &UidAnonymizer,
    records: &[PlayerEventRankingRecordSchema],
) -> Result<(), DbErr> {
    batch_insert_flush(
        engine,
        server,
        event_id,
        anonymizer,
        records,
        &[],
        &mut HashMap::new(),
        &mut UserMemo::default(),
    )
    .await
    .map(|_| ())
}

#[tracing::instrument(skip(engine, anonymizer, records, prev_state, memo), fields(event_id, n = records.len()))]
pub async fn batch_insert_world_bloom_rankings(
    engine: &DatabaseEngine,
    server: SekaiServerRegion,
    event_id: i64,
    anonymizer: &UidAnonymizer,
    records: &[PlayerWorldBloomRankingRecordSchema],
    prev_state: &mut HashMap<WorldBloomKey, PlayerState>,
    memo: &mut UserMemo,
) -> Result<usize, DbErr> {
    batch_insert_flush(
        engine,
        server,
        event_id,
        anonymizer,
        &[],
        records,
        prev_state,
        memo,
    )
    .await
    .map(|outcome| outcome.world_bloom_rows)
}

/// One writer's committed state for one event. A chapter key can only
/// enter this map together with a memo entry, and neither is evicted.
pub struct EventWriteState {
    event_id: i64,
    chapters: HashMap<WorldBloomKey, PlayerState>,
    memo: UserMemo,
}

impl EventWriteState {
    pub fn new(event_id: i64) -> Self {
        Self {
            event_id,
            chapters: HashMap::new(),
            memo: UserMemo::default(),
        }
    }

    pub fn event_id(&self) -> i64 {
        self.event_id
    }

    pub fn memo(&self) -> &UserMemo {
        &self.memo
    }

    pub(crate) fn chapter(&self, uid: i64, character_id: i64) -> Option<&PlayerState> {
        self.chapters.get(&WorldBloomKey {
            user_id_key: self.memo.user_id_key(uid)?,
            character_id,
        })
    }

    pub(crate) async fn refresh_profiles(
        &mut self,
        engine: &DatabaseEngine,
        server: SekaiServerRegion,
        anonymizer: &UidAnonymizer,
        records: &[PlayerEventRankingRecordSchema],
    ) -> Result<(), DbErr> {
        batch_upsert_event_users(
            engine,
            server,
            self.event_id,
            anonymizer,
            records,
            &mut self.memo,
        )
        .await
    }

    /// Like [`flush_batch`], retaining both baselines across successful commits.
    pub async fn flush(
        &mut self,
        engine: &DatabaseEngine,
        batch: FlushBatch<'_>,
    ) -> Result<FlushOutcome, DbErr> {
        flush_batch_with(
            engine,
            self.event_id,
            batch,
            &mut self.chapters,
            &mut self.memo,
            PgFlushMode::Tracked,
        )
        .await
    }
}

struct FlushInput<'a> {
    event_id: i64,
    batch: FlushBatch<'a>,
    prev_state: &'a HashMap<WorldBloomKey, PlayerState>,
    memo: &'a UserMemo,
}

/// What a committed flush hands back to the caller's in-memory state.
struct FlushWrite {
    outcome: FlushOutcome,
    running: HashMap<WorldBloomKey, PlayerState>,
    learned: Vec<(i64, UserMemoEntry)>,
}

/// Record-shaped entry to [`flush_batch`]: every record's dimension values
/// are offered as the profile (newest sample per user wins, see
/// [`collect_users`]), so nothing is assumed about the memo.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    skip(engine, anonymizer, main, world_bloom, prev_state, memo),
    fields(event_id, main = main.len(), world_bloom = world_bloom.len())
)]
pub async fn batch_insert_flush(
    engine: &DatabaseEngine,
    server: SekaiServerRegion,
    event_id: i64,
    anonymizer: &UidAnonymizer,
    main: &[PlayerEventRankingRecordSchema],
    world_bloom: &[PlayerWorldBloomRankingRecordSchema],
    prev_state: &mut HashMap<WorldBloomKey, PlayerState>,
    memo: &mut UserMemo,
) -> Result<FlushOutcome, DbErr> {
    if main.is_empty() && world_bloom.is_empty() {
        return Ok(FlushOutcome::default());
    }
    let (main_rows, wl_rows, profiles) =
        record_batch(server, event_id, anonymizer, main, world_bloom)?;
    flush_batch(
        engine,
        event_id,
        FlushBatch {
            main: &main_rows,
            world_bloom: &wl_rows,
            profiles: &profiles,
        },
        prev_state,
        memo,
    )
    .await
}

/// The owned parts of a [`FlushBatch`]: compact rows and profiles.
type RecordBatch = (
    Vec<SampleRow>,
    Vec<WorldBloomSampleRow>,
    HashMap<i64, UserDimRow>,
);

/// The owned parts of a [`FlushBatch`] for record-shaped input: compact
/// rows and every user's newest dimension values.
fn record_batch(
    server: SekaiServerRegion,
    event_id: i64,
    anonymizer: &UidAnonymizer,
    main: &[PlayerEventRankingRecordSchema],
    world_bloom: &[PlayerWorldBloomRankingRecordSchema],
) -> Result<RecordBatch, DbErr> {
    let profiles = collect_users(
        server,
        event_id,
        anonymizer,
        main.iter().chain(world_bloom.iter().map(|r| &r.base)),
    )?;
    let main_rows = main
        .iter()
        .map(SampleRow::from_record)
        .collect::<Result<Vec<_>, _>>()?;
    let wl_rows = world_bloom
        .iter()
        .map(|r| {
            Ok(WorldBloomSampleRow {
                row: SampleRow::from_record(&r.base)?,
                character_id: r.character_id,
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()?;
    Ok((main_rows, wl_rows, profiles))
}

/// Writes one tracker flush — main and World Bloom rows of every sample in
/// `batch` — in a single transaction, so a reader (or a streaming replica)
/// sees either none of it or all of it: never a sample with only some of
/// its rank moves, and never main rows without the chapter rows sampled
/// with them. The tracker only ever hands over whole samples.
///
/// World Bloom rows are diffed against `prev_state` first (a no-change
/// batch writes nothing), and the state only advances after the commit (a
/// failed flush retries the same diff; the inserts' DO NOTHING dedups any
/// rows that already landed). `running` advances per record within the
/// batch: a coalesced flush can carry several samples for one
/// `(user, chapter)`, and a value that oscillates back to the pre-batch
/// state is still a real trace point. `memo` likewise learns the users
/// rows only once they are committed.
///
/// On PostgreSQL the flush is bounded by the engine's `write_timeout`; a
/// timed-out flush surfaces as an error and is safe to retry.
pub async fn flush_batch(
    engine: &DatabaseEngine,
    event_id: i64,
    batch: FlushBatch<'_>,
    prev_state: &mut HashMap<WorldBloomKey, PlayerState>,
    memo: &mut UserMemo,
) -> Result<FlushOutcome, DbErr> {
    flush_batch_with(engine, event_id, batch, prev_state, memo, PgFlushMode::Auto).await
}

/// How a PostgreSQL flush reaches the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PgFlushMode {
    /// Caller-supplied baselines may have different lifetimes.
    Auto,
    /// EventWriteState owns both baselines for their entire lifetime.
    Tracked,
    /// The shared statement builders inside `BEGIN`/`COMMIT`, one round
    /// trip per statement — what every other dialect runs. Forced by the
    /// equivalence tests.
    #[cfg_attr(not(test), allow(dead_code))]
    Statements,
}

#[tracing::instrument(
    name = "flush_batch", skip_all,
    fields(event_id, main = batch.main.len(), world_bloom = batch.world_bloom.len())
)]
async fn flush_batch_with(
    engine: &DatabaseEngine,
    event_id: i64,
    batch: FlushBatch<'_>,
    prev_state: &mut HashMap<WorldBloomKey, PlayerState>,
    memo: &mut UserMemo,
    mode: PgFlushMode,
) -> Result<FlushOutcome, DbErr> {
    if batch.is_empty() {
        return Ok(FlushOutcome::default());
    }
    let input = FlushInput {
        event_id,
        batch,
        prev_state,
        memo,
    };
    let written = match engine.backend() {
        DatabaseBackend::Postgres => flush_on_postgres(engine, &input, mode).await?,
        _ => {
            #[cfg(feature = "write-timing")]
            crate::db::write_timing::acquiring();
            let tx = engine.conn().begin().await?;
            match write_flush(&tx, engine, &input).await {
                Ok(written) => {
                    #[cfg(feature = "write-timing")]
                    let commit = std::time::Instant::now();
                    tx.commit().await?;
                    #[cfg(feature = "write-timing")]
                    crate::db::write_timing::committed(commit.elapsed());
                    written
                }
                Err(err) => {
                    tx.rollback().await?;
                    return Err(err);
                }
            }
        }
    };

    memo.absorb(written.learned);
    prev_state.extend(written.running);
    Ok(written.outcome)
}

/// Every statement of one flush, in order, on `conn` — sea-orm's
/// transaction handle or the PostgreSQL writer session between its
/// `BEGIN` and `COMMIT`.
async fn write_flush<C: ConnectionTrait>(
    conn: &C,
    engine: &DatabaseEngine,
    input: &FlushInput<'_>,
) -> Result<FlushWrite, DbErr> {
    let backend = engine.backend();
    let event_id = input.event_id;
    let time_tbl = intern(TableKind::TimeId, event_id);
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let event_tbl = intern(TableKind::Event, event_id);
    let wl_tbl = intern(TableKind::WorldBloom, event_id);

    let batch = input.batch;
    let users = batch.offered_users();
    let resolved =
        batch_get_or_create_user_id_keys(conn, backend, users_tbl, &users, input.memo).await?;

    let user_key = |uid: i64| {
        resolved
            .keys
            .get(&uid)
            .copied()
            .or_else(|| input.memo.user_id_key(uid))
            .ok_or_else(|| DbErr::Custom("missing user_id_key lookup".into()))
    };

    let mut main_rows: Vec<(i64, i64, i64, i64)> = Vec::with_capacity(batch.main.len());
    for r in batch.main {
        main_rows.push((r.timestamp, user_key(r.uid)?, r.score, r.rank));
    }
    let mut wl_rows = Vec::with_capacity(batch.world_bloom.len());
    let mut running: HashMap<WorldBloomKey, PlayerState> = HashMap::new();
    for r in batch.world_bloom {
        let user_key = user_key(r.row.uid)?;
        let key = WorldBloomKey {
            user_id_key: user_key,
            character_id: r.character_id,
        };
        let last = running
            .get(&key)
            .copied()
            .or_else(|| input.prev_state.get(&key).copied());
        if last.is_none_or(|p| p.score != r.row.score || p.rank != r.row.rank) {
            wl_rows.push((
                r.row.timestamp,
                user_key,
                r.character_id,
                r.row.score,
                r.row.rank,
            ));
            running.insert(
                key,
                PlayerState {
                    score: r.row.score,
                    rank: r.row.rank,
                },
            );
        }
    }
    if main_rows.is_empty() && wl_rows.is_empty() {
        return Ok(FlushWrite {
            outcome: FlushOutcome::default(),
            running,
            learned: resolved.learned,
        });
    }
    let outcome = FlushOutcome {
        main_rows: main_rows.len(),
        world_bloom_rows: wl_rows.len(),
        lsn: None,
    };
    let timestamps = sample_timestamps(
        main_rows
            .iter()
            .map(|row| row.0)
            .chain(wl_rows.iter().map(|row| row.0)),
    );
    let time_ids = resolve_time_ids(conn, engine, event_id, time_tbl, &timestamps).await?;

    let ranking_chunk = match backend {
        DatabaseBackend::Sqlite => SAMPLE_CHUNK,
        _ => INSERT_CHUNK,
    };
    for chunk in main_rows.chunks(ranking_chunk) {
        let mut ins = Query::insert();
        ins.into_table(Alias::new(event_tbl)).columns([
            event::Column::TimeId,
            event::Column::UserIdKey,
            event::Column::Score,
            event::Column::Rank,
        ]);
        for (ts, user_key, score, rank) in chunk {
            ins.values_panic([
                time_ids.get(*ts)?.into(),
                (*user_key).into(),
                (*score).into(),
                (*rank).into(),
            ]);
        }
        ins.on_conflict(
            OnConflict::columns([event::Column::TimeId, event::Column::UserIdKey])
                .do_nothing_on([event::Column::TimeId, event::Column::UserIdKey])
                .to_owned(),
        );
        insert_rankings(conn, engine, &ins).await?;
    }

    for chunk in wl_rows.chunks(ranking_chunk) {
        let mut ins = Query::insert();
        ins.into_table(Alias::new(wl_tbl)).columns([
            world_bloom::Column::TimeId,
            world_bloom::Column::UserIdKey,
            world_bloom::Column::CharacterId,
            world_bloom::Column::Score,
            world_bloom::Column::Rank,
        ]);
        for (ts, user_key, character_id, score, rank) in chunk {
            ins.values_panic([
                time_ids.get(*ts)?.into(),
                (*user_key).into(),
                (*character_id).into(),
                (*score).into(),
                (*rank).into(),
            ]);
        }
        ins.on_conflict(
            OnConflict::columns([
                world_bloom::Column::TimeId,
                world_bloom::Column::UserIdKey,
                world_bloom::Column::CharacterId,
            ])
            .do_nothing_on([
                world_bloom::Column::TimeId,
                world_bloom::Column::UserIdKey,
                world_bloom::Column::CharacterId,
            ])
            .to_owned(),
        );
        insert_rankings(conn, engine, &ins).await?;
    }
    Ok(FlushWrite {
        outcome,
        running,
        learned: resolved.learned,
    })
}

/// Only inside write_flush: FAIL can leave a partial statement in the
/// transaction. Any error rolls back the entire flush before returning.
/// The explicit primary-key DO NOTHING still handles retries.
async fn insert_rankings<C: ConnectionTrait>(
    conn: &C,
    engine: &DatabaseEngine,
    insert: &InsertStatement,
) -> Result<(), DbErr> {
    if !engine.sqlite_wal {
        conn.execute(insert).await?;
        return Ok(());
    }
    // SeaQuery has no SQLite OR FAIL option. Avoid a per-statement rollback
    // journal, retaining the builder's identifiers, binds and conflict target.
    let mut stmt = DatabaseBackend::Sqlite.build(insert);
    if !stmt.sql.starts_with("INSERT INTO ") {
        return Err(DbErr::Custom(
            "ranking insert no longer starts with INSERT INTO".into(),
        ));
    }
    stmt.sql.insert_str("INSERT".len(), " OR FAIL");
    conn.execute_raw(stmt).await?;
    Ok(())
}
