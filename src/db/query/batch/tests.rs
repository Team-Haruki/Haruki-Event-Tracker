use sea_orm::sea_query::{Alias, Expr, Func, Query};
use sea_orm::{Database, DatabaseBackend, FromQueryResult, Statement};

use super::*;
use crate::db::engine::DatabaseEngine;
use crate::db::query::edge::tests::quiet_connect;
use crate::db::query::heartbeat::write_heartbeat;
use crate::db::query::lines::fetch_ranking_lines;
use crate::db::query::user::{PublicUserIdMode, get_user_data};
use crate::db::schema::create_event_tables;
use crate::model::sekai::{UserCard, UserPlayerFrame, UserProfileHonor};
use crate::model::tracker::PlayerProfileSchema;
use std::collections::HashSet;

#[derive(FromQueryResult)]
struct CountRow {
    n: i64,
}

#[test]
fn invalid_uid_error_omits_the_input() {
    let input = "invalid-sensitive-id";
    let error = parse_uid(input).unwrap_err().to_string();
    assert!(error.contains("numeric id"));
    assert!(!error.contains(input));
}

pub(super) fn record(
    timestamp: i64,
    user_id: &str,
    rank: i64,
    score: i64,
) -> PlayerEventRankingRecordSchema {
    PlayerEventRankingRecordSchema {
        timestamp,
        user_id: user_id.into(),
        name: format!("player-{user_id}"),
        score,
        rank,
        cheerful_team_id: None,
        profile: PlayerProfileSchema::default(),
    }
}

use super::time_ids::time_rows_by_id;
use sea_orm::ExprTrait;
/// Reproduces every allocation path the writer has — a coalesced main
/// flush carrying several timestamps, a heartbeat written while older
/// samples are still buffered, a World Bloom batch landing after a main
/// batch with newer timestamps — and checks id order can't diverge from
/// timestamp order, so `MAX(time_id)` and "latest by timestamp" agree.
#[tokio::test]
async fn time_ids_follow_timestamps_whatever_the_insert_order() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    let event_id = 7171;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, true)
        .await
        .unwrap();
    let t = 1_710_000_000;
    let anonymizer = UidAnonymizer::disabled();

    batch_insert_event_rankings(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[
            record(t + 3, "100", 1, 1_300),
            record(t + 1, "100", 1, 1_100),
        ],
    )
    .await
    .unwrap();
    write_heartbeat(&engine, event_id, t + 5, 1).await.unwrap();
    let wl = PlayerWorldBloomRankingRecordSchema {
        base: record(t + 2, "100", 1, 500),
        character_id: 19,
    };
    batch_insert_world_bloom_rankings(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[wl],
        &mut HashMap::new(),
        &mut UserMemo::default(),
    )
    .await
    .unwrap();
    batch_insert_event_rankings(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[record(t + 4, "100", 1, 1_400)],
    )
    .await
    .unwrap();

    let rows = time_rows_by_id(&engine, event_id).await;
    assert_eq!(
        rows,
        vec![
            (t + 1, t + 1),
            (t + 2, t + 2),
            (t + 3, t + 3),
            (t + 4, t + 4),
            (t + 5, t + 5),
        ]
    );
    let lines = fetch_ranking_lines(&engine, event_id, &[1], None)
        .await
        .unwrap();
    assert_eq!((lines[0].timestamp, lines[0].score), (t + 4, 1_400));
}

/// A fresh table probes as aligned and the flush skips the time-id
/// lookups; a legacy row makes the probe say no and the lookups return.
#[tokio::test]
async fn time_id_alignment_is_probed_once_and_picks_the_path() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    let event_id = 7373;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    let t = 1_710_000_000;
    assert_eq!(engine.time_id_alignment(event_id), None);

    batch_insert_event_rankings(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &UidAnonymizer::disabled(),
        &[record(t + 1, "100", 1, 1_001), record(t, "100", 1, 1_000)],
    )
    .await
    .unwrap();
    assert_eq!(engine.time_id_alignment(event_id), Some(true));
    assert_eq!(
        time_rows_by_id(&engine, event_id).await,
        vec![(t, t), (t + 1, t + 1)]
    );
    // Re-flushing an already-present timestamp is a no-op on the time
    // table and dedups the ranking row.
    batch_insert_event_rankings(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &UidAnonymizer::disabled(),
        &[
            record(t + 1, "100", 1, 1_001),
            record(t + 2, "100", 1, 1_002),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        time_rows_by_id(&engine, event_id).await,
        vec![(t, t), (t + 1, t + 1), (t + 2, t + 2)]
    );
    let stmt = Query::select()
        .expr_as(
            Func::count(Expr::col(event::Column::TimeId)),
            Alias::new("n"),
        )
        .from(Alias::new(intern(TableKind::Event, event_id)))
        .to_owned();
    let count = CountRow::find_by_statement(engine.backend().build(&stmt))
        .one(engine.conn())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count.n, 3);

    let legacy_event = 7374;
    create_event_tables(&engine, SekaiServerRegion::Jp, legacy_event, false)
        .await
        .unwrap();
    engine
        .conn()
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!(
                "INSERT INTO {} (time_id, timestamp, status) VALUES (5, {t}, 0)",
                intern(TableKind::TimeId, legacy_event)
            ),
        ))
        .await
        .unwrap();
    assert!(
        !crate::db::query::alignment::probe_time_id_alignment(
            engine.conn(),
            intern(TableKind::TimeId, legacy_event)
        )
        .await
        .unwrap()
    );
    batch_insert_event_rankings(
        &engine,
        SekaiServerRegion::Jp,
        legacy_event,
        &UidAnonymizer::disabled(),
        &[record(t, "100", 1, 1_000)],
    )
    .await
    .unwrap();
    assert_eq!(engine.time_id_alignment(legacy_event), Some(false));
    assert_eq!(time_rows_by_id(&engine, legacy_event).await, vec![(5, t)]);
}

