//! Bootstrap: Redis → Sekai API client → per-server DB engines →
//! tracker daemons → cron scheduler. Mirrors `api.InitAPIUtils` in
//! `api/utils.go` but returns an owning `AppContext` instead of poking
//! package-level globals.
//!
//! Cron format note: gocron's `useSecondLevelCron=false` means a 5-field
//! cron firing at second 0; `tokio_cron_scheduler` requires 6 fields, so
//! we prepend a `"0 "` in that case to keep existing config files
//! working unchanged.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio_cron_scheduler::{Job, JobScheduler, JobSchedulerError};

use crate::api::cache::ApiCache;
use crate::api::limiter::ApiQueryLimiter;
use crate::api::private_lookup::PrivateLookupVerifier;
use crate::api::state::{AppState, ClusterState};
use crate::api::ticket_store::WsTicketStore;
use crate::cluster::subscriber::{SubscriberConfig, SubscriberDeps};
use crate::cluster::{ClusterLink, UpdateBus};
use crate::config::{ClusterRole, Config, RedisConfig, ServerConfig};
use crate::db::engine::{DatabaseEngine, EngineError, EngineRole};
use crate::masterdata::ParseError;
use crate::model::enums::SekaiServerRegion;
use crate::privacy::UidAnonymizer;
use crate::realtime::{RealtimeHub, RealtimeSettings};
use crate::sekai_api::client::{BuildError as SekaiClientError, HarukiSekaiAPIClient};
use crate::tracker::base::TrackerTuning;
use crate::tracker::daemon::{DaemonError, HarukiEventTracker};
use crate::tracker::deps::TrackerDeps;
use crate::tracker::invalidation::CacheInvalidation;

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("redis: {0}")]
    Redis(#[from] redis::RedisError),
    #[error("database: {0}")]
    Db(#[from] EngineError),
    #[error("sekai api client: {0}")]
    SekaiClient(#[from] SekaiClientError),
    #[error("tracker: {0}")]
    Tracker(#[from] DaemonError),
    #[error("master data: {0}")]
    MasterData(#[from] ParseError),
    #[error("scheduler: {0}")]
    Scheduler(#[from] JobSchedulerError),
    #[error("privacy config: {0}")]
    Privacy(String),
    #[error("cluster config: {0}")]
    Cluster(String),
}

pub struct AppContext {
    pub state: AppState,
    pub dbs: HashMap<SekaiServerRegion, Arc<DatabaseEngine>>,
    pub trackers: HashMap<SekaiServerRegion, Arc<Mutex<HarukiEventTracker>>>,
    pub scheduler: Option<JobScheduler>,
    background: crate::shutdown::BackgroundTasks,
}

impl AppContext {
    /// Wait for readers and maintenance loops before releasing shared state.
    pub async fn shutdown(self) -> bool {
        let background_ok = self.background.stop().await;
        let drain_ok =
            crate::shutdown::drain(self.scheduler, self.trackers, self.dbs, self.state).await;
        background_ok && drain_ok
    }

    pub fn start_statistics(&mut self) {
        if let Some(logger) = crate::api::stats::aggregation_logger() {
            self.background.spawn(logger);
        }
    }
}

pub async fn build(cfg: &Config) -> Result<AppContext, BootstrapError> {
    let role = cfg.cluster.role;
    validate_cluster_config(cfg)?;
    let anonymizer = build_anonymizer(cfg)?;
    let private_lookup = if role.serves_api() {
        PrivateLookupVerifier::from_config(&cfg.toolbox)
    } else {
        None
    };
    let realtime = RealtimeHub::with_settings(RealtimeSettings::from(&cfg.realtime));
    // A reader never tracks, whatever the per-server flags say.
    let tracker_enabled = !role.is_reader()
        && cfg
            .servers
            .values()
            .any(|server_cfg| server_cfg.enabled && server_cfg.tracker.enabled);
    let update_bus = role.is_writer().then(UpdateBus::new);

    let (api_cache, api_cache_redis) = build_api_cache(cfg).await?;

    let mut dbs: HashMap<SekaiServerRegion, Arc<DatabaseEngine>> = HashMap::new();
    let mut trackers: HashMap<SekaiServerRegion, Arc<Mutex<HarukiEventTracker>>> = HashMap::new();

    let runtime = if tracker_enabled {
        let invalidation =
            CacheInvalidation::from_parts(api_cache_redis.clone(), update_bus.clone());
        Some(TrackerRuntime::build(cfg, invalidation, realtime.clone(), anonymizer.clone()).await?)
    } else {
        tracing::info!("all trackers disabled");
        None
    };
    for (server, server_cfg) in &cfg.servers {
        configure_server(
            *server,
            server_cfg,
            role,
            runtime.as_ref(),
            &mut dbs,
            &mut trackers,
        )
        .await?;
    }

    let scheduler = runtime.map(|runtime| runtime.scheduler);
    if let Some(scheduler) = &scheduler {
        scheduler.start().await?;
        tracing::info!("scheduler started");
    }

    let mut background = crate::shutdown::BackgroundTasks::default();
    if let Some(task) = api_cache.as_ref().and_then(ApiCache::sweeper) {
        background.spawn(task);
    }
    let link = role.is_reader().then(|| Arc::new(ClusterLink::default()));
    if let Some(link) = &link {
        background.spawn(crate::cluster::subscriber::run(
            SubscriberConfig {
                writer_url: cfg.cluster.writer_url.clone(),
                token: cfg.cluster.token.clone(),
                replica_wait: std::time::Duration::from_millis(cfg.cluster.replica_wait_ms),
                reconnect_min: std::time::Duration::from_secs(cfg.cluster.reconnect_min_secs),
                reconnect_max: std::time::Duration::from_secs(cfg.cluster.reconnect_max_secs),
            },
            SubscriberDeps {
                dbs: dbs.clone(),
                api_cache_redis: api_cache_redis.clone(),
                realtime: realtime.clone(),
                link: link.clone(),
            },
        ));
        tracing::info!(writer_url = %cfg.cluster.writer_url, "cluster reader subscribing to writer");
    }
    if role.serves_api() && cfg.cloud_api.tokens.is_empty() {
        if cfg.cloud_api.allow_unauthenticated {
            tracing::warn!(
                "cloud_api.allow_unauthenticated enables unauthenticated Cloud API access"
            );
        } else {
            tracing::info!("Cloud API access disabled until a bearer token is configured");
        }
    }
    tracing::info!(role = role.as_str(), "cluster role");

    let mut master_parsers = HashMap::new();
    for (server, tracker) in &trackers {
        master_parsers.insert(*server, tracker.lock().await.parser());
    }
    if !cfg.cluster.token.trim().is_empty() && !master_parsers.is_empty() {
        tracing::info!("POST /internal/master-updated accepts the registry webhook");
    }

    let query_limiter = ApiQueryLimiter::new(cfg.api_query.clone(), dbs.keys().copied());
    let state = AppState::new(
        dbs.clone(),
        api_cache,
        query_limiter,
        anonymizer,
        private_lookup,
        realtime,
        WsTicketStore::default(),
    )
    .with_cluster(ClusterState {
        role,
        cluster_token: cfg.cluster.token.clone(),
        cloud_tokens: if role.serves_api() {
            cfg.cloud_api.tokens.clone()
        } else {
            Vec::new()
        },
        cloud_allow_unauthenticated: role.serves_api() && cfg.cloud_api.allow_unauthenticated,
        ping_interval: Some(std::time::Duration::from_secs(
            cfg.cluster.ping_interval_secs.max(1),
        )),
        update_bus,
        link,
        master_parsers,
    });
    Ok(AppContext {
        state,
        dbs,
        trackers,
        scheduler,
        background,
    })
}

/// Available as a unit only in processes that actually schedule trackers.
struct TrackerRuntime {
    redis: redis::aio::ConnectionManager,
    api: HarukiSekaiAPIClient,
    scheduler: JobScheduler,
    invalidation: CacheInvalidation,
    realtime: RealtimeHub,
    anonymizer: UidAnonymizer,
}

impl TrackerRuntime {
    async fn build(
        cfg: &Config,
        invalidation: CacheInvalidation,
        realtime: RealtimeHub,
        anonymizer: UidAnonymizer,
    ) -> Result<Self, BootstrapError> {
        tracing::info!("connecting Redis");
        let client = redis::Client::open(redis_url(&cfg.redis))?;
        let redis = redis::aio::ConnectionManager::new(client).await?;
        tracing::info!("Redis ready");
        let api = HarukiSekaiAPIClient::with_timeouts(
            cfg.sekai_api.api_endpoint.clone(),
            &cfg.sekai_api.api_token,
            std::time::Duration::from_secs(cfg.sekai_api.timeout_secs),
            std::time::Duration::from_secs(cfg.sekai_api.connect_timeout_secs),
        )?;
        Ok(Self {
            redis,
            api,
            scheduler: JobScheduler::new().await?,
            invalidation,
            realtime,
            anonymizer,
        })
    }

    fn for_server(&self, db: Arc<DatabaseEngine>) -> TrackerDeps {
        TrackerDeps::production(
            self.api.clone(),
            self.redis.clone(),
            db,
            self.invalidation.clone(),
            Some(self.realtime.clone()),
            self.anonymizer.clone(),
        )
    }
}

async fn build_api_cache(
    cfg: &Config,
) -> Result<(Option<ApiCache>, Option<redis::aio::ConnectionManager>), BootstrapError> {
    if !cfg.cluster.role.serves_api() || !cfg.api_cache.enabled {
        return Ok((None, None));
    }
    let redis_url = if cfg.api_cache.redis_url.trim().is_empty() {
        redis_url(&cfg.redis)
    } else {
        cfg.api_cache.redis_url.clone()
    };
    let pool_size = cfg.api_cache.pool_size.max(1);
    tracing::info!(pool_size, "connecting API cache Redis");
    let client = redis::Client::open(redis_url)?;
    let mut conns = Vec::with_capacity(pool_size);
    for _ in 0..pool_size {
        conns.push(redis::aio::ConnectionManager::new(client.clone()).await?);
    }
    let invalidation_conn = redis::aio::ConnectionManager::new(client).await?;
    tracing::info!(pool_size, "API cache Redis ready");
    Ok((
        Some(ApiCache::unstarted(conns, cfg.api_cache.clone())),
        Some(invalidation_conn),
    ))
}

/// Role invariants that are cheaper to reject at boot than to debug live.
fn validate_cluster_config(cfg: &Config) -> Result<(), BootstrapError> {
    let cluster = &cfg.cluster;
    match cluster.role {
        ClusterRole::Standalone => Ok(()),
        ClusterRole::Writer => {
            if cluster.token.trim().is_empty() {
                return Err(BootstrapError::Cluster(
                    "cluster.token is required for role writer".into(),
                ));
            }
            if !cfg.privacy.uid_anonymization.enabled {
                return Err(BootstrapError::Cluster(
                    "role writer requires privacy.uid_anonymization.enabled so every user \
                     gets a unique_id at write time"
                        .into(),
                ));
            }
            let idle: Vec<_> = cfg
                .servers
                .iter()
                .filter(|(_, server)| server.enabled && !server.tracker.enabled)
                .map(|(region, _)| region.to_string())
                .collect();
            if !idle.is_empty() {
                tracing::warn!(servers = ?idle, "writer has enabled servers without a tracker");
            }
            Ok(())
        }
        ClusterRole::Reader => {
            if cluster.token.trim().is_empty() || cluster.writer_url.trim().is_empty() {
                return Err(BootstrapError::Cluster(
                    "cluster.token and cluster.writer_url are required for role reader".into(),
                ));
            }
            crate::cluster::subscriber::stream_url(&cluster.writer_url)
                .map_err(|err| BootstrapError::Cluster(err.to_string()))?;
            let tracking: Vec<_> = cfg
                .servers
                .iter()
                .filter(|(_, server)| server.enabled && server.tracker.enabled)
                .map(|(region, _)| region.to_string())
                .collect();
            if !tracking.is_empty() {
                tracing::warn!(servers = ?tracking, "role reader ignores tracker.enabled");
            }
            Ok(())
        }
    }
}

async fn configure_server(
    server: SekaiServerRegion,
    server_cfg: &ServerConfig,
    role: ClusterRole,
    runtime: Option<&TrackerRuntime>,
    dbs: &mut HashMap<SekaiServerRegion, Arc<DatabaseEngine>>,
    trackers: &mut HashMap<SekaiServerRegion, Arc<Mutex<HarukiEventTracker>>>,
) -> Result<(), BootstrapError> {
    if !server_cfg.enabled {
        tracing::info!(%server, "server disabled, skipping");
        return Ok(());
    }
    tracing::info!(%server, read_only = role.is_reader(), "connecting database");
    let engine_role = if role.is_writer() {
        EngineRole::Writer
    } else {
        EngineRole::Serving
    };
    let engine = Arc::new(
        DatabaseEngine::connect(&server_cfg.db, engine_role)
            .await?
            .with_read_only(role.is_reader()),
    );
    dbs.insert(server, engine.clone());

    if !server_cfg.tracker.enabled || role.is_reader() {
        return Ok(());
    }
    let runtime = runtime.ok_or_else(|| {
        BootstrapError::Cluster(format!("tracker enabled for {server} without a scheduler"))
    })?;
    let mut daemon = HarukiEventTracker::with_deps(
        server,
        runtime.for_server(engine),
        TrackerTuning {
            post_end_user_refresh_interval_secs: server_cfg
                .tracker
                .post_end_user_refresh_interval_secs,
            idle_heartbeat_interval_secs: server_cfg.tracker.idle_heartbeat_interval_secs,
            border_fetch_interval_secs: server_cfg.tracker.border_fetch_interval_secs,
            flush_interval_secs: server_cfg.tracker.flush_interval_secs,
            flush_max_rows: server_cfg.tracker.flush_max_rows.max(1),
            pending_max_bytes: match server_cfg.tracker.pending_max_bytes {
                0 => usize::MAX,
                bytes => bytes,
            },
            flush_hot_ranks: server_cfg.tracker.flush_hot_ranks,
        },
        &server_cfg.master_data_dir,
    )?;
    if let Err(err) = daemon.init().await {
        tracing::warn!(%server, %err, "tracker init failed; will retry on first tick");
    }
    let daemon = Arc::new(Mutex::new(daemon));
    trackers.insert(server, daemon.clone());

    let cron_expr = scheduler_cron_expr(
        server_cfg.tracker.use_second_level_cron,
        &server_cfg.tracker.cron,
    );
    // The scheduler retains its callbacks after shutdown.
    let daemon_for_job = Arc::downgrade(&daemon);
    // At second-level cadence a slow upstream makes skipped ticks routine;
    // rate-limit the warning instead of emitting one per skipped second.
    let last_skip_warn = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let job = Job::new_async(cron_expr.as_str(), move |_uuid, _l| {
        let daemon = daemon_for_job.clone();
        let last_skip_warn = last_skip_warn.clone();
        Box::pin(async move {
            // A tick that outlives the cron interval must not queue the
            // next firing behind the mutex — back-to-back stale ticks
            // would pile onto an already slow upstream/DB.
            let Some(daemon) = daemon.upgrade() else {
                return;
            };
            match daemon.try_lock() {
                Ok(mut daemon) => {
                    tracing::debug!(%server, "tracker tick");
                    daemon.track_ranking_data().await;
                }
                Err(_) => {
                    let now = chrono::Utc::now().timestamp();
                    let prev = last_skip_warn.load(std::sync::atomic::Ordering::Relaxed);
                    if now - prev >= 60 {
                        last_skip_warn.store(now, std::sync::atomic::Ordering::Relaxed);
                        tracing::warn!(%server, "previous tracker tick still running; skipping ticks");
                    } else {
                        tracing::debug!(%server, "previous tracker tick still running; skipping this tick");
                    }
                }
            }
        })
    })?;
    runtime.scheduler.add(job).await?;
    tracing::info!(%server, cron = %cron_expr, "scheduled tracker");
    Ok(())
}

/// Normalize the configured cron into the 6-field form
/// `tokio_cron_scheduler` requires. `use_second_level_cron: false` keeps the
/// gocron-era 5-field convention (fires at second 0), but a 6-field
/// expression is accepted as-is either way — blindly prepending `"0 "` to
/// one would produce an unparseable 7-field schedule.
fn scheduler_cron_expr(use_second_level_cron: bool, cron: &str) -> String {
    let fields = cron.split_whitespace().count();
    if use_second_level_cron || fields >= 6 {
        if !use_second_level_cron && fields >= 6 {
            tracing::warn!(
                cron,
                "cron has a seconds field but use_second_level_cron is false; using it as-is"
            );
        }
        cron.to_string()
    } else {
        format!("0 {cron}")
    }
}

fn build_anonymizer(cfg: &Config) -> Result<UidAnonymizer, BootstrapError> {
    let uid = &cfg.privacy.uid_anonymization;
    if !uid.enabled {
        return Ok(UidAnonymizer::disabled());
    }
    if uid.salt.trim().is_empty() {
        return Err(BootstrapError::Privacy(
            "privacy.uid_anonymization.salt is required when enabled".into(),
        ));
    }
    Ok(UidAnonymizer::enabled(uid.salt.clone()))
}

fn redis_url(cfg: &RedisConfig) -> String {
    if cfg.password.is_empty() {
        format!("redis://{}:{}/", cfg.host, cfg.port)
    } else {
        format!("redis://:{}@{}:{}/", cfg.password, cfg.host, cfg.port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::db_config::DbConfig;

    fn coverage_redis_config() -> Option<(String, RedisConfig)> {
        let Ok(url) = std::env::var("HARUKI_COVERAGE_REDIS_URL") else {
            return None;
        };
        let authority = url.strip_prefix("redis://")?.trim_end_matches('/');
        let (host, port) = authority.rsplit_once(':')?;
        let host = host.to_owned();
        let port = port.parse().ok()?;
        Some((
            url,
            RedisConfig {
                host,
                port,
                password: String::new(),
            },
        ))
    }

    #[tokio::test]
    async fn builds_api_only_context_with_no_servers() {
        let context = build(&Config::default()).await.unwrap();

        assert!(context.dbs.is_empty());
        assert!(context.trackers.is_empty());
        assert!(context.scheduler.is_none());
    }

    #[tokio::test]
    async fn builds_enabled_api_only_sqlite_server() {
        let mut cfg = Config::default();
        cfg.servers.insert(
            SekaiServerRegion::Jp,
            ServerConfig {
                enabled: true,
                db: DbConfig {
                    dialect: "sqlite".into(),
                    dsn: "sqlite::memory:".into(),
                    max_open_conns: 1,
                    max_idle_conns: 1,
                    ..DbConfig::default()
                },
                ..ServerConfig::default()
            },
        );

        let context = build(&cfg).await.unwrap();

        assert!(context.dbs.contains_key(&SekaiServerRegion::Jp));
        assert!(context.trackers.is_empty());
        assert!(context.scheduler.is_none());
    }

    #[tokio::test]
    async fn skips_disabled_server_configuration() {
        let mut dbs = HashMap::new();
        let mut trackers = HashMap::new();

        configure_server(
            SekaiServerRegion::En,
            &ServerConfig::default(),
            ClusterRole::Standalone,
            None,
            &mut dbs,
            &mut trackers,
        )
        .await
        .unwrap();

        assert!(dbs.is_empty());
        assert!(trackers.is_empty());
    }

    #[tokio::test]
    async fn writer_skips_api_only_dependencies() {
        let mut cfg = Config::default();
        cfg.cluster.role = ClusterRole::Writer;
        cfg.cluster.token = "test-cluster".into();
        cfg.privacy.uid_anonymization.enabled = true;
        cfg.privacy.uid_anonymization.salt = "test-salt".into();
        cfg.api_cache.enabled = true;
        cfg.api_cache.redis_url = "invalid-redis-url".into();
        cfg.toolbox.base_url = "http://127.0.0.1".into();
        cfg.cloud_api.tokens = vec!["test-cloud".into()];
        let app = build(&cfg).await.unwrap();
        assert!(app.state.cache().is_none());
        assert!(app.state.private_lookup().is_none());
        assert!(app.state.cloud_tokens().is_empty());
        assert!(app.state.update_bus().is_some());
        assert_eq!(app.state.cluster_token(), "test-cluster");
        cfg.cluster.role = ClusterRole::Reader;
        assert!(matches!(
            build_api_cache(&cfg).await,
            Err(BootstrapError::Redis(_))
        ));
    }

    #[tokio::test]
    async fn disabled_api_cache_needs_no_redis() {
        let result = build_api_cache(&Config::default()).await.unwrap();

        assert!(result.0.is_none());
        assert!(result.1.is_none());
    }

    #[tokio::test]
    async fn builds_enabled_cache_and_tracker_dependencies() {
        let Some((url, redis)) = coverage_redis_config() else {
            return;
        };
        let mut cfg = Config {
            redis,
            ..Config::default()
        };
        cfg.api_cache.enabled = true;
        cfg.api_cache.redis_url = url;
        cfg.api_cache.pool_size = 2;
        cfg.sekai_api.api_endpoint = "http://127.0.0.1".into();

        for role in [ClusterRole::Standalone, ClusterRole::Reader] {
            cfg.cluster.role = role;
            let (cache, invalidation) = build_api_cache(&cfg).await.unwrap();
            assert!(cache.is_some());
            assert!(invalidation.is_some());
        }
        cfg.cluster.role = ClusterRole::Standalone;

        let runtime = TrackerRuntime::build(
            &cfg,
            CacheInvalidation::Disabled,
            RealtimeHub::new(),
            UidAnonymizer::disabled(),
        )
        .await
        .unwrap();
        let db = crate::db::query::web::tests::sqlite_engine().await;
        let deps = runtime.for_server(Arc::new(db));
        assert!(!deps.anonymizer.is_enabled());
    }

    #[test]
    fn builds_anonymizer_from_privacy_configuration() {
        let disabled = build_anonymizer(&Config::default()).unwrap();
        assert!(!disabled.is_enabled());

        let mut enabled_cfg = Config::default();
        enabled_cfg.privacy.uid_anonymization.enabled = true;
        enabled_cfg.privacy.uid_anonymization.salt = "secret".into();
        assert!(build_anonymizer(&enabled_cfg).unwrap().is_enabled());

        enabled_cfg.privacy.uid_anonymization.salt.clear();
        assert!(matches!(
            build_anonymizer(&enabled_cfg),
            Err(BootstrapError::Privacy(_))
        ));
    }

    #[test]
    fn cron_expr_pads_five_fields_and_passes_six_through() {
        assert_eq!(scheduler_cron_expr(false, "*/2 * * * *"), "0 */2 * * * *");
        assert_eq!(scheduler_cron_expr(true, "*/1 * * * * *"), "*/1 * * * * *");
        // 6-field expression with the flag off must not gain a 7th field.
        assert_eq!(scheduler_cron_expr(false, "*/1 * * * * *"), "*/1 * * * * *");
    }

    #[test]
    fn builds_redis_urls_with_and_without_passwords() {
        let mut cfg = RedisConfig {
            host: "redis.internal".into(),
            port: 6380,
            password: String::new(),
        };
        assert_eq!(redis_url(&cfg), "redis://redis.internal:6380/");

        cfg.password = "password".into();
        assert_eq!(redis_url(&cfg), "redis://:password@redis.internal:6380/");
    }
}
