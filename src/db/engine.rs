use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, DbErr,
    Statement,
};

use crate::model::db_config::DbConfig;

const DEFAULT_MAX_CONN: u32 = 20;
const DEFAULT_MIN_CONN: u32 = 1;
const DEFAULT_LIFETIME: Duration = Duration::from_secs(3600);
const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);
/// 60 s (was 600 s): a reader's burst connections — each a backend holding
/// several MB of cached plans — are reaped a minute after the burst. The
/// writer flushes every few seconds, so its 1–2 connections never idle out.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Per-connection prepared-statement cache (sqlx default 100). Every cached
/// statement pins a server-side plan; 32 covers the hot statement set.
const DEFAULT_STATEMENT_CACHE_CAPACITY: u32 = 32;
/// PostgreSQL writer flush cap, including legacy multi-statement writes.
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// WAL length past which the writer checkpoints, outside the commit, once an
/// operation's updates are published: 4,096 frames of 4 KiB pages. It is also
/// every connection's `journal_size_limit`, so a restarted WAL is cut back to
/// it and the file is longer whenever the live WAL is. Length left by a
/// rolled-back spill or a foreign writer costs one early checkpoint.
const WAL_CHECKPOINT_BYTES: u64 = 32 + 4096 * (4096 + 24);
/// Commit-time fallback for a WAL that nobody checkpoints after a push
/// (operator commands, a tracker that is not running).
const WAL_BACKSTOP_PAGES: u64 = 16_384;

/// How the pool is used, which decides the liveness policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineRole {
    /// Standalone and cluster readers: request handlers borrow connections
    /// for one query each, so a stale connection (Postgres restart) must be
    /// caught by the acquire-time ping rather than surface as a 500.
    Serving,
    /// Cluster writer: the tracker is the only user; a failed flush is
    /// retried on the next tick, so the acquire ping is pure latency.
    Writer,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("unsupported database dialect: {0}")]
    UnsupportedDialect(String),
    #[error("database connect: {0}")]
    Connect(#[source] DbErr),
}

// Repairs can align a legacy table while a reader stays online.
pub(crate) const LEGACY_RECHECK: Duration = Duration::from_secs(600);

#[derive(Clone, Copy)]
enum TimeIdAlignment {
    Timestamps,
    Legacy(Instant),
}

pub struct DatabaseEngine {
    conn: DatabaseConnection,
    backend: DatabaseBackend,
    /// Explicit opt-in only. A reopened file can retain WAL without our cache settings.
    pub(super) sqlite_wal: bool,
    /// The `-wal` file of an opt-in WAL database, `None` for one in memory.
    wal_file: Option<PathBuf>,
    wal_limit: u64,
    /// Set on cluster readers: the database may be a streaming replica, so
    /// lazy migrations must never issue DDL/DML through this engine.
    read_only: bool,
    /// `None` outside the writer role or when configured to `0s`.
    write_timeout: Option<Duration>,
    /// Per event: whether every `event_<id>_time_id` row has
    /// `time_id == timestamp` (see `time_id_alignment`).
    time_id_alignment: Mutex<HashMap<i64, TimeIdAlignment>>,
}