#[tokio::test]
async fn existing_time_id_rows_are_reused_not_reallocated() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    let event_id = 7272;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    let t = 1_710_000_000;
    // A legacy sequence-numbered row, as written before ids followed
    // timestamps.
    engine
        .conn()
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!(
                "INSERT INTO {} (timestamp, status) VALUES ({t}, 0)",
                intern(TableKind::TimeId, event_id)
            ),
        ))
        .await
        .unwrap();

    batch_insert_event_rankings(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &UidAnonymizer::disabled(),
        &[record(t, "100", 1, 1_000), record(t + 1, "100", 1, 1_001)],
    )
    .await
    .unwrap();
    write_heartbeat(&engine, event_id, t, 1).await.unwrap();

    assert_eq!(
        time_rows_by_id(&engine, event_id).await,
        vec![(1, t), (t + 1, t + 1)]
    );
    let stmt = Query::select()
        .expr_as(
            Func::count(Expr::col(event::Column::TimeId)),
            Alias::new("n"),
        )
        .from(Alias::new(intern(TableKind::Event, event_id)))
        .and_where(Expr::col(event::Column::TimeId).eq(1))
        .to_owned();
    let count = CountRow::find_by_statement(engine.backend().build(&stmt))
        .one(engine.conn())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count.n, 1);
}

#[tokio::test]
async fn users_only_upsert_updates_profile_without_ranking_rows() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    let event_id = 5151;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();

    let records = vec![PlayerEventRankingRecordSchema {
        timestamp: 1_710_000_000,
        user_id: "100".into(),
        name: "Miku".into(),
        score: 123,
        rank: 1,
        cheerful_team_id: None,
        profile: PlayerProfileSchema {
            card: Some(UserCard {
                card_id: Some(1404),
                level: Some(60),
                master_rank: Some(5),
                special_training_status: Some("done".into()),
                default_image: Some("special_training".into()),
            }),
            profile_word: Some("hello".into()),
            profile_honors: vec![UserProfileHonor {
                seq: Some(1),
                profile_honor_type: Some("normal".into()),
                honor_id: Some(95),
                honor_level: Some(9),
                bonds_honor_view_type: Some("none".into()),
                bonds_honor_word_id: Some(0),
            }],
            honor_missions: vec![
                serde_json::from_str(r#"{"honorMissionType":"character","progress":3}"#).unwrap(),
            ],
            player_frames: vec![UserPlayerFrame {
                player_frame_id: Some(10050),
                player_frame_attach_status: Some("first".into()),
            }],
        },
    }];

    let mut memo = UserMemo::default();
    batch_upsert_event_users(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &UidAnonymizer::disabled(),
        &records,
        &mut memo,
    )
    .await
    .unwrap();
    assert_eq!(memo.len(), 1);

    let user = get_user_data(&engine, event_id, "100", PublicUserIdMode::Raw)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.card_id, Some(1404));
    assert_eq!(user.profile_word.as_deref(), Some("hello"));
    assert_eq!(user.profile_honors[0].honor_id, Some(95));
    assert_eq!(user.user_honor_missions.len(), 1);
    assert_eq!(user.user_player_frames[0].player_frame_id, Some(10050));

    let stmt = Query::select()
        .expr_as(
            Func::count(Expr::col(event::Column::TimeId)),
            Alias::new("n"),
        )
        .from(Alias::new(intern(TableKind::Event, event_id)))
        .to_owned();
    let count = CountRow::find_by_statement(engine.backend().build(&stmt))
        .one(engine.conn())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count.n, 0);
}

#[test]
fn collect_users_keeps_the_newest_sample_of_each_user() {
    let t = 1_710_000_000;
    let mut newest = record(t + 2, "100", 1, 1_200);
    newest.name = "renamed".into();
    newest.cheerful_team_id = Some(2);
    let mut older = record(t + 1, "100", 1, 1_100);
    older.name = "old".into();
    older.cheerful_team_id = Some(1);
    let mut oldest = record(t, "100", 1, 1_000);
    oldest.name = "oldest".into();
    let other = record(t, "200", 2, 900);

    // Main buffer in sample order, then the World Bloom buffer chained
    // after it carrying an *earlier* sample of the same user.
    let main = [oldest.clone(), newest.clone(), other.clone()];
    let wl = [older.clone()];
    let users = collect_users(
        SekaiServerRegion::Jp,
        1,
        &UidAnonymizer::disabled(),
        main.iter().chain(wl.iter()),
    )
    .unwrap();
    assert_eq!(users.len(), 2);
    assert_eq!(users[&100].name, "renamed");
    assert_eq!(users[&100].cheerful_team_id, Some(2));
    assert_eq!(users[&200].name, "player-200");

    // Same timestamp: the later occurrence wins.
    let mut same_ts = record(t + 2, "100", 1, 1_300);
    same_ts.name = "later".into();
    let main = [newest, same_ts];
    let users = collect_users(
        SekaiServerRegion::Jp,
        1,
        &UidAnonymizer::disabled(),
        main.iter(),
    )
    .unwrap();
    assert_eq!(users[&100].name, "later");
}

async fn stored_name(engine: &DatabaseEngine, event_id: i64, user_id: &str) -> String {
    get_user_data(engine, event_id, user_id, PublicUserIdMode::Raw)
        .await
        .unwrap()
        .unwrap()
        .name
}

