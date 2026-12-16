use crate::api::error::ApiError;
use crate::api::json::{EncodedJson, RawJson, accepts_gzip};
pub use crate::api::leaderboard::overview::{
    build_overview, build_overview_until, build_world_bloom_overview,
    build_world_bloom_overview_until,
};
pub use crate::api::leaderboard::response_cache::{
    cached_overview_bytes, cached_subject_trace_json, cached_trace_columns_json, cached_trace_rows,
};
use crate::api::leaderboard::{legacy, search};
use crate::api::state::QueryState;
use crate::db::query::web::{
    WebRankingCursor, WebRankingFilter, WebTraceFilter, WebUserSearchFilter,
};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;

const DEFAULT_PAGE_LIMIT: u64 = 100;
const MAX_PAGE_LIMIT: u64 = 500;
const DEFAULT_TRACE_LIMIT: u64 = 500;
const MAX_TRACE_LIMIT: u64 = 5000;
const MIN_SEARCH_LEN: usize = 2;
const MAX_SEARCH_LEN: usize = 300;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RankingSearchQuery {
    rank_min: Option<i64>,
    rank_max: Option<i64>,
    score_min: Option<i64>,
    score_max: Option<i64>,
    start_time: Option<i64>,
    end_time: Option<i64>,
    before: Option<i64>,
    after: Option<i64>,
    timestamp: Option<i64>,
    cursor: Option<String>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTraceQuery {
    start_time: Option<i64>,
    end_time: Option<i64>,
    cursor: Option<i64>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSearchQuery {
    unique_id: Option<String>,
    name: Option<String>,
    profile_word: Option<String>,
    card_id: Option<i64>,
    card_level: Option<i64>,
    card_master_rank: Option<i64>,
    card_special_training_status: Option<String>,
    card_default_image: Option<String>,
    cheerful_team_id: Option<i64>,
    cursor: Option<i64>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverviewQuery {
    interval: Option<i64>,
    at: Option<i64>,
}

impl OverviewQuery {
    fn interval_seconds(&self) -> i64 {
        self.interval.unwrap_or(3600).clamp(1, 86_400)
    }

    fn playback_at(&self) -> Option<i64> {
        self.at.filter(|timestamp| *timestamp > 0)
    }
}

#[tracing::instrument(skip(state, query), fields(server, event_id))]
pub async fn rankings(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<RankingSearchQuery>,
) -> Result<RawJson, ApiError> {
    legacy::rankings(&state, &server, event_id, None, query.into_filter()?)
        .await
        .map(RawJson)
}

#[tracing::instrument(skip(state, query, headers), fields(server, event_id))]
pub async fn overview(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<OverviewQuery>,
    headers: HeaderMap,
) -> Result<EncodedJson, ApiError> {
    legacy::overview(
        &state,
        &server,
        event_id,
        None,
        query.interval_seconds(),
        query.playback_at(),
        accepts_gzip(&headers),
    )
    .await
    .map(EncodedJson::from)
}

#[tracing::instrument(skip(state, query), fields(server, event_id, character_id))]
pub async fn world_bloom_rankings(
    State(state): State<QueryState>,
    Path((server, event_id, character_id)): Path<(String, i64, i64)>,
    Query(query): Query<RankingSearchQuery>,
) -> Result<RawJson, ApiError> {
    legacy::rankings(
        &state,
        &server,
        event_id,
        Some(character_id),
        query.into_filter()?,
    )
    .await
    .map(RawJson)
}

#[tracing::instrument(skip(state, query, headers), fields(server, event_id, character_id))]
pub async fn world_bloom_overview(
    State(state): State<QueryState>,
    Path((server, event_id, character_id)): Path<(String, i64, i64)>,
    Query(query): Query<OverviewQuery>,
    headers: HeaderMap,
) -> Result<EncodedJson, ApiError> {
    legacy::overview(
        &state,
        &server,
        event_id,
        Some(character_id),
        query.interval_seconds(),
        query.playback_at(),
        accepts_gzip(&headers),
    )
    .await
    .map(EncodedJson::from)
}

#[tracing::instrument(skip(state, query, user_id), fields(server, event_id))]
pub async fn user_trace(
    State(state): State<QueryState>,
    Path((server, event_id, user_id)): Path<(String, i64, String)>,
    Query(query): Query<UserTraceQuery>,
) -> Result<RawJson, ApiError> {
    legacy::user_trace(
        &state,
        &server,
        event_id,
        None,
        &user_id,
        query.into_filter()?,
    )
    .await
    .map(RawJson)
}

#[tracing::instrument(skip(state, query, user_id), fields(server, event_id, character_id))]
pub async fn world_bloom_user_trace(
    State(state): State<QueryState>,
    Path((server, event_id, character_id, user_id)): Path<(String, i64, i64, String)>,
    Query(query): Query<UserTraceQuery>,
) -> Result<RawJson, ApiError> {
    legacy::user_trace(
        &state,
        &server,
        event_id,
        Some(character_id),
        &user_id,
        query.into_filter()?,
    )
    .await
    .map(RawJson)
}

#[tracing::instrument(skip(state, query), fields(server, event_id))]
pub async fn users(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<UserSearchQuery>,
) -> Result<RawJson, ApiError> {
    search::users(&state, &server, event_id, query.into_filter()?)
        .await
        .map(RawJson)
}

impl RankingSearchQuery {
    fn into_filter(self) -> Result<WebRankingFilter, ApiError> {
        if let (Some(min), Some(max)) = (self.rank_min, self.rank_max)
            && min > max
        {
            return Err(ApiError::BadRequest("rankMin must be <= rankMax".into()));
        }
        if let (Some(min), Some(max)) = (self.score_min, self.score_max)
            && min > max
        {
            return Err(ApiError::BadRequest("scoreMin must be <= scoreMax".into()));
        }
        if let (Some(start), Some(end)) = (self.start_time, self.end_time)
            && start > end
        {
            return Err(ApiError::BadRequest("startTime must be <= endTime".into()));
        }
        Ok(WebRankingFilter {
            rank_min: self.rank_min,
            rank_max: self.rank_max,
            rank_in: None,
            score_min: self.score_min,
            score_max: self.score_max,
            start_time: self.start_time,
            end_time: self.end_time,
            before: self.before,
            after: self.after,
            timestamp: self.timestamp,
            as_of_time_id: None,
            cursor: parse_ranking_cursor(self.cursor.as_deref())?,
            limit: clamp_limit(self.limit, DEFAULT_PAGE_LIMIT, MAX_PAGE_LIMIT),
        })
    }
}

impl UserTraceQuery {
    fn into_filter(self) -> Result<WebTraceFilter, ApiError> {
        if let (Some(start), Some(end)) = (self.start_time, self.end_time)
            && start > end
        {
            return Err(ApiError::BadRequest("startTime must be <= endTime".into()));
        }
        Ok(WebTraceFilter {
            start_time: self.start_time,
            end_time: self.end_time,
            cursor: self.cursor,
            limit: Some(clamp_limit(
                self.limit,
                DEFAULT_TRACE_LIMIT,
                MAX_TRACE_LIMIT,
            )),
        })
    }
}

impl UserSearchQuery {
    pub(crate) fn into_filter(self) -> Result<WebUserSearchFilter, ApiError> {
        if self.unique_id.is_none()
            && self.name.is_none()
            && self.profile_word.is_none()
            && self.card_id.is_none()
            && self.card_level.is_none()
            && self.card_master_rank.is_none()
            && self.card_special_training_status.is_none()
            && self.card_default_image.is_none()
            && self.cheerful_team_id.is_none()
        {
            return Err(ApiError::BadRequest(
                "at least one user search filter is required".into(),
            ));
        }
        validate_search_text(self.name.as_deref(), "name")?;
        validate_search_text(self.profile_word.as_deref(), "profileWord")?;
        for (value, field) in [
            (self.unique_id.as_deref(), "uniqueId"),
            (
                self.card_special_training_status.as_deref(),
                "cardSpecialTrainingStatus",
            ),
            (self.card_default_image.as_deref(), "cardDefaultImage"),
        ] {
            validate_search_len(value, field, 1)?;
        }
        Ok(WebUserSearchFilter {
            unique_id: self.unique_id,
            name: self.name,
            profile_word: self.profile_word,
            card_id: self.card_id,
            card_level: self.card_level,
            card_master_rank: self.card_master_rank,
            card_special_training_status: self.card_special_training_status,
            card_default_image: self.card_default_image,
            cheerful_team_id: self.cheerful_team_id,
            cursor: self.cursor,
            limit: clamp_limit(self.limit, DEFAULT_PAGE_LIMIT, MAX_PAGE_LIMIT),
        })
    }
}

fn clamp_limit(limit: Option<u64>, default: u64, max: u64) -> u64 {
    limit.unwrap_or(default).clamp(1, max)
}

fn validate_search_text(raw: Option<&str>, field: &str) -> Result<(), ApiError> {
    validate_search_len(raw, field, MIN_SEARCH_LEN)
}

fn validate_search_len(raw: Option<&str>, field: &str, min_len: usize) -> Result<(), ApiError> {
    if let Some(value) = raw
        && !(min_len..=MAX_SEARCH_LEN).contains(&value.chars().take(MAX_SEARCH_LEN + 1).count())
    {
        return Err(ApiError::BadRequest(format!(
            "{field} must be between {min_len} and {MAX_SEARCH_LEN} characters"
        )));
    }
    Ok(())
}

fn parse_ranking_cursor(raw: Option<&str>) -> Result<Option<WebRankingCursor>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let parts = raw
        .split(':')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ApiError::BadRequest("invalid cursor".into()))?;
    match parts.as_slice() {
        [timestamp, rank, user_id_key] => Ok(Some(WebRankingCursor {
            timestamp: *timestamp,
            rank: *rank,
            user_id_key: *user_id_key,
        })),
        _ => Err(ApiError::BadRequest("invalid cursor".into())),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::leaderboard::legacy::encode_ranking_cursor;
    use crate::api::limiter::ApiQueryLimiter;
    use crate::api::state::AppState;
    use crate::api::ws_ticket::WsTicketStore;
    use crate::config::ApiQueryConfig;
    use crate::db::query::web::tests::{
        seed_normal_event_with_history, seed_world_bloom_event_with_history, sqlite_engine,
    };
    use crate::db::schema::create_event_tables;
    use crate::model::enums::SekaiServerRegion;
    use crate::privacy::UidAnonymizer;
    use crate::realtime::RealtimeHub;
    use axum::extract::{Path, Query, State};
    use axum::response::IntoResponse;
    use std::collections::HashMap;
    use std::sync::Arc;

    pub(crate) const NORMAL_EVENT: i64 = 821;
    pub(crate) const WORLD_BLOOM_EVENT: i64 = 822;

    pub(crate) async fn test_state(anonymization: bool) -> AppState {
        test_state_with_cache(anonymization, None).await
    }

    pub(crate) async fn test_state_with_cache(
        anonymization: bool,
        cache: Option<crate::api::cache::ApiCache>,
    ) -> AppState {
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
            cache,
            ApiQueryLimiter::new(ApiQueryConfig::default(), [SekaiServerRegion::Jp]),
            if anonymization {
                UidAnonymizer::enabled("test-salt")
            } else {
                UidAnonymizer::disabled()
            },
            None,
            RealtimeHub::new(),
            WsTicketStore::default(),
        )
    }

    fn ranking_query() -> RankingSearchQuery {
        RankingSearchQuery {
            rank_min: Some(1),
            rank_max: Some(3),
            score_min: None,
            score_max: None,
            start_time: None,
            end_time: None,
            before: None,
            after: None,
            timestamp: Some(1_710_000_060),
            cursor: None,
            limit: Some(2),
        }
    }

    #[tokio::test]
    async fn public_web_handlers_query_rankings_traces_and_users() {
        let state = test_state(true).await;
        let normal_user_id =
            state
                .anonymizer()
                .public_user_id(SekaiServerRegion::Jp, NORMAL_EVENT, "100");
        let world_user_id =
            state
                .anonymizer()
                .public_user_id(SekaiServerRegion::Jp, WORLD_BLOOM_EVENT, "100");
        let page = rankings(
            State(state.query().clone()),
            Path(("jp".into(), NORMAL_EVENT)),
            Query(ranking_query()),
        )
        .await
        .unwrap();
        assert!(!page.0.is_empty());

        let world_page = world_bloom_rankings(
            State(state.query().clone()),
            Path(("jp".into(), WORLD_BLOOM_EVENT, 17)),
            Query(ranking_query()),
        )
        .await
        .unwrap();
        assert!(!world_page.0.is_empty());

        let trace_query = UserTraceQuery {
            start_time: Some(1_710_000_000),
            end_time: Some(1_710_000_060),
            cursor: None,
            limit: Some(10),
        };
        let trace = user_trace(
            State(state.query().clone()),
            Path(("jp".into(), NORMAL_EVENT, normal_user_id)),
            Query(trace_query),
        )
        .await
        .unwrap();
        assert!(!trace.0.is_empty());

        let world_trace = world_bloom_user_trace(
            State(state.query().clone()),
            Path(("jp".into(), WORLD_BLOOM_EVENT, 17, world_user_id)),
            Query(UserTraceQuery {
                start_time: None,
                end_time: None,
                cursor: None,
                limit: Some(10),
            }),
        )
        .await
        .unwrap();
        assert!(!world_trace.0.is_empty());

        let users = users(
            State(state.query().clone()),
            Path(("jp".into(), NORMAL_EVENT)),
            Query(UserSearchQuery {
                unique_id: None,
                name: Some("Alpha".into()),
                profile_word: Some("hello".into()),
                card_id: Some(1404),
                card_level: Some(60),
                card_master_rank: Some(5),
                card_special_training_status: Some("done".into()),
                card_default_image: Some("original".into()),
                cheerful_team_id: None,
                cursor: None,
                limit: Some(10),
            }),
        )
        .await
        .unwrap();
        assert!(!users.0.is_empty());
    }

    #[test]
    fn public_web_overview_handlers_cover_normal_and_world_bloom() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let state = test_state(true).await;
                        let normal = overview(
                            State(state.query().clone()),
                            Path(("jp".into(), NORMAL_EVENT)),
                            Query(OverviewQuery {
                                interval: Some(60),
                                at: Some(1_710_000_060),
                            }),
                            HeaderMap::new(),
                        )
                        .await
                        .unwrap();
                        assert!(normal.into_response().status().is_success());

                        let world = world_bloom_overview(
                            State(state.query().clone()),
                            Path(("jp".into(), WORLD_BLOOM_EVENT, 17)),
                            Query(OverviewQuery {
                                interval: Some(60),
                                at: Some(1_710_000_060),
                            }),
                            HeaderMap::new(),
                        )
                        .await
                        .unwrap();
                        assert!(world.into_response().status().is_success());
                    });
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[tokio::test]
    async fn public_web_handlers_reject_invalid_filters_and_privacy_configuration() {
        assert!(matches!(
            ranking_query_with_bounds(Some(3), Some(1), None, None, None, None).into_filter(),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            ranking_query_with_bounds(None, None, Some(2), Some(1), None, None).into_filter(),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            ranking_query_with_bounds(None, None, None, None, Some(2), Some(1)).into_filter(),
            Err(ApiError::BadRequest(_))
        ));
        let mut bad_cursor = ranking_query();
        bad_cursor.cursor = Some("bad".into());
        assert!(bad_cursor.into_filter().is_err());
        assert!(parse_ranking_cursor(Some("1:2")).is_err());
        let no_filters = UserSearchQuery {
            unique_id: None,
            name: None,
            profile_word: None,
            card_id: None,
            card_level: None,
            card_master_rank: None,
            card_special_training_status: None,
            card_default_image: None,
            cheerful_team_id: None,
            cursor: None,
            limit: None,
        };
        assert!(no_filters.into_filter().is_err());
        assert!(
            UserTraceQuery {
                start_time: Some(2),
                end_time: Some(1),
                cursor: None,
                limit: None,
            }
            .into_filter()
            .is_err()
        );

        let state = test_state(false).await;
        let error = rankings(
            State(state.query().clone()),
            Path(("jp".into(), NORMAL_EVENT)),
            Query(ranking_query()),
        )
        .await
        .err()
        .expect("privacy-disabled web API must fail");
        assert!(matches!(error, ApiError::BadRequest(_)));
    }

    fn ranking_query_with_bounds(
        rank_min: Option<i64>,
        rank_max: Option<i64>,
        score_min: Option<i64>,
        score_max: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
    ) -> RankingSearchQuery {
        RankingSearchQuery {
            rank_min,
            rank_max,
            score_min,
            score_max,
            start_time,
            end_time,
            before: None,
            after: None,
            timestamp: None,
            cursor: None,
            limit: None,
        }
    }

    #[test]
    fn ranking_cursor_round_trips() {
        let encoded = encode_ranking_cursor(WebRankingCursor {
            timestamp: 10,
            rank: 20,
            user_id_key: 30,
        });
        assert_eq!(encoded, "10:20:30");
        assert_eq!(
            parse_ranking_cursor(Some(&encoded)).unwrap(),
            Some(WebRankingCursor {
                timestamp: 10,
                rank: 20,
                user_id_key: 30,
            })
        );
    }

    #[test]
    fn clamps_limits() {
        assert_eq!(clamp_limit(None, 100, 500), 100);
        assert_eq!(clamp_limit(Some(0), 100, 500), 1);
        assert_eq!(clamp_limit(Some(999), 100, 500), 500);
    }

    #[test]
    fn rejects_tiny_search_text() {
        assert!(validate_search_text(Some("a"), "name").is_err());
        assert!(validate_search_text(Some("ab"), "name").is_ok());
    }
}
