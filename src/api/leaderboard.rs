//! Leaderboard queries shared by HTTP and WebSocket routes.
//! Return schemas or cached payloads. HTTP response construction belongs to handlers.
pub mod cloud;
pub(super) mod legacy;
pub mod overview;
pub mod response_cache;
pub mod round_metrics;
pub(super) mod search;
pub mod snapshot;
pub mod trace;
pub mod util;
pub mod web;

pub(super) use cloud::{
    CloudQuery, cloud_check_room_for_scope, cloud_line_for_scope, cloud_query_for_scope,
    cloud_speed_for_scope, cloud_trace_for_scope,
};
pub(super) use web::{
    OverviewPart, OverviewQuery, WebDetailQuery, web_check_room_for_scope, web_overview_for_scope,
    web_overview_part_for_scope, web_rank_detail_for_scope, web_status_for_scope,
    web_user_detail_for_scope,
};