/// A user the memo holds with unchanged values is neither read back
/// nor rewritten: an out-of-band edit of the stored row survives the
/// next flush of that user. Once the payload changes, the row is
/// rewritten and the memo follows; a stored `cheerful_team_id` is kept
/// when the payload has none.
#[tokio::test]
async fn memoized_users_skip_the_read_back_and_upsert() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    let event_id = 8181;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    let t = 1_710_000_000;
    let anonymizer = UidAnonymizer::disabled();
    let mut memo = UserMemo::default();
    let mut first = record(t, "100", 1, 1_000);
    first.cheerful_team_id = Some(2);

    batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        std::slice::from_ref(&first),
        &[],
        &mut HashMap::new(),
        &mut memo,
    )
    .await
    .unwrap();
    let entry = memo.get(100).unwrap().clone();
    assert_eq!(entry.name, "player-100");
    assert_eq!(entry.cheerful_team_id, Some(2));
    assert!(entry.profile_hash.is_some());

    engine
        .conn()
        .execute_unprepared(&format!(
            "UPDATE {} SET name = 'edited' WHERE user_id = '100'",
            intern(TableKind::EventUsers, event_id)
        ))
        .await
        .unwrap();
    let mut again = record(t + 1, "100", 1, 1_001);
    again.cheerful_team_id = None;
    batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        std::slice::from_ref(&again),
        &[],
        &mut HashMap::new(),
        &mut memo,
    )
    .await
    .unwrap();
    assert_eq!(stored_name(&engine, event_id, "100").await, "edited");
    assert_eq!(memo.get(100), Some(&entry));

    let mut renamed = record(t + 2, "100", 1, 1_002);
    renamed.name = "renamed".into();
    batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        std::slice::from_ref(&renamed),
        &[],
        &mut HashMap::new(),
        &mut memo,
    )
    .await
    .unwrap();
    assert_eq!(stored_name(&engine, event_id, "100").await, "renamed");
    let entry = memo.get(100).unwrap();
    assert_eq!(entry.name, "renamed");
    assert_eq!(
        entry.cheerful_team_id,
        Some(2),
        "stored team survives a NULL payload"
    );
    assert_eq!(entry.user_id_key, memo.user_id_key(100).unwrap());

    // A fresh memo (writer restart) reads the row back and relearns it
    // without rewriting anything.
    let mut fresh = UserMemo::default();
    let mut same = record(t + 3, "100", 1, 1_003);
    same.name = "renamed".into();
    batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        std::slice::from_ref(&same),
        &[],
        &mut HashMap::new(),
        &mut fresh,
    )
    .await
    .unwrap();
    assert_eq!(fresh.get(100), memo.get(100));
    let lines = fetch_ranking_lines(&engine, event_id, &[1], None)
        .await
        .unwrap();
    assert_eq!((lines[0].timestamp, lines[0].score), (t + 3, 1_003));
}

#[tokio::test]
async fn sqlite_wal_rolls_back_partial_insert_before_retry() {
    use crate::db::engine::EngineRole;
    use crate::model::db_config::DbConfig;

    let path = std::env::temp_dir().join(format!("het-wal-{}.sqlite", rand::random::<u64>()));
    std::fs::File::create_new(&path).unwrap();
    let engine = DatabaseEngine::connect(
        &DbConfig {
            dialect: "sqlite".into(),
            dsn: format!("sqlite://{}", path.display()),
            sqlite_wal: true,
            max_open_conns: 1,
            ..Default::default()
        },
        EngineRole::Writer,
    )
    .await
    .unwrap();
    let event = 6170;
    let region = SekaiServerRegion::Jp;
    create_event_tables(&engine, region, event, true)
        .await
        .unwrap();
    engine
        .conn()
        .execute_unprepared(&format!(
            "CREATE UNIQUE INDEX extra_rank ON {} (time_id, rank)",
            intern(TableKind::Event, event)
        ))
        .await
        .unwrap();
    let mut state = EventWriteState::new(event);
    let (mut main, _, profiles) = record_batch(
        region,
        event,
        &UidAnonymizer::disabled(),
        &[record(1000, "101", 1, 50), record(1000, "102", 1, 40)],
        &[],
    )
    .unwrap();
    let result = state
        .flush(
            &engine,
            FlushBatch {
                main: &main,
                world_bloom: &[],
                profiles: &profiles,
            },
        )
        .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("UNIQUE constraint failed")
    );
    assert!(state.memo().is_empty());
    assert!(dump_tables(&engine, event, true).await.is_empty());

    main[1].rank = 2;
    let batch = FlushBatch {
        main: &main,
        world_bloom: &[],
        profiles: &profiles,
    };
    state.flush(&engine, batch).await.unwrap();
    let saved = dump_tables(&engine, event, true).await;
    assert_eq!(saved.len(), 5);
    state.flush(&engine, batch).await.unwrap();
    assert_eq!(dump_tables(&engine, event, true).await, saved);

    check_large_flush_rollback(&engine).await;
    engine.close().await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn sqlite_wal_checkpoints_once_the_file_outgrows_its_limit_not_in_the_commit() {
    use crate::db::engine::EngineRole;
    use crate::model::db_config::DbConfig;

    // 256 frames instead of the production 4,096 keeps the test short.
    const LIMIT: u64 = 32 + 256 * (4096 + 24);
    const ROWS: usize = 512;
    let event = 6171;
    let region = SekaiServerRegion::Jp;
    let info = UserDimRow::from_record(
        region,
        event,
        &UidAnonymizer::disabled(),
        &record(1, "101", 1, 10),
    );
    let profiles = HashMap::from([(101, info)]);
    let rows = |tick: i64| {
        (0..ROWS as i64)
            .map(|i| SampleRow {
                timestamp: 1_700_000_000 + tick * ROWS as i64 + i,
                uid: 101,
                score: i,
                rank: 1,
            })
            .collect::<Vec<_>>()
    };
    for wal in [true, false] {
        let path = std::env::temp_dir().join(format!("het-ckpt-{}.sqlite", rand::random::<u64>()));
        std::fs::File::create_new(&path).unwrap();
        let wal_len = || {
            let mut file = path.clone().into_os_string();
            file.push("-wal");
            std::fs::metadata(file).map_or(0, |file| file.len())
        };
        let engine = DatabaseEngine::connect(
            &DbConfig {
                dialect: "sqlite".into(),
                dsn: format!("sqlite://{}", path.display()),
                sqlite_wal: wal,
                max_open_conns: 1,
                ..Default::default()
            },
            EngineRole::Writer,
        )
        .await
        .unwrap()
        .with_wal_limit(LIMIT);
        engine
            .conn()
            .execute_unprepared(&format!("PRAGMA journal_size_limit={LIMIT}"))
            .await
            .unwrap();
        create_event_tables(&engine, region, event, false)
            .await
            .unwrap();
        let mut state = EventWriteState::new(event);
        let mut tick = 0;
        let mut flush = async |state: &mut EventWriteState| {
            let main = rows(tick);
            tick += 1;
            let batch = FlushBatch {
                main: &main,
                world_bloom: &[],
                profiles: &profiles,
            };
            state.flush(&engine, batch).await.unwrap();
        };
        if wal {
            // Two cycles: the second starts from a WAL that was cut back.
            for cycle in 0..2 {
                let mut flushes = 0;
                let checkpoint = loop {
                    flush(&mut state).await;
                    flushes += 1;
                    let over = wal_len() > LIMIT;
                    let checkpoint = engine.checkpoint_wal_if_due().await.unwrap();
                    assert_eq!(checkpoint.is_some(), over, "cycle {cycle}");
                    if let Some(checkpoint) = checkpoint {
                        break checkpoint;
                    }
                    assert!(flushes < 64, "the WAL never reached its limit");
                };
                assert!(flushes > 1 && checkpoint.complete(), "{checkpoint:?}");
                assert!(checkpoint.frames > 256, "{checkpoint:?}");
                // Complete, yet due until a writer restarts the WAL.
                let again = engine.checkpoint_wal_if_due().await.unwrap();
                assert_eq!(again, Some(checkpoint));
                flush(&mut state).await;
                assert_eq!(wal_len(), LIMIT);
                assert_eq!(engine.checkpoint_wal_if_due().await.unwrap(), None);
            }
        } else {
            for _ in 0..4 {
                flush(&mut state).await;
                assert_eq!(engine.checkpoint_wal_if_due().await.unwrap(), None);
            }
        }
        // One user, then a time row and a ranking row per sample.
        assert_eq!(
            dump_tables(&engine, event, false).await.len(),
            1 + 2 * tick as usize * ROWS
        );
        engine.close().await.unwrap();
        std::fs::remove_file(path).unwrap();
    }
}

