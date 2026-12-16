//! Redis control keys shared by the API cache, standalone writer and cluster reader.

use redis::AsyncCommands;
use redis::aio::ConnectionManager;

const DIRTY_TTL_SECS: u64 = 300;

pub async fn begin_event_update(
    conn: &mut ConnectionManager,
    server: impl std::fmt::Display,
    event_id: i64,
) -> Result<(), redis::RedisError> {
    conn.set_ex::<_, _, ()>(
        dirty_key(&server.to_string(), event_id),
        "1",
        DIRTY_TTL_SECS,
    )
    .await
}

/// Bumps the event's cache epoch and clears its dirty flag; returns the new
/// epoch (the `version` realtime `updated` pushes carry).
pub async fn finish_event_update(
    conn: &mut ConnectionManager,
    server: impl std::fmt::Display,
    event_id: i64,
) -> Result<i64, redis::RedisError> {
    let server = server.to_string();
    let mut pipe = redis::pipe();
    pipe.incr(epoch_key(&server, event_id), 1)
        .del(dirty_key(&server, event_id))
        .ignore();
    let (epoch,) = pipe.query_async::<(i64,)>(conn).await?;
    Ok(epoch)
}

pub async fn abort_event_update(
    conn: &mut ConnectionManager,
    server: impl std::fmt::Display,
    event_id: i64,
) -> Result<(), redis::RedisError> {
    conn.del::<_, ()>(dirty_key(&server.to_string(), event_id))
        .await
}

pub(crate) fn epoch_key(server: &str, event_id: i64) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:epoch")
}

pub(crate) fn dirty_key(server: &str, event_id: i64) -> String {
    let server = lower_server(server);
    format!("haruki:tracker:{server}:{event_id}:api_cache:dirty")
}

/// Server strings are lowercase everywhere in practice (routes are parsed
/// through `SekaiServerRegion`); allocate only for the odd caller that
/// passes an uppercase form. Key bytes are unchanged either way.
pub(crate) fn lower_server(server: &str) -> std::borrow::Cow<'_, str> {
    if server.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(server.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(server)
    }
}
