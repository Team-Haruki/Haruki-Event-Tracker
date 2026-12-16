//! Warm production L1 reads. Run against an isolated Redis via HET_BENCH_REDIS_URL.
use std::time::Instant;

use bytes::Bytes;
use haruki_event_tracker::api::cache::{ApiCache, CachedJsonEncoding};
use haruki_event_tracker::api::error::ApiError;
use haruki_event_tracker::config::ApiCacheConfig;
use redis::aio::ConnectionManager;
use tokio::task::JoinSet;

const TASKS: usize = 8;
const READS: usize = 50_000;

#[tokio::main(worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    let conn =
        ConnectionManager::new(redis::Client::open(std::env::var("HET_BENCH_REDIS_URL")?)?).await?;
    let cache = ApiCache::new(
        vec![conn],
        ApiCacheConfig {
            local_control_ttl_ms: 60_000,
            local_value_ttl_ms: 60_000,
            local_sweep_interval_ms: 0,
            ..Default::default()
        },
    );
    let event = chrono::Utc::now().timestamp_micros();
    let payload = Bytes::from(sonic_rs::to_vec(&vec![12345; 2048])?);
    for (gzip, encoding) in [
        (false, CachedJsonEncoding::Identity),
        (true, CachedJsonEncoding::Gzip),
    ] {
        let suffix = format!("bench:{gzip}");
        let warm = cache
            .get_or_fetch_batch_encoded_json("jp", event, suffix.clone(), 60, gzip, async {
                Ok(payload.clone())
            })
            .await?;
        assert_eq!(warm.encoding, encoding);
        let mut jobs = JoinSet::new();
        let start = Instant::now();
        for _ in 0..TASKS {
            let cache = cache.clone();
            let suffix = suffix.clone();
            jobs.spawn(async move {
                for _ in 0..READS {
                    let hit = cache
                        .get_or_fetch_batch_encoded_json(
                            "jp",
                            event,
                            suffix.clone(),
                            60,
                            gzip,
                            async { Err(ApiError::ServiceUnavailable("unexpected fetch".into())) },
                        )
                        .await?;
                    assert_eq!(hit.encoding, encoding);
                    std::hint::black_box(hit);
                }
                Ok::<_, anyhow::Error>(())
            });
        }
        while let Some(result) = jobs.join_next().await {
            result??;
        }
        println!(
            "{encoding:?} {:.0} reads/s",
            (TASKS * READS) as f64 / start.elapsed().as_secs_f64()
        );
    }
    Ok(())
}
