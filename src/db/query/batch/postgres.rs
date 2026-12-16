use super::WorldBloomSampleRow;
use super::{
    FlushInput, FlushOutcome, FlushWrite, PgFlushMode, UserDimRow, UserMemoEntry, parse_uid,
    sample_timestamps, write_flush,
};
use crate::db::engine::DatabaseEngine;
use crate::db::pg_session::{PgSession, with_writer_session};
use crate::db::query::alignment::time_ids_are_timestamps;
use crate::db::table_name::{TableKind, intern};
use crate::model::tracker::{PlayerState, WorldBloomKey};
use sea_orm::DbErr;
use std::collections::HashMap;

/// The PostgreSQL flush, on one pooled connection under `write_timeout`.
///
/// On an aligned time table the whole flush is one simple-protocol
/// message ([`pg_flush_message`]): `BEGIN` with the server-side timeouts,
/// one statement whose data-modifying CTEs upsert the users, insert the
/// time rows and the ranking rows, `COMMIT`, and the WAL position — one
/// round trip. A legacy table (or a World Bloom batch that needs keys
/// the memo lacks to diff against `prev_state`) takes the statement
/// path: the shared builders between `BEGIN` and `COMMIT` + LSN.
///
/// Either way a failure rolls back on the same connection; if the
/// rollback itself fails the connection is discarded.
pub(super) async fn flush_on_postgres(
    engine: &DatabaseEngine,
    input: &FlushInput<'_>,
    mode: PgFlushMode,
) -> Result<FlushWrite, DbErr> {
    if single_message_applies(engine, input, mode).await? {
        return flush_on_postgres_message(engine, input).await;
    }
    flush_on_postgres_statements(engine, input).await
}

/// With paired baselines an unknown UID cannot have a committed chapter
/// entry. Independent baselines need a key lookup before diffing that UID.
async fn single_message_applies(
    engine: &DatabaseEngine,
    input: &FlushInput<'_>,
    mode: PgFlushMode,
) -> Result<bool, DbErr> {
    if mode == PgFlushMode::Statements {
        return Ok(false);
    }
    let event_id = input.event_id;
    let aligned = time_ids_are_timestamps(engine, engine.conn(), event_id).await?;
    if !aligned {
        return Ok(false);
    }
    Ok(mode == PgFlushMode::Tracked
        || input.prev_state.is_empty()
        || input
            .batch
            .world_bloom
            .iter()
            .all(|r| input.memo.user_id_key(r.row.uid).is_some()))
}

/// One round trip: the message from [`pg_flush_message`], then the
/// returned users rows (keys of the users just upserted) and the LSN.
async fn flush_on_postgres_message(
    engine: &DatabaseEngine,
    input: &FlushInput<'_>,
) -> Result<FlushWrite, DbErr> {
    let plan = pg_flush_message(input, engine.write_timeout())?;
    let Some(sql) = plan.sql else {
        return Ok(FlushWrite {
            outcome: FlushOutcome::default(),
            running: HashMap::new(),
            learned: Vec::new(),
        });
    };
    let rows = with_writer_session(engine, |session| async move {
        match session.query_simple(sql).await {
            Ok(rows) => Ok(rows),
            Err(err) => {
                session.rollback_or_mark_broken().await;
                Err(err)
            }
        }
    })
    .await?;
    #[cfg(feature = "write-timing")]
    let rows = crate::db::write_timing::parse_reply(rows)?;
    plan.bookkeeping.complete(input, rows)
}

/// The statement path: `BEGIN` with the server-side timeouts, every
/// statement, then `COMMIT` and the WAL position in one round trip.
async fn flush_on_postgres_statements(
    engine: &DatabaseEngine,
    input: &FlushInput<'_>,
) -> Result<FlushWrite, DbErr> {
    let begin = begin_sql(engine.write_timeout());
    with_writer_session(engine, |session| async move {
        if let Err(err) = session.execute_simple(begin).await {
            session.rollback_or_mark_broken().await;
            return Err(err);
        }
        let mut written = match write_flush(&*session, engine, input).await {
            Ok(written) => written,
            Err(err) => {
                session.rollback_or_mark_broken().await;
                return Err(err);
            }
        };
        match commit_and_read_lsn(&session).await {
            Ok(lsn) => {
                written.outcome.lsn = lsn;
                Ok(written)
            }
            Err(err) => {
                session.rollback_or_mark_broken().await;
                Err(err)
            }
        }
    })
    .await
}

