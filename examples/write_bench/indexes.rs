//! Each layout has fresh tables. Never alter or drop an existing index.
use anyhow::{Context, Result, ensure};
use haruki_event_tracker::db::engine::DatabaseEngine;
use haruki_event_tracker::db::entity::{event, event_users, time_id};
use haruki_event_tracker::db::schema::covering_indexes;
use haruki_event_tracker::db::table_name::{TableKind, intern};
use sea_orm::sea_query::{Alias, Index};
use sea_orm::{ConnectionTrait, DatabaseBackend, Schema, Statement};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layout {
    Primary,
    Lookup,
    Paged,
    Scored,
    Plain,
    Overlap,
}

impl Layout {
    pub(super) async fn prepare(self, engine: &DatabaseEngine, id: i64) -> Result<()> {
        use event::Column::{Rank, Score, TimeId, UserIdKey};
        let backend = engine.backend();
        let conn = engine.conn();
        let schema = Schema::new(backend);
        let table = intern(TableKind::Event, id);
        for stmt in [
            schema.create_table_from_entity(event::Entity { table_name: table }),
            schema.create_table_from_entity(time_id::Entity {
                table_name: intern(TableKind::TimeId, id),
            }),
            schema.create_table_from_entity(event_users::Entity {
                table_name: intern(TableKind::EventUsers, id),
            }),
        ] {
            conn.execute(&stmt).await?;
        }
        if self == Self::Primary {
            return Ok(());
        }
        let pg = backend == DatabaseBackend::Postgres;
        if pg && self != Self::Plain {
            for cov in covering_indexes(id, false) {
                conn.execute_unprepared(&cov.create_sql(false)).await?;
            }
        }
        let mut indexes = Vec::new();
        if !pg || matches!(self, Self::Plain | Self::Overlap) {
            indexes.extend([
                ("rank_time", Rank, TimeId),
                ("user_time", UserIdKey, TimeId),
            ]);
        }
        if self != Self::Lookup {
            indexes.push(("time_rank", TimeId, Rank));
        }
        if matches!(self, Self::Scored | Self::Overlap) {
            indexes.push(("time_score", TimeId, Score));
        }
        for (suffix, first, second) in indexes {
            let mut idx = Index::create();
            idx.name(format!("idx_{id}_{suffix}"))
                .table(Alias::new(table))
                .col(first)
                .col(second);
            conn.execute(&idx).await?;
        }
        Ok(())
    }
}

pub(super) async fn scalar(engine: &DatabaseEngine, sql: &str) -> Result<i64> {
    let row = engine
        .conn()
        .query_one_raw(Statement::from_string(engine.backend(), sql))
        .await?
        .context("no result for WAL probe")?;
    Ok(row.try_get_by_index(0)?)
}

async fn pg_position(engine: &DatabaseEngine) -> Result<i64> {
    scalar(
        engine,
        "SELECT pg_wal_lsn_diff(pg_current_wal_insert_lsn(), '0/0')::bigint",
    )
    .await
}

pub(super) enum LogStart {
    Postgres(i64),
    Sqlite { page_size: i64 },
}

impl LogStart {
    pub(super) async fn measure(engine: &DatabaseEngine) -> Result<Self> {
        if engine.backend() == DatabaseBackend::Postgres {
            return Ok(Self::Postgres(pg_position(engine).await?));
        }
        // The benchmark owns a fresh WAL file and one connection. Keep frames
        // from being recycled until counted. Durability stays FULL.
        ensure!(scalar(engine, "PRAGMA wal_autocheckpoint=0").await? == 0);
        ensure!(scalar(engine, "PRAGMA wal_checkpoint(TRUNCATE)").await? == 0);
        Ok(Self::Sqlite {
            page_size: scalar(engine, "PRAGMA page_size").await?,
        })
    }

    pub(super) async fn bytes(self, engine: &DatabaseEngine) -> Result<i64> {
        match self {
            Self::Postgres(start) => Ok(pg_position(engine).await? - start),
            Self::Sqlite { page_size } => {
                let row = engine
                    .conn()
                    .query_one_raw(Statement::from_string(
                        DatabaseBackend::Sqlite,
                        "PRAGMA wal_checkpoint(PASSIVE)",
                    ))
                    .await?
                    .context("cannot count WAL frames")?;
                let frames: i64 = row.try_get_by_index(1)?;
                ensure!(frames > 0, "SQLite WAL was not recorded");
                Ok(32 + frames * (page_size + 24))
            }
        }
    }
}
