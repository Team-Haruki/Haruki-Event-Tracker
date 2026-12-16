use super::{ApiCache, CacheWriteContext, keys::base_key};
use crate::cache_epoch::{dirty_key, epoch_key};
use bytes::Bytes;
use redis::{AsyncCommands, aio::ConnectionManager};
use std::future::Future;
use std::sync::{
    LazyLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::time;

const READ_SCRIPT: &str = r#"
local epoch = redis.call('GET', KEYS[1])
if not epoch then
  epoch = 0
else
  epoch = tonumber(epoch)
end
local dirty = redis.call('EXISTS', KEYS[2])
if dirty == 1 then
  return {epoch, 1, '', 0, 0}
end
local value_key = ARGV[1] .. ':v' .. epoch .. ':' .. ARGV[2]
local value = redis.call('GET', value_key)
if value then
  return {epoch, 0, value, 0, 1}
end
local negative = redis.call('EXISTS', value_key .. ':not_found')
return {epoch, 0, '', negative, 0}
"#;
const WRITE_SCRIPT: &str = r#"
local current = redis.call('GET', KEYS[1])
if not current then
  current = 0
else
  current = tonumber(current)
end
if current ~= tonumber(ARGV[1]) then
  return 0
end
if redis.call('EXISTS', KEYS[2]) == 1 then
  return 0
end
redis.call('SETEX', KEYS[3], tonumber(ARGV[3]), ARGV[2])
return 1
"#;

static READ_SCRIPT_HANDLE: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(READ_SCRIPT));
static WRITE_SCRIPT_HANDLE: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(WRITE_SCRIPT));

pub(super) struct CacheConnections {
    conns: Vec<ConnectionManager>,
    next: AtomicUsize,
}

impl CacheConnections {
    pub(super) fn new(conns: Vec<ConnectionManager>) -> Self {
        assert!(
            !conns.is_empty(),
            "api cache requires at least one Redis connection"
        );
        Self {
            conns,
            next: AtomicUsize::new(0),
        }
    }

    fn connection(&self) -> ConnectionManager {
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.conns.len();
        self.conns[idx].clone()
    }
}

pub(super) enum L2CombinedRead {
    Dirty { epoch: i64 },
    Clean { epoch: i64, value: L2EncodedRead },
}
pub(super) enum L2ValueRead {
    Hit {
        bytes: Bytes,
        /// Remaining L2 life, when Redis reported one.
        remaining_ms: Option<u64>,
    },
    NotFound,
    Miss,
}

pub(super) enum L2EncodedRead {
    Gzip(Bytes),
    Identity(Bytes),
    NotFound,
    Miss,
}

impl ApiCache {
    pub(super) async fn read_l2_combined(
        &self,
        server: &str,
        event_id: i64,
        suffix: &str,
    ) -> Result<L2CombinedRead, redis::RedisError> {
        let mut conn = self.conns.connection();
        let base = base_key(server, event_id);
        let mut invocation = READ_SCRIPT_HANDLE.prepare_invoke();
        invocation
            .key(epoch_key(server, event_id))
            .key(dirty_key(server, event_id))
            .arg(base)
            .arg(suffix);
        let fut = invocation.invoke_async::<(i64, i64, Vec<u8>, i64, i64)>(&mut conn);
        let (epoch, dirty, value, negative, has_value) = self.with_timeout(fut).await?;
        if dirty != 0 {
            return Ok(L2CombinedRead::Dirty { epoch });
        }

        let value = if has_value != 0 {
            L2EncodedRead::Identity(Bytes::from(value))
        } else if negative != 0 {
            L2EncodedRead::NotFound
        } else {
            L2EncodedRead::Miss
        };
        Ok(L2CombinedRead::Clean { epoch, value })
    }

    /// Reads a value with its remaining L2 life (`PTTL`, same round trip),
    /// which bounds how long a static value may then serve from L1.
    pub(super) async fn read_l2_value(&self, key: &str) -> Result<L2ValueRead, redis::RedisError> {
        let mut conn = self.conns.connection();
        let mut pipe = redis::pipe();
        pipe.get(key).pttl(key).exists(format!("{key}:not_found"));
        let fut = pipe.query_async::<(Option<Vec<u8>>, i64, bool)>(&mut conn);
        let (value, pttl_ms, negative) = self.with_timeout(fut).await?;
        if let Some(bytes) = value {
            Ok(L2ValueRead::Hit {
                bytes: Bytes::from(bytes),
                // -1 (no expiry) and -2 (gone) mean "unknown" here.
                remaining_ms: u64::try_from(pttl_ms).ok(),
            })
        } else if negative {
            Ok(L2ValueRead::NotFound)
        } else {
            Ok(L2ValueRead::Miss)
        }
    }

    pub(super) async fn read_l2_encoded(
        &self,
        key: &str,
        gzip: Option<&str>,
    ) -> Result<L2EncodedRead, redis::RedisError> {
        let Some(gzip) = gzip else {
            return self.read_l2_value(key).await.map(|read| match read {
                L2ValueRead::Hit { bytes, .. } => L2EncodedRead::Identity(bytes),
                L2ValueRead::NotFound => L2EncodedRead::NotFound,
                L2ValueRead::Miss => L2EncodedRead::Miss,
            });
        };
        let mut conn = self.conns.connection();
        let mut pipe = redis::pipe();
        pipe.get(gzip).get(key).exists(format!("{key}:not_found"));
        let fut = pipe.query_async::<(Option<Vec<u8>>, Option<Vec<u8>>, bool)>(&mut conn);
        let (gzip, value, negative) = self.with_timeout(fut).await?;
        if let Some(bytes) = gzip {
            Ok(L2EncodedRead::Gzip(Bytes::from(bytes)))
        } else if let Some(bytes) = value {
            Ok(L2EncodedRead::Identity(Bytes::from(bytes)))
        } else if negative {
            Ok(L2EncodedRead::NotFound)
        } else {
            Ok(L2EncodedRead::Miss)
        }
    }

    pub(super) async fn write_l2_if_clean(
        &self,
        ctx: &CacheWriteContext,
        key: &str,
        bytes: Bytes,
        ttl_secs: u64,
    ) -> Result<bool, redis::RedisError> {
        let mut conn = self.conns.connection();
        let mut invocation = WRITE_SCRIPT_HANDLE.prepare_invoke();
        invocation
            .key(epoch_key(&ctx.server, ctx.event_id))
            .key(dirty_key(&ctx.server, ctx.event_id))
            .key(key)
            .arg(ctx.epoch)
            .arg(bytes.as_ref())
            .arg(ttl_secs);
        let fut = invocation.invoke_async::<i64>(&mut conn);
        self.with_timeout(fut).await.map(|written| written != 0)
    }

    pub(super) async fn write_l2_static(
        &self,
        key: &str,
        bytes: Bytes,
        ttl_secs: u64,
    ) -> Result<(), redis::RedisError> {
        let mut conn = self.conns.connection();
        let fut = conn.set_ex::<_, _, ()>(key, bytes.as_ref(), ttl_secs);
        self.with_timeout(fut).await
    }

    async fn with_timeout<F, T>(&self, fut: F) -> Result<T, redis::RedisError>
    where
        F: Future<Output = Result<T, redis::RedisError>>,
    {
        if self.cfg.command_timeout_ms == 0 {
            return fut.await;
        }
        time::timeout(Duration::from_millis(self.cfg.command_timeout_ms), fut)
            .await
            .map_err(|_| {
                redis::RedisError::from((redis::ErrorKind::Io, "api cache command timed out"))
            })?
    }
}