/// `BEGIN` plus, when a write timeout is configured, the matching
/// server-side caps for this transaction only: a runaway statement is
/// cancelled, and a session left idle mid-transaction (client stalled or
/// gone) is terminated so its locks don't outlive the client-side timeout.
/// Transaction-local so init-time DDL on big legacy tables is unaffected.
fn begin_sql(write_timeout: Option<std::time::Duration>) -> String {
    match write_timeout {
        Some(limit) => {
            let ms = limit.as_millis().max(1);
            format!(
                "BEGIN; SET LOCAL statement_timeout = {ms}; \
                 SET LOCAL idle_in_transaction_session_timeout = {ms}"
            )
        }
        None => "BEGIN".into(),
    }
}

/// Commit and read the flushed WAL position in the same round trip: the
/// `SELECT` runs after `COMMIT` returned on this backend, so the position
/// covers the commit record (default `synchronous_commit`).
async fn commit_and_read_lsn(session: &PgSession) -> Result<Option<String>, DbErr> {
    let rows = session
        .query_simple("COMMIT; SELECT pg_current_wal_lsn()::text AS lsn".into())
        .await?;
    rows.last()
        .map(|row| row.try_get::<String>("", "lsn"))
        .transpose()
}

/// The single-message plan: `sql` is `None` when the flush has nothing to
/// write (every World Bloom row deduped and no user to upsert).
struct PgFlushPlan {
    sql: Option<String>,
    bookkeeping: PgFlushBookkeeping,
}

/// What the client must remember to turn the message's reply into a
/// [`FlushWrite`]: the users it upserted (their keys and resolved team
/// come back in the `RETURNING` rows), and the
/// World Bloom state it wrote keyed by uid (the keys of new users are
/// only known afterwards).
struct PgFlushBookkeeping {
    upserted: Vec<i64>,
    use_unique_ids: bool,
    running_by_uid: HashMap<(i64, i64), PlayerState>,
    outcome: FlushOutcome,
}

impl PgFlushBookkeeping {
    fn complete(
        mut self,
        input: &FlushInput<'_>,
        mut rows: Vec<sea_orm::QueryResult>,
    ) -> Result<FlushWrite, DbErr> {
        let lsn = rows
            .pop()
            .map(|row| row.try_get::<String>("", "lsn"))
            .transpose()?;
        let mut returned: HashMap<i64, (i64, Option<i64>)> = HashMap::with_capacity(rows.len());
        for row in rows {
            let uid = parse_uid(&row.try_get::<String>("", "user_id")?)?;
            let key = row.try_get::<i64>("", "user_id_key")?;
            let team = row.try_get::<Option<i64>>("", "cheerful_team_id")?;
            returned.insert(uid, (key, team));
        }
        let mut learned = Vec::with_capacity(self.upserted.len());
        for uid in &self.upserted {
            let Some(&(key, cheerful_team_id)) = returned.get(uid) else {
                return Err(DbErr::Custom(
                    "users upsert omitted a requested user".into(),
                ));
            };
            let info = &input.batch.profiles[uid];
            learned.push((
                *uid,
                UserMemoEntry {
                    user_id_key: key,
                    name: info.name.clone(),
                    cheerful_team_id,
                    unique_id: self
                        .use_unique_ids
                        .then(|| info.unique_id.clone())
                        .flatten(),
                    profile_hash: Some(info.profile_hash),
                },
            ));
        }
        let mut running = HashMap::with_capacity(self.running_by_uid.len());
        for ((uid, character_id), state) in self.running_by_uid {
            let Some(user_id_key) = returned
                .get(&uid)
                .map(|row| row.0)
                .or_else(|| input.memo.user_id_key(uid))
            else {
                return Err(DbErr::Custom("missing user_id_key lookup".into()));
            };
            running.insert(
                WorldBloomKey {
                    user_id_key,
                    character_id,
                },
                state,
            );
        }
        self.outcome.lsn = lsn;
        Ok(FlushWrite {
            outcome: self.outcome,
            running,
            learned,
        })
    }
}