impl DatabaseEngine {
    /// Connect using a Go-style `DbConfig`. The DSN must be in sqlx URL form
    /// (`postgres://...`, `mysql://...`, `sqlite://...`); the legacy GORM
    /// keyword/`tcp(...)` formats need to be translated by the operator at
    /// cutover time — see `REWRITE_PLAN.md`.
    pub async fn connect(cfg: &DbConfig, role: EngineRole) -> Result<Self, EngineError> {
        let backend = parse_backend(&cfg.dialect)?;
        let opts = connect_options(cfg, role);
        let conn = Database::connect(opts)
            .await
            .map_err(EngineError::Connect)?;
        #[cfg(feature = "write-timing")]
        let conn = if backend == DatabaseBackend::Sqlite {
            let mut conn = conn;
            conn.set_metric_callback(|info| super::write_timing::statement(info.elapsed));
            conn
        } else {
            conn
        };
        let write_timeout = match role {
            EngineRole::Writer => writer_timeout(&cfg.write_timeout),
            EngineRole::Serving => None,
        };
        let sqlite_wal = backend == DatabaseBackend::Sqlite && cfg.sqlite_wal;
        let wal_file = if sqlite_wal {
            wal_file(&conn).await.map_err(EngineError::Connect)?
        } else {
            None
        };
        Ok(Self {
            conn,
            backend,
            sqlite_wal,
            wal_file,
            wal_limit: WAL_CHECKPOINT_BYTES,
            read_only: false,
            write_timeout,
            time_id_alignment: Mutex::new(HashMap::new()),
        })
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Wall-clock cap on one tracker flush; `None` disables it (non-writer
    /// roles, or `write_timeout: 0s`).
    pub fn write_timeout(&self) -> Option<Duration> {
        self.write_timeout
    }

    /// The caller sets the matching `journal_size_limit` on every connection.
    #[cfg(test)]
    pub(crate) fn with_wal_limit(mut self, bytes: u64) -> Self {
        self.wal_limit = bytes;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_write_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Readers and writers of this database share a verdict per event.
    pub fn time_id_alignment(&self, event_id: i64) -> Option<bool> {
        let alignment = self
            .time_id_alignment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&event_id)
            .copied()?;
        match alignment {
            TimeIdAlignment::Timestamps => Some(true),
            TimeIdAlignment::Legacy(checked) => {
                (checked.elapsed() < LEGACY_RECHECK).then_some(false)
            }
        }
    }

    pub fn set_time_id_alignment(&self, event_id: i64, aligned: bool) {
        let alignment = if aligned {
            TimeIdAlignment::Timestamps
        } else {
            TimeIdAlignment::Legacy(Instant::now())
        };
        self.time_id_alignment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(event_id, alignment);
    }

    pub fn conn(&self) -> &DatabaseConnection {
        &self.conn
    }

    pub fn backend(&self) -> DatabaseBackend {
        self.backend
    }

    #[cfg(test)]
    pub(crate) fn from_connection(conn: DatabaseConnection, backend: DatabaseBackend) -> Self {
        Self {
            conn,
            backend,
            sqlite_wal: false,
            wal_file: None,
            wal_limit: WAL_CHECKPOINT_BYTES,
            read_only: false,
            write_timeout: None,
            time_id_alignment: Mutex::new(HashMap::new()),
        }
    }

    /// Passive checkpoint of an opt-in SQLite WAL that outgrew
    /// [`WAL_CHECKPOINT_BYTES`]. Call it after a commit's updates are out:
    /// the checkpoint rewrites and syncs the main file, and neither readers
    /// nor later writers wait for it. `None` when nothing was due. While a
    /// reader pins the WAL it stays due and every call moves what it can.
    pub async fn checkpoint_wal_if_due(&self) -> Result<Option<WalCheckpoint>, DbErr> {
        let Some(wal) = &self.wal_file else {
            return Ok(None);
        };
        // No file yet: nothing was written since the last connection closed.
        let due = tokio::fs::metadata(wal)
            .await
            .is_ok_and(|file| file.len() > self.wal_limit);
        if !due {
            return Ok(None);
        }
        let Some(row) = self
            .conn
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA wal_checkpoint(PASSIVE)",
            ))
            .await?
        else {
            return Ok(None);
        };
        // Both are -1 when another connection is checkpointing or the file
        // left WAL mode; the WAL stays due.
        let (Ok(frames), Ok(checkpointed)) = (
            u64::try_from(row.try_get_by_index::<i64>(1)?),
            u64::try_from(row.try_get_by_index::<i64>(2)?),
        ) else {
            return Ok(None);
        };
        Ok(Some(WalCheckpoint {
            frames,
            checkpointed,
        }))
    }

    pub async fn ping(&self) -> Result<(), DbErr> {
        self.conn.ping().await
    }

