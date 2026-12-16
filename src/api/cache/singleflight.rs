use super::{ApiError, CacheOptions, CachedJson, cache_status};
use crate::api::stats::{CACHE_STATS, incr};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Notify;

fn lock_ignore_poison<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn shared_cached_json_result(result: &Result<CachedJson, ApiError>) -> Option<SharedFetchResult> {
    match result {
        Ok(value) => Some(SharedFetchResult::Value(value.clone())),
        Err(ApiError::NotFound) => Some(SharedFetchResult::NotFound),
        Err(_) => None,
    }
}

/// Both the flight map and per-entry state use `std` mutexes: no critical
/// section awaits, so the brief blocking lock beats an async mutex on a
/// path taken by every non-L1-hit request.
#[derive(Clone, Default)]
pub(super) struct SingleFlight {
    inner: Arc<StdMutex<HashMap<String, Arc<InFlightEntry>>>>,
}

struct InFlightEntry {
    notify: Notify,
    state: StdMutex<InFlightState>,
}

#[derive(Default)]
struct InFlightState {
    done: bool,
    result: Option<SharedFetchResult>,
}

enum Flight {
    Owner(SingleFlightOwnerGuard),
    Waiter(Arc<InFlightEntry>),
}

enum SharedFetchResult {
    Value(CachedJson),
    NotFound,
}

struct SingleFlightOwnerGuard {
    singleflight: SingleFlight,
    key: String,
    entry: Option<Arc<InFlightEntry>>,
}

impl SingleFlightOwnerGuard {
    fn finish(mut self, result: Option<SharedFetchResult>) {
        if let Some(entry) = self.entry.take() {
            self.singleflight.finish(&self.key, &entry, result);
        }
    }
}

impl Drop for SingleFlightOwnerGuard {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.singleflight.finish(&self.key, &entry, None);
        }
    }
}

impl SingleFlight {
    /// The owner guard takes ownership of `key`, so a lookup costs one key
    /// allocation total (the map's clone) instead of three.
    fn begin(&self, key: String) -> Flight {
        let entry = {
            let mut inner = lock_ignore_poison(&self.inner);
            if let Some(entry) = inner.get(&key) {
                return Flight::Waiter(entry.clone());
            }
            let entry = Arc::new(InFlightEntry {
                notify: Notify::new(),
                state: StdMutex::new(InFlightState::default()),
            });
            inner.insert(key.clone(), entry.clone());
            entry
        };
        Flight::Owner(SingleFlightOwnerGuard {
            singleflight: self.clone(),
            key,
            entry: Some(entry),
        })
    }

    fn finish(&self, key: &str, entry: &Arc<InFlightEntry>, result: Option<SharedFetchResult>) {
        {
            let mut state = lock_ignore_poison(&entry.state);
            state.done = true;
            state.result = result;
        }
        {
            let mut inner = lock_ignore_poison(&self.inner);
            if inner
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, entry))
            {
                inner.remove(key);
            }
        }
        entry.notify.notify_waiters();
    }

    async fn wait_cached_json(entry: Arc<InFlightEntry>) -> Option<Result<CachedJson, ApiError>> {
        loop {
            let notified = entry.notify.notified();
            {
                let state = lock_ignore_poison(&entry.state);
                if state.done {
                    return match &state.result {
                        Some(SharedFetchResult::Value(value)) => Some(Ok(value.clone())),
                        Some(SharedFetchResult::NotFound) => Some(Err(ApiError::NotFound)),
                        None => None,
                    };
                }
            }
            notified.await;
        }
    }
}

pub(super) enum Operation {
    Lookup,
    DirtyFetch,
}

