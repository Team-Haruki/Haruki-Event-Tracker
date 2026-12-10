use serde::Deserialize;

use crate::api::error::ApiError;
use crate::api::extract::ApiAudience;
use crate::api::extract::parse_rank_query;
use crate::api::json::Json;
use crate::api::state::AppState;
use crate::model::api::{
    CloudCheckRoomResponseSchema, CloudLineResponseSchema, CloudRankInfoSchema,
    CloudRankProfileSchema, CloudRankQueryResponseSchema, CloudSpeedResponseSchema,
    CloudTraceResponseSchema, RankSnapshotsResponseSchema, RankingScoreGrowthSchema,
    RecordedRankData, WebRankingItemSchema,
};

use super::snapshot::{
    SnapshotBuildRequest, build_rank_snapshots_response, ensure_current_is_user, resolve_user_rank,
};
use super::trace::{SubjectTraceQuery, build_subject_trace_response};
use super::util::interval_seconds;
use crate::api::handler::leaderboard::round_metrics;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudQuery {
    user_id: Option<String>,
    interval: Option<i64>,
    unit_seconds: Option<i64>,
    include_adjacent: Option<bool>,
    skip_missing: Option<bool>,
    /// `query` / `check-room` only: add each row's `profile` block.
    include_profile: Option<bool>,
    subject_type: Option<String>,
    subject: Option<String>,
    limit: Option<u64>,
}

pub(crate) async fn cloud_query_for_scope(
    state: AppState,
    server: String,
    event_id: i64,
    character_id: Option<i64>,
    query: CloudQuery,
    raw_query: Option<String>,
    include_round_metrics: bool,
) -> Result<Json<CloudRankQueryResponseSchema>, ApiError> {
    let ranks = parse_rank_query(raw_query.as_deref()).unwrap_or_default();
    let include_adjacent = query.include_adjacent.unwrap_or(true);
    let include_profile = query.include_profile.unwrap_or(false);
    let snapshots = if !ranks.is_empty() {
        build_rank_snapshots_response(
            state.clone(),
            server.clone(),
            event_id,
            character_id,
            SnapshotBuildRequest {
                ranks,
                include_adjacent,
                include_metrics: false,
                interval: interval_seconds(query.interval),
                at: None,
                cache_prefix: "cloud:v2",
                audience: ApiAudience::Cloud,
                include_profile,
                cut: None,
            },
        )
        .await?
    } else if let Some(user_id) = query.user_id.as_deref().filter(|id| !id.trim().is_empty()) {
        // Rank and neighbours come from the same cut, so the user's row is
        // the one the snapshot shows at that rank.
        let (rank, cut) = resolve_user_rank(
            &state,
            &server,
            event_id,
            character_id,
            user_id,
            None,
            ApiAudience::Cloud,
        )
        .await?;
        let snapshots = build_rank_snapshots_response(
            state.clone(),
            server.clone(),
            event_id,
            character_id,
            SnapshotBuildRequest {
                ranks: vec![rank],
                include_adjacent,
                include_metrics: false,
                interval: interval_seconds(query.interval),
                at: None,
                cache_prefix: "cloud:v2",
                audience: ApiAudience::Cloud,
                include_profile,
                cut: Some(cut),
            },
        )
        .await?;
        ensure_current_is_user(&snapshots, rank, user_id)?;
        snapshots
    } else {
        return Err(ApiError::BadRequest("rank or userId is required".into()));
    };
    let skip_missing = query.skip_missing.unwrap_or(false);
    let mut ranks = cloud_infos_from_snapshots(&snapshots, skip_missing, include_profile)?;
    if include_round_metrics {
        round_metrics::enrich_cloud_rank_infos_with_trace_metrics(
            &state,
            &server,
            event_id,
            character_id,
            &mut ranks,
        )
        .await;
    }
    let first = snapshots.items.first();
    Ok(Json(CloudRankQueryResponseSchema {
        meta: snapshots.meta,
        ranks,
        previous: first
            .and_then(|item| item.previous.as_ref())
            .and_then(|item| cloud_info_for_row(item, None, include_profile)),
        next: first
            .and_then(|item| item.next.as_ref())
            .and_then(|item| cloud_info_for_row(item, None, include_profile)),
    }))
}

