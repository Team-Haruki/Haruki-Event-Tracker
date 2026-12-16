use axum::extract::{Path, Query, State};

use crate::api::error::ApiError;
use crate::api::extract::parse_rank_query;
use crate::api::json::Json;
use crate::api::leaderboard::{
    CloudQuery, cloud_check_room_for_scope, cloud_line_for_scope, cloud_query_for_scope,
    cloud_speed_for_scope, cloud_trace_for_scope,
};
use crate::api::state::QueryState;
use crate::model::api::{
    CloudCheckRoomResponseSchema, CloudLineResponseSchema, CloudRankQueryResponseSchema,
    CloudSpeedResponseSchema, CloudTraceResponseSchema,
};

// The query, line and check-room endpoints fall back to a user lookup
// when no usable ranks are supplied. Speed always requires explicit ranks.
fn optional_ranks(raw: Option<&str>) -> Vec<i64> {
    parse_rank_query(raw).unwrap_or_default()
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id))]
pub async fn total_query(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudRankQueryResponseSchema>, ApiError> {
    cloud_query_for_scope(
        state,
        server,
        event_id,
        None,
        query,
        optional_ranks(raw_query.as_deref()),
        true,
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id, character_id))]
pub async fn world_bloom_query(
    State(state): State<QueryState>,
    Path((server, event_id, character_id)): Path<(String, i64, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudRankQueryResponseSchema>, ApiError> {
    cloud_query_for_scope(
        state,
        server,
        event_id,
        Some(character_id),
        query,
        optional_ranks(raw_query.as_deref()),
        true,
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id))]
pub async fn total_check_room(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudCheckRoomResponseSchema>, ApiError> {
    cloud_check_room_for_scope(
        state,
        server,
        event_id,
        None,
        query,
        optional_ranks(raw_query.as_deref()),
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id, character_id))]
pub async fn world_bloom_check_room(
    State(state): State<QueryState>,
    Path((server, event_id, character_id)): Path<(String, i64, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudCheckRoomResponseSchema>, ApiError> {
    cloud_check_room_for_scope(
        state,
        server,
        event_id,
        Some(character_id),
        query,
        optional_ranks(raw_query.as_deref()),
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id))]
pub async fn total_line(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudLineResponseSchema>, ApiError> {
    cloud_line_for_scope(
        state,
        server,
        event_id,
        None,
        query,
        optional_ranks(raw_query.as_deref()),
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id, character_id))]
pub async fn world_bloom_line(
    State(state): State<QueryState>,
    Path((server, event_id, character_id)): Path<(String, i64, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudLineResponseSchema>, ApiError> {
    cloud_line_for_scope(
        state,
        server,
        event_id,
        Some(character_id),
        query,
        optional_ranks(raw_query.as_deref()),
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id))]
pub async fn total_speed(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudSpeedResponseSchema>, ApiError> {
    cloud_speed_for_scope(
        state,
        server,
        event_id,
        None,
        query,
        parse_rank_query(raw_query.as_deref())?,
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query, raw_query), fields(server, event_id, character_id))]
pub async fn world_bloom_speed(
    State(state): State<QueryState>,
    Path((server, event_id, character_id)): Path<(String, i64, i64)>,
    Query(query): Query<CloudQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Result<Json<CloudSpeedResponseSchema>, ApiError> {
    cloud_speed_for_scope(
        state,
        server,
        event_id,
        Some(character_id),
        query,
        parse_rank_query(raw_query.as_deref())?,
    )
    .await
    .map(Json)
}

#[tracing::instrument(skip(state, query), fields(server, event_id))]
pub async fn total_trace(
    State(state): State<QueryState>,
    Path((server, event_id)): Path<(String, i64)>,
    Query(query): Query<CloudQuery>,
) -> Result<Json<CloudTraceResponseSchema>, ApiError> {
    cloud_trace_for_scope(state, server, event_id, None, query)
        .await
        .map(Json)
}

#[tracing::instrument(skip(state, query), fields(server, event_id, character_id))]
pub async fn world_bloom_trace(
    State(state): State<QueryState>,
    Path((server, event_id, character_id)): Path<(String, i64, i64)>,
    Query(query): Query<CloudQuery>,
) -> Result<Json<CloudTraceResponseSchema>, ApiError> {
    cloud_trace_for_scope(state, server, event_id, Some(character_id), query)
        .await
        .map(Json)
}