#[tokio::test]
async fn sqlite_large_flush_rolls_back_every_table_on_last_chapter_chunk() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    check_large_flush_rollback(&engine).await;
}

async fn check_large_flush_rollback(engine: &DatabaseEngine) {
    let event = 6159;
    create_event_tables(engine, SekaiServerRegion::Jp, event, true)
        .await
        .unwrap();
    engine
        .conn()
        .execute_unprepared(&format!(
            "CREATE TRIGGER reject_last BEFORE INSERT ON {} WHEN NEW.score < 0
         BEGIN SELECT RAISE(ABORT, 'rejected chapter'); END",
            intern(TableKind::WorldBloom, event)
        ))
        .await
        .unwrap();
    let mut state = EventWriteState::new(event);
    let info = UserDimRow::from_record(
        SekaiServerRegion::Jp,
        event,
        &UidAnonymizer::disabled(),
        &record(1, "101", 1, 10),
    );
    let profiles = HashMap::from([(101, info)]);
    let main = (0..=SAMPLE_CHUNK as i64)
        .map(|i| SampleRow {
            timestamp: 1_700_000_000 + i,
            uid: 101,
            score: i,
            rank: 1,
        })
        .collect::<Vec<_>>();
    let mut wl = main
        .iter()
        .map(|&row| WorldBloomSampleRow {
            row,
            character_id: 19,
        })
        .collect::<Vec<_>>();
    wl[SAMPLE_CHUNK].row.score = -1;
    let batch = FlushBatch {
        main: &main,
        world_bloom: &wl,
        profiles: &profiles,
    };
    let err = state.flush(engine, batch).await.unwrap_err();
    assert!(err.to_string().contains("rejected chapter"), "{err}");
    assert!(state.memo().is_empty() && state.chapters.is_empty());
    assert!(dump_tables(engine, event, true).await.is_empty());

    wl[SAMPLE_CHUNK].row.score = SAMPLE_CHUNK as i64;
    let batch = FlushBatch {
        main: &main,
        world_bloom: &wl,
        profiles: &profiles,
    };
    let result = state.flush(engine, batch).await.unwrap();
    assert_eq!(result.main_rows, main.len());
    assert_eq!(result.world_bloom_rows, wl.len());
    assert_eq!(state.chapter(101, 19).unwrap().score, SAMPLE_CHUNK as i64);
    let committed = dump_tables(engine, event, true).await;
    assert_eq!(committed.len(), 1 + 3 * main.len());
    state.flush(engine, batch).await.unwrap();
    assert_eq!(dump_tables(engine, event, true).await, committed);
}

#[tokio::test]
async fn missing_profile_rolls_back_users_and_keeps_both_baselines_retryable() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    let event = 6160;
    create_event_tables(&engine, SekaiServerRegion::Jp, event, true)
        .await
        .unwrap();
    let mut state = EventWriteState::new(event);
    let (main, wl, mut profiles) = record_batch(
        SekaiServerRegion::Jp,
        event,
        &UidAnonymizer::disabled(),
        &[record(1000, "101", 1, 100)],
        &[PlayerWorldBloomRankingRecordSchema {
            base: record(1000, "102", 1, 90),
            character_id: 19,
        }],
    )
    .unwrap();
    let missing = profiles.remove(&102).unwrap();
    let batch = FlushBatch {
        main: &main,
        world_bloom: &wl,
        profiles: &profiles,
    };
    assert!(state.flush(&engine, batch).await.is_err());
    assert!(state.memo().is_empty() && state.chapters.is_empty());
    assert!(dump_tables(&engine, event, true).await.is_empty());

    profiles.insert(102, missing);
    let batch = FlushBatch {
        main: &main,
        world_bloom: &wl,
        profiles: &profiles,
    };
    let written = state.flush(&engine, batch).await.unwrap();
    assert_eq!((written.main_rows, written.world_bloom_rows), (1, 1));
    assert_eq!(state.memo().len(), 2);
    assert_eq!(state.chapter(102, 19).unwrap().score, 90);
    assert_eq!(
        state.flush(&engine, batch).await.unwrap().world_bloom_rows,
        0
    );
    assert_eq!(dump_tables(&engine, event, true).await.len(), 5);
}

