use super::{ApiCache, ByteSpan};
use crate::api::stats::{CACHE_STATS, add, incr, set};
use crate::config::ApiCacheConfig;
use axum::http::HeaderValue;
use bytes::Bytes;
use quick_cache::sync::{Cache as QuickCache, DefaultLifecycle};
use quick_cache::{DefaultHashBuilder, Lifecycle, OptionsBuilder, UnitWeighter, Weighter};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{self, MissedTickBehavior};

impl ApiCache {
    pub(super) fn store_l1_control(&self, key: String, epoch: i64, dirty: bool) {
        if self.cfg.local_control_ttl_ms == 0 {
            return;
        }
        self.l1.insert_control(
            key,
            L1Control {
                epoch,
                dirty,
                expires_at: Instant::now() + Duration::from_millis(self.cfg.local_control_ttl_ms),
            },
        );
    }

    pub(super) fn store_l1_value(&self, key: String, bytes: Bytes, life: L1Life) {
        self.store_l1_entry(key, bytes, life, ByteSpan::Unknown, None);
    }

    pub(super) fn store_l1_located(&self, key: String, bytes: Bytes, life: L1Life, span: ByteSpan) {
        self.store_l1_entry(key, bytes, life, span, None);
    }

    pub(super) fn store_l1_tagged(
        &self,
        key: String,
        bytes: Bytes,
        life: L1Life,
        etag: Option<HeaderValue>,
    ) {
        self.store_l1_entry(key, bytes, life, ByteSpan::Unknown, etag);
    }