pub(crate) async fn cloud_check_room_for_scope(
    state: AppState,
    server: String,
    event_id: i64,
    character_id: Option<i64>,
    query: CloudQuery,
    raw_query: Option<String>,
) -> Result<Json<CloudCheckRoomResponseSchema>, ApiError> {
    let response = cloud_query_for_scope(
        state,
        server,
        event_id,
        character_id,
        query,
        raw_query,
        true,
    )
    .await?;
    let response = response.0;
    let ranks = response.ranks;
    let rank = ranks.first().cloned().ok_or(ApiError::NotFound)?;
    Ok(Json(CloudCheckRoomResponseSchema {
        meta: response.meta,
        rank,
        ranks,
        previous: response.previous,
        next: response.next,
    }))
}

pub(crate) async fn cloud_line_for_scope(
    state: AppState,
    server: String,
    event_id: i64,
    character_id: Option<i64>,
    mut query: CloudQuery,
    raw_query: Option<String>,
) -> Result<Json<CloudLineResponseSchema>, ApiError> {
    query.include_adjacent = Some(false);
    // A line is a border score, not a player: it never carries a profile.
    query.include_profile = Some(false);
    let response = cloud_query_for_scope(
        state,
        server,
        event_id,
        character_id,
        query,
        raw_query,
        false,
    )
    .await?;
    let response = response.0;
    Ok(Json(CloudLineResponseSchema {
        meta: response.meta,
        ranks: response
            .ranks
            .into_iter()
            .map(|mut rank| {
                rank.name.clear();
                rank
            })
            .collect(),
    }))
}

pub(crate) async fn cloud_speed_for_scope(
    state: AppState,
    server: String,
    event_id: i64,
    character_id: Option<i64>,
    query: CloudQuery,
    raw_query: Option<String>,
) -> Result<Json<CloudSpeedResponseSchema>, ApiError> {
    let interval = interval_seconds(query.interval);
    let unit_seconds = query.unit_seconds.unwrap_or(3600).clamp(1, 86_400);
    let snapshots = build_rank_snapshots_response(
        state,
        server,
        event_id,
        character_id,
        SnapshotBuildRequest {
            ranks: parse_rank_query(raw_query.as_deref())?,
            include_adjacent: false,
            include_metrics: true,
            interval,
            at: None,
            cache_prefix: "cloud:v2",
            audience: ApiAudience::Cloud,
            include_profile: false,
            cut: None,
        },
    )
    .await?;
    let speeds =
        cloud_infos_from_snapshots(&snapshots, query.skip_missing.unwrap_or(false), false)?
            .into_iter()
            .map(|mut info| {
                if let Some(speed) = info.speed {
                    info.speed = Some(speed * unit_seconds / interval.max(1));
                }
                info.speed_window = Some(interval);
                info
            })
            .collect();
    Ok(Json(CloudSpeedResponseSchema {
        meta: snapshots.meta,
        speeds,
        interval_seconds: interval,
        unit_seconds,
    }))
}

pub(crate) async fn cloud_trace_for_scope(
    state: AppState,
    server: String,
    event_id: i64,
    character_id: Option<i64>,
    query: CloudQuery,
) -> Result<Json<CloudTraceResponseSchema>, ApiError> {
    let subject_type = query.subject_type.unwrap_or_else(|| "user".to_owned());
    let subject = query
        .subject
        .or(query.user_id)
        .ok_or_else(|| ApiError::BadRequest("subject is required".into()))?;
    let trace = build_subject_trace_response(
        state,
        server,
        event_id,
        character_id,
        subject,
        SubjectTraceQuery {
            subject_type: Some(subject_type),
            include_current: Some(true),
            start_time: None,
            end_time: None,
            cursor: None,
            limit: query.limit,
        },
        round_metrics::CLOUD_ROUND_METRICS_CACHE_PREFIX,
        ApiAudience::Cloud,
    )
    .await?;
    let name = trace
        .user_data
        .as_ref()
        .map(|user| user.name.clone())
        .or_else(|| {
            trace
                .current
                .as_ref()
                .and_then(|current| current.user_data.as_ref().map(|user| user.name.clone()))
        })
        .unwrap_or_default();
    let rank_data = trace
        .rank_data
        .iter()
        .filter_map(|data| cloud_info_from_rank_data(data, Some(name.as_str()), None))
        .collect();
    Ok(Json(CloudTraceResponseSchema {
        meta: trace.meta,
        subject: trace.subject,
        rank_data,
    }))
}