#[tokio::test]
async fn world_bloom_insert_reports_noop_when_state_unchanged() {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    let engine = DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite);
    let event_id = 6161;
    create_event_tables(&engine, SekaiServerRegion::Cn, event_id, true)
        .await
        .unwrap();

    let mut prev_state = HashMap::new();
    let mut user_keys = UserMemo::default();
    let mut record = PlayerWorldBloomRankingRecordSchema {
        base: PlayerEventRankingRecordSchema {
            timestamp: 1_710_000_000,
            user_id: "100".into(),
            name: "Miku".into(),
            score: 123,
            rank: 1,
            cheerful_team_id: None,
            profile: PlayerProfileSchema::default(),
        },
        character_id: 19,
    };

    let inserted = batch_insert_world_bloom_rankings(
        &engine,
        SekaiServerRegion::Cn,
        event_id,
        &UidAnonymizer::disabled(),
        &[record.clone()],
        &mut prev_state,
        &mut user_keys,
    )
    .await
    .unwrap();
    assert_eq!(inserted, 1);

    record.base.timestamp += 10;
    let inserted = batch_insert_world_bloom_rankings(
        &engine,
        SekaiServerRegion::Cn,
        event_id,
        &UidAnonymizer::disabled(),
        &[record.clone()],
        &mut prev_state,
        &mut user_keys,
    )
    .await
    .unwrap();
    assert_eq!(inserted, 0);

    record.base.timestamp += 10;
    record.base.score += 1;
    let inserted = batch_insert_world_bloom_rankings(
        &engine,
        SekaiServerRegion::Cn,
        event_id,
        &UidAnonymizer::disabled(),
        &[record],
        &mut prev_state,
        &mut user_keys,
    )
    .await
    .unwrap();
    assert_eq!(inserted, 1);

    let stmt = Query::select()
        .expr_as(
            Func::count(Expr::col(world_bloom::Column::TimeId)),
            Alias::new("n"),
        )
        .from(Alias::new(intern(TableKind::WorldBloom, event_id)))
        .to_owned();
    let count = CountRow::find_by_statement(engine.backend().build(&stmt))
        .one(engine.conn())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count.n, 2);
}
// --- Equivalence of the old and new write paths on random flush sequences ---

use crate::db::query::edge::tests::Rng;
use crate::tracker::pending::PendingBuffer;

/// A user's upstream state at some sample; mutated between samples.
#[derive(Clone)]
struct Persona {
    name: String,
    cheerful_team_id: Option<i64>,
    profile: PlayerProfileSchema,
}

const NAMES: &[&str] = &[
    "plain",
    "it's",
    "back\\slash",
    "quote\"d",
    "ミク🎵",
    "new\nline",
    "tab\tbed",
    "dollar$1",
    "semi;colon",
    "per%cent",
    "",
];

fn mutate_persona(rng: &mut Rng, p: &mut Persona) {
    match rng.below(6) {
        0 => p.name = NAMES[rng.below(NAMES.len() as u64) as usize].to_string(),
        1 => p.cheerful_team_id = [None, Some(1), Some(2)][rng.below(3) as usize],
        2 => {
            p.profile.card = if rng.chance(20) {
                None
            } else {
                Some(UserCard {
                    card_id: Some(rng.range(1, 2000)),
                    level: Some(rng.range(1, 60)),
                    master_rank: Some(rng.range(0, 5)),
                    special_training_status: [None, Some("done".to_string())]
                        [rng.below(2) as usize]
                        .clone(),
                    default_image: Some(NAMES[rng.below(NAMES.len() as u64) as usize].into()),
                })
            };
        }
        3 => {
            p.profile.profile_word = if rng.chance(30) {
                None
            } else {
                Some(format!(
                    "{} {}",
                    NAMES[rng.below(NAMES.len() as u64) as usize],
                    rng.below(1000)
                ))
            };
        }
        4 => {
            p.profile.profile_honors = (0..rng.below(4))
                .map(|i| UserProfileHonor {
                    seq: Some(i as i64),
                    profile_honor_type: Some("normal".into()),
                    honor_id: Some(rng.range(1, 500)),
                    honor_level: Some(rng.range(1, 9)),
                    bonds_honor_view_type: None,
                    bonds_honor_word_id: None,
                })
                .collect();
        }
        _ => {
            p.profile.honor_missions = (0..rng.below(3))
                .map(|i| {
                    serde_json::json!({"honorMissionType": NAMES[i as usize], "progress": rng.below(50)})
                })
                .collect();
            p.profile.player_frames = if rng.chance(50) {
                Vec::new()
            } else {
                vec![UserPlayerFrame {
                    player_frame_id: Some(rng.range(1, 99)),
                    player_frame_attach_status: Some("first".into()),
                }]
            };
        }
    }
}

enum Step {
    Flush(
        Vec<PlayerEventRankingRecordSchema>,
        Vec<PlayerWorldBloomRankingRecordSchema>,
    ),
    /// Re-send the previous flush unchanged (a lost reply).
    Retry,
    /// The writer restarted: memo and World Bloom baseline gone.
    Restart,
}