/// Build the flush as one simple-protocol message:
///
/// ```text
/// BEGIN; SET LOCAL statement_timeout ...;
/// WITH u AS (INSERT INTO users ... SELECT * FROM unnest(...)
///            ON CONFLICT (user_id) DO UPDATE ... RETURNING ...),
///      t AS (INSERT INTO time_id ... FROM unnest(...) ON CONFLICT DO NOTHING),
///      e AS (INSERT INTO event ... FROM (SELECT unnest(...), ...) r LEFT JOIN u ...
///            ON CONFLICT DO NOTHING),
///      w AS (... world bloom ...)
/// SELECT user_id, user_id_key, cheerful_team_id FROM u;
/// COMMIT; SELECT pg_current_wal_lsn()
/// ```
///
/// Values are inlined as literals (integer arrays, `E'...'` strings)
/// because the extended protocol cannot put `COMMIT` and the post-commit
/// LSN read in the same round trip as a bound statement; the message is
/// planned per flush, which costs well under a millisecond. Everything
/// the old path did is preserved: the users upsert never overwrites a
/// stored `cheerful_team_id` with NULL (`COALESCE`), a row of a user the
/// memo does not know gets its key from the upsert's `RETURNING` through
/// the `LEFT JOIN u`, the time rows are `time_id = timestamp`, and every
/// ranking insert is `ON CONFLICT DO NOTHING` so a retry after a lost
/// reply is harmless.
fn pg_flush_message(
    input: &FlushInput<'_>,
    write_timeout: Option<std::time::Duration>,
) -> Result<PgFlushPlan, DbErr> {
    let batch = input.batch;
    let event_id = input.event_id;
    let offered = batch.offered_users();
    let use_unique_ids = offered.values().any(|u| u.unique_id.is_some());
    let mut upserted: Vec<i64> = offered
        .iter()
        .filter_map(|(&uid, info)| input.memo.current_key(uid, info).is_none().then_some(uid))
        .collect();
    upserted.sort_unstable();

    // World Bloom diff, mirroring `write_flush`: a user without a key is
    // new to this writer and cannot be in `prev_state` (the caller checked
    // `single_message_applies`), so its rows are always changed.
    let mut running_by_uid: HashMap<(i64, i64), PlayerState> = HashMap::new();
    let mut wl_rows: Vec<&WorldBloomSampleRow> = Vec::new();
    for r in batch.world_bloom {
        let uid = r.row.uid;
        let last = running_by_uid
            .get(&(uid, r.character_id))
            .copied()
            .or_else(|| {
                let user_id_key = input.memo.user_id_key(uid)?;
                input
                    .prev_state
                    .get(&WorldBloomKey {
                        user_id_key,
                        character_id: r.character_id,
                    })
                    .copied()
            });
        if last.is_none_or(|p| p.score != r.row.score || p.rank != r.row.rank) {
            wl_rows.push(r);
            running_by_uid.insert(
                (uid, r.character_id),
                PlayerState {
                    score: r.row.score,
                    rank: r.row.rank,
                },
            );
        }
    }
    let outcome = FlushOutcome {
        main_rows: batch.main.len(),
        world_bloom_rows: wl_rows.len(),
        lsn: None,
    };
    let bookkeeping = PgFlushBookkeeping {
        upserted,
        use_unique_ids,
        running_by_uid,
        outcome,
    };
    let upserted = &bookkeeping.upserted;
    if batch.main.is_empty() && wl_rows.is_empty() && upserted.is_empty() {
        return Ok(PgFlushPlan {
            sql: None,
            bookkeeping,
        });
    }

    let mut sql = begin_sql(write_timeout);
    #[cfg(feature = "write-timing")]
    crate::db::write_timing::stamp(&mut sql);
    sql.push_str("; WITH ");
    if !upserted.is_empty() {
        users_upsert_cte(
            &mut sql,
            intern(TableKind::EventUsers, event_id),
            upserted,
            &offered,
            use_unique_ids,
        )?;
    }
    if !batch.main.is_empty() || !wl_rows.is_empty() {
        if !upserted.is_empty() {
            sql.push_str(", ");
        }
        let timestamps = sample_timestamps(
            batch
                .main
                .iter()
                .map(|r| r.timestamp)
                .chain(wl_rows.iter().map(|r| r.row.timestamp)),
        );
        let table = quote(intern(TableKind::TimeId, event_id));
        sql.push_str(&format!(
            r#"t AS (INSERT INTO {table} ("time_id", "timestamp", "status") "#
        ));
        let single = if let [ts] = timestamps.as_slice() {
            sql.push_str(&format!("VALUES ({ts}, {ts}, 0)"));
            Some(*ts)
        } else {
            sql.push_str("SELECT ts, ts, 0 FROM unnest(");
            push_int_array(&mut sql, timestamps.iter().copied().map(Some));
            sql.push_str(") AS ts");
            None
        };
        sql.push_str(r#" ON CONFLICT ("timestamp") DO NOTHING)"#);
        if !batch.main.is_empty() {
            let as_cte = !wl_rows.is_empty() || !upserted.is_empty();
            ranking_insert(&mut sql, input, single, None, as_cte)?;
        }
        if !wl_rows.is_empty() {
            ranking_insert(
                &mut sql,
                input,
                single,
                Some(&wl_rows),
                !upserted.is_empty(),
            )?;
        }
    }
    if !upserted.is_empty() {
        sql.push_str(" SELECT user_id, user_id_key, cheerful_team_id FROM u");
    }
    #[cfg(feature = "write-timing")]
    crate::db::write_timing::stamp(&mut sql);
    sql.push_str("; COMMIT; SELECT pg_current_wal_lsn()::text AS lsn");
    #[cfg(feature = "write-timing")]
    crate::db::write_timing::finish(&mut sql);
    Ok(PgFlushPlan {
        sql: Some(sql),
        bookkeeping,
    })
}

/// A profile change does not change its database key. Only tables with
/// genuinely unresolved keys need a UID array and a join to RETURNING.
fn ranking_insert(
    sql: &mut String,
    input: &FlushInput<'_>,
    single_time: Option<i64>,
    chapters: Option<&[&WorldBloomSampleRow]>,
    as_cte: bool,
) -> Result<(), DbErr> {
    let (name, kind, primary_key, extra) = if chapters.is_some() {
        (
            "w",
            TableKind::WorldBloom,
            r#""time_id", "user_id_key", "character_id""#,
            "r.character_id, ",
        )
    } else {
        ("e", TableKind::Event, r#""time_id", "user_id_key""#, "")
    };
    let main = if chapters.is_some() {
        &[][..]
    } else {
        input.batch.main
    };
    let rows = main
        .iter()
        .chain(chapters.unwrap_or_default().iter().map(|w| &w.row));
    let mut joined = false;
    let mut keys = Vec::with_capacity(rows.size_hint().0);
    for row in rows.clone() {
        let key = input.memo.user_id_key(row.uid);
        if key.is_none() {
            if !input.batch.profiles.contains_key(&row.uid) {
                return Err(DbErr::Custom("missing user_id_key lookup".into()));
            }
            joined = true;
        }
        keys.push(key);
    }
    let table = quote(intern(kind, input.event_id));
    // When no user keys need returning, the last INSERT is the primary
    // statement. The other inserts still run in the same WITH statement.
    if as_cte {
        sql.push_str(&format!(", {name} AS ("));
    } else {
        sql.push(' ');
    }
    sql.push_str(&format!(
        r#"INSERT INTO {table} ({primary_key}, "score", "rank") "#
    ));
    if joined {
        sql.push_str(&format!(
            "SELECT r.ts, COALESCE(r.key, u.user_id_key), {extra}r.score, r.rank FROM ("
        ));
    }
    // ProjectSet streams equal-length arrays in lockstep. A multi-argument
    // FROM unnest would materialize the columns in a Function Scan.
    sql.push_str("SELECT ");
    if let Some(ts) = single_time {
        sql.push_str(&ts.to_string());
    } else {
        expand_array(sql, rows.clone().map(|r| Some(r.timestamp)));
    }
    sql.push_str(", ");
    expand_array(sql, keys.into_iter());
    if joined {
        sql.push_str(", ");
        expand_array(sql, rows.clone().map(|r| Some(r.uid)));
    }
    if let Some(wl) = chapters {
        sql.push_str(", ");
        expand_array(sql, wl.iter().map(|r| Some(r.character_id)));
    }
    sql.push_str(", ");
    expand_array(sql, rows.clone().map(|r| Some(r.score)));
    sql.push_str(", ");
    expand_array(sql, rows.map(|r| Some(r.rank)));
    if joined {
        sql.push_str(") AS r(ts, key, uid, ");
        if chapters.is_some() {
            sql.push_str("character_id, ");
        }
        sql.push_str("score, rank) LEFT JOIN u ON u.user_id = r.uid::text");
    }
    sql.push_str(&format!(" ON CONFLICT ({primary_key}) DO NOTHING"));
    if as_cte {
        sql.push(')');
    }
    Ok(())
}

fn expand_array(sql: &mut String, values: impl Iterator<Item = Option<i64>>) {
    sql.push_str("unnest(");
    push_int_array(sql, values);
    sql.push(')');
}

/// `u AS (INSERT INTO users AS tbl (...) SELECT * FROM unnest(...) ON
/// CONFLICT (user_id) DO UPDATE SET ... RETURNING ...)`.
fn users_upsert_cte(
    u: &mut String,
    table: &str,
    upserted: &[i64],
    offered: &HashMap<i64, &UserDimRow>,
    use_unique_ids: bool,
) -> Result<(), DbErr> {
    let mut columns: Vec<&str> = vec![
        "user_id",
        "name",
        "cheerful_team_id",
        "card_id",
        "card_level",
        "card_master_rank",
        "card_special_training_status",
        "card_default_image",
        "profile_word",
        "profile_honors_json",
        "honor_missions_json",
        "player_frames_json",
        "profile_hash",
    ];
    if use_unique_ids {
        columns.push("unique_id");
    }
    let quoted: Vec<String> = columns.iter().map(|c| quote(c)).collect();
    u.push_str(&format!(
        "u AS (INSERT INTO {} AS tbl ({}) SELECT * FROM unnest(",
        quote(table),
        quoted.join(", ")
    ));
    let rows: Vec<&UserDimRow> = upserted.iter().map(|uid| offered[uid]).collect();
    let ids: Vec<String> = upserted.iter().map(i64::to_string).collect();
    push_text_array(u, ids.iter().map(|id| Some(id.as_str())))?;
    u.push_str(", ");
    push_text_array(u, rows.iter().map(|r| Some(r.name.as_str())))?;
    u.push_str(", ");
    push_int_array(u, rows.iter().map(|r| r.cheerful_team_id));
    u.push_str(", ");
    push_int_array(u, rows.iter().map(|r| r.card_id));
    u.push_str(", ");
    push_int_array(u, rows.iter().map(|r| r.card_level));
    u.push_str(", ");
    push_int_array(u, rows.iter().map(|r| r.card_master_rank));
    u.push_str(", ");
    push_text_array(
        u,
        rows.iter()
            .map(|r| r.card_special_training_status.as_deref()),
    )?;
    u.push_str(", ");
    push_text_array(u, rows.iter().map(|r| r.card_default_image.as_deref()))?;
    u.push_str(", ");
    push_text_array(u, rows.iter().map(|r| r.profile_word.as_deref()))?;
    u.push_str(", ");
    push_text_array(u, rows.iter().map(|r| r.profile_honors_json.as_deref()))?;
    u.push_str(", ");
    push_text_array(u, rows.iter().map(|r| r.honor_missions_json.as_deref()))?;
    u.push_str(", ");
    push_text_array(u, rows.iter().map(|r| r.player_frames_json.as_deref()))?;
    u.push_str(", ");
    push_int_array(u, rows.iter().map(|r| Some(r.profile_hash)));
    if use_unique_ids {
        u.push_str(", ");
        push_text_array(u, rows.iter().map(|r| r.unique_id.as_deref()))?;
    }
    u.push_str(") ON CONFLICT (\"user_id\") DO UPDATE SET ");
    let updates: Vec<String> = columns
        .iter()
        .skip(1)
        .map(|c| {
            let q = quote(c);
            if *c == "cheerful_team_id" {
                format!("{q} = COALESCE(EXCLUDED.{q}, tbl.{q})")
            } else {
                format!("{q} = EXCLUDED.{q}")
            }
        })
        .collect();
    u.push_str(&updates.join(", "));
    u.push_str(" RETURNING \"user_id\", \"user_id_key\", \"cheerful_team_id\")");
    Ok(())
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// One literal per numeric column keeps the PostgreSQL parser from
/// planning a separate expression for every element. Only i64 and NULL.
fn push_int_array(out: &mut String, values: impl Iterator<Item = Option<i64>>) {
    use std::fmt::Write;
    out.push_str("'{");
    for (i, v) in values.enumerate() {
        if i > 0 {
            out.push(',');
        }
        match v {
            Some(v) => write!(out, "{v}").expect("writing to a String cannot fail"),
            None => out.push_str("NULL"),
        }
    }
    out.push_str("}'::bigint[]");
}

/// `ARRAY[E'a', NULL]::text[]`, each element through [`push_text_literal`].
fn push_text_array<'a>(
    out: &mut String,
    values: impl Iterator<Item = Option<&'a str>>,
) -> Result<(), DbErr> {
    out.push_str("ARRAY[");
    for (i, v) in values.enumerate() {
        if i > 0 {
            out.push(',');
        }
        match v {
            Some(v) => push_text_literal(out, v)?,
            None => out.push_str("NULL"),
        }
    }
    out.push_str("]::text[]");
    Ok(())
}

/// An `E'...'` string literal: quotes doubled and backslashes doubled, so
/// the literal reads the same whatever `standard_conforming_strings` and
/// `backslash_quote` say. A NUL byte cannot be represented (the simple
/// protocol carries the query as a C string, and PostgreSQL text rejects
/// it anyway), so it is refused rather than truncating the message.
fn push_text_literal(out: &mut String, s: &str) -> Result<(), DbErr> {
    if s.contains('\0') {
        return Err(DbErr::Custom(
            "text value contains a NUL byte, which PostgreSQL cannot store".into(),
        ));
    }
    out.push_str("E'");
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            ch => out.push(ch),
        }
    }
    out.push('\'');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{FlushBatch, UserMemo, record_batch, tests::record};
    use super::*;
    use crate::model::enums::SekaiServerRegion;
    use crate::model::tracker::PlayerWorldBloomRankingRecordSchema;
    use crate::privacy::UidAnonymizer;

    #[tokio::test]
    async fn newcomer_joins_only_the_chapter_and_requires_paired_state() {
        let conn = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let engine = DatabaseEngine::from_connection(conn, sea_orm::DatabaseBackend::Sqlite);
        let (main, wl, mut profiles) = record_batch(
            SekaiServerRegion::Jp,
            1,
            &UidAnonymizer::disabled(),
            &[record(11, "100", 1, 100), record(12, "100", 1, 120)],
            &[PlayerWorldBloomRankingRecordSchema {
                base: record(12, "101", 2, 90),
                character_id: 17,
            }],
        )
        .unwrap();
        let mut memo = UserMemo::default();
        memo.insert(
            100,
            UserMemoEntry {
                user_id_key: 7,
                name: "old name".into(),
                cheerful_team_id: None,
                unique_id: None,
                profile_hash: None,
            },
        );
        let prev_state = HashMap::from([(
            WorldBloomKey {
                user_id_key: 7,
                character_id: 17,
            },
            PlayerState { score: 80, rank: 1 },
        )]);
        let input = FlushInput {
            event_id: 1,
            batch: FlushBatch {
                main: &main,
                world_bloom: &wl,
                profiles: &profiles,
            },
            prev_state: &prev_state,
            memo: &memo,
        };
        engine.set_time_id_alignment(1, false);
        assert!(
            !single_message_applies(&engine, &input, PgFlushMode::Tracked)
                .await
                .unwrap()
        );
        engine.set_time_id_alignment(1, true);
        assert!(
            !single_message_applies(&engine, &input, PgFlushMode::Auto)
                .await
                .unwrap()
        );
        assert!(
            single_message_applies(&engine, &input, PgFlushMode::Tracked)
                .await
                .unwrap()
        );
        let sql = pg_flush_message(&input, None).unwrap().sql.unwrap();
        assert!(sql.contains("SELECT unnest('{11,12}'::bigint[]), unnest('{7,7}'"));
        assert_eq!(sql.matches("LEFT JOIN u").count(), 1);
        assert!(sql.contains("AS r(ts, key, uid, character_id, score, rank) LEFT JOIN u"));
        profiles.remove(&101);
        let incomplete = FlushInput {
            event_id: 1,
            batch: FlushBatch {
                main: &main,
                world_bloom: &wl,
                profiles: &profiles,
            },
            prev_state: &prev_state,
            memo: &memo,
        };
        assert!(pg_flush_message(&incomplete, None).is_err());
    }

    #[test]
    fn text_literals_escape_quotes_and_backslashes_and_refuse_nul() {
        let mut out = String::new();
        push_text_literal(&mut out, "it's \\ a \"test\"\nÜ🎵").unwrap();
        assert_eq!(out, "E'it''s \\\\ a \"test\"\nÜ🎵'");
        let mut out = String::new();
        push_text_array(&mut out, [Some("a"), None].into_iter()).unwrap();
        assert_eq!(out, "ARRAY[E'a',NULL]::text[]");
        let mut out = String::new();
        push_int_array(&mut out, [Some(1), None, Some(-3)].into_iter());
        assert_eq!(out, "'{1,NULL,-3}'::bigint[]");
        assert!(push_text_literal(&mut String::new(), "a\0b").is_err());
    }

    /// The message carries every part in one string: the timeouts, the
    /// users upsert with `COALESCE` on the team, derived time rows, the
    /// ranking insert joined to the upsert for a user the memo lacks, and
    /// the commit plus LSN read.
    #[test]
    fn flush_message_has_every_part_in_one_round_trip() {
        let t = 1_710_000_000;
        let mut memo = UserMemo::default();
        memo.insert(
            200,
            UserMemoEntry {
                user_id_key: 9,
                name: "player-200".into(),
                cheerful_team_id: None,
                unique_id: None,
                profile_hash: Some(
                    UserDimRow::from_record(
                        SekaiServerRegion::Jp,
                        1,
                        &UidAnonymizer::disabled(),
                        &record(t, "200", 2, 900),
                    )
                    .profile_hash,
                ),
            },
        );
        let (main, wl, profiles) = record_batch(
            SekaiServerRegion::Jp,
            1,
            &UidAnonymizer::disabled(),
            &[record(t, "100", 1, 1_000), record(t, "200", 2, 900)],
            &[],
        )
        .unwrap();
        let prev_state = HashMap::new();
        let input = FlushInput {
            event_id: 1,
            batch: FlushBatch {
                main: &main,
                world_bloom: &wl,
                profiles: &profiles,
            },
            prev_state: &prev_state,
            memo: &memo,
        };
        let plan = pg_flush_message(&input, Some(std::time::Duration::from_secs(5))).unwrap();
        let sql = plan.sql.unwrap();
        assert!(sql.starts_with("BEGIN; SET LOCAL statement_timeout = 5000;"));
        assert!(sql.contains("u AS (INSERT INTO \"event_1_users\" AS tbl"));
        assert!(sql.contains("COALESCE(EXCLUDED.\"cheerful_team_id\", tbl.\"cheerful_team_id\")"));
        assert!(sql.contains("RETURNING \"user_id\", \"user_id_key\", \"cheerful_team_id\")"));
        assert!(sql.contains("t AS (INSERT INTO \"event_1_time_id\""));
        assert!(sql.contains("VALUES (1710000000, 1710000000, 0)"));
        assert!(sql.contains("COALESCE(r.key, u.user_id_key)"));
        assert!(sql.contains("LEFT JOIN u ON u.user_id = r.uid::text"));
        assert!(sql.contains("ON CONFLICT (\"time_id\", \"user_id_key\") DO NOTHING"));
        assert!(sql.ends_with("SELECT user_id, user_id_key, cheerful_team_id FROM u; COMMIT; SELECT pg_current_wal_lsn()::text AS lsn"));
        assert_eq!(plan.bookkeeping.upserted, vec![100]);
        assert_eq!(sql.matches(';').count(), 5, "{sql}");

        // Only memoized users: the ranking INSERT is the primary query.
        let (main, wl, profiles) = record_batch(
            SekaiServerRegion::Jp,
            1,
            &UidAnonymizer::disabled(),
            &[record(t + 1, "200", 2, 901)],
            &[],
        )
        .unwrap();
        let input = FlushInput {
            event_id: 1,
            batch: FlushBatch {
                main: &main,
                world_bloom: &wl,
                profiles: &profiles,
            },
            prev_state: &prev_state,
            memo: &memo,
        };
        let sql = pg_flush_message(&input, None).unwrap().sql.unwrap();
        assert!(sql.starts_with("BEGIN; WITH t AS"));
        assert!(!sql.contains("u AS") && !sql.contains("JOIN"));
        assert!(sql.contains("SELECT 1710000001, unnest('{9}'::bigint[]), unnest('{901}'::bigint[]), unnest('{2}'::bigint[])"));
        assert!(sql.contains(r#") INSERT INTO "event_1" "#));
        assert!(sql.contains("DO NOTHING; COMMIT;"));
    }
}
