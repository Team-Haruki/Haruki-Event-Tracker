//! Application wiring and the narrower states extracted by each API surface.

use axum::extract::FromRef;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::api::cache::ApiCache;
use crate::api::error::ApiError;
use crate::api::limiter::ApiQueryLimiter;
use crate::api::private_lookup::PrivateLookupVerifier;
use crate::api::ticket_store::WsTicketStore;
use crate::cluster::{ClusterLink, UpdateBus};
use crate::config::{CloudApiConfig, ClusterRole};
use crate::db::engine::DatabaseEngine;
use crate::db::privacy::{ensure_user_table_extensions, table_exists};
use crate::db::table_name::TableKind;
use crate::masterdata::EventDataParser;
use crate::model::enums::SekaiServerRegion;
use crate::privacy::UidAnonymizer;
use crate::realtime::RealtimeHub;
use sea_orm::DbErr;
use tokio::sync::{OnceCell, Semaphore};

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Services>,
}

#[derive(Clone)]
struct Services {
    query: QueryState,
    verifier: Option<Arc<PrivateLookupVerifier>>,
    sockets: SocketState,
    cloud: Arc<CloudApiConfig>,
    cluster: Arc<InternalState>,
    role: ClusterRole,
    link: Option<Arc<ClusterLink>>,
}

#[derive(Clone)]
pub struct PrivateState {
    pub(crate) query: QueryState,
    pub(crate) verifier: Option<Arc<PrivateLookupVerifier>>,
}

#[derive(Clone)]
pub struct SocketState {
    pub(crate) realtime: RealtimeHub,
    pub(crate) tickets: WsTicketStore,
}

#[derive(Clone)]
pub struct HealthState {
    pub(crate) dbs: Arc<HashMap<SekaiServerRegion, Arc<DatabaseEngine>>>,
    pub(crate) role: ClusterRole,
    pub(crate) link: Option<Arc<ClusterLink>>,
}

#[derive(Default)]
pub struct InternalState {
    pub(crate) token: String,
    pub(crate) ping_interval: Option<Duration>,
    pub(crate) update_bus: Option<UpdateBus>,
    pub(crate) master_parsers: HashMap<SekaiServerRegion, EventDataParser>,
}

impl InternalState {
    pub(crate) fn ping_interval(&self) -> Duration {
        self.ping_interval.unwrap_or(Duration::from_secs(15))
    }
}

/// Shared by all query paths, including the WebSocket proxy.
#[derive(Clone)]
pub struct QueryState {
    inner: Arc<QueryServices>,
}

struct QueryServices {
    dbs: Arc<HashMap<SekaiServerRegion, Arc<DatabaseEngine>>>,
    cache: Option<ApiCache>,
    query_limiter: ApiQueryLimiter,
    anonymizer: UidAnonymizer,
    user_table_extensions: Mutex<HashMap<EventKey, Arc<OnceCell<()>>>>,
    known_events: quick_cache::sync::Cache<EventKey, EventVerdict>,
    event_probes: Semaphore,
}

/// Bootstrap inputs, split by audience when attached to the router.
#[derive(Clone, Default)]
pub struct ClusterState {
    pub role: ClusterRole,
    pub cluster_token: String,
    pub cloud_tokens: Vec<String>,
    pub cloud_allow_unauthenticated: bool,
    pub ping_interval: Option<std::time::Duration>,
    pub update_bus: Option<UpdateBus>,
    pub link: Option<Arc<ClusterLink>>,
    /// Master-data parsers of the tracker daemons running in this process,
    /// so `POST /internal/master-updated` can drop their caches.
    pub master_parsers: HashMap<SekaiServerRegion, EventDataParser>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct EventKey {
    server: SekaiServerRegion,
    event_id: i64,
}

/// Event tables are never dropped while serving, so only a miss expires.
#[derive(Clone, Copy)]
enum EventVerdict {
    Known,
    MissingUntil(Instant),
}

/// A reader can be ahead of the writer that creates the tables.
const MISSING_EVENT_TTL: Duration = Duration::from_secs(2);
/// Longest a request waits for a verdict, its own probe or another's.
const EVENT_PROBE_WAIT: Duration = Duration::from_secs(5);

impl AppState {
    pub fn new(
        dbs: HashMap<SekaiServerRegion, Arc<DatabaseEngine>>,
        cache: Option<ApiCache>,
        query_limiter: ApiQueryLimiter,
        anonymizer: UidAnonymizer,
        private_lookup: Option<PrivateLookupVerifier>,
        realtime: RealtimeHub,
        ws_tickets: WsTicketStore,
    ) -> Self {
        Self {
            inner: Arc::new(Services {
                query: QueryState::new(dbs, cache, query_limiter, anonymizer),
                verifier: private_lookup.map(Arc::new),
                sockets: SocketState {
                    realtime,
                    tickets: ws_tickets,
                },
                cloud: Arc::default(),
                cluster: Arc::default(),
                role: ClusterRole::default(),
                link: None,
            }),
        }
    }