fn generate_steps(rng: &mut Rng, world_bloom: bool, steps: usize) -> Vec<Step> {
    const USERS: i64 = 8;
    let mut personas: Vec<Persona> = (0..USERS)
        .map(|uid| Persona {
            name: format!("p{uid}"),
            cheerful_team_id: None,
            profile: PlayerProfileSchema::default(),
        })
        .collect();
    let mut ts = 1_760_000_000;
    let mut out = Vec::new();
    for _ in 0..steps {
        match rng.below(10) {
            0 => {
                out.push(Step::Retry);
                continue;
            }
            1 => {
                out.push(Step::Restart);
                continue;
            }
            _ => {}
        }
        let mut main = Vec::new();
        let mut wl = Vec::new();
        for _ in 0..rng.range(1, 4) {
            ts += rng.range(1, 3);
            for uid in 0..USERS {
                if rng.chance(25) {
                    mutate_persona(rng, &mut personas[uid as usize]);
                }
            }
            let make =
                |p: &Persona, uid: i64, rank: i64, score: i64| PlayerEventRankingRecordSchema {
                    timestamp: ts,
                    user_id: uid.to_string(),
                    name: p.name.clone(),
                    score,
                    rank,
                    cheerful_team_id: p.cheerful_team_id,
                    profile: p.profile.clone(),
                };
            let mut listed = HashSet::new();
            for _ in 0..rng.range(0, 6) {
                let uid = rng.range(0, USERS - 1);
                if !listed.insert(uid) {
                    continue;
                }
                let p = &personas[uid as usize];
                main.push(make(p, uid, rng.range(1, 10), rng.range(1, 5000)));
            }
            if world_bloom {
                for character_id in [1, 2] {
                    let mut listed = HashSet::new();
                    for _ in 0..rng.range(0, 3) {
                        let uid = rng.range(0, USERS - 1);
                        if !listed.insert(uid) {
                            continue;
                        }
                        // Small ranges so unchanged (score, rank) pairs recur
                        // and the World Bloom dedup actually triggers.
                        let p = &personas[uid as usize];
                        wl.push(PlayerWorldBloomRankingRecordSchema {
                            base: make(p, uid, rng.range(1, 3), rng.range(1, 3)),
                            character_id,
                        });
                    }
                }
            }
        }
        if main.is_empty() && wl.is_empty() {
            continue;
        }
        out.push(Step::Flush(main, wl));
    }
    out
}