impl SingleFlight {
    pub(super) async fn run<F>(
        &self,
        key: String,
        operation: Operation,
        options: CacheOptions,
        work: F,
    ) -> Result<CachedJson, ApiError>
    where
        F: Future<Output = Result<CachedJson, ApiError>>,
    {
        match self.begin(key) {
            Flight::Waiter(entry) => {
                let (counter, status) = match operation {
                    Operation::Lookup => (
                        &CACHE_STATS.lookup_singleflight_wait,
                        "lookup_singleflight_wait",
                    ),
                    Operation::DirtyFetch => (&CACHE_STATS.singleflight_wait, "singleflight_wait"),
                };
                incr(counter);
                if options.is_batch {
                    incr(&CACHE_STATS.batch_singleflight_wait);
                }
                tracing::debug!(
                    cache_status = cache_status(options, status),
                    "api cache waiting for in-flight result"
                );
                if let Some(result) = Self::wait_cached_json(entry).await {
                    return result;
                }
                work.await
            }
            Flight::Owner(guard) => {
                let result = work.await;
                guard.finish(shared_cached_json_result(&result));
                result
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::cache::CachedJsonEncoding;
    use bytes::Bytes;
    #[tokio::test]
    async fn singleflight_shares_success_bytes() {
        let singleflight = SingleFlight::default();
        let key = "trace:rank:1".to_owned();
        let owner = match singleflight.begin(key.clone()) {
            Flight::Owner(guard) => guard,
            Flight::Waiter(_) => panic!("first caller should own the flight"),
        };
        let waiter = match singleflight.begin(key.clone()) {
            Flight::Waiter(entry) => entry,
            Flight::Owner(_) => panic!("second caller should wait on the flight"),
        };

        let task = tokio::spawn(async move {
            SingleFlight::wait_cached_json(waiter)
                .await
                .unwrap()
                .unwrap()
        });
        owner.finish(Some(SharedFetchResult::Value(CachedJson::identity(
            Bytes::from_static(b"{\"ok\":true}"),
        ))));

        assert_eq!(
            task.await.unwrap().bytes,
            Bytes::from_static(b"{\"ok\":true}")
        );
    }

    #[tokio::test]
    async fn singleflight_shares_not_found_result() {
        let singleflight = SingleFlight::default();
        let key = "trace:rank:40000".to_owned();
        let owner = match singleflight.begin(key.clone()) {
            Flight::Owner(guard) => guard,
            Flight::Waiter(_) => panic!("first caller should own the flight"),
        };
        let waiter = match singleflight.begin(key.clone()) {
            Flight::Waiter(entry) => entry,
            Flight::Owner(_) => panic!("second caller should wait on the flight"),
        };

        let task =
            tokio::spawn(async move { SingleFlight::wait_cached_json(waiter).await.unwrap() });
        owner.finish(Some(SharedFetchResult::NotFound));

        assert!(matches!(task.await.unwrap(), Err(ApiError::NotFound)));
    }

    #[tokio::test]
    async fn singleflight_shares_gzip_cached_json() {
        let singleflight = SingleFlight::default();
        let key = "trace:rank:1:gzip".to_owned();
        let owner = match singleflight.begin(key.clone()) {
            Flight::Owner(guard) => guard,
            Flight::Waiter(_) => panic!("first caller should own the flight"),
        };
        let waiter = match singleflight.begin(key.clone()) {
            Flight::Waiter(entry) => entry,
            Flight::Owner(_) => panic!("second caller should wait on the flight"),
        };

        let task = tokio::spawn(async move {
            SingleFlight::wait_cached_json(waiter)
                .await
                .unwrap()
                .unwrap()
        });
        owner.finish(Some(SharedFetchResult::Value(CachedJson::gzip(
            Bytes::from_static(b"gzipped"),
        ))));

        let shared = task.await.unwrap();
        assert_eq!(shared.encoding, CachedJsonEncoding::Gzip);
        assert_eq!(shared.bytes, Bytes::from_static(b"gzipped"));
    }

    #[tokio::test]
    async fn singleflight_owner_drop_releases_waiters_and_key() {
        let singleflight = SingleFlight::default();
        let key = "trace:ranks:1,2,3".to_owned();
        let guard = match singleflight.begin(key.clone()) {
            Flight::Owner(guard) => guard,
            Flight::Waiter(_) => panic!("first caller should own the flight"),
        };
        let waiter = match singleflight.begin(key.clone()) {
            Flight::Waiter(entry) => entry,
            Flight::Owner(_) => panic!("second caller should wait on the flight"),
        };
        let task = tokio::spawn(async move { SingleFlight::wait_cached_json(waiter).await });

        drop(guard);

        assert!(task.await.unwrap().is_none());
        match singleflight.begin(key) {
            Flight::Owner(_) => {}
            Flight::Waiter(_) => panic!("dropped owner should remove in-flight key"),
        }
    }
}