    fn store_l1_entry(
        &self,
        key: String,
        bytes: Bytes,
        life: L1Life,
        span: ByteSpan,
        etag: Option<HeaderValue>,
    ) {
        let Some(ttl) = l1_value_ttl(&self.cfg, life) else {
            return;
        };
        self.l1.insert_value(
            key,
            L1Value {
                bytes,
                expires_at: Instant::now() + ttl,
                span,
                etag,
            },
        );
    }
}
/// How long a value may serve from L1, or `None` to keep it out.
///
/// Epoch keys keep the short local TTL: the control entry decides when an
/// epoch is stale, but the window queries behind those keys (snapshots,
/// overview, growth) end at the wall clock, so a value must never sit in
/// L1 past its L2 TTL or the window freezes. Static and time-bucketed keys
/// are immutable for their whole L2 life, so they may stay until L2 would
/// drop them, capped by `local_static_value_ttl_secs` (0 falls back to the
/// epoch rule).
fn l1_value_ttl(cfg: &ApiCacheConfig, life: L1Life) -> Option<Duration> {
    let local_ms = cfg.local_value_ttl_ms;
    if local_ms == 0 {
        return None;
    }
    let ms = match life {
        L1Life::Epoch { ttl_secs } => local_ms.min(ttl_secs.saturating_mul(1000)),
        L1Life::Static {
            ttl_secs,
            remaining_ms,
        } => {
            let l2_ms = remaining_ms.unwrap_or_else(|| ttl_secs.saturating_mul(1000));
            match cfg.local_static_value_ttl_secs.saturating_mul(1000) {
                0 => local_ms.min(l2_ms),
                cap_ms => cap_ms.min(l2_ms),
            }
        }
    };
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// Which L1 lifetime rule a value falls under (see [`l1_value_ttl`]).
#[derive(Clone, Copy, Debug)]
pub(super) enum L1Life {
    /// An epoch-keyed value whose L2 TTL is `ttl_secs`.
    Epoch { ttl_secs: u64 },
    /// A static-keyed value: `ttl_secs` is the L2 TTL it was written with,
    /// `remaining_ms` the L2 life left when it was read back (`None` when
    /// it was just written or Redis reported no expiry).
    Static {
        ttl_secs: u64,
        remaining_ms: Option<u64>,
    },
}

/// Independently locked L1 shards. quick_cache splits the byte budget
/// evenly across them, so more shards means a lower ceiling on the largest
/// (multi-MB batch) values; eight keeps that ceiling at budget / 8.
const L1_SHARDS: usize = 8;
/// Bookkeeping charged per value entry on top of key and payload bytes: the
/// key and `Bytes` handles, the deadline and the cache's own slot.
const L1_ENTRY_OVERHEAD: usize = 128;

/// In-process tier in front of Redis: control entries (epoch + dirty per
/// event) and value entries (response bytes), each with its own deadline.
///
/// Values are bounded by bytes, not count. Counting entries let a burst of
/// distinct minute-bucketed traces pin up to `max_entries` × 4 MB: those
/// keys are never read again after their minute, and expired entries used
/// to go only on a read or when a shard filled. Now the weighter charges
/// every entry its payload, the cache evicts to stay under the budget, and
/// a periodic sweep drops expired entries the reads never revisit.
#[derive(Clone)]
pub(super) struct L1Cache {
    inner: Option<Arc<L1Inner>>,
}

type L1Controls = QuickCache<String, L1Control>;
type L1Values = QuickCache<String, L1Value, L1Weighter, DefaultHashBuilder, L1Lifecycle>;

struct L1Inner {
    controls: L1Controls,
    values: L1Values,
    max_bytes: usize,
}

#[derive(Clone, Copy)]
pub(super) struct L1Control {
    pub(super) epoch: i64,
    pub(super) dirty: bool,
    expires_at: Instant,
}

#[derive(Clone)]
pub(super) struct L1Value {
    pub(super) bytes: Bytes,
    expires_at: Instant,
    pub(super) span: ByteSpan,
    pub(super) etag: Option<HeaderValue>,
}

#[derive(Clone, Copy, Default)]
struct L1Weighter;

impl Weighter<String, L1Value> for L1Weighter {
    fn weight(&self, key: &String, value: &L1Value) -> u64 {
        (key.len() + value.bytes.len() + L1_ENTRY_OVERHEAD) as u64
    }
}

/// Counts budget evictions (and rejected oversized inserts, which the cache
/// reports the same way) so the stats log shows whether the budget binds.
#[derive(Clone, Copy, Default)]
struct L1Lifecycle;

impl Lifecycle<String, L1Value> for L1Lifecycle {
    type RequestState = ();

    fn on_evict(&self, _state: &mut (), _key: String, _value: L1Value) {
        incr(&CACHE_STATS.l1_evicted);
    }
}

impl L1Cache {
    /// `max_entries == 0` disables L1 entirely; `max_bytes == 0` keeps the
    /// (tiny) control entries but stores no values.
    pub(super) fn new(max_entries: usize, max_bytes: usize) -> Self {
        if max_entries == 0 {
            return Self { inner: None };
        }
        let options = |weight_capacity: u64| {
            OptionsBuilder::new()
                .shards(L1_SHARDS)
                .estimated_items_capacity(max_entries)
                .weight_capacity(weight_capacity)
                .build()
                .expect("L1 cache options are complete")
        };
        let controls = QuickCache::with_options(
            options(max_entries as u64),
            UnitWeighter,
            DefaultHashBuilder::default(),
            DefaultLifecycle::default(),
        );
        let values = QuickCache::with_options(
            options(max_bytes as u64),
            L1Weighter,
            DefaultHashBuilder::default(),
            L1Lifecycle,
        );
        Self {
            inner: Some(Arc::new(L1Inner {
                controls,
                values,
                max_bytes,
            })),
        }
    }

    pub(super) fn get_control(&self, key: &str) -> Option<L1Control> {
        let inner = self.inner.as_ref()?;
        let control = inner.controls.get(key)?;
        if control.expires_at > Instant::now() {
            return Some(control);
        }
        inner.controls.remove(key);
        None
    }

    fn insert_control(&self, key: String, control: L1Control) {
        if let Some(inner) = &self.inner {
            inner.controls.insert(key, control);
        }
    }

    pub(super) fn get_value(&self, key: &str) -> Option<L1Value> {
        let inner = self.inner.as_ref()?;
        let value = inner.values.get(key)?;
        if value.expires_at > Instant::now() {
            return Some(value);
        }
        inner.values.remove(key);
        None
    }

    fn insert_value(&self, key: String, value: L1Value) {
        if let Some(inner) = &self.inner
            && inner.max_bytes > 0
        {
            inner.values.insert(key, value);
        }
    }

    /// Drops every expired entry and refreshes the size gauges; returns how
    /// many entries went. The sweeper task calls the inner method directly.
    #[cfg(test)]
    fn sweep_expired(&self) -> usize {
        self.inner.as_ref().map_or(0, |inner| inner.sweep_expired())
    }

    pub(super) fn spawn_sweeper(&self, interval: Duration) {
        if let Some(task) = self.sweeper(interval) {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn(task);
                }
                Err(_) => tracing::warn!("api cache L1 sweeper not started: no tokio runtime"),
            }
        }
    }

    pub(super) fn sweeper(
        &self,
        interval: Duration,
    ) -> Option<impl Future<Output = ()> + Send + 'static + use<>> {
        if interval.is_zero() {
            return None;
        }
        let weak = Arc::downgrade(self.inner.as_ref()?);
        Some(async move {
            let mut ticker = time::interval(interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                inner.sweep_expired();
            }
        })
    }
}

