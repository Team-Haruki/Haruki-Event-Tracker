use super::*;
use sea_orm::{ConnectionTrait, Database, DatabaseBackend, Statement};

use crate::db::engine::DatabaseEngine;
use crate::db::query::growth::fetch_ranking_score_growths;
use crate::db::schema::create_event_tables;
use crate::model::enums::SekaiServerRegion;

pub(crate) fn rank_window(rank_min: i64, rank_max: i64) -> WebRankingFilter {
    WebRankingFilter {
        rank_min: Some(rank_min),
        rank_max: Some(rank_max),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: None,
        as_of_time_id: None,
        cursor: None,
        limit: 10,
    }
}

#[test]
fn ranking_cursor_round_trip_parts() {
    let cursor = WebRankingCursor {
        timestamp: 100,
        rank: 2,
        user_id_key: 30,
    };
    assert_eq!(cursor.timestamp, 100);
    assert_eq!(cursor.rank, 2);
    assert_eq!(cursor.user_id_key, 30);
}

#[tokio::test]
async fn web_ranking_search_paginates_and_projects_public_ids() {
    let engine = sqlite_engine().await;
    let event_id = 551;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    seed_normal_event(&engine, event_id).await;

    let filter = WebRankingFilter {
        rank_min: Some(1),
        rank_max: Some(2),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: Some(1_710_000_000),
        as_of_time_id: None,
        cursor: None,
        limit: 1,
    };
    let (items, cursor) = search_rankings(&engine, event_id, &filter, PublicUserIdMode::Unique)
        .await
        .unwrap();

    assert_eq!(items.len(), 1);
    assert!(cursor.is_some());
    let item = &items[0];
    let RecordedRankData::Normal(row) = &item.rank_data else {
        panic!("expected normal ranking");
    };
    assert_eq!(row.user_id, "u-public-1");
    assert_eq!(row.rank, 1);
    let user = item.user_data.as_ref().expect("expected ranking user data");
    assert_eq!(user.user_id, "u-public-1");
    assert_eq!(user.name, "Alpha");
    assert_eq!(user.card_id, Some(1404));
    assert_eq!(user.card_level, Some(60));
    assert_eq!(user.profile_honors[0].honor_id, Some(95));
    assert_eq!(user.user_player_frames[0].player_frame_id, Some(10050));

    // The next page starts right after the last row returned.
    let filter = WebRankingFilter { cursor, ..filter };
    let (items, cursor) = search_rankings(&engine, event_id, &filter, PublicUserIdMode::Unique)
        .await
        .unwrap();
    let [item] = &items[..] else {
        panic!("expected one ranking on the second page");
    };
    let RecordedRankData::Normal(row) = &item.rank_data else {
        panic!("expected normal ranking");
    };
    assert_eq!(row.rank, 2);
    assert_eq!(cursor, None);
}

#[tokio::test]
async fn web_ranking_window_returns_latest_row_per_rank() {
    let engine = sqlite_engine().await;
    let event_id = 553;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    seed_normal_event_with_history(&engine, event_id).await;

    let filter = WebRankingFilter {
        rank_min: Some(1),
        rank_max: Some(3),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: None,
        as_of_time_id: None,
        cursor: None,
        limit: 10,
    };
    let (items, cursor) = search_rankings(&engine, event_id, &filter, PublicUserIdMode::Unique)
        .await
        .unwrap();

    assert!(cursor.is_none());
    let rows: Vec<_> = items
        .into_iter()
        .map(|item| match item {
            WebRankingItemSchema {
                rank_data: RecordedRankData::Normal(row),
                user_data,
            } => {
                assert!(user_data.is_some());
                row
            }
            WebRankingItemSchema {
                rank_data: RecordedRankData::WorldBloom(_),
                ..
            } => panic!("expected normal ranking"),
        })
        .collect();
    assert_eq!(
        rows.iter().map(|row| row.rank).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        rows.iter().map(|row| row.timestamp).collect::<Vec<_>>(),
        vec![1_710_000_060, 1_710_000_060, 1_710_000_060]
    );
    assert_eq!(
        rows.iter().map(|row| row.score).collect::<Vec<_>>(),
        vec![1300, 1200, 1100]
    );
}

