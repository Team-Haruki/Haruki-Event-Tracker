use crate::cache_epoch::lower_server;
use std::fmt::Write;

pub(super) fn value_key(server: &str, event_id: i64, epoch: i64, suffix: &str) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:v{epoch}:{suffix}")
}

pub(super) fn static_value_key(server: &str, event_id: i64, suffix: &str) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:static:{suffix}")
}

pub(super) fn negative_key(server: &str, event_id: i64, epoch: i64, suffix: &str) -> String {
    format!("{}:not_found", value_key(server, event_id, epoch, suffix))
}

pub(super) fn gzip_key(value_key: &str) -> String {
    format!("{value_key}:gz")
}

pub(super) fn dirty_flight_key(server: &str, event_id: i64, epoch: i64, suffix: &str) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:dirty:v{epoch}:{suffix}")
}

pub(super) fn lookup_flight_key(server: &str, event_id: i64, epoch: i64, suffix: &str) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:lookup:v{epoch}:{suffix}")
}

pub(super) fn static_lookup_flight_key(server: &str, event_id: i64, suffix: &str) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:static_lookup:{suffix}")
}

pub(super) fn gzip_flight_key(server: &str, event_id: i64, epoch: i64, suffix: &str) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:gzip:v{epoch}:{suffix}")
}

pub(super) fn gzip_lookup_flight_key(
    server: &str,
    event_id: i64,
    epoch: i64,
    suffix: &str,
) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:gzip_lookup:v{epoch}:{suffix}")
}

#[cfg(test)]
pub(super) fn control_cache_key(server: &str, event_id: i64) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:control")
}

pub(super) fn base_key(server: &str, event_id: i64) -> String {
    base_key_with_room(server, event_id, 0)
}

pub(super) fn base_key_with_room(server: &str, event_id: i64, extra: usize) -> String {
    let server = lower_server(server);
    let mut key = String::with_capacity(48 + server.len() + extra);
    let _ = write!(key, "haruki:tracker:{server}:{event_id}:api_cache");
    key
}

pub fn rank_suffix(kind: &str, rank: i64) -> String {
    format!("{kind}:rank:{rank}")
}

pub fn user_suffix(kind: &str, user_id: &str) -> String {
    format!("{kind}:user:{user_id}")
}

pub fn wb_rank_suffix(kind: &str, character_id: i64, rank: i64) -> String {
    format!("wb:{character_id}:{kind}:rank:{rank}")
}

pub fn batch_rank_suffix(kind: &str, ranks: &[i64]) -> String {
    let ranks = ranks
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!("{kind}:ranks:{ranks}")
}

pub fn wb_batch_rank_suffix(kind: &str, character_id: i64, ranks: &[i64]) -> String {
    let ranks = ranks
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!("wb:{character_id}:{kind}:ranks:{ranks}")
}