    pub async fn close(self) -> Result<(), DbErr> {
        self.conn.close().await
    }
}

/// What one explicit passive checkpoint found and moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCheckpoint {
    /// Frames in the WAL, including ones an earlier checkpoint already moved.
    pub frames: u64,
    pub checkpointed: u64,
}

impl WalCheckpoint {
    /// Everything is in the main file; the next writer restarts the WAL.
    pub fn complete(&self) -> bool {
        self.checkpointed == self.frames
    }
}

/// SQLite reports the main database's absolute path, whatever form the DSN took.
async fn wal_file(conn: &DatabaseConnection) -> Result<Option<PathBuf>, DbErr> {
    let databases = conn
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA database_list",
        ))
        .await?;
    for database in databases {
        if database.try_get_by_index::<String>(1)? == "main" {
            let mut file = database.try_get_by_index::<String>(2)?;
            if file.is_empty() {
                return Ok(None);
            }
            file.push_str("-wal");
            return Ok(Some(PathBuf::from(file)));
        }
    }
    Ok(None)
}

fn connect_options(cfg: &DbConfig, role: EngineRole) -> ConnectOptions {
    let mut opts = ConnectOptions::new(cfg.dsn.clone());
    // Readers keep the acquire-time ping: after a Postgres restart every
    // stale connection would otherwise fail one request each. The writer's
    // flush is retried on the next tick anyway, and the ping is a full
    // round trip on the CN05→CN08 link for every acquire.
    opts.test_before_acquire(role == EngineRole::Serving);
    opts.max_connections(if cfg.max_open_conns > 0 {
        cfg.max_open_conns
    } else {
        DEFAULT_MAX_CONN
    });
    opts.min_connections(if cfg.max_idle_conns > 0 {
        cfg.max_idle_conns
    } else {
        DEFAULT_MIN_CONN
    });
    opts.max_lifetime(parse_simple_duration(&cfg.conn_max_lifetime).unwrap_or(DEFAULT_LIFETIME));
    opts.acquire_timeout(DEFAULT_ACQUIRE_TIMEOUT);
    opts.idle_timeout(parse_simple_duration(&cfg.idle_timeout).unwrap_or(DEFAULT_IDLE_TIMEOUT));
    opts.sqlx_logging(false);

    let cache = cfg
        .statement_cache_capacity
        .unwrap_or(DEFAULT_STATEMENT_CACHE_CAPACITY) as usize;
    opts.map_sqlx_postgres_opts(move |o| o.statement_cache_capacity(cache));
    opts.map_sqlx_mysql_opts(move |o| o.statement_cache_capacity(cache));
    let sqlite_wal = cfg.sqlite_wal;
    #[cfg(feature = "write-timing")]
    opts.map_sqlx_sqlite_pool_opts(|pool| {
        pool.before_acquire(|_, _| {
            super::write_timing::acquired();
            Box::pin(async { Ok(true) })
        })
    });
    opts.map_sqlx_sqlite_opts(move |o| {
        use sea_orm::sqlx::sqlite::{SqliteJournalMode, SqliteSynchronous};
        let o = o.statement_cache_capacity(cache);
        if sqlite_wal {
            // A ranking batch dirties hundreds of index pages. Every commit
            // still syncs; checkpoints run from `checkpoint_wal_if_due`, and
            // the page threshold only catches what that never sees.
            o.journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Full)
                .pragma("wal_autocheckpoint", WAL_BACKSTOP_PAGES.to_string())
                .pragma("journal_size_limit", WAL_CHECKPOINT_BYTES.to_string())
                // Keep a typical 2,000-row flush's dirty pages until commit.
                .pragma("cache_size", "-4096")
        } else {
            o
        }
    });
    opts
}

fn parse_backend(dialect: &str) -> Result<DatabaseBackend, EngineError> {
    match dialect.trim().to_ascii_lowercase().as_str() {
        "mysql" => Ok(DatabaseBackend::MySql),
        "postgres" | "postgresql" => Ok(DatabaseBackend::Postgres),
        "sqlite" => Ok(DatabaseBackend::Sqlite),
        other => Err(EngineError::UnsupportedDialect(other.to_string())),
    }
}

