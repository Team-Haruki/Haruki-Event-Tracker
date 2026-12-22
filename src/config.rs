use std::collections::HashMap;
use std::env;
use std::path::Path;

use serde::Deserialize;

use crate::model::db_config::DbConfig;
use crate::model::enums::SekaiServerRegion;
use crate::storage::{StorageError, StorageFile};

pub const DEFAULT_CONFIG_FILE: &str = "haruki-tracker-configs.yaml";
pub const CONFIG_URI_ENV: &str = "HARUKI_CONFIG_URI";
pub const LEGACY_CONFIG_ENV: &str = "HARUKI_CONFIG";

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TrackerConfig {
    pub enabled: bool,
    pub use_second_level_cron: bool,
    pub cron: String,
    pub post_end_user_refresh_interval_secs: u64,
    pub idle_heartbeat_interval_secs: u64,
    pub border_fetch_interval_secs: u64,
    pub flush_interval_secs: u64,
    pub flush_max_rows: usize,
    pub pending_max_bytes: usize,
    pub flush_hot_ranks: u64,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            use_second_level_cron: false,
            cron: String::new(),
            post_end_user_refresh_interval_secs: 3600,
            idle_heartbeat_interval_secs: 30,
            border_fetch_interval_secs: 0,
            flush_interval_secs: 0,
            flush_max_rows: 2000,
            pending_max_bytes: 64 * 1024 * 1024,
            flush_hot_ranks: 0,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RedisConfig {
    pub host: String,
    pub port: u16,
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ApiCacheConfig {
    pub enabled: bool,
    pub redis_url: String,
    pub pool_size: usize,
    pub command_timeout_ms: u64,
    pub local_control_ttl_ms: u64,
    pub local_value_ttl_ms: u64,
    pub local_static_value_ttl_secs: u64,
    pub local_max_entries: usize,
    pub local_max_bytes: usize,
    pub local_sweep_interval_ms: u64,
    pub precompress_gzip_enabled: bool,
    pub precompress_min_bytes: usize,
    pub gzip_level: u32,
    pub default_ttl_secs: u64,
    pub latest_rank_ttl_secs: u64,
    pub trace_rank_ttl_secs: u64,
    pub batch_trace_rank_ttl_secs: u64,
    pub user_data_ttl_secs: u64,
    pub replay_overview_ttl_secs: u64,
    pub negative_ttl_secs: u64,
    pub max_value_bytes: usize,
    pub batch_max_value_bytes: usize,
}

impl Default for ApiCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            redis_url: String::new(),
            pool_size: 2,
            command_timeout_ms: 100,
            local_control_ttl_ms: 100,
            local_value_ttl_ms: 250,
            local_static_value_ttl_secs: 60,
            local_max_entries: 4096,
            local_max_bytes: 192 * 1024 * 1024,
            local_sweep_interval_ms: 1000,
            precompress_gzip_enabled: true,
            precompress_min_bytes: 4096,
            gzip_level: 1,
            default_ttl_secs: 2,
            latest_rank_ttl_secs: 1,
            trace_rank_ttl_secs: 60,
            batch_trace_rank_ttl_secs: 60,
            user_data_ttl_secs: 30,
            replay_overview_ttl_secs: 3600,
            negative_ttl_secs: 10,
            max_value_bytes: 1024 * 1024,
            batch_max_value_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ApiQueryConfig {
    pub trace_per_server_max_concurrency: usize,
    pub trace_global_max_concurrency: usize,
    pub acquire_timeout_ms: u64,
    pub batch_trace_fill_concurrency: usize,
    pub user_search_max_concurrency: usize,
}

impl Default for ApiQueryConfig {
    fn default() -> Self {
        Self {
            trace_per_server_max_concurrency: 8,
            trace_global_max_concurrency: 32,
            acquire_timeout_ms: 1500,
            batch_trace_fill_concurrency: 4,
            user_search_max_concurrency: 8,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SekaiApiConfig {
    pub api_endpoint: String,
    pub api_token: String,
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
}

impl Default for SekaiApiConfig {
    fn default() -> Self {
        Self {
            api_endpoint: String::new(),
            api_token: String::new(),
            timeout_secs: 5,
            connect_timeout_secs: 3,
        }
    }
}

/// Which part of the tracker cluster this process is.
///
/// `standalone` is the pre-cluster single-node deployment (tracks and serves
/// from one process). `writer` only tracks and fans updates out over
/// `/internal/updates`; `reader` only serves the API, subscribes to a writer,
/// and treats its database as read-only (it may be a streaming replica).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClusterRole {
    #[default]
    Standalone,
    Writer,
    Reader,
}

impl ClusterRole {
    pub fn is_writer(self) -> bool {
        matches!(self, Self::Writer)
    }

    pub fn is_reader(self) -> bool {
        matches!(self, Self::Reader)
    }

    pub fn serves_api(self) -> bool {
        !self.is_writer()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Writer => "writer",
            Self::Reader => "reader",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ClusterConfig {
    pub role: ClusterRole,
    /// Bearer token for `/internal/*`; readers present it when dialing the
    /// writer's update stream.
    pub token: String,
    /// Reader only: base URL of the writer, e.g. `http://<writer-host>:8777`.
    pub writer_url: String,
    /// Reader only: how long to wait for the local replica to replay the
    /// LSN carried by an update before invalidating caches. `0` disables the
    /// wait (use it when the reader queries the primary directly).
    pub replica_wait_ms: u64,
    /// Reader only: reconnect backoff bounds for the update stream.
    pub reconnect_min_secs: u64,
    pub reconnect_max_secs: u64,
    /// Writer only: keepalive ping interval on the update stream.
    pub ping_interval_secs: u64,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            role: ClusterRole::Standalone,
            token: String::new(),
            writer_url: String::new(),
            replica_wait_ms: 1500,
            reconnect_min_secs: 1,
            reconnect_max_secs: 30,
            ping_interval_secs: 15,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CloudApiConfig {
    /// Bearer tokens accepted on `/api/v2/cloud/*`.
    pub tokens: Vec<String>,
    /// Allow access without a token when the token list is empty.
    pub allow_unauthenticated: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RealtimeConfig {
    /// Minimum spacing between WebSocket `updated` pushes per topic
    /// (seconds). Updates inside the window coalesce into one trailing
    /// push carrying the latest timestamp. `0` pushes every update.
    pub push_min_interval_secs: u64,
    /// `online` counts are pushed at most once per this many seconds per
    /// topic, carrying the counts at that moment. `0` pushes on every
    /// subscribe / unsubscribe.
    pub online_broadcast_interval_secs: u64,
    /// Server-side WebSocket ping interval (seconds); `0` disables the
    /// keepalive and the idle close below.
    pub ws_ping_interval_secs: u64,
    /// A socket that sent no frame (pong included) for this long is closed.
    pub ws_idle_timeout_secs: u64,
    pub ws_max_connections: usize,
    pub ws_max_subscriptions_per_connection: usize,
}

impl Default for RealtimeConfig {
    fn default() -> Self {
        Self {
            push_min_interval_secs: 0,
            online_broadcast_interval_secs: 2,
            ws_ping_interval_secs: 30,
            ws_idle_timeout_secs: 75,
            ws_max_connections: 4096,
            ws_max_subscriptions_per_connection: 32,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UidAnonymizationConfig {
    pub enabled: bool,
    pub salt: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PrivacyConfig {
    pub uid_anonymization: UidAnonymizationConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ToolboxConfig {
    pub base_url: String,
    /// Tracker's own bearer token for the binding check of Toolbox. While it
    /// is empty, `auth_proxy_secret` and `authorization` are used instead.
    pub binding_check_token: String,
    pub auth_proxy_secret: String,
    pub authorization: String,
    pub user_agent: String,
    /// How long a successful "subject owns this (server, uid)" answer from
    /// Toolbox is reused before asking again (seconds). `0` asks on every
    /// request. Rejections are never cached.
    pub verify_cache_ttl_secs: u64,
    /// Upper bound on cached positive answers held in memory.
    pub verify_cache_max_entries: usize,
}

impl Default for ToolboxConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            binding_check_token: String::new(),
            auth_proxy_secret: String::new(),
            authorization: String::new(),
            user_agent: String::new(),
            verify_cache_ttl_secs: 45,
            verify_cache_max_entries: 4096,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BackendConfig {
    pub host: String,
    pub port: u16,
    pub ssl: bool,
    pub ssl_cert: String,
    pub ssl_key: String,
    pub log_level: String,
    pub main_log_file: String,
    pub access_log: String,
    pub access_log_path: String,
    pub enable_trust_proxy: bool,
    pub trusted_proxies: Vec<String>,
    pub proxy_header: String,
    /// `X-Auth-Proxy-Secret` value an identity proxy must present. Empty
    /// leaves identity trust to `trusted_proxies` alone.
    pub identity_proxy_secret: String,
    pub access_log_sample_rate: f64,
    pub access_log_slow_threshold_ms: u64,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 0,
            ssl: false,
            ssl_cert: String::new(),
            ssl_key: String::new(),
            log_level: String::new(),
            main_log_file: String::new(),
            access_log: String::new(),
            access_log_path: String::new(),
            enable_trust_proxy: false,
            trusted_proxies: Vec::new(),
            proxy_header: String::new(),
            identity_proxy_secret: String::new(),
            access_log_sample_rate: 1.0,
            access_log_slow_threshold_ms: 1000,
        }
    }
}

/// Per-server configuration. The `gorm_config` YAML key is preserved verbatim
/// so old config files keep working through the Go→Rust cutover.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub enabled: bool,
    pub master_data_dir: String,
    pub tracker: TrackerConfig,
    #[serde(rename = "gorm_config")]
    pub db: DbConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub redis: RedisConfig,
    pub api_cache: ApiCacheConfig,
    pub api_query: ApiQueryConfig,
    pub privacy: PrivacyConfig,
    pub toolbox: ToolboxConfig,
    pub backend: BackendConfig,
    pub realtime: RealtimeConfig,
    pub cluster: ClusterConfig,
    pub cloud_api: CloudApiConfig,
    pub servers: HashMap<SekaiServerRegion, ServerConfig>,
    #[serde(rename = "sekai_api")]
    pub sekai_api: SekaiApiConfig,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read config file `{path}`: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("read config `{location}`: {source}")]
    ReadStorage {
        location: String,
        #[source]
        source: Box<StorageError>,
    },
    #[error("parse config YAML `{path}`: {source}")]
    Parse {
        path: String,
        #[source]
        source: serde_yaml::Error,
    },
}

pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Config, ConfigError> {
    let path_ref = path.as_ref();
    let raw = std::fs::read_to_string(path_ref).map_err(|e| ConfigError::Read {
        path: path_ref.display().to_string(),
        source: e,
    })?;
    serde_yaml::from_str(&raw).map_err(|e| ConfigError::Parse {
        path: path_ref.display().to_string(),
        source: e,
    })
}

pub async fn load_from_location(location: &str) -> Result<Config, ConfigError> {
    let raw = StorageFile::from_location(location)
        .map_err(|source| ConfigError::ReadStorage {
            location: location.to_owned(),
            source: Box::new(source),
        })?
        .read_to_string()
        .await
        .map_err(|source| ConfigError::ReadStorage {
            location: location.to_owned(),
            source: Box::new(source),
        })?;
    serde_yaml::from_str(&raw).map_err(|source| ConfigError::Parse {
        path: location.to_owned(),
        source,
    })
}

pub fn config_location_from_args_env() -> String {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" {
            if let Some(value) = args.next() {
                return value;
            }
            break;
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            return value.to_owned();
        }
        if !arg.starts_with('-') {
            return arg;
        }
    }

    config_location_from_env()
}

pub fn config_location_from_env() -> String {
    env::var(CONFIG_URI_ENV)
        .or_else(|_| env::var(LEGACY_CONFIG_ENV))
        .unwrap_or_else(|_| DEFAULT_CONFIG_FILE.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(name: &str, contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "haruki-event-tracker-{name}-{}.yaml",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn defaults_match_runtime_expectations() {
        let cfg = Config::default();
        assert_eq!(cfg.cluster.role, ClusterRole::Standalone);
        assert!(cfg.cluster.token.is_empty());
        assert_eq!(cfg.cluster.replica_wait_ms, 1500);
        assert!(cfg.cloud_api.tokens.is_empty());
        assert!(!cfg.api_cache.enabled);
        assert_eq!(cfg.api_cache.pool_size, 2);
        assert_eq!(cfg.api_cache.default_ttl_secs, 2);
        assert_eq!(cfg.api_query.trace_global_max_concurrency, 32);
        assert_eq!(cfg.backend.access_log_sample_rate, 1.0);
        assert_eq!(cfg.realtime.push_min_interval_secs, 0);
        assert_eq!(cfg.realtime.online_broadcast_interval_secs, 2);
        assert_eq!(cfg.realtime.ws_ping_interval_secs, 30);
        assert_eq!(cfg.realtime.ws_idle_timeout_secs, 75);
        assert_eq!(cfg.toolbox.verify_cache_ttl_secs, 45);
        assert_eq!(cfg.toolbox.verify_cache_max_entries, 4096);
        assert_eq!(
            TrackerConfig::default().post_end_user_refresh_interval_secs,
            3600
        );
    }

    #[test]
    fn loads_yaml_and_classifies_file_errors() {
        let path = temp_config(
            "valid",
            r#"
redis:
  host: localhost
  port: 6379
api_cache:
  enabled: true
servers:
  jp:
    enabled: true
"#,
        );
        let cfg = load_from_file(&path).unwrap();
        assert_eq!(cfg.redis.host, "localhost");
        assert!(cfg.api_cache.enabled);
        assert!(cfg.servers[&SekaiServerRegion::Jp].enabled);
        std::fs::remove_file(&path).unwrap();

        let cluster = temp_config(
            "cluster",
            r#"
cluster:
  role: reader
  token: secret
  writer_url: http://writer:8777
  replica_wait_ms: 0
toolbox:
  binding_check_token: tracker-token
cloud_api:
  tokens: ["a", "b"]
"#,
        );
        let cfg = load_from_file(&cluster).unwrap();
        assert_eq!(cfg.cluster.role, ClusterRole::Reader);
        assert!(cfg.cluster.role.is_reader());
        assert!(cfg.cluster.role.serves_api());
        assert!(!ClusterRole::Writer.serves_api());
        assert_eq!(ClusterRole::Writer.as_str(), "writer");
        assert_eq!(cfg.cluster.writer_url, "http://writer:8777");
        assert_eq!(cfg.cluster.replica_wait_ms, 0);
        assert_eq!(cfg.cloud_api.tokens, vec!["a", "b"]);
        assert_eq!(cfg.toolbox.binding_check_token, "tracker-token");
        std::fs::remove_file(&cluster).unwrap();

        assert!(matches!(
            load_from_file(&path),
            Err(ConfigError::Read { .. })
        ));
        let invalid = temp_config("invalid", "redis: [");
        assert!(matches!(
            load_from_file(&invalid),
            Err(ConfigError::Parse { .. })
        ));
        std::fs::remove_file(invalid).unwrap();
    }

    #[test]
    fn example_lists_the_toolbox_settings_without_credentials() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/haruki-tracker-configs.example.yaml"
        );
        let toolbox = load_from_file(path).unwrap().toolbox;
        assert!(toolbox.base_url.is_empty());
        // Unknown keys are ignored on load, so look at the file itself.
        let raw: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for key in ["binding_check_token", "auth_proxy_secret", "authorization"] {
            assert_eq!(raw["toolbox"][key].as_str(), Some(""), "{key}");
        }
    }

    #[tokio::test]
    async fn loads_file_locations_and_reports_storage_errors() {
        let path = temp_config("location", "api_query:\n  acquire_timeout_ms: 25\n");
        let cfg = load_from_location(path.to_str().unwrap()).await.unwrap();
        assert_eq!(cfg.api_query.acquire_timeout_ms, 25);
        std::fs::remove_file(&path).unwrap();

        assert!(matches!(
            load_from_location(path.to_str().unwrap()).await,
            Err(ConfigError::ReadStorage { .. })
        ));
        let invalid = temp_config("location-invalid", "backend: [");
        assert!(matches!(
            load_from_location(invalid.to_str().unwrap()).await,
            Err(ConfigError::Parse { .. })
        ));
        std::fs::remove_file(invalid).unwrap();
    }
}