    pub fn with_cluster(mut self, cluster: ClusterState) -> Self {
        let services = Arc::make_mut(&mut self.inner);
        services.role = cluster.role;
        services.link = cluster.link;
        services.cloud = Arc::new(CloudApiConfig {
            tokens: cluster.cloud_tokens,
            allow_unauthenticated: cluster.cloud_allow_unauthenticated,
        });
        services.cluster = Arc::new(InternalState {
            token: cluster.cluster_token,
            ping_interval: cluster.ping_interval,
            update_bus: cluster.update_bus,
            master_parsers: cluster.master_parsers,
        });
        self
    }

    pub fn role(&self) -> ClusterRole {
        self.inner.role
    }

    pub fn cluster_token(&self) -> &str {
        &self.inner.cluster.token
    }

    pub fn cloud_tokens(&self) -> &[String] {
        &self.inner.cloud.tokens
    }

    pub fn cloud_allows_unauthenticated(&self) -> bool {
        self.inner.cloud.allow_unauthenticated
    }

    pub fn cluster_ping_interval(&self) -> std::time::Duration {
        self.inner.cluster.ping_interval()
    }

    pub fn update_bus(&self) -> Option<&UpdateBus> {
        self.inner.cluster.update_bus.as_ref()
    }

    pub fn cluster_link(&self) -> Option<&Arc<ClusterLink>> {
        self.inner.link.as_ref()
    }

    pub fn master_parser(&self, server: SekaiServerRegion) -> Option<&EventDataParser> {
        self.inner.cluster.master_parsers.get(&server)
    }

    pub fn query(&self) -> &QueryState {
        &self.inner.query
    }

    pub fn db(&self, server: SekaiServerRegion) -> Option<&Arc<DatabaseEngine>> {
        self.query().db(server)
    }

    pub fn dbs(&self) -> impl Iterator<Item = (SekaiServerRegion, Arc<DatabaseEngine>)> + '_ {
        self.query().dbs()
    }

    pub fn cache(&self) -> Option<&ApiCache> {
        self.query().cache()
    }

    pub fn query_limiter(&self) -> &ApiQueryLimiter {
        self.query().query_limiter()
    }

    pub fn anonymizer(&self) -> &UidAnonymizer {
        self.query().anonymizer()
    }

    pub async fn ensure_user_table_extensions(
        &self,
        engine: &DatabaseEngine,
        server: SekaiServerRegion,
        event_id: i64,
    ) -> Result<(), ApiError> {
        self.query()
            .ensure_user_table_extensions(engine, server, event_id)
            .await
    }

    pub fn private_lookup(&self) -> Option<&PrivateLookupVerifier> {
        self.inner.verifier.as_deref()
    }

    pub fn realtime(&self) -> &RealtimeHub {
        &self.inner.sockets.realtime
    }

    pub fn ws_tickets(&self) -> &WsTicketStore {
        &self.inner.sockets.tickets
    }
}

impl FromRef<AppState> for QueryState {
    fn from_ref(state: &AppState) -> Self {
        state.query().clone()
    }
}

impl FromRef<AppState> for PrivateState {
    fn from_ref(state: &AppState) -> Self {
        Self {
            query: state.query().clone(),
            verifier: state.inner.verifier.clone(),
        }
    }
}

impl FromRef<AppState> for HealthState {
    fn from_ref(state: &AppState) -> Self {
        Self {
            dbs: state.query().inner.dbs.clone(),
            role: state.role(),
            link: state.cluster_link().cloned(),
        }
    }
}

impl FromRef<AppState> for SocketState {
    fn from_ref(state: &AppState) -> Self {
        state.inner.sockets.clone()
    }
}

impl FromRef<AppState> for Arc<InternalState> {
    fn from_ref(state: &AppState) -> Self {
        state.inner.cluster.clone()
    }
}

impl FromRef<AppState> for Arc<CloudApiConfig> {
    fn from_ref(state: &AppState) -> Self {
        state.inner.cloud.clone()
    }
}