#[tokio::test]
async fn top_player_growth_follows_current_player_not_rank() {
    let engine = sqlite_engine().await;
    let event_id = 557;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    seed_normal_event_with_history(&engine, event_id).await;

    let filter = WebRankingFilter {
        rank_min: Some(1),
        rank_max: Some(3),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: None,
        as_of_time_id: None,
        cursor: None,
        limit: 10,
    };
    let (top_rows, _) = search_ranking_rows(&engine, event_id, &filter, PublicUserIdMode::Unique)
        .await
        .unwrap();
    let growths = fetch_top_player_growths(&engine, event_id, &top_rows, 1_710_000_000, None)
        .await
        .unwrap();

    assert_eq!(growths.len(), 3);
    assert_eq!(
        growths
            .iter()
            .map(|growth| (growth.rank, growth.user_id.as_str(), growth.growth))
            .collect::<Vec<_>>(),
        vec![
            (1, "u-public-1", 300),
            (2, "u-public-2", 300),
            (3, "u-public-3", 300)
        ]
    );
}

#[tokio::test]
async fn search_rank_trace_follows_rank_not_current_player() {
    let engine = sqlite_engine().await;
    let event_id = 559;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    seed_normal_event_with_rank_changes(&engine, event_id).await;

    let filter = WebTraceFilter {
        start_time: None,
        end_time: None,
        cursor: None,
        limit: Some(10),
    };
    let trace = search_rank_trace(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        2,
        &filter,
        PublicUserIdMode::Unique,
    )
    .await
    .unwrap();

    let rows = trace
        .into_iter()
        .map(|rank_data| match rank_data {
            RecordedRankData::Normal(row) => row,
            RecordedRankData::WorldBloom(_) => panic!("expected normal ranking"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows.iter()
            .map(|row| (row.timestamp, row.user_id.as_str(), row.rank, row.score))
            .collect::<Vec<_>>(),
        vec![
            (1_710_000_000, "u-public-2", 2, 900),
            (1_710_000_060, "u-public-1", 2, 1500),
        ]
    );
}

#[tokio::test]
async fn search_world_bloom_rank_trace_follows_rank_not_current_player() {
    let engine = sqlite_engine().await;
    let event_id = 560;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, true)
        .await
        .unwrap();
    seed_world_bloom_event_with_rank_changes(&engine, event_id).await;

    let filter = WebTraceFilter {
        start_time: None,
        end_time: None,
        cursor: None,
        limit: Some(10),
    };
    let trace = search_world_bloom_rank_trace(
        &engine,
        SekaiServerRegion::Jp,
        event_id,
        17,
        2,
        &filter,
        PublicUserIdMode::Unique,
    )
    .await
    .unwrap();

    let rows = trace
        .into_iter()
        .map(|rank_data| match rank_data {
            RecordedRankData::WorldBloom(row) => row,
            RecordedRankData::Normal(_) => panic!("expected world bloom ranking"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows.iter()
            .map(|row| {
                (
                    row.timestamp,
                    row.user_id.as_str(),
                    row.rank,
                    row.score,
                    row.character_id,
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (1_710_000_000, "u-public-2", 2, 1900, Some(17)),
            (1_710_000_060, "u-public-1", 2, 2500, Some(17)),
        ]
    );
}

#[tokio::test]
async fn ranking_score_growth_respects_replay_end_time() {
    let engine = sqlite_engine().await;
    let event_id = 558;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    seed_normal_event_with_history(&engine, event_id).await;
    let time_tbl = intern(TableKind::TimeId, event_id);
    let event_tbl = intern(TableKind::Event, event_id);
    for sql in [
        format!("INSERT INTO {time_tbl} (timestamp, status) VALUES (1710000120, 0)"),
        format!(
            "INSERT INTO {event_tbl} (time_id, user_id_key, score, rank) VALUES \
            (3, 1, 5000, 1), (3, 2, 4900, 2), (3, 3, 4800, 3)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }

    let growths =
        fetch_ranking_score_growths(&engine, event_id, &[1], 1_710_000_000, Some(1_710_000_060))
            .await
            .unwrap();

    assert_eq!(growths.len(), 1);
    assert_eq!(growths[0].timestamp_latest, 1_710_000_060);
    assert_eq!(growths[0].score_latest, 1300);
    assert_eq!(growths[0].growth, Some(300));
}

#[tokio::test]
async fn web_ranking_window_timestamp_uses_latest_snapshot_before_cutoff() {
    let engine = sqlite_engine().await;
    let event_id = 555;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    seed_normal_event_with_history(&engine, event_id).await;

    let filter = WebRankingFilter {
        rank_min: Some(1),
        rank_max: Some(3),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: Some(1_710_000_030),
        as_of_time_id: None,
        cursor: None,
        limit: 10,
    };
    let (items, cursor) = search_rankings(&engine, event_id, &filter, PublicUserIdMode::Unique)
        .await
        .unwrap();

    assert!(cursor.is_none());
    let rows: Vec<_> = items
        .into_iter()
        .map(|item| match item {
            WebRankingItemSchema {
                rank_data: RecordedRankData::Normal(row),
                ..
            } => row,
            WebRankingItemSchema {
                rank_data: RecordedRankData::WorldBloom(_),
                ..
            } => panic!("expected normal ranking"),
        })
        .collect();
    assert_eq!(
        rows.iter().map(|row| row.timestamp).collect::<Vec<_>>(),
        vec![1_710_000_000, 1_710_000_000, 1_710_000_000]
    );
    assert_eq!(
        rows.iter().map(|row| row.score).collect::<Vec<_>>(),
        vec![1000, 900, 800]
    );
}

#[tokio::test]
async fn web_world_bloom_window_returns_latest_row_per_rank() {
    let engine = sqlite_engine().await;
    let event_id = 554;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, true)
        .await
        .unwrap();
    seed_world_bloom_event_with_history(&engine, event_id).await;

    let filter = WebRankingFilter {
        rank_min: Some(1),
        rank_max: Some(3),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: None,
        as_of_time_id: None,
        cursor: None,
        limit: 10,
    };
    let (items, cursor) =
        search_world_bloom_rankings(&engine, event_id, 17, &filter, PublicUserIdMode::Unique)
            .await
            .unwrap();

    assert!(cursor.is_none());
    let rows: Vec<_> = items
        .into_iter()
        .map(|item| match item {
            WebRankingItemSchema {
                rank_data: RecordedRankData::WorldBloom(row),
                user_data,
            } => {
                assert!(user_data.is_some());
                row
            }
            WebRankingItemSchema {
                rank_data: RecordedRankData::Normal(_),
                ..
            } => panic!("expected world bloom ranking"),
        })
        .collect();
    assert_eq!(
        rows.iter().map(|row| row.rank).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        rows.iter().map(|row| row.timestamp).collect::<Vec<_>>(),
        vec![1_710_000_060, 1_710_000_060, 1_710_000_060]
    );
    assert_eq!(
        rows.iter().map(|row| row.score).collect::<Vec<_>>(),
        vec![2300, 2200, 2100]
    );
}

#[tokio::test]
async fn world_bloom_top_player_growth_filters_character() {
    let engine = sqlite_engine().await;
    let event_id = 558;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, true)
        .await
        .unwrap();
    seed_world_bloom_event_with_history(&engine, event_id).await;

    let filter = WebRankingFilter {
        rank_min: Some(1),
        rank_max: Some(3),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: None,
        as_of_time_id: None,
        cursor: None,
        limit: 10,
    };
    let (top_rows, _) =
        search_world_bloom_ranking_rows(&engine, event_id, 17, &filter, PublicUserIdMode::Unique)
            .await
            .unwrap();
    let growths =
        fetch_world_bloom_top_player_growths(&engine, event_id, 17, &top_rows, 1_710_000_000, None)
            .await
            .unwrap();

    assert_eq!(growths.len(), 3);
    assert!(growths.iter().all(|growth| growth.character_id == Some(17)));
    assert_eq!(
        growths
            .iter()
            .map(|growth| (growth.rank, growth.user_id.as_str(), growth.growth))
            .collect::<Vec<_>>(),
        vec![
            (1, "u-public-1", 300),
            (2, "u-public-2", 300),
            (3, "u-public-3", 300)
        ]
    );
}

#[tokio::test]
async fn web_world_bloom_window_timestamp_uses_latest_snapshot_before_cutoff() {
    let engine = sqlite_engine().await;
    let event_id = 556;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, true)
        .await
        .unwrap();
    seed_world_bloom_event_with_history(&engine, event_id).await;

    let filter = WebRankingFilter {
        rank_min: Some(1),
        rank_max: Some(3),
        rank_in: None,
        score_min: None,
        score_max: None,
        start_time: None,
        end_time: None,
        before: None,
        after: None,
        timestamp: Some(1_710_000_030),
        as_of_time_id: None,
        cursor: None,
        limit: 10,
    };
    let (items, cursor) =
        search_world_bloom_rankings(&engine, event_id, 17, &filter, PublicUserIdMode::Unique)
            .await
            .unwrap();

    assert!(cursor.is_none());
    let rows: Vec<_> = items
        .into_iter()
        .map(|item| match item {
            WebRankingItemSchema {
                rank_data: RecordedRankData::WorldBloom(row),
                ..
            } => row,
            WebRankingItemSchema {
                rank_data: RecordedRankData::Normal(_),
                ..
            } => panic!("expected world bloom ranking"),
        })
        .collect();
    assert_eq!(
        rows.iter().map(|row| row.timestamp).collect::<Vec<_>>(),
        vec![1_710_000_000, 1_710_000_000, 1_710_000_000]
    );
    assert_eq!(
        rows.iter().map(|row| row.score).collect::<Vec<_>>(),
        vec![2000, 1900, 1800]
    );
}

#[tokio::test]
async fn web_user_search_filters_profile_fields() {
    let engine = sqlite_engine().await;
    let event_id = 552;
    create_event_tables(&engine, SekaiServerRegion::Jp, event_id, false)
        .await
        .unwrap();
    seed_normal_event(&engine, event_id).await;

    let filter = WebUserSearchFilter {
        unique_id: None,
        name: Some("Alpha".into()),
        profile_word: Some("hello".into()),
        card_id: Some(1404),
        card_level: None,
        card_master_rank: None,
        card_special_training_status: None,
        card_default_image: None,
        cheerful_team_id: None,
        cursor: None,
        limit: 10,
    };
    let (items, cursor) = search_users(&engine, event_id, &filter, PublicUserIdMode::Unique)
        .await
        .unwrap();

    assert_eq!(items.len(), 1);
    assert!(cursor.is_none());
    assert_eq!(items[0].user_id, "u-public-1");
    assert_eq!(items[0].profile_word.as_deref(), Some("hello world"));
    assert_eq!(items[0].profile_honors[0].honor_id, Some(95));

    let mut page = WebUserSearchFilter {
        name: Some("%_".into()),
        profile_word: None,
        card_id: None,
        limit: 1,
        ..filter
    };
    let (items, _) = search_users(&engine, event_id, &page, PublicUserIdMode::Unique)
        .await
        .unwrap();
    assert!(items.is_empty());

    page.name = None;
    let (first, cursor) = search_users(&engine, event_id, &page, PublicUserIdMode::Unique)
        .await
        .unwrap();
    page.cursor = cursor;
    let (second, _) = search_users(&engine, event_id, &page, PublicUserIdMode::Unique)
        .await
        .unwrap();
    assert!(cursor.is_some());
    assert_eq!(first[0].user_id, "u-public-1");
    assert_eq!(second[0].user_id, "u-public-2");
}

pub(crate) async fn sqlite_engine() -> DatabaseEngine {
    let conn = Database::connect("sqlite::memory:").await.unwrap();
    DatabaseEngine::from_connection(conn, DatabaseBackend::Sqlite)
}

pub(crate) async fn seed_normal_event(engine: &DatabaseEngine, event_id: i64) {
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let time_tbl = intern(TableKind::TimeId, event_id);
    let event_tbl = intern(TableKind::Event, event_id);
    for sql in [
        format!(
            "INSERT INTO {users_tbl} \
            (user_id, unique_id, name, cheerful_team_id, card_id, card_level, \
            card_master_rank, card_special_training_status, card_default_image, \
            profile_word, profile_honors_json, player_frames_json) VALUES \
            ('100', 'u-public-1', 'Alpha', NULL, 1404, 60, 5, 'done', 'original', \
            'hello world', '[{{\"seq\":1,\"profileHonorType\":\"normal\",\"honorId\":95,\"honorLevel\":1,\"bondsHonorViewType\":\"none\",\"bondsHonorWordId\":0}}]', \
            '[{{\"playerFrameId\":10050,\"playerFrameAttachStatus\":\"first\"}}]'), \
            ('200', 'u-public-2', 'Beta', NULL, 1300, 50, 0, 'none', 'original', \
            'other word', '[]', '[]')"
        ),
        format!("INSERT INTO {time_tbl} (timestamp, status) VALUES (1710000000, 0)"),
        format!(
            "INSERT INTO {event_tbl} (time_id, user_id_key, score, rank) \
            VALUES (1, 1, 1000, 1), (1, 2, 900, 2)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}

pub(crate) async fn seed_normal_event_with_history(engine: &DatabaseEngine, event_id: i64) {
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let time_tbl = intern(TableKind::TimeId, event_id);
    let event_tbl = intern(TableKind::Event, event_id);
    for sql in [
        format!(
            "INSERT INTO {users_tbl} \
            (user_id, unique_id, name, cheerful_team_id, card_id, card_level, \
            card_master_rank, card_special_training_status, card_default_image, \
            profile_word, profile_honors_json, player_frames_json) VALUES \
            ('100', 'u-public-1', 'Alpha', NULL, 1404, 60, 5, 'done', 'original', \
            'hello world', '[]', '[]'), \
            ('200', 'u-public-2', 'Beta', NULL, 1300, 50, 0, 'none', 'original', \
            'other word', '[]', '[]'), \
            ('300', 'u-public-3', 'Gamma', NULL, 1200, 50, 0, 'none', 'original', \
            'third word', '[]', '[]')"
        ),
        format!(
            "INSERT INTO {time_tbl} (timestamp, status) VALUES \
            (1710000000, 0), (1710000060, 0)"
        ),
        format!(
            "INSERT INTO {event_tbl} (time_id, user_id_key, score, rank) VALUES \
            (1, 1, 1000, 1), (1, 2, 900, 2), (1, 3, 800, 3), \
            (2, 1, 1300, 1), (2, 2, 1200, 2), (2, 3, 1100, 3)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}

pub(crate) async fn seed_normal_event_with_rank_changes(engine: &DatabaseEngine, event_id: i64) {
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let time_tbl = intern(TableKind::TimeId, event_id);
    let event_tbl = intern(TableKind::Event, event_id);
    for sql in [
        format!(
            "INSERT INTO {users_tbl} \
            (user_id, unique_id, name, cheerful_team_id, card_id, card_level, \
            card_master_rank, card_special_training_status, card_default_image, \
            profile_word, profile_honors_json, player_frames_json) VALUES \
            ('100', 'u-public-1', 'Alpha', NULL, 1404, 60, 5, 'done', 'original', \
            'hello world', '[]', '[]'), \
            ('200', 'u-public-2', 'Beta', NULL, 1300, 50, 0, 'none', 'original', \
            'other word', '[]', '[]')"
        ),
        format!(
            "INSERT INTO {time_tbl} (timestamp, status) VALUES \
            (1710000000, 0), (1710000060, 0)"
        ),
        format!(
            "INSERT INTO {event_tbl} (time_id, user_id_key, score, rank) VALUES \
            (1, 1, 1000, 1), (1, 2, 900, 2), \
            (2, 2, 1600, 1), (2, 1, 1500, 2)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}

/// Three samples whose `time_id`s run opposite to their timestamps
/// (id 1 = +60s, id 2 = +0s, id 3 = +30s), as a historical merge or
/// the pre-fix writer could leave them. Input for the `db::repair`
/// tests; readers assume this never happens.
pub(crate) async fn seed_normal_event_with_inverted_time_ids(
    engine: &DatabaseEngine,
    event_id: i64,
) {
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let time_tbl = intern(TableKind::TimeId, event_id);
    let event_tbl = intern(TableKind::Event, event_id);
    for sql in [
        format!(
            "INSERT INTO {users_tbl} (user_id, unique_id, name) VALUES \
            ('100', 'u-public-1', 'Alpha'), ('200', 'u-public-2', 'Beta')"
        ),
        format!(
            "INSERT INTO {time_tbl} (time_id, timestamp, status) VALUES \
            (1, 1710000060, 0), (2, 1710000000, 0), (3, 1710000030, 0)"
        ),
        format!(
            "INSERT INTO {event_tbl} (time_id, user_id_key, score, rank) VALUES \
            (1, 1, 1300, 1), (2, 1, 1000, 1), (3, 1, 1150, 1), \
            (1, 2, 1200, 2), (2, 2, 900, 2), (3, 2, 1050, 2)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}

pub(crate) async fn seed_world_bloom_event_with_inverted_time_ids(
    engine: &DatabaseEngine,
    event_id: i64,
) {
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let time_tbl = intern(TableKind::TimeId, event_id);
    let wl_tbl = intern(TableKind::WorldBloom, event_id);
    for sql in [
        format!(
            "INSERT INTO {users_tbl} (user_id, unique_id, name) VALUES \
            ('100', 'u-public-1', 'Alpha'), ('200', 'u-public-2', 'Beta')"
        ),
        format!(
            "INSERT INTO {time_tbl} (time_id, timestamp, status) VALUES \
            (1, 1710000060, 0), (2, 1710000000, 0), (3, 1710000030, 0)"
        ),
        format!(
            "INSERT INTO {wl_tbl} (time_id, user_id_key, character_id, score, rank) VALUES \
            (1, 1, 17, 2300, 1), (2, 1, 17, 2000, 1), (3, 1, 17, 2150, 1), \
            (1, 2, 17, 2200, 2), (2, 2, 17, 1900, 2), (3, 2, 17, 2050, 2), \
            (1, 1, 19, 9000, 1)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}

pub(crate) async fn seed_world_bloom_event_with_history(engine: &DatabaseEngine, event_id: i64) {
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let time_tbl = intern(TableKind::TimeId, event_id);
    let wl_tbl = intern(TableKind::WorldBloom, event_id);
    for sql in [
        format!(
            "INSERT INTO {users_tbl} \
            (user_id, unique_id, name, cheerful_team_id, card_id, card_level, \
            card_master_rank, card_special_training_status, card_default_image, \
            profile_word, profile_honors_json, player_frames_json) VALUES \
            ('100', 'u-public-1', 'Alpha', NULL, 1404, 60, 5, 'done', 'original', \
            'hello world', '[]', '[]'), \
            ('200', 'u-public-2', 'Beta', NULL, 1300, 50, 0, 'none', 'original', \
            'other word', '[]', '[]'), \
            ('300', 'u-public-3', 'Gamma', NULL, 1200, 50, 0, 'none', 'original', \
            'third word', '[]', '[]')"
        ),
        format!(
            "INSERT INTO {time_tbl} (timestamp, status) VALUES \
            (1710000000, 0), (1710000060, 0)"
        ),
        format!(
            "INSERT INTO {wl_tbl} (time_id, user_id_key, character_id, score, rank) VALUES \
            (1, 1, 17, 2000, 1), (1, 2, 17, 1900, 2), (1, 3, 17, 1800, 3), \
            (2, 1, 17, 2300, 1), (2, 2, 17, 2200, 2), (2, 3, 17, 2100, 3), \
            (2, 1, 19, 9000, 1)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}

/// On top of a `*_with_history` seed: a new sample at `+120s` where a
/// new player, Delta (`400`), takes `rank`. The previous holder gets no
/// new row, so their last row still claims `rank` — they left the
/// tracked ranks. `character_id` picks the World Bloom table.
pub(crate) async fn seed_player_pushed_out(
    engine: &DatabaseEngine,
    event_id: i64,
    character_id: Option<i64>,
    rank: i64,
) {
    let rows = match character_id {
        Some(character_id) => format!(
            "INSERT INTO {} (time_id, user_id_key, character_id, score, rank) \
            VALUES (1710000120, 4, {character_id}, 99999, {rank})",
            intern(TableKind::WorldBloom, event_id)
        ),
        None => format!(
            "INSERT INTO {} (time_id, user_id_key, score, rank) \
            VALUES (1710000120, 4, 99999, {rank})",
            intern(TableKind::Event, event_id)
        ),
    };
    for sql in [
        format!(
            "INSERT INTO {} (user_id, unique_id, name) VALUES ('400', 'u-public-4', 'Delta')",
            intern(TableKind::EventUsers, event_id)
        ),
        format!(
            "INSERT INTO {} (time_id, timestamp, status) VALUES (1710000120, 1710000120, 0)",
            intern(TableKind::TimeId, event_id)
        ),
        rows,
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}

pub(crate) async fn seed_world_bloom_event_with_rank_changes(
    engine: &DatabaseEngine,
    event_id: i64,
) {
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let time_tbl = intern(TableKind::TimeId, event_id);
    let wl_tbl = intern(TableKind::WorldBloom, event_id);
    for sql in [
        format!(
            "INSERT INTO {users_tbl} \
            (user_id, unique_id, name, cheerful_team_id, card_id, card_level, \
            card_master_rank, card_special_training_status, card_default_image, \
            profile_word, profile_honors_json, player_frames_json) VALUES \
            ('100', 'u-public-1', 'Alpha', NULL, 1404, 60, 5, 'done', 'original', \
            'hello world', '[]', '[]'), \
            ('200', 'u-public-2', 'Beta', NULL, 1300, 50, 0, 'none', 'original', \
            'other word', '[]', '[]')"
        ),
        format!(
            "INSERT INTO {time_tbl} (timestamp, status) VALUES \
            (1710000000, 0), (1710000060, 0)"
        ),
        format!(
            "INSERT INTO {wl_tbl} (time_id, user_id_key, character_id, score, rank) VALUES \
            (1, 1, 17, 2000, 1), (1, 2, 17, 1900, 2), \
            (2, 2, 17, 2600, 1), (2, 1, 17, 2500, 2), \
            (1, 1, 19, 9000, 1), (2, 1, 19, 9100, 1)"
        ),
    ] {
        engine
            .conn()
            .execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
}