fn cloud_infos_from_snapshots(
    snapshots: &RankSnapshotsResponseSchema,
    skip_missing: bool,
    include_profile: bool,
) -> Result<Vec<CloudRankInfoSchema>, ApiError> {
    let mut out = Vec::with_capacity(snapshots.items.len());
    for item in &snapshots.items {
        if let Some(current) = item.current.as_ref()
            && let Some(info) = cloud_info_for_row(current, item.metrics.as_ref(), include_profile)
        {
            out.push(info);
            continue;
        }
        if !skip_missing {
            return Err(ApiError::NotFound);
        }
    }
    if out.is_empty() {
        return Err(ApiError::NotFound);
    }
    Ok(out)
}

/// A row of a query or check-room answer, with its `profile` block when the
/// request asked for one; requested and adjacent rows are treated alike.
fn cloud_info_for_row(
    item: &WebRankingItemSchema,
    metrics: Option<&RankingScoreGrowthSchema>,
    include_profile: bool,
) -> Option<CloudRankInfoSchema> {
    let mut info = cloud_info_from_item_with_metrics(item, metrics)?;
    if include_profile {
        info.profile = item
            .user_data
            .as_ref()
            .and_then(CloudRankProfileSchema::from_user);
    }
    Some(info)
}

fn cloud_info_from_item_with_metrics(
    item: &WebRankingItemSchema,
    metrics: Option<&RankingScoreGrowthSchema>,
) -> Option<CloudRankInfoSchema> {
    let name = item
        .user_data
        .as_ref()
        .map(|user| user.name.as_str())
        .unwrap_or_default();
    cloud_info_from_rank_data(&item.rank_data, Some(name), metrics)
}