async fn dump_tables(engine: &DatabaseEngine, event_id: i64, world_bloom: bool) -> Vec<String> {
    let users = intern(TableKind::EventUsers, event_id);
    let cols = [
        "user_id",
        "unique_id",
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
    let user_line = cols
        .iter()
        .map(|c| format!("coalesce(CAST(u.\"{c}\" AS TEXT), '~')"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    let mut queries = vec![
        format!("SELECT 'u|' || {user_line} AS line FROM {users} u"),
        format!(
            "SELECT 't|' || CAST(time_id AS TEXT) || '|' || CAST(timestamp AS TEXT) || '|' || CAST(status AS TEXT) AS line FROM {}",
            intern(TableKind::TimeId, event_id)
        ),
        format!(
            "SELECT 'e|' || CAST(e.time_id AS TEXT) || '|' || u.user_id || '|' || CAST(e.score AS TEXT) || '|' || CAST(e.rank AS TEXT) AS line FROM {} e JOIN {users} u ON u.user_id_key = e.user_id_key",
            intern(TableKind::Event, event_id)
        ),
    ];
    if world_bloom {
        queries.push(format!(
            "SELECT 'w|' || CAST(w.time_id AS TEXT) || '|' || u.user_id || '|' || CAST(w.character_id AS TEXT) || '|' || CAST(w.score AS TEXT) || '|' || CAST(w.rank AS TEXT) AS line FROM {} w JOIN {users} u ON u.user_id_key = w.user_id_key",
            intern(TableKind::WorldBloom, event_id)
        ));
    }
    let mut lines = Vec::new();
    for sql in queries {
        let rows = engine
            .conn()
            .query_all_raw(Statement::from_string(engine.backend(), sql))
            .await
            .unwrap();
        for row in rows {
            lines.push(row.try_get::<String>("", "line").unwrap());
        }
    }
    lines.sort();
    lines
}

async fn reset_tables(engine: &DatabaseEngine, event_id: i64, world_bloom: bool) {
    for kind in [
        TableKind::WorldBloom,
        TableKind::Event,
        TableKind::EventUsers,
        TableKind::TimeId,
    ] {
        engine
            .conn()
            .execute_unprepared(&format!("DROP TABLE IF EXISTS {}", intern(kind, event_id)))
            .await
            .unwrap();
    }
    create_event_tables(engine, SekaiServerRegion::Jp, event_id, world_bloom)
        .await
        .unwrap();
}

/// Drive one scenario through both paths. Event `old_id` gets the
/// pre-memo behaviour: every flush offers every profile to a fresh
/// memo and, on PostgreSQL, the statement path. Event `new_id` is the
/// tracker's path: a `PendingBuffer` that keeps only profiles the
/// retained memo does not hold, chunked flushes, and `Tracked` mode (the
/// single message on PostgreSQL). After every step all four tables
/// must read identically (keys normalized to `user_id`).
async fn run_equivalence(engine: &DatabaseEngine, first_event: i64, seeds: u64, steps: usize) {
    for seed in 0..seeds {
        let mut rng = Rng::new(seed * 31 + 7);
        let world_bloom = seed % 2 == 0;
        let anonymizer = if rng.chance(50) {
            UidAnonymizer::enabled(format!("salt-{seed}"))
        } else {
            UidAnonymizer::disabled()
        };
        let chunk = [0, 3, 7][rng.below(3) as usize];
        let old_id = first_event + seed as i64 * 2;
        let new_id = old_id + 1;
        reset_tables(engine, old_id, world_bloom).await;
        reset_tables(engine, new_id, world_bloom).await;
        let steps = generate_steps(&mut rng, world_bloom, steps);

        let mut old_state = HashMap::new();
        let mut new_state = EventWriteState::new(new_id);
        let mut last: Option<(
            Vec<PlayerEventRankingRecordSchema>,
            Vec<PlayerWorldBloomRankingRecordSchema>,
        )> = None;
        let mut flushes = 0;
        for (index, step) in steps.iter().enumerate() {
            let (main, wl) = match step {
                Step::Flush(main, wl) => (main, wl),
                Step::Retry => match &last {
                    Some((main, wl)) => (main, wl),
                    None => continue,
                },
                Step::Restart => {
                    old_state.clear();
                    new_state = EventWriteState::new(new_id);
                    continue;
                }
            };
            flushes += 1;
            // Old path. Both events anonymize under `first_event` so the
            // stored unique_ids are comparable.
            let (rows, wl_rows, profiles) =
                record_batch(SekaiServerRegion::Jp, first_event, &anonymizer, main, wl).unwrap();
            flush_batch_with(
                engine,
                old_id,
                FlushBatch {
                    main: &rows,
                    world_bloom: &wl_rows,
                    profiles: &profiles,
                },
                &mut old_state,
                &mut UserMemo::default(),
                PgFlushMode::Statements,
            )
            .await
            .unwrap();

            // New path, as the tracker drives it.
            let mut buffer = PendingBuffer::default();
            for r in main {
                let row = SampleRow::from_record(r).unwrap();
                let info =
                    UserDimRow::from_record(SekaiServerRegion::Jp, first_event, &anonymizer, r);
                buffer.offer_profile(row.uid, row.timestamp, info, new_state.memo());
                buffer.push_main(row);
            }
            for r in wl {
                let row = SampleRow::from_record(&r.base).unwrap();
                let info = UserDimRow::from_record(
                    SekaiServerRegion::Jp,
                    first_event,
                    &anonymizer,
                    &r.base,
                );
                buffer.offer_profile(row.uid, row.timestamp, info, new_state.memo());
                buffer.push_world_bloom(WorldBloomSampleRow {
                    row,
                    character_id: r.character_id,
                });
            }
            while !buffer.is_empty() {
                let taken = buffer.take_chunk(chunk);
                new_state
                    .flush(
                        engine,
                        FlushBatch {
                            main: &taken.main,
                            world_bloom: &taken.world_bloom,
                            profiles: buffer.profiles(),
                        },
                    )
                    .await
                    .unwrap();
                buffer.forget_flushed(&taken, new_state.memo());
            }
            assert!(
                buffer.profiles().is_empty(),
                "seed {seed} step {index}: profiles left after a full drain"
            );

            let old_dump = dump_tables(engine, old_id, world_bloom).await;
            let new_dump = dump_tables(engine, new_id, world_bloom).await;
            if old_dump != new_dump {
                let only_old: Vec<&String> =
                    old_dump.iter().filter(|l| !new_dump.contains(l)).collect();
                let only_new: Vec<&String> =
                    new_dump.iter().filter(|l| !old_dump.contains(l)).collect();
                panic!(
                    "seed {seed} step {index} (chunk {chunk}, anonymized {}): tables differ\nonly old: {only_old:#?}\nonly new: {only_new:#?}",
                    anonymizer.is_enabled(),
                );
            }
            if let Step::Flush(main, wl) = step {
                last = Some((main.clone(), wl.clone()));
            }
        }
        assert!(flushes > 0, "seed {seed} produced no flush");
    }
}

/// A private in-memory database: sqlx gives every `sqlite::memory:`
/// connection in the process one shared-cache database, and this run's
/// drops and hundreds of write transactions would starve the other
/// tests' reads (SQLITE_BUSY surfacing as 500s in the API tests).
#[tokio::test]
async fn old_and_new_write_paths_agree_on_sqlite() {
    let engine = quiet_connect(
        "sqlite:file:het_write_paths?mode=memory&cache=private",
        DatabaseBackend::Sqlite,
    )
    .await;
    run_equivalence(&engine, 8_800_000, 12, 24).await;
}

/// `HET_TEST_PG_URL=postgres://... cargo test --lib -- --ignored
/// old_and_new_write_paths_agree_on_postgres`.
#[tokio::test]
#[ignore = "needs HET_TEST_PG_URL"]
async fn old_and_new_write_paths_agree_on_postgres() {
    let Ok(url) = std::env::var("HET_TEST_PG_URL") else {
        return;
    };
    let engine = quiet_connect(&url, DatabaseBackend::Postgres).await;
    let engine = engine.with_write_timeout(Some(std::time::Duration::from_secs(5)));
    run_equivalence(&engine, 8_810_000, 12, 24).await;
}

async fn user_xmins(engine: &DatabaseEngine, event_id: i64) -> Vec<(String, String)> {
    let rows = engine
        .conn()
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT user_id, xmin::text AS x FROM {} ORDER BY user_id",
                intern(TableKind::EventUsers, event_id)
            ),
        ))
        .await
        .unwrap();
    rows.into_iter()
        .map(|r| {
            (
                r.try_get::<String>("", "user_id").unwrap(),
                r.try_get::<String>("", "x").unwrap(),
            )
        })
        .collect()
}

/// On the single-message path, a flush whose users are unchanged does
/// not touch their rows (same `xmin`); a rename rewrites that row only.
#[tokio::test]
#[ignore = "needs HET_TEST_PG_URL"]
async fn message_path_leaves_unchanged_user_rows_alone() {
    use std::time::Duration;

    use crate::db::pg_session::tests::pg_engine;

    let Some(engine) = pg_engine(Duration::from_secs(5)).await else {
        return;
    };
    let event_id = 8_820_000;
    reset_tables(&engine, event_id, false).await;
    let t = 1_710_000_000;
    let anonymizer = UidAnonymizer::enabled("xmin-salt");
    let mut memo = UserMemo::default();
    let mut state = HashMap::new();
    let outcome = batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[record(t, "100", 1, 1_000), record(t, "200", 2, 900)],
        &[],
        &mut state,
        &mut memo,
    )
    .await
    .unwrap();
    assert!(outcome.lsn.is_some());
    assert_eq!(memo.len(), 2);
    let before = user_xmins(&engine, event_id).await;
    assert_eq!(before.len(), 2);

    batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[record(t + 1, "100", 1, 1_001), record(t + 1, "200", 2, 901)],
        &[],
        &mut state,
        &mut memo,
    )
    .await
    .unwrap();
    assert_eq!(
        user_xmins(&engine, event_id).await,
        before,
        "unchanged users must not be rewritten"
    );

    let mut renamed = record(t + 2, "100", 1, 1_002);
    renamed.name = "renamed".into();
    batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[renamed, record(t + 2, "200", 2, 902)],
        &[],
        &mut state,
        &mut memo,
    )
    .await
    .unwrap();
    let after = user_xmins(&engine, event_id).await;
    assert_ne!(after[0], before[0], "the renamed user is rewritten");
    assert_eq!(after[1], before[1], "the other user is not");
    assert_eq!(memo.get(100).unwrap().name, "renamed");
    assert_eq!(
        get_user_data(&engine, event_id, "100", PublicUserIdMode::Raw)
            .await
            .unwrap()
            .unwrap()
            .name,
        "renamed"
    );
    let lines = fetch_ranking_lines(&engine, event_id, &[1, 2], None)
        .await
        .unwrap();
    assert_eq!((lines[0].timestamp, lines[0].score), (t + 2, 1_002));
}