impl QueryState {
    pub fn new(
        dbs: HashMap<SekaiServerRegion, Arc<DatabaseEngine>>,
        cache: Option<ApiCache>,
        query_limiter: ApiQueryLimiter,
        anonymizer: UidAnonymizer,
    ) -> Self {
        Self {
            inner: Arc::new(QueryServices {
                dbs: Arc::new(dbs),
                cache,
                query_limiter,
                anonymizer,
                user_table_extensions: Mutex::new(HashMap::new()),
                known_events: quick_cache::sync::Cache::new(4096),
                event_probes: Semaphore::new(16),
            }),
        }
    }

    pub fn db(&self, server: SekaiServerRegion) -> Option<&Arc<DatabaseEngine>> {
        self.inner.dbs.get(&server)
    }

    pub fn dbs(&self) -> impl Iterator<Item = (SekaiServerRegion, Arc<DatabaseEngine>)> + '_ {
        self.inner
            .dbs
            .iter()
            .map(|(&server, db)| (server, db.clone()))
    }

    pub fn cache(&self) -> Option<&ApiCache> {
        self.inner.cache.as_ref()
    }

    pub fn query_limiter(&self) -> &ApiQueryLimiter {
        &self.inner.query_limiter
    }

    pub fn anonymizer(&self) -> &UidAnonymizer {
        &self.inner.anonymizer
    }

    pub(super) async fn require_known_event(
        &self,
        engine: &DatabaseEngine,
        server: SekaiServerRegion,
        event_id: i64,
    ) -> Result<(), ApiError> {
        if event_id <= 0 {
            return Err(ApiError::BadRequest("event ID must be positive".into()));
        }
        let key = EventKey { server, event_id };
        let events = &self.inner.known_events;
        match events.get(&key) {
            Some(EventVerdict::Known) => return Ok(()),
            Some(EventVerdict::MissingUntil(until)) if Instant::now() < until => {
                return Err(ApiError::NotFound);
            }
            Some(EventVerdict::MissingUntil(_)) => {
                // Never a probe in flight or a verdict that replaced this one.
                events.remove_if(&key, |verdict| {
                    matches!(verdict, EventVerdict::MissingUntil(until) if Instant::now() >= *until)
                });
            }
            None => {}
        }
        // A burst waits for one probe's verdict; a failed probe hands over
        // to one waiter at a time, so the wait is bounded.
        let probe = events.get_or_insert_async(&key, async {
            let _permit = self.inner.event_probes.acquire().await.map_err(|_| {
                ApiError::ServiceUnavailable("event lookup is shutting down".into())
            })?;
            let exists = table_exists(engine, &TableKind::TimeId.format(event_id)).await?;
            Ok::<_, ApiError>(if exists {
                EventVerdict::Known
            } else {
                EventVerdict::MissingUntil(Instant::now() + MISSING_EVENT_TTL)
            })
        });
        let verdict = tokio::time::timeout(EVENT_PROBE_WAIT, probe)
            .await
            .map_err(|_| ApiError::ServiceUnavailable("event lookup timed out".into()))??;
        match verdict {
            EventVerdict::Known => Ok(()),
            EventVerdict::MissingUntil(_) => Err(ApiError::NotFound),
        }
    }

    pub async fn ensure_user_table_extensions(
        &self,
        engine: &DatabaseEngine,
        server: SekaiServerRegion,
        event_id: i64,
    ) -> Result<(), ApiError> {
        let migrated = self
            .inner
            .user_table_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(EventKey { server, event_id })
            .or_default()
            .clone();
        migrated
            .get_or_try_init(|| async {
                match ensure_user_table_extensions(engine, server, event_id, &self.inner.anonymizer)
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(DbErr::RecordNotFound(_)) => Err(ApiError::NotFound),
                    Err(err) => Err(err.into()),
                }
            })
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::limiter::ApiQueryLimiter;
    use crate::config::ApiQueryConfig;
    use crate::db::schema::create_event_tables;
    use sea_orm::{ConnectionTrait, Database, DatabaseBackend};

    #[tokio::test]
    async fn extracted_states_share_limits_and_engines_across_role_wiring() {
        let region = SekaiServerRegion::Jp;
        let engine = Arc::new(DatabaseEngine::from_connection(
            Database::connect("sqlite::memory:").await.unwrap(),
            DatabaseBackend::Sqlite,
        ));
        let base = AppState::new(
            HashMap::from([(region, engine.clone())]),
            None,
            ApiQueryLimiter::new(
                ApiQueryConfig {
                    user_search_max_concurrency: 1,
                    ..Default::default()
                },
                [region],
            ),
            UidAnonymizer::disabled(),
            None,
            RealtimeHub::new(),
            WsTicketStore::default(),
        );
        let reader = base.clone().with_cluster(ClusterState {
            role: ClusterRole::Reader,
            cloud_tokens: vec!["cloud".into()],
            ..Default::default()
        });
        let query = QueryState::from_ref(&reader);
        let private = PrivateState::from_ref(&reader);
        let health = HealthState::from_ref(&reader);
        assert_eq!(base.role(), ClusterRole::Standalone);
        assert!(base.cloud_tokens().is_empty());
        assert_eq!(health.role, ClusterRole::Reader);
        assert!(Arc::ptr_eq(query.db(region).unwrap(), &health.dbs[&region]));
        let permit = query.query_limiter().try_acquire_user_search().unwrap();
        assert!(
            private
                .query
                .query_limiter()
                .try_acquire_user_search()
                .is_err()
        );
        drop(permit);
        assert!(
            private
                .query
                .query_limiter()
                .try_acquire_user_search()
                .is_ok()
        );
    }

    #[tokio::test]
    async fn exposes_services_and_migrates_user_table_once() {
        let conn = Database::connect("sqlite::memory:").await.unwrap();
        let engine = Arc::new(DatabaseEngine::from_connection(
            conn,
            DatabaseBackend::Sqlite,
        ));
        create_event_tables(&engine, SekaiServerRegion::Jp, 123, false)
            .await
            .unwrap();
        let realtime = RealtimeHub::new();
        let tickets = WsTicketStore::default();
        let state = AppState::new(
            HashMap::from([(SekaiServerRegion::Jp, engine.clone())]),
            None,
            ApiQueryLimiter::new(ApiQueryConfig::default(), [SekaiServerRegion::Jp]),
            UidAnonymizer::enabled("salt"),
            None,
            realtime.clone(),
            tickets.clone(),
        );

        assert!(state.db(SekaiServerRegion::Jp).is_some());
        assert!(state.db(SekaiServerRegion::En).is_none());
        assert_eq!(state.dbs().count(), 1);
        assert!(state.cache().is_none());
        assert!(state.anonymizer().is_enabled());
        assert!(state.private_lookup().is_none());
        assert_eq!(state.realtime().total_online(), realtime.total_online());
        assert!(state.ws_tickets().consume("").await.is_none());
        assert_eq!(state.query_limiter().batch_trace_fill_concurrency(), 4);

        state
            .ensure_user_table_extensions(&engine, SekaiServerRegion::Jp, 123)
            .await
            .unwrap();
        state
            .ensure_user_table_extensions(&engine, SekaiServerRegion::Jp, 123)
            .await
            .unwrap();

        // A burst wider than the probe limit waits instead of being refused.
        let query = state.query();
        let burst = (0..64).map(|_| query.require_known_event(&engine, SekaiServerRegion::Jp, 123));
        for result in futures::future::join_all(burst).await {
            result.unwrap();
        }
        let missing = || query.require_known_event(&engine, SekaiServerRegion::Jp, 124);
        assert!(matches!(missing().await, Err(ApiError::NotFound)));
        // The miss is remembered: the tables appear, the verdict stays.
        create_event_tables(&engine, SekaiServerRegion::Jp, 124, false)
            .await
            .unwrap();
        assert!(matches!(missing().await, Err(ApiError::NotFound)));
        // Once it expires the event is probed again and then known for good.
        query.inner.known_events.insert(
            EventKey {
                server: SekaiServerRegion::Jp,
                event_id: 124,
            },
            EventVerdict::MissingUntil(Instant::now()),
        );
        missing().await.unwrap();
        engine
            .conn()
            .execute_unprepared(&format!("DROP TABLE {}", TableKind::TimeId.format(124)))
            .await
            .unwrap();
        missing().await.unwrap();
        assert!(matches!(
            query
                .require_known_event(&engine, SekaiServerRegion::Jp, 0)
                .await,
            Err(ApiError::BadRequest(_))
        ));

        // Event not created yet (reader ahead of the writer): 404, not 500.
        let reader = DatabaseEngine::from_connection(
            Database::connect("sqlite::memory:").await.unwrap(),
            DatabaseBackend::Sqlite,
        )
        .with_read_only(true);
        assert!(matches!(
            state
                .ensure_user_table_extensions(&reader, SekaiServerRegion::Jp, 124)
                .await,
            Err(ApiError::NotFound)
        ));
    }
}