fn cloud_info_from_rank_data(
    rank_data: &RecordedRankData,
    name: Option<&str>,
    metrics: Option<&RankingScoreGrowthSchema>,
) -> Option<CloudRankInfoSchema> {
    let (rank, user_id, score, timestamp, character_id) = match rank_data {
        RecordedRankData::Normal(data) => (
            data.rank,
            data.user_id.clone(),
            data.score,
            data.timestamp,
            None,
        ),
        RecordedRankData::WorldBloom(data) => (
            data.rank,
            data.user_id.clone(),
            data.score,
            data.timestamp,
            data.character_id,
        ),
    };
    if rank <= 0 {
        return None;
    }
    Some(CloudRankInfoSchema {
        rank,
        user_id: (!user_id.is_empty()).then_some(user_id),
        name: name.unwrap_or_default().to_owned(),
        score,
        timestamp,
        average_round: None,
        average_pt: None,
        latest_pt: metrics.and_then(|metrics| {
            metrics
                .score_earlier
                .map(|earlier| metrics.score_latest - earlier)
        }),
        speed: metrics.and_then(|metrics| metrics.growth),
        min20_times_3_speed: None,
        hour_round: None,
        record_start_at: None,
        speed_window: metrics.and_then(|metrics| metrics.time_diff),
        character_id,
        profile: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::handler::leaderboard::service::util::meta;
    use crate::api::limiter::ApiQueryLimiter;
    use crate::api::realtime::RealtimeHub;
    use crate::api::state::AppState;
    use crate::api::ws_ticket::WsTicketStore;
    use crate::config::ApiQueryConfig;
    use crate::db::query::web::tests::{
        seed_normal_event_with_history, seed_world_bloom_event_with_history, sqlite_engine,
    };
    use crate::db::schema::create_event_tables;
    use crate::db::table_name::{TableKind, intern};
    use crate::model::enums::SekaiServerRegion;
    use crate::privacy::UidAnonymizer;
    use sonic_rs::JsonValueTrait;
    use std::collections::HashMap;
    use std::sync::Arc;

    const NORMAL_EVENT: i64 = 801;
    const WORLD_BLOOM_EVENT: i64 = 802;

    async fn test_state() -> AppState {
        let engine = sqlite_engine().await;
        create_event_tables(&engine, SekaiServerRegion::Jp, NORMAL_EVENT, false)
            .await
            .unwrap();
        seed_normal_event_with_history(&engine, NORMAL_EVENT).await;
        create_event_tables(&engine, SekaiServerRegion::Jp, WORLD_BLOOM_EVENT, true)
            .await
            .unwrap();
        seed_world_bloom_event_with_history(&engine, WORLD_BLOOM_EVENT).await;
        AppState::new(
            HashMap::from([(SekaiServerRegion::Jp, Arc::new(engine))]),
            None,
            ApiQueryLimiter::new(ApiQueryConfig::default(), [SekaiServerRegion::Jp]),
            UidAnonymizer::disabled(),
            None,
            RealtimeHub::new(),
            WsTicketStore::default(),
        )
    }

    fn query() -> CloudQuery {
        CloudQuery {
            user_id: None,
            interval: Some(60),
            unit_seconds: Some(120),
            include_adjacent: Some(true),
            skip_missing: Some(false),
            include_profile: None,
            subject_type: None,
            subject: None,
            limit: Some(10),
        }
    }

    #[tokio::test]
    async fn cloud_endpoints_cover_normal_and_world_bloom_scopes() {
        let state = test_state().await;

        let response = cloud_query_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            query(),
            Some("rank=2".into()),
            false,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(response.ranks[0].rank, 2);
        assert_eq!(response.previous.unwrap().rank, 1);
        assert_eq!(response.next.unwrap().rank, 3);

        let check_room = cloud_check_room_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            query(),
            Some("ranks=1,2".into()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(check_room.rank.rank, 1);
        assert_eq!(check_room.ranks.len(), 2);

        let line = cloud_line_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            query(),
            Some("rank=1&rank=3".into()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(line.ranks.len(), 2);
        assert!(line.ranks.iter().all(|rank| rank.name.is_empty()));

        let speed = cloud_speed_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            query(),
            Some("rank=1".into()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(speed.interval_seconds, 60);
        assert_eq!(speed.unit_seconds, 120);

        let world = cloud_query_for_scope(
            state,
            "jp".into(),
            WORLD_BLOOM_EVENT,
            Some(17),
            query(),
            Some("rank=1".into()),
            false,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(world.ranks[0].character_id, Some(17));
    }

    #[tokio::test]
    async fn cloud_profile_is_sent_only_when_asked_for() {
        let state = test_state().await;
        let mut with_profile = query();
        with_profile.include_profile = Some(true);

        let rich = cloud_check_room_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            with_profile,
            Some("ranks=1,2".into()),
        )
        .await
        .unwrap()
        .0;
        let profile = rich
            .rank
            .profile
            .as_ref()
            .expect("rank 1 carries a profile");
        assert_eq!(profile.card_id, Some(1404));
        assert_eq!(profile.card_master_rank, Some(5));
        assert_eq!(
            profile.card_special_training_status.as_deref(),
            Some("done")
        );
        assert_eq!(
            rich.ranks[1].profile.as_ref().and_then(|p| p.card_id),
            Some(1300)
        );
        // An adjacent row is a player too and carries the same block.
        assert_eq!(
            rich.next
                .as_ref()
                .and_then(|next| next.profile.as_ref())
                .and_then(|p| p.card_id),
            Some(1300)
        );
        // The word and the honour missions stay web-only.
        let body = sonic_rs::to_string(&rich.rank).expect("serialize rank");
        assert!(body.contains("\"cardId\":1404"));
        assert!(!body.contains("profileWord"));
        assert!(!body.contains("hello world"));

        // Asking without the flag afterwards still gets the name-only row:
        // the two snapshots do not share a cache entry.
        let plain = cloud_query_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            query(),
            Some("rank=1".into()),
            false,
        )
        .await
        .unwrap()
        .0;
        assert!(plain.ranks[0].profile.is_none());
        assert!(
            !sonic_rs::to_string(&plain.ranks[0])
                .unwrap()
                .contains("profile")
        );

        // A line is a border score: the flag does nothing there.
        let mut line_query = query();
        line_query.include_profile = Some(true);
        let line = cloud_line_for_scope(
            state,
            "jp".into(),
            NORMAL_EVENT,
            None,
            line_query,
            Some("rank=1&rank=3".into()),
        )
        .await
        .unwrap()
        .0;
        assert!(line.ranks.iter().all(|rank| rank.profile.is_none()));
    }

    #[test]
    fn cloud_profile_is_absent_for_a_row_with_nothing_to_draw() {
        use crate::model::api::RecordedUserNameSchema;
        let bare = RecordedUserNameSchema {
            user_id: "1".into(),
            name: "Name".into(),
            cheerful_team_id: None,
            card_id: None,
            card_level: None,
            card_master_rank: None,
            card_special_training_status: None,
            card_default_image: None,
            profile_word: Some("word only".into()),
            profile_honors: Vec::new(),
            user_honor_missions: Vec::new(),
            user_player_frames: Vec::new(),
        };
        assert!(CloudRankProfileSchema::from_user(&bare).is_none());
        let team = RecordedUserNameSchema {
            cheerful_team_id: Some(7),
            ..bare
        };
        assert_eq!(
            CloudRankProfileSchema::from_user(&team).and_then(|p| p.cheerful_team_id),
            Some(7)
        );
    }

    #[tokio::test]
    async fn cloud_user_query_is_not_found_once_the_player_left_the_ranks() {
        use sea_orm::ConnectionTrait;
        let state = test_state().await;
        let (_, engine) = crate::api::extract::resolve_region_engine(&state, "jp").unwrap();
        // Player 300 (rank 3) is pushed out by 400; 300 gets no new row.
        for sql in [
            format!(
                "INSERT INTO {} (user_id, unique_id, name) VALUES ('400', 'u-public-4', 'Delta')",
                intern(TableKind::EventUsers, NORMAL_EVENT)
            ),
            format!(
                "INSERT INTO {} (time_id, timestamp, status) VALUES (1710000120, 1710000120, 0)",
                intern(TableKind::TimeId, NORMAL_EVENT)
            ),
            format!(
                "INSERT INTO {} (time_id, user_id_key, score, rank) VALUES (1710000120, 4, 1150, 3)",
                intern(TableKind::Event, NORMAL_EVENT)
            ),
        ] {
            engine.conn().execute_unprepared(&sql).await.unwrap();
        }
        let mut by_user = query();
        by_user.user_id = Some("300".into());
        let error = cloud_query_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            by_user,
            None,
            false,
        )
        .await
        .err()
        .expect("a player no longer ranked must not resolve to another player");
        assert!(matches!(error, ApiError::NotFound));

        let mut by_user = query();
        by_user.user_id = Some("400".into());
        let response =
            cloud_query_for_scope(state, "jp".into(), NORMAL_EVENT, None, by_user, None, false)
                .await
                .unwrap()
                .0;
        assert_eq!(response.ranks[0].rank, 3);
        assert_eq!(response.ranks[0].user_id.as_deref(), Some("400"));
    }

    #[tokio::test]
    async fn cloud_query_resolves_users_and_handles_missing_ranks() {
        let state = test_state().await;
        let mut by_user = query();
        by_user.user_id = Some("100".into());
        let response = cloud_query_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            by_user,
            None,
            false,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(response.ranks[0].rank, 1);

        let error = cloud_query_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            query(),
            None,
            false,
        )
        .await
        .err()
        .expect("query without rank or user must fail");
        assert!(matches!(error, ApiError::BadRequest(_)));

        let mut skip = query();
        skip.skip_missing = Some(true);
        let response = cloud_query_for_scope(
            state.clone(),
            "jp".into(),
            NORMAL_EVENT,
            None,
            skip,
            Some("ranks=1,999".into()),
            false,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(response.ranks.len(), 1);

        let error = cloud_query_for_scope(
            state,
            "jp".into(),
            NORMAL_EVENT,
            None,
            query(),
            Some("rank=999".into()),
            false,
        )
        .await
        .err()
        .expect("missing rank must fail");
        assert!(matches!(error, ApiError::NotFound));
    }

    #[tokio::test]
    async fn cloud_trace_supports_user_and_rank_subjects() {
        let state = test_state().await;
        let mut user = query();
        user.subject = Some("100".into());
        let trace = cloud_trace_for_scope(state.clone(), "jp".into(), NORMAL_EVENT, None, user)
            .await
            .unwrap()
            .0;
        assert_eq!(trace.subject.resolved_user_id.as_deref(), Some("100"));
        assert_eq!(trace.rank_data.len(), 2);

        let mut rank = query();
        rank.subject_type = Some("rank".into());
        rank.subject = Some("2".into());
        let trace = cloud_trace_for_scope(state.clone(), "jp".into(), NORMAL_EVENT, None, rank)
            .await
            .unwrap()
            .0;
        assert_eq!(trace.subject.resolved_rank, Some(2));

        let mut world = query();
        world.subject_type = Some("rank".into());
        world.subject = Some("1".into());
        let trace = cloud_trace_for_scope(state, "jp".into(), WORLD_BLOOM_EVENT, Some(17), world)
            .await
            .unwrap()
            .0;
        assert_eq!(trace.rank_data[0].character_id, Some(17));
    }

    #[test]
    fn cloud_rank_info_serializes_round_metric_fields() {
        let info = CloudRankInfoSchema {
            rank: 100,
            user_id: Some("12345".to_owned()),
            name: "User".to_owned(),
            score: 1_500_000,
            timestamp: 1_704_067_200,
            average_round: Some(2),
            average_pt: Some(250_000),
            latest_pt: Some(300_000),
            speed: Some(600_000),
            min20_times_3_speed: Some(900_000),
            hour_round: Some(2),
            record_start_at: Some(1_704_060_000_000),
            speed_window: Some(3_600),
            character_id: Some(25),
            profile: None,
        };

        let value = sonic_rs::to_value(&info).expect("serialize rank info");
        assert_eq!(value["averageRound"].as_i64(), Some(2));
        assert_eq!(value["averagePt"].as_i64(), Some(250_000));
        assert_eq!(value["latestPt"].as_i64(), Some(300_000));
        assert_eq!(value["min20Times3Speed"].as_i64(), Some(900_000));
        assert_eq!(value["hourRound"].as_i64(), Some(2));
        assert_eq!(value["recordStartAt"].as_i64(), Some(1_704_060_000_000));
    }

    #[test]
    fn cloud_check_room_response_serializes_batch_ranks() {
        let rank = CloudRankInfoSchema {
            rank: 1,
            user_id: Some("12345".to_owned()),
            name: "User".to_owned(),
            score: 1_550_000,
            timestamp: 1_704_067_200,
            average_round: None,
            average_pt: None,
            latest_pt: None,
            speed: None,
            min20_times_3_speed: None,
            hour_round: None,
            record_start_at: None,
            speed_window: None,
            character_id: None,
            profile: None,
        };
        let response = CloudCheckRoomResponseSchema {
            meta: meta("cn", 170, None, 1),
            rank: rank.clone(),
            ranks: vec![rank],
            previous: None,
            next: None,
        };

        let value = sonic_rs::to_value(&response).expect("serialize check-room response");
        assert_eq!(value["rank"]["rank"].as_i64(), Some(1));
        assert_eq!(value["ranks"][0]["rank"].as_i64(), Some(1));
    }
}