/// Minimal Go-style duration parser: accepts `<digits><unit>` with units
/// `ns`/`us`/`µs`/`ms`/`s`/`m`/`h`. No composites (`1h30m`) — Go config files
/// in this repo only ever use the single-unit form (`1h`, `200ms`).
/// The writer's flush timeout: `0` (with or without a unit) disables it,
/// an empty or unparseable value keeps the default.
fn writer_timeout(raw: &str) -> Option<Duration> {
    let parsed = if raw.trim() == "0" {
        Some(Duration::ZERO)
    } else {
        parse_simple_duration(raw)
    };
    parsed
        .or(Some(DEFAULT_WRITE_TIMEOUT))
        .filter(|d| !d.is_zero())
}

fn parse_simple_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let split = s.find(|c: char| !c.is_ascii_digit())?;
    if split == 0 {
        return None;
    }
    let (num_str, unit) = s.split_at(split);
    let n: u64 = num_str.parse().ok()?;
    let unit = unit.trim();
    Some(match unit {
        "ns" => Duration::from_nanos(n),
        "us" | "µs" => Duration::from_micros(n),
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.checked_mul(60)?),
        "h" => Duration::from_secs(n.checked_mul(3600)?),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_timeout_zero_disables_with_or_without_unit() {
        assert_eq!(writer_timeout("0"), None);
        assert_eq!(writer_timeout(" 0 "), None);
        assert_eq!(writer_timeout("0s"), None);
        assert_eq!(writer_timeout("0ms"), None);
        assert_eq!(writer_timeout(""), Some(DEFAULT_WRITE_TIMEOUT));
        assert_eq!(writer_timeout("junk"), Some(DEFAULT_WRITE_TIMEOUT));
        assert_eq!(writer_timeout("8s"), Some(Duration::from_secs(8)));
    }

    #[test]
    fn parses_durations() {
        assert_eq!(
            parse_simple_duration("200ms"),
            Some(Duration::from_millis(200))
        );
        assert_eq!(parse_simple_duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(
            parse_simple_duration("30m"),
            Some(Duration::from_secs(1800))
        );
        assert_eq!(parse_simple_duration("60s"), Some(Duration::from_secs(60)));
        assert_eq!(parse_simple_duration(""), None);
        assert_eq!(parse_simple_duration("h"), None);
        assert_eq!(parse_simple_duration("1d"), None);
    }

    #[test]
    fn pool_options_follow_config_with_defaults() {
        let opts = connect_options(
            &DbConfig {
                dsn: "postgres://u:p@localhost/db".into(),
                ..DbConfig::default()
            },
            EngineRole::Serving,
        );
        assert_eq!(opts.get_idle_timeout(), Some(Some(DEFAULT_IDLE_TIMEOUT)));
        assert_eq!(opts.get_max_lifetime(), Some(Some(DEFAULT_LIFETIME)));
        assert_eq!(opts.get_max_connections(), Some(DEFAULT_MAX_CONN));
        assert!(
            opts.sqlx_pool_options::<sea_orm::sqlx::Postgres>()
                .get_test_before_acquire()
        );

        let opts = connect_options(
            &DbConfig {
                dsn: "postgres://u:p@localhost/db".into(),
                idle_timeout: "2m".into(),
                conn_max_lifetime: "30m".into(),
                max_open_conns: 6,
                ..DbConfig::default()
            },
            EngineRole::Writer,
        );
        assert!(
            !opts
                .clone()
                .sqlx_pool_options::<sea_orm::sqlx::Postgres>()
                .get_test_before_acquire()
        );
        assert_eq!(
            opts.get_idle_timeout(),
            Some(Some(Duration::from_secs(120)))
        );
        assert_eq!(
            opts.get_max_lifetime(),
            Some(Some(Duration::from_secs(1800)))
        );
        assert_eq!(opts.get_max_connections(), Some(6));
    }

    #[tokio::test]
    async fn sqlite_wal_is_opt_in_keeps_full_sync_and_survives_reopen() {
        use sea_orm::{ConnectionTrait, Statement};
        let path = std::env::temp_dir().join(format!("het-{}.sqlite", rand::random::<u64>()));
        std::fs::File::create_new(&path).unwrap();
        for (enabled, expected) in [(false, "delete"), (true, "wal"), (false, "wal")] {
            let cfg = DbConfig {
                dialect: "sqlite".into(),
                dsn: format!("sqlite://{}", path.display()),
                sqlite_wal: enabled,
                max_open_conns: 1,
                ..Default::default()
            };
            let engine = DatabaseEngine::connect(&cfg, EngineRole::Serving)
                .await
                .unwrap();
            assert_eq!(engine.sqlite_wal, enabled);
            let row = engine
                .conn()
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "SELECT journal_mode, synchronous FROM pragma_journal_mode, pragma_synchronous",
                ))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.try_get::<String>("", "journal_mode").unwrap(), expected);
            let pages = engine
                .conn()
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "PRAGMA wal_autocheckpoint",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get_by_index::<i64>(0)
                .unwrap();
            assert_eq!(pages, if enabled { 16_384 } else { 1000 });
            let limit = engine
                .conn()
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "PRAGMA journal_size_limit",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get_by_index::<i64>(0)
                .unwrap();
            assert_eq!(limit, if enabled { 16_875_552 } else { -1 });
            assert_eq!(
                engine.wal_file,
                enabled.then(|| {
                    let mut wal = path.canonicalize().unwrap().into_os_string();
                    wal.push("-wal");
                    wal.into()
                })
            );
            if enabled {
                assert_eq!(row.try_get::<i64>("", "synchronous").unwrap(), 2);
            }
            let cache = engine
                .conn()
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "PRAGMA cache_size",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get_by_index::<i64>(0)
                .unwrap();
            assert_eq!(cache, if enabled { -4096 } else { -2000 });
            engine.close().await.unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn write_timeout_applies_to_the_writer_role_only() {
        let cfg = DbConfig {
            dialect: "sqlite".into(),
            dsn: "sqlite::memory:".into(),
            ..DbConfig::default()
        };
        let engine = DatabaseEngine::connect(&cfg, EngineRole::Writer)
            .await
            .unwrap();
        assert_eq!(engine.write_timeout(), Some(DEFAULT_WRITE_TIMEOUT));
        let engine = DatabaseEngine::connect(&cfg, EngineRole::Serving)
            .await
            .unwrap();
        assert_eq!(engine.write_timeout(), None);
        let engine = DatabaseEngine::connect(
            &DbConfig {
                write_timeout: "0s".into(),
                ..cfg.clone()
            },
            EngineRole::Writer,
        )
        .await
        .unwrap();
        assert_eq!(engine.write_timeout(), None);
        let engine = DatabaseEngine::connect(
            &DbConfig {
                write_timeout: "750ms".into(),
                ..cfg
            },
            EngineRole::Writer,
        )
        .await
        .unwrap();
        assert_eq!(engine.write_timeout(), Some(Duration::from_millis(750)));

        assert_eq!(engine.time_id_alignment(1), None);
        engine.set_time_id_alignment(1, true);
        assert_eq!(engine.time_id_alignment(1), Some(true));
    }

    #[test]
    fn parses_dialects() {
        assert_eq!(parse_backend("MySQL").unwrap(), DatabaseBackend::MySql);
        assert_eq!(
            parse_backend("postgres").unwrap(),
            DatabaseBackend::Postgres
        );
        assert_eq!(
            parse_backend("postgresql").unwrap(),
            DatabaseBackend::Postgres
        );
        assert_eq!(parse_backend("sqlite").unwrap(), DatabaseBackend::Sqlite);
        assert!(matches!(
            parse_backend("nope"),
            Err(EngineError::UnsupportedDialect(_))
        ));
    }
}