impl L1Inner {
    fn sweep_expired(&self) -> usize {
        let now = Instant::now();
        let expired = std::cell::Cell::new(0usize);
        let keep = |expires_at: Instant| {
            let live = expires_at > now;
            if !live {
                expired.set(expired.get() + 1);
            }
            live
        };
        self.controls.retain(|_, control| keep(control.expires_at));
        self.values.retain(|_, value| keep(value.expires_at));
        let expired = expired.get();
        add(&CACHE_STATS.l1_expired, expired as u64);
        set(&CACHE_STATS.l1_entries, self.values.len() as u64);
        set(&CACHE_STATS.l1_bytes, self.values.weight());
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    fn l1_value(bytes: &'static [u8], ttl: Duration) -> L1Value {
        L1Value {
            bytes: Bytes::from_static(bytes),
            expires_at: Instant::now() + ttl,
            span: ByteSpan::Unknown,
            etag: None,
        }
    }

    fn expired_l1_value(bytes: &'static [u8]) -> L1Value {
        L1Value {
            bytes: Bytes::from_static(bytes),
            expires_at: Instant::now() - Duration::from_secs(1),
            span: ByteSpan::Unknown,
            etag: None,
        }
    }

    fn l1_bytes(l1: &L1Cache, key: &str) -> Option<Bytes> {
        l1.get_value(key).map(|value| value.bytes)
    }

    fn l1_control(epoch: i64, dirty: bool, ttl: Duration) -> L1Control {
        L1Control {
            epoch,
            dirty,
            expires_at: Instant::now() + ttl,
        }
    }

    fn l1_resident(l1: &L1Cache) -> (usize, u64) {
        let inner = l1.inner.as_ref().expect("L1 enabled");
        (inner.values.len(), inner.values.weight())
    }

    #[test]
    fn l1_value_hit_returns_cached_bytes() {
        let l1 = L1Cache::new(16, 1 << 20);
        l1.insert_value(
            "value".to_owned(),
            l1_value(b"cached", Duration::from_secs(1)),
        );

        assert_eq!(l1_bytes(&l1, "value"), Some(Bytes::from_static(b"cached")));
    }

    #[test]
    fn l1_value_expiry_removes_cached_bytes() {
        let l1 = L1Cache::new(16, 1 << 20);
        l1.insert_value("value".to_owned(), expired_l1_value(b"stale"));

        assert_eq!(l1_bytes(&l1, "value"), None);
        assert_eq!(l1_bytes(&l1, "value"), None);
        assert_eq!(l1_resident(&l1).0, 0);
    }

    #[test]
    fn l1_control_tracks_epoch_and_dirty_state() {
        let l1 = L1Cache::new(16, 1 << 20);
        l1.insert_control(
            "control".to_owned(),
            l1_control(7, true, Duration::from_secs(1)),
        );

        let control = l1.get_control("control").unwrap();
        assert_eq!(control.epoch, 7);
        assert!(control.dirty);

        l1.insert_control(
            "control".to_owned(),
            L1Control {
                epoch: 8,
                dirty: false,
                expires_at: Instant::now() - Duration::from_millis(1),
            },
        );
        assert!(l1.get_control("control").is_none());
    }

    #[test]
    fn l1_zero_max_entries_disables_storage() {
        let l1 = L1Cache::new(0, 1 << 20);
        l1.insert_value(
            "value".to_owned(),
            l1_value(b"cached", Duration::from_secs(1)),
        );
        l1.insert_control(
            "control".to_owned(),
            l1_control(1, false, Duration::from_secs(1)),
        );

        assert_eq!(l1_bytes(&l1, "value"), None);
        assert!(l1.get_control("control").is_none());
        assert_eq!(l1.sweep_expired(), 0);
    }

    #[test]
    fn l1_zero_max_bytes_keeps_controls_but_no_values() {
        let l1 = L1Cache::new(16, 0);
        l1.insert_value(
            "value".to_owned(),
            l1_value(b"cached", Duration::from_secs(1)),
        );
        l1.insert_control(
            "control".to_owned(),
            l1_control(3, false, Duration::from_secs(1)),
        );

        assert_eq!(l1_bytes(&l1, "value"), None);
        assert_eq!(l1.get_control("control").unwrap().epoch, 3);
    }

    #[test]
    fn l1_byte_budget_bounds_resident_bytes() {
        const BUDGET: usize = 64 * 1024;
        let l1 = L1Cache::new(4096, BUDGET);
        let evicted_before = CACHE_STATS.l1_evicted.load(Ordering::Relaxed);
        for i in 0..256 {
            l1.insert_value(
                format!("trace:rank:{i}:b1"),
                L1Value {
                    bytes: Bytes::from(vec![b'x'; 4096]),
                    expires_at: Instant::now() + Duration::from_secs(60),
                    span: ByteSpan::Unknown,
                    etag: None,
                },
            );
        }

        let (entries, bytes) = l1_resident(&l1);
        assert!(bytes <= BUDGET as u64, "{bytes} resident of {BUDGET}");
        assert!((1..256).contains(&entries), "{entries} entries");
        assert!(CACHE_STATS.l1_evicted.load(Ordering::Relaxed) > evicted_before);
        // The survivors are still served.
        let served = (0..256)
            .filter(|i| l1_bytes(&l1, &format!("trace:rank:{i}:b1")).is_some())
            .count();
        assert_eq!(served, entries);
    }

    #[test]
    fn l1_value_larger_than_a_shard_is_not_admitted() {
        let l1 = L1Cache::new(4096, 64 * 1024);
        l1.insert_value(
            "huge".to_owned(),
            L1Value {
                bytes: Bytes::from(vec![b'x'; 65 * 1024]),
                expires_at: Instant::now() + Duration::from_secs(60),
                span: ByteSpan::Unknown,
                etag: None,
            },
        );
        assert_eq!(l1_bytes(&l1, "huge"), None);
        assert_eq!(l1_resident(&l1), (0, 0));
    }

    #[test]
    fn l1_sweep_drops_expired_entries_and_refreshes_gauges() {
        let l1 = L1Cache::new(64, 1 << 20);
        l1.insert_value("expired".to_owned(), expired_l1_value(b"stale"));
        l1.insert_value(
            "live".to_owned(),
            l1_value(b"fresh", Duration::from_secs(60)),
        );
        l1.insert_control(
            "expired-control".to_owned(),
            L1Control {
                epoch: 1,
                dirty: false,
                expires_at: Instant::now() - Duration::from_millis(1),
            },
        );
        l1.insert_control(
            "live-control".to_owned(),
            l1_control(2, false, Duration::from_secs(60)),
        );
        let expired_before = CACHE_STATS.l1_expired.load(Ordering::Relaxed);

        assert_eq!(l1.sweep_expired(), 2);

        assert_eq!(l1_bytes(&l1, "expired"), None);
        assert_eq!(l1_bytes(&l1, "live"), Some(Bytes::from_static(b"fresh")));
        assert!(l1.get_control("expired-control").is_none());
        assert_eq!(l1.get_control("live-control").unwrap().epoch, 2);
        let (entries, bytes) = l1_resident(&l1);
        assert_eq!(entries, 1);
        assert_eq!(
            bytes,
            ("live".len() + "fresh".len() + L1_ENTRY_OVERHEAD) as u64
        );
        assert!(CACHE_STATS.l1_expired.load(Ordering::Relaxed) >= expired_before + 2);
        // Gauges are global, so another test may have refreshed them since;
        // an empty cache still reports its own state after a sweep.
        assert_eq!(l1.sweep_expired(), 0);
    }

    #[tokio::test]
    async fn l1_sweeper_task_expires_entries_without_reads() {
        let l1 = L1Cache::new(64, 1 << 20);
        l1.insert_value("soon".to_owned(), l1_value(b"x", Duration::from_millis(20)));
        l1.spawn_sweeper(Duration::from_millis(10));

        tokio::time::sleep(Duration::from_millis(80)).await;
        let (entries, _) = l1_resident(&l1);
        assert_eq!(entries, 0);

        // The task ends with the cache.
        let weak = Arc::downgrade(l1.inner.as_ref().unwrap());
        drop(l1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn l1_value_ttl_never_exceeds_the_l2_ttl() {
        let cfg = ApiCacheConfig {
            local_value_ttl_ms: 250,
            local_static_value_ttl_secs: 60,
            ..ApiCacheConfig::default()
        };
        let ms = |life| l1_value_ttl(&cfg, life).map(|ttl| ttl.as_millis() as u64);

        // Epoch keys: the short local TTL, never past L2.
        assert_eq!(ms(L1Life::Epoch { ttl_secs: 60 }), Some(250));
        assert_eq!(ms(L1Life::Epoch { ttl_secs: 1 }), Some(250));
        let short = ApiCacheConfig {
            local_value_ttl_ms: 5_000,
            ..cfg.clone()
        };
        assert_eq!(
            l1_value_ttl(&short, L1Life::Epoch { ttl_secs: 1 }),
            Some(Duration::from_secs(1))
        );

        // Static keys: until L2 drops them, capped by the static ceiling.
        assert_eq!(
            ms(L1Life::Static {
                ttl_secs: 60,
                remaining_ms: None
            }),
            Some(60_000)
        );
        assert_eq!(
            ms(L1Life::Static {
                ttl_secs: 60,
                remaining_ms: Some(300)
            }),
            Some(300)
        );
        assert_eq!(
            ms(L1Life::Static {
                ttl_secs: 3600,
                remaining_ms: Some(3_000_000)
            }),
            Some(60_000)
        );
        assert_eq!(
            ms(L1Life::Static {
                ttl_secs: 60,
                remaining_ms: Some(0)
            }),
            None
        );

        // A zero static ceiling means the epoch rule.
        let legacy = ApiCacheConfig {
            local_static_value_ttl_secs: 0,
            ..cfg.clone()
        };
        assert_eq!(
            l1_value_ttl(
                &legacy,
                L1Life::Static {
                    ttl_secs: 60,
                    remaining_ms: None
                }
            ),
            Some(Duration::from_millis(250))
        );

        // No local value TTL disables L1 values outright.
        let off = ApiCacheConfig {
            local_value_ttl_ms: 0,
            ..cfg
        };
        assert_eq!(l1_value_ttl(&off, L1Life::Epoch { ttl_secs: 60 }), None);
        assert_eq!(
            l1_value_ttl(
                &off,
                L1Life::Static {
                    ttl_secs: 60,
                    remaining_ms: None
                }
            ),
            None
        );
    }

    #[test]
    fn l1_concurrent_inserts_reads_and_sweeps_stay_within_budget() {
        const BUDGET: usize = 256 * 1024;
        let l1 = L1Cache::new(4096, BUDGET);
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let l1 = l1.clone();
                std::thread::spawn(move || {
                    for i in 0..2_000u32 {
                        let key = format!("k:{}:{}", t, i % 128);
                        let len = 16 + (i as usize * 613) % 8_192;
                        let ttl = if i % 7 == 0 {
                            Duration::ZERO
                        } else {
                            Duration::from_secs(60)
                        };
                        l1.insert_value(
                            key.clone(),
                            L1Value {
                                bytes: Bytes::from(vec![b'x'; len]),
                                expires_at: Instant::now() + ttl,
                                span: ByteSpan::Unknown,
                                etag: None,
                            },
                        );
                        if let Some(bytes) = l1_bytes(&l1, &key) {
                            assert_eq!(bytes.len(), len);
                        }
                        l1_bytes(&l1, &format!("k:{}:{}", (t + 1) % 8, i % 128));
                        if i % 250 == 0 {
                            l1.sweep_expired();
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        l1.sweep_expired();
        let (entries, bytes) = l1_resident(&l1);
        assert!(bytes <= BUDGET as u64, "{bytes} resident of {BUDGET}");
        assert!(entries > 0);
    }

    #[test]
    fn l1_keeps_the_located_span_with_the_value() {
        let l1 = L1Cache::new(16, 1 << 20);
        let span = ByteSpan::Range { start: 5, end: 10 };
        l1.insert_value(
            "located".to_owned(),
            L1Value {
                bytes: Bytes::from_static(br#"{"a":[1,2]}"#),
                expires_at: Instant::now() + Duration::from_secs(1),
                span,
                etag: Some(HeaderValue::from_static("\"tag\"")),
            },
        );
        let value = l1.get_value("located").unwrap();
        assert_eq!(value.span, span);
        assert_eq!(&value.bytes[5..10], b"[1,2]");
        assert_eq!(value.etag, Some(HeaderValue::from_static("\"tag\"")));
    }
}