/// `HET_TEST_PG_URL=postgres://... cargo test --lib -- --ignored
/// flush_on_postgres`.
#[tokio::test]
#[ignore = "needs HET_TEST_PG_URL"]
async fn flush_on_postgres_commits_on_one_connection_and_reports_the_lsn() {
    use std::time::Duration;

    use crate::db::pg_session::tests::pg_engine;

    let Some(engine) = pg_engine(Duration::from_secs(5)).await else {
        return;
    };
    let event_id = 900_000 + (chrono::Utc::now().timestamp() % 100_000);
    for kind in [
        TableKind::WorldBloom,
        TableKind::Event,
        TableKind::EventUsers,
        TableKind::TimeId,
    ] {
        engine
            .conn()
            .execute_unprepared(&format!("DROP TABLE IF EXISTS {}", intern(kind, event_id)))
            .await
            .unwrap();
    }
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, true)
        .await
        .unwrap();
    let t = 1_710_000_000;
    let anonymizer = UidAnonymizer::disabled();
    let mut prev_state = HashMap::new();
    let mut user_keys = UserMemo::default();
    let wl = PlayerWorldBloomRankingRecordSchema {
        base: record(t + 1, "100", 1, 500),
        character_id: 19,
    };

    let outcome = batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[record(t, "100", 1, 1_000), record(t + 1, "200", 2, 900)],
        std::slice::from_ref(&wl),
        &mut prev_state,
        &mut user_keys,
    )
    .await
    .unwrap();
    assert_eq!((outcome.main_rows, outcome.world_bloom_rows), (2, 1));
    let lsn = outcome.lsn.expect("postgres flush reports the lsn");
    assert!(lsn.contains('/'), "{lsn}");
    assert_eq!(engine.time_id_alignment(event_id), Some(true));
    assert_eq!(
        time_rows_by_id(&engine, event_id).await,
        vec![(t, t), (t + 1, t + 1)]
    );
    assert_eq!(prev_state.len(), 1);
    assert_eq!(user_keys.len(), 2);

    // Retry of the same window: nothing duplicated, and every pool
    // connection is back to idle (none stuck in a release ping).
    let again = batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[record(t, "100", 1, 1_000)],
        &[wl],
        &mut prev_state,
        &mut user_keys,
    )
    .await
    .unwrap();
    assert_eq!((again.main_rows, again.world_bloom_rows), (1, 0));
    let stmt = Query::select()
        .expr_as(
            Func::count(Expr::col(event::Column::TimeId)),
            Alias::new("n"),
        )
        .from(Alias::new(intern(TableKind::Event, event_id)))
        .to_owned();
    let count = CountRow::find_by_statement(engine.backend().build(&stmt))
        .one(engine.conn())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count.n, 2);
    let lines = fetch_ranking_lines(&engine, event_id, &[1, 2], None)
        .await
        .unwrap();
    assert_eq!(lines.len(), 2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let pool = engine.conn().get_postgres_connection_pool();
    assert_eq!(pool.num_idle(), pool.size() as usize);

    // A statement failure inside the flush rolls back on the same
    // connection: the users upsert from that attempt is gone too.
    engine
        .conn()
        .execute_unprepared(&format!(
            "ALTER TABLE {} ADD CONSTRAINT het_block CHECK (score < 5000)",
            intern(TableKind::Event, event_id)
        ))
        .await
        .unwrap();
    let err = batch_insert_flush(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        &anonymizer,
        &[record(t + 5, "300", 3, 9_999)],
        &[],
        &mut prev_state,
        &mut user_keys,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("het_block"), "{err}");
    assert!(
        get_user_data(&engine, event_id, "300", PublicUserIdMode::Raw)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        time_rows_by_id(&engine, event_id).await,
        vec![(t, t), (t + 1, t + 1)]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(pool.num_idle(), pool.size() as usize);
}

#[cfg(feature = "write-timing")]
#[tokio::test]
async fn sqlite_timing_separates_pool_contention_from_statements_and_commit() {
    use crate::db::engine::EngineRole;
    use crate::db::write_timing::capture;
    use crate::model::db_config::DbConfig;
    use std::time::Duration;

    let engine = DatabaseEngine::connect(
        &DbConfig {
            dialect: "sqlite".into(),
            dsn: "sqlite::memory:".into(),
            max_open_conns: 1,
            ..Default::default()
        },
        EngineRole::Writer,
    )
    .await
    .unwrap();
    let region = SekaiServerRegion::Jp;
    create_event_tables(&engine, region, 7889, false)
        .await
        .unwrap();
    let held = engine
        .conn()
        .get_sqlite_connection_pool()
        .acquire()
        .await
        .unwrap();
    let rows = [record(1000, "100", 1, 600)];
    let anon = UidAnonymizer::disabled();
    let ((result, sample), ()) = tokio::join!(
        biased;
        capture(batch_insert_event_rankings(&engine, region, 7889, &anon, &rows)),
        async {
            tokio::time::sleep(Duration::from_millis(15)).await;
            drop(held);
        }
    );
    result.unwrap();
    assert!(sample.pool.unwrap() >= Duration::from_millis(10));
    assert!(sample.sql.is_some());
    assert!(sample.commit.is_some());
    assert!(sample.previous_wal.is_none());
}
